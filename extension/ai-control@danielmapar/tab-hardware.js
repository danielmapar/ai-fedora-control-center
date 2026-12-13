// AI Control Center — Tab 2: Hardware Coordinator (Cooling, Performance, AlienFX Lighting).
// Zero static sibling imports: receives widgets, presentation, dragMod, dragBarMod, and sub-tab
// factories from ui.js so hot-reload loads strictly one versioned module graph.
// Only updates the currently visible sub-tab on 1 Hz telemetry ticks (AC-SPD-3 / AC-SPD-4).

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import St from 'gi://St';

const VERT = Clutter.Orientation.VERTICAL;
const MIN_DAEMON_VERSION = '1.3.0';

const SUB_TABS = [
    {key: 'fans', label: 'Cooling', cls: ''},
    {key: 'power', label: 'Performance', cls: 'ac-hw-sub-power'},
    {key: 'lights', label: 'Lighting', cls: 'ac-hw-sub-lights'},
];

function fmtTemp(v) {
    return Number.isFinite(v) ? `${Math.round(v)}°C` : '–';
}

function fmtWatts(v) {
    return Number.isFinite(v) ? `${v >= 100 ? Math.round(v) : v.toFixed(0)}W` : '';
}

function versionLt(cur, min) {
    if (!cur)
        return true;
    const a = String(cur).split('.').map(x => parseInt(x, 10) || 0);
    const b = String(min).split('.').map(x => parseInt(x, 10) || 0);
    for (let i = 0; i < 3; i++) {
        if ((a[i] || 0) !== (b[i] || 0))
            return (a[i] || 0) < (b[i] || 0);
    }
    return false;
}

