// AI Fedora Control Center — Pure Updates presentation-state reducer (zero GI imports).
// Directly unit-testable in standalone GJS (`gjs -m`).

export const UPDATE_CATEGORIES = [
    {
        id: 'system',
        title: 'System & Drivers',
        icon: 'computer-symbolic',
        match: t => ['system', 'drivers'].includes(t.layer) && t.id !== 'needs-restarting',
    },
    {
        id: 'apps',
        title: 'Apps & Runtimes',
        icon: 'system-software-install-symbolic',
        match: t => ['apps-rpm', 'apps-manual', 'flatpak', 'desktop', 'runtimes', 'clis'].includes(t.layer),
    },
    {
        id: 'repos',
        title: 'Git Repositories',
        icon: 'folder-remote-symbolic',
        match: t => t.id === 'git-repos',
    },
    {
        id: 'ai',
        title: 'AI Tools & Skills',
        icon: 'applications-science-symbolic',
        match: t => t.layer === 'ai-tools' || t.id === 'ai-skills' || t.id === 'ai-tracker',
    },
];

const LEVEL_RANK = {idle: 0, ok: 1, cyan: 2, warn: 3, bad: 4};

export function maxLevel(...levels) {
    let best = 'idle';
    let rank = 0;
    for (const lv of levels) {
        const r = LEVEL_RANK[lv] ?? 0;
        if (r > rank) {
            best = lv;
            rank = r;
        }
    }
    return best;
}

export function normalizeTypography(text) {
    return `${text ?? ''}`.replace(/<=/g, '≤').replace(/>=/g, '≥');
}

export function clipText(v, n = 180) {
    const t = `${v ?? ''}`;
    return t.length > n ? `${t.slice(0, n - 1)}…` : t;
}

export function isCleanupLayer(layer) {
    return typeof layer === 'string' && layer.startsWith('cleanup-');
}

export function shortOs(osName) {
    if (!osName)
        return 'Fedora Workstation';
    return `${osName}`
        .replace(/^Fedora Linux\s+(\d+).*/i, 'Fedora $1')
        .replace(/\s*\(Workstation Edition\)/i, '');
}

export const shortKernel = k => (k ? `${k}`.replace(/\.x86_64$/, '').replace(/\.fc\d+$/, '') : '');
const taskNotes = t => (Array.isArray(t?.notes) ? t.notes.filter(n => typeof n === 'string') : []);

export function parseRepoBehindCount(task, snap = null) {
    if (!task)
        return 0;
    if (task.id === 'git-repos' && Number.isInteger(snap?.repos_behind) && snap.repos_behind >= 0)
        return snap.repos_behind;
    for (const key of ['behind_count', 'repos_behind', 'updates_count']) {
        if (Number.isInteger(task[key]) && task[key] >= 0)
            return task[key];
    }
    if ((task.status === 'AVAILABLE' || task.status === 'PARTIAL')
        && Number.isInteger(task.item_count) && task.item_count >= 0)
        return task.item_count;
    const sources = [task.after, ...taskNotes(task)].filter(Boolean).map(String);
    for (const s of sources) {
        const m = /(\d+)\s+(?:repos?(?:itories)?\s+)?behind\b/i.exec(s);
        if (m) {
            const parsed = Number.parseInt(m[1], 10);
            if (Number.isFinite(parsed) && parsed > 0)
                return parsed;
        }
    }
    return task.status === 'AVAILABLE' || task.status === 'PARTIAL' ? 1 : 0;
}

export function taskSkippedCount(task, snap = null) {
    if (!task)
        return 0;
    if (Number.isInteger(task.skipped_count) && task.skipped_count > 0)
        return task.skipped_count;
    if (task.id === 'git-repos' && Number.isInteger(snap?.repos_skipped) && snap.repos_skipped > 0)
        return snap.repos_skipped;
    return task.status === 'SKIPPED' ? 1 : 0;
}

export function taskFailedCount(task, snap = null) {
    if (!task)
        return 0;
    if (Number.isInteger(task.failed_count) && task.failed_count > 0)
        return task.failed_count;
    if (task.id === 'git-repos' && Number.isInteger(snap?.repos_failed) && snap.repos_failed > 0)
        return snap.repos_failed;
    return task.status === 'FAILED' ? 1 : 0;
}

