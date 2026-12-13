// AI Fedora Control Center — Hardware Sub-tab B: Performance (Power Mode, Max Power, Advanced Tuning).
// Zero static sibling imports: receives widgets & presentation via factory opts.

import Clutter from 'gi://Clutter';
import St from 'gi://St';

const VERT = Clutter.Orientation.VERTICAL;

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

function fmtWatts(v) {
    return Number.isFinite(v) ? `${v >= 100 ? Math.round(v) : v.toFixed(0)}W` : '';
}

export function createPerformancePane({
    widgets,
    presentation,
    sendCmd,
    scheduleFit,
    scrollIntoView,
}) {
    const {
        ALIGN, makeDrawer, setBtnEnabled, setChecked, setLabel, setStyleFlag,
        setText, setVisible, wrapped,
    } = widgets;
    const {summarizePowerLimits} = presentation;

    const pane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    let lastSnap = null;
    let lastReadOnly = false;
    let profileSig = '';

    // 1. Power Mode Card
    const profCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const profHead = new St.BoxLayout({style_class: 'ac-hw-card-head', x_expand: true, y_align: ALIGN.CENTER});
    profHead.add_child(new St.Label({text: 'Power Mode', style_class: 'ac-hw-card-title', x_expand: true}));
    const profVal = new St.Label({text: '–', style_class: 'ac-hw-power-val'});
    profHead.add_child(profVal);
    profCard.add_child(profHead);
    const profRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const profBtns = new Map();
    profCard.add_child(profRow);
    const powerSummaryLbl = new St.Label({text: 'CPU — · GPU —', style_class: 'ac-hw-card-sub'});
    profCard.add_child(powerSummaryLbl);
    pane.add_child(profCard);

    // 2. Full Power & Stock Reset Card (2-step confirmed Max Power with dynamic telemetry limits)
    const uncapCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-uncap'});
    const uncapHead = new St.BoxLayout({style_class: 'ac-hw-card-head', x_expand: true, y_align: ALIGN.CENTER});
    const uncapTitle = new St.Label({text: 'Full Power Override', style_class: 'ac-hw-card-title', x_expand: true});
    const uncapSub = new St.Label({text: 'Stock Thermal Limits', style_class: 'ac-hw-card-sub'});
    uncapHead.add_child(uncapTitle);
    uncapHead.add_child(uncapSub);
    uncapCard.add_child(uncapHead);

    const uncapRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const uncapBtn = new St.Button({
        label: 'Max Power',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        x_expand: true,
        can_focus: true,
        accessible_name: 'Unlock maximum power limits',
    });
    const stockBtn = new St.Button({
        label: 'Restore Stock',
        style_class: 'ac-hw-btn',
        x_expand: true,
        can_focus: true,
        accessible_name: 'Restore stock power limits',
    });
    uncapBtn.connect('key-focus-in', () => scrollIntoView?.(uncapBtn));
    stockBtn.connect('key-focus-in', () => scrollIntoView?.(stockBtn));
    stockBtn.connect('clicked', () => {
        setVisible(uncapConfirmBox, false);
        sendCmd(['stock'], 'Restoring stock power limits…');
    });
    uncapRow.add_child(uncapBtn);
    uncapRow.add_child(stockBtn);
    uncapCard.add_child(uncapRow);

    const uncapConfirmBox = new St.BoxLayout({orientation: VERT, style_class: 'ac-confirm-bar', visible: false});
    const uncapConfirmText = wrapped('', 'ac-opt-warn-note');
    const uncapConfirmRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const uncapGoBtn = new St.Button({
        label: 'Confirm Max Power',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        x_expand: true,
        can_focus: true,
        accessible_name: 'Confirm unlocking maximum power limits',
    });
    const uncapCancelBtn = new St.Button({
        label: 'Cancel',
        style_class: 'ac-hw-btn',
        can_focus: true,
        accessible_name: 'Cancel max power override',
    });
    uncapGoBtn.connect('key-focus-in', () => scrollIntoView?.(uncapConfirmBox));
    uncapCancelBtn.connect('key-focus-in', () => scrollIntoView?.(uncapConfirmBox));
    uncapConfirmRow.add_child(uncapGoBtn);
    uncapConfirmRow.add_child(uncapCancelBtn);
    uncapConfirmBox.add_child(uncapConfirmText);
    uncapConfirmBox.add_child(uncapConfirmRow);
    uncapCard.add_child(uncapConfirmBox);

    function openMaxPowerConfirm(forceOpen = null) {
        const nextVis = forceOpen === null ? !uncapConfirmBox.visible : Boolean(forceOpen);
        const info = summarizePowerLimits(lastSnap?.power);
        setText(uncapConfirmText, info.confirmText);
        setVisible(uncapConfirmBox, nextVis);
        scheduleFit?.();
        if (nextVis)
            scrollIntoView?.(uncapConfirmBox);
    }

    uncapBtn.connect('clicked', () => openMaxPowerConfirm(null));
    uncapCancelBtn.connect('clicked', () => openMaxPowerConfirm(false));
    uncapGoBtn.connect('clicked', () => {
        setVisible(uncapConfirmBox, false);
        sendCmd(['uncap'], 'Unlocking maximum CPU & GPU power…');
    });
    pane.add_child(uncapCard);

    // 3. Collapsed Advanced Power Tuning Drawer (skipped on 1 Hz ticks while closed!)
    let syncAdvanced = () => {};
    const advPowerDrawer = makeDrawer('Advanced Power Tuning', {
        summary: 'Watts · Governor · Sensors',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            if (open && lastSnap)
                syncAdvanced(lastSnap, lastReadOnly);
            scheduleFit?.();
        },
    });

    const pwrCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const makeChipRow = (title, presets, onSelect, chipCls = '') => {
        const wrap = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-power-row'});
        const head = new St.BoxLayout({style_class: 'ac-hw-card-head', x_expand: true, y_align: ALIGN.CENTER});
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
                accessible_name: `${title} ${p.label}`,
            });
            b.connect('key-focus-in', () => scrollIntoView?.(wrap));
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

    const cpuCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const govRow = makeChipRow('CPU Governor', [
        {val: 'powersave', label: 'Balanced'}, {val: 'performance', label: 'Performance'},
    ], g => sendCmd(['power', 'cpu_governor', g]), 'ac-hw-chip-cyan');

    const eppRow = makeChipRow('Energy Bias (EPP)', [
        {val: 'power', label: 'Battery'}, {val: 'balance_performance', label: 'Balanced'}, {val: 'performance', label: 'Max Speed'},
    ], e => sendCmd(['power', 'cpu_epp', e]), 'ac-hw-chip-cyan');

    const toggleRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const turboBtn = new St.Button({
        label: 'Turbo Boost: ON',
        style_class: 'ac-hw-chip ac-hw-chip-cyan',
        toggle_mode: true,
        x_expand: true,
        can_focus: true,
    });
    turboBtn.connect('key-focus-in', () => scrollIntoView?.(toggleRow));
    turboBtn.connect('clicked', () => {
        const cur = lastSnap?.power?.turbo_enabled ?? true;
        sendCmd(['power', 'turbo_enabled', cur ? 'off' : 'on']);
    });
    const hwpBtn = new St.Button({
        label: 'Dynamic Boost: OFF',
        style_class: 'ac-hw-chip ac-hw-chip-cyan',
        toggle_mode: true,
        x_expand: true,
        can_focus: true,
    });
    hwpBtn.connect('key-focus-in', () => scrollIntoView?.(toggleRow));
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

    pane.add_child(advPowerDrawer.box);

    syncAdvanced = (snap, readOnly) => {
        const p = snap.power ?? {};
        const info = summarizePowerLimits(p);
        const effPl1 = info.effectiveCpuPl1;

        setText(pl1Row.val, effPl1 !== null
            ? (info.cpuMmioClamped ? `${effPl1}W (MSR ${p.cpu_pl1_w}W)` : `${effPl1}W`)
            : '–');
        for (const [w, b] of pl1Row.map) {
            setChecked(b, effPl1 !== null && Math.abs(effPl1 - w) <= 5);
            setBtnEnabled(b, !readOnly);
        }
        const effPl2 = (Number.isFinite(Number(p.cpu_pl2_w)) && p.cpu_pl2_w !== null
            && Number.isFinite(Number(p.cpu_mmio_pl2_w)) && p.cpu_mmio_pl2_w !== null)
            ? Math.min(Math.round(Number(p.cpu_pl2_w)), Math.round(Number(p.cpu_mmio_pl2_w)))
            : (p.cpu_pl2_w ?? p.cpu_mmio_pl2_w ?? null);
        setText(pl2Row.val, effPl2 !== null ? `${effPl2}W` : '–');
        for (const [w, b] of pl2Row.map) {
            setChecked(b, effPl2 !== null && Math.abs(effPl2 - w) <= 5);
            setBtnEnabled(b, !readOnly);
        }
        setText(gpuRow.val, info.gpuAdvancedLabel);
        for (const [w, b] of gpuRow.map) {
            setChecked(b, info.gpuCheckedLimitW !== null && Math.abs(info.gpuCheckedLimitW - w) <= 5);
            setBtnEnabled(b, !readOnly && info.gpuControlWritable);
        }

        const govIsPerf = p.cpu_governor === 'performance';
        setText(govRow.val, govIsPerf ? 'Performance' : 'Balanced');
        for (const [g, b] of govRow.map) {
            setChecked(b, p.cpu_governor === g);
            setBtnEnabled(b, !readOnly);
        }

        setText(eppRow.val, govIsPerf ? 'Locked (Perf gov)' : (EPP_LABELS[p.cpu_epp] || p.cpu_epp || '–'));
        for (const [e, b] of eppRow.map) {
            setChecked(b, !govIsPerf && p.cpu_epp === e);
            setBtnEnabled(b, !readOnly && !govIsPerf);
        }

        const turboOn = p.turbo_enabled !== false;
        setChecked(turboBtn, turboOn);
        setLabel(turboBtn, `Turbo Boost: ${turboOn ? 'ON' : 'OFF'}`);
        setBtnEnabled(turboBtn, !readOnly);

        const hwpOn = Boolean(p.hwp_dynamic_boost);
        setChecked(hwpBtn, hwpOn);
        setLabel(hwpBtn, `Dynamic Boost: ${hwpOn ? 'ON' : 'OFF'}`);
        setBtnEnabled(hwpBtn, !readOnly);

        const tccWritable = p.tcc_writable !== false;
        setVisible(tccRow.wrap, tccWritable);
        if (tccWritable) {
            const tccOff = p.tcc_offset_c ?? 0;
            setText(tccRow.val, `${p.tcc_ceiling_c ?? (100 - tccOff)}°C`);
            for (const [off, b] of tccRow.map) {
                setChecked(b, tccOff === off);
                setBtnEnabled(b, !readOnly);
            }
        }

        const extra = (snap.temps ?? [])
            .filter(t => t.label !== 'CPU Package' && t.label !== 'GPU (NVIDIA)')
            .slice(0, 4);
        setVisible(sensorEmptyLbl, extra.length === 0);
        for (let i = 0; i < sensorPool.length; i++) {
            const chip = sensorPool[i];
            if (i < extra.length) {
                const t = extra[i];
                setText(chip, `${t.label.replace(' (EC)', ' EC')} ${Math.round(t.temp_c)}°`);
                setVisible(chip, true);
            } else {
                setVisible(chip, false);
            }
        }
    };

    function update(snap, readOnly) {
        lastSnap = snap;
        lastReadOnly = readOnly;
        const p = snap.power ?? {};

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
                    accessible_name: `Power Mode ${PROFILE_LABELS[c] || c}`,
                });
                b.connect('key-focus-in', () => scrollIntoView?.(profCard));
                b.connect('clicked', () => sendCmd(['profile', c], `Power mode → ${PROFILE_LABELS[c] || c}`));
                profRow.add_child(b);
                profBtns.set(c, b);
            }
        }

        setText(profVal, PROFILE_LABELS[p.profile] || p.profile || 'Balanced');
        for (const [c, b] of profBtns) {
            setChecked(b, p.profile === c);
            setBtnEnabled(b, !readOnly);
        }

        const info = summarizePowerLimits(p);
        setText(
            powerSummaryLbl,
            `CPU ${fmtWatts(p.cpu_watts_live) || '—'} (${info.cpuCapStr}) · GPU ${fmtWatts(p.gpu_watts_live) || '—'} (${info.gpuCapStr})`
        );

        setStyleFlag(uncapCard, 'ac-hw-uncapped-on', info.uncappedActive);
        setText(uncapSub, info.statusText);
        if (uncapConfirmBox.visible)
            setText(uncapConfirmText, info.confirmText);
        setBtnEnabled(uncapBtn, !readOnly);
        setBtnEnabled(stockBtn, !readOnly);
        setBtnEnabled(uncapGoBtn, !readOnly);

        if (advPowerDrawer.isOpen())
            syncAdvanced(snap, readOnly);
    }

    return {
        pane,
        update,
        openMaxPowerConfirm,
        destroy() {},
    };
}
