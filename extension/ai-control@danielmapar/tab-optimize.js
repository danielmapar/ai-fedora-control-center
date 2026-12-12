// AI Fedora Control Center — Tab 3: Optimize (Storage, Plain-English Speed Tuning & Cleanup).

import GLib from 'gi://GLib';
import St from 'gi://St';

import {
    ALIGN, AcBar, add, clip, fmtBytes, fmtGiB, hbox, lbl, makeChip, makeDrawer,
    makeRingStack, maxLevel, num, vbox, wrapped,
} from './widgets.js';

const CLEAN_ROWS = [
    {id: 'clean-safe-caches', title: 'Browser & App Caches', icon: 'user-trash-symbolic'},
    {id: 'clean-system', title: 'System & Package Caches', icon: 'drive-harddisk-symbolic'},
    {id: 'clean-podman', title: 'Containers & Images', icon: 'package-x-generic-symbolic'},
    {id: 'clean-versions', title: 'Old Tool Versions', icon: 'document-open-recent-symbolic'},
    {id: 'clean-deep', title: 'Dev Builds & Worktrees', icon: 'applications-development-symbolic'},
];

function setChip(chip, text, level) {
    chip.style_class = `ac-chip ac-level-${level}`;
    const kids = chip.get_children();
    if (kids[1])
        kids[1].text = text;
}

function pctLevel(pct, warnAt = 80, badAt = 92) {
    if (pct >= badAt)
        return 'bad';
    if (pct >= warnAt)
        return 'warn';
    return 'ok';
}