export function classifyDeferredTask(task) {
    if (!task)
        return 'running_app';
    const explicit = `${task.defer_reason ?? ''}`.toLowerCase();
    if (explicit.includes('reboot'))
        return 'reboot';
    if (explicit.includes('running') || explicit.includes('open') || explicit.includes('close') || explicit.includes('gui'))
        return 'running_app';

    const blob = [task.after, task.error, ...taskNotes(task)].filter(Boolean).join(' ').toLowerCase();
    const mentionsRunning = /\b(running|still open|close\b|active\b|in use|gui|ide|force-gui-replace)\b/.test(blob);
    const mentionsReboot = /\b(reboot|restart required|kernel.*installed|needs-restarting)\b/.test(blob);

    if (mentionsRunning)
        return 'running_app';
    if (mentionsReboot)
        return 'reboot';
    if (task.layer === 'system' || task.layer === 'drivers')
        return 'reboot';
    return 'running_app';
}

function statusLabelForItem(t) {
    if (t.status === 'DEFERRED')
        return classifyDeferredTask(t) === 'reboot' ? 'Reboot needed' : 'Close app to update';
    switch (t.status) {
    case 'UP_TO_DATE': return 'Current';
    case 'UPDATED': return 'Updated';
    case 'CLEANED': return 'Cleaned';
    case 'AVAILABLE': return 'Update';
    case 'PARTIAL': return 'Partial';
    case 'FAILED': return 'Failed';
    case 'SKIPPED': return 'Skipped';
    default: return 'Pending';
    }
}

