// Tab 3 — Optimize: NVMe HD trash reclamation + live OS/app speed & resource optimization.

import GLib from 'gi://GLib';
import St from 'gi://St';

import {
    ALIGN, AcBar, add, clamp, clearBox, clip, fmtBytes, fmtGiB, hbox, lbl,
    makeChip, makeRingStack, maxLevel, num, statusLevel, vbox, wrapped,
} from './widgets.js';

const CONFIRM_MS = 4000;

const CLEANUP_ROWS = [
    {id: 'clean-safe-caches', title: 'App, Browser & Trash Caches', icon: 'user-trash-symbolic'},
    {id: 'clean-system', title: 'DNF5, Journal & Flatpak Unused', icon: 'drive-harddisk-symbolic'},
    {id: 'clean-podman', title: 'Podman Layers & Volumes', icon: 'package-x-generic-symbolic'},
    {id: 'clean-versions', title: 'Superseded Tool Versions', icon: 'document-revert-symbolic'},
    {id: 'clean-deep', title: 'Deep Builds, Worktrees & Downloads', icon: 'edit-clear-all-symbolic'},
];

function extractDisk(snap) {
    const d = snap?.disk_after || snap?.disk_before || null;
    if (!d)
        return null;
    const rootTotal = Number(d.btrfs_total_bytes || d.root_total_bytes || d.root?.total_bytes || 0);
    const rootUsed = Number(d.btrfs_used_bytes ?? d.root_used_bytes ?? d.root?.used_bytes ?? 0);
    const rootAvail = Number(d.root_avail_bytes ?? d.root?.avail_bytes ?? Math.max(0, rootTotal - rootUsed));
    const bootTotal = Number(d.boot_total_bytes || d.boot?.total_bytes || 0);
    const bootUsed = Number(d.boot_used_bytes ?? d.boot?.used_bytes ?? 0);
    const bootAvail = Number(d.boot_avail_bytes ?? d.boot?.avail_bytes ?? Math.max(0, bootTotal - bootUsed));
    return {rootTotal, rootUsed, rootAvail, bootTotal, bootUsed, bootAvail};
}

function getResults(snap) {
    if (Array.isArray(snap?.results))
        return snap.results;
    if (Array.isArray(snap?.tasks))
        return snap.tasks;
    return [];
}

function formatPsi(v) {
    const n = num(v);
    if (!Number.isFinite(n))
        return '—';
    return `${n.toFixed(1)}%`;
}

function psiLevel(cpu, mem, io) {
    const peak = Math.max(num(cpu) || 0, num(mem) || 0, num(io) || 0);
    if (peak >= 15)
        return 'bad';
    if (peak >= 3)
        return 'warn';
    return 'ok';
}

