// AI Control Center — Tab 2: Hardware Control (Cooling, Performance, AlienFX Lighting).
//
// Exported contract for ui.js:
//   export function createHardwareTab({ ext, runHwCmd, installDaemon, loadIcon, scheduleFit })
//     -> { actor, updateSnapshot(snap, streamActive, lastErr), applySnapshot(snap, meta),
//          getBadgeLevel(snap), badgeLevel(snap), selectSubTab(key), destroy() }
//
// Zero-flicker in-place updates: all cards, sliders, and board sensor chips are mutated in place
// with zero destroy_all_children() churn on 1 Hz telemetry ticks.
// Boot-safe Max Temp Guard: 60°C–80°C realistic presets with >=30W PL1 / >=45% P-State floors.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import {makeDrawer} from './widgets.js';

const UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);
const ALIGN = Clutter.ActorAlign;
const VERT = Clutter.Orientation.VERTICAL;

const MIN_DAEMON_VERSION = '1.3.0';

const FAN_MODES = [
    {key: 'auto', label: 'Auto', cls: 'ac-hw-mode-auto'},
    {key: 'boost', label: 'Boost', cls: ''},
    {key: 'rpm', label: 'RPM', cls: ''},
    {key: 'max', label: 'MAX', cls: 'ac-hw-mode-max'},
];

const TEMP_GUARD_ROWS = [
    [
        {val: 60, label: '60°C'},
        {val: 65, label: '65°C'},
        {val: 70, label: '70°C'},
    ],
    [
        {val: 75, label: '75°C'},
        {val: 80, label: '80°C'},
        {val: null, label: 'Off'},
    ],
];

const SUB_TABS = [
    {key: 'fans', label: 'Cooling', cls: ''},
    {key: 'power', label: 'Performance', cls: 'ac-hw-sub-power'},
    {key: 'lights', label: 'Lighting', cls: 'ac-hw-sub-lights'},
];

const PROFILE_LABELS = {
    'low-power': 'Low Power',
    'quiet': 'Quiet',
    'balanced': 'Balanced',
    'balanced-performance': 'Balanced+',
    'performance': 'Performance',
};

const EPP_LABELS = {
    'performance': 'Max Speed',
    'balance_performance': 'Balanced+',
    'default': 'Default',
    'balance_power': 'Balanced-',
    'power': 'Battery',
};

// Synchronized 1:1 with crates/hardware/src/protocol.rs::normalize_color
const LIGHT_PRESETS = [
    [
        {name: 'Cyan', hex: '00d4ff'},
        {name: 'Cobalt', hex: '3b7cf5'},
        {name: 'Violet', hex: '8e5cf6'},
        {name: 'Crimson', hex: 'ff2a44'},
    ],
    [
        {name: 'Emerald', hex: '28e070'},
        {name: 'Amber', hex: 'ff9d2e'},
        {name: 'Ember', hex: 'ff3300'},
        {name: 'White', hex: 'f0f6ff'},
    ],
];

const LIGHT_MODES = [
    {key: 'static', label: 'Static'},
    {key: 'breathing', label: 'Breathe'},
    {key: 'wave', label: 'Wave'},
    {key: 'pulse', label: 'Pulse'},
    {key: 'nightrider', label: 'Rider'},
    {key: 'laser', label: 'Laser'},
];

const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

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

function roundedRect(cr, x, y, w, h, r) {
    if (w <= 0 || h <= 0)
        return;
    const rad = Math.min(r, w / 2, h / 2);
    cr.newSubPath();
    cr.arc(x + w - rad, y + rad, rad, -Math.PI / 2, 0);
    cr.arc(x + w - rad, y + h - rad, rad, 0, Math.PI / 2);
    cr.arc(x + rad, y + h - rad, rad, Math.PI / 2, Math.PI);
    cr.arc(x + rad, y + rad, rad, Math.PI, 3 * Math.PI / 2);
    cr.closePath();
}

// ---------------------------------------------------------------------------------------------
// Interactive Cairo DragBar (click + drag; scroll-wheel intentionally omitted so popover scrolling
// never accidentally modifies fan speed or brightness)
// ---------------------------------------------------------------------------------------------

const HwDragBar = GObject.registerClass({
    GTypeName: `AiControlHwDragBar_${UID}`,
}, class HwDragBar extends St.DrawingArea {
    _init({interactive = true, palette = 'cyan', onPreview = null, onCommit = null}) {
        super._init({
            style_class: interactive ? 'ac-hw-bar' : 'ac-hw-bar-slim',
            x_expand: true,
            y_align: ALIGN.CENTER,
            reactive: interactive,
            track_hover: interactive,
        });
        this._interactive = interactive;
        this._palette = palette;
        this._onPreview = onPreview;
        this._onCommit = onCommit;
        this._fraction = 0;
        this._marker = null;
        this._dragging = false;
        this._disabled = false;

        this.connect('repaint', () => this._draw());

        if (interactive) {
            this.connect('button-press-event', (_a, ev) => {
                if (this._disabled || ev.get_button() !== 1)
                    return Clutter.EVENT_PROPAGATE;
                this._dragging = true;
                this._updateFromEvent(ev, false);
                return Clutter.EVENT_STOP;
            });
            this.connect('motion-event', (_a, ev) => {
                if (!this._dragging || this._disabled)
                    return Clutter.EVENT_PROPAGATE;
                this._updateFromEvent(ev, false);
                return Clutter.EVENT_STOP;
            });
            this.connect('button-release-event', (_a, ev) => {
                if (!this._dragging)
                    return Clutter.EVENT_PROPAGATE;
                this._dragging = false;
                this._updateFromEvent(ev, true);
                return Clutter.EVENT_STOP;
            });
            this.connect('leave-event', (_a, ev) => {
                if (this._dragging) {
                    const state = ev?.get_state?.() ?? 0;
                    if ((state & Clutter.ModifierType.BUTTON1_MASK) === 0) {
                        this._dragging = false;
                        this._onCommit?.(this._fraction);
                    }
                }
                return Clutter.EVENT_PROPAGATE;
            });
        }
    }

    get isDragging() {
        return this._dragging;
    }

    setDisabled(disabled) {
        if (this._disabled === disabled)
            return;
        this._disabled = disabled;
        this.opacity = disabled ? 115 : 255;
    }

    setValues(fraction, marker = null, palette = null) {
        if (this._dragging)
            return;
        const f = clamp(Number.isFinite(fraction) ? fraction : 0, 0, 1);
        const m = marker === null || marker === undefined ? null : clamp(marker, 0, 1);
        const pal = palette ?? this._palette;
        if (Math.abs(f - this._fraction) < 0.002 && m === this._marker && pal === this._palette)
            return;
        this._fraction = f;
        this._marker = m;
        this._palette = pal;
        this.queue_repaint();
    }

    _updateFromEvent(ev, commit) {
        const [ex] = ev.get_coords();
        const [ax] = this.get_transformed_position();
        const [w] = this.get_transformed_size();
        if (w <= 2)
            return;
        this._fraction = clamp((ex - ax) / w, 0, 1);
        this.queue_repaint();
        this._onPreview?.(this._fraction);
        if (commit)
            this._onCommit?.(this._fraction);
    }

    _draw() {
        const cr = this.get_context();
        try {
            const [w, h] = this.get_surface_size();
            if (w <= 0 || h <= 0)
                return;
            const pad = this._interactive ? 4 : 0;
            const trackH = Math.max(4, h - pad * 2);
            const y = (h - trackH) / 2;
            const r = trackH / 2;

            roundedRect(cr, 0, y, w, trackH, r);
            cr.setSourceRGBA(1, 1, 1, 0.11);
            cr.fill();

            const fillW = Math.max(this._fraction > 0.005 ? trackH : 0, w * this._fraction);
            if (fillW > 0) {
                roundedRect(cr, 0, y, fillW, trackH, r);
                const grad = new Cairo.LinearGradient(0, 0, w, 0);
                if (this._palette === 'fire') {
                    grad.addColorStopRGBA(0, 0.96, 0.62, 0.24, 0.95);
                    grad.addColorStopRGBA(1, 0.94, 0.36, 0.34, 0.95);
                } else if (this._palette === 'rgb') {
                    grad.addColorStopRGBA(0, 0.55, 0.36, 0.96, 0.95);
                    grad.addColorStopRGBA(1, 0.13, 0.83, 0.93, 0.95);
                } else if (this._palette === 'muted') {
                    grad.addColorStopRGBA(0, 0.56, 0.72, 0.88, 0.65);
                    grad.addColorStopRGBA(1, 0.30, 0.58, 0.88, 0.78);
                } else {
                    grad.addColorStopRGBA(0, 0.13, 0.83, 0.93, 0.95);
                    grad.addColorStopRGBA(1, 0.23, 0.51, 0.96, 0.95);
                }
                cr.setSource(grad);
                cr.fill();
            }

            if (this._marker !== null) {
                const mx = clamp(w * this._marker, 2, w - 2);
                cr.setSourceRGBA(1, 1, 1, 0.9);
                cr.setLineWidth(2);
                cr.moveTo(mx, y - 2);
                cr.lineTo(mx, y + trackH + 2);
                cr.stroke();
            }

            if (this._interactive) {
                const kx = clamp(w * this._fraction, trackH / 2, w - trackH / 2);
                cr.arc(kx, h / 2, trackH / 2 + 2, 0, Math.PI * 2);
                cr.setSourceRGBA(0.05, 0.08, 0.14, 0.65);
                cr.fill();
                cr.arc(kx, h / 2, trackH / 2 + 0.5, 0, Math.PI * 2);
                cr.setSourceRGBA(1, 1, 1, 0.96);
                cr.fill();
            }
        } finally {
            cr.$dispose();
        }
    }
});

