// AI Control Center — Tab 2: Hardware Control (Fans, Uncapped Power & Thermals, AlienFX RGB).
//
// Exported contract for ui.js:
//   export function createHardwareTab({ ext, runHwCmd, loadIcon, scheduleFit })
//     -> { actor, updateSnapshot(snap, streamActive, lastErr), getBadgeLevel(snap), selectSubTab(key), destroy() }
//
// Zero-flicker in-place updates: fan cards & control rows are built once per hardware signature
// and mutated in place on 500 ms telemetry ticks so dragging, hover, and focus never stutter.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

const UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);
const ALIGN = Clutter.ActorAlign;
const VERT = Clutter.Orientation.VERTICAL;

const FAN_MODES = [
    {key: 'auto', label: 'Auto', cls: 'ac-hw-mode-auto'},
    {key: 'boost', label: 'Boost', cls: ''},
    {key: 'rpm', label: 'RPM', cls: ''},
    {key: 'max', label: 'MAX', cls: 'ac-hw-mode-max'},
];

const TEMP_GUARD_ROWS = [
    [
        {val: 35, label: '35°C'},
        {val: 40, label: '40°C'},
        {val: 45, label: '45°C'},
        {val: 55, label: '55°C'},
    ],
    [
        {val: 65, label: '65°C'},
        {val: 70, label: '70°C'},
        {val: null, label: 'Off'},
    ],
];

const SUB_TABS = [
    {key: 'fans', label: 'Fans', cls: ''},
    {key: 'power', label: 'Power', cls: 'ac-hw-sub-power'},
    {key: 'lights', label: 'Lights', cls: 'ac-hw-sub-lights'},
];

const PROFILE_LABELS = {
    'low-power': 'Low',
    'quiet': 'Quiet',
    'balanced': 'Balanced',
    'balanced-performance': 'Bal+',
    'performance': 'Perf',
    'custom': 'Custom',
};

const EPP_LABELS = {
    'performance': 'Perf',
    'balance_performance': 'Bal+',
    'default': 'Default',
    'balance_power': 'Bal-',
    'power': 'Power',
};

const LIGHT_PRESETS = [
    [
        {name: 'Cyan', hex: '00d4ff'},
        {name: 'Mint', hex: '00ff88'},
        {name: 'Violet', hex: '8e5cf6'},
        {name: 'Crimson', hex: 'ff2a44'},
    ],
    [
        {name: 'Amber', hex: 'ff9900'},
        {name: 'Emerald', hex: '22dd77'},
        {name: 'Blue', hex: '3b7cf5'},
        {name: 'White', hex: 'ffffff'},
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
// Interactive Cairo DragBar (click, drag, scroll wheel, optional live actual-RPM needle overlay)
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
            this.connect('leave-event', () => {
                if (this._dragging) {
                    this._dragging = false;
                    this._onCommit?.(this._fraction);
                }
                return Clutter.EVENT_PROPAGATE;
            });
            this.connect('scroll-event', (_a, ev) => {
                if (this._disabled)
                    return Clutter.EVENT_PROPAGATE;
                const dir = ev.get_scroll_direction();
                let delta = 0;
                if (dir === Clutter.ScrollDirection.UP || dir === Clutter.ScrollDirection.RIGHT)
                    delta = 0.05;
                else if (dir === Clutter.ScrollDirection.DOWN || dir === Clutter.ScrollDirection.LEFT)
                    delta = -0.05;
                else
                    return Clutter.EVENT_PROPAGATE;
                this._fraction = clamp(this._fraction + delta, 0, 1);
                this.queue_repaint();
                this._onPreview?.(this._fraction);
                this._onCommit?.(this._fraction);
                return Clutter.EVENT_STOP;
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
        const [w, h] = this.get_surface_size();
        if (w <= 0 || h <= 0) {
            cr.$dispose();
            return;
        }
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
                grad.addColorStopRGBA(0, 0.95, 0.62, 0.24, 0.95);
                grad.addColorStopRGBA(1, 0.91, 0.31, 0.26, 0.95);
            } else if (this._palette === 'rgb') {
                grad.addColorStopRGBA(0, 0.56, 0.36, 0.96, 0.95);
                grad.addColorStopRGBA(1, 0.85, 0.27, 0.94, 0.95);
            } else if (this._palette === 'muted') {
                grad.addColorStopRGBA(0, 0.62, 0.78, 0.92, 0.65);
                grad.addColorStopRGBA(1, 0.35, 0.62, 0.92, 0.78);
            } else {
                grad.addColorStopRGBA(0, 0.10, 0.72, 0.84, 0.95);
                grad.addColorStopRGBA(1, 0.23, 0.49, 0.96, 0.95);
            }
            cr.setSource(grad);
            cr.fill();
        }

        if (this._marker !== null) {
            const mx = clamp(w * this._marker, 2, w - 2);
            cr.setSourceRGBA(1, 1, 1, 0.92);
            cr.setLineWidth(2);
            cr.moveTo(mx, Math.max(1, y - 2));
            cr.lineTo(mx, Math.min(h - 1, y + trackH + 2));
            cr.stroke();
        }

        if (this._interactive) {
            const kx = clamp(w * this._fraction, 6, w - 6);
            cr.arc(kx, h / 2, Math.min(6.5, h / 2 - 1), 0, Math.PI * 2);
            cr.setSourceRGBA(1, 1, 1, this._dragging ? 1.0 : 0.92);
            cr.fill();
        }

        cr.$dispose();
    }
});

// ---------------------------------------------------------------------------------------------
// Tab 2 Controller
// ---------------------------------------------------------------------------------------------

const MIN_DAEMON_VERSION = '1.2.0';

function versionLt(cur, min) {
    if (!cur || typeof cur !== 'string')
        return true;
    const a = cur.split('.').map(n => parseInt(n, 10) || 0);
    const b = min.split('.').map(n => parseInt(n, 10) || 0);
    for (let i = 0; i < 3; i++) {
        if ((a[i] || 0) !== (b[i] || 0))
            return (a[i] || 0) < (b[i] || 0);
    }
    return false;
}