export function summarizeUpdatesCategory(cat, tasks, pendingCount, loading = false, snap = null) {
    if (tasks.length === 0) {
        return {
            level: 'idle',
            chipText: (pendingCount > 0 || loading) ? 'Checking' : 'Idle',
            detail: (pendingCount > 0 || loading) ? 'Checking…' : 'Waiting for first check',
            lines: [],
            moreCount: 0,
        };
    }

    const failed = tasks.filter(t => taskFailedCount(t, snap) > 0);
    const avail = tasks.filter(t => t.status === 'AVAILABLE' || t.status === 'PARTIAL');
    const deferred = tasks.filter(t => t.status === 'DEFERRED');
    const deferredRunning = deferred.filter(t => classifyDeferredTask(t) === 'running_app');
    const deferredReboot = deferred.filter(t => classifyDeferredTask(t) === 'reboot');
    const skipped = tasks.filter(t => taskSkippedCount(t, snap) > 0);
    const skippedTotal = tasks.reduce((acc, t) => acc + taskSkippedCount(t, snap), 0);
    const failedTotal = tasks.reduce((acc, t) => acc + taskFailedCount(t, snap), 0);

    const level = failed.length > 0
        ? 'bad'
        : (avail.length > 0 || deferred.length > 0 || skippedTotal > 0) ? 'warn' : 'ok';

    const repoBehind = cat.id === 'repos' ? parseRepoBehindCount(tasks[0], snap) : 0;

    let chipText = 'Current';
    if (failed.length > 0)
        chipText = `${failedTotal} failed`;
    else if (avail.length > 0)
        chipText = (cat.id === 'repos' && repoBehind > 0)
            ? `${repoBehind} behind`
            : (avail.length === 1 ? '1 update' : `${avail.length} updates`);
    else if (deferredRunning.length > 0)
        chipText = 'Close app';
    else if (deferredReboot.length > 0)
        chipText = 'Reboot';
    else if (skippedTotal > 0)
        chipText = `${skippedTotal} skipped`;

    let detail = `${tasks.length} checked · all current`;
    if (cat.id === 'repos') {
        const t = tasks[0];
        const prefix = t.before && t.before !== '-' ? `${t.before} · ` : '';
        if (failed.length > 0) {
            detail = clipText(t.error || `${failedTotal} repository check${failedTotal === 1 ? '' : 's'} failed`, 68);
        } else if (avail.length > 0 && repoBehind > 0) {
            const skipPart = skippedTotal > 0 ? ` · ${skippedTotal} skipped` : '';
            detail = `${prefix}${repoBehind} ${repoBehind === 1 ? 'repository' : 'repositories'} behind${skipPart}`;
        } else if (skippedTotal > 0) {
            if (t.status === 'UPDATED') {
                const updCnt = Number.isInteger(t.item_count) && t.item_count > 0 ? t.item_count : null;
                const updPart = updCnt ? `${updCnt} updated` : (t.after && t.after !== '-' ? t.after : 'Partial update');
                detail = clipText(`${updPart} · ${skippedTotal} skipped`, 68);
            } else {
                const afterHasSkip = t.after && /skip/i.test(t.after);
                detail = clipText(
                    afterHasSkip ? `${prefix}${t.after}` : `${prefix}${skippedTotal} skipped (incomplete)`,
                    68
                );
            }
        } else if (t.after && t.after !== '-') {
            detail = clipText(`${prefix}${t.after}`, 68);
        } else if (taskNotes(t)[0]) {
            detail = clipText(taskNotes(t)[0], 68);
        }
    } else if (failed.length > 0) {
        detail = clipText(`${failed[0].name}: ${failed[0].error || 'failed'}`, 68);
    } else if (avail.length > 0) {
        const names = avail.slice(0, 2).map(t => t.name).join(', ');
        detail = avail.length > 2 ? `${names} +${avail.length - 2} more` : names;
    } else if (deferredRunning.length > 0) {
        detail = `Close ${deferredRunning.slice(0, 2).map(t => t.name).join(', ')} to update`;
    } else if (deferredReboot.length > 0) {
        detail = clipText(taskNotes(deferredReboot[0])[0] || `${deferredReboot[0].name}: reboot required`, 68);
    } else if (skippedTotal > 0) {
        const names = skipped.slice(0, 2).map(t => t.name).join(', ');
        const anyUpdated = skipped.some(t => t.status === 'UPDATED');
        detail = anyUpdated
            ? `Partial completion · ${skippedTotal} skipped`
            : (skipped.length === 1 && skippedTotal === 1
                ? `Check incomplete · ${names} skipped`
                : `Check incomplete · ${skippedTotal} skipped`);
    } else if (cat.id === 'ai') {
        const sk = tasks.find(t => t.id === 'ai-skills');
        const skNote = sk?.before && sk.before !== '-' ? ` · ${sk.before}` : '';
        detail = `${tasks.length} tools checked${skNote}`;
    }

    const allLines = [];
    const ordered = [
        ...failed,
        ...avail,
        ...deferred,
        ...skipped,
        ...tasks.filter(t => !failed.includes(t) && !avail.includes(t) && !deferred.includes(t) && !skipped.includes(t)),
    ];
    if (cat.id === 'repos' && taskNotes(tasks[0]).length > 0) {
        for (const note of taskNotes(tasks[0]))
            allLines.push(`• ${normalizeTypography(note)}`);
    } else {
        for (const t of ordered) {
            const ver = t.before && t.before !== '-' && t.after && t.after !== '-' && t.before !== t.after
                ? `${t.before} → ${t.after}`
                : (t.after && t.after !== '-' ? t.after : statusLabelForItem(t));
            const firstNote = taskNotes(t)[0];
            const extra = t.error
                ? ` — ${t.error}`
                : (t.status === 'DEFERRED' || t.status === 'SKIPPED') && firstNote
                    ? ` — ${firstNote}`
                    : '';
            allLines.push(`• ${t.name}: ${ver}${normalizeTypography(extra)}`);
        }
    }

    const MAX_VISIBLE = 6;
    return {
        level,
        chipText,
        detail: normalizeTypography(detail),
        lines: allLines.slice(0, MAX_VISIBLE),
        moreCount: Math.max(0, allLines.length - MAX_VISIBLE),
    };
}