export function createOptimizeTab({runHwCmd, launchUpdaterTerminal, scheduleFit}) {
    const actor = vbox('ac-tab-page ac-optimize', {x_expand: true});

    let armedAction = null; // 'deep' | 'aggressive' | null
    let armTimerId = 0;
    let hwBusy = false;
    let lastActionMsg = '';

    // -------------------------------------------------------------------------
    // 1. Storage & Memory Hero Card (NVMe Ring + /boot Bar + RAM/ZRAM + PSI)
    // -------------------------------------------------------------------------
    const heroCard = vbox('ac-card ac-opt-hero-card', {x_expand: true});
    const heroTop = hbox('ac-gauge-hero-sm', {x_expand: true, y_align: ALIGN.CENTER});
    const nvmeGauge = makeRingStack('ac-ring-lg', 0, 'Btrfs', 'ok');

    const heroInfo = vbox('ac-gauge-info', {x_expand: true, y_align: ALIGN.CENTER});
    const nvmeTitleRow = hbox('ac-gauge-title', {x_expand: true, y_align: ALIGN.CENTER});
    const nvmeTitle = lbl('NVMe Root', 'ac-gauge-label', {x_expand: true, y_align: ALIGN.CENTER});
    const reclaimPill = lbl('0 B cleanable', 'ac-tag ac-level-ok', {y_align: ALIGN.CENTER});
    add(nvmeTitleRow, nvmeTitle, reclaimPill);

    const nvmeFreeLbl = lbl('Scanning Btrfs storage…', 'ac-gauge-reset');
    const bootMeta = hbox('ac-extra-head', {x_expand: true});
    const bootLbl = lbl('/boot', 'ac-extra-label', {x_expand: true});
    const bootVal = lbl('—', 'ac-extra-value');
    add(bootMeta, bootLbl, bootVal);
    const bootBar = new AcBar('ac-bar', 0);

    const ramMeta = hbox('ac-extra-head', {x_expand: true});
    const ramLbl = lbl('RAM & ZRAM', 'ac-extra-label', {x_expand: true});
    const ramVal = lbl('—', 'ac-extra-value');
    add(ramMeta, ramLbl, ramVal);
    const ramBar = new AcBar('ac-bar', 0);

    add(heroInfo, nvmeTitleRow, nvmeFreeLbl, bootMeta, bootBar, ramMeta, ramBar);
    add(heroTop, nvmeGauge.stack, heroInfo);

    // Live PSI responsiveness strip inside Hero Card
    const psiStrip = hbox('ac-psi-strip', {x_expand: true, y_align: ALIGN.CENTER});
    const psiTitle = lbl('Stall Pressure (10s)', 'ac-psi-title', {x_expand: true, y_align: ALIGN.CENTER});
    const psiCpu = lbl('CPU —', 'ac-psi-pill');
    const psiMem = lbl('MEM —', 'ac-psi-pill');
    const psiIo = lbl('I/O —', 'ac-psi-pill');
    add(psiStrip, psiTitle, psiCpu, psiMem, psiIo);

    add(heroCard, heroTop, psiStrip);

    // -------------------------------------------------------------------------
    // 2. OS & App Speed Optimizer Card (Live via ai-controld, zero sudo prompt)
    // -------------------------------------------------------------------------
    const speedSection = vbox('ac-section', {x_expand: true});
    const speedHead = hbox('ac-section-head', {x_expand: true, y_align: ALIGN.CENTER});
    const speedHeadTitle = lbl('OS & APP SPEED TUNING', 'ac-section-title', {x_expand: true, y_align: ALIGN.CENTER});
    const speedStateChip = makeChip('Checking', 'idle');
    add(speedHead, speedHeadTitle, speedStateChip);

    const speedCard = vbox('ac-card ac-speed-card', {x_expand: true});
    const vmRow = hbox('ac-kv-row', {x_expand: true});
    const vmKey = lbl('Kernel VM Latency', 'ac-kv-key', {x_expand: true});
    const vmVal = lbl('—', 'ac-kv-val');
    add(vmRow, vmKey, vmVal);

    const ioRow = hbox('ac-kv-row', {x_expand: true});
    const ioKey = lbl('NVMe I/O & Load', 'ac-kv-key', {x_expand: true});
    const ioVal = lbl('—', 'ac-kv-val');
    add(ioRow, ioKey, ioVal);

    const speedFeedback = wrapped('', 'ac-opt-feedback', {visible: false});

    const speedBtns = hbox('ac-actions-row', {x_expand: true});
    const btnOptimize = new St.Button({
        style_class: 'ac-button ac-button-accent',
        label: 'Optimize Speed',
        can_focus: true,
        x_expand: true,
    });
    const btnBoost = new St.Button({
        style_class: 'ac-button',
        label: 'Boost + TRIM',
        can_focus: true,
        x_expand: true,
    });
    const btnReset = new St.Button({
        style_class: 'ac-button',
        label: 'Stock',
        can_focus: true,
    });

    const runOptCmd = async (args, pendingText) => {
        if (hwBusy)
            return;
        hwBusy = true;
        btnOptimize.reactive = false;
        btnBoost.reactive = false;
        btnReset.reactive = false;
        speedFeedback.text = pendingText;
        speedFeedback.visible = true;
        scheduleFit?.();
        try {
            const res = await runHwCmd(args);
            lastActionMsg = res?.last_action_note || (res?.ok ? 'Applied kernel optimization.' : (res?.error || 'Daemon required (run sudo ./install.sh --daemon).'));
            speedFeedback.text = clip(lastActionMsg, 140);
            speedFeedback.visible = Boolean(lastActionMsg);
        } catch (e) {
            lastActionMsg = clip(e?.message || `${e}`, 140);
            speedFeedback.text = lastActionMsg;
            speedFeedback.visible = true;
        } finally {
            hwBusy = false;
            btnOptimize.reactive = true;
            btnBoost.reactive = true;
            btnReset.reactive = true;
            scheduleFit?.();
        }
    };

    btnOptimize.connect('clicked', () => runOptCmd(['optimize', 'apply'], 'Applying low-latency VM & NVMe tuning…'));
    btnBoost.connect('clicked', () => runOptCmd(['optimize', 'boost'], 'Dropping page cache, running NVMe TRIM & tuning…'));
    btnReset.connect('clicked', () => runOptCmd(['optimize', 'reset'], 'Restoring stock Fedora kernel defaults…'));

    add(speedBtns, btnOptimize, btnBoost, btnReset);
    add(speedCard, vmRow, ioRow, speedFeedback, speedBtns);
    add(speedSection, speedHead, speedCard);

    // -------------------------------------------------------------------------
    // 3. NVMe & App Trash Reclamation Card (3-Tier Safe / Deep / Aggressive)
    // -------------------------------------------------------------------------
    const cleanSection = vbox('ac-section', {x_expand: true});
    const cleanHead = hbox('ac-section-head', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanHeadTitle = lbl('STORAGE & APP TRASH CLEANER', 'ac-section-title', {x_expand: true, y_align: ALIGN.CENTER});
    const cleanTotalAside = lbl('Scanning…', 'ac-section-aside', {y_align: ALIGN.CENTER});
    add(cleanHead, cleanHeadTitle, cleanTotalAside);

    const cleanCard = vbox('ac-card ac-list-card', {x_expand: true});

    const cleanBtns = hbox('ac-actions-row', {x_expand: true});
    const btnSafe = new St.Button({
        style_class: 'ac-button',
        label: 'Safe Clean',
        can_focus: true,
        x_expand: true,
    });
    const btnDeep = new St.Button({
        style_class: 'ac-button ac-button-accent',
        label: 'Deep Clean',
        can_focus: true,
        x_expand: true,
    });
    const btnAggr = new St.Button({
        style_class: 'ac-button',
        label: 'Aggressive…',
        can_focus: true,
    });
    const armNote = wrapped('', 'ac-opt-warn-note', {visible: false});

    function clearArm() {
        if (armTimerId) {
            GLib.source_remove(armTimerId);
            armTimerId = 0;
        }
        armedAction = null;
        btnDeep.label = 'Deep Clean';
        btnDeep.remove_style_class_name('ac-button-armed');
        btnAggr.label = 'Aggressive…';
        btnAggr.remove_style_class_name('ac-button-armed');
        armNote.visible = false;
    }

    function armOrRun(kind) {
        if (armedAction === kind) {
            clearArm();
            if (kind === 'deep') {
                launchUpdaterTerminal(
                    ['--cleanup-only', '--cleanup', 'deep'],
                    'AI Control — Deep NVMe & App Cleanup'
                );
            } else {
                launchUpdaterTerminal(
                    ['--cleanup-only', '--cleanup', 'aggressive'],
                    'AI Control — Aggressive NVMe Reclamation'
                );
            }
            return;
        }
        clearArm();
        armedAction = kind;
        if (kind === 'deep') {
            btnDeep.label = 'Confirm Deep';
            btnDeep.add_style_class_name('ac-button-armed');
            armNote.text = 'Click again within 4s to remove merged worktrees, stale builds, & old caches.';
        } else {
            btnAggr.label = 'Confirm All';
            btnAggr.add_style_class_name('ac-button-armed');
            armNote.text = 'Click again within 4s for aggressive cleanup (terminal asks for AGGRESSIVE).';
        }
        armNote.visible = true;
        scheduleFit?.();
        armTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, CONFIRM_MS, () => {
            armTimerId = 0;
            clearArm();
            scheduleFit?.();
            return GLib.SOURCE_REMOVE;
        });
    }

    btnSafe.connect('clicked', () => {
        clearArm();
        launchUpdaterTerminal(
            ['--cleanup-only', '--cleanup', 'safe'],
            'AI Control — Safe Cache & Trash Cleanup'
        );
    });
    btnDeep.connect('clicked', () => armOrRun('deep'));
    btnAggr.connect('clicked', () => armOrRun('aggressive'));

    add(cleanBtns, btnSafe, btnDeep, btnAggr);
    add(cleanSection, cleanHead, cleanCard, armNote, cleanBtns);

    add(actor, heroCard, speedSection, cleanSection);

    function updateUpdaterSnapshot(snap) {
        const disk = extractDisk(snap);
        if (disk && disk.rootTotal > 0) {
            const usedPct = clamp((disk.rootUsed / disk.rootTotal) * 100, 0, 100);
            const rLv = usedPct >= 90 ? 'bad' : usedPct >= 78 ? 'warn' : 'ok';
            nvmeGauge.ring.setValue(usedPct);
            nvmeGauge.ring.style_class = `ac-ring ac-ring-lg ac-level-${rLv}`;
            nvmeGauge.stack.style_class = `ac-ring-stack ac-ring-lg-stack ac-level-${rLv}`;
            nvmeGauge.pctLabel.text = `${Math.round(usedPct)}%`;
            nvmeFreeLbl.text = `${fmtBytes(disk.rootAvail)} free of ${fmtBytes(disk.rootTotal)}`;
        } else {
            nvmeFreeLbl.text = 'NVMe stats pending scan…';
        }

        if (disk && disk.bootTotal > 0) {
            const bPct = clamp((disk.bootUsed / disk.bootTotal) * 100, 0, 100);
            const bLv = bPct >= 85 ? 'bad' : bPct >= 70 ? 'warn' : 'ok';
            bootBar.setValue(bPct);
            bootBar.style_class = `ac-bar ac-level-${bLv}`;
            bootVal.text = `${Math.round(bPct)}% · ${fmtBytes(disk.bootAvail)} free`;
        } else {
            bootVal.text = '—';
        }

        const results = getResults(snap);
        const byId = new Map(results.map(t => [t.id, t]));
        const pendingSet = new Set(Array.isArray(snap?.pending) ? snap.pending : []);

        let totalEst = 0;
        clearBox(cleanCard);
        for (const rowDef of CLEANUP_ROWS) {
            const t = byId.get(rowDef.id);
            const est = Number(t?.estimated_reclaim_bytes ?? t?.estimated_bytes ?? 0);
            const rec = Number(t?.reclaimed_bytes ?? 0);
            const bytes = Math.max(est, rec);
            totalEst += est;
            const lv = !t
                ? 'idle'
                : bytes >= 500 * 1024 * 1024
                    ? 'warn'
                    : statusLevel(t.status);
            const chipText = !t
                ? (pendingSet.has(rowDef.id) ? 'Scanning' : '—')
                : bytes > 0
                    ? fmtBytes(bytes)
                    : (t.status === 'CLEANED' ? 'Cleaned' : 'Clean');
            const detail = t?.notes?.[0]
                ? clip(t.notes[0].replace(/^\[dry-run\]\s*/i, ''), 72)
                : (t ? 'No reclaimable bloat detected' : 'Waiting for scan…');

            const row = hbox(`ac-row ac-row-compact ac-level-${lv}`, {x_expand: true, y_align: ALIGN.CENTER});
            const icon = new St.Icon({icon_name: rowDef.icon, style_class: 'ac-row-icon', y_align: ALIGN.CENTER});
            const body = vbox('ac-row-text', {x_expand: true});
            add(body, lbl(rowDef.title, 'ac-row-name'), lbl(detail, 'ac-row-detail'));
            add(row, icon, body, makeChip(chipText, lv));
            cleanCard.add_child(row);
        }

        const pLv = totalEst >= 2 * 1024 * 1024 * 1024 ? 'warn' : 'ok';
        reclaimPill.text = totalEst > 0 ? `${fmtBytes(totalEst)} cleanable` : 'Drive Clean';
        reclaimPill.style_class = `ac-tag ac-level-${pLv}`;
        cleanTotalAside.text = totalEst > 0 ? `${fmtBytes(totalEst)} reclaimable` : 'All clean';
    }

    function updateHwSnapshot(hwSnap) {
        const m = hwSnap?.sys_metrics || hwSnap?.system_perf || null;
        if (!m) {
            ramVal.text = 'Daemon offline';
            vmVal.text = 'Start ai-controld for live tuning';
            ioVal.text = '—';
            speedStateChip.style_class = 'ac-chip ac-level-idle';
            return;
        }

        // RAM & ZRAM bar
        const total = num(m.mem_total_mib) || 0;
        const used = num(m.mem_used_mib) || 0;
        if (total > 0) {
            const rPct = clamp((used / total) * 100, 0, 100);
            const rLv = rPct >= 90 ? 'bad' : rPct >= 78 ? 'warn' : 'ok';
            ramBar.setValue(rPct);
            ramBar.style_class = `ac-bar ac-level-${rLv}`;
            const zOrig = num(m.zram_orig_mib) || 0;
            const zComp = num(m.zram_compr_mib) || 0;
            const zTxt = zOrig > 1 && zComp > 0.1 ? ` · ZRAM ${(zOrig / zComp).toFixed(1)}×` : '';
            ramVal.text = `${fmtGiB(used)} / ${fmtGiB(total)}${zTxt}`;
        }

        // PSI pressure
        const pCpu = m.psi_cpu_some_avg10 ?? m.psi_cpu_avg10;
        const pMem = m.psi_mem_some_avg10 ?? m.psi_mem_avg10;
        const pIo = m.psi_io_some_avg10 ?? m.psi_io_avg10;
        psiCpu.text = `CPU ${formatPsi(pCpu)}`;
        psiMem.text = `MEM ${formatPsi(pMem)}`;
        psiIo.text = `I/O ${formatPsi(pIo)}`;
        const pLv = psiLevel(pCpu, pMem, pIo);
        psiStrip.style_class = `ac-psi-strip ac-level-${pLv}`;

        // Kernel VM + NVMe tuning telemetry
        const swp = m.swappiness ?? m.vm_swappiness;
        const vfs = m.vfs_cache_pressure ?? m.vm_vfs_cache_pressure;
        const dbg = m.dirty_background_mib ?? (m.vm_dirty_background_bytes ? Math.round(m.vm_dirty_background_bytes / 1048576) : null);
        const dirty = m.dirty_mib ?? (m.vm_dirty_bytes ? Math.round(m.vm_dirty_bytes / 1048576) : null);
        const parts = [];
        if (swp !== null && swp !== undefined)
            parts.push(`swap ${swp}`);
        if (vfs !== null && vfs !== undefined)
            parts.push(`vfs ${vfs}`);
        if (dbg && dirty)
            parts.push(`dirty ${dbg}/${dirty}M`);
        vmVal.text = parts.join(' · ') || '—';

        const nvmes = Array.isArray(m.nvme_schedulers)
            ? m.nvme_schedulers.map(n => `${n.device}:${n.scheduler}`).join(' ')
            : '';
        const load = Number.isFinite(num(m.load_avg_1m)) ? `load ${num(m.load_avg_1m).toFixed(2)}` : '';
        ioVal.text = [nvmes, load].filter(Boolean).join(' · ') || '—';

        const isOpt = Boolean(m.speed_optimized ?? m.optimized);
        const ro = Boolean(hwSnap?.read_only || hwSnap?.daemon_connected === false);

        const chipKids = speedStateChip.get_children();
        const chipLabel = chipKids[1];
        if (ro) {
            speedStateChip.style_class = 'ac-chip ac-level-idle';
            if (chipLabel)
                chipLabel.text = 'Read-Only';
        } else if (isOpt) {
            speedStateChip.style_class = 'ac-chip ac-level-ok';
            if (chipLabel)
                chipLabel.text = 'Optimized';
        } else {
            speedStateChip.style_class = 'ac-chip ac-level-warn';
            if (chipLabel)
                chipLabel.text = 'Stock';
        }

        btnOptimize.label = isOpt ? 'Re-Apply Tune' : 'Optimize Speed';

        const note = `${hwSnap?.last_action_note || ''}`;
        const isOptNote = /\b(vm|nvme|trim|cache|boost|boot|tune|tuning|default|swappiness|journal)\b/i.test(note);
        if (isOptNote && !hwBusy) {
            speedFeedback.text = clip(note, 140);
            speedFeedback.visible = true;
        } else if (m.last_trim_result && !hwBusy && !lastActionMsg) {
            speedFeedback.text = clip(`Last TRIM: ${m.last_trim_result}`, 140);
            speedFeedback.visible = true;
        }
    }

    function getBadgeLevel(updSnap, hwSnap) {
        let lv = 'ok';
        const disk = extractDisk(updSnap);
        if (disk && disk.rootTotal > 0) {
            const pct = (disk.rootUsed / disk.rootTotal) * 100;
            if (pct >= 92)
                lv = maxLevel(lv, 'bad');
            else if (pct >= 82)
                lv = maxLevel(lv, 'warn');
        }
        const m = hwSnap?.sys_metrics || hwSnap?.system_perf;
        if (m) {
            const pLv = psiLevel(m.psi_cpu_some_avg10 ?? m.psi_cpu_avg10, m.psi_mem_some_avg10 ?? m.psi_mem_avg10, m.psi_io_some_avg10 ?? m.psi_io_avg10);
            lv = maxLevel(lv, pLv);
        }
        return lv;
    }

    return {
        actor,
        updateUpdaterSnapshot,
        updateHwSnapshot,
        getBadgeLevel,
        destroy() {
            clearArm();
        },
    };
}
