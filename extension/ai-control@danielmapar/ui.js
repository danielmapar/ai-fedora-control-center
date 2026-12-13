// AI Fedora Control Center — Unified 3-Tab Top-Bar Orchestrator (GNOME Shell 50/51, GJS ES module).
// Dynamically loads ONE versioned module graph (`?v=<buildTag>`) and injects shared dependencies
// into all tabs/services so hot-reload NEVER double-loads `widgets.js`.

import GLib from 'gi://GLib';
import GObject from 'gi://GObject';

import * as BoxPointer from 'resource:///org/gnome/shell/ui/boxpointer.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const HOME = GLib.get_home_dir();
const CACHE_DIR = GLib.build_filenamev([GLib.get_user_cache_dir(), 'ai-control']);
const UPDATER_BIN = GLib.build_filenamev([HOME, '.local', 'bin', 'ai-control-updater']);
const HW_BIN = GLib.build_filenamev([HOME, '.local', 'bin', 'ai-control-hw']);
const UPDATER_SNAP = GLib.build_filenamev([CACHE_DIR, 'updater-snapshot.json']);
const HW_SNAP = GLib.build_filenamev([CACHE_DIR, 'hardware-snapshot.json']);

const UPDATER_STALE_MS = 5 * 60 * 1000;
const UPDATER_RENDER_DEBOUNCE_MS = 80;

const _indicatorClasses = new Map();

