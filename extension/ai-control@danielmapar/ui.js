// AI Fedora Control Center — Unified 3-Tab Top-Bar UI (GNOME Shell 50/51, GJS ES module).
//
// Loader contract: extension.js imports this module with `?v=<buildTag>` and calls:
//     await createIndicator(extension, buildTag) -> PanelMenu.Button instance
//
// Fast & calm architecture:
//   - Direct async Unix socket IPC (`Gio.SocketClient` -> `/run/ai-control/daemon.sock`) for
//     zero-fork live streaming and sub-millisecond hardware commands, with automatic fallback to
//     `ai-control-hw` when running in mocked E2E (`AC_LIVE=0`) or when daemon is absent.
//   - Zero background polling when closed; async cache persistence (never blocking compositor).
//   - Only renders the visible tab on steady frames; debounces updater NDJSON bursts to 80 ms.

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
const DEFAULT_SOCKET = '/run/ai-control/daemon.sock';

const UPDATER_STALE_MS = 5 * 60 * 1000;
const UPDATER_TIMEOUT_S = 90;
const UPDATER_RENDER_DEBOUNCE_MS = 80;
const HW_CMD_TIMEOUT_S = 20;
const HW_STREAM_INTERVAL_MS = 1000;
const HW_RECONNECT_MS = 1000;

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

const TEXT_DECODER = new TextDecoder('utf-8');
const TEXT_ENCODER = new TextEncoder();

function readJsonFile(path) {
    try {
        if (!GLib.file_test(path, GLib.FileTest.IS_REGULAR))
            return null;
        const [ok, bytes] = GLib.file_get_contents(path);
        if (!ok || !bytes)
            return null;
        return JSON.parse(TEXT_DECODER.decode(bytes));
    } catch {
        return null;
    }
}

