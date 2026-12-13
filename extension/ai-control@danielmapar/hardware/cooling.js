// AI Fedora Control Center — Hardware Sub-tab A: Cooling (Max Temp Guard, Quick Fans & 4 Fan Cards).
// Zero static sibling imports: receives widgets, presentation, dragMod, fanCardMod & HwDragBar via opts.

import Clutter from 'gi://Clutter';
import St from 'gi://St';

const VERT = Clutter.Orientation.VERTICAL;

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

export function createCoolingPane({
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
    isDestroyed,
}) {
    const {
        ALIGN, fmtRpmNum, makeDrawer, setBtnEnabled, setChecked,
        setClass, setLabel, setStyleFlag, setText, setVisible, wrapped,
    } = widgets;
    const {formatGuardCardNote, formatGuardFanOverrideNote} = presentation;
    const {createFanCard, syncFanCard} = fanCardMod;

    const pane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    const fanCards = new Map();
    let fanSig = '';
    let lastSnap = null;
    let lastReadOnly = false;
    let pendingTempCap = undefined;
    let pendingTempCapUntilMs = 0;
    let fanCardSyncCount = 0;

    // 1. Boot-safe Max Temp Guard card (60°C–80°C)
    const guardCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card ac-hw-guard-card'});
    const guardHead = new St.BoxLayout({style_class: 'ac-hw-card-head', x_expand: true, y_align: ALIGN.CENTER});
    guardHead.add_child(new St.Label({text: 'Max Temp Guard', style_class: 'ac-hw-card-title', x_expand: true, y_align: ALIGN.CENTER}));
    const guardBadge = new St.Label({text: 'Off', style_class: 'ac-hw-guard-badge', y_align: ALIGN.CENTER});
    guardHead.add_child(guardBadge);
    guardCard.add_child(guardHead);

    const guardBtns = new Map();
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
            btn.connect('key-focus-in', () => scrollIntoView?.(btn));
            btn.connect('clicked', () => {
                pendingTempCap = preset.val;
                pendingTempCapUntilMs = Date.now() + 2500;
                for (const [k, b] of guardBtns)
                    setChecked(b, k === key);
                setText(guardBadge, preset.val === null ? 'Off' : `≤ ${preset.val}°C Armed`);
                showFeedback(preset.val === null ? 'Thermal Guard disabled' : `Applying ≤ ${preset.val}°C Thermal Guard…`);
                runHwCmd(['temp-cap', key]).then(res => {
                    if (isDestroyed())
                        return;
                    if (res && (res.ok === false || res.error)) {
                        pendingTempCap = undefined;
                        pendingTempCapUntilMs = 0;
                        showError(res.error || 'Could not apply Thermal Guard ceiling');
                    } else {
                        clearError();
                    }
                }).catch(err => {
                    if (isDestroyed())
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
    const guardNoteLbl = wrapped(
        'Select 60°C–80°C for safe cooling (disarms on reboot · ≥30W floor)',
        'ac-hw-card-sub'
    );
    guardCard.add_child(guardNoteLbl);
    pane.add_child(guardCard);

    // 2. Quick Fan Controls Card
    const fanQuickCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const fanQuickHead = new St.BoxLayout({style_class: 'ac-hw-card-head', x_expand: true, y_align: ALIGN.CENTER});
    fanQuickHead.add_child(new St.Label({text: 'Fan Cooling', style_class: 'ac-hw-card-title', x_expand: true, y_align: ALIGN.CENTER}));
    const fanSummaryVal = new St.Label({text: '—', style_class: 'ac-hw-card-sub', y_align: ALIGN.CENTER});
    fanQuickHead.add_child(fanSummaryVal);
    fanQuickCard.add_child(fanQuickHead);

    const guardOverrideNote = wrapped('', 'ac-hw-notice-text', {visible: false});
    fanQuickCard.add_child(guardOverrideNote);

    const masterRow = new St.BoxLayout({style_class: 'ac-hw-btn-row', x_expand: true});
    const allAutoBtn = new St.Button({
        label: 'All Auto',
        style_class: 'ac-hw-btn',
        x_expand: true,
        can_focus: true,
        accessible_name: 'Set all fans to Auto',
    });
    allAutoBtn.connect('key-focus-in', () => scrollIntoView?.(allAutoBtn));
    allAutoBtn.connect('clicked', () => {
        const until = Date.now() + 1500;
        for (const entry of fanCards.values()) {
            entry.pendingMode = 'auto';
            entry.pendingUntilMs = until;
            for (const [mk, b] of entry.modeBtns)
                setChecked(b, mk === 'auto');
            setVisible(entry.ctrlWrap, false);
            setVisible(entry.slimBar, true);
        }
        sendCmd(['auto-all'], 'Setting all fans to Auto…');
    });
    const allMaxBtn = new St.Button({
        label: 'All MAX',
        style_class: 'ac-hw-btn ac-hw-btn-fire',
        x_expand: true,
        can_focus: true,
        accessible_name: 'Set all fans to Maximum speed',
    });
    allMaxBtn.connect('key-focus-in', () => scrollIntoView?.(allMaxBtn));
    allMaxBtn.connect('clicked', () => {
        const until = Date.now() + 1500;
        for (const entry of fanCards.values()) {
            entry.pendingMode = 'max';
            entry.pendingUntilMs = until;
            for (const [mk, b] of entry.modeBtns)
                setChecked(b, mk === 'max');
            setVisible(entry.ctrlWrap, false);
            setVisible(entry.slimBar, true);
        }
        sendCmd(['max-all'], 'Engaging maximum fan cooling…');
    });
    masterRow.add_child(allAutoBtn);
    masterRow.add_child(allMaxBtn);
    fanQuickCard.add_child(masterRow);
    pane.add_child(fanQuickCard);

    // 3. Individual Fans Drawer (collapsed by default — fan cards skipped on 1 Hz ticks until opened!)
    let syncFanCards = () => {};
    const fansDrawer = makeDrawer('Individual Fans', {
        summary: '4 fans',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            if (open && lastSnap) {
                fanCardSyncCount++;
                syncFanCards(lastSnap, lastReadOnly);
            }
            scheduleFit?.();
        },
    });
    const fansList = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane'});
    fansDrawer.body.add_child(fansList);
    pane.add_child(fansDrawer.box);

    syncFanCards = (snap, readOnly) => {
        const fans = snap.fans ?? [];
        const nowMs = Date.now();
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
                    const entry = createFanCard(f, {
                        widgets, dragMod, HwDragBar, sendCmd, showFeedback,
                        scheduleFit, scrollIntoView, isDestroyed,
                    });
                    fanCards.set(f.index, entry);
                    fansList.add_child(entry.card);
                }
            }
            scheduleFit?.();
        }

        for (const f of fans) {
            const entry = fanCards.get(f.index);
            if (entry)
                syncFanCard(entry, f, readOnly, nowMs, widgets, dragMod);
        }
    };

    function update(snap, readOnly) {
        lastSnap = snap;
        lastReadOnly = readOnly;
        const pwr = snap.power ?? {};
        const fans = snap.fans ?? [];
        const nowMs = Date.now();

        const cap = nowMs < pendingTempCapUntilMs && pendingTempCap !== undefined
            ? pendingTempCap
            : (pwr.max_temp_c ?? snap.config?.power?.max_temp_c ?? null);
        if (nowMs >= pendingTempCapUntilMs)
            pendingTempCap = undefined;
        const capKey = cap === null || cap === undefined ? 'off' : String(cap);
        for (const [k, b] of guardBtns) {
            setChecked(b, k === capKey);
            setBtnEnabled(b, !readOnly);
        }

        if (cap !== null && cap !== undefined) {
            if (pwr.thermal_guard_active || snap.faults?.gpu_clamp) {
                setStyleFlag(guardCard, 'ac-hw-guard-clamping', true);
                setText(guardBadge, snap.faults?.gpu_clamp ? 'GPU CLAMP FAULT' : `CLAMPING ≤ ${cap}°C`);
                setClass(guardBadge, 'ac-hw-guard-badge ac-hw-guard-badge-hot');
            } else {
                setStyleFlag(guardCard, 'ac-hw-guard-clamping', false);
                setText(guardBadge, `≤ ${cap}°C Armed`);
                setClass(guardBadge, 'ac-hw-guard-badge ac-hw-guard-badge-ok');
            }
        } else {
            setStyleFlag(guardCard, 'ac-hw-guard-clamping', Boolean(snap.faults?.gpu_clamp));
            setText(guardBadge, snap.faults?.gpu_clamp ? 'GPU CLAMP FAULT' : 'Off');
            setClass(guardBadge, snap.faults?.gpu_clamp ? 'ac-hw-guard-badge ac-hw-guard-badge-hot' : 'ac-hw-guard-badge');
        }
        setText(guardNoteLbl, formatGuardCardNote(snap, cap));

        const cpuFans = fans.filter(f => f.role === 'cpu').map(f => f.rpm);
        const gpuFans = fans.filter(f => f.role === 'gpu').map(f => f.rpm);
        const fmtRoleRpm = rpms => {
            if (rpms.length === 0)
                return '–';
            const maxR = Math.max(...rpms);
            const hasZero = rpms.some(r => r === 0);
            if (hasZero && maxR >= 1500)
                return `0 / ${fmtRpmNum(maxR)}!`;
            return fmtRpmNum(maxR);
        };
        setText(fanSummaryVal, fans.length > 0
            ? `CPU ${fmtRoleRpm(cpuFans)} · GPU ${fmtRoleRpm(gpuFans)} RPM`
            : 'No fans detected');
        const guardFanNote = formatGuardFanOverrideNote(pwr);
        setText(guardOverrideNote, guardFanNote || '');
        setVisible(guardOverrideNote, Boolean(guardFanNote));

        setBtnEnabled(allAutoBtn, !readOnly);
        setBtnEnabled(allMaxBtn, !readOnly);
        setLabel(allMaxBtn, pwr.gmode_active
            ? 'MAX Active (G-Mode)'
            : (pwr.gmode_ready ? 'All MAX (G-Mode)' : 'All MAX (100%)'));

        const manualCnt = fans.filter(f => f.mode !== 'auto').length;
        fansDrawer.setSummary(manualCnt > 0 ? `${fans.length} fans · ${manualCnt} manual` : `${fans.length} fans · Auto`);

        if (fansDrawer.isOpen()) {
            fanCardSyncCount++;
            syncFanCards(snap, readOnly);
        }
    }

    return {
        pane,
        update,
        fansDrawer,
        get fanCardSyncCount() { return fanCardSyncCount; },
        destroy() {
            for (const entry of fanCards.values())
                entry.destroyTimer?.();
            fanCards.clear();
        },
    };
}