export async function createIndicator(ext, buildTag = '0') {
    const q = `?v=${encodeURIComponent(buildTag)}`;
    const [
        domHelpersMod, widgetsMod, gaugesMod, chromeMod, presentationMod, cleanupPowerMod, dragMod,
        ipcMod, installMod, hwClientMod, updStreamMod, termCacheMod,
        dragBarMod, fanCardMod, coolingMod, performanceMod, lightingMod,
        updatesMod, optimizeMod, hwMod,
    ] = await Promise.all([
        import(`./model/dom-helpers.js${q}`), import(`./widgets.js${q}`), import(`./gauges.js${q}`),
        import(`./shell-chrome.js${q}`), import(`./model/presentation.js${q}`),
        import(`./model/cleanup-power.js${q}`), import(`./model/drag-controller.js${q}`),
        import(`./services/ipc-protocol.js${q}`), import(`./services/daemon-install.js${q}`),
        import(`./services/hardware-client.js${q}`), import(`./services/updater-stream.js${q}`),
        import(`./services/terminal-cache.js${q}`), import(`./hardware/dragbar.js${q}`),
        import(`./hardware/fan-card.js${q}`), import(`./hardware/cooling.js${q}`),
        import(`./hardware/performance.js${q}`), import(`./hardware/lighting.js${q}`),
        import(`./tab-updates.js${q}`), import(`./tab-optimize.js${q}`),
        import(`./tab-hardware.js${q}`).catch(e => { logError(e, 'AI Control: failed to load tab-hardware.js'); return null; }),
    ]);

    const widgets = widgetsMod.createWidgets(domHelpersMod);
    const {
        UID, clip, fmtAge, maxLevel, scrollActorIntoView, setBtnEnabled, setChecked, setClass, setVisible,
    } = widgets;
    const gauges = gaugesMod.createGauges(widgets);
    const {isFullDashboardReport} = updStreamMod;
    const {
        computeViewportMaxHeight, exportAppDbus, readJsonFile,
        removeLeftovers, spawnUpdaterTerminal, writeJsonFileAsync,
    } = termCacheMod;

    removeLeftovers(Main.panel, ext?.uuid || 'ai-control@danielmapar');

    let AiControlIndicator = _indicatorClasses.get(UID);
    if (!AiControlIndicator) {
        AiControlIndicator = GObject.registerClass({
            GTypeName: `AiControlIndicator_${UID}`,
        }, class AiControlIndicator extends PanelMenu.Button {
            _init(extension) {
                super._init(0.5, 'AI Fedora Control Center', false);

                this._ext = extension;
                this._widgetsUid = UID;
                this._destroyed = false;
                this._activeTab = 'updates';

                const cachedUpd = readJsonFile(UPDATER_SNAP);
                const cachedHw = readJsonFile(HW_SNAP);
                this._lastCompletedUpdSnap = isFullDashboardReport(cachedUpd) ? cachedUpd : null;
                this._updSnap = this._lastCompletedUpdSnap;
                this._hwSnap = cachedHw && cachedHw.ok !== false ? cachedHw : null;

                this._updLoading = false;
                this._updError = null;
                this._updStaleInfo = null;
                this._hwError = null;
                this._lastUpdFetchMs = this._lastCompletedUpdSnap
                    ? Date.parse(this._lastCompletedUpdSnap.timestamp_utc || '') || 0 : 0;

                this._cachedUpdBadge = 'idle';
                this._cachedOptUpdBadge = 'idle';
                this._cachedHwBadge = 'idle';
                this._cachedOptHwBadge = 'idle';

                this._updRenderTimerId = 0;
                this._clockTimerId = 0;
                this._fitIdleId = 0;
                this._scrollIdleId = 0;
                this._dbusExport = null;

                this._hwClient = hwClientMod.createHardwareClient({
                    ipcMod, installMod, hwBin: HW_BIN, extPath: this._ext?.path || '', homeDir: HOME,
                    onSnapshot: (snap, persist) => this._applyHwSnapshot(snap, persist),
                    onStreamState: () => { if (!this._destroyed) this._updateFooter(); },
                    onError: msg => { this._hwError = msg; if (!this._destroyed) this._updateFooter(); },
                    shouldReconnect: () => !this._destroyed && this.menu.isOpen,
                    onDaemonInstalled: () => {
                        if (this._destroyed)
                            return;
                        if (this.menu.isOpen) {
                            this._hwClient.stopStream();
                            this._hwClient.startStream();
                        } else {
                            this.openMenu();
                        }
                    },
                });
                this._updStream = updStreamMod.createUpdaterStreamClient({
                    updaterBin: UPDATER_BIN,
                    onProgress: (frame, isComplete) => {
                        if (!this._destroyed) {
                            this._updSnap = frame;
                            this._scheduleUpdRender(isComplete);
                        }
                    },
                    onFinish: result => this._onUpdaterFinished(result),
                });

                // Build panel button & menu shell chrome
                const panelChrome = chromeMod.buildPanelChrome(this._ext, widgets);
                this._panelIcon = panelChrome.panelIcon;
                this._panelBadge = panelChrome.panelBadge;
                this.add_child(panelChrome.panelBox);

                const menuChrome = chromeMod.buildMenuChrome(this._ext, widgets, gauges, {
                    activeTab: this._activeTab,
                    onSelectTab: key => this.selectTab(key),
                    onRefresh: () => this.refreshAll(true),
                });
                this._root = menuChrome.root;
                this._tabButtons = menuChrome.tabButtons;
                this._tabDots = menuChrome.tabDots;
                this._progress = menuChrome.progress;
                this._scroll = menuChrome.scroll;
                this._content = menuChrome.content;
                this._footerStatus = menuChrome.footerStatus;
                this._refreshBtn = menuChrome.refreshBtn;

                const menuItem = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false, style_class: 'ac-menu-item'});
                menuItem.add_child(this._root);
                this.menu.addMenuItem(menuItem);

                const scheduleFit = () => this._scheduleFit();
                const scrollIntoView = target => this._scrollIntoView(target);

                this._updatesTab = updatesMod.createUpdatesTab({
                    widgets,
                    presentation: presentationMod,
                    launchUpdaterTerminal: (args, title) => this._launchUpdaterTerminal(args, title),
                    scheduleFit,
                    scrollIntoView,
                });
                this._hardwareTab = hwMod?.createHardwareTab
                    ? hwMod.createHardwareTab({
                        widgets, presentation: presentationMod, cleanupPower: cleanupPowerMod,
                        dragMod, dragBarMod, fanCardMod, coolingMod, performanceMod, lightingMod,
                        runHwCmd: args => this.runHwCmd(args),
                        installDaemon: () => this.installDaemonViaPkexec(),
                        getDaemonInstallPlan: () => this._hwClient.getDaemonInstallPlan(),
                        scheduleFit, scrollIntoView,
                    })
                    : chromeMod.createFallbackHardwareTab(widgets);
                this._optimizeTab = optimizeMod.createOptimizeTab({
                    widgets, gauges, presentation: presentationMod, cleanupPower: cleanupPowerMod,
                    runHwCmd: args => this.runHwCmd(args),
                    launchUpdaterTerminal: (args, title) => this._launchUpdaterTerminal(args, title),
                    scheduleFit, scrollIntoView,
                });

                this._tabControllers = {
                    updates: this._updatesTab,
                    hardware: this._hardwareTab,
                    optimize: this._optimizeTab,
                };
                for (const [key, ctrl] of Object.entries(this._tabControllers)) {
                    this._content.add_child(ctrl.actor);
                    ctrl.actor.visible = key === this._activeTab;
                }

                this._openStateId = this.menu.connect('open-state-changed', (_m, isOpen) => {
                    if (this._destroyed)
                        return;
                    if (isOpen)
                        this._onMenuOpen();
                    else
                        this._onMenuClose();
                });

                this._dbusExport = exportAppDbus({
                    Open: () => this.openMenu(),
                    OpenTab: (tab, subtab) => this.openTab(tab, subtab),
                });
                this._recomputeUpdaterBadges();
                this._recomputeHardwareBadges();
                this._renderAll();
            }

            get _hwStreamActive() { return this._hwClient.isStreamActive; }
            get _hwViaSocket() { return this._hwClient.isViaSocket; }
            get _hwConn() { return this._hwClient.activeConn; }
            get _hwProc() { return this._hwClient.activeProc; }

            selectTab(key) {
                if (!this._tabControllers[key])
                    return;
                this._activeTab = key;
                for (const [k, btn] of Object.entries(this._tabButtons))
                    setChecked(btn, k === key);
                for (const [k, ctrl] of Object.entries(this._tabControllers))
                    setVisible(ctrl.actor, k === key);
                setClass(this._root, `ac-root ac-${key}`);
                setClass(this._progress, `ac-progress ac-${key}`);
                this._renderActiveTab();
                this._updateFooter();
                this._scheduleFit();
            }

            getActiveTab() { return this._activeTab; }

            openMenu() {
                if (!this._destroyed)
                    this.menu.open(BoxPointer.PopupAnimation.FULL);
            }

            openTab(tab = 'updates', subtab = '') {
                if (this._destroyed)
                    return;
                const cleanTab = `${tab || 'updates'}`.toLowerCase();
                if (this._tabControllers[cleanTab])
                    this.selectTab(cleanTab);
                if (cleanTab === 'hardware') {
                    const sub = `${subtab || ''}`.toLowerCase();
                    if (sub === 'power-confirm' || sub === 'unleash')
                        this._hardwareTab?.openPowerConfirm?.();
                    else if (sub === 'fans' || sub === 'power' || sub === 'lights')
                        this._hardwareTab?.selectSubTab?.(sub);
                }
                this.openMenu();
            }

            refreshAll(forceUpdater = true) {
                if (this._destroyed)
                    return;
                this._hwClient.stopStream();
                this._hwClient.startStream();
                if (forceUpdater || this._isUpdaterStale())
                    this._startUpdaterStream();
            }

            runHwCmd(args) { return this._hwClient.runHwCmd(args); }
            installDaemonViaPkexec() { return this._hwClient.installDaemonViaPkexec(); }

            _isUpdaterStale() {
                return !this._lastCompletedUpdSnap || Date.now() - this._lastUpdFetchMs > UPDATER_STALE_MS;
            }

            _onMenuOpen() {
                this._hwClient.startStream();
                if (this._isUpdaterStale())
                    this._startUpdaterStream();
                this._startClockTick();
                this._renderAll();
                this._scheduleFit();
            }

            _onMenuClose() {
                this._hwClient.stopStream();
                this._stopUpdaterStream();
                this._stopClockTick();
            }

            _startClockTick() {
                if (this._clockTimerId)
                    return;
                this._clockTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 15, () => {
                    if (this._destroyed || !this.menu.isOpen) {
                        this._clockTimerId = 0;
                        return GLib.SOURCE_REMOVE;
                    }
                    this._updateFooter();
                    return GLib.SOURCE_CONTINUE;
                });
            }

            _stopClockTick() {
                if (this._clockTimerId) {
                    GLib.source_remove(this._clockTimerId);
                    this._clockTimerId = 0;
                }
            }

            _scheduleFit() {
                if (this._destroyed || this._fitIdleId)
                    return;
                this._fitIdleId = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
                    this._fitIdleId = 0;
                    if (this._destroyed)
                        return GLib.SOURCE_REMOVE;
                    const nextStyle = `max-height: ${computeViewportMaxHeight(Main.layoutManager)}px;`;
                    if (this._scroll.style !== nextStyle)
                        this._scroll.style = nextStyle;
                    return GLib.SOURCE_REMOVE;
                });
            }

            _scrollIntoView(targetActor) {
                if (this._destroyed || !targetActor)
                    return;
                if (this._scrollIdleId) {
                    GLib.source_remove(this._scrollIdleId);
                    this._scrollIdleId = 0;
                }
                this._scrollIdleId = GLib.timeout_add(GLib.PRIORITY_DEFAULT_IDLE, 40, () => {
                    this._scrollIdleId = 0;
                    if (!this._destroyed && targetActor.visible)
                        scrollActorIntoView(this._scroll, targetActor, 14);
                    return GLib.SOURCE_REMOVE;
                });
            }

            _applyHwSnapshot(snap, persistCache = false) {
                if (!snap || typeof snap !== 'object' || this._destroyed)
                    return;
                this._hwSnap = snap;
                this._hwError = snap.error || null;
                if (persistCache && snap.ok !== false)
                    writeJsonFileAsync(HW_SNAP, snap);
                if (this._activeTab === 'hardware')
                    this._hardwareTab?.applySnapshot?.(this._hwSnap, {streamActive: this._hwClient.isStreamActive, lastError: this._hwError});
                else if (this._activeTab === 'optimize')
                    this._optimizeTab?.updateHwSnapshot(this._hwSnap);
                this._recomputeHardwareBadges();
                this._paintBadges();
                this._updateFooter();
            }

            _scheduleUpdRender(immediate = false) {
                if (this._destroyed)
                    return;
                const flush = () => {
                    this._updRenderTimerId = 0;
                    if (this._destroyed)
                        return;
                    if (this._activeTab === 'updates')
                        this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError, this._updStaleInfo);
                    else if (this._activeTab === 'optimize')
                        this._optimizeTab.updateUpdaterSnapshot(this._updSnap, this._updLoading, this._updError);
                    this._recomputeUpdaterBadges();
                    this._paintBadges();
                    this._updateFooter();
                    this._scheduleFit();
                };
                if (immediate) {
                    if (this._updRenderTimerId) {
                        GLib.source_remove(this._updRenderTimerId);
                        this._updRenderTimerId = 0;
                    }
                    flush();
                    return;
                }
                if (!this._updRenderTimerId) {
                    this._updRenderTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT_IDLE, UPDATER_RENDER_DEBOUNCE_MS, () => {
                        flush();
                        return GLib.SOURCE_REMOVE;
                    });
                }
            }

            _startUpdaterStream() {
                if (this._destroyed)
                    return;
                if (this._updRenderTimerId) {
                    GLib.source_remove(this._updRenderTimerId);
                    this._updRenderTimerId = 0;
                }
                this._updLoading = true;
                this._updError = null;
                this._updStaleInfo = null;
                this._progress.setActive(true);
                setBtnEnabled(this._refreshBtn, false);
                this._updateFooter();
                this._updStream.start();
            }

            _onUpdaterFinished(result) {
                if (this._updRenderTimerId) {
                    GLib.source_remove(this._updRenderTimerId);
                    this._updRenderTimerId = 0;
                }
                this._updLoading = false;
                if (this._destroyed)
                    return;
                this._progress.setActive(false);
                setBtnEnabled(this._refreshBtn, true);

                if (result.ok && result.report && result.isFullReport) {
                    this._updSnap = result.report;
                    this._updError = null;
                    this._updStaleInfo = null;
                    this._lastCompletedUpdSnap = result.report;
                    this._lastUpdFetchMs = Date.now();
                    writeJsonFileAsync(UPDATER_SNAP, result.report);
                } else {
                    this._updError = result.error || (result.ok ? 'Received partial subset report' : 'Update check failed');
                    if (this._lastCompletedUpdSnap) {
                        this._updSnap = this._lastCompletedUpdSnap;
                        this._updStaleInfo = `cached ${fmtAge(this._lastCompletedUpdSnap.timestamp_utc)}`;
                    } else {
                        this._updSnap = null;
                        this._updStaleInfo = null;
                    }
                }
                this._recomputeUpdaterBadges();
                this._renderAll();
                this._scheduleFit();
            }

            _stopUpdaterStream() {
                if (this._updRenderTimerId) {
                    GLib.source_remove(this._updRenderTimerId);
                    this._updRenderTimerId = 0;
                }
                this._updStream.stop();
                const wasLoading = this._updLoading;
                this._updLoading = false;
                if (wasLoading && this._updSnap?.pending?.length > 0)
                    this._updSnap = this._lastCompletedUpdSnap;
                if (!this._destroyed) {
                    this._progress.setActive(false);
                    setBtnEnabled(this._refreshBtn, true);
                }
            }

            _launchUpdaterTerminal(extraArgs, title = 'AI Fedora Control Center') {
                if (this._destroyed)
                    return;
                const res = spawnUpdaterTerminal(UPDATER_BIN, extraArgs, title, () => {
                    if (!this._destroyed) {
                        this._lastUpdFetchMs = 0;
                        if (this.menu.isOpen)
                            this._startUpdaterStream();
                    }
                });
                if (res.ok) {
                    this.menu.close(BoxPointer.PopupAnimation.FADE);
                } else {
                    this._updError = clip(res.error, 140);
                    this._updateFooter();
                }
            }

            _renderActiveTab() {
                if (this._destroyed)
                    return;
                if (this._activeTab === 'updates')
                    this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError, this._updStaleInfo);
                else if (this._activeTab === 'hardware')
                    this._hardwareTab?.applySnapshot?.(this._hwSnap, {streamActive: this._hwClient.isStreamActive, lastError: this._hwError});
                else if (this._activeTab === 'optimize') {
                    this._optimizeTab.updateUpdaterSnapshot(this._updSnap, this._updLoading, this._updError);
                    this._optimizeTab.updateHwSnapshot(this._hwSnap);
                }
            }

            _renderAll() {
                if (this._destroyed)
                    return;
                this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError, this._updStaleInfo);
                this._hardwareTab?.applySnapshot?.(this._hwSnap, {streamActive: this._hwClient.isStreamActive, lastError: this._hwError});
                this._optimizeTab.updateUpdaterSnapshot(this._updSnap, this._updLoading, this._updError);
                this._optimizeTab.updateHwSnapshot(this._hwSnap);
                this._paintBadges();
                this._updateFooter();
            }

            _recomputeUpdaterBadges() {
                this._cachedUpdBadge = this._updatesTab.getBadgeLevel(this._updSnap, this._updError);
                this._cachedOptUpdBadge = this._optimizeTab.getUpdaterBadgeLevel(this._updSnap);
            }

            _recomputeHardwareBadges() {
                this._cachedHwBadge = this._hardwareTab?.badgeLevel ? this._hardwareTab.badgeLevel(this._hwSnap) : 'idle';
                this._cachedOptHwBadge = this._optimizeTab.getHwBadgeLevel(this._hwSnap);
            }

            _paintBadges() {
                chromeMod.paintBadges(
                    {tabDots: this._tabDots, panelBadge: this._panelBadge},
                    widgets,
                    {
                        updates: this._cachedUpdBadge,
                        hardware: this._cachedHwBadge,
                        optimize: maxLevel(this._cachedOptUpdBadge, this._cachedOptHwBadge),
                    }
                );
            }

            _updateFooter() {
                chromeMod.updateFooterView(this._footerStatus, widgets, {
                    activeTab: this._activeTab,
                    updLoading: this._updLoading,
                    updSnap: this._updSnap,
                    updError: this._updError,
                    lastCompletedUpdSnap: this._lastCompletedUpdSnap,
                    hwSnap: this._hwSnap,
                    hwError: this._hwError,
                    hwStreamActive: this._hwClient.isStreamActive,
                    hwViaSocket: this._hwClient.isViaSocket,
                });
            }

            destroy() {
                if (this._destroyed)
                    return;
                this._destroyed = true;
                this._hwClient.destroy();
                this._updStream.destroy();
                this._stopClockTick();
                for (const id of [this._updRenderTimerId, this._fitIdleId, this._scrollIdleId]) {
                    if (id)
                        GLib.source_remove(id);
                }
                this._updRenderTimerId = this._fitIdleId = this._scrollIdleId = 0;
                if (this._openStateId) {
                    try { this.menu.disconnect(this._openStateId); } catch {}
                    this._openStateId = 0;
                }
                if (this._dbusExport) {
                    try { this._dbusExport.unexport(); } catch {}
                    this._dbusExport = null;
                }
                for (const ctrl of Object.values(this._tabControllers || {})) {
                    try { ctrl?.destroy?.(); } catch {}
                }
                super.destroy();
            }
        });
        _indicatorClasses.set(UID, AiControlIndicator);
    }

    return new AiControlIndicator(ext);
}
