// AI Fedora Control Center — Unified 3-Tab Top-Bar UI (GNOME Shell 50/51, GJS ES module).
//
// Loader contract: extension.js imports this module with `?v=<buildTag>` and calls:
//     await createIndicator(extension, buildTag) -> PanelMenu.Button instance
//
// Zero background polling when closed:
//   - At startup, reads ~/.cache/ai-control/{updater,hardware}-snapshot.json once from disk.
//   - When opened, streams `ai-control-hw stream --interval-ms 1000` live until closed, and runs
//     `ai-control-updater --check --stream --cleanup deep --no-sudo` only on first open or when
//     stale (> 5 min) or on manual Refresh.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import St from 'gi://St';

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
const UPDATER_TIMEOUT_S = 90;
const HW_CMD_TIMEOUT_S = 20;
const HW_STREAM_INTERVAL_MS = 1000;

const APP_DBUS_PATH = '/io/github/danielmapar/AiControl';
const APP_DBUS_XML = `<node>
  <interface name="io.github.danielmapar.AiControl">
    <method name="Open"/>
  </interface>
</node>`;

const TERMINAL_RUNNER = [
    'bin="$1"; shift',
    '"$bin" "$@"',
    'rc=$?',
    'printf "\\n--- Finished (exit %d). Press Enter to close. ---\\n" "$rc"',
    'read -r _',
    'exit "$rc"',
].join('\n');

const TABS = [
    {
        key: 'updates',
        name: 'Updates',
        iconFile: 'updates-tab-symbolic.svg',
        fallbackIcons: ['software-update-available-symbolic'],
    },
    {
        key: 'hardware',
        name: 'Hardware',
        iconFile: 'hardware-tab-symbolic.svg',
        fallbackIcons: ['sensors-fan-symbolic', 'preferences-system-symbolic'],
    },
    {
        key: 'optimize',
        name: 'Optimize',
        iconFile: 'optimize-tab-symbolic.svg',
        fallbackIcons: ['speedometer-symbolic', 'drive-harddisk-symbolic'],
    },
];

const PANEL_ICON = {
    iconFile: 'ai-control-symbolic.svg',
    fallbackIcons: ['preferences-system-symbolic', 'org.gnome.SystemMonitor-symbolic'],
};

function readJsonFile(path) {
    try {
        if (!GLib.file_test(path, GLib.FileTest.IS_REGULAR))
            return null;
        const [ok, bytes] = GLib.file_get_contents(path);
        if (!ok || !bytes)
            return null;
        const text = new TextDecoder('utf-8').decode(bytes);
        return JSON.parse(text);
    } catch {
        return null;
    }
}

function writeJsonFileAtomic(path, obj) {
    try {
        const dir = GLib.path_get_dirname(path);
        GLib.mkdir_with_parents(dir, 0o755);
        const text = `${JSON.stringify(obj)}\n`;
        GLib.file_set_contents(path, text);
    } catch {
        // Best effort cache write.
    }
}

function findTerminal() {
    for (const term of ['ghostty', 'ptyxis', 'gnome-terminal', 'kitty']) {
        const found = GLib.find_program_in_path(term);
        if (found)
            return {name: term, path: found};
    }
    return null;
}

function removeLeftovers(uuid) {
    try {
        const area = Main.panel?.statusArea;
        if (!area)
            return;
        for (const key of Object.keys(area)) {
            if (key === uuid || key.startsWith('ai-control@')) {
                try {
                    area[key]?.destroy?.();
                } catch {
                    // Ignore already-destroyed actor.
                }
                delete area[key];
            }
        }
    } catch {
        // Ignore in minimal test harnesses.
    }
}

const _indicatorClasses = new Map();