// ---------------------------------------------------------------------------------------------
// Tab Factory
// ---------------------------------------------------------------------------------------------

export function createHardwareTab({runHwCmd, installDaemon = null, scheduleFit}) {
    const actor = new St.BoxLayout({
        orientation: VERT,
        style_class: 'ac-tab-page ac-hardware ac-hw-root',
        x_expand: true,
    });

    let activeSub = 'fans';
    let lastSnap = null;
    let fanSig = '';
    let profileSig = '';
    let destroyed = false;
    let feedbackTimerId = 0;
    let errorTimerId = 0;
    let daemonUpgrading = false;
    const fanCards = new Map();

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

    // 2. Daemon Status / Upgrade Notice Banner (hidden when healthy)
    const noticeBox = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-notice', visible: false});
    const noticeTitle = new St.Label({text: '', style_class: 'ac-hw-notice-title'});
    const noticeText = new St.Label({text: '', style_class: 'ac-hw-notice-text'});
    noticeText.clutter_text.line_wrap = true;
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
    const errText = new St.Label({text: '', style_class: 'ac-hw-err-text', x_expand: true, y_align: ALIGN.CENTER});
    errText.clutter_text.line_wrap = true;
    const errClose = new St.Button({label: '×', style_class: 'ac-hw-err-close', can_focus: true, y_align: ALIGN.CENTER});
    errClose.connect('clicked', () => {
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        errBanner.visible = false;
        scheduleFit?.();
    });
    errBanner.add_child(errText);
    errBanner.add_child(errClose);
    actor.add_child(errBanner);

    // 4. Positive Action Feedback Strip
    const feedbackLbl = new St.Label({text: '', style_class: 'ac-hw-feedback', visible: false});
    feedbackLbl.clutter_text.line_wrap = true;
    actor.add_child(feedbackLbl);

    const showFeedback = msg => {
        if (destroyed || !msg)
            return;
        feedbackLbl.text = msg;
        feedbackLbl.visible = true;
        if (feedbackTimerId) {
            GLib.source_remove(feedbackTimerId);
            feedbackTimerId = 0;
        }
        feedbackTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 4, () => {
            feedbackTimerId = 0;
            if (!destroyed)
                feedbackLbl.visible = false;
            return GLib.SOURCE_REMOVE;
        });
    };

    const clearError = () => {
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        if (!destroyed) {
            errBanner.visible = false;
            scheduleFit?.();
        }
    };

    const showError = msg => {
        if (destroyed || !msg)
            return;
        errText.text = msg;
        errBanner.visible = true;
        scheduleFit?.();
        if (errorTimerId) {
            GLib.source_remove(errorTimerId);
            errorTimerId = 0;
        }
        errorTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 9, () => {
            errorTimerId = 0;
            if (!destroyed)
                errBanner.visible = false;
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
        noticeActionBtn.reactive = false;
        noticeActionBtn.label = 'Waiting for password…';
        showFeedback('Enter your password in the system dialog to upgrade ai-controld…');
        installDaemon().then(async () => {
            if (destroyed)
                return;
            daemonUpgrading = false;
            noticeActionBtn.reactive = true;
            noticeActionBtn.label = 'Upgrade Daemon (Password)';
            if (afterCmd)
                await sendCmd(afterCmd);
            else
                showFeedback(`ai-controld upgraded to v${MIN_DAEMON_VERSION}`);
        }).catch(err => {
            if (destroyed)
                return;
            daemonUpgrading = false;
            noticeActionBtn.reactive = true;
            noticeActionBtn.label = 'Upgrade Daemon (Password)';
            showError(err?.message || 'Daemon upgrade cancelled');
        });
    };
    noticeActionBtn.connect('clicked', () => triggerDaemonUpgrade());

    // 5. Sub-tab Bar (Cooling | Performance | Lighting)
    const subBar = new St.BoxLayout({style_class: 'ac-hw-subtabs', x_expand: true});
    const subButtons = new Map();
    const panes = {};

    const selectSubTab = key => {
        if (!panes[key])
            return;
        activeSub = key;
        for (const [k, btn] of subButtons)
            btn.checked = k === key;
        for (const [k, pane] of Object.entries(panes))
            pane.visible = k === key;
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

    // =========================================================================================
    // Sub-tab A: Cooling (Boot-Safe Max Temp Guard + Quick Cooling + Individual Fans Drawer)
    // =========================================================================================
    const fansPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    panes.fans = fansPane;

    // Max Temp Guard card (boot-safe 60°C–80°C ceiling with non-starving hardware floors)
    const guardCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card ac-hw-guard-card'});
    const guardHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    guardHead.add_child(new St.Label({text: 'Max Temp Guard', style_class: 'ac-hw-card-title', x_expand: true, y_align: ALIGN.CENTER}));
    const guardBadge = new St.Label({text: 'Off', style_class: 'ac-hw-guard-badge', y_align: ALIGN.CENTER});
    guardHead.add_child(guardBadge);
    guardCard.add_child(guardHead);

    const guardBtns = new Map();
    let pendingTempCap = undefined;
    let pendingTempCapUntilMs = 0;
    for (const rowPresets of TEMP_GUARD_ROWS) {
        const guardRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
        for (const preset of rowPresets) {
            const key = preset.val === null ? 'off' : String(preset.val);
            const btn = new St.Button({
                label: preset.label,
                style_class: `ac-hw-chip ${preset.val === null ? 'ac-hw-chip-muted' : 'ac-hw-chip-cyan'}`,
                toggle_mode: true,
                x_expand: true,
                can_focus: true,
                accessible_name: `Max Temp Guard ${preset.label}`,
            });
            btn.connect('clicked', () => {
                pendingTempCap = preset.val;
                pendingTempCapUntilMs = Date.now() + 2500;
                for (const [k, b] of guardBtns)
                    b.checked = k === key;
                guardBadge.text = preset.val === null ? 'Off' : `≤ ${preset.val}°C Armed`;
                showFeedback(preset.val === null ? 'Thermal Guard disabled' : `Applying <= ${preset.val}°C Thermal Guard…`);
                runHwCmd(['temp-cap', key]).then(res => {
                    if (destroyed)
                        return;
                    if (res && (res.ok === false || res.error)) {
                        pendingTempCap = undefined;
                        pendingTempCapUntilMs = 0;
                        showError(res.error || 'Could not apply Thermal Guard ceiling');
                    } else {
                        clearError();
                    }
                }).catch(err => {
                    if (destroyed)
                        return;
                    pendingTempCap = undefined;
                    pendingTempCapUntilMs = 0;
                    showError(String(err?.message || err || 'Could not apply Thermal Guard ceiling'));
                });
            });
            guardRow.add_child(btn);
            guardBtns.set(key, btn);
        }
        guardCard.add_child(guardRow);
    }
    const guardNoteLbl = new St.Label({
        text: 'Select 60°C–80°C for safe cooling (disarms on reboot · >=30W floor)',
        style_class: 'ac-hw-card-sub',
    });
    guardNoteLbl.clutter_text.line_wrap = true;
    guardCard.add_child(guardNoteLbl);
    fansPane.add_child(guardCard);

    // Quick Fan Controls Card
    const fanQuickCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const fanQuickHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    fanQuickHead.add_child(new St.Label({text: 'Fan Cooling', style_class: 'ac-hw-card-title', x_expand: true, y_align: ALIGN.CENTER}));
    const fanSummaryVal = new St.Label({text: '—', style_class: 'ac-hw-card-sub', y_align: ALIGN.CENTER});
    fanQuickHead.add_child(fanSummaryVal);
    fanQuickCard.add_child(fanQuickHead);

    const guardOverrideNote = new St.Label({
        text: 'Fans are currently held at 100% by Max Temp Guard.',
        style_class: 'ac-hw-notice-text',
        visible: false,
    });
    guardOverrideNote.clutter_text.line_wrap = true;
    fanQuickCard.add_child(guardOverrideNote);

    const masterRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const allAutoBtn = new St.Button({label: 'All Auto', style_class: 'ac-hw-btn', x_expand: true, can_focus: true});
    allAutoBtn.connect('clicked', () => {
        const until = Date.now() + 1500;
        for (const entry of fanCards.values()) {
            entry.pendingMode = 'auto';
            entry.pendingUntilMs = until;
            for (const [mk, b] of entry.modeBtns)
                b.checked = mk === 'auto';
            entry.ctrlWrap.visible = false;
            entry.slimBar.visible = true;
        }
        sendCmd(['auto-all'], 'Setting all fans to Auto…');
    });
    const allMaxBtn = new St.Button({label: 'All MAX', style_class: 'ac-hw-btn ac-hw-btn-fire', x_expand: true, can_focus: true});
    allMaxBtn.connect('clicked', () => {
        const until = Date.now() + 1500;
        for (const entry of fanCards.values()) {
            entry.pendingMode = 'max';
            entry.pendingUntilMs = until;
            for (const [mk, b] of entry.modeBtns)
                b.checked = mk === 'max';
            entry.ctrlWrap.visible = false;
            entry.slimBar.visible = true;
        }
        sendCmd(['max-all'], 'Engaging maximum fan cooling…');
    });
    masterRow.add_child(allAutoBtn);
    masterRow.add_child(allMaxBtn);
    fanQuickCard.add_child(masterRow);
    fansPane.add_child(fanQuickCard);

    // Individual Fans Drawer (collapsed by default for a clean top view!)
    const fansDrawer = makeDrawer('Individual Fans', {
        summary: '4 fans',
        onToggle: () => scheduleFit?.(),
    });
    const fansList = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    fansDrawer.body.add_child(fansList);
    fansPane.add_child(fansDrawer.box);
    actor.add_child(fansPane);

    const createFanCard = fan => {
        const card = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card ac-hw-fan-card'});

        const top = new St.BoxLayout({style_class: 'ac-hw-fan-top', x_expand: true, y_align: ALIGN.CENTER});
        const dotCls = fan.role === 'gpu' ? 'ac-hw-dot-gpu' : 'ac-hw-dot-cpu';
        top.add_child(new St.Widget({style_class: `ac-hw-dot ${dotCls}`, y_align: ALIGN.CENTER}));
        const nameLbl = new St.Label({text: fan.label, style_class: 'ac-hw-fan-name', x_expand: true, y_align: ALIGN.CENTER});
        const rpmLbl = new St.Label({text: `${fan.rpm} RPM`, style_class: 'ac-hw-fan-rpm', y_align: ALIGN.CENTER});
        top.add_child(nameLbl);
        top.add_child(rpmLbl);
        card.add_child(top);

        const metaRow = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
        const metaLbl = new St.Label({text: '', style_class: 'ac-hw-fan-meta', x_expand: true});
        const flagChip = new St.Label({text: '', style_class: 'ac-hw-flag-chip', visible: false});
        metaRow.add_child(metaLbl);
        metaRow.add_child(flagChip);
        card.add_child(metaRow);

        const modeStrip = new St.BoxLayout({style_class: 'ac-hw-mode-strip', x_expand: true});
        const modeBtns = new Map();
        const entry = {
            index: fan.index,
            card,
            nameLbl,
            rpmLbl,
            metaLbl,
            flagChip,
            modeBtns,
            mode: fan.mode,
            pendingMode: null,
            pendingUntilMs: 0,
            observedMax: Math.max(fan.observed_max_rpm || 5000, fan.hw_max_rpm || 3000, 3000),
            targetBoostPct: fan.boost_pct || 50,
            targetRpm: fan.target_rpm || 3500,
            applyTimerId: 0,
        };

        const flashApplied = (labelText, ok = true) => {
            if (destroyed)
                return;
            if (entry.applyTimerId) {
                GLib.source_remove(entry.applyTimerId);
                entry.applyTimerId = 0;
            }
            if (ok) {
                entry.applyBtn.label = 'Applied';
                entry.applyBtn.add_style_class_name('ac-hw-apply-done');
                showFeedback(labelText);
            } else {
                entry.applyBtn.label = 'Apply';
                entry.applyBtn.remove_style_class_name('ac-hw-apply-done');
            }
            entry.applyTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 2, () => {
                entry.applyTimerId = 0;
                if (!destroyed) {
                    entry.applyBtn.label = 'Apply';
                    entry.applyBtn.remove_style_class_name('ac-hw-apply-done');
                }
                return GLib.SOURCE_REMOVE;
            });
        };

        const commitCurrent = () => {
            const effMode = entry.pendingMode || entry.mode;
            if (effMode === 'boost') {
                const p = clamp(Math.round(entry.targetBoostPct), 0, 100);
                sendCmd(['fan', `${entry.index}`, 'boost', `${p}`]).then(res => {
                    if (res && res.ok !== false && !res.error)
                        flashApplied(`${entry.nameLbl.text} set to ${p}%`, true);
                });
            } else if (effMode === 'rpm') {
                const r = Math.round(clamp(entry.targetRpm, 1000, Math.max(entry.observedMax + 800, 6500)) / 100) * 100;
                sendCmd(['fan', `${entry.index}`, 'rpm', `${r}`]).then(res => {
                    if (res && res.ok !== false && !res.error)
                        flashApplied(`${entry.nameLbl.text} targeting ${r} RPM`, true);
                });
            }
        };

        for (const m of FAN_MODES) {
            const b = new St.Button({
                label: m.label,
                style_class: `ac-hw-mode-btn ${m.cls}`.trim(),
                toggle_mode: true,
                checked: fan.mode === m.key,
                x_expand: true,
                can_focus: true,
            });
            b.connect('clicked', () => {
                entry.pendingMode = m.key;
                entry.pendingUntilMs = Date.now() + 1800;
                for (const [mk, mb] of modeBtns)
                    mb.checked = mk === m.key;
                if (m.key === 'auto') {
                    entry.ctrlWrap.visible = false;
                    entry.slimBar.visible = true;
                    sendCmd(['fan', `${entry.index}`, 'auto'], `${entry.nameLbl.text} → Auto`);
                } else if (m.key === 'max') {
                    entry.ctrlWrap.visible = false;
                    entry.slimBar.visible = true;
                    sendCmd(['fan', `${entry.index}`, 'max'], `${entry.nameLbl.text} → MAX`);
                } else if (m.key === 'boost') {
                    const pct = entry.targetBoostPct > 0 ? entry.targetBoostPct : 65;
                    entry.targetBoostPct = pct;
                    entry.ctrlWrap.visible = true;
                    entry.slimBar.visible = false;
                    entry.targetLbl.text = `Target ${pct}%`;
                    entry.dragBar.setValues(pct / 100, null, 'cyan');
                    commitCurrent();
                } else if (m.key === 'rpm') {
                    const rpm = entry.targetRpm >= 1500 ? entry.targetRpm : Math.round(entry.observedMax * 0.65 / 100) * 100;
                    entry.targetRpm = rpm;
                    entry.ctrlWrap.visible = true;
                    entry.slimBar.visible = false;
                    entry.targetLbl.text = `Target ${rpm} RPM`;
                    const ceiling = Math.max(entry.observedMax, 5500);
                    entry.dragBar.setValues(rpm / ceiling, null, 'cyan');
                    commitCurrent();
                }
                scheduleFit?.();
            });
            modeStrip.add_child(b);
            modeBtns.set(m.key, b);
        }
        card.add_child(modeStrip);

        const slimBar = new HwDragBar({interactive: false, palette: 'cyan'});
        card.add_child(slimBar);

        const ctrlWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-target-row', visible: false});
        const targetHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
        const targetLbl = new St.Label({text: '', style_class: 'ac-hw-target-label', x_expand: true, y_align: ALIGN.CENTER});
        const applyBtn = new St.Button({
            label: 'Apply',
            style_class: 'ac-hw-apply-btn',
            can_focus: true,
            y_align: ALIGN.CENTER,
        });
        applyBtn.connect('clicked', () => commitCurrent());
        targetHead.add_child(targetLbl);
        targetHead.add_child(applyBtn);

        const sliderRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
        const minusBtn = new St.Button({label: '−', style_class: 'ac-hw-step-btn', can_focus: true});
        const plusBtn = new St.Button({label: '+', style_class: 'ac-hw-step-btn', can_focus: true});
        const dragBar = new HwDragBar({
            interactive: true,
            palette: 'cyan',
            onPreview: frac => {
                const effMode = entry.pendingMode || entry.mode;
                if (effMode === 'boost') {
                    const p = Math.round(frac * 100);
                    entry.targetBoostPct = p;
                    targetLbl.text = `Target ${p}%`;
                } else {
                    const ceiling = Math.max(entry.observedMax, 5500);
                    const r = Math.round(clamp(frac * ceiling, 1200, ceiling) / 100) * 100;
                    entry.targetRpm = r;
                    targetLbl.text = `Target ${r} RPM`;
                }
            },
            onCommit: () => commitCurrent(),
        });

        const stepBy = dir => {
            const effMode = entry.pendingMode || entry.mode;
            if (effMode === 'boost') {
                entry.targetBoostPct = clamp(entry.targetBoostPct + dir * 5, 0, 100);
                targetLbl.text = `Target ${entry.targetBoostPct}%`;
                dragBar.setValues(entry.targetBoostPct / 100, null, 'cyan');
            } else {
                const ceiling = Math.max(entry.observedMax + 500, 6000);
                entry.targetRpm = clamp(entry.targetRpm + dir * 200, 1200, ceiling);
                targetLbl.text = `Target ${entry.targetRpm} RPM`;
                dragBar.setValues(entry.targetRpm / ceiling, null, 'cyan');
            }
            commitCurrent();
        };
        minusBtn.connect('clicked', () => stepBy(-1));
        plusBtn.connect('clicked', () => stepBy(1));

        sliderRow.add_child(minusBtn);
        sliderRow.add_child(dragBar);
        sliderRow.add_child(plusBtn);
        ctrlWrap.add_child(targetHead);
        ctrlWrap.add_child(sliderRow);
        card.add_child(ctrlWrap);

        entry.slimBar = slimBar;
        entry.ctrlWrap = ctrlWrap;
        entry.targetLbl = targetLbl;
        entry.dragBar = dragBar;
        entry.minusBtn = minusBtn;
        entry.plusBtn = plusBtn;
        entry.applyBtn = applyBtn;
        entry.destroyTimer = () => {
            if (entry.applyTimerId) {
                GLib.source_remove(entry.applyTimerId);
                entry.applyTimerId = 0;
            }
        };
        return entry;
    };

    // =========================================================================================
    // Sub-tab B: Performance (Power Mode + Confirmed Max Power + Advanced Tuning Drawer)
    // =========================================================================================
    const powerPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    panes.power = powerPane;

    // 1. Power Mode Card
    const profCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const profHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    profHead.add_child(new St.Label({text: 'Power Mode', style_class: 'ac-hw-card-title', x_expand: true}));
    const profVal = new St.Label({text: '–', style_class: 'ac-hw-power-val'});
    profHead.add_child(profVal);
    profCard.add_child(profHead);
    const profRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const profBtns = new Map();
    profCard.add_child(profRow);
    const powerSummaryLbl = new St.Label({text: 'CPU — · GPU —', style_class: 'ac-hw-card-sub'});
    profCard.add_child(powerSummaryLbl);
    powerPane.add_child(profCard);

    // 2. Full Power & Stock Reset Card (2-step confirmed Max Power so it never silently disables Guard!)
    const uncapCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-uncap'});
    const uncapHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    const uncapTitle = new St.Label({text: 'Full Power Override', style_class: 'ac-hw-card-title', x_expand: true});
    const uncapSub = new St.Label({text: 'Stock Limits', style_class: 'ac-hw-card-sub'});
    uncapHead.add_child(uncapTitle);
    uncapHead.add_child(uncapSub);
    uncapCard.add_child(uncapHead);

    const uncapRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const uncapBtn = new St.Button({
        label: 'Max Power',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        x_expand: true,
        can_focus: true,
    });
    const stockBtn = new St.Button({
        label: 'Restore Stock',
        style_class: 'ac-hw-btn',
        x_expand: true,
        can_focus: true,
    });
    stockBtn.connect('clicked', () => {
        uncapConfirmBox.visible = false;
        sendCmd(['stock'], 'Restoring stock power limits…');
    });
    uncapRow.add_child(uncapBtn);
    uncapRow.add_child(stockBtn);
    uncapCard.add_child(uncapRow);

    const uncapConfirmBox = new St.BoxLayout({orientation: VERT, style_class: 'ac-confirm-bar', visible: false});
    const uncapConfirmText = new St.Label({
        text: 'Unlocks 195W CPU / 175W GPU and disables Max Temp Guard.',
        style_class: 'ac-opt-warn-note',
    });
    uncapConfirmText.clutter_text.line_wrap = true;
    const uncapConfirmRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const uncapGoBtn = new St.Button({
        label: 'Confirm Max Power',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        x_expand: true,
        can_focus: true,
    });
    const uncapCancelBtn = new St.Button({
        label: 'Cancel',
        style_class: 'ac-hw-btn',
        can_focus: true,
    });
    uncapConfirmRow.add_child(uncapGoBtn);
    uncapConfirmRow.add_child(uncapCancelBtn);
    uncapConfirmBox.add_child(uncapConfirmText);
    uncapConfirmBox.add_child(uncapConfirmRow);
    uncapCard.add_child(uncapConfirmBox);

    uncapBtn.connect('clicked', () => {
        const cap = lastSnap?.power?.max_temp_c;
        uncapConfirmText.text = cap
            ? `Unlocks 195W CPU / 175W GPU and turns off your ${cap}°C Max Temp Guard.`
            : 'Unlocks 195W CPU / 175W GPU power limits and Performance governor.';
        uncapConfirmBox.visible = !uncapConfirmBox.visible;
        scheduleFit?.();
    });
    uncapCancelBtn.connect('clicked', () => {
        uncapConfirmBox.visible = false;
        scheduleFit?.();
    });
    uncapGoBtn.connect('clicked', () => {
        uncapConfirmBox.visible = false;
        sendCmd(['uncap'], 'Unlocking maximum CPU & GPU power…');
    });
    powerPane.add_child(uncapCard);

    // 3. Collapsed Advanced Power Tuning Drawer
    const advPowerDrawer = makeDrawer('Advanced Power Tuning', {
        summary: 'Watts · Governor · Sensors',
        onToggle: () => scheduleFit?.(),
    });

    const pwrCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const makeChipRow = (title, presets, onSelect, chipCls = '') => {
        const wrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
        const head = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
        head.add_child(new St.Label({text: title, style_class: 'ac-hw-power-label', x_expand: true}));
        const val = new St.Label({text: '–', style_class: 'ac-hw-power-val'});
        head.add_child(val);
        wrap.add_child(head);
        const row = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
        const map = new Map();
        for (const p of presets) {
            const b = new St.Button({
                label: p.label,
                style_class: `ac-hw-chip ${chipCls}`.trim(),
                toggle_mode: true,
                x_expand: true,
                can_focus: true,
            });
            b.connect('clicked', () => onSelect(p.val));
            row.add_child(b);
            map.set(p.val, b);
        }
        wrap.add_child(row);
        return {wrap, val, map};
    };

    const pl1Row = makeChipRow('CPU Sustained (PL1)', [
        {val: 45, label: '45W'}, {val: 65, label: '65W'}, {val: 115, label: '115W'},
        {val: 150, label: '150W'}, {val: 195, label: '195W'},
    ], w => sendCmd(['power', 'cpu_pl1_w', `${w}`]));

    const pl2Row = makeChipRow('CPU Burst (PL2)', [
        {val: 90, label: '90W'}, {val: 115, label: '115W'}, {val: 150, label: '150W'}, {val: 195, label: '195W'},
    ], w => sendCmd(['power', 'cpu_pl2_w', `${w}`]));

    const gpuRow = makeChipRow('GPU Power Limit', [
        {val: 80, label: '80W'}, {val: 115, label: '115W'}, {val: 150, label: '150W'}, {val: 175, label: '175W'},
    ], w => sendCmd(['power', 'gpu_limit_w', `${w}`]), 'ac-hw-chip-cyan');

    pwrCard.add_child(pl1Row.wrap);
    pwrCard.add_child(pl2Row.wrap);
    pwrCard.add_child(gpuRow.wrap);
    advPowerDrawer.body.add_child(pwrCard);

    // Governor, EPP, Turbo, Dynamic Boost, optional TCC
    const cpuCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const govRow = makeChipRow('CPU Governor', [
        {val: 'powersave', label: 'Balanced'}, {val: 'performance', label: 'Performance'},
    ], g => sendCmd(['power', 'cpu_governor', g]), 'ac-hw-chip-cyan');

    const eppRow = makeChipRow('Energy Bias (EPP)', [
        {val: 'power', label: 'Battery'}, {val: 'balance_performance', label: 'Balanced'}, {val: 'performance', label: 'Max Speed'},
    ], e => sendCmd(['power', 'cpu_epp', e]), 'ac-hw-chip-cyan');

    const toggleRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const turboBtn = new St.Button({label: 'Turbo Boost: ON', style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
    turboBtn.connect('clicked', () => {
        const cur = lastSnap?.power?.turbo_enabled ?? true;
        sendCmd(['power', 'turbo_enabled', cur ? 'off' : 'on']);
    });
    const hwpBtn = new St.Button({label: 'Dynamic Boost: OFF', style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
    hwpBtn.connect('clicked', () => {
        const cur = lastSnap?.power?.hwp_dynamic_boost ?? false;
        sendCmd(['power', 'hwp_dynamic_boost', cur ? 'off' : 'on']);
    });
    toggleRow.add_child(turboBtn);
    toggleRow.add_child(hwpBtn);

    const tccRow = makeChipRow('BIOS TCC Ceiling', [
        {val: 0, label: '100°C'}, {val: 5, label: '95°C'}, {val: 10, label: '90°C'}, {val: 15, label: '85°C'},
    ], off => sendCmd(['power', 'tcc_offset_c', `${off}`]));

    cpuCard.add_child(govRow.wrap);
    cpuCard.add_child(eppRow.wrap);
    cpuCard.add_child(toggleRow);
    cpuCard.add_child(tccRow.wrap);
    advPowerDrawer.body.add_child(cpuCard);

    // In-place Board Sensors (fixed pool of 4 chips — ZERO destroy_all_children!)
    const sensorCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    sensorCard.add_child(new St.Label({text: 'Board Sensors', style_class: 'ac-hw-card-title'}));
    const sensorBox = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const sensorEmptyLbl = new St.Label({text: 'No extra board sensors', style_class: 'ac-hw-card-sub', visible: false});
    sensorBox.add_child(sensorEmptyLbl);
    const sensorPool = [];
    for (let i = 0; i < 4; i++) {
        const chip = new St.Label({
            text: '',
            style_class: 'ac-hw-sensor-chip',
            x_expand: true,
            x_align: ALIGN.CENTER,
            visible: false,
        });
        sensorPool.push(chip);
        sensorBox.add_child(chip);
    }
    sensorCard.add_child(sensorBox);
    advPowerDrawer.body.add_child(sensorCard);

    powerPane.add_child(advPowerDrawer.box);
    actor.add_child(powerPane);

    // =========================================================================================
    // Sub-tab C: AlienFX Lighting (Clean Color + Brightness + Effects & Zones Drawer)
    // =========================================================================================
    const lightsPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    panes.lights = lightsPane;

    // 1. Primary Lighting Card (On/Off + 8 Color Swatches + Brightness)
    const colorCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const colorHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    colorHead.add_child(new St.Label({text: 'AlienFX Lighting', style_class: 'ac-hw-card-title', x_expand: true, y_align: ALIGN.CENTER}));
    const colorCurLbl = new St.Label({text: '#00D4FF', style_class: 'ac-hw-card-sub', y_align: ALIGN.CENTER});
    const powerLightBtn = new St.Button({
        label: 'On',
        style_class: 'ac-hw-chip ac-hw-chip-cyan',
        toggle_mode: true,
        can_focus: true,
        y_align: ALIGN.CENTER,
    });
    powerLightBtn.connect('clicked', () => {
        const isStealth = Boolean(lastSnap?.lights?.stealth_off ?? lastSnap?.lights?.stealth);
        sendCmd(['light', isStealth ? 'on' : 'off']);
    });
    colorHead.add_child(colorCurLbl);
    colorHead.add_child(powerLightBtn);
    colorCard.add_child(colorHead);

    const swatchBtns = new Map();
    for (const rowDef of LIGHT_PRESETS) {
        const row = new St.BoxLayout({style_class: 'ac-hw-swatch-row', x_expand: true});
        for (const sw of rowDef) {
            const btn = new St.Button({style_class: 'ac-hw-swatch', toggle_mode: true, x_expand: true, can_focus: true});
            const inner = new St.BoxLayout({style_class: 'ac-hw-swatch-inner', x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
            const dot = new St.Widget({
                style_class: 'ac-hw-swatch-dot',
                style: `background-color: #${sw.hex};`,
                y_align: ALIGN.CENTER,
            });
            inner.add_child(dot);
            inner.add_child(new St.Label({text: sw.name, y_align: ALIGN.CENTER}));
            btn.set_child(inner);
            btn.connect('clicked', () => sendCmd(['light', 'set', sw.hex]));
            row.add_child(btn);
            swatchBtns.set(sw.hex, btn);
        }
        colorCard.add_child(row);
    }

    // Brightness slider inside primary Lighting card
    const brightHead = new St.BoxLayout({style_class: 'ac-hw-power-row', x_expand: true, y_align: ALIGN.CENTER});
    brightHead.add_child(new St.Label({text: 'Brightness', style_class: 'ac-hw-power-label', x_expand: true}));
    const brightLbl = new St.Label({text: '80%', style_class: 'ac-hw-power-val'});
    brightHead.add_child(brightLbl);
    colorCard.add_child(brightHead);

    let localBright = 80;
    const brightRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
    const bMinus = new St.Button({label: '−', style_class: 'ac-hw-step-btn', can_focus: true});
    const bPlus = new St.Button({label: '+', style_class: 'ac-hw-step-btn', can_focus: true});
    const brightBar = new HwDragBar({
        interactive: true,
        palette: 'rgb',
        onPreview: f => {
            localBright = Math.round(f * 100);
            brightLbl.text = `${localBright}%`;
        },
        onCommit: f => {
            localBright = Math.round(f * 100);
            sendCmd(['light', 'brightness', `${localBright}`]);
        },
    });
    const stepBright = d => {
        localBright = clamp(localBright + d, 0, 100);
        brightLbl.text = `${localBright}%`;
        brightBar.setValues(localBright / 100, null, 'rgb');
        sendCmd(['light', 'brightness', `${localBright}`]);
    };
    bMinus.connect('clicked', () => stepBright(-10));
    bPlus.connect('clicked', () => stepBright(10));
    brightRow.add_child(bMinus);
    brightRow.add_child(brightBar);
    brightRow.add_child(bPlus);
    colorCard.add_child(brightRow);
    lightsPane.add_child(colorCard);

    // 2. Collapsed Effects & Zones Drawer
    const fxDrawer = makeDrawer('Effects & Zones', {
        summary: 'Static · Zones',
        onToggle: () => scheduleFit?.(),
    });
    const fxCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});

    const zoneRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const makeZoneBtn = (label, key) => {
        const b = new St.Button({label, style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
        b.connect('clicked', () => {
            const l = lastSnap?.lights ?? {};
            const cur = key === 'keyboard' ? l.keyboard_on : key === 'chassis' ? l.chassis_on : (l.power_button_on ?? l.power_btn_on);
            sendCmd(['light', 'zone', key, cur ? 'off' : 'on']);
        });
        return b;
    };
    const zKbdBtn = makeZoneBtn('Keyboard', 'keyboard');
    const zChassisBtn = makeZoneBtn('Chassis', 'chassis');
    const zPowerBtn = makeZoneBtn('Power Btn', 'power');
    zoneRow.add_child(zKbdBtn);
    zoneRow.add_child(zChassisBtn);
    zoneRow.add_child(zPowerBtn);
    fxCard.add_child(zoneRow);

    const fxRow1 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxRow2 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxBtns = new Map();
    LIGHT_MODES.forEach((m, idx) => {
        const b = new St.Button({
            label: m.label,
            style_class: 'ac-hw-chip ac-hw-chip-cyan',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
        });
        b.connect('clicked', () => sendCmd(['light', 'mode', m.key]));
        (idx < 3 ? fxRow1 : fxRow2).add_child(b);
        fxBtns.set(m.key, b);
    });
    fxCard.add_child(fxRow1);
    fxCard.add_child(fxRow2);

    const speedRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true, visible: false});
    const speedBtns = new Map();
    for (const sp of [{label: 'Slow', val: 25}, {label: 'Medium', val: 55}, {label: 'Fast', val: 90}]) {
        const b = new St.Button({label: sp.label, style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
        b.connect('clicked', () => sendCmd(['light', 'speed', `${sp.val}`]));
        speedRow.add_child(b);
        speedBtns.set(sp.val, b);
    }
    fxCard.add_child(speedRow);

    const fxCtrlLbl = new St.Label({text: '', style_class: 'ac-hw-card-sub'});
    fxCard.add_child(fxCtrlLbl);
    fxDrawer.body.add_child(fxCard);
    lightsPane.add_child(fxDrawer.box);
    actor.add_child(lightsPane);

    // =========================================================================================
    // Snapshot Applier (in-place updates, zero flicker!)
    // =========================================================================================
    const updateSnapshot = (snap, _streamActive, _lastErr) => {
        if (destroyed || !snap)
            return;
        lastSnap = snap;
        const pwr = snap.power ?? {};
        const fans = snap.fans ?? [];
        const readOnly = Boolean(snap.read_only) || !snap.daemon_connected;
        const daemonOutdated = !readOnly && versionLt(snap.version, MIN_DAEMON_VERSION);

        // Top CPU / GPU thermal strip
        cpuPill.val.text = fmtTemp(snap.cpu_temp_c);
        cpuPill.sub.text = fmtWatts(pwr.cpu_watts_live);
        gpuPill.val.text = fmtTemp(snap.gpu_temp_c ?? pwr.gpu_temp_c);
        gpuPill.sub.text = fmtWatts(pwr.gpu_watts_live);

        // Daemon / Safe-Mode / Conflict / Thermal-Guard / Persist-Error Notice Banner
        if ((snap.conflicts?.length ?? 0) > 0) {
            noticeBox.visible = true;
            noticeTitle.text = `Conflict: ${snap.conflicts.join(', ')}`;
            noticeText.text = 'Another thermal daemon is fighting for fan control. Run sudo ./install.sh --daemon.';
            noticeActionBtn.visible = Boolean(installDaemon);
            if (!daemonUpgrading)
                noticeActionBtn.label = 'Fix & Install Daemon (Password)';
        } else if (snap.faults?.safe_mode) {
            noticeBox.visible = true;
            noticeTitle.text = 'Safe Mode Active (Read-Only)';
            noticeText.text = snap.faults.safe_mode;
            noticeActionBtn.visible = false;
        } else if (readOnly) {
            noticeBox.visible = true;
            noticeTitle.text = 'Read-Only Telemetry Mode';
            noticeText.text = 'Install ai-controld once to unlock instant fans, Max Temp Guard, power limits & AlienFX.';
            noticeActionBtn.visible = Boolean(installDaemon);
            if (!daemonUpgrading)
                noticeActionBtn.label = 'Install Daemon (Password)';
        } else if (daemonOutdated) {
            noticeBox.visible = true;
            noticeTitle.text = `Daemon update ready (v${snap.version || '1.0.0'} → v${MIN_DAEMON_VERSION})`;
            noticeText.text = 'Adds boot-safe Thermal Guard floors, instant lock-free IPC & 3-tier sensor caching.';
            noticeActionBtn.visible = Boolean(installDaemon);
            if (!daemonUpgrading)
                noticeActionBtn.label = 'Upgrade Daemon (Password)';
        } else if (snap.faults?.fan_stall) {
            noticeBox.visible = true;
            noticeTitle.text = 'Hardware Fan Warning (0 RPM Detected)';
            noticeText.text = snap.faults.fan_stall;
            noticeActionBtn.visible = false;
        } else if (snap.faults?.thermal_guard) {
            noticeBox.visible = true;
            noticeTitle.text = 'Thermal Guard Safety Notice';
            noticeText.text = snap.faults.thermal_guard;
            noticeActionBtn.visible = false;
        } else if (snap.persist_error) {
            noticeBox.visible = true;
            noticeTitle.text = 'Config Warning';
            noticeText.text = snap.persist_error;
            noticeActionBtn.visible = false;
        } else {
            noticeBox.visible = false;
            noticeActionBtn.visible = false;
        }

        // Max Temp Guard card sync (boot-safe 60°C–80°C)
        const nowMs = Date.now();
        const cap = nowMs < pendingTempCapUntilMs && pendingTempCap !== undefined
            ? pendingTempCap
            : (pwr.max_temp_c ?? snap.config?.power?.max_temp_c ?? null);
        if (nowMs >= pendingTempCapUntilMs)
            pendingTempCap = undefined;
        const capKey = cap === null || cap === undefined ? 'off' : String(cap);
        for (const [k, b] of guardBtns) {
            b.checked = k === capKey;
            b.reactive = !readOnly;
        }
        if (cap !== null && cap !== undefined) {
            if (pwr.thermal_guard_active) {
                guardCard.add_style_class_name('ac-hw-guard-clamping');
                guardBadge.text = `CLAMPING ≤ ${cap}°C`;
                guardBadge.style_class = 'ac-hw-guard-badge ac-hw-guard-badge-hot';
            } else {
                guardCard.remove_style_class_name('ac-hw-guard-clamping');
                guardBadge.text = `≤ ${cap}°C Armed`;
                guardBadge.style_class = 'ac-hw-guard-badge ac-hw-guard-badge-ok';
            }
            guardNoteLbl.text = pwr.thermal_guard_note || `Monitoring CPU/GPU <= ${cap}°C (safe >=30W floor)`;
        } else {
            guardCard.remove_style_class_name('ac-hw-guard-clamping');
            guardBadge.text = 'Off';
            guardBadge.style_class = 'ac-hw-guard-badge';
            guardNoteLbl.text = pwr.thermal_guard_note || 'Select 60°C–80°C for safe cooling (disarms on reboot · >=30W floor)';
        }

        // Cooling Summary + Quick Controls (surface stalled 0 RPM fans explicitly!)
        const cpuFans = fans.filter(f => f.role === 'cpu').map(f => f.rpm);
        const gpuFans = fans.filter(f => f.role === 'gpu').map(f => f.rpm);
        const fmtRoleRpm = rpms => {
            if (rpms.length === 0)
                return '–';
            const maxR = Math.max(...rpms);
            const hasZero = rpms.some(r => r === 0);
            if (hasZero && maxR >= 1500)
                return `0 / ${maxR.toLocaleString()}!`;
            return maxR.toLocaleString();
        };
        fanSummaryVal.text = fans.length > 0
            ? `CPU ${fmtRoleRpm(cpuFans)} · GPU ${fmtRoleRpm(gpuFans)} RPM`
            : 'No fans detected';
        guardOverrideNote.visible = Boolean(pwr.thermal_guard_active);

        allAutoBtn.reactive = !readOnly;
        allMaxBtn.reactive = !readOnly;
        allMaxBtn.label = pwr.gmode_active
            ? 'MAX Active (G-Mode)'
            : (pwr.gmode_ready ? 'All MAX (G-Mode)' : 'All MAX (100%)');

        const manualCnt = fans.filter(f => f.mode !== 'auto').length;
        fansDrawer.setSummary(manualCnt > 0 ? `${fans.length} fans · ${manualCnt} manual` : `${fans.length} fans · Auto`);

        // Individual fan cards (created once per hardware topology)
        const sig = fans.map(f => f.index).join(',');
        if (sig !== fanSig) {
            fanSig = sig;
            for (const old of fanCards.values())
                old.destroyTimer?.();
            fanCards.clear();
            fansList.destroy_all_children();
            if (fans.length === 0) {
                fansList.add_child(new St.Label({text: 'No controllable fans detected.', style_class: 'ac-hw-card-sub'}));
            } else {
                for (const f of fans) {
                    const entry = createFanCard(f);
                    fanCards.set(f.index, entry);
                    fansList.add_child(entry.card);
                }
            }
            scheduleFit?.();
        }

        for (const f of fans) {
            const entry = fanCards.get(f.index);
            if (!entry)
                continue;
            const liveMode = f.mode || 'auto';
            entry.mode = liveMode;
            const usePending = entry.pendingMode !== null && nowMs < entry.pendingUntilMs && entry.pendingMode !== liveMode;
            if (!usePending)
                entry.pendingMode = null;
            const effMode = usePending ? entry.pendingMode : liveMode;

            entry.observedMax = Math.max(f.observed_max_rpm || 0, f.hw_max_rpm || 0, 3000);
            entry.nameLbl.text = f.label;
            entry.rpmLbl.text = `${f.rpm} RPM`;
            entry.metaLbl.text = `Peak ${entry.observedMax} RPM · ${f.boost_pct}%`;

            if (f.ec_floor_active) {
                entry.flagChip.text = 'EC Floor';
                entry.flagChip.visible = true;
            } else if (f.at_physical_max) {
                entry.flagChip.text = 'Max RPM';
                entry.flagChip.visible = true;
            } else {
                entry.flagChip.visible = false;
            }

            for (const [mk, mb] of entry.modeBtns) {
                mb.checked = mk === effMode;
                mb.reactive = !readOnly;
            }

            const rpmFrac = clamp(f.rpm / Math.max(entry.observedMax, 1), 0, 1);
            const showCtrl = effMode === 'boost' || effMode === 'rpm';
            entry.ctrlWrap.visible = showCtrl;
            entry.slimBar.visible = !showCtrl;
            if (!showCtrl) {
                entry.slimBar.setValues(rpmFrac, null, effMode === 'max' ? 'fire' : 'muted');
            } else if (!entry.dragBar.isDragging) {
                if (effMode === 'boost') {
                    entry.targetBoostPct = f.boost_pct;
                    entry.targetLbl.text = `Target ${f.boost_pct}%`;
                    entry.dragBar.setValues(f.boost_pct / 100, rpmFrac, 'cyan');
                } else {
                    const ceiling = Math.max(entry.observedMax, f.target_rpm || 3500, 5500);
                    entry.targetRpm = f.target_rpm || 3500;
                    entry.targetLbl.text = `Target ${entry.targetRpm} RPM`;
                    entry.dragBar.setValues(entry.targetRpm / ceiling, rpmFrac, 'cyan');
                }
            }
            entry.dragBar.setDisabled(readOnly);
            entry.minusBtn.reactive = !readOnly;
            entry.plusBtn.reactive = !readOnly;
            entry.applyBtn.reactive = !readOnly;
        }

        // Performance sub-tab
        const p = pwr;
        const choices = (p.profile_choices ?? ['quiet', 'balanced', 'performance'])
            .filter(c => c !== 'custom');
        const pSig = choices.join(',');
        if (pSig !== profileSig) {
            profileSig = pSig;
            profBtns.clear();
            profRow.destroy_all_children();
            for (const c of choices) {
                const b = new St.Button({
                    label: PROFILE_LABELS[c] || c,
                    style_class: 'ac-hw-chip ac-hw-chip-cyan',
                    toggle_mode: true,
                    x_expand: true,
                    can_focus: true,
                });
                b.connect('clicked', () => sendCmd(['profile', c], `Power mode → ${PROFILE_LABELS[c] || c}`));
                profRow.add_child(b);
                profBtns.set(c, b);
            }
        }
        profVal.text = PROFILE_LABELS[p.profile] || p.profile || 'Balanced';
        for (const [c, b] of profBtns) {
            b.checked = p.profile === c;
            b.reactive = !readOnly;
        }

        const cpuCapStr = p.cpu_pl1_w ? `${p.cpu_pl1_w}W cap` : 'auto';
        const gpuCapStr = p.gpu_limit_w ? `${p.gpu_limit_w}W cap` : 'auto';
        powerSummaryLbl.text = `CPU ${fmtWatts(p.cpu_watts_live) || '—'} (${cpuCapStr}) · GPU ${fmtWatts(p.gpu_watts_live) || '—'} (${gpuCapStr})`;

        const uncapped = Boolean(p.uncapped);
        if (uncapped)
            uncapCard.add_style_class_name('ac-hw-uncapped-on');
        else
            uncapCard.remove_style_class_name('ac-hw-uncapped-on');
        uncapSub.text = uncapped ? '195W CPU / 175W GPU Active' : 'Stock Thermal Limits';
        uncapBtn.reactive = !readOnly;
        stockBtn.reactive = !readOnly;

        pl1Row.val.text = p.cpu_pl1_w ? `${p.cpu_pl1_w}W` : '–';
        for (const [w, b] of pl1Row.map) {
            b.checked = p.cpu_pl1_w !== null && Math.abs(p.cpu_pl1_w - w) <= 5;
            b.reactive = !readOnly;
        }
        pl2Row.val.text = p.cpu_pl2_w ? `${p.cpu_pl2_w}W` : '–';
        for (const [w, b] of pl2Row.map) {
            b.checked = p.cpu_pl2_w !== null && Math.abs(p.cpu_pl2_w - w) <= 5;
            b.reactive = !readOnly;
        }
        gpuRow.val.text = p.gpu_limit_w ? `${p.gpu_limit_w}W` : '–';
        for (const [w, b] of gpuRow.map) {
            b.checked = p.gpu_limit_w !== null && Math.abs(p.gpu_limit_w - w) <= 5;
            b.reactive = !readOnly && Boolean(p.gpu_limit_writable);
        }

        const govIsPerf = p.cpu_governor === 'performance';
        govRow.val.text = govIsPerf ? 'Performance' : 'Balanced';
        for (const [g, b] of govRow.map) {
            b.checked = p.cpu_governor === g;
            b.reactive = !readOnly;
        }

        // Disable EPP cleanly when governor == performance (intel_pstate forces EPP=performance)
        eppRow.val.text = govIsPerf ? 'Locked (Perf gov)' : (EPP_LABELS[p.cpu_epp] || p.cpu_epp || '–');
        for (const [e, b] of eppRow.map) {
            b.checked = !govIsPerf && p.cpu_epp === e;
            b.reactive = !readOnly && !govIsPerf;
        }

        const turboOn = p.turbo_enabled !== false;
        turboBtn.checked = turboOn;
        turboBtn.label = `Turbo Boost: ${turboOn ? 'ON' : 'OFF'}`;
        turboBtn.reactive = !readOnly;

        const hwpOn = Boolean(p.hwp_dynamic_boost);
        hwpBtn.checked = hwpOn;
        hwpBtn.label = `Dynamic Boost: ${hwpOn ? 'ON' : 'OFF'}`;
        hwpBtn.reactive = !readOnly;

        // Hide BIOS TCC Ceiling when BIOS has locked MSR 0x1A2
        const tccWritable = p.tcc_writable !== false;
        tccRow.wrap.visible = tccWritable;
        if (tccWritable) {
            const tccOff = p.tcc_offset_c ?? 0;
            tccRow.val.text = `${p.tcc_ceiling_c ?? (100 - tccOff)}°C`;
            for (const [off, b] of tccRow.map) {
                b.checked = tccOff === off;
                b.reactive = !readOnly;
            }
        }

        // In-place Board Sensors (zero destroy_all_children!)
        const extra = (snap.temps ?? [])
            .filter(t => t.label !== 'CPU Package' && t.label !== 'GPU (NVIDIA)')
            .slice(0, 4);
        sensorEmptyLbl.visible = extra.length === 0;
        for (let i = 0; i < sensorPool.length; i++) {
            const chip = sensorPool[i];
            if (i < extra.length) {
                const t = extra[i];
                chip.text = `${t.label.replace(' (EC)', ' EC')} ${Math.round(t.temp_c)}°`;
                chip.visible = true;
            } else {
                chip.visible = false;
            }
        }

        // Lighting sub-tab
        const l = snap.lights ?? {};
        const isStealth = Boolean(l.stealth ?? l.stealth_off);
        const lDisabled = readOnly || !l.available;
        powerLightBtn.checked = !isStealth;
        powerLightBtn.label = isStealth ? 'Off' : 'On';
        powerLightBtn.reactive = !lDisabled;
        colorCurLbl.text = isStealth ? 'Off' : `#${(l.color1 || '00d4ff').toUpperCase()}`;

        for (const [hex, btn] of swatchBtns) {
            btn.checked = !isStealth && (l.color1 || '').toLowerCase() === hex;
            btn.reactive = !lDisabled;
        }
        const br = clamp(l.brightness ?? 80, 0, 100);
        if (!brightBar.isDragging) {
            localBright = br;
            brightLbl.text = `${br}%`;
            brightBar.setValues(br / 100, null, 'rgb');
        }
        brightBar.setDisabled(lDisabled);
        bMinus.reactive = !lDisabled;
        bPlus.reactive = !lDisabled;

        zKbdBtn.checked = Boolean(l.keyboard_on);
        zKbdBtn.reactive = !lDisabled && Boolean(l.keyboard_present);
        zChassisBtn.checked = Boolean(l.chassis_on);
        zChassisBtn.reactive = !lDisabled && Boolean(l.chassis_present);
        zPowerBtn.checked = Boolean(l.power_button_on ?? l.power_btn_on);
        zPowerBtn.reactive = !lDisabled && Boolean(l.chassis_present);

        const activeMode = l.mode || 'static';
        for (const [mk, b] of fxBtns) {
            b.checked = activeMode === mk;
            b.reactive = !lDisabled;
        }
        speedRow.visible = activeMode !== 'static';
        const spd = l.speed ?? 50;
        for (const [val, b] of speedBtns) {
            b.checked = Math.abs(spd - val) <= 15;
            b.reactive = !lDisabled;
        }
        const modeObj = LIGHT_MODES.find(m => m.key === activeMode);
        fxDrawer.setSummary(`${modeObj?.label || 'Static'} · ${isStealth ? 'Off' : `${br}%`}`);

        const ctrls = [];
        if (l.keyboard_present)
            ctrls.push('Keyboard APIv5');
        if (l.chassis_present)
            ctrls.push('AW-ELC APIv4');
        fxCtrlLbl.text = ctrls.join(' + ') || 'No AlienFX HID detected';
    };

    const getBadgeLevel = snap => {
        if (!snap)
            return 'idle';
        const hot = Math.max(snap.cpu_temp_c ?? 0, snap.gpu_temp_c ?? 0);
        if (hot >= 94 || (!snap.ok && !snap.read_only))
            return 'bad';
        if ((snap.conflicts?.length ?? 0) > 0 || snap.power?.uncapped || hot >= 85)
            return 'warn';
        return 'ok';
    };

    return {
        actor,
        updateSnapshot,
        applySnapshot: (snap, meta) => updateSnapshot(snap, meta?.streamActive, meta?.lastError),
        getBadgeLevel,
        badgeLevel: getBadgeLevel,
        selectSubTab,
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
            for (const entry of fanCards.values())
                entry.destroyTimer?.();
        },
    };
}