function writeJsonFileAsync(path, obj) {
    try {
        const dir = GLib.path_get_dirname(path);
        GLib.mkdir_with_parents(dir, 0o755);
        const bytes = new GLib.Bytes(TEXT_ENCODER.encode(`${JSON.stringify(obj)}\n`));
        const file = Gio.File.new_for_path(path);
        file.replace_contents_bytes_async(
            bytes,
            null,
            false,
            Gio.FileCreateFlags.REPLACE_DESTINATION,
            null,
            (f, res) => {
                try {
                    f.replace_contents_finish(res);
                } catch {
                    // Best-effort cache write.
                }
            }
        );
    } catch {
        // Best-effort cache write.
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

function resolveSocketPath() {
    if (GLib.getenv('AC_LIVE') === '0' || GLib.getenv('AI_CONTROL_NO_SOCKET') === '1')
        return null;
    const sock = GLib.getenv('AI_CONTROL_SOCKET') || DEFAULT_SOCKET;
    return GLib.file_test(sock, GLib.FileTest.EXISTS) ? sock : null;
}

function parseBoolArg(raw) {
    const s = `${raw ?? ''}`.trim().toLowerCase();
    return s === 'on' || s === 'true' || s === '1' || s === 'yes';
}

function translateHwArgsToRequest(args) {
    const list = args.map(a => `${a}`);
    if (list.length === 0)
        return {cmd: 'get_state'};
    const cmd = list[0];
    switch (cmd) {
    case 'ping':
        return {cmd: 'ping'};
    case 'status':
        return {cmd: 'get_state'};
    case 'auto-all':
        return {cmd: 'set_all_fans', mode: 'auto'};
    case 'max-all':
        return {cmd: 'set_all_fans', mode: 'max'};
    case 'boost-all': {
        const isRaw = list.includes('--raw');
        const v = Number.parseInt(list[1], 10);
        if (!Number.isFinite(v))
            return null;
        return isRaw
            ? {cmd: 'set_all_fans', mode: 'boost', boost_raw: Math.max(0, Math.min(255, v))}
            : {cmd: 'set_all_fans', mode: 'boost', boost_pct: Math.max(0, Math.min(100, v))};
    }
    case 'fan': {
        const fan = Number.parseInt(list[1], 10);
        const mode = list[2];
        if (!Number.isFinite(fan) || !mode)
            return null;
        if (mode === 'auto' || mode === 'max')
            return {cmd: 'set_fan', fan, mode};
        if (mode === 'boost') {
            const isRaw = list.includes('--raw');
            const v = Number.parseInt(list[3], 10);
            if (!Number.isFinite(v))
                return null;
            return isRaw
                ? {cmd: 'set_fan', fan, mode: 'boost', boost_raw: Math.max(0, Math.min(255, v))}
                : {cmd: 'set_fan', fan, mode: 'boost', boost_pct: Math.max(0, Math.min(100, v))};
        }
        if (mode === 'rpm') {
            const rpm = Number.parseInt(list[3], 10);
            if (!Number.isFinite(rpm))
                return null;
            return {cmd: 'set_fan', fan, mode: 'rpm', target_rpm: Math.max(0, rpm)};
        }
        return null;
    }
    case 'temp-cap': {
        const raw = (list[1] || 'off').toLowerCase().replace(/[°c]/g, '');
        if (raw === 'off' || raw === 'none' || raw === 'auto' || raw === '0')
            return {cmd: 'set_temp_cap', max_temp_c: null};
        const c = Number.parseInt(raw, 10);
        if (!Number.isFinite(c))
            return null;
        return {cmd: 'set_temp_cap', max_temp_c: c};
    }
    case 'profile': {
        const p = list[1];
        if (!p)
            return null;
        return {cmd: 'set_profile', profile: p === 'auto' || p === 'none' ? null : p};
    }
    case 'power': {
        const field = list[1];
        const rawVal = list[2];
        if (!field || rawVal === undefined)
            return null;
        let value;
        if (rawVal === 'auto' || rawVal === 'none' || rawVal === 'null')
            value = null;
        else if (field === 'max_temp_c')
            value = rawVal.toLowerCase() === 'off' ? null : Number.parseInt(rawVal, 10);
        else if (field === 'turbo_enabled' || field === 'hwp_dynamic_boost')
            value = parseBoolArg(rawVal);
        else if (field === 'cpu_pl1_w' || field === 'cpu_pl2_w' || field === 'gpu_limit_w' || field === 'tcc_offset_c')
            value = Number.parseInt(rawVal, 10);
        else
            value = rawVal;
        return {cmd: 'set_power_field', field, value};
    }
    case 'uncap':
        return {cmd: 'uncap_max_watts'};
    case 'stock':
        return {cmd: 'reset_power_stock'};
    case 'optimize': {
        const action = list[1] || 'apply';
        return {cmd: 'optimize', action};
    }
    case 'light':
    case 'lights': {
        const sub = list[1];
        if (sub === 'set' || sub === 'color')
            return {cmd: 'light', op: 'set_color', color: list[2] || 'cyan'};
        if (sub === 'mode') {
            const req = {cmd: 'light', op: 'set_mode', mode: list[2] || 'static'};
            if (list[3])
                req.color1 = list[3];
            if (list[4])
                req.color2 = list[4];
            return req;
        }
        if (sub === 'brightness')
            return {cmd: 'light', op: 'set_brightness', brightness: Number.parseInt(list[2], 10) || 0};
        if (sub === 'speed')
            return {cmd: 'light', op: 'set_speed', speed: Number.parseInt(list[2], 10) || 50};
        if (sub === 'zone')
            return {cmd: 'light', op: 'set_zone', zone: list[2] || 'all', on: parseBoolArg(list[3])};
        if (sub === 'off')
            return {cmd: 'light', op: 'stealth_off'};
        if (sub === 'on')
            return {cmd: 'light', op: 'all_on'};
        return null;
    }
    default:
        return null;
    }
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
        UID, ALIGN, AcProgress, add, clip, fmtAge, hbox, lbl, loadIcon,
        maxLevel, vbox, wrapped,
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

                const cachedUpd = readJsonFile(UPDATER_SNAP);
                const cachedHw = readJsonFile(HW_SNAP);
                this._lastCompletedUpdSnap = cachedUpd && (!cachedUpd.pending || cachedUpd.pending.length === 0)
                    ? cachedUpd : null;
                this._updSnap = this._lastCompletedUpdSnap;
                this._hwSnap = cachedHw && cachedHw.ok !== false ? cachedHw : null;

                this._updLoading = false;
                this._updError = null;
                this._hwStreamActive = false;
                this._hwError = null;
                this._hwViaSocket = false;
                this._lastUpdFetchMs = this._lastCompletedUpdSnap
                    ? Date.parse(this._lastCompletedUpdSnap.timestamp_utc || '') || 0 : 0;

                this._updProc = null;
                this._updCanc = null;
                this._updWatchdogId = 0;
                this._updRenderTimerId = 0;

                this._hwProc = null;
                this._hwConn = null;
                this._hwCanc = null;
                this._hwReconnectId = 0;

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

                // --- Menu shell ---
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

                // 3. Scrollable tab viewport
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

                // 4. Clean shared footer (status + Refresh — no alarming power icon)
                const footer = hbox('ac-footer', {x_expand: true, y_align: ALIGN.CENTER});
                this._footerStatus = lbl('Ready', 'ac-footer-status', {x_expand: true, y_align: ALIGN.CENTER});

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

                add(footer, this._footerStatus, this._refreshBtn);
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
                this._renderActiveTab();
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
                if (!this._lastCompletedUpdSnap)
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
                        const maxH = mon ? Math.max(380, Math.round(mon.height * 0.84) - 96) : 740;
                        this._scroll.style = `max-height: ${maxH}px;`;
                    } catch {
                        this._scroll.style = 'max-height: 580px;';
                    }
                    return GLib.SOURCE_REMOVE;
                });
            }

            // ---------------------------------------------------------------------
            // Direct Async Unix Socket IPC + Automatic CLI Fallback
            // ---------------------------------------------------------------------
            _startHwStream() {
                if (this._destroyed || this._hwConn || this._hwProc)
                    return;
                if (this._hwReconnectId) {
                    GLib.source_remove(this._hwReconnectId);
                    this._hwReconnectId = 0;
                }
                const sockPath = resolveSocketPath();
                if (sockPath)
                    this._startHwSocketStream(sockPath);
                else
                    this._startHwProcStream();
            }

            _scheduleHwReconnect() {
                if (this._destroyed || !this.menu.isOpen || this._hwReconnectId)
                    return;
                this._hwReconnectId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, HW_RECONNECT_MS, () => {
                    this._hwReconnectId = 0;
                    if (!this._destroyed && this.menu.isOpen && !this._hwConn && !this._hwProc)
                        this._startHwStream();
                    return GLib.SOURCE_REMOVE;
                });
            }

            _startHwSocketStream(sockPath) {
                const canc = new Gio.Cancellable();
                this._hwCanc = canc;
                const client = new Gio.SocketClient();
                const addr = Gio.UnixSocketAddress.new(sockPath);

                client.connect_async(addr, canc, (c, res) => {
                    if (this._destroyed || canc.is_cancelled() || this._hwCanc !== canc)
                        return;
                    let conn;
                    try {
                        conn = c.connect_finish(res);
                    } catch {
                        if (this._hwCanc === canc) {
                            this._hwCanc = null;
                            this._startHwProcStream();
                        }
                        return;
                    }
                    this._hwConn = conn;
                    this._hwViaSocket = true;
                    this._hwStreamActive = true;
                    this._hwError = null;

                    const reqBytes = TEXT_ENCODER.encode(
                        `${JSON.stringify({cmd: 'subscribe', interval_ms: HW_STREAM_INTERVAL_MS})}\n`
                    );
                    const out = conn.get_output_stream();
                    out.write_all_async(reqBytes, GLib.PRIORITY_DEFAULT, canc, (os, wRes) => {
                        if (this._destroyed || canc.is_cancelled() || this._hwConn !== conn)
                            return;
                        try {
                            os.write_all_finish(wRes);
                        } catch {
                            this._closeHwConn(conn, true);
                            return;
                        }
                        const dis = new Gio.DataInputStream({base_stream: conn.get_input_stream()});
                        const readNext = () => {
                            dis.read_line_async(GLib.PRIORITY_DEFAULT, canc, (stream, rRes) => {
                                if (this._destroyed || canc.is_cancelled() || this._hwConn !== conn)
                                    return;
                                try {
                                    const [lineBytes] = stream.read_line_finish(rRes);
                                    if (lineBytes === null) {
                                        this._closeHwConn(conn, true);
                                        return;
                                    }
                                    const text = TEXT_DECODER.decode(lineBytes).trim();
                                    if (text.startsWith('{')) {
                                        try {
                                            this._applyHwSnapshot(JSON.parse(text), false);
                                        } catch {
                                            // Ignore partial line.
                                        }
                                    }
                                    readNext();
                                } catch {
                                    this._closeHwConn(conn, true);
                                }
                            });
                        };
                        readNext();
                    });
                });
            }

            _closeHwConn(conn, shouldReconnect) {
                if (this._hwConn === conn) {
                    try { conn.close(null); } catch {}
                    this._hwConn = null;
                    this._hwStreamActive = false;
                    this._hwViaSocket = false;
                    if (!this._destroyed) {
                        this._updateFooter();
                        if (shouldReconnect)
                            this._scheduleHwReconnect();
                    }
                }
            }

            _startHwProcStream() {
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
                    this._hwViaSocket = false;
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
                                    this._scheduleHwReconnect();
                                    return;
                                }
                                const text = TEXT_DECODER.decode(lineBytes).trim();
                                if (text.startsWith('{')) {
                                    try {
                                        this._applyHwSnapshot(JSON.parse(text), false);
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
                                    this._scheduleHwReconnect();
                                }
                            }
                        });
                    };
                    readNext();

                    proc.wait_check_async(canc, () => {
                        if (this._hwProc === proc) {
                            this._hwProc = null;
                            this._hwStreamActive = false;
                            if (!this._destroyed) {
                                this._updateFooter();
                                this._scheduleHwReconnect();
                            }
                        }
                    });
                } catch (e) {
                    this._hwError = clip(e?.message || `${e}`, 120);
                    this._hwStreamActive = false;
                    this._renderAll();
                }
            }

            _stopHwStream() {
                if (this._hwReconnectId) {
                    GLib.source_remove(this._hwReconnectId);
                    this._hwReconnectId = 0;
                }
                if (this._hwCanc) {
                    try { this._hwCanc.cancel(); } catch {}
                    this._hwCanc = null;
                }
                if (this._hwConn) {
                    try { this._hwConn.close(null); } catch {}
                    this._hwConn = null;
                }
                if (this._hwProc) {
                    try { this._hwProc.force_exit(); } catch {}
                    this._hwProc = null;
                }
                this._hwStreamActive = false;
                this._hwViaSocket = false;
            }

            _sendSocketRequest(sockPath, reqObj) {
                return new Promise((resolve, reject) => {
                    const canc = new Gio.Cancellable();
                    let timeoutId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, HW_CMD_TIMEOUT_S, () => {
                        timeoutId = 0;
                        try { canc.cancel(); } catch {}
                        return GLib.SOURCE_REMOVE;
                    });
                    const finish = (err, val) => {
                        if (timeoutId) {
                            GLib.source_remove(timeoutId);
                            timeoutId = 0;
                        }
                        if (err)
                            reject(err);
                        else
                            resolve(val);
                    };

                    const client = new Gio.SocketClient();
                    const addr = Gio.UnixSocketAddress.new(sockPath);
                    client.connect_async(addr, canc, (c, res) => {
                        let conn;
                        try {
                            conn = c.connect_finish(res);
                        } catch (e) {
                            finish(e);
                            return;
                        }
                        const payload = TEXT_ENCODER.encode(`${JSON.stringify(reqObj)}\n`);
                        conn.get_output_stream().write_all_async(payload, GLib.PRIORITY_DEFAULT, canc, (os, wRes) => {
                            try {
                                os.write_all_finish(wRes);
                            } catch (e) {
                                try { conn.close(null); } catch {}
                                finish(e);
                                return;
                            }
                            const dis = new Gio.DataInputStream({base_stream: conn.get_input_stream()});
                            dis.read_line_async(GLib.PRIORITY_DEFAULT, canc, (stream, rRes) => {
                                try {
                                    const [lineBytes] = stream.read_line_finish(rRes);
                                    try { conn.close(null); } catch {}
                                    if (!lineBytes) {
                                        finish(new Error('Empty reply from ai-controld'));
                                        return;
                                    }
                                    const parsed = JSON.parse(TEXT_DECODER.decode(lineBytes).trim());
                                    finish(null, parsed);
                                } catch (e) {
                                    try { conn.close(null); } catch {}
                                    finish(e);
                                }
                            });
                        });
                    });
                });
            }

            runHwCmd(args) {
                if (this._destroyed)
                    return Promise.reject(new Error('Indicator destroyed'));

                const sockPath = resolveSocketPath();
                const reqObj = sockPath ? translateHwArgsToRequest(args) : null;
                if (sockPath && reqObj) {
                    return this._sendSocketRequest(sockPath, reqObj).then(parsed => {
                        if (!this._destroyed && (parsed.fans || parsed.power || parsed.sys_metrics))
                            this._applyHwSnapshot(parsed, parsed.ok !== false);
                        return parsed;
                    }).catch(() => this._runHwCmdSubprocess(args));
                }
                return this._runHwCmdSubprocess(args);
            }

            _runHwCmdSubprocess(args) {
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
                                        this._applyHwSnapshot(parsed, parsed.ok !== false);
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
                                const txt = TEXT_DECODER.decode(bytes).trim();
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
                if (persistCache && snap.ok !== false)
                    writeJsonFileAsync(HW_SNAP, snap);

                if (this._activeTab === 'hardware') {
                    const meta = {streamActive: this._hwStreamActive, lastError: this._hwError};
                    if (this._hardwareTab?.applySnapshot)
                        this._hardwareTab.applySnapshot(this._hwSnap, meta);
                    else
                        this._hardwareTab?.updateSnapshot?.(this._hwSnap, this._hwStreamActive, this._hwError);
                } else if (this._activeTab === 'optimize') {
                    this._optimizeTab?.updateHwSnapshot(this._hwSnap);
                }
                this._updateBadges();
                this._updateFooter();
            }

            // ---------------------------------------------------------------------
            // Progressive Rust Updater Stream (`ai-control-updater --check --stream`)
            // ---------------------------------------------------------------------
            _scheduleUpdRender(immediate = false) {
                if (this._destroyed)
                    return;
                const flush = () => {
                    this._updRenderTimerId = 0;
                    if (this._destroyed)
                        return;
                    if (this._activeTab === 'updates')
                        this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError);
                    else if (this._activeTab === 'optimize')
                        this._optimizeTab.updateUpdaterSnapshot(this._updSnap);
                    this._updateBadges();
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
                    this._updRenderTimerId = GLib.timeout_add(
                        GLib.PRIORITY_DEFAULT_IDLE,
                        UPDATER_RENDER_DEBOUNCE_MS,
                        () => {
                            flush();
                            return GLib.SOURCE_REMOVE;
                        }
                    );
                }
            }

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
                                    if (!gotFrame && !this._lastCompletedUpdSnap) {
                                        this._updError = exitedOk
                                            ? 'Updater check returned no output'
                                            : 'Updater check exited with an error';
                                    }
                                    this._finishUpdaterStream(proc);
                                    return;
                                }
                                const text = TEXT_DECODER.decode(lineBytes).trim();
                                if (text.startsWith('{')) {
                                    try {
                                        const parsed = JSON.parse(text);
                                        gotFrame = true;
                                        this._updSnap = parsed;
                                        const isComplete = !parsed.pending || parsed.pending.length === 0;
                                        if (isComplete) {
                                            this._lastCompletedUpdSnap = parsed;
                                            this._lastUpdFetchMs = Date.now();
                                        }
                                        this._scheduleUpdRender(isComplete);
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
                if (this._updRenderTimerId) {
                    GLib.source_remove(this._updRenderTimerId);
                    this._updRenderTimerId = 0;
                }
                this._updProc = null;
                this._updCanc = null;
                this._updLoading = false;
                if (!this._destroyed) {
                    this._progress.setActive(false);
                    this._refreshBtn.reactive = true;
                    const done = this._updSnap && (!this._updSnap.pending || this._updSnap.pending.length === 0);
                    if (done) {
                        this._lastCompletedUpdSnap = this._updSnap;
                        this._lastUpdFetchMs = Date.now();
                        writeJsonFileAsync(UPDATER_SNAP, this._updSnap);
                    } else if (this._lastCompletedUpdSnap) {
                        this._updSnap = this._lastCompletedUpdSnap;
                    }
                    this._renderAll();
                }
            }

            _stopUpdaterStream() {
                if (this._updWatchdogId) {
                    GLib.source_remove(this._updWatchdogId);
                    this._updWatchdogId = 0;
                }
                if (this._updRenderTimerId) {
                    GLib.source_remove(this._updRenderTimerId);
                    this._updRenderTimerId = 0;
                }
                if (this._updCanc) {
                    try { this._updCanc.cancel(); } catch {}
                    this._updCanc = null;
                }
                if (this._updProc) {
                    try { this._updProc.force_exit(); } catch {}
                    this._updProc = null;
                }
                const wasLoading = this._updLoading;
                this._updLoading = false;
                if (wasLoading && this._updSnap?.pending?.length > 0)
                    this._updSnap = this._lastCompletedUpdSnap;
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
                else
                    argv = [term.path, '--title', title, '--', ...runnerArgs];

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
            // Render Active Tab, Badges & Footer
            // ---------------------------------------------------------------------
            _renderActiveTab() {
                if (this._destroyed)
                    return;
                if (this._activeTab === 'updates') {
                    this._updatesTab.updateSnapshot(this._updSnap, this._updLoading, this._updError);
                } else if (this._activeTab === 'hardware') {
                    const meta = {streamActive: this._hwStreamActive, lastError: this._hwError};
                    if (this._hardwareTab?.applySnapshot)
                        this._hardwareTab.applySnapshot(this._hwSnap, meta);
                    else
                        this._hardwareTab?.updateSnapshot?.(this._hwSnap, this._hwStreamActive, this._hwError);
                } else if (this._activeTab === 'optimize') {
                    this._optimizeTab.updateUpdaterSnapshot(this._updSnap);
                    this._optimizeTab.updateHwSnapshot(this._hwSnap);
                }
            }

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
                this._updateBadges();
                this._updateFooter();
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
                    this._footerStatus.text = tot > 0 ? `Checking ${done} of ${tot}…` : 'Checking for updates…';
                    this._footerStatus.style_class = 'ac-footer-status ac-footer-busy';
                    return;
                }
                if (this._activeTab === 'hardware') {
                    if (this._hwError) {
                        this._footerStatus.text = clip(this._hwError, 46);
                        this._footerStatus.style_class = 'ac-footer-status ac-footer-warn';
                    } else if (this._hwStreamActive) {
                        const mode = this._hwSnap?.daemon_connected
                            ? (this._hwViaSocket ? 'Live · Direct socket' : 'Live · Daemon')
                            : 'Live · Read-only';
                        this._footerStatus.text = mode;
                        this._footerStatus.style_class = 'ac-footer-status ac-footer-ok';
                    } else {
                        this._footerStatus.text = this._hwSnap ? 'Cached snapshot' : 'Hardware idle';
                        this._footerStatus.style_class = 'ac-footer-status';
                    }
                    return;
                }
                if (this._updError) {
                    this._footerStatus.text = clip(this._updError, 46);
                    this._footerStatus.style_class = 'ac-footer-status ac-footer-warn';
                    return;
                }
                const age = this._lastCompletedUpdSnap?.timestamp_utc
                    ? fmtAge(this._lastCompletedUpdSnap.timestamp_utc)
                    : 'not checked yet';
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