export function reduceUpdatesPresentation(snap, loading = false, errorMsg = null, staleInfo = null) {
    const allTasks = snap?.results || snap?.tasks || [];
    const nonClean = allTasks.filter(t => !isCleanupLayer(t.layer));
    const pending = snap?.pending || [];
    const done = allTasks.length;
    const total = done + pending.length;

    const failed = nonClean.filter(t => taskFailedCount(t, snap) > 0);
    const avail = nonClean.filter(t => t.status === 'AVAILABLE' || t.status === 'PARTIAL');
    const deferred = nonClean.filter(t => t.status === 'DEFERRED');
    const deferredRunning = deferred.filter(t => classifyDeferredTask(t) === 'running_app');
    const deferredReboot = deferred.filter(t => classifyDeferredTask(t) === 'reboot');
    const skippedTasks = nonClean.filter(t => taskSkippedCount(t, snap) > 0);
    const skippedTotal = nonClean.reduce((acc, t) => acc + taskSkippedCount(t, snap), 0);
    const failedTotal = nonClean.reduce((acc, t) => acc + taskFailedCount(t, snap), 0);
    const partialUpdated = skippedTasks.some(t => t.status === 'UPDATED');

    let updateUnits = 0;
    for (const t of avail)
        updateUnits += t.id === 'git-repos' ? parseRepoBehindCount(t, snap) : 1;

    const onlyReposAvail = avail.length === 1 && avail[0].id === 'git-repos';
    const rebootReasons = (snap?.reboot_reasons || []).filter(Boolean).join(' · ');
    const rebootFallback = 'A new kernel or system library is waiting.';

    let heroLv = 'idle';
    let title = 'Ready to check updates';
    let heroReason = '';

    if (errorMsg && !snap) {
        heroLv = 'bad';
        title = 'Update check failed';
    } else if (loading) {
        heroLv = 'cyan';
        title = total > 0 ? `Checking updates (${done}/${total})…` : 'Checking updates…';
    } else if (failed.length > 0) {
        heroLv = 'bad';
        title = `${failedTotal} check${failedTotal === 1 ? '' : 's'} failed`;
    } else if (avail.length > 0) {
        heroLv = 'warn';
        title = onlyReposAvail
            ? `${updateUnits} ${updateUnits === 1 ? 'repository' : 'repositories'} behind`
            : `${updateUnits} update${updateUnits === 1 ? '' : 's'} ready`;
        if (skippedTotal > 0)
            heroReason = `${skippedTotal} ${skippedTotal === 1 ? 'item' : 'items'} skipped`;
    } else if (deferredRunning.length > 0) {
        heroLv = 'warn';
        title = 'Close app to update';
        heroReason = deferredRunning.map(t => t.name).join(', ');
    } else if (skippedTotal > 0) {
        heroLv = 'warn';
        const onlyReposSkipped = skippedTasks.length === 1 && skippedTasks[0].id === 'git-repos';
        if (partialUpdated) {
            const updItem = skippedTasks.find(t => t.status === 'UPDATED');
            const updCnt = Number.isInteger(updItem?.item_count) && updItem.item_count > 0 ? updItem.item_count : 1;
            title = 'Partial completion';
            heroReason = onlyReposSkipped
                ? `${updCnt} updated · ${skippedTotal} ${skippedTotal === 1 ? 'repository' : 'repositories'} skipped`
                : `${skippedTotal} ${skippedTotal === 1 ? 'item' : 'items'} skipped`;
        } else {
            title = 'Check incomplete';
            heroReason = onlyReposSkipped
                ? `${skippedTotal} ${skippedTotal === 1 ? 'repository' : 'repositories'} skipped`
                : `${skippedTotal} ${skippedTotal === 1 ? 'check was' : 'checks were'} skipped`;
        }
    } else if (snap?.reboot_required || deferredReboot.length > 0) {
        heroLv = 'warn';
        title = 'Reboot recommended';
        heroReason = rebootReasons || rebootFallback;
    } else if (nonClean.length > 0) {
        heroLv = 'ok';
        title = 'All up to date';
    }

    const osStr = shortOs(snap?.os_name);
    const kernStr = shortKernel(snap?.kernel_running);
    const subtitle = kernStr ? `${osStr} · Kernel ${kernStr}` : osStr;

    const heroIsRebootOnly = !loading && !errorMsg && failed.length === 0 && avail.length === 0
        && deferredRunning.length === 0 && skippedTotal === 0
        && Boolean(snap?.reboot_required || deferredReboot.length > 0);

    let notice = null;
    if (errorMsg) {
        notice = {
            level: 'bad',
            icon: 'dialog-error-symbolic',
            title: snap ? 'Showing Cached Results' : 'Check Error',
            text: staleInfo ? `${errorMsg} (${staleInfo})` : `${errorMsg}`,
        };
    } else if (staleInfo) {
        notice = {
            level: 'warn',
            icon: 'dialog-warning-symbolic',
            title: 'Showing Cached Results',
            text: `${staleInfo}`,
        };
    } else if ((snap?.reboot_required || deferredReboot.length > 0) && !heroIsRebootOnly) {
        notice = {
            level: 'warn',
            icon: 'system-reboot-symbolic',
            title: 'Reboot Recommended',
            text: rebootReasons || rebootFallback,
        };
    }

    const categories = new Map();
    for (const cat of UPDATE_CATEGORIES) {
        const matched = nonClean.filter(cat.match);
        categories.set(cat.id, summarizeUpdatesCategory(cat, matched, pending.length, loading, snap));
    }

    return {
        heroLv,
        title,
        subtitle,
        heroReason,
        emphasizeUpdateAll: avail.length > 0,
        notice,
        categories,
        counts: {
            checked: nonClean.length,
            available: avail.length,
            updateUnits,
            failed: failedTotal,
            deferredRunning: deferredRunning.length,
            deferredReboot: deferredReboot.length,
            skipped: skippedTotal,
            pending: pending.length,
        },
    };
}