export async function createIndicator(ext, buildTag = '0') {
    const q = `?v=${encodeURIComponent(buildTag)}`;
    const [widgetsMod, updatesMod, optimizeMod, hwMod] = await Promise.all([
        import(`./widgets.js${q}`),
        import(`./tab-updates.js${q}`),
        import(`./tab-optimize.js${q}`),
        import(`./tab-hardware.js${q}`).catch(e => {
            logError(e, 'AI Control: failed to load tab-hardware.js');
            return null;
        }),
    ]);

    const {
        UID, ALIGN, AcProgress, add, clip, fmtAge, fmtBytes, hbox, lbl, loadIcon,
        maxLevel, num, vbox, wrapped,
    } = widgetsMod;

    removeLeftovers(ext?.uuid || 'ai-control@danielmapar');

    let AiControlIndicator = _indicatorClasses.get(UID);
    if (!AiControlIndicator) {
        AiControlIndicator = GObject.registerClass({
            GTypeName: `AiControlIndicator_${UID}`,
        }, class AiControlIndicator extends PanelMenu.Button {
            _init(extension) {
                super._init(0.5, 'AI Fedora Control Center', false);

                this._ext = extension;
                this._destroyed = false;
                this._activeTab = 'updates';

            this._updSnap = readJsonFile(UPDATER_SNAP);
            this._hwSnap = readJsonFile(HW_SNAP);
            this._updLoading = false;
            this._updError = null;
            this._hwStreamActive = false;
            this._hwError = null;
            this._lastUpdFetchMs = this._updSnap ? Date.parse(this._updSnap.timestamp_utc || '') || 0 : 0;

            this._updProc = null;
            this._updCanc = null;
            this._updWatchdogId = 0;

            this._hwProc = null;
            this._hwCanc = null;

            this._clockTimerId = 0;
            this._fitIdleId = 0;
            this._dbusExport = null;

            // --- Top-bar panel button ---
            const panelBox = hbox('ac-panel-box', {y_align: ALIGN.CENTER});
            this._panelIcon = loadIcon(this._ext, PANEL_ICON, 'ac-panel-icon');
            this._panelBadge = new St.Widget({
                style_class: 'ac-panel-badge',
                y_align: ALIGN.START,
                visible: false,
            });
            const iconStack = new St.Widget({
                layout_manager: new Clutter.BinLayout(),
                y_align: ALIGN.CENTER,
            });
            iconStack.add_child(this._panelIcon);
            const badgeWrap = new St.Bin({
                child: this._panelBadge,
                x_expand: true,
                y_expand: true,
                x_align: ALIGN.END,
                y_align: ALIGN.START,
            });
            iconStack.add_child(badgeWrap);
            panelBox.add_child(iconStack);
            this.add_child(panelBox);

            // --- Menu shell (AI Tracker structure) ---
            const menuItem = new PopupMenu.PopupBaseMenuItem({
                reactive: false,
                can_focus: false,
                style_class: 'ac-menu-item',
            });
            this._root = vbox('ac-root ac-updates', {x_expand: true});
            menuItem.add_child(this._root);
            this.menu.addMenuItem(menuItem);

            // 1. Segmented 3-Tab bar (Updates · Hardware · Optimize)
            this._tabsBar = hbox('ac-tabs', {x_expand: true});
            this._tabButtons = {};
            this._tabDots = {};
            for (const t of TABS) {
                const btn = new St.Button({
                    style_class: `ac-tab ac-tab-${t.key}`,
                    toggle_mode: true,
                    checked: t.key === this._activeTab,
                    can_focus: true,
                    x_expand: true,
                });
                const inner = hbox('ac-tab-inner', {x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
                const ico = loadIcon(this._ext, t, 'ac-tab-icon');
                const lab = lbl(t.name, 'ac-tab-label', {y_align: ALIGN.CENTER});
                const dot = new St.Widget({
                    style_class: 'ac-tab-dot',
                    y_align: ALIGN.CENTER,
                    visible: false,
                });
                add(inner, ico, lab, dot);
                btn.set_child(inner);
                btn.connect('clicked', () => this.selectTab(t.key));
                this._tabButtons[t.key] = btn;
                this._tabDots[t.key] = dot;
                this._tabsBar.add_child(btn);
            }
            this._root.add_child(this._tabsBar);

            // 2. Loading shimmer progress strip
            this._progress = new AcProgress('ac-progress ac-updates');
            this._root.add_child(this._progress);

            // 3. Compact live telemetry ribbon (always visible across all 3 tabs)
            this._telemetryRibbon = hbox('ac-telemetry-ribbon', {x_expand: true, y_align: ALIGN.CENTER});
            this._ribCpu = lbl('CPU —', 'ac-rib-pill', {x_expand: true, x_align: ALIGN.CENTER});
            this._ribGpu = lbl('GPU —', 'ac-rib-pill', {x_expand: true, x_align: ALIGN.CENTER});
            this._ribRam = lbl('RAM —', 'ac-rib-pill', {x_expand: true, x_align: ALIGN.CENTER});
            this._ribDisk = lbl('NVMe —', 'ac-rib-pill', {x_expand: true, x_align: ALIGN.CENTER});
            add(this._telemetryRibbon, this._ribCpu, this._ribGpu, this._ribRam, this._ribDisk);
            this._root.add_child(this._telemetryRibbon);

            // 4. Scrollable tab viewport
            this._scroll = new St.ScrollView({
                style_class: 'ac-viewport-scroll',
                hscrollbar_policy: St.PolicyType.NEVER,
                vscrollbar_policy: St.PolicyType.AUTOMATIC,
                overlay_scrollbars: true,
                x_expand: true,
            });
            this._content = vbox('ac-content', {x_expand: true});
            this._scroll.set_child(this._content);
            this._root.add_child(this._scroll);

            // Instantiate the 3 tabs
            const scheduleFit = () => this._scheduleFit();
            this._updatesTab = updatesMod.createUpdatesTab({
                ext: this._ext,
                launchUpdaterTerminal: (args, title) => this._launchUpdaterTerminal(args, title),
                triggerRefresh: force => this.refreshAll(force),
                scheduleFit,
            });

            if (hwMod?.createHardwareTab) {
                this._hardwareTab = hwMod.createHardwareTab({
                    ext: this._ext,
                    uid: UID,
                    runHwCmd: args => this.runHwCmd(args),
                    installDaemon: () => this.installDaemonViaPkexec(),
                    loadIcon: (spec, cls) => loadIcon(this._ext, spec, cls),
                    scheduleFit,
                });
            } else {
                const fallback = vbox('ac-tab-page ac-hardware', {x_expand: true});
                add(fallback, wrapped('Hardware module unavailable — rebuild and reinstall extension.', 'ac-muted'));
                this._hardwareTab = {
                    actor: fallback,
                    applySnapshot() {},
                    badgeLevel() { return 'idle'; },
                    selectSubTab() {},
                    destroy() {},
                };
            }

            this._optimizeTab = optimizeMod.createOptimizeTab({
                ext: this._ext,
                runHwCmd: args => this.runHwCmd(args),
                launchUpdaterTerminal: (args, title) => this._launchUpdaterTerminal(args, title),
                scheduleFit,
            });

            this._tabControllers = {
                updates: this._updatesTab,
                hardware: this._hardwareTab,
                optimize: this._optimizeTab,
            };

            for (const [key, ctrl] of Object.entries(this._tabControllers)) {
                ctrl.actor.visible = key === this._activeTab;
                this._content.add_child(ctrl.actor);
            }

            // 5. Shared AI Tracker footer
            const footer = hbox('ac-footer', {x_expand: true, y_align: ALIGN.CENTER});
            this._footerStatus = lbl('Ready', 'ac-footer-status', {x_expand: true, y_align: ALIGN.CENTER});

            this._quitBtn = new St.Button({
                style_class: 'ac-quit',
                can_focus: true,
                y_align: ALIGN.CENTER,
                accessible_name: 'Quit AI Control Center',
            });
            this._quitBtn.set_child(new St.Icon({icon_name: 'system-shutdown-symbolic', style_class: 'ac-quit-icon'}));
            this._quitBtn.connect('clicked', () => this._quit());

            this._refreshBtn = new St.Button({
                style_class: 'ac-refresh',
                can_focus: true,
                y_align: ALIGN.CENTER,
            });
            const refInner = hbox('ac-refresh-inner', {y_align: ALIGN.CENTER});
            add(refInner,
                new St.Icon({icon_name: 'view-refresh-symbolic', style_class: 'ac-refresh-icon', y_align: ALIGN.CENTER}),
                lbl('Refresh', 'ac-refresh-label', {y_align: ALIGN.CENTER}));
            this._refreshBtn.set_child(refInner);
            this._refreshBtn.connect('clicked', () => this.refreshAll(true));

            add(footer, this._footerStatus, this._quitBtn, this._refreshBtn);
            this._root.add_child(footer);

            // Menu open/close lifecycle (zero background polling when closed!)
            this._openStateId = this.menu.connect('open-state-changed', (_m, isOpen) => {
                if (this._destroyed)
                    return;
                if (isOpen)
                    this._onMenuOpen();
                else
                    this._onMenuClose();
            });

            this._exportDbus();
            this._renderAll();
        }

        // Public for E2E & external navigation
        selectTab(key) {
            if (!this._tabControllers[key])
                return;
            this._activeTab = key;
            for (const [k, btn] of Object.entries(this._tabButtons))
                btn.checked = k === key;
            for (const [k, ctrl] of Object.entries(this._tabControllers))
                ctrl.actor.visible = k === key;

            this._root.style_class = `ac-root ac-${key}`;
            this._progress.style_class = `ac-progress ac-${key}`;
            this._telemetryRibbon.visible = key !== 'hardware';
            this._updateFooter();
            this._scheduleFit();
        }

        getActiveTab() {
            return this._activeTab;
        }

        openMenu() {
            if (this._destroyed)
                return;
            this.menu.open(BoxPointer.PopupAnimation.FULL);
        }

        refreshAll(forceUpdater = true) {
            if (this._destroyed)
                return;
            this._stopHwStream();
            this._startHwStream();
            if (forceUpdater || this._isUpdaterStale())
                this._startUpdaterStream();
        }

        _isUpdaterStale() {
            if (!this._updSnap)
                return true;
            return Date.now() - this._lastUpdFetchMs > UPDATER_STALE_MS;
        }

        _onMenuOpen() {
            this._startHwStream();
            if (this._isUpdaterStale())
                this._startUpdaterStream();
            this._startClockTick();
            this._renderAll();
            this._scheduleFit();
        }

        _onMenuClose() {
            this._stopHwStream();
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
                try {
                    const mon = Main.layoutManager?.primaryMonitor;
                    const maxH = mon ? Math.max(360, Math.round(mon.height * 0.84) - 110) : 720;
                    this._scroll.style = `max-height: ${maxH}px;`;
                } catch {
                    this._scroll.style = 'max-height: 560px;';
                }
                return GLib.SOURCE_REMOVE;
            });
        }

        // ---------------------------------------------------------------------
        // Live Hardware Stream (`ai-control-hw stream`) & One-Shot Commands
        // ---------------------------------------------------------------------
        _startHwStream() {
            if (this._destroyed || this._hwProc)
                return;
            if (!GLib.file_test(HW_BIN, GLib.FileTest.IS_EXECUTABLE)) {
                this._hwError = `Hardware CLI missing at ${HW_BIN}`;
                this._hwStreamActive = false;
                this._renderAll();
                return;
            }

            const canc = new Gio.Cancellable();
            this._hwCanc = canc;
            try {
                const proc = Gio.Subprocess.new(
                    [HW_BIN, 'stream', '--interval-ms', `${HW_STREAM_INTERVAL_MS}`],
                    Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE
                );
                this._hwProc = proc;
                this._hwStreamActive = true;
                this._hwError = null;

                const dis = new Gio.DataInputStream({base_stream: proc.get_stdout_pipe()});
                const readNext = () => {
                    dis.read_line_async(GLib.PRIORITY_DEFAULT, canc, (stream, res) => {
                        if (this._destroyed || canc.is_cancelled() || this._hwProc !== proc)
                            return;
                        try {
                            const [lineBytes] = stream.read_line_finish(res);
                            if (lineBytes === null) {
                                this._hwProc = null;
                                this._hwStreamActive = false;
                                this._updateFooter();
                                return;
                            }
                            const text = new TextDecoder('utf-8').decode(lineBytes).trim();
                            if (text.startsWith('{')) {
                                try {
                                    const parsed = JSON.parse(text);
                                    this._applyHwSnapshot(parsed, false);
                                } catch {
                                    // Ignore partial non-JSON lines.
                                }
                            }
                            readNext();
                        } catch {
                            if (this._hwProc === proc) {
                                this._hwProc = null;
                                this._hwStreamActive = false;
                                this._updateFooter();
                            }
                        }
                    });
                };
                readNext();

                proc.wait_check_async(canc, () => {
                    if (this._hwProc === proc) {
                        this._hwProc = null;
                        this._hwStreamActive = false;
                        if (!this._destroyed)
                            this._updateFooter();
                    }
                });
            } catch (e) {
                this._hwError = clip(e?.message || `${e}`, 120);
                this._hwStreamActive = false;
                this._renderAll();
            }
        }

        _stopHwStream() {
            if (this._hwCanc) {
                try { this._hwCanc.cancel(); } catch {}
                this._hwCanc = null;
            }
            if (this._hwProc) {
                try { this._hwProc.force_exit(); } catch {}
                this._hwProc = null;
            }
            this._hwStreamActive = false;
        }

        runHwCmd(args) {
            return new Promise((resolve, reject) => {
                if (this._destroyed) {
                    reject(new Error('Indicator destroyed'));
                    return;
                }
                if (!GLib.file_test(HW_BIN, GLib.FileTest.IS_EXECUTABLE)) {
                    reject(new Error(`Missing ${HW_BIN}`));
                    return;
                }
                const argv = [HW_BIN, '--json', ...args.map(a => `${a}`)];
                const canc = new Gio.Cancellable();
                let timeoutId = 0;
                try {
                    const proc = Gio.Subprocess.new(
                        argv,
                        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
                    );
                    timeoutId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, HW_CMD_TIMEOUT_S, () => {
                        timeoutId = 0;
                        try { canc.cancel(); } catch {}
                        try { proc.force_exit(); } catch {}
                        return GLib.SOURCE_REMOVE;
                    });
                    proc.communicate_utf8_async(null, canc, (p, res) => {
                        if (timeoutId) {
                            GLib.source_remove(timeoutId);
                            timeoutId = 0;
                        }
                        try {
                            const [, stdout, stderr] = p.communicate_utf8_finish(res);
                            const out = (stdout || '').trim();
                            if (out.startsWith('{')) {
                                const parsed = JSON.parse(out);
                                if (!this._destroyed && (parsed.fans || parsed.power || parsed.sys_metrics))
                                    this._applyHwSnapshot(parsed, true);
                                resolve(parsed);
                                return;
                            }
                            if (p.get_successful()) {
                                resolve({ok: true, output: out});
                            } else {
                                reject(new Error(clip((stderr || out || `exit ${p.get_exit_status()}`).trim(), 160)));
                            }
                        } catch (e) {
                            reject(e);
                        }
                    });
                } catch (e) {
                    if (timeoutId)
                        GLib.source_remove(timeoutId);
                    reject(e);
                }
            });
        }

        installDaemonViaPkexec() {
            return new Promise((resolve, reject) => {
                if (this._destroyed) {
                    reject(new Error('Indicator destroyed'));
                    return;
                }
                if (this._pkexecInFlight) {
                    reject(new Error('Password prompt already open'));
                    return;
                }
                let repoRoot = GLib.build_filenamev([HOME, 'Desktop', 'Workspace', 'ai-fedora-control-center']);
                try {
                    const rrPath = GLib.build_filenamev([this._ext?.path || '', 'repo-root']);
                    if (GLib.file_test(rrPath, GLib.FileTest.IS_REGULAR)) {
                        const [ok, bytes] = GLib.file_get_contents(rrPath);
                        if (ok && bytes) {
                            const txt = new TextDecoder('utf-8').decode(bytes).trim();
                            if (txt)
                                repoRoot = txt;
                        }
                    }
                } catch {}
                const installSh = GLib.build_filenamev([repoRoot, 'install.sh']);
                if (!GLib.file_test(installSh, GLib.FileTest.IS_REGULAR)) {
                    reject(new Error(`install.sh not found at ${installSh}`));
                    return;
                }
                const pkexecBin = GLib.find_program_in_path('pkexec') || '/usr/bin/pkexec';
                this._pkexecInFlight = true;
                try {
                    const proc = Gio.Subprocess.new(
                        [pkexecBin, '/bin/bash', installSh, '--daemon'],
                        Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
                    );
                    proc.communicate_utf8_async(null, null, (p, res) => {
                        this._pkexecInFlight = false;
                        try {
                            const [, stdout, stderr] = p.communicate_utf8_finish(res);
                            if (p.get_successful()) {
                                if (!this._destroyed) {
                                    if (this.menu.isOpen) {
                                        this._stopHwStream();
                                        this._startHwStream();
                                    } else {
                                        this.openMenu();
                                    }
                                }
                                resolve({ok: true, output: (stdout || '').trim()});
                            } else {
                                const code = p.get_exit_status();
                                const msg = code === 126 || code === 127
                                    ? 'Authentication cancelled'
                                    : clip(((stderr || stdout || `exit ${code}`).trim()), 160);
                                reject(new Error(msg));
                            }
                        } catch (e) {
                            reject(e);
                        }
                    });
                } catch (e) {
                    this._pkexecInFlight = false;
                    reject(e);
                }
            });
        }

        _applyHwSnapshot(snap, persistCache = false) {
            if (!snap || typeof snap !== 'object')
                return;
            this._hwSnap = snap;
            this._hwError = snap.error || null;
            if (persistCache)
                writeJsonFileAtomic(HW_SNAP, snap);
            const meta = {streamActive: this._hwStreamActive, lastError: this._hwError};
            if (this._hardwareTab?.applySnapshot)
                this._hardwareTab.applySnapshot(this._hwSnap, meta);
            else
                this._hardwareTab?.updateSnapshot?.(this._hwSnap, this._hwStreamActive, this._hwError);
            this._optimizeTab?.updateHwSnapshot(this._hwSnap);
            this._updateRibbon();
            this._updateBadges();
            this._updateFooter();
        }

        // ---------------------------------------------------------------------
        // Progressive Rust Updater Stream (`ai-control-updater --check --stream`)
        // ---------------------------------------------------------------------
        _startUpdaterStream() {
            if (this._destroyed)
                return;
            this._stopUpdaterStream();

            if (!GLib.file_test(UPDATER_BIN, GLib.FileTest.IS_EXECUTABLE)) {
                this._updError = `Updater binary missing at ${UPDATER_BIN}`;
                this._updLoading = false;
                this._renderAll();
                return;
            }

            const canc = new Gio.Cancellable();
            this._updCanc = canc;
            this._updLoading = true;
            this._updError = null;
            this._progress.setActive(true);
            this._refreshBtn.reactive = false;
            this._updateFooter();

            try {
                const proc = Gio.Subprocess.new(
                    [UPDATER_BIN, '--check', '--stream', '--cleanup', 'deep', '--no-sudo'],
                    Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE
                );
                this._updProc = proc;

                this._updWatchdogId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, UPDATER_TIMEOUT_S, () => {
                    this._updWatchdogId = 0;
                    if (this._updProc === proc) {
                        this._updError = 'Update check timed out';
                        this._stopUpdaterStream();
                        this._renderAll();
                    }
                    return GLib.SOURCE_REMOVE;
                });

                const dis = new Gio.DataInputStream({base_stream: proc.get_stdout_pipe()});
                let gotFrame = false;
                let exitedOk = true;
                const readNext = () => {
                    dis.read_line_async(GLib.PRIORITY_DEFAULT, canc, (stream, res) => {
                        if (this._destroyed || canc.is_cancelled() || this._updProc !== proc)
                            return;
                        try {
                            const [lineBytes] = stream.read_line_finish(res);
                            if (lineBytes === null) {
                                if (!gotFrame && !this._updSnap)
                                    this._updError = exitedOk ? 'Updater check returned no output' : 'Updater check exited with an error';
                                this._finishUpdaterStream(proc);
                                return;
                            }
                            const text = new TextDecoder('utf-8').decode(lineBytes).trim();
                            if (text.startsWith('{')) {
                                try {
                                    const parsed = JSON.parse(text);
                                    gotFrame = true;
                                    this._updSnap = parsed;
                                    this._lastUpdFetchMs = Date.now();
                                    this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, null);
                                    this._optimizeTab.updateUpdaterSnapshot(this._updSnap);
                                    this._updateRibbon();
                                    this._updateBadges();
                                    this._updateFooter();
                                    this._scheduleFit();
                                } catch {
                                    // Ignore malformed frame.
                                }
                            }
                            readNext();
                        } catch {
                            this._finishUpdaterStream(proc);
                        }
                    });
                };
                readNext();

                // Reap child without racing stdout pipe EOF (EOF finishes the stream cleanly).
                proc.wait_check_async(canc, (p, res) => {
                    try {
                        exitedOk = p.wait_check_finish(res);
                    } catch {
                        exitedOk = false;
                    }
                });
            } catch (e) {
                this._updError = clip(e?.message || `${e}`, 140);
                this._updLoading = false;
                this._progress.setActive(false);
                this._refreshBtn.reactive = true;
                this._renderAll();
            }
        }

        _finishUpdaterStream(proc) {
            if (this._updProc !== proc)
                return;
            if (this._updWatchdogId) {
                GLib.source_remove(this._updWatchdogId);
                this._updWatchdogId = 0;
            }
            this._updProc = null;
            this._updCanc = null;
            this._updLoading = false;
            if (!this._destroyed) {
                this._progress.setActive(false);
                this._refreshBtn.reactive = true;
                if (this._updSnap)
                    writeJsonFileAtomic(UPDATER_SNAP, this._updSnap);
                this._renderAll();
            }
        }

        _stopUpdaterStream() {
            if (this._updWatchdogId) {
                GLib.source_remove(this._updWatchdogId);
                this._updWatchdogId = 0;
            }
            if (this._updCanc) {
                try { this._updCanc.cancel(); } catch {}
                this._updCanc = null;
            }
            if (this._updProc) {
                try { this._updProc.force_exit(); } catch {}
                this._updProc = null;
            }
            this._updLoading = false;
            if (!this._destroyed) {
                this._progress.setActive(false);
                this._refreshBtn.reactive = true;
            }
        }

        // ---------------------------------------------------------------------
        // Safe Terminal Launcher (Ghostty / Ptyxis / GNOME Terminal / Kitty)
        // ---------------------------------------------------------------------
        _launchUpdaterTerminal(extraArgs, title = 'AI Fedora Control Center') {
            if (this._destroyed)
                return;
            const term = findTerminal();
            if (!term) {
                this._updError = 'No terminal found (install ghostty, ptyxis, or gnome-terminal).';
                this._updateFooter();
                return;
            }
            const runnerArgs = ['bash', '-c', TERMINAL_RUNNER, '_', UPDATER_BIN, ...extraArgs];
            let argv;
            if (term.name === 'ghostty')
                argv = [term.path, `--title=${title}`, '-e', ...runnerArgs];
            else if (term.name === 'ptyxis')
                argv = [term.path, '--new-window', '--', ...runnerArgs];
            else if (term.name === 'gnome-terminal')
                argv = [term.path, '--title', title, '--', ...runnerArgs];
            else
                argv = [term.path, '--title', title, ...runnerArgs];

            try {
                const proc = Gio.Subprocess.new(argv, Gio.SubprocessFlags.NONE);
                this.menu.close(BoxPointer.PopupAnimation.FADE);
                proc.wait_async(null, () => {
                    if (!this._destroyed) {
                        this._lastUpdFetchMs = 0;
                        if (this.menu.isOpen)
                            this._startUpdaterStream();
                    }
                });
            } catch (e) {
                this._updError = clip(`Failed to launch ${term.name}: ${e?.message || e}`, 140);
                this._updateFooter();
            }
        }

        // ---------------------------------------------------------------------
        // Render Ribbon, Badges & Footer
        // ---------------------------------------------------------------------
        _renderAll() {
            if (this._destroyed)
                return;
            this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError);
            const meta = {streamActive: this._hwStreamActive, lastError: this._hwError};
            if (this._hardwareTab?.applySnapshot)
                this._hardwareTab.applySnapshot(this._hwSnap, meta);
            else
                this._hardwareTab?.updateSnapshot?.(this._hwSnap, this._hwStreamActive, this._hwError);
            this._optimizeTab.updateUpdaterSnapshot(this._updSnap);
            this._optimizeTab.updateHwSnapshot(this._hwSnap);
            this._updateRibbon();
            this._updateBadges();
            this._updateFooter();
        }

        _updateRibbon() {
            const hw = this._hwSnap;
            const cpuT = num(hw?.cpu_temp_c ?? hw?.power?.cpu_temp_c ?? hw?.temps?.cpu_package_c);
            const cpuW = num(hw?.power?.cpu_watts_live ?? hw?.power?.cpu_power_w ?? hw?.power?.package_watts);
            this._ribCpu.text = Number.isFinite(cpuT)
                ? `CPU ${Math.round(cpuT)}°C${Number.isFinite(cpuW) ? ` · ${Math.round(cpuW)}W` : ''}`
                : 'CPU —';

            const gpuT = num(hw?.gpu_temp_c ?? hw?.power?.gpu_temp_c ?? hw?.temps?.gpu_c);
            const gpuW = num(hw?.power?.gpu_watts_live ?? hw?.power?.gpu_power_w ?? hw?.power?.gpu_watts);
            this._ribGpu.text = Number.isFinite(gpuT)
                ? `GPU ${Math.round(gpuT)}°C${Number.isFinite(gpuW) ? ` · ${Math.round(gpuW)}W` : ''}`
                : 'GPU —';

            const m = hw?.sys_metrics || hw?.system_perf;
            const mTot = num(m?.mem_total_mib);
            const mUsed = num(m?.mem_used_mib);
            this._ribRam.text = mTot > 0
                ? `RAM ${Math.round((mUsed / mTot) * 100)}%`
                : 'RAM —';

            const d = this._updSnap?.disk_after || this._updSnap?.disk_before;
            const avail = Number(d?.root_avail_bytes || d?.root?.avail_bytes || 0);
            this._ribDisk.text = avail > 0
                ? `NVMe ${fmtBytes(avail)}`
                : 'NVMe —';
        }

        _updateBadges() {
            const hwLv = this._hardwareTab?.badgeLevel
                ? this._hardwareTab.badgeLevel(this._hwSnap)
                : (this._hardwareTab?.getBadgeLevel?.(this._hwSnap) || 'idle');
            const levels = {
                updates: this._updatesTab.getBadgeLevel(this._updSnap),
                hardware: hwLv,
                optimize: this._optimizeTab.getBadgeLevel(this._updSnap, this._hwSnap),
            };
            for (const [key, lv] of Object.entries(levels)) {
                const dot = this._tabDots[key];
                if (!dot)
                    continue;
                dot.visible = lv === 'warn' || lv === 'bad' || lv === 'cyan';
                dot.style_class = `ac-tab-dot ac-level-${lv}`;
            }
            const overall = maxLevel(levels.updates, levels.hardware, levels.optimize);
            this._panelBadge.visible = overall === 'warn' || overall === 'bad' || overall === 'cyan';
            this._panelBadge.style_class = `ac-panel-badge ac-level-${overall}`;
        }

        _updateFooter() {
            if (this._updLoading) {
                const done = (this._updSnap?.results?.length ?? this._updSnap?.tasks?.length) || 0;
                const left = this._updSnap?.pending?.length || 0;
                const tot = done + left;
                this._footerStatus.text = tot > 0 ? `Scanning ${done}/${tot}…` : 'Scanning system…';
                this._footerStatus.style_class = 'ac-footer-status ac-footer-busy';
                return;
            }
            if (this._activeTab === 'hardware') {
                if (this._hwError) {
                    this._footerStatus.text = clip(this._hwError, 44);
                    this._footerStatus.style_class = 'ac-footer-status ac-footer-warn';
                } else if (this._hwStreamActive) {
                    this._footerStatus.text = this._hwSnap?.daemon_connected ? 'Live · 1 Hz daemon' : 'Live · read-only';
                    this._footerStatus.style_class = 'ac-footer-status ac-footer-ok';
                } else {
                    this._footerStatus.text = this._hwSnap ? 'Cached hardware snapshot' : 'Hardware idle';
                    this._footerStatus.style_class = 'ac-footer-status';
                }
                return;
            }
            if (this._updError) {
                this._footerStatus.text = clip(this._updError, 44);
                this._footerStatus.style_class = 'ac-footer-status ac-footer-warn';
                return;
            }
            const age = this._updSnap?.timestamp_utc ? fmtAge(this._updSnap.timestamp_utc) : 'not scanned';
            this._footerStatus.text = `Checked ${age}`;
            this._footerStatus.style_class = 'ac-footer-status';
        }

        // ---------------------------------------------------------------------
        // D-Bus Export & Clean Teardown
        // ---------------------------------------------------------------------
        _exportDbus() {
            try {
                const impl = {
                    Open: () => this.openMenu(),
                };
                this._dbusExport = Gio.DBusExportedObject.wrapJSObject(APP_DBUS_XML, impl);
                this._dbusExport.export(Gio.DBus.session, APP_DBUS_PATH);
            } catch (e) {
                logError(e, 'AI Control: D-Bus export failed');
                this._dbusExport = null;
            }
        }

        _quit() {
            this.menu.close(BoxPointer.PopupAnimation.NONE);
            try {
                const uuid = this._ext?.uuid || 'ai-control@danielmapar';
                Main.extensionManager?.disableExtension?.(uuid);
            } catch {
                // Ignored in sandboxed harness.
            }
        }

        destroy() {
            if (this._destroyed)
                return;
            this._destroyed = true;
            this._stopHwStream();
            this._stopUpdaterStream();
            this._stopClockTick();
            if (this._fitIdleId) {
                GLib.source_remove(this._fitIdleId);
                this._fitIdleId = 0;
            }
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