export function createHardwareTab({
    widgets,
    presentation,
    cleanupPower,
    dragMod,
    dragBarMod,
    fanCardMod,
    coolingMod,
    performanceMod,
    lightingMod,
    runHwCmd,
    installDaemon = null,
    getDaemonInstallPlan = null,
    scheduleFit,
    scrollIntoView,
}) {
    const {
        ALIGN, setBtnEnabled, setChecked, setLabel, setText, setVisible, wrapped,
    } = widgets;
    const {normalizeTypography, selectHardwareFaultNotice} = presentation;
    const {computeHardwareBadgeLevel} = cleanupPower;
    const HwDragBar = dragBarMod.getHwDragBarClass(widgets, dragMod);

    const actor = new St.BoxLayout({
        orientation: VERT,
        style_class: 'ac-tab-page ac-hardware ac-hw-root',
        x_expand: true,
    });

    let activeSub = 'fans';
    let lastSnap = null;
    let destroyed = false;
    let feedbackTimerId = 0;
    let errorTimerId = 0;
    let daemonUpgrading = false;
    const subUpdateCounts = {fans: 0, power: 0, lights: 0};

    // 1. Live CPU / GPU Thermal Strip
    const thermStrip = new St.BoxLayout({style_class: 'ac-hw-thermals', x_expand: true});
    const makeMetricPill = (dotCls, key) => {
        const pill = new St.BoxLayout({style_class: 'ac-hw-metric', x_expand: true, y_align: ALIGN.CENTER});
        pill.add_child(new St.Widget({style_class: `ac-hw-dot ${dotCls}`, y_align: ALIGN.CENTER}));
        pill.add_child(new St.Label({text: key, style_class: 'ac-hw-metric-key', y_align: ALIGN.CENTER}));
        const val = new St.Label({text: '–', style_class: 'ac-hw-metric-val', y_align: ALIGN.CENTER});
        const sub = new St.Label({text: '', style_class: 'ac-hw-metric-sub', x_expand: true, x_align: ALIGN.END, y_align: ALIGN.CENTER});
        pill.add_child(val);
        pill.add_child(sub);
        return {pill, val, sub};
    };
    const cpuPill = makeMetricPill('ac-hw-dot-cpu', 'CPU');
    const gpuPill = makeMetricPill('ac-hw-dot-gpu', 'GPU');
    thermStrip.add_child(cpuPill.pill);
    thermStrip.add_child(gpuPill.pill);
    actor.add_child(thermStrip);

    // 2. Daemon Status / Upgrade / Fault Notice Banner (hidden when healthy)
    const noticeBox = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-notice', visible: false});
    const noticeTitle = wrapped('', 'ac-hw-notice-title');
    const noticeText = wrapped('', 'ac-hw-notice-text');
    const noticeActionBtn = new St.Button({
        label: 'Upgrade Daemon (Password)',
        style_class: 'ac-hw-apply-btn',
        can_focus: true,
        visible: false,
        x_align: ALIGN.START,
    });
    noticeBox.add_child(noticeTitle);
    noticeBox.add_child(noticeText);
    noticeBox.add_child(noticeActionBtn);
    actor.add_child(noticeBox);

    // 3. Sticky Dismissible Error Banner (never overwritten by 1 Hz frames!)
    const errBanner = new St.BoxLayout({style_class: 'ac-hw-err-banner', visible: false, x_expand: true, y_align: ALIGN.CENTER});
    const errText = wrapped('', 'ac-hw-err-text', {x_expand: true, y_align: ALIGN.CENTER});
    const errClose = new St.Button({
        label: '×',
        style_class: 'ac-hw-err-close',
        can_focus: true,
        y_align: ALIGN.CENTER,
        accessible_name: 'Dismiss hardware error banner',
    });
    errClose.connect('clicked', () => {
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        setVisible(errBanner, false);
        scheduleFit?.();
    });
    errBanner.add_child(errText);
    errBanner.add_child(errClose);
    actor.add_child(errBanner);

    // 4. Positive Action Feedback Strip (wrapped — never truncates!)
    const feedbackLbl = wrapped('', 'ac-hw-feedback', {visible: false});
    actor.add_child(feedbackLbl);

    const showFeedback = msg => {
        if (destroyed || !msg)
            return;
        setText(feedbackLbl, normalizeTypography(msg));
        setVisible(feedbackLbl, true);
        if (feedbackTimerId) {
            GLib.source_remove(feedbackTimerId);
            feedbackTimerId = 0;
        }
        feedbackTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 4, () => {
            feedbackTimerId = 0;
            if (!destroyed)
                setVisible(feedbackLbl, false);
            return GLib.SOURCE_REMOVE;
        });
    };

    const clearError = () => {
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        if (!destroyed) {
            setVisible(errBanner, false);
            scheduleFit?.();
        }
    };

    const showError = msg => {
        if (destroyed || !msg)
            return;
        setText(errText, normalizeTypography(msg));
        setVisible(errBanner, true);
        scheduleFit?.();
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        errorTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 9, () => {
            errorTimerId = 0;
            if (!destroyed)
                setVisible(errBanner, false);
            return GLib.SOURCE_REMOVE;
        });
    };

    const sendCmd = async (args, pendingMsg = null) => {
        if (pendingMsg)
            showFeedback(pendingMsg);
        try {
            const res = await runHwCmd(args);
            if (destroyed)
                return res;
            if (res?.ok === false || res?.error)
                showError(res?.error || `Command failed: ${args.join(' ')}`);
            else if (res?.last_action_note)
                showFeedback(res.last_action_note);
            return res;
        } catch (e) {
            if (!destroyed)
                showError(e?.message || `Command failed: ${args.join(' ')}`);
            return null;
        }
    };

    const triggerDaemonUpgrade = (afterCmd = null) => {
        if (!installDaemon || daemonUpgrading)
            return;
        daemonUpgrading = true;
        setBtnEnabled(noticeActionBtn, false);
        setLabel(noticeActionBtn, 'Waiting for password…');
        showFeedback('Enter your password in the system dialog to upgrade ai-controld…');
        installDaemon().then(async () => {
            if (destroyed)
                return;
            daemonUpgrading = false;
            setBtnEnabled(noticeActionBtn, true);
            setLabel(noticeActionBtn, 'Upgrade Daemon (Password)');
            if (afterCmd)
                await sendCmd(afterCmd);
            else
                showFeedback(`ai-controld upgraded to v${MIN_DAEMON_VERSION}`);
        }).catch(err => {
            if (destroyed)
                return;
            daemonUpgrading = false;
            setBtnEnabled(noticeActionBtn, true);
            setLabel(noticeActionBtn, 'Upgrade Daemon (Password)');
            showError(err?.message || 'Daemon upgrade cancelled');
        });
    };
    noticeActionBtn.connect('clicked', () => triggerDaemonUpgrade());

    // 5. Sub-tab Bar + 3 Focused Sub-tab Controllers
    const subBar = new St.BoxLayout({style_class: 'ac-hw-subtabs', x_expand: true});
    const subButtons = new Map();

    const cooling = coolingMod.createCoolingPane({
        widgets,
        presentation,
        dragMod,
        fanCardMod,
        HwDragBar,
        runHwCmd,
        sendCmd,
        showFeedback,
        showError,
        clearError,
        scheduleFit,
        scrollIntoView,
        isDestroyed: () => destroyed,
    });
    const performance = performanceMod.createPerformancePane({
        widgets,
        presentation: cleanupPower,
        sendCmd,
        scheduleFit,
        scrollIntoView,
    });
    const lighting = lightingMod.createLightingPane({
        widgets,
        HwDragBar,
        sendCmd,
        scheduleFit,
        scrollIntoView,
    });

    const subControllers = {
        fans: cooling,
        power: performance,
        lights: lighting,
    };

    const renderSubTab = (key, snap) => {
        if (!snap || !subControllers[key])
            return;
        const readOnly = Boolean(snap.read_only) || !snap.daemon_connected;
        subUpdateCounts[key]++;
        subControllers[key].update(snap, readOnly);
    };

    const selectSubTab = key => {
        if (!subControllers[key])
            return;
        activeSub = key;
        for (const [k, btn] of subButtons)
            setChecked(btn, k === key);
        for (const [k, ctrl] of Object.entries(subControllers))
            setVisible(ctrl.pane, k === key);
        if (lastSnap)
            renderSubTab(key, lastSnap);
        scheduleFit?.();
    };

    for (const s of SUB_TABS) {
        const btn = new St.Button({
            label: s.label,
            style_class: `ac-hw-subtab ${s.cls}`.trim(),
            toggle_mode: true,
            checked: s.key === activeSub,
            x_expand: true,
            can_focus: true,
        });
        btn.connect('clicked', () => selectSubTab(s.key));
        subBar.add_child(btn);
        subButtons.set(s.key, btn);
    }
    actor.add_child(subBar);
    actor.add_child(cooling.pane);
    actor.add_child(performance.pane);
    actor.add_child(lighting.pane);

    function updateCommon(snap) {
        const pwr = snap.power ?? {};
        const readOnly = Boolean(snap.read_only) || !snap.daemon_connected;
        const daemonOutdated = !readOnly && versionLt(snap.version, MIN_DAEMON_VERSION);

        setText(cpuPill.val, fmtTemp(snap.cpu_temp_c));
        setText(cpuPill.sub, fmtWatts(pwr.cpu_watts_live));
        setText(gpuPill.val, fmtTemp(snap.gpu_temp_c ?? pwr.gpu_temp_c));
        setText(gpuPill.sub, fmtWatts(pwr.gpu_watts_live));

        const hasConflicts = (snap.conflicts?.length ?? 0) > 0;
        const faultNotice = selectHardwareFaultNotice(snap);
        const needsInstallPlan = hasConflicts || (!faultNotice?.critical && (readOnly || daemonOutdated));
        const installPlan = needsInstallPlan && getDaemonInstallPlan ? getDaemonInstallPlan() : null;
        const canRunHelper = Boolean(installDaemon && installPlan?.ok && installPlan.mode === 'helper');
        const manualCmd = installPlan?.manualCmd || 'sudo ./install.sh --daemon';

        if (hasConflicts) {
            setVisible(noticeBox, true);
            setText(noticeTitle, `Conflict: ${snap.conflicts.join(', ')}`);
            setText(noticeText, canRunHelper
                ? 'Another thermal daemon is fighting for fan control. Use the system helper to resolve.'
                : `Another thermal daemon is fighting for fan control. Run in terminal: ${manualCmd}`);
            setVisible(noticeActionBtn, canRunHelper);
            if (canRunHelper && !daemonUpgrading)
                setLabel(noticeActionBtn, 'Fix & Install Daemon (Password)');
        } else if (faultNotice?.critical) {
            setVisible(noticeBox, true);
            setText(noticeTitle, faultNotice.title);
            setText(noticeText, normalizeTypography(faultNotice.text));
            setVisible(noticeActionBtn, false);
        } else if (readOnly) {
            setVisible(noticeBox, true);
            setText(noticeTitle, 'Read-Only Telemetry Mode');
            setText(noticeText, canRunHelper
                ? 'Install ai-controld once to unlock instant fans, Max Temp Guard, power limits & AlienFX.'
                : `Read-only telemetry active. To install ai-controld, run in terminal: ${manualCmd}`);
            setVisible(noticeActionBtn, canRunHelper);
            if (canRunHelper && !daemonUpgrading)
                setLabel(noticeActionBtn, 'Install Daemon (Password)');
        } else if (daemonOutdated) {
            setVisible(noticeBox, true);
            setText(noticeTitle, `Daemon update ready (v${snap.version || '1.0.0'} → v${MIN_DAEMON_VERSION})`);
            setText(noticeText, canRunHelper
                ? 'Adds boot-safe Thermal Guard floors, instant IPC & 3-tier sensor caching.'
                : `Daemon v${snap.version || '1.0.0'} is older than v${MIN_DAEMON_VERSION}. Upgrade in terminal: ${manualCmd}`);
            setVisible(noticeActionBtn, canRunHelper);
            if (canRunHelper && !daemonUpgrading)
                setLabel(noticeActionBtn, 'Upgrade Daemon (Password)');
        } else if (faultNotice) {
            setVisible(noticeBox, true);
            setText(noticeTitle, faultNotice.title);
            setText(noticeText, normalizeTypography(faultNotice.text));
            setVisible(noticeActionBtn, false);
        } else {
            setVisible(noticeBox, false);
            setVisible(noticeActionBtn, false);
        }
    }

    const updateSnapshot = (snap, _streamActive, _lastErr) => {
        if (destroyed || !snap)
            return;
        lastSnap = snap;
        updateCommon(snap);
        // AC-SPD-3 / AC-SPD-4: render ONLY the currently visible sub-tab!
        renderSubTab(activeSub, snap);
    };

    return {
        actor,
        updateSnapshot,
        applySnapshot: (snap, meta) => updateSnapshot(snap, meta?.streamActive, meta?.lastError),
        getBadgeLevel: computeHardwareBadgeLevel,
        badgeLevel: computeHardwareBadgeLevel,
        selectSubTab,
        openPowerConfirm() {
            selectSubTab('power');
            performance.openMaxPowerConfirm(true);
        },
        // Diagnostics for E2E & layout tests
        getSubUpdateCounts: () => ({...subUpdateCounts, fanCardSyncs: cooling.fanCardSyncCount}),
        getLightingActors: () => ({colorCurLbl: lighting.colorCurLbl, powerLightBtn: lighting.powerLightBtn}),
        destroy() {
            destroyed = true;
            if (feedbackTimerId) {
                GLib.source_remove(feedbackTimerId);
                feedbackTimerId = 0;
            }
            if (errorTimerId) {
                GLib.source_remove(errorTimerId);
                errorTimerId = 0;
            }
            cooling.destroy();
            performance.destroy();
            lighting.destroy();
        },
    };
}