export function computeUpdatesBadgeLevel(snap, errorMsg = null) {
    if (errorMsg && !snap)
        return 'bad';
    if (!snap)
        return 'idle';
    const results = (snap.results || snap.tasks || []).filter(t => !isCleanupLayer(t.layer));
    let lv = 'ok';
    for (const r of results) {
        if (taskFailedCount(r, snap) > 0)
            lv = maxLevel(lv, 'bad');
        else if (
            r.status === 'AVAILABLE'
            || r.status === 'PARTIAL'
            || r.status === 'DEFERRED'
            || taskSkippedCount(r, snap) > 0
        )
            lv = maxLevel(lv, 'warn');
    }
    if ((snap.repos_failed || 0) > 0)
        lv = maxLevel(lv, 'bad');
    if (snap.reboot_required || errorMsg || (snap.repos_skipped || 0) > 0 || (snap.repos_behind || 0) > 0)
        lv = maxLevel(lv, 'warn');
    return lv;
}

// R13-11: Truthful Thermal Guard fan-override notice derived from structured daemon telemetry
// (`guard_fan_floor_pct`, `guard_fans_applied`), with safe fallback for older snapshots.
export function formatGuardFanOverrideNote(pwr) {
    if (!pwr?.thermal_guard_active)
        return null;

    const note = `${pwr.thermal_guard_note ?? ''}`;
    const noteWriteFailed = /fans?\s+write\s+failed/i.test(note);
    let floorPct = 0;
    if (typeof pwr.guard_fan_floor_pct === 'number' && Number.isFinite(pwr.guard_fan_floor_pct)) {
        floorPct = Math.max(0, Math.min(100, Math.round(pwr.guard_fan_floor_pct)));
    } else if (noteWriteFailed) {
        floorPct = 100;
    } else {
        const m = /fan\s+floor\s*(?:>=|≥)?\s*(\d+)\s*%/i.exec(note);
        if (m)
            floorPct = Math.max(0, Math.min(100, Number.parseInt(m[1], 10)));
        else if (/max\s+fans|100%\s*fans|fans?\s*(?:held\s+at\s+)?100%/i.test(note))
            floorPct = 100;
    }

    let fansApplied;
    if (typeof pwr.guard_fans_applied === 'boolean')
        fansApplied = pwr.guard_fans_applied;
    else if (pwr.guard_fans_applied === null)
        fansApplied = null;
    else
        fansApplied = noteWriteFailed ? false : true;

    if (fansApplied === false)
        return 'Max Temp Guard requested fan ramp, but fan write failed.';
    if (floorPct <= 0)
        return null;
    if (floorPct >= 100) {
        return fansApplied === null
            ? 'Max Temp Guard requested 100% fans (unverified).'
            : 'Fans are held at 100% by Max Temp Guard.';
    }
    return fansApplied === null
        ? `Max Temp Guard requested ≥${floorPct}% fan floor (unverified).`
        : `Fan floor set to ≥${floorPct}% by Max Temp Guard.`;
}

