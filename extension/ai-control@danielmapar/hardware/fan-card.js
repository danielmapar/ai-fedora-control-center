// AI Fedora Control Center — Individual Fan Card Factory & Syncer.
// Zero static sibling imports: receives widgets, dragMod, HwDragBar via opts.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import St from 'gi://St';

const VERT = Clutter.Orientation.VERTICAL;

const FAN_MODES = [
    {key: 'auto', label: 'Auto', cls: 'ac-hw-mode-auto'},
    {key: 'boost', label: 'Boost', cls: ''},
    {key: 'rpm', label: 'RPM', cls: ''},
    {key: 'max', label: 'MAX', cls: 'ac-hw-mode-max'},
];

export function createFanCard(fan, {
    widgets,
    dragMod,
    HwDragBar,
    sendCmd,
    showFeedback,
    scheduleFit,
    scrollIntoView,
    isDestroyed,
}) {
    const {
        ALIGN, clamp, fmtRpm, setChecked, setLabel, setStyleFlag, setText, setVisible,
    } = widgets;
    const {
        clampFanRpm, fanRpmCeiling, fractionToTargetRpm, quantizeFanRpm,
        rpmToFraction, stepNumericValue, MIN_FAN_TARGET_RPM,
    } = dragMod;

    const card = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card ac-hw-fan-card'});

    const top = new St.BoxLayout({style_class: 'ac-hw-fan-top', x_expand: true, y_align: ALIGN.CENTER});
    const dotCls = fan.role === 'gpu' ? 'ac-hw-dot-gpu' : 'ac-hw-dot-cpu';
    top.add_child(new St.Widget({style_class: `ac-hw-dot ${dotCls}`, y_align: ALIGN.CENTER}));
    const nameLbl = new St.Label({text: fan.label, style_class: 'ac-hw-fan-name', x_expand: true, y_align: ALIGN.CENTER});
    const rpmLbl = new St.Label({text: fmtRpm(fan.rpm), style_class: 'ac-hw-fan-rpm', y_align: ALIGN.CENTER});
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
        if (isDestroyed())
            return;
        if (entry.applyTimerId) {
            GLib.source_remove(entry.applyTimerId);
            entry.applyTimerId = 0;
        }
        if (ok) {
            setLabel(entry.applyBtn, 'Applied');
            setStyleFlag(entry.applyBtn, 'ac-hw-apply-done', true);
            showFeedback(labelText);
        } else {
            setLabel(entry.applyBtn, 'Apply');
            setStyleFlag(entry.applyBtn, 'ac-hw-apply-done', false);
        }
        entry.applyTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 2, () => {
            entry.applyTimerId = 0;
            if (!isDestroyed()) {
                setLabel(entry.applyBtn, 'Apply');
                setStyleFlag(entry.applyBtn, 'ac-hw-apply-done', false);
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
            // R4-08: Commit exact canonical target clamped to ceiling — ZERO second rounding above ceiling!
            const ceiling = fanRpmCeiling(entry, entry.targetRpm);
            const r = clampFanRpm(entry.targetRpm, ceiling);
            entry.targetRpm = r;
            sendCmd(['fan', `${entry.index}`, 'rpm', `${r}`]).then(res => {
                if (res && res.ok !== false && !res.error)
                    flashApplied(`${entry.nameLbl.text} targeting ${fmtRpm(r)}`, true);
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
            accessible_name: `${fan.label} mode ${m.label}`,
        });
        b.connect('key-focus-in', () => scrollIntoView?.(card));
        b.connect('clicked', () => {
            entry.pendingMode = m.key;
            entry.pendingUntilMs = Date.now() + 1800;
            for (const [mk, mb] of modeBtns)
                setChecked(mb, mk === m.key);
            if (m.key === 'auto') {
                setVisible(entry.ctrlWrap, false);
                setVisible(entry.slimBar, true);
                sendCmd(['fan', `${entry.index}`, 'auto'], `${entry.nameLbl.text} → Auto`);
            } else if (m.key === 'max') {
                setVisible(entry.ctrlWrap, false);
                setVisible(entry.slimBar, true);
                sendCmd(['fan', `${entry.index}`, 'max'], `${entry.nameLbl.text} → MAX`);
            } else if (m.key === 'boost') {
                const pct = entry.targetBoostPct > 0 ? entry.targetBoostPct : 65;
                entry.targetBoostPct = pct;
                setVisible(entry.ctrlWrap, true);
                setVisible(entry.slimBar, false);
                setText(entry.targetLbl, `Target ${pct}%`);
                entry.dragBar.setRange(0, 100, 5, '%', 1);
                entry.dragBar.setValues(pct / 100, null, 'cyan', `${pct}%`, pct);
                commitCurrent();
            } else if (m.key === 'rpm') {
                const ceiling = fanRpmCeiling(entry, entry.targetRpm);
                const rpm = entry.targetRpm >= MIN_FAN_TARGET_RPM
                    ? clampFanRpm(entry.targetRpm, ceiling)
                    : quantizeFanRpm(entry.observedMax * 0.65, ceiling);
                entry.targetRpm = rpm;
                setVisible(entry.ctrlWrap, true);
                setVisible(entry.slimBar, false);
                setText(entry.targetLbl, `Target ${fmtRpm(rpm)}`);
                entry.dragBar.setRange(MIN_FAN_TARGET_RPM, fanRpmCeiling(entry, rpm), 200, ' RPM', 100);
                entry.dragBar.setValues(rpmToFraction(entry, rpm), null, 'cyan', fmtRpm(rpm), rpm);
                commitCurrent();
            }
            scheduleFit?.();
        });
        modeStrip.add_child(b);
        modeBtns.set(m.key, b);
    }
    card.add_child(modeStrip);

    const slimBar = new HwDragBar({
        interactive: false,
        palette: 'cyan',
        accessibleName: `${fan.label} speed indicator`,
        minValue: 0,
        maxValue: entry.observedMax,
        stepValue: 100,
        unit: ' RPM',
    });
    card.add_child(slimBar);

    const ctrlWrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-target-row', visible: false});
    const targetHead = new St.BoxLayout({x_expand: true, y_align: ALIGN.CENTER});
    const targetLbl = new St.Label({text: '', style_class: 'ac-hw-target-label', x_expand: true, y_align: ALIGN.CENTER});
    const applyBtn = new St.Button({
        label: 'Apply',
        style_class: 'ac-hw-apply-btn',
        can_focus: true,
        y_align: ALIGN.CENTER,
        accessible_name: `Apply ${fan.label} target`,
    });
    applyBtn.connect('key-focus-in', () => scrollIntoView?.(card));
    applyBtn.connect('clicked', () => commitCurrent());
    targetHead.add_child(targetLbl);
    targetHead.add_child(applyBtn);

    const sliderRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
    const minusBtn = new St.Button({
        label: '−',
        style_class: 'ac-hw-step-btn',
        can_focus: true,
        accessible_name: `Decrease ${fan.label} target`,
    });
    const plusBtn = new St.Button({
        label: '+',
        style_class: 'ac-hw-step-btn',
        can_focus: true,
        accessible_name: `Increase ${fan.label} target`,
    });
    minusBtn.connect('key-focus-in', () => scrollIntoView?.(card));
    plusBtn.connect('key-focus-in', () => scrollIntoView?.(card));

    const dragBar = new HwDragBar({
        interactive: true,
        palette: 'cyan',
        accessibleName: `${fan.label} target slider`,
        minValue: 0,
        maxValue: 100,
        stepValue: 5,
        unit: '%',
        onFocus: () => scrollIntoView?.(card),
        onPreview: (frac, exactOverride = null) => {
            const effMode = entry.pendingMode || entry.mode;
            if (effMode === 'boost') {
                const p = exactOverride !== null ? clamp(Math.round(exactOverride), 0, 100) : Math.round(frac * 100);
                entry.targetBoostPct = p;
                setText(targetLbl, `Target ${p}%`);
                dragBar.setExactValue(p, `${p}%`);
            } else {
                const ceiling = fanRpmCeiling(entry, entry.targetRpm);
                const r = exactOverride !== null
                    ? clampFanRpm(exactOverride, ceiling)
                    : fractionToTargetRpm(entry, frac, entry.targetRpm);
                entry.targetRpm = r;
                setText(targetLbl, `Target ${fmtRpm(r)}`);
                dragBar.setExactValue(r, fmtRpm(r));
            }
        },
        onCommit: () => commitCurrent(),
    });

    const stepBy = dir => {
        const effMode = entry.pendingMode || entry.mode;
        if (effMode === 'boost') {
            entry.targetBoostPct = stepNumericValue(entry.targetBoostPct, dir * 5, 0, 100);
            setText(targetLbl, `Target ${entry.targetBoostPct}%`);
            dragBar.setValues(entry.targetBoostPct / 100, null, 'cyan', `${entry.targetBoostPct}%`, entry.targetBoostPct);
        } else {
            const ceiling = fanRpmCeiling(entry, entry.targetRpm);
            entry.targetRpm = stepNumericValue(entry.targetRpm, dir * 200, MIN_FAN_TARGET_RPM, ceiling);
            setText(targetLbl, `Target ${fmtRpm(entry.targetRpm)}`);
            dragBar.setValues(rpmToFraction(entry, entry.targetRpm), null, 'cyan', fmtRpm(entry.targetRpm), entry.targetRpm);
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
}

export function syncFanCard(entry, f, readOnly, nowMs, widgets, dragMod) {
    const {clamp, fmtRpm, setBtnEnabled, setChecked, setText, setVisible} = widgets;
    const {clampFanRpm, fanRpmCeiling, rpmToFraction, MIN_FAN_TARGET_RPM} = dragMod;

    const liveMode = f.mode || 'auto';
    entry.mode = liveMode;
    const usePending = entry.pendingMode !== null && nowMs < entry.pendingUntilMs && entry.pendingMode !== liveMode;
    if (!usePending)
        entry.pendingMode = null;
    const effMode = usePending ? entry.pendingMode : liveMode;

    entry.observedMax = Math.max(f.observed_max_rpm || 0, f.hw_max_rpm || 0, 3000);
    setText(entry.nameLbl, f.label);
    setText(entry.rpmLbl, fmtRpm(f.rpm));
    setText(entry.metaLbl, `Peak ${fmtRpm(entry.observedMax)} · ${f.boost_pct}%`);

    if (f.ec_floor_active) {
        setText(entry.flagChip, 'EC Floor');
        setVisible(entry.flagChip, true);
    } else if (f.at_physical_max) {
        setText(entry.flagChip, 'Max RPM');
        setVisible(entry.flagChip, true);
    } else {
        setVisible(entry.flagChip, false);
    }

    for (const [mk, mb] of entry.modeBtns) {
        setChecked(mb, mk === effMode);
        setBtnEnabled(mb, !readOnly);
    }

    const rpmFrac = clamp(f.rpm / Math.max(entry.observedMax, 1), 0, 1);
    const showCtrl = effMode === 'boost' || effMode === 'rpm';
    setVisible(entry.ctrlWrap, showCtrl);
    setVisible(entry.slimBar, !showCtrl);
    if (!showCtrl) {
        entry.slimBar.setRange(0, entry.observedMax, 100, ' RPM', 1);
        entry.slimBar.setValues(rpmFrac, null, effMode === 'max' ? 'fire' : 'muted', fmtRpm(f.rpm), Math.round(f.rpm || 0));
    } else if (!entry.dragBar.isDragging) {
        if (effMode === 'boost') {
            entry.targetBoostPct = f.boost_pct;
            setText(entry.targetLbl, `Target ${f.boost_pct}%`);
            entry.dragBar.setRange(0, 100, 5, '%', 1);
            entry.dragBar.setValues(f.boost_pct / 100, rpmFrac, 'cyan', `${f.boost_pct}%`, f.boost_pct);
        } else {
            const ceiling = fanRpmCeiling(entry, f.target_rpm || 3500);
            entry.targetRpm = clampFanRpm(f.target_rpm || 3500, ceiling);
            const liveRpmFrac = rpmToFraction(entry, f.rpm);
            setText(entry.targetLbl, `Target ${fmtRpm(entry.targetRpm)}`);
            entry.dragBar.setRange(MIN_FAN_TARGET_RPM, ceiling, 200, ' RPM', 100);
            entry.dragBar.setValues(rpmToFraction(entry, entry.targetRpm), liveRpmFrac, 'cyan', fmtRpm(entry.targetRpm), entry.targetRpm);
        }
    }
    entry.dragBar.setDisabled(readOnly);
    setBtnEnabled(entry.minusBtn, !readOnly);
    setBtnEnabled(entry.plusBtn, !readOnly);
    setBtnEnabled(entry.applyBtn, !readOnly);
}