export function createHardwareTab({runHwCmd: rawRunHwCmd, installDaemon = null, scheduleFit = null}) {
    let destroyed = false;
    let subTab = 'fans';
    let lastSnap = null;
    let fanSig = '';
    const fanCards = new Map();
    let profileSig = '';
    const profileBtns = new Map();
    let govSig = '';
    const govBtns = new Map();
    let eppSig = '';
    const eppBtns = new Map();

    const actor = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-root'});

    // 1. Live CPU & GPU thermal + watt strip
    const thermalsStrip = new St.BoxLayout({style_class: 'ac-hw-thermals', x_expand: true});
    const makeMetric = (key, dotCls) => {
        const pill = new St.BoxLayout({style_class: 'ac-hw-metric', x_expand: true, y_align: ALIGN.CENTER});
        const dot = new St.Widget({style_class: `ac-hw-dot ${dotCls}`, y_align: ALIGN.CENTER});
        const kLbl = new St.Label({text: key, style_class: 'ac-hw-metric-key', y_align: ALIGN.CENTER});
        const vLbl = new St.Label({text: '–', style_class: 'ac-hw-metric-val', y_align: ALIGN.CENTER});
        const sLbl = new St.Label({text: '', style_class: 'ac-hw-metric-sub', x_expand: true, x_align: ALIGN.END, y_align: ALIGN.CENTER});
        pill.add_child(dot);
        pill.add_child(kLbl);
        pill.add_child(vLbl);
        pill.add_child(sLbl);
        return {pill, vLbl, sLbl};
    };
    const cpuPill = makeMetric('CPU', 'ac-hw-dot-cpu');
    const gpuPill = makeMetric('GPU', 'ac-hw-dot-gpu');
    thermalsStrip.add_child(cpuPill.pill);
    thermalsStrip.add_child(gpuPill.pill);
    actor.add_child(thermalsStrip);

    // 2. Notice strip (conflicts / read-only daemon / outdated daemon with 1-click pkexec password popup)
    const noticeBox = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-notice', visible: false});
    const noticeTitle = new St.Label({style_class: 'ac-hw-notice-title'});
    const noticeText = new St.Label({style_class: 'ac-hw-notice-text'});
    noticeText.clutter_text.line_wrap = true;
    const noticeActionBtn = new St.Button({
        label: 'Upgrade Daemon (Password)',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        visible: false,
        can_focus: true,
        x_expand: true,
    });
    noticeBox.add_child(noticeTitle);
    noticeBox.add_child(noticeText);
    noticeBox.add_child(noticeActionBtn);
    actor.add_child(noticeBox);

    let daemonUpgrading = false;
    const triggerDaemonUpgrade = async (afterArgs = null) => {
        if (!installDaemon || daemonUpgrading)
            return;
        daemonUpgrading = true;
        noticeActionBtn.reactive = false;
        noticeActionBtn.label = 'Waiting for password…';
        showFeedback('Enter password in popup to upgrade hardware daemon…');
        try {
            await installDaemon();
            if (destroyed)
                return;
            showFeedback(`Daemon upgraded to v${MIN_DAEMON_VERSION} · applying settings…`);
            if (afterArgs)
                await runHwCmd(afterArgs);
        } catch (err) {
            if (!destroyed) {
                noticeBox.visible = true;
                noticeTitle.text = 'Daemon upgrade failed';
                noticeText.text = `${err?.message || err}`.slice(0, 180);
            }
        } finally {
            daemonUpgrading = false;
            if (!destroyed) {
                noticeActionBtn.reactive = true;
                noticeActionBtn.label = 'Upgrade Daemon (Password)';
            }
        }
    };
    noticeActionBtn.connect('clicked', () => triggerDaemonUpgrade(null));

    const runHwCmd = args => Promise.resolve(rawRunHwCmd(args)).then(res => {
        if (destroyed)
            return res;
        if (res && typeof res === 'object') {
            if (res.ok === false && res.error) {
                noticeBox.visible = true;
                noticeTitle.text = 'Hardware command rejected';
                noticeText.text = `${res.error}`.slice(0, 180);
            } else if (res.last_action_note) {
                showFeedback(res.last_action_note);
            }
        }
        return res;
    }).catch(err => {
        if (!destroyed && err) {
            noticeBox.visible = true;
            noticeTitle.text = 'Hardware command failed';
            noticeText.text = `${err?.message || err}`.slice(0, 180);
        }
    });

    // Inline confirmation banner inside Hardware tab (instant proof that fan/temp commands applied)
    let feedbackTimerId = 0;
    const feedbackBar = new St.Label({
        text: '',
        style_class: 'ac-hw-feedback',
        visible: false,
        x_expand: true,
    });
    feedbackBar.clutter_text.line_wrap = true;
    actor.add_child(feedbackBar);

    const showFeedback = msg => {
        if (destroyed || !msg)
            return;
        feedbackBar.text = `✓ ${msg}`;
        feedbackBar.visible = true;
        if (feedbackTimerId) {
            GLib.source_remove(feedbackTimerId);
            feedbackTimerId = 0;
        }
        feedbackTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 4, () => {
            feedbackTimerId = 0;
            if (!destroyed)
                feedbackBar.visible = false;
            return GLib.SOURCE_REMOVE;
        });
    };

    // 3. Sub-tab switcher: Fans | Power | Lights
    const subBar = new St.BoxLayout({style_class: 'ac-hw-subtabs', x_expand: true});
    const subButtons = new Map();
    const panes = {};

    const selectSubTab = key => {
        subTab = key;
        for (const [k, b] of subButtons)
            b.checked = k === key;
        for (const [k, p] of Object.entries(panes))
            p.visible = k === key;
        scheduleFit?.();
    };

    for (const s of SUB_TABS) {
        const btn = new St.Button({
            label: s.label,
            style_class: `ac-hw-subtab ${s.cls}`.trim(),
            toggle_mode: true,
            checked: s.key === subTab,
            x_expand: true,
            can_focus: true,
            accessible_name: `Hardware ${s.label}`,
        });
        btn.connect('clicked', () => selectSubTab(s.key));
        subBar.add_child(btn);
        subButtons.set(s.key, btn);
    }
    actor.add_child(subBar);

    // =========================================================================================
    // Sub-tab A: Individual Fans + Hard Max Temp Guard
    // =========================================================================================
    const fansPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    panes.fans = fansPane;

    // Max Temp Guard card (enforces <= 70°C hard ceiling via RAPL + Turbo + G-Mode fans)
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
                const needsUpgrade = Boolean(
                    installDaemon
                    && preset.val !== null
                    && preset.val < 45
                    && versionLt(lastSnap?.version, MIN_DAEMON_VERSION)
                );
                if (needsUpgrade) {
                    triggerDaemonUpgrade(['temp-cap', key]);
                    return;
                }
                showFeedback(preset.val === null ? 'Thermal Guard disabled' : `Applying <= ${preset.val}°C Thermal Guard…`);
                runHwCmd(['temp-cap', key]).then(res => {
                    if (destroyed || !installDaemon || preset.val === null)
                        return;
                    const applied = res?.power?.max_temp_c;
                    if (Number.isFinite(applied) && applied > preset.val)
                        triggerDaemonUpgrade(['temp-cap', key]);
                });
            });
            guardRow.add_child(btn);
            guardBtns.set(key, btn);
        }
        guardCard.add_child(guardRow);
    }
    const guardNoteLbl = new St.Label({
        text: 'Locks CPU/GPU <= ceiling using P-State, RAPL, Turbo cut & Max Fans',
        style_class: 'ac-hw-card-sub',
    });
    guardNoteLbl.clutter_text.line_wrap = true;
    guardCard.add_child(guardNoteLbl);
    fansPane.add_child(guardCard);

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
        showFeedback('Applying All Auto (EC control)…');
        runHwCmd(['auto-all']);
    });
    const allMaxBtn = new St.Button({label: 'All MAX (100%)', style_class: 'ac-hw-btn ac-hw-btn-fire', x_expand: true, can_focus: true});
    allMaxBtn.connect('clicked', () => {
        const until = Date.now() + 1500;
        for (const entry of fanCards.values()) {
            entry.pendingMode = 'max';
            entry.pendingUntilMs = until;
            for (const [mk, b] of entry.modeBtns)
                b.checked = mk === 'max';
            entry.ctrlWrap.visible = false;
            entry.slimBar.visible = true;
            entry.slimBar.setValues(1.0, null, 'fire');
        }
        showFeedback('Engaging All MAX (255/255 full overdrive)…');
        runHwCmd(['max-all']);
    });
    masterRow.add_child(allAutoBtn);
    masterRow.add_child(allMaxBtn);
    fansPane.add_child(masterRow);

    const fansList = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    fansList.add_child(new St.Label({text: 'Waiting for fan telemetry…', style_class: 'ac-hw-card-sub', x_align: ALIGN.CENTER}));
    fansPane.add_child(fansList);
    actor.add_child(fansPane);

    const fanPeakMax = fan => Math.max(fan.observed_max_rpm || 0, fan.hw_max_rpm || 0, fan.rpm || 0, 5000);

    const createFanCard = fan => {
        const idx = fan.index;
        const card = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});

        const top = new St.BoxLayout({style_class: 'ac-hw-fan-top', x_expand: true, y_align: ALIGN.CENTER});
        const dot = new St.Widget({
            style_class: `ac-hw-dot ${fan.role === 'gpu' ? 'ac-hw-dot-gpu' : 'ac-hw-dot-cpu'}`,
            y_align: ALIGN.CENTER,
        });
        const nameLbl = new St.Label({text: fan.label, style_class: 'ac-hw-fan-name', x_expand: true, y_align: ALIGN.CENTER});
        const rpmLbl = new St.Label({text: '0 RPM', style_class: 'ac-hw-fan-rpm', y_align: ALIGN.CENTER});
        const metaLbl = new St.Label({text: '0%', style_class: 'ac-hw-fan-meta', y_align: ALIGN.CENTER});
        top.add_child(dot);
        top.add_child(nameLbl);
        top.add_child(rpmLbl);
        top.add_child(metaLbl);
        card.add_child(top);

        const modeStrip = new St.BoxLayout({style_class: 'ac-hw-mode-strip', x_expand: true});
        const modeBtns = new Map();
        const slimBar = new HwDragBar({interactive: false, palette: 'cyan'});
        const ctrlWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-target-row', visible: false});
        const sliderRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
        const minusBtn = new St.Button({label: '−', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: `Decrease ${fan.label}`});
        const plusBtn = new St.Button({label: '+', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: `Increase ${fan.label}`});
        const targetLbl = new St.Label({text: '', style_class: 'ac-hw-target-label', x_expand: true, y_align: ALIGN.CENTER});
        const flagChip = new St.Label({text: '', style_class: 'ac-hw-flag-chip', visible: false, y_align: ALIGN.CENTER});
        const applyBtn = new St.Button({
            label: 'Apply',
            style_class: 'ac-hw-apply-btn',
            can_focus: true,
            y_align: ALIGN.CENTER,
            accessible_name: `Apply ${fan.label}`,
        });

        let applyFlashTimerId = 0;
        const flashApplied = () => {
            if (destroyed)
                return;
            applyBtn.label = '✓ Set';
            applyBtn.add_style_class_name('ac-hw-apply-done');
            if (applyFlashTimerId) {
                GLib.source_remove(applyFlashTimerId);
                applyFlashTimerId = 0;
            }
            applyFlashTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 1200, () => {
                applyFlashTimerId = 0;
                if (!destroyed) {
                    applyBtn.label = 'Apply';
                    applyBtn.remove_style_class_name('ac-hw-apply-done');
                }
                return GLib.SOURCE_REMOVE;
            });
        };

        const commitDraft = (entry, modeOverride = null) => {
            const f = entry.lastFan;
            if (!f)
                return;
            const m = modeOverride ?? entry.pendingMode ?? f.mode;
            entry.pendingMode = m;
            entry.pendingUntilMs = Date.now() + 1500;
            if (m === 'boost') {
                const raw = clamp(Math.round(entry.draftBoostRaw ?? f.target_boost_raw ?? f.boost_raw ?? 128), 0, 255);
                entry.draftBoostRaw = raw;
                targetLbl.text = `Boost ${Math.round(raw * 100 / 255)}% (${raw}/255)`;
                flashApplied();
                showFeedback(`Applying ${f.label} -> Boost ${Math.round(raw * 100 / 255)}%…`);
                runHwCmd(['fan', String(idx), 'boost', String(raw), '--raw']);
            } else if (m === 'rpm') {
                const maxRpm = fanPeakMax(f) + 400;
                const rpm = clamp(Math.round((entry.draftTargetRpm ?? f.target_rpm ?? f.rpm ?? 4000) / 50) * 50, 0, maxRpm);
                entry.draftTargetRpm = rpm;
                targetLbl.text = `Target ${rpm} RPM (max ~${fanPeakMax(f)})`;
                flashApplied();
                showFeedback(`Applying ${f.label} -> ${rpm} RPM…`);
                runHwCmd(['fan', String(idx), 'rpm', String(rpm)]);
            } else if (m === 'auto' || m === 'max') {
                showFeedback(`Applying ${f.label} -> ${m.toUpperCase()}…`);
                runHwCmd(['fan', String(idx), m]);
            }
        };

        for (const m of FAN_MODES) {
            const btn = new St.Button({
                label: m.label,
                style_class: `ac-hw-mode-btn ${m.cls}`.trim(),
                toggle_mode: true,
                x_expand: true,
                can_focus: true,
                accessible_name: `${fan.label} ${m.label}`,
            });
            btn.connect('clicked', () => {
                const entry = fanCards.get(idx);
                const f = entry?.lastFan;
                if (!entry || !f)
                    return;
                entry.pendingMode = m.key;
                entry.pendingUntilMs = Date.now() + 1500;
                for (const [mk, b] of modeBtns)
                    b.checked = mk === m.key;
                if (m.key === 'auto' || m.key === 'max') {
                    ctrlWrap.visible = false;
                    slimBar.visible = true;
                    if (m.key === 'max')
                        slimBar.setValues(1.0, null, 'fire');
                    commitDraft(entry, m.key);
                } else if (m.key === 'boost') {
                    ctrlWrap.visible = true;
                    slimBar.visible = false;
                    const raw = (f.boost_raw > 0 ? f.boost_raw : 179); // default 70% when toggling Boost
                    entry.draftBoostRaw = raw;
                    dragBar.setValues(raw / 255, null, 'cyan');
                    commitDraft(entry, 'boost');
                } else if (m.key === 'rpm') {
                    ctrlWrap.visible = true;
                    slimBar.visible = false;
                    const cur = f.target_rpm > 0 ? f.target_rpm : Math.max(3500, Math.round((f.rpm || 4000) / 100) * 100);
                    entry.draftTargetRpm = cur;
                    const maxRpm = fanPeakMax(f) + 400;
                    dragBar.setValues(clamp(cur / maxRpm, 0, 1), clamp(f.rpm / maxRpm, 0, 1), 'cyan');
                    commitDraft(entry, 'rpm');
                }
                scheduleFit?.();
            });
            modeStrip.add_child(btn);
            modeBtns.set(m.key, btn);
        }
        card.add_child(modeStrip);
        card.add_child(slimBar);

        const dragBar = new HwDragBar({
            interactive: true,
            palette: 'cyan',
            onPreview: frac => {
                const entry = fanCards.get(idx);
                const f = entry?.lastFan;
                if (!entry || !f)
                    return;
                const mode = entry.pendingMode ?? f.mode;
                if (mode === 'boost') {
                    const raw = clamp(Math.round(frac * 255), 0, 255);
                    entry.draftBoostRaw = raw;
                    targetLbl.text = `Boost ${Math.round(frac * 100)}% (${raw}/255)`;
                } else if (mode === 'rpm') {
                    const maxRpm = fanPeakMax(f) + 400;
                    const rpm = clamp(Math.round((frac * maxRpm) / 100) * 100, 0, maxRpm);
                    entry.draftTargetRpm = rpm;
                    targetLbl.text = `Target ${rpm} RPM`;
                }
            },
            onCommit: frac => {
                const entry = fanCards.get(idx);
                const f = entry?.lastFan;
                if (!entry || !f)
                    return;
                const mode = entry.pendingMode ?? f.mode;
                if (mode === 'boost') {
                    entry.draftBoostRaw = clamp(Math.round(frac * 255), 0, 255);
                    commitDraft(entry, 'boost');
                } else if (mode === 'rpm') {
                    const maxRpm = fanPeakMax(f) + 400;
                    entry.draftTargetRpm = clamp(Math.round((frac * maxRpm) / 100) * 100, 0, maxRpm);
                    commitDraft(entry, 'rpm');
                }
            },
        });

        const stepFan = dir => {
            const entry = fanCards.get(idx);
            const f = entry?.lastFan;
            if (!entry || !f)
                return;
            const mode = entry.pendingMode ?? f.mode;
            if (mode === 'boost') {
                const baseRaw = entry.draftBoostRaw ?? f.target_boost_raw ?? f.boost_raw ?? 0;
                const nextPct = clamp(Math.round(baseRaw * 100 / 255) + dir * 5, 0, 100);
                const nextRaw = clamp(Math.round(nextPct * 255 / 100), 0, 255);
                entry.draftBoostRaw = nextRaw;
                dragBar.setValues(nextRaw / 255, null, 'cyan');
                commitDraft(entry, 'boost');
            } else if (mode === 'rpm') {
                const maxRpm = fanPeakMax(f) + 400;
                const cur = entry.draftTargetRpm ?? f.target_rpm ?? f.rpm ?? 3500;
                const nextRpm = clamp(Math.round((cur + dir * 250) / 50) * 50, 0, maxRpm);
                entry.draftTargetRpm = nextRpm;
                dragBar.setValues(clamp(nextRpm / maxRpm, 0, 1), clamp(f.rpm / maxRpm, 0, 1), 'cyan');
                commitDraft(entry, 'rpm');
            }
        };
        minusBtn.connect('clicked', () => stepFan(-1));
        plusBtn.connect('clicked', () => stepFan(+1));
        applyBtn.connect('clicked', () => {
            const entry = fanCards.get(idx);
            if (entry)
                commitDraft(entry);
        });

        sliderRow.add_child(minusBtn);
        sliderRow.add_child(dragBar);
        sliderRow.add_child(plusBtn);
        ctrlWrap.add_child(sliderRow);

        const targetRow = new St.BoxLayout({style_class: 'ac-hw-target-row', x_expand: true, y_align: ALIGN.CENTER});
        targetRow.add_child(targetLbl);
        targetRow.add_child(flagChip);
        targetRow.add_child(applyBtn);
        ctrlWrap.add_child(targetRow);
        card.add_child(ctrlWrap);

        return {
            index: idx, card, nameLbl, rpmLbl, metaLbl, modeBtns, slimBar,
            ctrlWrap, minusBtn, plusBtn, dragBar, targetLbl, flagChip, applyBtn,
            lastFan: fan,
            pendingMode: null,
            pendingUntilMs: 0,
            draftBoostRaw: fan.target_boost_raw ?? fan.boost_raw ?? 0,
            draftTargetRpm: fan.target_rpm ?? fan.rpm ?? 3500,
            destroyTimer() {
                if (applyFlashTimerId) {
                    GLib.source_remove(applyFlashTimerId);
                    applyFlashTimerId = 0;
                }
            },
        };
    };

    // =========================================================================================
    // Sub-tab B: Uncapped Power & Thermals
    // =========================================================================================
    const powerPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    panes.power = powerPane;

    const uncapCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-uncap'});
    const uncapTitle = new St.Label({text: 'Maximum Physical Power', style_class: 'ac-hw-card-title'});
    const uncapSub = new St.Label({
        text: 'Unlock CPU PL1/PL2 (MSR + MMIO), GPU limit, Perf & 100°C ceiling',
        style_class: 'ac-hw-card-sub',
    });
    uncapSub.clutter_text.line_wrap = true;
    uncapCard.add_child(uncapTitle);
    uncapCard.add_child(uncapSub);
    const uncapBtns = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const uncapBtn = new St.Button({label: 'Unleash Max Watts', style_class: 'ac-hw-btn ac-hw-btn-fire', x_expand: true, can_focus: true});
    uncapBtn.connect('clicked', () => runHwCmd(['uncap']));
    const stockBtn = new St.Button({label: 'Reset Stock', style_class: 'ac-hw-btn', can_focus: true});
    stockBtn.connect('clicked', () => runHwCmd(['stock']));
    uncapBtns.add_child(uncapBtn);
    uncapBtns.add_child(stockBtn);
    uncapCard.add_child(uncapBtns);
    powerPane.add_child(uncapCard);

    const profCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const profHead = new St.BoxLayout({x_expand: true});
    profHead.add_child(new St.Label({text: 'Thermal Profile', style_class: 'ac-hw-card-title', x_expand: true}));
    const profCurLbl = new St.Label({text: '–', style_class: 'ac-hw-card-sub'});
    profHead.add_child(profCurLbl);
    profCard.add_child(profHead);
    const profRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    profCard.add_child(profRow);
    powerPane.add_child(profCard);

    const makeWattRow = (title, field, presets) => {
        const box = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
        const top = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
        const lbl = new St.Label({text: title, style_class: 'ac-hw-power-label', x_expand: true, y_align: ALIGN.CENTER});
        const val = new St.Label({text: '–', style_class: 'ac-hw-power-val', y_align: ALIGN.CENTER});
        const stepBox = new St.BoxLayout({style_class: 'ac-hw-pill-row', y_align: ALIGN.CENTER});
        const minusBtn = new St.Button({label: '−', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: `Decrease ${title}`});
        const plusBtn = new St.Button({label: '+', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: `Increase ${title}`});
        stepBox.add_child(minusBtn);
        stepBox.add_child(plusBtn);
        top.add_child(lbl);
        top.add_child(val);
        top.add_child(stepBox);
        box.add_child(top);

        const chipsRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
        const presetButtons = new Map();
        for (const w of presets) {
            const b = new St.Button({label: `${w}W`, style_class: 'ac-hw-chip', toggle_mode: true, x_expand: true, can_focus: true});
            b.connect('clicked', () => runHwCmd(['power', field, String(w)]));
            chipsRow.add_child(b);
            presetButtons.set(w, b);
        }
        const autoBtn = new St.Button({label: 'Auto', style_class: 'ac-hw-chip', toggle_mode: true, x_expand: true, can_focus: true});
        autoBtn.connect('clicked', () => runHwCmd(['power', field, 'auto']));
        chipsRow.add_child(autoBtn);
        box.add_child(chipsRow);

        const getBounds = () => {
            const p = lastSnap?.power ?? {};
            if (field === 'cpu_pl1_w')
                return [p.cpu_pl1_w ?? 65, 15, p.cpu_pl_max_w ?? 195];
            if (field === 'cpu_pl2_w')
                return [p.cpu_pl2_w ?? 100, 15, p.cpu_pl_max_w ?? 195];
            return [p.gpu_limit_w ?? 125, p.gpu_min_w ?? 25, p.gpu_max_w ?? 175];
        };
        minusBtn.connect('clicked', () => {
            const [cur, lo] = getBounds();
            runHwCmd(['power', field, String(Math.max(lo, cur - 10))]);
        });
        plusBtn.connect('clicked', () => {
            const [cur, _lo, hi] = getBounds();
            runHwCmd(['power', field, String(Math.min(hi, cur + 10))]);
        });
        return {box, val, minusBtn, plusBtn, presetButtons, autoBtn};
    };

    const cpuCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const cpuHead = new St.BoxLayout({x_expand: true});
    cpuHead.add_child(new St.Label({text: 'CPU Power (MSR + MMIO)', style_class: 'ac-hw-card-title', x_expand: true}));
    const cpuPwrSub = new St.Label({text: '–', style_class: 'ac-hw-card-sub'});
    cpuHead.add_child(cpuPwrSub);
    cpuCard.add_child(cpuHead);
    const pl1Ctrl = makeWattRow('PL1 Sustained', 'cpu_pl1_w', [45, 85, 125, 165, 195]);
    const pl2Ctrl = makeWattRow('PL2 Turbo Burst', 'cpu_pl2_w', [65, 115, 155, 195]);
    cpuCard.add_child(pl1Ctrl.box);
    cpuCard.add_child(pl2Ctrl.box);
    powerPane.add_child(cpuCard);

    const gpuCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const gpuHead = new St.BoxLayout({x_expand: true});
    const gpuTitle = new St.Label({text: 'GPU Power', style_class: 'ac-hw-card-title', x_expand: true});
    const gpuSub = new St.Label({text: '–', style_class: 'ac-hw-card-sub'});
    gpuHead.add_child(gpuTitle);
    gpuHead.add_child(gpuSub);
    gpuCard.add_child(gpuHead);
    const gpuLimitCtrl = makeWattRow('GPU Limit', 'gpu_limit_w', [80, 125, 150, 175]);
    gpuCard.add_child(gpuLimitCtrl.box);
    const gpuLockedLbl = new St.Label({text: '', style_class: 'ac-hw-card-sub', visible: false});
    gpuLockedLbl.clutter_text.line_wrap = true;
    gpuCard.add_child(gpuLockedLbl);
    powerPane.add_child(gpuCard);

    const tuneCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    tuneCard.add_child(new St.Label({text: 'CPU Tuning & Thermal Ceiling', style_class: 'ac-hw-card-title'}));
    const govWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
    govWrap.add_child(new St.Label({text: 'Governor', style_class: 'ac-hw-power-label'}));
    const govRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    govWrap.add_child(govRow);
    tuneCard.add_child(govWrap);

    const eppWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
    eppWrap.add_child(new St.Label({text: 'Energy Preference (EPP)', style_class: 'ac-hw-power-label'}));
    const eppRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    eppWrap.add_child(eppRow);
    tuneCard.add_child(eppWrap);

    const togRow = new St.BoxLayout({style_class: 'ac-hw-power-row', x_expand: true});
    const togBtns = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const turboBtn = new St.Button({label: 'Turbo: ON', style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
    turboBtn.connect('clicked', () => runHwCmd(['power', 'turbo_enabled', (lastSnap?.power?.turbo_enabled ?? true) ? 'false' : 'true']));
    const hwpBtn = new St.Button({label: 'HWP Boost: OFF', style_class: 'ac-hw-chip ac-hw-chip-cyan', toggle_mode: true, x_expand: true, can_focus: true});
    hwpBtn.connect('clicked', () => runHwCmd(['power', 'hwp_dynamic_boost', (lastSnap?.power?.hwp_dynamic_boost ?? false) ? 'false' : 'true']));
    togBtns.add_child(turboBtn);
    togBtns.add_child(hwpBtn);
    togRow.add_child(togBtns);
    tuneCard.add_child(togRow);

    const tccWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
    const tccHead = new St.BoxLayout({x_expand: true});
    tccHead.add_child(new St.Label({text: 'TCC Throttle Ceiling', style_class: 'ac-hw-power-label', x_expand: true}));
    const tccVal = new St.Label({text: '100°C', style_class: 'ac-hw-power-val'});
    tccHead.add_child(tccVal);
    tccWrap.add_child(tccHead);
    const tccRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const tccBtns = new Map();
    for (const [offset, label] of [[15, '85°C'], [10, '90°C'], [5, '95°C'], [0, '100°C']]) {
        const b = new St.Button({label, style_class: 'ac-hw-chip', toggle_mode: true, x_expand: true, can_focus: true});
        b.connect('clicked', () => runHwCmd(['power', 'tcc_offset_c', String(offset)]));
        tccRow.add_child(b);
        tccBtns.set(offset, b);
    }
    tccWrap.add_child(tccRow);
    tuneCard.add_child(tccWrap);
    powerPane.add_child(tuneCard);

    const sensorCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    sensorCard.add_child(new St.Label({text: 'Board & Storage Sensors', style_class: 'ac-hw-card-title'}));
    const sensorBox = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    sensorCard.add_child(sensorBox);
    powerPane.add_child(sensorCard);
    actor.add_child(powerPane);

    // =========================================================================================
    // Sub-tab C: AlienFX RGB Lights (Per-Key Darfon Keyboard + AW-ELC Chassis)
    // =========================================================================================
    const lightsPane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    panes.lights = lightsPane;

    const lightsMaster = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const stealthBtn = new St.Button({label: 'Stealth Off', style_class: 'ac-hw-btn', x_expand: true, can_focus: true});
    stealthBtn.connect('clicked', () => runHwCmd(['light', 'off']));
    const lightsOnBtn = new St.Button({label: 'Lights On', style_class: 'ac-hw-btn ac-hw-btn-rgb', x_expand: true, can_focus: true});
    lightsOnBtn.connect('clicked', () => runHwCmd(['light', 'on']));
    lightsMaster.add_child(stealthBtn);
    lightsMaster.add_child(lightsOnBtn);
    lightsPane.add_child(lightsMaster);

    const colorCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const colorHead = new St.BoxLayout({x_expand: true});
    colorHead.add_child(new St.Label({text: 'AlienFX Color', style_class: 'ac-hw-card-title', x_expand: true}));
    const colorCurLbl = new St.Label({text: '#00D4FF', style_class: 'ac-hw-card-sub'});
    colorHead.add_child(colorCurLbl);
    colorCard.add_child(colorHead);

    const swatchBtns = new Map();
    for (const row of LIGHT_PRESETS) {
        const sRow = new St.BoxLayout({style_class: 'ac-hw-swatch-row', x_expand: true});
        for (const preset of row) {
            const btn = new St.Button({
                style_class: 'ac-hw-swatch',
                toggle_mode: true,
                x_expand: true,
                can_focus: true,
                accessible_name: `Light color ${preset.name}`,
            });
            const inner = new St.BoxLayout({style_class: 'ac-hw-swatch-inner', x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
            const dot = new St.Widget({style_class: 'ac-hw-swatch-dot', y_align: ALIGN.CENTER});
            dot.set_style(`background-color: #${preset.hex};`);
            inner.add_child(dot);
            inner.add_child(new St.Label({text: preset.name, y_align: ALIGN.CENTER}));
            btn.set_child(inner);
            btn.connect('clicked', () => runHwCmd(['light', 'color', preset.hex]));
            sRow.add_child(btn);
            swatchBtns.set(preset.hex, btn);
        }
        colorCard.add_child(sRow);
    }
    lightsPane.add_child(colorCard);

    // Brightness + Zones card
    const brightCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const bHead = new St.BoxLayout({x_expand: true});
    bHead.add_child(new St.Label({text: 'Brightness & Zones', style_class: 'ac-hw-card-title', x_expand: true}));
    const brightLbl = new St.Label({text: '80%', style_class: 'ac-hw-card-sub'});
    bHead.add_child(brightLbl);
    brightCard.add_child(bHead);

    const bRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
    const bMinus = new St.Button({label: '−', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: 'Decrease Light Brightness'});
    const bPlus = new St.Button({label: '+', style_class: 'ac-hw-step-btn', can_focus: true, accessible_name: 'Increase Light Brightness'});
    const brightBar = new HwDragBar({
        interactive: true,
        palette: 'rgb',
        onPreview: frac => {
            brightLbl.text = `${Math.round(frac * 100)}%`;
        },
        onCommit: frac => runHwCmd(['light', 'brightness', String(clamp(Math.round(frac * 100), 0, 100))]),
    });
    bMinus.connect('clicked', () => {
        const cur = lastSnap?.lights?.brightness ?? 80;
        runHwCmd(['light', 'brightness', String(clamp(cur - 10, 0, 100))]);
    });
    bPlus.connect('clicked', () => {
        const cur = lastSnap?.lights?.brightness ?? 80;
        runHwCmd(['light', 'brightness', String(clamp(cur + 10, 0, 100))]);
    });
    bRow.add_child(bMinus);
    bRow.add_child(brightBar);
    bRow.add_child(bPlus);
    brightCard.add_child(bRow);

    const zoneRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const makeZoneBtn = (zoneKey, label) => {
        const b = new St.Button({
            label,
            style_class: 'ac-hw-chip ac-hw-chip-rgb',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
            accessible_name: `Light zone ${label}`,
        });
        b.connect('clicked', () => {
            const l = lastSnap?.lights ?? {};
            const cur = zoneKey === 'keyboard' ? l.keyboard_on
                : zoneKey === 'chassis' ? l.chassis_on : (l.power_button_on ?? l.power_btn_on);
            runHwCmd(['light', 'zone', zoneKey, cur ? 'off' : 'on']);
        });
        return b;
    };
    const zKbdBtn = makeZoneBtn('keyboard', 'Keyboard');
    const zChassisBtn = makeZoneBtn('chassis', 'Chassis');
    const zPowerBtn = makeZoneBtn('power', 'Power Btn');
    zoneRow.add_child(zKbdBtn);
    zoneRow.add_child(zChassisBtn);
    zoneRow.add_child(zPowerBtn);
    brightCard.add_child(zoneRow);
    lightsPane.add_child(brightCard);

    // Effects card
    const fxCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const fxHead = new St.BoxLayout({x_expand: true});
    fxHead.add_child(new St.Label({text: 'Hardware Effect', style_class: 'ac-hw-card-title', x_expand: true}));
    const fxCtrlLbl = new St.Label({text: 'Darfon APIv5 + AW-ELC', style_class: 'ac-hw-card-sub'});
    fxHead.add_child(fxCtrlLbl);
    fxCard.add_child(fxHead);

    const fxRow1 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxRow2 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxBtns = new Map();
    LIGHT_MODES.forEach((m, i) => {
        const b = new St.Button({
            label: m.label,
            style_class: 'ac-hw-chip ac-hw-chip-rgb',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
            accessible_name: `Light mode ${m.label}`,
        });
        b.connect('clicked', () => runHwCmd(['light', 'mode', m.key]));
        (i < 3 ? fxRow1 : fxRow2).add_child(b);
        fxBtns.set(m.key, b);
    });
    fxCard.add_child(fxRow1);
    fxCard.add_child(fxRow2);

    const speedRow = new St.BoxLayout({style_class: 'ac-hw-power-row', x_expand: true});
    const speedHead = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true, y_align: ALIGN.CENTER});
    speedHead.add_child(new St.Label({text: 'Effect Speed', style_class: 'ac-hw-power-label', x_expand: true, y_align: ALIGN.CENTER}));
    const speedBtns = new Map();
    for (const [val, lbl] of [[25, 'Slow'], [55, 'Med'], [85, 'Fast']]) {
        const b = new St.Button({label: lbl, style_class: 'ac-hw-chip ac-hw-chip-rgb', toggle_mode: true, can_focus: true});
        b.connect('clicked', () => runHwCmd(['light', 'speed', String(val)]));
        speedHead.add_child(b);
        speedBtns.set(val, b);
    }
    speedRow.add_child(speedHead);
    fxCard.add_child(speedRow);
    lightsPane.add_child(fxCard);
    actor.add_child(lightsPane);

    // =========================================================================================
    // Snapshot Updater (In-Place, Zero Flicker)
    // =========================================================================================

    const syncWattRow = (ctrl, liveW, cfgW, readOnly, mmioW) => {
        if (Number.isFinite(liveW)) {
            const mmioNote = Number.isFinite(mmioW) && mmioW !== liveW ? ` (MMIO ${mmioW}W)` : '';
            ctrl.val.text = `${liveW}W${mmioNote}`;
        } else {
            ctrl.val.text = '–';
        }
        ctrl.minusBtn.reactive = !readOnly;
        ctrl.plusBtn.reactive = !readOnly;
        ctrl.autoBtn.reactive = !readOnly;
        ctrl.autoBtn.checked = cfgW === null || cfgW === undefined;
        for (const [w, b] of ctrl.presetButtons) {
            b.reactive = !readOnly;
            b.checked = cfgW === w;
        }
    };

    const updateSnapshot = snap => {
        if (!snap || typeof snap !== 'object')
            return;
        lastSnap = snap;
        const readOnly = Boolean(snap.read_only || !snap.daemon_connected);

        // Top thermal strip
        cpuPill.vLbl.text = fmtTemp(snap.cpu_temp_c);
        cpuPill.sLbl.text = fmtWatts(snap.power?.cpu_watts_live) || (snap.power?.cpu_pl1_w ? `PL1 ${snap.power.cpu_pl1_w}W` : '');
        gpuPill.vLbl.text = fmtTemp(snap.gpu_temp_c);
        gpuPill.sLbl.text = fmtWatts(snap.power?.gpu_watts_live);

        // Notice banner (conflicts / read-only / outdated daemon with 1-click pkexec popup)
        const pwr = snap.power ?? {};
        const fans = Array.isArray(snap.fans) ? snap.fans : [];
        const conflicts = Array.isArray(snap.conflicts) ? snap.conflicts : [];
        const daemonOutdated = !readOnly && versionLt(snap.version, MIN_DAEMON_VERSION);
        if (conflicts.length > 0) {
            noticeBox.visible = true;
            noticeTitle.text = 'AWCC daemon conflict detected';
            noticeText.text = conflicts[0];
            noticeActionBtn.visible = false;
        } else if (readOnly) {
            noticeBox.visible = true;
            noticeTitle.text = 'Hardware daemon stopped (read-only)';
            noticeText.text = 'Click below to start ai-controld with a password prompt.';
            noticeActionBtn.visible = Boolean(installDaemon);
            if (!daemonUpgrading)
                noticeActionBtn.label = 'Start Daemon (Password)';
        } else if (daemonOutdated) {
            noticeBox.visible = true;
            noticeTitle.text = `Daemon update ready (v${snap.version || '1.0.0'} → v${MIN_DAEMON_VERSION})`;
            noticeText.text = 'Unlocks 35°C / 40°C Ice Guard & full x17 R2 fan overdrive (zero reboot).';
            noticeActionBtn.visible = Boolean(installDaemon);
            if (!daemonUpgrading)
                noticeActionBtn.label = 'Upgrade Daemon (Password)';
        } else {
            noticeBox.visible = false;
            noticeActionBtn.visible = false;
        }

        // Thermal Guard card sync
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
            guardNoteLbl.text = pwr.thermal_guard_note || `Monitoring CPU/GPU <= ${cap}°C via RAPL, Turbo & Fans`;
        } else {
            guardCard.remove_style_class_name('ac-hw-guard-clamping');
            guardBadge.text = 'Off';
            guardBadge.style_class = 'ac-hw-guard-badge';
            guardNoteLbl.text = 'Select 35°C–70°C to enforce a hard ceiling via P-State, RAPL & Max Fans';
        }

        // Fans sub-tab
        allAutoBtn.reactive = !readOnly;
        allMaxBtn.reactive = !readOnly;
        allMaxBtn.label = pwr.gmode_active
            ? 'G-MODE MAX ACTIVE'
            : (pwr.gmode_ready ? 'All MAX (G-Mode)' : 'All MAX (100%)');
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
            entry.lastFan = f;
            entry.nameLbl.text = f.label;
            entry.rpmLbl.text = `${f.rpm} RPM`;
            entry.metaLbl.text = `${f.boost_pct}% (${f.boost_raw})`;

            const isPending = nowMs < entry.pendingUntilMs && entry.pendingMode !== null;
            const uiMode = isPending ? entry.pendingMode : f.mode;
            if (!isPending)
                entry.pendingMode = null;

            for (const [mKey, btn] of entry.modeBtns) {
                btn.checked = uiMode === mKey;
                btn.reactive = !readOnly;
            }
            const peak = fanPeakMax(f);
            const liveFrac = clamp(f.rpm / peak, 0, 1);
            if (uiMode === 'boost' || uiMode === 'rpm') {
                entry.slimBar.visible = false;
                entry.ctrlWrap.visible = true;
                entry.minusBtn.reactive = !readOnly;
                entry.plusBtn.reactive = !readOnly;
                entry.applyBtn.reactive = !readOnly;
                entry.dragBar.setDisabled(readOnly);
                if (uiMode === 'boost') {
                    const rawVal = isPending ? (entry.draftBoostRaw ?? f.target_boost_raw ?? f.boost_raw) : (f.target_boost_raw ?? f.boost_raw);
                    if (!isPending && !entry.dragBar.isDragging)
                        entry.draftBoostRaw = rawVal;
                    const frac = clamp(rawVal / 255, 0, 1);
                    if (!entry.dragBar.isDragging) {
                        entry.dragBar.setValues(frac, null, 'cyan');
                        entry.targetLbl.text = `Boost ${Math.round(frac * 100)}% (${rawVal}/255)`;
                    }
                    entry.flagChip.visible = false;
                } else {
                    const maxRpm = peak + 400;
                    const tgtRpm = isPending ? (entry.draftTargetRpm ?? f.target_rpm ?? f.rpm) : (f.target_rpm || 0);
                    if (!isPending && !entry.dragBar.isDragging)
                        entry.draftTargetRpm = tgtRpm;
                    if (!entry.dragBar.isDragging) {
                        entry.dragBar.setValues(clamp(tgtRpm / maxRpm, 0, 1), clamp(f.rpm / maxRpm, 0, 1), 'cyan');
                        entry.targetLbl.text = `Target ${tgtRpm} RPM (max ~${peak})`;
                    }
                    if (f.ec_floor_active) {
                        entry.flagChip.text = 'EC floor';
                        entry.flagChip.visible = true;
                    } else if (f.at_physical_max) {
                        entry.flagChip.text = 'Phys max';
                        entry.flagChip.visible = true;
                    } else {
                        entry.flagChip.visible = false;
                    }
                }
            } else {
                entry.ctrlWrap.visible = false;
                entry.slimBar.visible = true;
                entry.slimBar.setValues(liveFrac, null, uiMode === 'max' ? 'fire' : 'muted');
            }
        }

        // Power sub-tab
        const p = snap.power ?? {};
        const cfgP = snap.config?.power ?? {};
        if (p.uncapped) {
            uncapCard.add_style_class_name('ac-hw-uncapped-on');
            uncapTitle.text = 'UNCAPPED · Max Watts Active';
            uncapBtn.label = 'Re-apply Max Watts';
        } else {
            uncapCard.remove_style_class_name('ac-hw-uncapped-on');
            uncapTitle.text = 'Maximum Physical Power';
            uncapBtn.label = `Unleash Max Watts (${p.cpu_pl_max_w ?? 195}W)`;
        }
        uncapBtn.reactive = !readOnly;
        stockBtn.reactive = !readOnly;

        const choices = Array.isArray(p.profile_choices) ? p.profile_choices : [];
        const pSig = choices.join(',');
        if (pSig !== profileSig) {
            profileSig = pSig;
            profileBtns.clear();
            profRow.destroy_all_children();
            for (const c of choices) {
                const b = new St.Button({
                    label: PROFILE_LABELS[c] ?? c,
                    style_class: 'ac-hw-chip',
                    toggle_mode: true,
                    x_expand: true,
                    can_focus: true,
                    accessible_name: `Profile ${c}`,
                });
                b.connect('clicked', () => runHwCmd(['profile', c]));
                profRow.add_child(b);
                profileBtns.set(c, b);
            }
        }
        profCurLbl.text = p.profile ?? '–';
        for (const [k, b] of profileBtns) {
            b.checked = p.profile === k;
            b.reactive = !readOnly;
        }

        const liveCpu = Number.isFinite(p.cpu_watts_live) ? `Live ${p.cpu_watts_live.toFixed(1)}W · ` : '';
        cpuPwrSub.text = `${liveCpu}Max ${p.cpu_pl_max_w ?? 195}W`;
        syncWattRow(pl1Ctrl, p.cpu_pl1_w, cfgP.cpu_pl1_w, readOnly, p.cpu_mmio_pl1_w);
        syncWattRow(pl2Ctrl, p.cpu_pl2_w, cfgP.cpu_pl2_w, readOnly, p.cpu_mmio_pl2_w);

        const hasGpu = Boolean(p.gpu_name || Number.isFinite(p.gpu_watts_live) || p.gpu_max_w);
        gpuCard.visible = hasGpu;
        if (hasGpu) {
            gpuTitle.text = p.gpu_name ? p.gpu_name.replace('NVIDIA GeForce ', '') : 'NVIDIA GPU';
            const parts = [];
            if (Number.isFinite(p.gpu_watts_live))
                parts.push(`${p.gpu_watts_live.toFixed(0)}W`);
            if (Number.isFinite(p.gpu_util_pct))
                parts.push(`${p.gpu_util_pct}%`);
            if (Number.isFinite(p.gpu_clock_mhz))
                parts.push(`${p.gpu_clock_mhz}MHz`);
            gpuSub.text = parts.join(' · ') || '–';
            if (p.gpu_limit_writable) {
                gpuLimitCtrl.box.visible = true;
                gpuLockedLbl.visible = false;
                syncWattRow(gpuLimitCtrl, p.gpu_limit_w, cfgP.gpu_limit_w, readOnly, null);
            } else {
                gpuLimitCtrl.box.visible = false;
                gpuLockedLbl.visible = true;
                gpuLockedLbl.text = `Current cap ${p.gpu_limit_w ?? p.gpu_default_w ?? '–'}W (board ceiling ${p.gpu_max_w ?? 175}W via Dynamic Boost; Perf unlocks headroom).`;
            }
        }

        const govs = Array.isArray(p.cpu_governor_choices) ? p.cpu_governor_choices : [];
        if (govs.join(',') !== govSig) {
            govSig = govs.join(',');
            govBtns.clear();
            govRow.destroy_all_children();
            for (const g of ['auto', ...govs]) {
                const b = new St.Button({
                    label: g === 'auto' ? 'Auto' : (g === 'performance' ? 'Perf' : 'Powersave'),
                    style_class: 'ac-hw-chip ac-hw-chip-cyan',
                    toggle_mode: true,
                    x_expand: true,
                    can_focus: true,
                });
                b.connect('clicked', () => runHwCmd(['power', 'cpu_governor', g]));
                govRow.add_child(b);
                govBtns.set(g, b);
            }
        }
        const activeGov = cfgP.cpu_governor ?? 'auto';
        for (const [k, b] of govBtns) {
            b.checked = activeGov === k;
            b.reactive = !readOnly;
        }

        const epps = Array.isArray(p.cpu_epp_choices) ? p.cpu_epp_choices.filter(e => e !== 'default') : [];
        if (epps.join(',') !== eppSig) {
            eppSig = epps.join(',');
            eppBtns.clear();
            eppRow.destroy_all_children();
            for (const e of ['auto', ...epps]) {
                const b = new St.Button({
                    label: e === 'auto' ? 'Auto' : (EPP_LABELS[e] ?? e),
                    style_class: 'ac-hw-chip ac-hw-chip-cyan',
                    toggle_mode: true,
                    x_expand: true,
                    can_focus: true,
                });
                b.connect('clicked', () => runHwCmd(['power', 'cpu_epp', e]));
                eppRow.add_child(b);
                eppBtns.set(e, b);
            }
        }
        const activeEpp = cfgP.cpu_epp ?? 'auto';
        for (const [k, b] of eppBtns) {
            b.checked = activeEpp === k;
            b.reactive = !readOnly;
        }

        const turboOn = Boolean(p.turbo_enabled);
        turboBtn.checked = turboOn;
        turboBtn.label = `Turbo: ${turboOn ? 'ON' : 'OFF'}`;
        turboBtn.reactive = !readOnly;

        const hwpOn = Boolean(p.hwp_dynamic_boost);
        hwpBtn.checked = hwpOn;
        hwpBtn.label = `HWP Boost: ${hwpOn ? 'ON' : 'OFF'}`;
        hwpBtn.reactive = !readOnly;

        const tccOff = p.tcc_offset_c ?? 0;
        tccVal.text = `${p.tcc_ceiling_c ?? (100 - tccOff)}°C`;
        for (const [off, b] of tccBtns) {
            b.checked = tccOff === off;
            b.reactive = !readOnly;
        }

        sensorBox.destroy_all_children();
        const extra = (snap.temps ?? []).filter(t => t.label !== 'CPU Package' && t.label !== 'GPU (NVIDIA)').slice(0, 4);
        if (extra.length === 0) {
            sensorBox.add_child(new St.Label({text: 'No extra board sensors', style_class: 'ac-hw-card-sub'}));
        } else {
            for (const t of extra) {
                sensorBox.add_child(new St.Label({
                    text: `${t.label.replace(' (EC)', ' EC')} ${Math.round(t.temp_c)}°`,
                    style_class: 'ac-hw-sensor-chip',
                    x_expand: true,
                    x_align: ALIGN.CENTER,
                }));
            }
        }

        // AlienFX Lights sub-tab
        const l = snap.lights ?? {};
        const isStealth = Boolean(l.stealth ?? l.stealth_off);
        const lDisabled = readOnly || !l.available;
        stealthBtn.reactive = !lDisabled;
        lightsOnBtn.reactive = !lDisabled;
        colorCurLbl.text = isStealth ? 'STEALTH OFF' : `#${(l.color1 || '00d4ff').toUpperCase()}`;
        for (const [hex, btn] of swatchBtns) {
            btn.checked = !isStealth && (l.color1 || '').toLowerCase() === hex;
            btn.reactive = !lDisabled;
        }
        const br = clamp(l.brightness ?? 80, 0, 100);
        if (!brightBar.isDragging) {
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
        getBadgeLevel,
        selectSubTab,
        destroy() {
            destroyed = true;
            if (feedbackTimerId) {
                GLib.source_remove(feedbackTimerId);
                feedbackTimerId = 0;
            }
            for (const entry of fanCards.values())
                entry.destroyTimer?.();
        },
    };
}