// R13-11: Guard card status line — surfaces `faults.gpu_clamp` immediately and suppresses
// reassuring ≥80W / ≥30W floor copy whenever a GPU clamp safety fault is active.
export function formatGuardCardNote(snap, cap) {
    const gpuClampFault = snap?.faults?.gpu_clamp;
    if (gpuClampFault)
        return normalizeTypography(`GPU Clamp Fault: ${gpuClampFault}`);
    const note = snap?.power?.thermal_guard_note;
    if (cap !== null && cap !== undefined)
        return normalizeTypography(note || `Monitoring CPU/GPU ≤ ${cap}°C (safe ≥ 30W floor)`);
    return normalizeTypography(note || 'Select 60°C–80°C for safe cooling (disarms on reboot · ≥30W floor)');
}

// R13-11: Prioritized hardware fault selector (`gpu_clamp` elevated to critical safety priority).
export function selectHardwareFaultNotice(snap) {
    const faults = snap?.faults ?? {};
    if (faults.boot_defaults)
        return {title: 'Recovery Restricted (Boot Defaults Missing)', text: faults.boot_defaults, critical: true};
    if (faults.safe_mode)
        return {title: 'Safe Mode Active (Read-Only)', text: faults.safe_mode, critical: true};
    if (faults.restore)
        return {title: 'Stock Restoration Incomplete', text: faults.restore, critical: true};
    if (faults.gpu_clamp)
        return {title: 'Thermal Guard GPU Clamp Fault', text: faults.gpu_clamp, critical: true};
    if (faults.fan_stall)
        return {title: 'Hardware Fan Warning (0 RPM Detected)', text: faults.fan_stall, critical: false};
    if (faults.thermal_guard)
        return {title: 'Thermal Guard Safety Notice', text: faults.thermal_guard, critical: false};
    if (faults.gpu)
        return {title: 'GPU Control / Telemetry Notice', text: faults.gpu, critical: false};
    if (snap?.persist_error)
        return {title: 'Config Warning', text: snap.persist_error, critical: false};
    return null;
}

// R14-09: Derive immediate or delayed streamed Optimize maintenance/TRIM feedback & error state.
export function deriveOptimizeStreamFeedback(snap, state = {}) {
    const next = {
        lastSig: state.lastSig ?? null,
        sawOptimizeFault: state.sawOptimizeFault ?? null,
        tracking: Boolean(state.tracking),
    };
    if (!snap || typeof snap !== 'object')
        return {feedback: null, nextState: next};
    const optFault = typeof snap.faults?.optimize === 'string' && snap.faults.optimize.trim() ? snap.faults.optimize.trim() : null;
    const isOptDomain = snap.last_action_domain === 'optimize';
    const note = typeof snap.last_action_note === 'string' && snap.last_action_note.trim() ? snap.last_action_note.trim() : null;
    const ts = snap.sys_metrics?.last_optimize_ts_ms ?? '';
    const failed = Boolean(optFault) || (isOptDomain && snap.last_action_ok === false);
    if (failed) {
        const text = optFault || note || 'Optimization maintenance failed.';
        const sig = `err|${optFault || ''}|${note || ''}|${ts}`;
        next.sawOptimizeFault = text;
        next.tracking = false;
        if (sig === next.lastSig) return {feedback: null, nextState: next};
        next.lastSig = sig;
        return {feedback: {text, isErr: true}, nextState: next};
    }
    const clearedFault = Boolean(next.sawOptimizeFault) && isOptDomain && snap.last_action_ok !== false;
    if ((next.tracking || clearedFault || snap.maint_running === true) && isOptDomain && note) {
        const sig = `ok|${note}|${ts}`;
        next.sawOptimizeFault = null;
        next.tracking = snap.maint_running === true
            || (snap.maint_running !== false && /(?:in\s+background|\b(?:started|running)\b|\.\.\.|…)/i.test(note));
        if (sig === next.lastSig) return {feedback: null, nextState: next};
        next.lastSig = sig;
        return {feedback: {text: note, isErr: false}, nextState: next};
    }
    if (next.sawOptimizeFault && !optFault) next.sawOptimizeFault = null;
    return {feedback: null, nextState: next};
}
