// AI Fedora Control Center — Tab 3: Optimize (Storage, Plain-English Speed Tuning & Cleanup).
// Zero static sibling imports: receives widgets & presentation via factory opts.

import GLib from 'gi://GLib';
import St from 'gi://St';

function pctLevel(pct, warnAt = 80, badAt = 92) {
    if (pct >= badAt)
        return 'bad';
    if (pct >= warnAt)
        return 'warn';
    return 'ok';
}

export function createOptimizeTab({
    widgets,
    gauges,
    presentation = null,
    cleanupPower,
    runHwCmd,
    launchUpdaterTerminal,
    scheduleFit,
    scrollIntoView,
}) {
    const {
        ALIGN, add, clip, fmtBytes, fmtGiB, hbox, lbl, makeChip, makeDrawer,
        maxLevel, num, setBtnEnabled, setChip, setClass, setLabel,
        setText, setVisible, vbox, wrapped,
    } = widgets;
    const {AcBar, makeRingStack} = gauges;
    const {
        CLEAN_ROWS, computeOptimizeUpdaterBadgeLevel, normalizeTypography, reduceCleanupPresentation,
    } = cleanupPower;
    const deriveOptFeedback = presentation?.deriveOptimizeStreamFeedback;

    const page = vbox('ac-tab-page ac-optimize', {x_expand: true});

    let updSnap = null;
    let updLoading = false;
    let updError = null;
    let hwSnap = null;
    let busy = false;
    let destroyed = false;
    let feedbackTimerId = 0;
    let optFeedbackState = {lastSig: null, sawOptimizeFault: null, tracking: false};

    // -------------------------------------------------------------------------
    // 1. Storage & Memory Hero Card
    // -------------------------------------------------------------------------
    const heroCard = vbox('ac-card', {x_expand: true});
    const heroTop = hbox('ac-gauge-hero-sm', {x_expand: true, y_align: ALIGN.CENTER});
    const diskRing = makeRingStack('ac-ring-md', 0, 'used', 'ok');

    const heroInfo = vbox('ac-gauge-info', {x_expand: true, y_align: ALIGN.CENTER});
    const heroTitleRow = hbox('ac-gauge-title', {x_expand: true, y_align: ALIGN.CENTER});
    const heroTitle = lbl('NVMe Storage', 'ac-gauge-label', {x_expand: true, y_align: ALIGN.CENTER});
    const healthTag = lbl('System Smooth', 'ac-tag ac-level-ok', {y_align: ALIGN.CENTER});
    add(heroTitleRow, heroTitle, healthTag);

    const diskFreeLbl = lbl('Checking disk…', 'ac-gauge-reset', {x_expand: true});
    const diskSubLbl = lbl('', 'ac-row-detail', {x_expand: true});
    add(heroInfo, heroTitleRow, diskFreeLbl, diskSubLbl);
    add(heroTop, diskRing.stack, heroInfo);
    heroCard.add_child(heroTop);

    const bootHead = hbox('ac-extra-head', {x_expand: true, y_align: ALIGN.CENTER});
    const bootVal = lbl('—', 'ac-extra-value', {y_align: ALIGN.CENTER});
    add(bootHead, lbl('/boot Partition', 'ac-extra-label', {x_expand: true}), bootVal);
    const bootBar = new AcBar('ac-bar', 0);

    const ramHead = hbox('ac-extra-head', {x_expand: true, y_align: ALIGN.CENTER});
    const ramVal = lbl('—', 'ac-extra-value', {y_align: ALIGN.CENTER});
    add(ramHead, lbl('Memory (RAM)', 'ac-extra-label', {x_expand: true}), ramVal);
    const ramBar = new AcBar('ac-bar', 0);

    add(heroCard, bootHead, bootBar, ramHead, ramBar);
    page.add_child(heroCard);

    // -------------------------------------------------------------------------
    // 2. Speed Tuning Card (plain English + collapsible Kernel & Maintenance drawer)
    // -------------------------------------------------------------------------
    const speedCard = vbox('ac-card ac-speed-card', {x_expand: true});
    const speedHead = hbox('ac-row-top', {x_expand: true, y_align: ALIGN.CENTER});
    const speedTitle = lbl('Low-Latency Mode', 'ac-gauge-label', {x_expand: true, y_align: ALIGN.CENTER});
    const speedChip = makeChip('Off', 'idle');
    add(speedHead, speedTitle, speedChip);

    const speedDesc = wrapped(
        'Tunes memory caching and NVMe I/O for snappier apps and lower latency.',
        'ac-row-detail',
        {x_expand: true}
    );

    const speedActions = hbox('ac-actions-row', {x_expand: true});
    const toggleSpeedBtn = new St.Button({
        label: 'Enable Speed Tuning',
        style_class: 'ac-button ac-button-accent',
        can_focus: true,
        x_expand: true,
    });
    const boostBtn = new St.Button({
        label: 'Quick Boost',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
        accessible_name: 'Quick Boost: reversible tuning, clean cache drop, and SSD TRIM',
    });
    toggleSpeedBtn.connect('key-focus-in', () => scrollIntoView?.(speedCard));
    boostBtn.connect('key-focus-in', () => scrollIntoView?.(speedCard));
    add(speedActions, toggleSpeedBtn, boostBtn);

    const feedbackLbl = wrapped('', 'ac-opt-feedback', {x_expand: true, visible: false});

    let syncKernelDrawer = () => {};
    const kernelDrawer = makeDrawer('Kernel & Maintenance', {
        summary: 'Strain · Cache · TRIM',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            if (open && hwSnap)
                syncKernelDrawer(hwSnap);
            scheduleFit?.();
            if (open)
                scrollIntoView?.(kernelDrawer.box);
        },
    });
    const psiVal = lbl('CPU 0.0% · Mem 0.0% · Disk 0.0%', 'ac-kv-val');
    const swapVal = lbl('—', 'ac-kv-val');
    const nvmeVal = lbl('—', 'ac-kv-val');
    const thpVal = lbl('—', 'ac-kv-val');
    const makeKv = (k, valLbl) => {
        const r = hbox('ac-kv-row', {x_expand: true, y_align: ALIGN.CENTER});
        add(r, lbl(k, 'ac-kv-key', {x_expand: true}), valLbl);
        return r;
    };
    const maintRow = hbox('ac-actions-row', {x_expand: true});
    const dropBtn = new St.Button({label: 'Drop Caches', style_class: 'ac-button', can_focus: true, x_expand: true});
    const trimBtn = new St.Button({label: 'Trim SSD', style_class: 'ac-button', can_focus: true, x_expand: true});
    const resetBtn = new St.Button({label: 'Defaults', style_class: 'ac-button', can_focus: true});
    dropBtn.connect('key-focus-in', () => scrollIntoView?.(maintRow));
    trimBtn.connect('key-focus-in', () => scrollIntoView?.(maintRow));
    resetBtn.connect('key-focus-in', () => scrollIntoView?.(maintRow));
    add(maintRow, dropBtn, trimBtn, resetBtn);

    add(kernelDrawer.body,
        makeKv('System Strain', psiVal),
        makeKv('Swap / Cache', swapVal),
        makeKv('NVMe Scheduler', nvmeVal),
        makeKv('Memory Policy', thpVal),
        maintRow);

    add(speedCard, speedHead, speedDesc, speedActions, feedbackLbl, kernelDrawer.box);
    page.add_child(speedCard);

    // -------------------------------------------------------------------------
    // 3. Storage Cleanup Card (5 in-place rows + honest full-scope Confirm/Cancel)
    // -------------------------------------------------------------------------
    const cleanCard = vbox('ac-card', {x_expand: true});
    const cleanHead = hbox('ac-row-top', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanTitle = lbl('Storage Cleanup', 'ac-gauge-label', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanTotalLbl = lbl('Waiting for check', 'ac-section-aside', {y_align: ALIGN.CENTER});
    add(cleanHead, cleanTitle, cleanTotalLbl);

    const rowsBox = vbox('ac-clean-rows', {x_expand: true});
    const cleanRowMap = new Map();
    for (const spec of CLEAN_ROWS) {
        let expanded = false;
        const wrap = vbox('ac-cat-wrap', {x_expand: true});
        const rowBtn = new St.Button({
            style_class: 'ac-cat-row-btn',
            can_focus: true,
            x_expand: true,
            accessible_name: `${spec.title} details`,
        });
        const row = hbox('ac-row ac-cat-row ac-row-compact', {x_expand: true, y_align: ALIGN.CENTER});
        const icon = new St.Icon({icon_name: spec.icon, style_class: 'ac-row-icon', y_align: ALIGN.CENTER});
        const txt = vbox('ac-row-text', {x_expand: true});
        const nameLbl = lbl(spec.title, 'ac-row-name', {x_expand: true});
        const detLbl = lbl('Waiting for check…', 'ac-row-detail', {x_expand: true});
        add(txt, nameLbl, detLbl);
        const chip = makeChip('—', 'idle');
        add(row, icon, txt, chip);
        rowBtn.set_child(row);

        const detailBox = vbox('ac-cat-items', {x_expand: true, visible: false});
        const fullDetLbl = wrapped('', 'ac-row-item', {x_expand: true});
        detailBox.add_child(fullDetLbl);

        rowBtn.connect('key-focus-in', () => scrollIntoView?.(wrap));
        rowBtn.connect('clicked', () => {
            expanded = !expanded;
            setVisible(detailBox, expanded && fullDetLbl.text.length > 0);
            scheduleFit?.();
            if (expanded)
                scrollIntoView?.(wrap);
        });

        add(wrap, rowBtn, detailBox);
        rowsBox.add_child(wrap);
        cleanRowMap.set(spec.id, {row, detLbl, fullDetLbl, detailBox, chip, isExpanded: () => expanded});
    }

    const cleanActions = hbox('ac-actions-row', {x_expand: true});
    const safeCleanBtn = new St.Button({
        label: 'Safe Clean',
        style_class: 'ac-button ac-button-accent',
        can_focus: true,
        x_expand: true,
    });
    const deepCleanBtn = new St.Button({
        label: 'Deep Clean',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    safeCleanBtn.connect('key-focus-in', () => scrollIntoView?.(cleanActions));
    deepCleanBtn.connect('key-focus-in', () => scrollIntoView?.(cleanActions));
    add(cleanActions, safeCleanBtn, deepCleanBtn);

    // Reusable calm persistent inline confirmation bar (Safe & Deep Clean — full scope disclosure)
    const makeConfirmBar = (goLabel, goStyle, onConfirm) => {
        const box = vbox('ac-confirm-bar', {x_expand: true, visible: false});
        const text = wrapped('', 'ac-opt-warn-note', {x_expand: true});
        const row = hbox('ac-actions-row', {x_expand: true});
        const goBtn = new St.Button({label: goLabel, style_class: goStyle, can_focus: true, x_expand: true});
        const cancelBtn = new St.Button({label: 'Cancel', style_class: 'ac-button', can_focus: true});
        goBtn.connect('key-focus-in', () => scrollIntoView?.(box));
        cancelBtn.connect('key-focus-in', () => scrollIntoView?.(box));
        cancelBtn.connect('clicked', () => { setVisible(box, false); scheduleFit?.(); });
        goBtn.connect('clicked', () => { setVisible(box, false); onConfirm(); });
        add(row, goBtn, cancelBtn);
        add(box, text, row);
        return {box, text, goBtn, cancelBtn};
    };

    const safeConfirm = makeConfirmBar('Confirm Safe Clean', 'ac-button ac-button-accent', () =>
        launchUpdaterTerminal(['--cleanup-only', '--cleanup', 'safe', '--snapshot-file', 'none'], 'AI Control — Safe Clean'));
    const deepConfirm = makeConfirmBar('Confirm Deep Clean', 'ac-button ac-button-armed', () =>
        launchUpdaterTerminal(['--cleanup-only', '--cleanup', 'deep', '--snapshot-file', 'none'], 'AI Control — Deep Clean'));

    // Collapsed Aggressive Clean Drawer (full cumulative disclosure: all unused Podman images, Downloads >30d & old kernels)
    const aggrDrawer = makeDrawer('Aggressive Clean', {
        summary: 'Images · Downloads · Kernels',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            if (open) {
                setVisible(safeConfirm.box, false);
                setVisible(deepConfirm.box, false);
            }
            scheduleFit?.();
            if (open)
                scrollIntoView?.(aggrDrawer.box);
        },
    });

    // R15-14: Enforce strict single active confirmation tier across Safe, Deep & Aggressive Clean!
    safeCleanBtn.connect('clicked', () => {
        const nextVis = !safeConfirm.box.visible;
        if (nextVis)
            aggrDrawer.setOpen(false);
        setVisible(deepConfirm.box, false);
        setVisible(safeConfirm.box, nextVis);
        scheduleFit?.();
        if (nextVis)
            scrollIntoView?.(safeConfirm.box);
    });
    deepCleanBtn.connect('clicked', () => {
        const nextVis = !deepConfirm.box.visible;
        if (nextVis)
            aggrDrawer.setOpen(false);
        setVisible(safeConfirm.box, false);
        setVisible(deepConfirm.box, nextVis);
        scheduleFit?.();
        if (nextVis)
            scrollIntoView?.(deepConfirm.box);
    });
    const aggrNote = wrapped('', 'ac-opt-warn-note', {x_expand: true});
    const aggrRow = hbox('ac-actions-row', {x_expand: true});
    const aggrRunBtn = new St.Button({
        label: 'Confirm Aggressive Clean',
        style_class: 'ac-button ac-button-armed',
        can_focus: true,
        x_expand: true,
    });
    const aggrCancelBtn = new St.Button({
        label: 'Cancel',
        style_class: 'ac-button',
        can_focus: true,
        accessible_name: 'Cancel Aggressive Clean',
    });
    aggrRunBtn.connect('key-focus-in', () => scrollIntoView?.(aggrDrawer.box));
    aggrCancelBtn.connect('key-focus-in', () => scrollIntoView?.(aggrDrawer.box));
    aggrCancelBtn.connect('clicked', () => {
        aggrDrawer.setOpen(false);
        scheduleFit?.();
    });
    aggrRunBtn.connect('clicked', () => {
        aggrDrawer.setOpen(false);
        launchUpdaterTerminal(
            ['--cleanup-only', '--cleanup', 'aggressive', '--confirm-aggressive', '--snapshot-file', 'none'],
            'AI Control — Aggressive Clean'
        );
    });
    add(aggrRow, aggrRunBtn, aggrCancelBtn);
    add(aggrDrawer.body, aggrNote, aggrRow);

    add(cleanCard, cleanHead, rowsBox, cleanActions, safeConfirm.box, deepConfirm.box, aggrDrawer.box);
    page.add_child(cleanCard);

    // -------------------------------------------------------------------------
    // Hardware Speed Command Runner (error-first + destroyed guard + setBtnEnabled)
    // -------------------------------------------------------------------------
    function showFeedback(text, isErr = false) {
        if (destroyed)
            return;
        if (feedbackTimerId) {
            GLib.source_remove(feedbackTimerId);
            feedbackTimerId = 0;
        }
        setText(feedbackLbl, clip(normalizeTypography(text), 160));
        setClass(feedbackLbl, isErr ? 'ac-opt-feedback ac-opt-error' : 'ac-opt-feedback');
        setVisible(feedbackLbl, true);
        scheduleFit?.();
        feedbackTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, isErr ? 8 : 5, () => {
            feedbackTimerId = 0;
            if (!destroyed)
                setVisible(feedbackLbl, false);
            return GLib.SOURCE_REMOVE;
        });
    }

    function setButtonsEnabled(en) {
        setBtnEnabled(toggleSpeedBtn, en);
        setBtnEnabled(boostBtn, en);
        setBtnEnabled(dropBtn, en);
        setBtnEnabled(trimBtn, en);
        setBtnEnabled(resetBtn, en);
    }

    async function runOptimize(action, fallbackMsg) {
        if (busy || destroyed)
            return;
        busy = true;
        setButtonsEnabled(false);
        optFeedbackState = {...optFeedbackState, tracking: true};
        showFeedback(`Running ${action}…`, false);
        try {
            const res = await runHwCmd(['optimize', action]);
            if (destroyed)
                return;
            if (res?.error || res?.ok === false) {
                optFeedbackState = {...optFeedbackState, tracking: false};
                showFeedback(res?.error || `Failed to run ${action}`, true);
            } else {
                if (res?.sys_metrics)
                    hwSnap = res;
                renderHw();
                const derived = deriveOptFeedback ? deriveOptFeedback(res, optFeedbackState) : null;
                if (derived)
                    optFeedbackState = derived.nextState;
                if (derived?.feedback) {
                    showFeedback(derived.feedback.text, derived.feedback.isErr);
                } else {
                    const immediateErr = Boolean(res?.faults?.optimize) || res?.last_action_ok === false;
                    showFeedback(res?.faults?.optimize || res?.last_action_note || fallbackMsg, immediateErr);
                }
            }
        } catch (e) {
            optFeedbackState = {...optFeedbackState, tracking: false};
            if (!destroyed)
                showFeedback(e?.message || `Failed to run ${action}`, true);
        } finally {
            busy = false;
            if (!destroyed)
                renderHw();
        }
    }

    toggleSpeedBtn.connect('clicked', () => {
        const isOpt = Boolean(hwSnap?.sys_metrics?.speed_optimized);
        runOptimize(isOpt ? 'reset' : 'apply', isOpt ? 'Restored default kernel tuning.' : 'Low-Latency Mode enabled.');
    });
    boostBtn.connect('clicked', () => runOptimize('boost', 'Quick Boost completed.'));
    dropBtn.connect('clicked', () => runOptimize('drop-caches', 'Cleared clean memory caches.'));
    trimBtn.connect('clicked', () => runOptimize('trim', 'SSD TRIM completed.'));
    resetBtn.connect('clicked', () => runOptimize('reset', 'Restored default kernel tuning.'));

    // -------------------------------------------------------------------------
    // Render Functions (zero-waste in-place updates!)
    // -------------------------------------------------------------------------
    function renderUpdater() {
        const d = updSnap?.disk_after || updSnap?.disk_before;
        const rTot = num(d?.root_total_bytes);
        const rUsed = num(d?.root_used_bytes);
        const rAvail = num(d?.root_avail_bytes);
        if (rTot > 0 && Number.isFinite(rUsed)) {
            const pct = Math.min(100, Math.max(0, (rUsed / rTot) * 100));
            const lv = pctLevel(pct, 80, 92);
            setClass(diskRing.ring, `ac-ring ac-ring-md ac-level-${lv}`);
            setClass(diskRing.stack, `ac-ring-stack ac-ring-md-stack ac-level-${lv}`);
            diskRing.ring.setValue(pct);
            const pctStr = `${Math.round(pct)}%`;
            setText(diskRing.pctLabel, pctStr);
            setClass(diskRing.pctLabel, pctStr.length >= 4 ? 'ac-ring-pct ac-ring-pct-wide' : 'ac-ring-pct');
            setText(diskFreeLbl, `${fmtBytes(rAvail)} free`);
            setText(diskSubLbl, `${fmtBytes(rUsed)} of ${fmtBytes(rTot)} used`);
        }

        const bTot = num(d?.boot_total_bytes);
        const bUsed = num(d?.boot_used_bytes);
        if (bTot > 0 && Number.isFinite(bUsed)) {
            const bPct = Math.min(100, Math.max(0, (bUsed / bTot) * 100));
            setClass(bootBar, `ac-bar ac-level-${pctLevel(bPct, 75, 88)}`);
            bootBar.setValue(bPct);
            setText(bootVal, `${fmtBytes(bUsed)} / ${fmtBytes(bTot)}`);
        }

        const cleanView = reduceCleanupPresentation(updSnap, updLoading, updError);
        setText(cleanTotalLbl, cleanView.totalText);
        for (const spec of CLEAN_ROWS) {
            const entry = cleanRowMap.get(spec.id);
            const info = cleanView.rows.get(spec.id);
            if (!entry || !info)
                continue;
            setText(entry.detLbl, info.detail);
            setText(entry.fullDetLbl, info.fullDetail);
            setVisible(entry.detailBox, entry.isExpanded() && info.fullDetail.length > 0);
            setChip(entry.chip, info.chipText, info.chipLevel);
        }
        setText(safeConfirm.text, cleanView.tiers.safe.summary);
        setText(deepConfirm.text, cleanView.tiers.deep.summary);
        setText(aggrNote, cleanView.tiers.aggressive.summary);
    }

    syncKernelDrawer = snap => {
        const m = snap?.sys_metrics;
        if (!m)
            return;
        const pCpu = num(m.psi_cpu_some_avg10) || 0;
        const pMem = num(m.psi_mem_some_avg10) || 0;
        const pIo = num(m.psi_io_some_avg10) || 0;
        setText(psiVal, `CPU ${pCpu.toFixed(1)}% · Mem ${pMem.toFixed(1)}% · Disk ${pIo.toFixed(1)}%`);
        setText(swapVal, `Swappiness ${m.swappiness ?? '—'} · Cache ${m.vfs_cache_pressure ?? '—'}`);
        const scheds = (m.nvme_schedulers || []).map(s => `${s.device}: ${s.scheduler}`).join(', ');
        setText(nvmeVal, scheds || 'none');
        setText(thpVal, `THP ${m.thp_mode || 'madvise'}`);
    };

    function renderHw() {
        const m = hwSnap?.sys_metrics;
        const canAct = Boolean(hwSnap?.daemon_connected && !hwSnap?.read_only) && !busy;

        if (m) {
            const mTot = num(m.mem_total_mib);
            const mUsed = num(m.mem_used_mib);
            if (mTot > 0 && Number.isFinite(mUsed)) {
                const pct = Math.min(100, Math.max(0, (mUsed / mTot) * 100));
                setClass(ramBar, `ac-bar ac-level-${pctLevel(pct, 82, 93)}`);
                ramBar.setValue(pct);
                const sw = num(m.swap_used_mib) || 0;
                setText(ramVal, `${fmtGiB(mUsed)} / ${fmtGiB(mTot)}${sw > 0 ? ` · ${fmtGiB(sw)} swap` : ''}`);
            }

            const pCpu = num(m.psi_cpu_some_avg10) || 0;
            const pMem = num(m.psi_mem_some_avg10) || 0;
            const pIo = num(m.psi_io_some_avg10) || 0;
            const peak = Math.max(pCpu, pMem, pIo);
            if (peak >= 20) {
                setText(healthTag, 'High Load');
                setClass(healthTag, 'ac-tag ac-level-bad');
            } else if (peak >= 5) {
                setText(healthTag, 'Busy');
                setClass(healthTag, 'ac-tag ac-level-warn');
            } else {
                setText(healthTag, 'System Smooth');
                setClass(healthTag, 'ac-tag ac-level-ok');
            }

            if (kernelDrawer.isOpen())
                syncKernelDrawer(hwSnap);

            const isOpt = Boolean(m.speed_optimized);
            setChip(speedChip, isOpt ? 'Active' : 'Off', isOpt ? 'ok' : 'idle');
            setLabel(toggleSpeedBtn, isOpt ? 'Restore Defaults' : 'Enable Speed Tuning');
            setClass(toggleSpeedBtn, isOpt ? 'ac-button' : 'ac-button ac-button-accent');
        }
        setButtonsEnabled(canAct);
    }

    function updateUpdaterSnapshot(snap, loading = false, errorMsg = null) {
        updSnap = snap;
        updLoading = Boolean(loading);
        updError = errorMsg || null;
        renderUpdater();
    }

    function updateHwSnapshot(snap) {
        hwSnap = snap;
        renderHw();
        if (deriveOptFeedback && snap) {
            const {feedback, nextState} = deriveOptFeedback(snap, optFeedbackState);
            optFeedbackState = nextState;
            if (feedback)
                showFeedback(feedback.text, feedback.isErr);
        }
    }

    const getUpdaterBadgeLevel = uSnap => computeOptimizeUpdaterBadgeLevel(uSnap);

    function getHwBadgeLevel(hSnap) {
        const m = hSnap?.sys_metrics;
        if (!m)
            return 'idle';
        const peak = Math.max(
            num(m.psi_cpu_some_avg10) || 0,
            num(m.psi_mem_some_avg10) || 0,
            num(m.psi_io_some_avg10) || 0
        );
        if (peak >= 20)
            return 'bad';
        if (peak >= 5 || Boolean(hSnap?.faults?.optimize) || (hSnap?.last_action_domain === 'optimize' && hSnap?.last_action_ok === false))
            return 'warn';
        return 'ok';
    }

    return {
        actor: page,
        updateUpdaterSnapshot,
        updateHwSnapshot,
        getUpdaterBadgeLevel,
        getHwBadgeLevel,
        getBadgeLevel: (uSnap, hSnap) => maxLevel(getUpdaterBadgeLevel(uSnap), getHwBadgeLevel(hSnap)),
        destroy() {
            destroyed = true;
            if (feedbackTimerId) {
                GLib.source_remove(feedbackTimerId);
                feedbackTimerId = 0;
            }
        },
    };
}