export function createOptimizeTab({runHwCmd, launchUpdaterTerminal, scheduleFit}) {
    const page = vbox('ac-tab-page ac-optimize', {x_expand: true});

    let updSnap = null;
    let hwSnap = null;
    let busy = false;
    let destroyed = false;
    let feedbackTimerId = 0;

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

    // /boot & Memory bars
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
    });
    add(speedActions, toggleSpeedBtn, boostBtn);

    const feedbackLbl = wrapped('', 'ac-opt-feedback', {x_expand: true, visible: false});

    // Collapsible Kernel & Maintenance Drawer (collapsed by default)
    const kernelDrawer = makeDrawer('Kernel & Maintenance', {
        summary: 'Strain · Cache · TRIM',
        onToggle: () => scheduleFit?.(),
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
    // 3. Storage Cleanup Card (5 in-place rows + calm Confirm/Cancel review bar)
    // -------------------------------------------------------------------------
    const cleanCard = vbox('ac-card', {x_expand: true});
    const cleanHead = hbox('ac-row-top', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanTitle = lbl('Storage Cleanup', 'ac-gauge-label', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanTotalLbl = lbl('Scanning…', 'ac-section-aside', {y_align: ALIGN.CENTER});
    add(cleanHead, cleanTitle, cleanTotalLbl);

    const rowsBox = vbox('ac-clean-rows', {x_expand: true});
    const cleanRowMap = new Map();
    for (const spec of CLEAN_ROWS) {
        const row = hbox('ac-row ac-row-compact', {x_expand: true, y_align: ALIGN.CENTER});
        const icon = new St.Icon({icon_name: spec.icon, style_class: 'ac-row-icon', y_align: ALIGN.CENTER});
        const txt = vbox('ac-row-text', {x_expand: true});
        const nameLbl = lbl(spec.title, 'ac-row-name', {x_expand: true});
        const detLbl = lbl('Checking…', 'ac-row-detail', {x_expand: true});
        add(txt, nameLbl, detLbl);
        const chip = makeChip('0 B', 'idle');
        add(row, icon, txt, chip);
        rowsBox.add_child(row);
        cleanRowMap.set(spec.id, {row, detLbl, chip});
    }

    // Primary Cleanup Buttons
    const cleanActions = hbox('ac-actions-row', {x_expand: true});
    const safeCleanBtn = new St.Button({
        label: 'Safe Clean',
        style_class: 'ac-button ac-button-accent',
        can_focus: true,
        x_expand: true,
    });
    safeCleanBtn.connect('clicked', () =>
        launchUpdaterTerminal(['--cleanup-only', '--cleanup', 'safe'], 'AI Control — Safe Clean'));

    const deepCleanBtn = new St.Button({
        label: 'Deep Clean',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    add(cleanActions, safeCleanBtn, deepCleanBtn);

    // Calm Persistent Inline Confirmation Bar for Deep Clean (NO 4s countdown!)
    const deepConfirmBox = vbox('ac-confirm-bar', {x_expand: true, visible: false});
    const deepConfirmText = wrapped(
        'Removes stale dev build directories and verified merged git worktrees.',
        'ac-opt-warn-note',
        {x_expand: true}
    );
    const deepConfirmRow = hbox('ac-actions-row', {x_expand: true});
    const deepGoBtn = new St.Button({
        label: 'Confirm Deep Clean',
        style_class: 'ac-button ac-button-armed',
        can_focus: true,
        x_expand: true,
    });
    const deepCancelBtn = new St.Button({
        label: 'Cancel',
        style_class: 'ac-button',
        can_focus: true,
    });
    add(deepConfirmRow, deepGoBtn, deepCancelBtn);
    add(deepConfirmBox, deepConfirmText, deepConfirmRow);

    deepCleanBtn.connect('clicked', () => {
        deepConfirmBox.visible = !deepConfirmBox.visible;
        scheduleFit?.();
    });
    deepCancelBtn.connect('clicked', () => {
        deepConfirmBox.visible = false;
        scheduleFit?.();
    });
    deepGoBtn.connect('clicked', () => {
        deepConfirmBox.visible = false;
        launchUpdaterTerminal(['--cleanup-only', '--cleanup', 'deep'], 'AI Control — Deep Clean');
    });

    // Collapsed Aggressive Clean Drawer
    const aggrDrawer = makeDrawer('Aggressive Clean', {
        summary: 'Old kernels & scratch',
        onToggle: () => scheduleFit?.(),
    });
    const aggrNote = wrapped(
        'Also prunes old kernels (keeps 2 newest + running) and hidden migration scratch.',
        'ac-opt-warn-note',
        {x_expand: true}
    );
    const aggrRow = hbox('ac-actions-row', {x_expand: true});
    const aggrRunBtn = new St.Button({
        label: 'Confirm Aggressive Clean',
        style_class: 'ac-button ac-button-armed',
        can_focus: true,
        x_expand: true,
    });
    aggrRunBtn.connect('clicked', () => {
        aggrDrawer.setOpen(false);
        launchUpdaterTerminal(
            ['--cleanup-only', '--cleanup', 'aggressive', '--confirm-aggressive'],
            'AI Control — Aggressive Clean'
        );
    });
    aggrRow.add_child(aggrRunBtn);
    add(aggrDrawer.body, aggrNote, aggrRow);

    add(cleanCard, cleanHead, rowsBox, cleanActions, deepConfirmBox, aggrDrawer.box);
    page.add_child(cleanCard);

    // -------------------------------------------------------------------------
    // Hardware Speed Command Runner (error-first + destroyed guard!)
    // -------------------------------------------------------------------------
    function showFeedback(text, isErr = false) {
        if (destroyed)
            return;
        if (feedbackTimerId) {
            GLib.source_remove(feedbackTimerId);
            feedbackTimerId = 0;
        }
        feedbackLbl.text = clip(text, 140);
        feedbackLbl.style_class = isErr ? 'ac-opt-feedback ac-opt-error' : 'ac-opt-feedback';
        feedbackLbl.visible = true;
        scheduleFit?.();
        feedbackTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, isErr ? 8 : 5, () => {
            feedbackTimerId = 0;
            if (!destroyed)
                feedbackLbl.visible = false;
            return GLib.SOURCE_REMOVE;
        });
    }

    function setButtonsEnabled(en) {
        toggleSpeedBtn.reactive = en;
        boostBtn.reactive = en;
        dropBtn.reactive = en;
        trimBtn.reactive = en;
        resetBtn.reactive = en;
    }

    async function runOptimize(action, fallbackMsg) {
        if (busy || destroyed)
            return;
        busy = true;
        setButtonsEnabled(false);
        showFeedback(`Running ${action}…`, false);
        try {
            const res = await runHwCmd(['optimize', action]);
            if (destroyed)
                return;
            if (res?.error || res?.ok === false) {
                showFeedback(res?.error || `Failed to run ${action}`, true);
            } else {
                if (res?.sys_metrics)
                    hwSnap = res;
                renderHw();
                showFeedback(res?.last_action_note || fallbackMsg, false);
            }
        } catch (e) {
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
    // Render Functions (pure in-place updates!)
    // -------------------------------------------------------------------------
    function renderUpdater() {
        const d = updSnap?.disk_after || updSnap?.disk_before;
        const rTot = num(d?.root_total_bytes);
        const rUsed = num(d?.root_used_bytes);
        const rAvail = num(d?.root_avail_bytes);
        if (rTot > 0 && Number.isFinite(rUsed)) {
            const pct = Math.min(100, Math.max(0, (rUsed / rTot) * 100));
            const lv = pctLevel(pct, 80, 92);
            diskRing.ring.style_class = `ac-ring ac-ring-md ac-level-${lv}`;
            diskRing.stack.style_class = `ac-ring-stack ac-ring-md-stack ac-level-${lv}`;
            diskRing.ring.setValue(pct);
            const pctStr = `${Math.round(pct)}%`;
            diskRing.pctLabel.text = pctStr;
            diskRing.pctLabel.style_class = pctStr.length >= 4 ? 'ac-ring-pct ac-ring-pct-wide' : 'ac-ring-pct';
            diskFreeLbl.text = `${fmtBytes(rAvail)} free`;
            diskSubLbl.text = `${fmtBytes(rUsed)} of ${fmtBytes(rTot)} used`;
        }

        const bTot = num(d?.boot_total_bytes);
        const bUsed = num(d?.boot_used_bytes);
        if (bTot > 0 && Number.isFinite(bUsed)) {
            const bPct = Math.min(100, Math.max(0, (bUsed / bTot) * 100));
            bootBar.style_class = `ac-bar ac-level-${pctLevel(bPct, 75, 88)}`;
            bootBar.setValue(bPct);
            bootVal.text = `${fmtBytes(bUsed)} / ${fmtBytes(bTot)}`;
        }

        const byId = new Map();
        for (const r of (updSnap?.results || updSnap?.tasks || []))
            byId.set(r.id, r);

        let totalEst = 0;
        let deepEst = 0;
        for (const spec of CLEAN_ROWS) {
            const entry = cleanRowMap.get(spec.id);
            const r = byId.get(spec.id);
            if (!r) {
                entry.detLbl.text = 'Waiting for check…';
                setChip(entry.chip, '—', 'idle');
                continue;
            }
            const est = Number(r.estimated_reclaim_bytes || 0);
            const rec = Number(r.reclaimed_bytes || 0);
            const bytes = est > 0 ? est : rec;
            totalEst += est;
            if (spec.id === 'clean-deep')
                deepEst = est;

            const note = r.error ? clip(r.error, 64)
                : (r.notes?.[0] ? clip(r.notes[0].replace(/^\[dry-run\]\s*/i, ''), 64) : 'Clean');
            entry.detLbl.text = note;

            if (r.status === 'FAILED') {
                setChip(entry.chip, 'Failed', 'bad');
            } else if (bytes > 0) {
                const lv = bytes >= 1024 * 1024 * 1024 ? 'warn' : 'ok';
                setChip(entry.chip, fmtBytes(bytes), lv);
            } else {
                setChip(entry.chip, 'Clean', 'ok');
            }
        }

        cleanTotalLbl.text = totalEst > 0 ? `${fmtBytes(totalEst)} ready to free` : 'Already clean';
        deepConfirmText.text = deepEst > 0
            ? `Frees ~${fmtBytes(deepEst)} of stale build dirs & merged git worktrees.`
            : 'Removes stale dev build dirs and verified merged git worktrees.';
    }

    function renderHw() {
        const m = hwSnap?.sys_metrics;
        const canAct = Boolean(hwSnap?.daemon_connected && !hwSnap?.read_only) && !busy;

        if (m) {
            const mTot = num(m.mem_total_mib);
            const mUsed = num(m.mem_used_mib);
            if (mTot > 0 && Number.isFinite(mUsed)) {
                const pct = Math.min(100, Math.max(0, (mUsed / mTot) * 100));
                ramBar.style_class = `ac-bar ac-level-${pctLevel(pct, 82, 93)}`;
                ramBar.setValue(pct);
                const sw = num(m.swap_used_mib) || 0;
                ramVal.text = `${fmtGiB(mUsed)} / ${fmtGiB(mTot)}${sw > 0 ? ` · ${fmtGiB(sw)} swap` : ''}`;
            }

            const pCpu = num(m.psi_cpu_some_avg10) || 0;
            const pMem = num(m.psi_mem_some_avg10) || 0;
            const pIo = num(m.psi_io_some_avg10) || 0;
            const peak = Math.max(pCpu, pMem, pIo);
            if (peak >= 20) {
                healthTag.text = 'High Load';
                healthTag.style_class = 'ac-tag ac-level-bad';
            } else if (peak >= 5) {
                healthTag.text = 'Busy';
                healthTag.style_class = 'ac-tag ac-level-warn';
            } else {
                healthTag.text = 'System Smooth';
                healthTag.style_class = 'ac-tag ac-level-ok';
            }

            psiVal.text = `CPU ${pCpu.toFixed(1)}% · Mem ${pMem.toFixed(1)}% · Disk ${pIo.toFixed(1)}%`;
            swapVal.text = `Swappiness ${m.swappiness ?? '—'} · Cache ${m.vfs_cache_pressure ?? '—'}`;
            const scheds = (m.nvme_schedulers || []).map(s => `${s.device}: ${s.scheduler}`).join(', ');
            nvmeVal.text = scheds || 'none';
            thpVal.text = `THP ${m.thp_mode || 'madvise'}`;

            const isOpt = Boolean(m.speed_optimized);
            setChip(speedChip, isOpt ? 'Active' : 'Off', isOpt ? 'ok' : 'idle');
            toggleSpeedBtn.label = isOpt ? 'Restore Defaults' : 'Enable Speed Tuning';
            toggleSpeedBtn.style_class = isOpt ? 'ac-button' : 'ac-button ac-button-accent';
        }
        setButtonsEnabled(canAct);
    }

    function updateUpdaterSnapshot(snap) {
        updSnap = snap;
        renderUpdater();
    }

    function updateHwSnapshot(snap) {
        hwSnap = snap;
        renderHw();
    }

    function getBadgeLevel(uSnap, hSnap) {
        let lv = 'ok';
        const d = uSnap?.disk_after || uSnap?.disk_before;
        const rTot = num(d?.root_total_bytes);
        const rUsed = num(d?.root_used_bytes);
        if (rTot > 0 && Number.isFinite(rUsed))
            lv = maxLevel(lv, pctLevel((rUsed / rTot) * 100, 82, 92));

        const est = (uSnap?.results || [])
            .filter(r => typeof r.layer === 'string' && r.layer.startsWith('cleanup-'))
            .reduce((acc, r) => acc + Number(r.estimated_reclaim_bytes || 0), 0);
        if (est >= 5 * 1024 * 1024 * 1024)
            lv = maxLevel(lv, 'warn');

        const m = hSnap?.sys_metrics;
        if (m) {
            const peak = Math.max(
                num(m.psi_cpu_some_avg10) || 0,
                num(m.psi_mem_some_avg10) || 0,
                num(m.psi_io_some_avg10) || 0
            );
            if (peak >= 20)
                lv = maxLevel(lv, 'bad');
            else if (peak >= 5)
                lv = maxLevel(lv, 'warn');
        }
        return lv;
    }

    return {
        actor: page,
        updateUpdaterSnapshot,
        updateHwSnapshot,
        getBadgeLevel,
        destroy() {
            destroyed = true;
            if (feedbackTimerId) {
                GLib.source_remove(feedbackTimerId);
                feedbackTimerId = 0;
            }
        },
    };
}
