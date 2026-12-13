// Standalone GJS unit test suite for AI Fedora Control Center.
// Run with: gjs -m verify/unit/ac-unit.mjs

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

import {
    reduceUpdatesPresentation,
    computeUpdatesBadgeLevel,
    parseRepoBehindCount,
    classifyDeferredTask,
    formatGuardFanOverrideNote,
    formatGuardCardNote,
    selectHardwareFaultNotice,
    deriveOptimizeStreamFeedback,
} from '../../extension/ai-control@danielmapar/model/presentation.js';
import {
    isSuccessfulScanStatus,
    validateCleanupTierPlan,
    hasMalformedCleanupPlans,
    reduceCleanupPresentation,
    formatCleanupDetail,
    describeCleanupTier,
    computeOptimizeUpdaterBadgeLevel,
    summarizePowerLimits,
    computeHardwareBadgeLevel,
} from '../../extension/ai-control@danielmapar/model/cleanup-power.js';
import {
    MIN_FAN_TARGET_RPM,
    FAN_RPM_STEP,
    valueToFraction,
    fractionToValue,
    stepNumericValue,
    clampFanRpm,
    quantizeFanRpm,
    fanRpmCeiling,
    rpmToFraction,
    fractionToTargetRpm,
    createDragController,
} from '../../extension/ai-control@danielmapar/model/drag-controller.js';
import {
    setClass,
    setStyleFlag,
    setText,
    setLabel,
    setVisible,
    setChecked,
    setBtnEnabled,
    setChip,
} from '../../extension/ai-control@danielmapar/model/dom-helpers.js';
import * as ipcMod from '../../extension/ai-control@danielmapar/services/ipc-protocol.js';
import * as installMod from '../../extension/ai-control@danielmapar/services/daemon-install.js';
import {createHardwareClient} from '../../extension/ai-control@danielmapar/services/hardware-client.js';
import {
    BoundedStreamReader,
    createUpdaterStreamClient,
    isFullDashboardReport,
    validateUpdaterReport,
} from '../../extension/ai-control@danielmapar/services/updater-stream.js';

const GIB = 1024 * 1024 * 1024;
const MIB = 1024 * 1024;

let passed = 0;
let failed = 0;

function assert(cond, msg) {
    if (!cond)
        throw new Error(msg);
}

function assertEq(actual, expected, msg) {
    if (actual !== expected)
        throw new Error(`${msg}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
}

const sleepMs = ms => new Promise(r => GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
    r();
    return GLib.SOURCE_REMOVE;
}));

async function runTest(name, fn) {
    try {
        await fn();
        passed++;
        print(`PASS ${name}`);
    } catch (e) {
        failed++;
        printerr(`FAIL ${name}: ${e?.message ?? e}`);
    }
}

function makeTask(id, layer, name, status = 'UP_TO_DATE', extra = {}) {
    return {
        id,
        layer,
        name,
        status,
        before: '-',
        after: '-',
        estimated_reclaim_bytes: 0,
        reclaimed_bytes: 0,
        notes: [],
        error: null,
        ...extra,
    };
}

function makeReport(results, extra = {}) {
    return {
        schema_version: 1,
        timestamp_utc: '2026-12-12T10:00:00Z',
        os_name: 'Fedora Linux 45 (Workstation Edition)',
        kernel_running: '7.3.8-300.fc45.x86_64',
        is_subset_run: false,
        requested_task_ids: results.map(r => r.id),
        pending: [],
        reboot_required: false,
        reboot_reasons: [],
        results,
        ...extra,
    };
}

// =========================================================================
// 1. Presentation Truth Table (AC-UI-1..6, R2-11, R2-12, AC-R2-4)
// =========================================================================
await runTest('Updates truth table: skipped check renders Check incomplete (never All up to date)', () => {
    const rep = makeReport([
        makeTask('dnf', 'system', 'Fedora DNF5', 'UP_TO_DATE'),
        makeTask('fwupd', 'drivers', 'LVFS firmware', 'SKIPPED', {notes: ['Skipped (--no-sudo)']}),
    ]);
    const view = reduceUpdatesPresentation(rep, false, null);
    assertEq(view.title, 'Check incomplete', 'Hero title for skipped check');
    assertEq(view.heroLv, 'warn', 'Hero level for skipped check');
    assertEq(view.categories.get('system').chipText, '1 skipped', 'Category chip for skipped check');
    assertEq(computeUpdatesBadgeLevel(rep), 'warn', 'Badge level must warn on skipped check');
});

await runTest('Updates truth table: deferred running IDE renders Close app to update (never Reboot)', () => {
    const rep = makeReport([
        makeTask('dnf', 'system', 'Fedora DNF5', 'UP_TO_DATE'),
        makeTask('antigravity-ide', 'ai-tools', 'Antigravity Desktop IDE', 'DEFERRED', {
            notes: ['Antigravity IDE is currently running; close app to replace binary'],
        }),
    ]);
    assertEq(classifyDeferredTask(rep.results[1]), 'running_app', 'Deferred IDE classification');
    const view = reduceUpdatesPresentation(rep, false, null);
    assertEq(view.title, 'Close app to update', 'Hero title for deferred running IDE');
    assertEq(view.categories.get('ai').chipText, 'Close app', 'AI chip must say Close app, not Reboot');
    assert(!view.title.toLowerCase().includes('reboot'), 'Must not mention Reboot');
    assert(view.notice === null, 'Must not show Reboot notice');
});

await runTest('Updates truth table: structured item_count & snap.repos_behind drive repo count (AC-R2-4)', () => {
    const repoTask = makeTask('git-repos', 'code', 'Primary Git repositories', 'AVAILABLE', {
        before: '26 repos',
        after: 'pending sync',
        item_count: 3,
        notes: ['no regex count in notes'],
    });
    assertEq(parseRepoBehindCount(repoTask), 3, 'Task item_count takes precedence over regex');
    assertEq(parseRepoBehindCount(repoTask, {repos_behind: 4}), 4, 'Report repos_behind takes precedence');

    const rep = makeReport([
        makeTask('dnf', 'system', 'Fedora DNF5', 'UP_TO_DATE'),
        repoTask,
    ], {repos_total: 26, repos_behind: 3, repos_skipped: 0, repos_failed: 0});
    const view = reduceUpdatesPresentation(rep, false, null);
    assertEq(view.title, '3 repositories behind', 'Hero title reflects structured repos_behind');
    assertEq(view.categories.get('repos').chipText, '3 behind', 'Repo chip count');
    assert(view.categories.get('repos').detail.includes('3 repositories behind'), 'Repo detail wording');
});

await runTest('Updates truth table: 1 updated & 3 skipped repos renders Partial completion / 3 skipped (R2-12)', () => {
    const repoTask = makeTask('git-repos', 'code', 'Primary Git repositories', 'UPDATED', {
        before: '4 repos',
        after: '1 updated',
        item_count: 1,
        skipped_count: 3,
        notes: ['repo-a: updated', 'repo-b: skipped (dirty)', 'repo-c: skipped (dirty)', 'repo-d: skipped (detached)'],
    });
    const rep = makeReport([
        makeTask('dnf', 'system', 'Fedora DNF5', 'UP_TO_DATE'),
        repoTask,
    ], {repos_total: 4, repos_behind: 0, repos_skipped: 3, repos_failed: 0});
    const view = reduceUpdatesPresentation(rep, false, null);
    assertEq(view.title, 'Partial completion', 'Must NOT claim All up to date when 3 repos were skipped');
    assertEq(view.heroLv, 'warn', 'Hero level must be warn');
    assertEq(view.counts.skipped, 3, 'Counts must preserve 3 skipped');
    assert(view.heroReason.includes('1 updated') && view.heroReason.includes('3 repositories skipped'),
        `Hero reason must report partial update + 3 skipped: ${view.heroReason}`);
    assertEq(view.categories.get('repos').chipText, '3 skipped', 'Repo chip shows 3 skipped');
    assertEq(view.categories.get('repos').level, 'warn', 'Repo category level is warn');
    assert(view.categories.get('repos').detail.includes('1 updated') && view.categories.get('repos').detail.includes('3 skipped'),
        `Repo detail: ${view.categories.get('repos').detail}`);
    assertEq(computeUpdatesBadgeLevel(rep), 'warn', 'Badge must warn on partial skipped repos');
});

await runTest('Updates Reboot banner: single banner when 0 updates, dual when updates + reboot', () => {
    const rebOnly = makeReport([makeTask('dnf', 'system', 'Fedora DNF5', 'UP_TO_DATE')], {
        reboot_required: true,
        reboot_reasons: ['Kernel 7.3.9 installed; running 7.3.8'],
    });
    const v1 = reduceUpdatesPresentation(rebOnly, false, null);
    assertEq(v1.title, 'Reboot recommended', 'Single banner hero title');
    assert(v1.heroReason.includes('Kernel 7.3.9'), 'Reason inside hero card');
    assert(v1.notice === null, 'Duplicate amber notice card must be hidden');

    const rebPlusUpd = makeReport([makeTask('dnf', 'system', 'Fedora DNF5', 'AVAILABLE')], {
        reboot_required: true,
        reboot_reasons: ['Kernel 7.3.9 installed'],
    });
    const v2 = reduceUpdatesPresentation(rebPlusUpd, false, null);
    assertEq(v2.title, '1 update ready', 'Hero shows update ready');
    assert(v2.notice !== null && v2.notice.title === 'Reboot Recommended', 'Secondary reboot banner shows alongside updates');
});

await runTest('Updates category expanded list caps at 6 items with moreCount overflow', () => {
    const tasks = [];
    for (let i = 1; i <= 9; i++)
        tasks.push(makeTask(`app-${i}`, 'runtimes', `Tool ${i}`, 'UP_TO_DATE', {before: '1.0', after: '1.0'}));
    const view = reduceUpdatesPresentation(makeReport(tasks), false, null);
    const apps = view.categories.get('apps');
    assertEq(apps.lines.length, 6, 'Max 6 visible lines');
    assertEq(apps.moreCount, 3, 'Overflow count is 3');
});

await runTest('Cleanup truth table: missing / pending / failed / zero-byte AVAILABLE never claim Clean (R2-12)', () => {
    const noSnap = reduceCleanupPresentation(null, false, null);
    assertEq(noSnap.totalText, 'Waiting for check', 'No snapshot text');

    const pendingSnap = makeReport([], {pending: ['clean-safe-caches', 'clean-deep']});
    const pend = reduceCleanupPresentation(pendingSnap, true, null);
    assertEq(pend.totalText, 'Checking…', 'Pending cleanup text');

    const failSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {error: 'Permission denied'}),
    ]);
    const failView = reduceCleanupPresentation(failSnap, false, null);
    assertEq(failView.totalText, 'Scan failed', 'Failed cleanup text');
    assertEq(failView.rows.get('clean-safe-caches').chipText, 'Failed', 'Failed row chip');

    // Astra R2-12 reproduced case: AVAILABLE anonymous volume with 0 estimated bytes
    const zeroByteAvail = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'AVAILABLE', {
            estimated_reclaim_bytes: 0,
            notes: ['1 unused anonymous volume ready to prune'],
        }),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    const zv = reduceCleanupPresentation(zeroByteAvail, false, null);
    assertEq(zv.rows.get('clean-podman').chipText, 'Available', 'Zero-byte AVAILABLE row must show Available, never Clean');
    assertEq(zv.rows.get('clean-podman').chipLevel, 'warn', 'Zero-byte AVAILABLE row must warn');
    assertEq(zv.totalText, 'Cleanup available · size unknown', 'Zero-byte AVAILABLE total must never say Already clean');
    assertEq(zv.totalLevel, 'warn', 'Zero-byte AVAILABLE header level must warn');
});

await runTest('Cleanup confirmations consume backend cleanup_tier_plan & disclose full Safe/Deep/Aggressive scopes (R2-11, AC-R2-4)', () => {
    const snap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {estimated_reclaim_bytes: 420 * MIB}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 180 * MIB}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'AVAILABLE', {estimated_reclaim_bytes: Math.round(6.8 * GIB)}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'AVAILABLE', {estimated_reclaim_bytes: Math.round(18.4 * GIB)}),
    ], {
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-system', 'clean-podman', 'clean-versions', 'clean-safe-caches'],
                estimated_reclaim_bytes: Math.round(7.39 * GIB),
                estimate_complete: true,
                scope_items: [
                    'Trash (files & info)',
                    'Browser, Electron & system caches',
                    'Exited ephemeral Podman containers, dangling images & anonymous volumes',
                    'Superseded tool versions',
                ],
            },
            deep: {
                tier: 'deep',
                task_ids: ['clean-system', 'clean-podman', 'clean-versions', 'clean-safe-caches', 'clean-deep'],
                estimated_reclaim_bytes: Math.round(25.79 * GIB),
                estimate_complete: true,
                scope_items: [
                    'Everything in Safe Clean (Trash, caches, Podman & anonymous volumes, old tool versions)',
                    'Unused CI/aged Podman images & dangling layers',
                    'Stale Workspace builds & merged Git worktrees',
                ],
            },
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-system', 'clean-podman', 'clean-versions', 'clean-safe-caches', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: Math.round(25.79 * GIB),
                estimate_complete: false,
                scope_items: [
                    'Everything in Safe & Deep Clean',
                    'Old kernels (keeps >=2 newest + running)',
                    'Downloads installers >30d (.rpm, .deb, .AppImage, .iso)',
                ],
            },
        },
    });
    const byId = new Map(snap.results.map(r => [r.id, r]));

    const safe = describeCleanupTier('safe', byId, snap);
    assert(safe.fromBackend === true, 'Safe tier must use backend cleanup_tier_plan');
    assert(safe.summary.includes('Trash') && safe.summary.includes('anonymous volumes') && /aged core dumps \(≥7d\)/i.test(safe.summary)
        && safe.summary.includes('/var/tmp scratch (>7d)') && safe.summary.includes('merged temp worktrees')
        && safe.summary.includes('unused Flatpaks') && safe.summary.includes('Stopped/created ephemeral Podman containers'),
        `R10-06: Safe summary must disclose Trash, /var/tmp, merged temp worktrees, unused Flatpaks, stopped/created containers, anonymous volumes & aged core dumps: ${safe.summary}`);

    const deep = describeCleanupTier('deep', byId, snap);
    assert(deep.fromBackend === true && deep.taskIds.length === 5, 'Deep tier uses backend 5-task plan');
    assert(deep.summary.includes('25.8 GiB') && deep.summary.includes('Trash') && deep.summary.includes('Podman')
        && deep.summary.includes('dangling layers') && deep.summary.includes('unused Flatpaks')
        && deep.summary.includes('systemd journal ≤500M/14d') && deep.summary.includes('home/build scratch')
        && deep.summary.includes('stopped/created ephemeral containers') && !deep.summary.includes('builder cache'),
        `R11-06: Deep summary must disclose full Safe Clean scope + journal + home/build scratch + dangling layers: ${deep.summary}`);

    const aggr = describeCleanupTier('aggressive', byId, snap);
    assert(aggr.fromBackend === true && aggr.taskIds.length === 6, 'Aggressive tier uses backend 6-task plan');
    assertEq(aggr.estimateComplete, false, 'Aggressive tier after Deep scan must mark estimateComplete=false');
    assert(aggr.unscannedCategories.length > 0, 'Aggressive tier must list unscannedCategories');
    assert(aggr.summary.includes('At least ~25.8 GiB') && aggr.summary.includes('unscanned')
        && aggr.summary.includes('All unused Podman images (any age)')
        && !/Podman images[^;]*>30d/i.test(aggr.summary)
        && aggr.summary.includes('Downloads installers (>30d)')
        && aggr.summary.includes('Old Linux kernels (keeps 2 newest incl. active + rescue)')
        && aggr.summary.includes('systemd journal ≤500M/14d')
        && aggr.summary.includes('home/build scratch')
        && aggr.summary.includes('stopped/created ephemeral containers & anonymous volumes')
        && aggr.summary.includes('old tool versions')
        && aggr.summary.includes('merged Git worktrees'),
        `R10-06/R11-06: Aggressive summary must explicitly disclose cumulative Safe+Deep categories, all unused Podman images (any age), Downloads (>30d) & exact kernel retention rule: ${aggr.summary}`);

    // R4-07: Failed cleanup scan (clean-podman FAILED) MUST mark estimateComplete=false even if backend plan says complete,
    // AND legacy cached Deep/Aggressive plans omitting core dumps MUST still disclose aged system core dumps (>=7d)!
    const failedPodmanSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {estimated_reclaim_bytes: 420 * MIB}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 180 * MIB}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'FAILED', {estimated_reclaim_bytes: 0, error: 'podman socket timeout'}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'AVAILABLE', {estimated_reclaim_bytes: Math.round(18.4 * GIB)}),
    ], {
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: ['clean-system', 'clean-podman', 'clean-versions', 'clean-safe-caches', 'clean-deep'],
                estimated_reclaim_bytes: Math.round(19.0 * GIB),
                estimate_complete: true,
                scope_items: ['Trash & caches', 'Podman images', 'Dev builds & worktrees'],
            },
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-system', 'clean-podman', 'clean-versions', 'clean-safe-caches', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: Math.round(19.0 * GIB),
                estimate_complete: false,
                scope_items: ['Deep Clean', 'Downloads >30d', 'Old kernels'],
            },
        },
    });
    const failedView = reduceCleanupPresentation(failedPodmanSnap, false, null);
    assertEq(failedView.tiers.deep.estimateComplete, false, 'R4-07: FAILED clean-podman must force deep estimateComplete=false');
    assert(failedView.tiers.deep.unscannedCategories.some(s => /Containers & images.*scan failed/i.test(s)),
        `R4-07: must list failed Podman scan in unscannedCategories: ${JSON.stringify(failedView.tiers.deep.unscannedCategories)}`);
    assert(failedView.tiers.deep.summary.startsWith('At least ~') && failedView.tiers.deep.summary.includes('unscanned/failed'),
        `R4-07: failed scan summary must not claim complete total: ${failedView.tiers.deep.summary}`);
    assert(/core\s*dump.*≥7d/i.test(failedView.tiers.deep.summary),
        `R4-07: legacy cached Deep plan must still disclose aged core dumps: ${failedView.tiers.deep.summary}`);
    assert(/core\s*dump.*≥7d/i.test(failedView.tiers.aggressive.summary),
        `R4-07: legacy cached Aggressive plan must still disclose aged core dumps: ${failedView.tiers.aggressive.summary}`);

    // R5-08 Contradiction 1: Deferred Podman with otherwise clean rows NEVER displays 'Already clean'
    assertEq(isSuccessfulScanStatus('DEFERRED'), false, 'DEFERRED is not a successful scan status');
    assertEq(isSuccessfulScanStatus('FAILED'), false, 'FAILED is not a successful scan status');
    assertEq(isSuccessfulScanStatus('SKIPPED'), false, 'SKIPPED is not a successful scan status');
    const deferredPodmanSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'DEFERRED', {
            estimated_reclaim_bytes: GIB, // R5-08 Contradiction 2: stale 1 GiB on deferred task MUST be excluded!
            notes: ['Deferred while container runtime is busy'],
        }),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    const defCleanView = reduceCleanupPresentation(deferredPodmanSnap, false, null);
    assertEq(defCleanView.rows.get('clean-podman').chipText, 'Deferred', 'R5-08: Deferred row chip');
    assertEq(defCleanView.rows.get('clean-podman').estimatedBytes, 0, 'R5-08: Deferred row excludes stale 1 GiB');
    assertEq(defCleanView.totalEst, 0, 'R5-08: Aggregate total excludes stale 1 GiB from DEFERRED task');
    assertEq(defCleanView.totalText, 'Scan deferred', 'R5-08: Deferred scan NEVER claims Already clean');
    assertEq(defCleanView.totalLevel, 'warn', 'R5-08: Deferred scan level is warn');
    assertEq(defCleanView.tiers.safe.estimatedBytes, 0, 'R5-08: Safe fallback confirmation excludes stale DEFERRED bytes');
    assertEq(defCleanView.tiers.safe.estimateComplete, false, 'R5-08: Deferred task forces estimateComplete=false');

    // R5-08 Contradiction 2b: FAILED scan with stale 1 GiB NEVER leaks into row, total, or confirmation estimate!
    const failedStaleBytesSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'FAILED', {estimated_reclaim_bytes: GIB, error: 'podman died'}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    const fsbView = reduceCleanupPresentation(failedStaleBytesSnap, false, null);
    assertEq(fsbView.totalEst, 0, 'R5-08: FAILED stale 1 GiB excluded from totalEst');
    assertEq(fsbView.totalText, 'Scan failed', 'R5-08: Headline shows Scan failed without 1.00 GiB');
    assertEq(fsbView.tiers.deep.estimatedBytes, 0, 'R5-08: Deep confirmation excludes stale FAILED bytes');

    // R5-08 Contradiction 3: Cached plan missing canonical tier task + generic 'core dumps' without >=7d age qualifier
    const partialCachedPlanSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 100 * MIB}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ], {
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: ['clean-safe-caches', 'clean-system'], // Omitted clean-podman, clean-versions, clean-deep!
                estimated_reclaim_bytes: 100 * MIB,
                estimate_complete: true,
                scope_items: ['Trash & system core dumps', 'Dev builds'], // Generic 'core dumps' WITHOUT >=7d age qualifier!
            },
        },
    });
    const pcpView = reduceCleanupPresentation(partialCachedPlanSnap, false, null);
    assertEq(pcpView.tiers.deep.estimateComplete, false, 'R5-08: Cached plan omitting canonical required tasks MUST set estimateComplete=false');
    assert(pcpView.tiers.deep.unscannedCategories.some(s => /omitted from plan/i.test(s)),
        `R5-08: Missing canonical plan tasks must appear in unscannedCategories: ${JSON.stringify(pcpView.tiers.deep.unscannedCategories)}`);
    assert(pcpView.tiers.deep.scopeItems.some(s => /aged core dumps.*≥7d/i.test(s)) && pcpView.tiers.deep.scopeItems.some(s => /Podman/i.test(s)),
        `R5-08/R8-06: Invalid partial plan MUST fall back to canonical destructive scope including aged core dumps >=7d & Podman: ${JSON.stringify(pcpView.tiers.deep.scopeItems)}`);

    // R6-07: Safe Podman = 1 GiB, Deep Podman = 10 GiB, clean-versions = FAILED -> Safe Clean preserves 1.00 GiB (NEVER 10.0 GiB)!
    const safeVsDeepSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'AVAILABLE', {estimated_reclaim_bytes: 10 * GIB}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'FAILED', {estimated_reclaim_bytes: 0, error: 'versions scan failed'}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ], {
        cleanup_tier: 'deep',
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: GIB,
                estimate_complete: false,
                unscanned_categories: ['Old tool versions (scan failed)'],
                scope_items: ['Trash (files & info)', 'System caches & aged core dumps (≥7d)', 'Podman safe layers', 'Old tool versions'],
            },
        },
    });
    const svdView = reduceCleanupPresentation(safeVsDeepSnap, false, null);
    assertEq(svdView.tiers.safe.estimatedBytes, GIB, 'R6-07: Safe Clean must preserve backend tier-specific 1 GiB estimate');
    assertEq(svdView.tiers.safe.estimateComplete, false, 'R6-07: Safe Clean remains incomplete while clean-versions failed');
    assert(svdView.tiers.safe.summary.startsWith('At least ~1.00 GiB') && !svdView.tiers.safe.summary.includes('10.0 GiB'),
        `R6-07: Safe Clean must show At least ~1.00 GiB and NEVER Deep 10.0 GiB: ${svdView.tiers.safe.summary}`);

    // R6-07b: Legacy Deep snapshot WITHOUT cleanup_tier_plan must NOT sum Deep clean-podman 10 GiB into Safe Clean!
    const noPlanDeepSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'AVAILABLE', {estimated_reclaim_bytes: 10 * GIB}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ], {cleanup_tier: 'deep'});
    const npdView = reduceCleanupPresentation(noPlanDeepSnap, false, null);
    assertEq(npdView.tiers.safe.estimatedBytes, 0, 'R6-07: Without safe plan, Safe Clean excludes Deep 10 GiB Podman');
    assertEq(npdView.tiers.safe.estimateComplete, false, 'R6-07: Missing safe-tier Podman breakdown marks Safe incomplete');
    assert(npdView.tiers.safe.unscannedCategories.some(s => /safe-tier estimate unavailable/i.test(s)),
        `R6-07: Must explain missing safe-tier Podman estimate: ${JSON.stringify(npdView.tiers.safe.unscannedCategories)}`);

    // R6-07 & Neon R6-01: computeOptimizeUpdaterBadgeLevel uses isSuccessfulScanStatus & warns on DEFERRED/SKIPPED/missing rows!
    assertEq(computeOptimizeUpdaterBadgeLevel(null), 'idle', 'Optimize badge idle on null snapshot');
    const cleanAll5 = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    assertEq(computeOptimizeUpdaterBadgeLevel(cleanAll5), 'ok', 'All 5 clean rows ok -> ok badge');
    assertEq(computeOptimizeUpdaterBadgeLevel(failedStaleBytesSnap), 'bad', 'R6-07: FAILED cleanup -> bad badge');
    assertEq(computeOptimizeUpdaterBadgeLevel(deferredPodmanSnap), 'warn', 'R6-07: DEFERRED cleanup with stale bytes -> warn badge');
    const deferredZero = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE'),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE'),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'DEFERRED'),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE'),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE'),
    ]);
    assertEq(computeOptimizeUpdaterBadgeLevel(deferredZero), 'warn', 'R6-07: DEFERRED 0-byte cleanup -> warn badge (never ok)');

    // R6-08 Bug 1: Malformed present plan (task_ids: []) MUST NOT fall through to result rows claiming estimateComplete=true!
    const malformedPlanSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            deep: {tier: 'deep', task_ids: [], estimated_reclaim_bytes: 0, estimate_complete: true, scope_items: []},
        },
    });
    const mpView = reduceCleanupPresentation(malformedPlanSnap, false, null);
    assertEq(mpView.tiers.deep.estimateComplete, false, 'R6-08: Present plan with task_ids: [] MUST force estimateComplete=false');
    assert(mpView.tiers.deep.unscannedCategories.some(s => /plan metadata/i.test(s)),
        `R6-08: Malformed plan must report incomplete metadata: ${JSON.stringify(mpView.tiers.deep.unscannedCategories)}`);
    // Absent legacy plan still computes completeness from actual result rows
    const legacyCleanView = reduceCleanupPresentation(cleanAll5, false, null);
    assertEq(legacyCleanView.tiers.deep.estimateComplete, true, 'R6-08: Absent legacy plan with all 5 rows ok remains complete');

    // R6-08 Bug 2: Missing canonical row (clean-podman omitted) alongside 0-byte others NEVER displays Already clean!
    const missingPodmanSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    const missPodView = reduceCleanupPresentation(missingPodmanSnap, false, null);
    assertEq(missPodView.counts.missingCount, 1, 'R6-08: missingCount tracks omitted canonical row');
    assertEq(missPodView.totalText, 'Scan incomplete', 'R6-08: Missing clean-podman row MUST NEVER say Already clean');
    assertEq(missPodView.totalLevel, 'warn', 'R6-08: Missing clean-podman row warns');
    assertEq(computeOptimizeUpdaterBadgeLevel(missingPodmanSnap), 'warn', 'R6-07/R6-08: Missing canonical row warns in Optimize badge');

    // R9-08: Canonical destructive categories are ALWAYS unconditionally disclosed for the selected tier;
    // backend scope_items are strictly supplementary and can NEVER suppress any destructive category!
    for (const misleadingProse of [
        'System core dumps older than 17 days',
        'System core dumps <7d',
        'Aged core dumps up to 7 days',
        'Journal (≥7d), system core dumps',
        'Only browser cache',
    ]) {
        const s = makeReport(cleanAll5.results, {
            cleanup_tier_plan: {
                deep: {
                    tier: 'deep',
                    task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
                    estimated_reclaim_bytes: 0,
                    estimate_complete: true,
                    scope_items: [misleadingProse],
                },
            },
        });
        const v = describeCleanupTier('deep', new Map(s.results.map(r => [r.id, r])), s);
        assert(/aged core dumps\s*≥7d/i.test(v.summary)
            && v.summary.includes('systemd journal ≤500M/14d')
            && v.summary.includes('TRIM')
            && v.summary.includes('Unused CI/aged tagged Podman images & dangling layers')
            && v.summary.includes('Stale dev builds, home/build scratch, merged workspace Git worktrees & conditional root Btrfs balance')
            && !v.summary.includes('builder cache'),
            `R9-08/R9-09/R10-06/R11-06/R12-09: '${misleadingProse}' must NEVER suppress canonical Deep categories: ${v.summary}`);
    }

    // R9-08 & R10-06 Bypass 1: Aggressive plan with scope_items: ["Only untagged images and core dumps (≥7d)"]
    // MUST still disclose ALL canonical Aggressive destructive categories ('All unused Podman images (any age)',
    // 'Downloads installers (>30d)', 'Old Linux kernels', 'Hidden migration scratch dirs', AND 'aged core dumps ≥7d')!
    const untaggedAggrSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: 0,
                estimate_complete: false,
                scope_items: ['Only untagged images and core dumps (≥7d)'],
            },
        },
    });
    const uaView = describeCleanupTier('aggressive', new Map(untaggedAggrSnap.results.map(r => [r.id, r])), untaggedAggrSnap);
    assert(uaView.summary.includes('All unused Podman images (any age)') && !/Podman images[^;]*>30d/i.test(uaView.summary),
        `R10-06 Bypass 1: Must explicitly disclose All unused Podman images (any age) with NO >30d attached: ${uaView.summary}`);
    assert(uaView.summary.includes('Downloads installers (>30d)') && uaView.summary.includes('Old Linux kernels')
        && uaView.summary.includes('Hidden migration scratch dirs') && /aged core dumps\s*≥7d/i.test(uaView.summary)
        && uaView.summary.includes('TRIM') && uaView.summary.includes('conditional root Btrfs balance'),
        `R10-06/R12-09 Bypass 1: Must explicitly disclose Downloads (>30d), old kernels, migration scratch, TRIM, Btrfs balance & aged core dumps: ${uaView.summary}`);
    assert(!uaView.summary.includes('Only untagged images'),
        `R9-08 Bypass 1: Must not echo contradictory 'Only untagged images' prose: ${uaView.summary}`);

    // R9-08 & R10-06 Bypass 2: Safe plan with scope_items: ["Journal logs (≥7d)"]
    // MUST still disclose ALL canonical Safe categories (aged /var/tmp, merged temp worktrees, unused Flatpaks,
    // stopped/created ephemeral Podman containers, aged core dumps ≥7d, Trash, anonymous volumes, superseded tool versions)!
    const journalOnlySafeSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: ['Journal logs (≥7d)'],
            },
        },
    });
    const josView = describeCleanupTier('safe', new Map(journalOnlySafeSnap.results.map(r => [r.id, r])), journalOnlySafeSnap);
    assert(josView.summary.includes('aged core dumps (≥7d)')
        && josView.summary.includes('Trash (files & info)')
        && josView.summary.includes('Aged /var/tmp scratch (>7d) & merged temp worktrees')
        && josView.summary.includes('unused Flatpaks & TRIM')
        && josView.summary.includes('Stopped/created ephemeral Podman containers')
        && josView.summary.includes('anonymous volumes')
        && josView.summary.includes('Superseded tool versions'),
        `R10-06/R12-09 Bypass 2: Journal logs (≥7d) must NEVER suppress canonical Safe categories incl. TRIM: ${josView.summary}`);

    // R10-06 Multi-category backend scope string containing a novel category alongside an overlapping keyword
    // (e.g., "DNF5 caches & orphaned OCI bundles") MUST preserve the novel category without silently dropping it!
    const suppSafeSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: [
                    'Trash (files & info)',
                    'DNF5 caches & orphaned OCI bundles',
                    'Custom stale telemetry archives',
                ],
            },
        },
    });
    const suppView = describeCleanupTier('safe', new Map(suppSafeSnap.results.map(r => [r.id, r])), suppSafeSnap);
    assert(suppView.summary.includes('aged core dumps (≥7d)')
        && suppView.summary.includes('orphaned OCI bundles')
        && suppView.summary.includes('Custom stale telemetry archives'),
        `R10-06: Multi-category backend item must preserve uncovered 'orphaned OCI bundles' & supplementary detail: ${suppView.summary}`);

    // R11-09: Split multi-clause strings BEFORE suppressing "Everything in Safe Clean", AND preserve >4 supplementary items!
    const multiSuppDeepSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: [
                    'Everything in Safe Clean & orphaned OCI bundles',
                    'Unused Snap revisions; Stale Nix store generations; Old Android AVDs',
                    'Legacy Wine prefixes & Stale Flatpak beta runtimes',
                ],
            },
        },
    });
    const msdView = describeCleanupTier('deep', new Map(multiSuppDeepSnap.results.map(r => [r.id, r])), multiSuppDeepSnap);
    for (const extra of [
        'orphaned OCI bundles',
        'Unused Snap revisions',
        'Stale Nix store generations',
        'Old Android AVDs',
        'Legacy Wine prefixes',
        'Stale Flatpak beta runtimes',
    ]) {
        assert(msdView.summary.includes(extra), `R11-09: Must preserve supplementary '${extra}' without premature cap or umbrella drop: ${msdView.summary}`);
    }

    // R12-09: Umbrella parenthetical containing a novel uncovered category ("Everything in Safe Clean (Trash, orphaned OCI bundles)")
    // MUST preserve "orphaned OCI bundles" while deduplicating already-covered "Trash"!
    const parenUmbSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: [
                    'Everything in Safe Clean (Trash, orphaned OCI bundles)',
                ],
            },
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: 0,
                estimate_complete: false,
                scope_items: [
                    'Everything in Safe & Deep Clean (Trash, custom buildx cache)',
                ],
            },
        },
    });
    const parenDeep = describeCleanupTier('deep', new Map(parenUmbSnap.results.map(r => [r.id, r])), parenUmbSnap);
    assert(parenDeep.scopeItems.includes('orphaned OCI bundles') && !parenDeep.scopeItems.includes('Trash'),
        `R12-09: Must preserve novel 'orphaned OCI bundles' inside umbrella parens without duplicating 'Trash': ${JSON.stringify(parenDeep.scopeItems)}`);
    const parenAggr = describeCleanupTier('aggressive', new Map(parenUmbSnap.results.map(r => [r.id, r])), parenUmbSnap);
    assert(parenAggr.scopeItems.includes('custom buildx cache') && !parenAggr.scopeItems.includes('Trash'),
        `R12-09: Must preserve novel 'custom buildx cache' inside Safe & Deep umbrella parens: ${JSON.stringify(parenAggr.scopeItems)}`);

    // R11-06/R11-09/R12-09: Live Round 13 Rust build_cleanup_tier_plan strings (incl. TRIM & conditional root Btrfs balance)
    // produce zero duplicate clauses and complete disclosures across all 3 tiers.
    const rustProdSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: [
                    'Trash (files & info)',
                    'Browser, Electron & app caches',
                    'Aged /var/tmp scratch (>7d) & merged temp worktrees',
                    'System DNF5 caches, systemd journal (<=500M/14d), aged system core dumps (>=7d), unused Flatpaks & TRIM',
                    'Stopped/created ephemeral Podman containers, dangling layers & unused anonymous volumes',
                    'Superseded Claude, AWS CLI & uv Python versions',
                ],
            },
            deep: {
                tier: 'deep',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: [
                    'Everything in Safe Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp scratch & merged temp worktrees, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions)',
                    'Unused CI/aged tagged Podman images & dangling layers',
                    'Verified clean+merged ephemeral Git worktrees',
                    'Stale Workspace Rust target/, Cargo/Gradle caches, home/build scratch & conditional root Btrfs balance',
                ],
            },
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: 0,
                estimate_complete: false,
                scope_items: [
                    'Everything in Safe & Deep Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp & home/build scratch, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions, dev builds, merged Git worktrees & conditional root Btrfs balance)',
                    'All unused Podman images (any age; podman image prune -af; protected container images kept)',
                    'Downloads installers older than 30 days (.rpm, .deb, .AppImage, .iso)',
                    'Old Linux kernels (keeps 2 newest incl. active + rescue)',
                    'Hidden lab-rust-migration scratch dirs (evidence preserved)',
                ],
            },
        },
    });
    const rProdById = new Map(rustProdSnap.results.map(r => [r.id, r]));
    assertEq(describeCleanupTier('safe', rProdById, rustProdSnap).scopeItems.length, 6, 'R12-09: Rust Safe plan produces 0 duplicate clauses');
    assertEq(describeCleanupTier('deep', rProdById, rustProdSnap).scopeItems.length, 3, 'R12-09: Rust Deep plan produces 0 duplicate clauses');
    assertEq(describeCleanupTier('aggressive', rProdById, rustProdSnap).scopeItems.length, 5, 'R12-09: Rust Aggressive plan produces 0 duplicate clauses');

    // R15-13: Known estimated bytes (1 GiB) + unknown_size_items > 0 MUST render 'At least ~1.00 GiB (+ 1 unknown-size item)'
    // and NEVER emit 'Frees ~1.00 GiB total' as a complete total!
    const unkSizeSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: 1024 * 1024 * 1024,
                unknown_size_items: 1,
                estimate_complete: true,
                unscanned_categories: [],
                scope_items: rustProdSnap.cleanup_tier_plan.safe.scope_items,
            },
            aggressive: {
                tier: 'aggressive',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep', 'clean-aggressive'],
                estimated_reclaim_bytes: 2 * 1024 * 1024 * 1024,
                unknown_size_items: 2,
                estimate_complete: false,
                unscanned_categories: ['Downloads installers (>30d)', 'Superseded kernels (keeps 2 newest incl. active + rescue)', 'Migration scratch'],
                scope_items: rustProdSnap.cleanup_tier_plan.aggressive.scope_items,
            },
        },
    });
    const unkSafe = describeCleanupTier('safe', new Map(unkSizeSnap.results.map(r => [r.id, r])), unkSizeSnap);
    assert(unkSafe.summary.includes('At least ~1.00 GiB (+ 1 unknown-size item)') && !unkSafe.summary.includes('Frees ~1.00 GiB total'),
        `R15-13: 1 GiB + 1 unknown-size item must render lower-bound 'At least ~1.00 GiB (+ 1 unknown-size item)', got: ${unkSafe.summary}`);
    assertEq(unkSafe.unknownSizeItems, 1, 'R15-13: unknownSizeItems exposed on tier summary');
    const unkAggr = describeCleanupTier('aggressive', new Map(unkSizeSnap.results.map(r => [r.id, r])), unkSizeSnap);
    assert(unkAggr.summary.includes('At least ~2.00 GiB') && unkAggr.summary.includes('2 unknown-size items')
        && unkAggr.summary.includes('Downloads installers (>30d)'),
        `R15-13: Aggressive plan appends both unscanned categories and unknown-size items: ${unkAggr.summary}`);

    // R8-06 Case 2: Invalid task_ids: [] plan with scope_items: ["Only browser cache"] MUST discard invalid scope_items
    // and fall back to canonical destructive categories (Trash, Podman, Dev builds & worktrees, aged core dumps >=7d)!
    const invalidScopeSnap = makeReport(cleanAll5.results, {
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: [],
                estimated_reclaim_bytes: 0,
                estimate_complete: true,
                scope_items: ['Only browser cache'],
            },
        },
    });
    const invScopeView = reduceCleanupPresentation(invalidScopeSnap, false, null);
    assertEq(invScopeView.tiers.deep.fromBackend, false, 'R8-06 Case 2: Invalid task_ids: [] plan rejected');
    assertEq(invScopeView.tiers.deep.estimateComplete, false, 'R8-06 Case 2: estimateComplete=false');
    assert(!invScopeView.tiers.deep.summary.includes('Only browser cache'),
        `R8-06 Case 2: Must discard invalid plan scope_items: ${invScopeView.tiers.deep.summary}`);
    assert(invScopeView.tiers.deep.summary.includes('Trash') && invScopeView.tiers.deep.summary.includes('Podman')
        && invScopeView.tiers.deep.summary.includes('worktrees') && invScopeView.tiers.deep.summary.includes('≥7d'),
        `R8-06 Case 2: Must fall back to canonical destructive Deep categories: ${invScopeView.tiers.deep.summary}`);

    // R8-06 Case 3: Valid Deep plan with estimate_complete: false + 5 successful 0-byte rows ->
    // headline MUST render 'Scan incomplete' (warn) AND badge MUST render 'warn' (NEVER 'Already clean' / 'ok')!
    const validIncompleteDeepSnap = makeReport(cleanAll5.results, {
        cleanup_tier: 'deep',
        cleanup_tier_plan: {
            deep: {
                tier: 'deep',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
                estimated_reclaim_bytes: 0,
                estimate_complete: false,
                unscanned_categories: ['Podman dangling layers (partial)'],
                scope_items: ['Everything in Safe Clean (Trash, caches, aged core dumps ≥7d, Podman)', 'Dev builds & worktrees'],
            },
        },
    });
    const vidView = reduceCleanupPresentation(validIncompleteDeepSnap, false, null);
    assertEq(vidView.tiers.deep.estimateComplete, false, 'R8-06 Case 3: Deep confirmation reports incomplete');
    assertEq(vidView.totalText, 'Scan incomplete', 'R8-06 Case 3: Headline MUST say Scan incomplete, NEVER Already clean');
    assertEq(vidView.totalLevel, 'warn', 'R8-06 Case 3: Headline severity MUST be warn');
    assertEq(computeOptimizeUpdaterBadgeLevel(validIncompleteDeepSnap), 'warn', 'R8-06 Case 3: Badge MUST be warn, NEVER ok');

    // R7-06: Backend Safe estimate = 1 GiB, Deep Podman = 10 GiB, FAILED clean-versions with stale 2 GiB ->
    // MUST preserve validated backend Safe estimate (At least ~1.00 GiB) WITHOUT double-subtracting to 0 B!
    const r706Snap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'AVAILABLE', {estimated_reclaim_bytes: 10 * GIB}),
        makeTask('clean-versions', 'cleanup-safe', 'Vers', 'FAILED', {estimated_reclaim_bytes: 2 * GIB, error: 'versions scan failed'}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ], {
        cleanup_tier: 'deep',
        cleanup_tier_plan: {
            safe: {
                tier: 'safe',
                task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
                estimated_reclaim_bytes: GIB,
                estimate_complete: false,
                unscanned_categories: ['Old tool versions (scan failed)'],
                scope_items: ['Trash (files & info)', 'System caches & aged core dumps (≥7d)', 'Podman safe layers', 'Old tool versions'],
            },
        },
    });
    const r706View = reduceCleanupPresentation(r706Snap, false, null);
    assertEq(r706View.tiers.safe.estimatedBytes, GIB, 'R7-06: Validated backend Safe 1 GiB must NOT be double-subtracted by stale 2 GiB failed row');
    assertEq(r706View.tiers.safe.estimateComplete, false, 'R7-06: Failed clean-versions keeps estimateComplete=false');
    assert(r706View.tiers.safe.summary.startsWith('At least ~1.00 GiB') && !r706View.tiers.safe.summary.includes('10.0 GiB'),
        `R7-06: Expected At least ~1.00 GiB (never 0 B or 10.0 GiB): ${r706View.tiers.safe.summary}`);

    // R7-07: Strict plan schema validation (tier identity, exact unique task_ids, strict types) + shared headline & badge!
    const deepInSafeSlot1 = {
        tier: 'deep',
        task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
        estimated_reclaim_bytes: 0,
        estimate_complete: true,
        scope_items: ['Deep items'],
    };
    const deepInSafeSlot2 = {...deepInSafeSlot1, tier: 'safe'}; // extra 'clean-deep' in safe!
    const boolEstPlan = {
        tier: 'deep',
        task_ids: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
        estimated_reclaim_bytes: true,
        estimate_complete: true,
        scope_items: ['Aged system core dumps (≥7d)'],
    };
    const stringCompletePlan = {...boolEstPlan, estimated_reclaim_bytes: 0, estimate_complete: 'false'};
    const nullScopePlan = {...boolEstPlan, estimated_reclaim_bytes: 0, scope_items: [null]};

    assertEq(validateCleanupTierPlan('safe', deepInSafeSlot1).ok, false, 'R7-07: Deep tier in safe slot rejected');
    assertEq(validateCleanupTierPlan('safe', deepInSafeSlot2).ok, false, 'R7-07: Extra clean-deep in safe task_ids rejected');
    assertEq(validateCleanupTierPlan('deep', boolEstPlan).ok, false, 'R7-07: Boolean estimated_reclaim_bytes: true rejected');
    assertEq(validateCleanupTierPlan('deep', stringCompletePlan).ok, false, 'R7-07: String estimate_complete: "false" rejected');
    assertEq(validateCleanupTierPlan('deep', nullScopePlan).ok, false, 'R7-07: Non-string scope_items: [null] rejected');

    for (const [label, plans] of [
        ['deep-in-safe', {safe: deepInSafeSlot1}],
        ['extra-task-in-safe', {safe: deepInSafeSlot2}],
        ['bool-est', {deep: boolEstPlan}],
        ['string-complete', {deep: stringCompletePlan}],
        ['null-scope', {deep: nullScopePlan}],
        ['empty-task-ids', {deep: {tier: 'deep', task_ids: [], estimated_reclaim_bytes: 0, estimate_complete: true, scope_items: []}}],
    ]) {
        const badSnap = makeReport(cleanAll5.results, {cleanup_tier_plan: plans});
        assertEq(hasMalformedCleanupPlans(badSnap), true, `R7-07 (${label}): hasMalformedCleanupPlans must be true`);
        const badView = reduceCleanupPresentation(badSnap, false, null);
        assertEq(badView.totalText, 'Scan incomplete', `R7-07 (${label}): Malformed plan with 0-byte rows MUST NOT say Already clean`);
        assertEq(badView.totalLevel, 'warn', `R7-07 (${label}): Malformed plan headline level must warn`);
        assertEq(computeOptimizeUpdaterBadgeLevel(badSnap), 'warn', `R7-07 (${label}): Malformed plan badge MUST warn (never ok)`);
        const targetTier = plans.safe ? 'safe' : 'deep';
        assertEq(badView.tiers[targetTier].estimateComplete, false, `R7-07 (${label}): Confirmation estimateComplete must be false`);
        assertEq(badView.tiers[targetTier].fromBackend, false, `R7-07 (${label}): Malformed plan must not be trusted as fromBackend`);
    }
});

await runTest('Cleanup detail strips redundant byte sizes & normalizes <=/>= typography', () => {
    const d1 = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        notes: ['Chrome, Electron & Mesa shader caches: 420 MiB'],
    }));
    assertEq(d1.shortText, 'Chrome, Electron & Mesa shader caches', 'Stripped trailing 420 MiB');

    const d2 = formatCleanupDetail(makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {
        notes: ['[dry-run] /var/cache/libdnf5: 180 MiB · journal <=500M'],
    }));
    assertEq(d2.shortText, '/var/cache/libdnf5 · journal ≤500M', 'Stripped mid byte size & normalized <=');
});

await runTest('Cleanup presentation never shows "already clean" on deferred/partial/failed/skipped & surfaces defer_reason (R17-10)', () => {
    // 1. Exact Astra R17-10 reproduction: DEFERRED safe caches carrying misleading "Safe caches already clean" note + defer_reason
    const deferredSafe = makeTask('clean-safe-caches', 'cleanup-safe', 'Browser & App Caches', 'DEFERRED', {
        defer_reason: 'Unreadable cache directory (~/.cache/foo): permission denied',
        notes: ['[dry-run] Safe caches already clean'],
        estimated_reclaim_bytes: 0,
    });
    const defDet = formatCleanupDetail(deferredSafe);
    assert(defDet.shortText.includes('Unreadable cache directory') && !/already\s+clean/i.test(defDet.shortText) && !/already\s+clean/i.test(defDet.fullText),
        `R17-10: DEFERRED task must surface defer_reason and NEVER show 'already clean': ${JSON.stringify(defDet)}`);

    // 2. DEFERRED without defer_reason and only "Safe caches already clean" note -> honest deferred fallback
    const defNoReason = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'deferred', {
        notes: ['Safe caches already clean'],
    }));
    assert(!/already\s+clean/i.test(defNoReason.shortText) && /deferred/i.test(defNoReason.shortText),
        `R17-10: DEFERRED without defer_reason must use honest deferred fallback, never 'already clean': ${defNoReason.shortText}`);

    // 3. PARTIAL / FAILED / SKIPPED with contradictory "already clean" notes -> NEVER show "already clean"
    for (const [st, expectedChip] of [['PARTIAL', 'Partial'], ['FAILED', 'Failed'], ['SKIPPED', 'Skipped'], ['DEFERRED', 'Deferred']]) {
        const snap = makeReport([
            makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', st, {
                defer_reason: st === 'DEFERRED' || st === 'PARTIAL' ? 'Cache dir unreadable (EACCES)' : undefined,
                notes: ['Safe caches already clean'],
                estimated_reclaim_bytes: 0,
            }),
            makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
            makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
            makeTask('clean-versions', 'cleanup-safe', 'Versions', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
            makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        ]);
        const view = reduceCleanupPresentation(snap, false, null);
        const row = view.rows.get('clean-safe-caches');
        assertEq(row.chipText, expectedChip, `R17-10 (${st}): chip text`);
        assert(!/already\s+clean/i.test(row.detail) && !/already\s+clean/i.test(row.fullDetail),
            `R17-10 (${st}): row detail/fullDetail must NEVER say 'already clean': ${JSON.stringify(row)}`);
        assert(!/already\s+clean/i.test(view.totalText),
            `R17-10 (${st}): headline totalText must NEVER say 'Already clean': ${view.totalText}`);
        if (st === 'DEFERRED' || st === 'PARTIAL')
            assert(row.detail.includes('Cache dir unreadable'), `R17-10 (${st}): must display defer_reason: ${row.detail}`);
    }

    // 4. Positive control: UP_TO_DATE with 0 bytes cleanly displays "Already clean"
    const cleanSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Versions', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]);
    const cleanView = reduceCleanupPresentation(cleanSnap, false, null);
    assertEq(cleanView.totalText, 'Already clean', 'R17-10 positive control: UP_TO_DATE with 0 bytes shows Already clean');
    assertEq(cleanView.rows.get('clean-safe-caches').detail, 'Already clean', 'R17-10 positive control: UP_TO_DATE row fallback shows Already clean');
});

await runTest('Cleanup presentation eliminates all contradictory clean claims across EVERY status & expanded details (R18-09)', () => {
    const cleanClaimRe = /\balready\s+clean\b|^clean(?:\s*:\s*0\s*[a-z]*)?$|\bnothing(?:\s+\w+)?\s+to\s+clean\b/i;
    const baseCleanOthers = [
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Versions', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ];

    // 1. Astra R18-09 Case 1: AVAILABLE with 4096 bytes + contradictory "Safe caches already clean" note
    const avail4kSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
            estimated_reclaim_bytes: 4096,
            notes: ['[dry-run] Safe caches already clean'],
        }),
        ...baseCleanOthers,
    ]);
    const avail4k = reduceCleanupPresentation(avail4kSnap, false, null);
    const avail4kRow = avail4k.rows.get('clean-safe-caches');
    assertEq(avail4k.totalText, '4.00 KiB ready to free', 'R18-09: AVAILABLE 4 KiB headline');
    assertEq(avail4kRow.chipText, '4.00 KiB', 'R18-09: AVAILABLE 4 KiB chip');
    assert(!cleanClaimRe.test(avail4kRow.detail) && !cleanClaimRe.test(avail4kRow.fullDetail),
        `R18-09: AVAILABLE 4 KiB detail & fullDetail must NEVER claim clean: ${JSON.stringify(avail4kRow)}`);
    assertEq(avail4kRow.detail, 'Items ready to clean', 'R18-09: AVAILABLE 4 KiB honest fallback');
    assertEq(avail4kRow.fullDetail, 'Items ready to clean', 'R18-09: AVAILABLE 4 KiB expanded honest fallback');

    // 2. Astra R18-09 Case 2: Zero-byte AVAILABLE + contradictory notes -> BOTH detail AND fullDetail clean-claim-free!
    const avail0Snap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
            estimated_reclaim_bytes: 0,
            notes: ['[dry-run] Safe caches already clean', 'Nothing to clean'],
        }),
        ...baseCleanOthers,
    ]);
    const avail0 = reduceCleanupPresentation(avail0Snap, false, null);
    const avail0Row = avail0.rows.get('clean-safe-caches');
    assertEq(avail0.totalText, 'Cleanup available · size unknown', 'R18-09: zero-byte AVAILABLE headline');
    assertEq(avail0Row.chipText, 'Available', 'R18-09: zero-byte AVAILABLE chip');
    assert(!cleanClaimRe.test(avail0Row.detail) && !cleanClaimRe.test(avail0Row.fullDetail),
        `R18-09: zero-byte AVAILABLE detail & fullDetail must NEVER claim clean: ${JSON.stringify(avail0Row)}`);
    assertEq(avail0Row.detail, 'Cleanup available (size unknown)', 'R18-09: zero-byte AVAILABLE short detail');
    assertEq(avail0Row.fullDetail, 'Cleanup available (size unknown)', 'R18-09: zero-byte AVAILABLE expanded detail');

    // 3. Astra R18-09 Case 3: CLEANED (0 bytes & 4096 bytes) & UPDATED -> dedicated honest fallback, NEVER 'Already clean'!
    const cleaned0Snap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'CLEANED', {
            reclaimed_bytes: 0,
            notes: ['Safe caches already clean'],
        }),
        ...baseCleanOthers,
    ]);
    const cleaned0 = reduceCleanupPresentation(cleaned0Snap, false, null);
    const cleaned0Row = cleaned0.rows.get('clean-safe-caches');
    assertEq(cleaned0.totalText, 'Cleanup complete', 'R18-09: CLEANED 0-byte headline must say Cleanup complete, never Already clean');
    assertEq(cleaned0Row.chipText, 'Cleaned', 'R18-09: CLEANED 0-byte chip');
    assertEq(cleaned0Row.detail, 'Cleanup complete', 'R18-09: CLEANED 0-byte detail');
    assertEq(cleaned0Row.fullDetail, 'Cleanup complete', 'R18-09: CLEANED 0-byte fullDetail');

    const cleaned4kSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'CLEANED', {
            reclaimed_bytes: 4096,
            notes: ['Safe caches already clean'],
        }),
        ...baseCleanOthers,
    ]);
    const cleaned4k = reduceCleanupPresentation(cleaned4kSnap, false, null);
    const cleaned4kRow = cleaned4k.rows.get('clean-safe-caches');
    assertEq(cleaned4k.totalText, 'Freed 4.00 KiB', 'R18-09: CLEANED 4 KiB headline');
    assertEq(cleaned4kRow.chipText, '4.00 KiB', 'R18-09: CLEANED 4 KiB chip');
    assertEq(cleaned4kRow.detail, 'Freed 4.00 KiB', 'R18-09: CLEANED 4 KiB detail');
    assertEq(cleaned4kRow.fullDetail, 'Freed 4.00 KiB', 'R18-09: CLEANED 4 KiB fullDetail');

    const updated0 = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UPDATED', {
        notes: ['Safe caches already clean'],
    }));
    assertEq(updated0.shortText, 'Cleanup complete', 'R18-09: UPDATED fallback never claims Already clean');
    assertEq(updated0.fullText, 'Cleanup complete', 'R18-09: UPDATED expanded fallback never claims Already clean');

    // 4. Non-zero bytes on UP_TO_DATE / CLEAN must NEVER emit 'Already clean' in detail, fullDetail, or headline!
    const upToDateBytesSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {
            estimated_reclaim_bytes: 4096,
            notes: ['Safe caches already clean'],
        }),
        ...baseCleanOthers,
    ]);
    const utdBytes = reduceCleanupPresentation(upToDateBytesSnap, false, null);
    const utdBytesRow = utdBytes.rows.get('clean-safe-caches');
    assert(!cleanClaimRe.test(utdBytesRow.detail) && !cleanClaimRe.test(utdBytesRow.fullDetail) && !cleanClaimRe.test(utdBytes.totalText),
        `R18-09: UP_TO_DATE with >0 bytes must NEVER say Already clean: ${JSON.stringify(utdBytesRow)} / ${utdBytes.totalText}`);

    // 5. Mixed real detail + contradictory note -> keeps real detail, strips contradictory note from BOTH short & expanded!
    const mixed = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        estimated_reclaim_bytes: 120 * 1024 * 1024,
        notes: ['Chrome caches: 120 MiB', 'Safe caches already clean', 'Nothing to clean'],
    }));
    assertEq(mixed.shortText, 'Chrome caches', 'R18-09: mixed AVAILABLE keeps real short detail');
    assertEq(mixed.fullText, 'Chrome caches: 120 MiB', 'R18-09: mixed AVAILABLE filters contradictory notes out of expanded detail');

    // 6. All non-clean statuses (DEFERRED, PARTIAL, SKIPPED, FAILED, ERROR) strip clean claims from BOTH detail & fullDetail
    for (const st of ['DEFERRED', 'PARTIAL', 'SKIPPED', 'FAILED', 'ERROR']) {
        const d = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', st, {
            notes: ['Safe caches already clean', 'Nothing to clean', 'Clean'],
        }));
        assert(!cleanClaimRe.test(d.shortText) && !cleanClaimRe.test(d.fullText),
            `R18-09 (${st}): detail & fullDetail must NEVER contain clean claims: ${JSON.stringify(d)}`);
    }

    // 7. Positive control: ONLY zero-byte UP_TO_DATE / CLEAN emits 'Already clean'
    for (const st of ['UP_TO_DATE', 'CLEAN']) {
        const d = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', st, {estimated_reclaim_bytes: 0}));
        assertEq(d.shortText, 'Already clean', `R18-09 positive control (${st}): shortText`);
        assertEq(d.fullText, 'Already clean', `R18-09 positive control (${st}): fullText`);
    }

    // 8. Astra R19-09 exact 3 live reproductions:
    //    (a) FAILED with error: "Nothing to clean"
    const r19Fail = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        error: 'Nothing to clean',
    }));
    assertEq(r19Fail.shortText, 'Cleanup scan failed', 'R19-09 (a): FAILED error "Nothing to clean" must fall back honestly');
    assertEq(r19Fail.fullText, 'Cleanup scan failed', 'R19-09 (a): FAILED fullText must not echo "Nothing to clean"');

    //    (b) DEFERRED with defer_reason: "Already clean"
    const r19Def = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'DEFERRED', {
        defer_reason: 'Already clean',
    }));
    assertEq(r19Def.shortText, 'Scan deferred — check permissions', 'R19-09 (b): DEFERRED defer_reason "Already clean" must fall back honestly');
    assertEq(r19Def.fullText, 'Scan deferred — check permissions', 'R19-09 (b): DEFERRED fullText must not echo "Already clean"');

    //    (c) AVAILABLE with reclaimable_bytes: 4096 and notes: ["Clean: 4 KiB"] (post-strip standalone "Clean"!)
    const r19AvailSnap = makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
            reclaimable_bytes: 4096,
            notes: ['Clean: 4 KiB'],
        }),
        ...baseCleanOthers,
    ]);
    const r19Avail = reduceCleanupPresentation(r19AvailSnap, false, null);
    const r19AvailRow = r19Avail.rows.get('clean-safe-caches');
    assertEq(r19AvailRow.detail, 'Items ready to clean', 'R19-09 (c): AVAILABLE "Clean: 4 KiB" must never collapse to standalone "Clean"');
    assertEq(r19AvailRow.fullDetail, 'Items ready to clean', 'R19-09 (c): AVAILABLE fullDetail must not retain "Clean: 4 KiB"');
    assertEq(r19Avail.totalText, '4.00 KiB ready to free', 'R19-09 (c): AVAILABLE headline preserves 4.00 KiB');

    // 9. Astra R20-05 exact 4 live reproductions + multi-line filtering:
    //    (a) FAILED with error: "Clean."
    const r20Fail = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {error: 'Clean.'}));
    assertEq(r20Fail.shortText, 'Cleanup scan failed', 'R20-05 (a): FAILED "Clean." must fall back honestly');
    assertEq(r20Fail.fullText, 'Cleanup scan failed', 'R20-05 (a): FAILED fullText must not echo "Clean."');

    //    (b) DEFERRED with defer_reason: "Clean!"
    const r20Def = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'DEFERRED', {defer_reason: 'Clean!'}));
    assertEq(r20Def.shortText, 'Scan deferred — check permissions', 'R20-05 (b): DEFERRED "Clean!" must fall back honestly');
    assertEq(r20Def.fullText, 'Scan deferred — check permissions', 'R20-05 (b): DEFERRED fullText must not echo "Clean!"');

    //    (c) AVAILABLE with notes: ["Clean: 4 KiB."]
    const r20Avail = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        reclaimable_bytes: 4096,
        notes: ['Clean: 4 KiB.'],
    }));
    assertEq(r20Avail.shortText, 'Items ready to clean', 'R20-05 (c): AVAILABLE "Clean: 4 KiB." must fall back honestly');
    assertEq(r20Avail.fullText, 'Items ready to clean', 'R20-05 (c): AVAILABLE fullText must not retain "Clean: 4 KiB."');

    //    (d) Missing snapshot with error: "Nothing to clean"
    const r20Missing = reduceCleanupPresentation(null, false, 'Nothing to clean');
    const r20MissingRow = r20Missing.rows.get('clean-safe-caches');
    assertEq(r20MissingRow.detail, 'Scan failed', 'R20-05 (d): missing-snapshot error detail');
    assertEq(r20MissingRow.fullDetail, 'Scan failed', 'R20-05 (d): missing-snapshot fullDetail must NOT display "Nothing to clean"');

    //    (e) Multi-line notes & error filter clean-claim lines while preserving real lines
    const r20MultiNote = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        reclaimable_bytes: 4096,
        notes: ['Clean: 4 KiB.\nBrowser caches: 4 KiB\nAlready clean!'],
    }));
    assertEq(r20MultiNote.shortText, 'Browser caches', 'R20-05 (e): multi-line note keeps real detail');
    assertEq(r20MultiNote.fullText, 'Browser caches: 4 KiB', 'R20-05 (e): multi-line note strips clean-claim lines');

    const r20MultiErr = reduceCleanupPresentation(null, false, 'Clean!\nUpdater exited with code 1');
    assertEq(r20MultiErr.rows.get('clean-safe-caches').fullDetail, 'Updater exited with code 1',
        'R20-05 (e): missing-snapshot multi-line error filters clean-claim line and preserves real error');

    // 10. Astra R21-04 exact 2 live reproductions:
    //     (a) Leading whitespace before [dry-run] prefix on FAILED task
    const r21DryRunLead = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['  [dry-run] Clean.'],
    }));
    assertEq(r21DryRunLead.shortText, 'Cleanup scan failed', 'R21-04 (a): "  [dry-run] Clean." must be trimmed before stripping [dry-run]');
    assertEq(r21DryRunLead.fullText, 'Cleanup scan failed', 'R21-04 (a): fullText must not retain "[dry-run] Clean."');

    //     (b) Actionable diagnostic containing "Already Clean" in a directory path MUST be preserved!
    const diagPath = 'cannot read safe cache (/tmp/Already Clean): Permission denied';
    const r21Diag = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'DEFERRED', {
        defer_reason: diagPath,
    }));
    assertEq(r21Diag.shortText, diagPath, 'R21-04 (b): diagnostic with "Already Clean" in path preserved in detail');
    assertEq(r21Diag.fullText, diagPath, 'R21-04 (b): diagnostic with "Already Clean" in path preserved in fullDetail');

    // 11. Astra R21-05 direct reducer resilience on malformed non-array task.notes (string & object)
    const r21StrNotes = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        estimated_reclaim_bytes: 4096,
        notes: 'Clean.',
    }));
    assertEq(r21StrNotes.shortText, 'Items ready to clean', 'R21-05: reducer survives string notes without throwing');
    assertEq(r21StrNotes.fullText, 'Items ready to clean', 'R21-05: reducer ignores malformed string notes in fullText');

    const r21ObjNotes = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: {msg: 'Clean.'},
    }));
    assertEq(r21ObjNotes.shortText, 'Cleanup scan failed', 'R21-05: reducer survives object notes without throwing');
    assertEq(r21ObjNotes.fullText, 'Cleanup scan failed', 'R21-05: reducer ignores malformed object notes in fullText');

    // 12. Astra R22-04 exact 3 live FAILED reproductions:
    //     (a) "Already clean (0 bytes)" -> filtered out
    const r22Bytes = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Already clean (0 bytes)'],
    }));
    assertEq(r22Bytes.shortText, 'Cleanup scan failed', 'R22-04 (a): "Already clean (0 bytes)" filtered on FAILED');
    assertEq(r22Bytes.fullText, 'Cleanup scan failed', 'R22-04 (a): fullText filters "Already clean (0 bytes)"');

    //     (b) "Already clean. Nothing to clean." -> consecutive affirmative clean sentences filtered out
    const r22Consec = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Already clean. Nothing to clean.'],
    }));
    assertEq(r22Consec.shortText, 'Cleanup scan failed', 'R22-04 (b): "Already clean. Nothing to clean." filtered on FAILED');
    assertEq(r22Consec.fullText, 'Cleanup scan failed', 'R22-04 (b): fullText filters consecutive clean sentences');

    //     (c) "Cache is not already clean" -> negated diagnostic preserved in BOTH detail & fullDetail!
    const r22Neg = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        error: 'Cache is not already clean',
    }));
    assertEq(r22Neg.shortText, 'Cache is not already clean', 'R22-04 (c): negated diagnostic preserved in detail');
    assertEq(r22Neg.fullText, 'Cache is not already clean', 'R22-04 (c): negated diagnostic preserved in fullDetail');

    // 13. Astra R23-05 exact 3 mixed-sentence FAILED reproductions + decimal/path/negation preservation:
    const r23Mix1 = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Already clean. Permission denied.'],
    }));
    assertEq(r23Mix1.shortText, 'Permission denied.', 'R23-05 (a): drops affirmative clean sentence, keeps Permission denied.');
    assertEq(r23Mix1.fullText, 'Permission denied.', 'R23-05 (a): fullText drops Already clean.');

    const r23Mix2 = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Already clean (0 bytes). Cannot read cache.'],
    }));
    assertEq(r23Mix2.shortText, 'Cannot read cache.', 'R23-05 (b): drops Already clean (0 bytes)., keeps Cannot read cache.');
    assertEq(r23Mix2.fullText, 'Cannot read cache.', 'R23-05 (b): fullText drops Already clean (0 bytes).');

    const r23Mix3 = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Nothing to clean. Scan failed'],
    }));
    assertEq(r23Mix3.shortText, 'Scan failed', 'R23-05 (c): drops Nothing to clean., keeps Scan failed');
    assertEq(r23Mix3.fullText, 'Scan failed', 'R23-05 (c): fullText drops Nothing to clean.');

    const r23ZeroFreed = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['0 bytes freed. Permission denied.'],
    }));
    assertEq(r23ZeroFreed.shortText, 'Permission denied.', 'R23-05: drops 0 bytes freed. sentence, keeps Permission denied.');

    for (const kept of ['0.5 MB failed', '/var/cache/a.b denied', 'Cache is not already clean', 'Never clean', 'No longer clean']) {
        const res = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [kept]}));
        assertEq(res.shortText, kept, `R23-05 preserve (${kept}): shortText`);
        assertEq(res.fullText, kept, `R23-05 preserve (${kept}): fullText`);
    }

    // 14. Astra R23-06 linear O(N) performance regression test on 4,000 / 8,000 / 16,000 internal spaces (no early diagnostic short-circuit!)
    const buildBig10Report = spaces => {
        const bigNote = `Cache probe${' '.repeat(spaces)}detail`;
        const extra5 = [
            makeTask('dnf', 'system', 'DNF', 'UP_TO_DATE'),
            makeTask('flatpak', 'apps', 'Flatpak', 'UP_TO_DATE'),
            makeTask('fwupd', 'drivers', 'Firmware', 'UP_TO_DATE'),
            makeTask('git-repos', 'repos', 'Repos', 'UP_TO_DATE'),
            makeTask('ai-skills', 'ai', 'Skills', 'UP_TO_DATE'),
        ];
        const clean5 = [
            makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [bigNote]}),
            ...baseCleanOthers,
        ];
        const all10 = [...extra5, ...clean5];
        return {
            schema_version: 1,
            is_subset_run: false,
            requested_task_ids: all10.map(t => t.id),
            pending: [],
            results: all10,
        };
    };
    const r4k = buildBig10Report(4000), r8k = buildBig10Report(8000), r16k = buildBig10Report(16000), r32k = buildBig10Report(32000);
    assertEq(isFullDashboardReport(r16k), true, 'R23-06: 16k-space 10-task report is a valid dashboard report');
    // Warm up JIT once before measuring
    for (let i = 0; i < 5; i++) reduceCleanupPresentation(r4k, false, null);
    const measureMs = (rep, iters = 10) => {
        const t0 = GLib.get_monotonic_time();
        let last = null;
        for (let i = 0; i < iters; i++) last = reduceCleanupPresentation(rep, false, null);
        const ms = (GLib.get_monotonic_time() - t0) / 1000 / iters;
        assert(last.rows.get('clean-safe-caches').detail.startsWith('Cache probe'), 'R23-06: kept full non-clean detail');
        return ms;
    };
    const t4k = measureMs(r4k), t8k = measureMs(r8k), t16k = measureMs(r16k), t32k = measureMs(r32k);
    const ratio16v8 = t16k / Math.max(t8k, 0.05), ratio32v16 = t32k / Math.max(t16k, 0.05);
    print(`INFO R23-06 reducer timing (10-task failed note): 4k=${t4k.toFixed(3)}ms 8k=${t8k.toFixed(3)}ms 16k=${t16k.toFixed(3)}ms 32k=${t32k.toFixed(3)}ms (16k/8k=${ratio16v8.toFixed(2)}x, 32k/16k=${ratio32v16.toFixed(2)}x)`);
    assert(t16k < 15, `R23-06: 16,000-space report MUST complete in <15ms, got ${t16k.toFixed(3)}ms`);
    assert(t32k < 30, `R23-06: 32,000-space report MUST complete in <30ms, got ${t32k.toFixed(3)}ms`);
    assert(ratio16v8 < 3.0 && ratio32v16 < 3.0,
        `R23-06: doubling scaling MUST stay strictly linear (<3.0x), got 16k/8k=${ratio16v8.toFixed(2)}x, 32k/16k=${ratio32v16.toFixed(2)}x`);

    // 15. Astra R24-05 exact recovery-path preservation (punctuation, Clean!, spaces, <=) in BOTH collapsed & expanded details!
    for (const recMsg of [
        'Rollback failed; recovery path: /tmp/q/a!b',
        'Rollback failed; recovery path: /tmp/q/a;b',
        'Rollback failed; recovery path: /tmp/q/a?b',
        'Rollback failed; recovery path: /tmp/q/a!Clean!b',
        'Rollback failed; left in quarantine: /tmp/q/dir<=1/a! Clean!b',
    ]) {
        const det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [recMsg]}));
        assertEq(det.shortText, recMsg, `R24-05 formatCleanupDetail.shortText verbatim: ${recMsg}`);
        assertEq(det.fullText, recMsg, `R24-05 formatCleanupDetail.fullText verbatim: ${recMsg}`);
        const rep = makeReport([
            makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [recMsg]}),
            ...baseCleanOthers,
        ]);
        const row = reduceCleanupPresentation(rep, false, null).rows.get('clean-safe-caches');
        assertEq(row.detail, recMsg, `R24-05 reduced row.detail verbatim: ${recMsg}`);
        assertEq(row.fullDetail, recMsg, `R24-05 reduced row.fullDetail verbatim: ${recMsg}`);
    }

    // 16. Astra R24-06 exact Unicode whitespace, Unicode ellipsis & mid-line [dry-run] clean-claim filtering:
    for (const [label, note] of [
        ['NBSP boundary', 'Already clean.\u00a0Permission denied.'],
        ['Unicode ellipsis', 'Already clean\u2026 Permission denied.'],
        ['mid-line [dry-run]', 'Permission denied. [dry-run] Already clean.'],
    ]) {
        const det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [note]}));
        assertEq(det.shortText, 'Permission denied.', `R24-06 (${label}): shortText`);
        assertEq(det.fullText, 'Permission denied.', `R24-06 (${label}): fullText`);
    }

    // 17. Astra R25-05: Backend staging/truncation diagnostic (.ai-control-rm-*) AND arbitrary absolute path spans preserved verbatim!
    const truncDiag = 'stderr truncated (inspect .ai-control-rm-* staging dirs): /var/cache/dnf5daemon-server/a! Clean! b';
    const r25Trunc = formatCleanupDetail(makeTask('clean-system', 'cleanup-safe', 'Sys', 'FAILED', {notes: [truncDiag]}));
    assertEq(r25Trunc.shortText, truncDiag, 'R25-05: truncation/.ai-control-rm-* diagnostic shortText verbatim');
    assertEq(r25Trunc.fullText, truncDiag, 'R25-05: truncation/.ai-control-rm-* diagnostic fullText verbatim');
    const r25TruncRow = reduceCleanupPresentation(makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-system', 'cleanup-safe', 'Sys', 'FAILED', {notes: [truncDiag]}),
        makeTask('clean-podman', 'cleanup-safe', 'Podman', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-versions', 'cleanup-safe', 'Versions', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
        makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE', {estimated_reclaim_bytes: 0}),
    ]), false, null).rows.get('clean-system');
    assertEq(r25TruncRow.detail, truncDiag, 'R25-05: reduced row.detail preserves truncation diagnostic verbatim');
    assertEq(r25TruncRow.fullDetail, truncDiag, 'R25-05: reduced row.fullDetail preserves truncation diagnostic verbatim');

    const r25PlainPath = formatCleanupDetail(makeTask('clean-system', 'cleanup-safe', 'Sys', 'FAILED', {
        notes: ['Already clean. Cannot read /var/cache/dnf5daemon-server/a! Clean! b'],
    }));
    assertEq(r25PlainPath.shortText, 'Cannot read /var/cache/dnf5daemon-server/a! Clean! b',
        'R25-05: leading Already clean. filtered while absolute path with "! Clean! " stays verbatim');
    assertEq(r25PlainPath.fullText, 'Cannot read /var/cache/dnf5daemon-server/a! Clean! b',
        'R25-05: fullText preserves absolute path with "! Clean! " verbatim');

    // 18. Astra R25-06: Sweep ALL 25 Unicode White_Space code points (explicitly including U+0085 NEL)!
    const all25UnicodeWS = [
        0x0009, 0x000A, 0x000B, 0x000C, 0x000D, 0x0020, 0x0085, 0x00A0, 0x1680,
        0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A,
        0x2028, 0x2029, 0x202F, 0x205F, 0x3000,
    ];
    assertEq(all25UnicodeWS.length, 25, 'R25-06: exact 25 Unicode White_Space code points');
    for (const cp of all25UnicodeWS) {
        const ws = String.fromCharCode(cp);
        const hex = `U+${cp.toString(16).toUpperCase().padStart(4, '0')}`;
        const det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
            notes: [`Already clean.${ws}Permission denied.`],
        }));
        assertEq(det.shortText, 'Permission denied.', `R25-06 (${hex}): shortText filters Already clean.`);
        assertEq(det.fullText, 'Permission denied.', `R25-06 (${hex}): fullText filters Already clean.`);
    }

    // 19. Astra R26-04: Preserve <= in space-containing absolute paths AND recognize '=' as path boundary!
    for (const msg of [
        'Cannot read /var/cache/a b<=1',
        'Failed path=/var/cache/pkg/a! Clean! b',
    ]) {
        const det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [msg]}));
        assertEq(det.shortText, msg, `R26-04 shortText verbatim: ${msg}`);
        assertEq(det.fullText, msg, `R26-04 fullText verbatim: ${msg}`);
        const row = reduceCleanupPresentation(makeReport([
            makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [msg]}),
            ...baseCleanOthers,
        ]), false, null).rows.get('clean-safe-caches');
        assertEq(row.detail, msg, `R26-04 reduced row.detail verbatim: ${msg}`);
        assertEq(row.fullDetail, msg, `R26-04 reduced row.fullDetail verbatim: ${msg}`);
    }

    // 20. Astra R26-05: Single internal U+0085 NEL inside clean claim filtered in BOTH collapsed & expanded outputs!
    const r26Nel = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {
        notes: ['Already\u0085clean. Permission denied.'],
    }));
    assertEq(r26Nel.shortText, 'Permission denied.', 'R26-05: single internal U+0085 NEL shortText');
    assertEq(r26Nel.fullText, 'Permission denied.', 'R26-05: single internal U+0085 NEL fullText');
    const r26NelRow = reduceCleanupPresentation(makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: ['Already\u0085clean. Permission denied.']}),
        ...baseCleanOthers,
    ]), false, null).rows.get('clean-safe-caches');
    assertEq(r26NelRow.detail, 'Permission denied.', 'R26-05: reduced row.detail filters Already\\u0085clean.');
    assertEq(r26NelRow.fullDetail, 'Permission denied.', 'R26-05: reduced row.fullDetail filters Already\\u0085clean.');

    // 21. Astra R27-03: Middle-dot ' · ' inside diagnostic filenames must NOT terminate path protection!
    const r27DotPath = 'Failed path=/var/cache/pkg/a · b<=1';
    const r27Det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [r27DotPath]}));
    assertEq(r27Det.shortText, r27DotPath, 'R27-03: middle-dot filename path shortText verbatim');
    assertEq(r27Det.fullText, r27DotPath, 'R27-03: middle-dot filename path fullText verbatim');
    const r27Row = reduceCleanupPresentation(makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [r27DotPath]}),
        ...baseCleanOthers,
    ]), false, null).rows.get('clean-safe-caches');
    assertEq(r27Row.detail, r27DotPath, 'R27-03: reduced row.detail preserves middle-dot filename path verbatim');
    assertEq(r27Row.fullDetail, r27DotPath, 'R27-03: reduced row.fullDetail preserves middle-dot filename path verbatim');

    // 22. Astra R28-02: Metric-like diagnostic filenames (logs-old<=1, journal-backup>=2.txt) stay 100% verbatim across FAILED & AVAILABLE!
    for (const msg of [
        'Failed path=/var/cache/pkg/a · logs-old<=1',
        'Failed path=/var/cache/pkg/a · journal-backup>=2.txt',
        'Failed path=/var/cache/pkg/a · journal <=500M',
    ]) {
        const det = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [msg]}));
        assertEq(det.shortText, msg, `R28-02 FAILED shortText verbatim: ${msg}`);
        assertEq(det.fullText, msg, `R28-02 FAILED fullText verbatim: ${msg}`);
        const row = reduceCleanupPresentation(makeReport([
            makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [msg]}),
            ...baseCleanOthers,
        ]), false, null).rows.get('clean-safe-caches');
        assertEq(row.detail, msg, `R28-02 FAILED reduced row.detail verbatim: ${msg}`);
        assertEq(row.fullDetail, msg, `R28-02 FAILED reduced row.fullDetail verbatim: ${msg}`);
    }
    const r28AvailPath = '/var/cache/pkg/a · logs-old<=1';
    const r28Avail = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        estimated_reclaim_bytes: 4096,
        notes: [r28AvailPath],
    }));
    assertEq(r28Avail.shortText, r28AvailPath, 'R28-02 AVAILABLE shortText preserves hyphenated logs-old<=1 verbatim');
    assertEq(r28Avail.fullText, r28AvailPath, 'R28-02 AVAILABLE fullText preserves hyphenated logs-old<=1 verbatim');

    // 23. Astra R29-02: Preserve trailing literal spaces & internal multi-spaces in protected diagnostic path spans!
    const r29TrailSp = 'Failed path=/var/cache/pkg/a · logs-old<=1 ';
    const r29FailDet = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [r29TrailSp]}));
    assertEq(r29FailDet.shortText, r29TrailSp, 'R29-02 (1): FAILED trailing space preserved in shortText');
    assertEq(r29FailDet.fullText, r29TrailSp, 'R29-02 (1): FAILED trailing space preserved in fullText');
    const r29FailRow = reduceCleanupPresentation(makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'FAILED', {notes: [r29TrailSp]}),
        ...baseCleanOthers,
    ]), false, null).rows.get('clean-safe-caches');
    assertEq(r29FailRow.detail, r29TrailSp, 'R29-02 (1): reduced row.detail preserves trailing literal space');
    assertEq(r29FailRow.fullDetail, r29TrailSp, 'R29-02 (1): reduced row.fullDetail preserves trailing literal space');

    const r29MultiSp = 'Failed path=/var/cache/pkg/a  b · journal <=500M';
    const r29AvailDet = formatCleanupDetail(makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
        estimated_reclaim_bytes: 4096,
        notes: [r29MultiSp],
    }));
    assertEq(r29AvailDet.shortText, r29MultiSp, 'R29-02 (2): AVAILABLE preserves internal double-space in shortText');
    assertEq(r29AvailDet.fullText, r29MultiSp, 'R29-02 (2): AVAILABLE preserves internal double-space in fullText');
    const r29AvailRow = reduceCleanupPresentation(makeReport([
        makeTask('clean-safe-caches', 'cleanup-safe', 'Safe', 'AVAILABLE', {
            estimated_reclaim_bytes: 4096,
            notes: [r29MultiSp],
        }),
        ...baseCleanOthers,
    ]), false, null).rows.get('clean-safe-caches');
    assertEq(r29AvailRow.detail, r29MultiSp, 'R29-02 (2): reduced row.detail preserves internal double-space');
    assertEq(r29AvailRow.fullDetail, r29MultiSp, 'R29-02 (2): reduced row.fullDetail preserves internal double-space');

    // 24. Astra R29-03: Duration-qualified trailing metric containing '/' (/14d) normalizes <= -> ≤!
    const r29Dur = formatCleanupDetail(makeTask('clean-system', 'cleanup-safe', 'Sys', 'UP_TO_DATE', {
        notes: ['/var/cache/libdnf5 · journal <=500M/14d'],
    }));
    assertEq(r29Dur.shortText, '/var/cache/libdnf5 · journal ≤500M/14d', 'R29-03: duration-qualified metric /14d normalizes <= in shortText');
    assertEq(r29Dur.fullText, '/var/cache/libdnf5 · journal ≤500M/14d', 'R29-03: duration-qualified metric /14d normalizes <= in fullText');
});

await runTest('Power truthfulness: authoritative cpu/gpu_uncapped, MMIO clamp, gpu_limit_state & boot_defaults faults (R2-10)', () => {
    // Astra R2-10 reproduced case: MSR 195W / MMIO 65W / GPU 172/175W with backend flags both false
    const mmioClamp = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 65, cpu_pl_max_w: 195,
        gpu_name: 'RTX 3080 Ti', gpu_limit_w: 172, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: false, gpu_uncapped: false, uncapped: false,
        gpu_limit_state: 'confirmed_limited',
    });
    assertEq(mmioClamp.uncappedActive, false, 'Must NOT claim uncapped when backend says false');
    assertEq(mmioClamp.effectiveCpuPl1, 65, 'Effective CPU PL1 is min(MSR, MMIO) = 65W');
    assertEq(mmioClamp.cpuCapStr, '65W cap', 'Displayed CPU cap is effective 65W');
    assertEq(mmioClamp.cpuMmioClamped, true, 'MMIO clamp flagged');
    assertEq(mmioClamp.statusText, 'Stock Thermal Limits', 'Must NEVER claim 195W CPU / 172W GPU Active');

    // Partial write: CPU uncapped, GPU limited
    const partialCpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195,
        gpu_name: 'RTX', gpu_limit_w: 150, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: true, gpu_uncapped: false, uncapped: false,
        gpu_limit_state: 'confirmed_limited',
    });
    assertEq(partialCpu.uncappedActive, true, 'Partial CPU uncap reflected');
    assertEq(partialCpu.statusText, '195W CPU Active · GPU 150W/175W', 'Partial write reports exact GPU limit');

    // Partial write: GPU uncapped, CPU MMIO clamped
    const partialGpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 65, cpu_pl_max_w: 195,
        gpu_name: 'RTX', gpu_limit_w: 175, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: false, gpu_uncapped: true, uncapped: false,
        gpu_limit_state: 'confirmed_max',
    });
    assertEq(partialGpu.statusText, 'GPU 175W Active · CPU 65W cap', 'Partial GPU uncap reports CPU cap');

    // GPU states: locked, suspended, stale
    const lockedGpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195,
        gpu_name: 'RTX', gpu_limit_w: 125, gpu_max_w: 175, gpu_limit_writable: false,
        cpu_uncapped: true, gpu_uncapped: false, uncapped: true, gpu_limit_state: 'locked',
    });
    assert(lockedGpu.statusText.includes('195W CPU Active') && lockedGpu.statusText.includes('GPU locked (125W)'), lockedGpu.statusText);
    assertEq(lockedGpu.gpuCapStr, '125W locked', 'Locked GPU cap text');

    const asleepGpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195,
        gpu_name: 'RTX', gpu_limit_w: null, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: true, gpu_uncapped: false, uncapped: true, gpu_limit_state: 'suspended',
    });
    assert(asleepGpu.statusText.includes('GPU asleep') && asleepGpu.gpuCapStr === 'asleep', asleepGpu.statusText);

    const staleGpu = summarizePowerLimits({
        cpu_pl1_w: 65, cpu_mmio_pl1_w: 65, cpu_pl_max_w: 195,
        gpu_name: 'RTX', gpu_limit_w: null, gpu_max_w: 175, gpu_limit_writable: false,
        cpu_uncapped: false, gpu_uncapped: false, uncapped: false, gpu_limit_state: 'stale',
    });
    assertEq(staleGpu.gpuCapStr, 'stale', 'Stale GPU cap text');
    assert(staleGpu.statusText.includes('GPU stale'), staleGpu.statusText);

    // Astra R2-10 & R4-06 warm-cache-then-stall fixture: stale state MUST override cached gpu_uncapped=true & Advanced drawer!
    const warmStale = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195,
        gpu_name: 'RTX 3080 Ti', gpu_limit_w: 175, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: true, gpu_uncapped: true, uncapped: true, gpu_limit_state: 'stale',
    });
    assertEq(warmStale.gpuConfirmedMax, false, 'Stale GPU MUST NOT be confirmed max even with cached gpu_uncapped=true');
    assertEq(warmStale.gpuCapStr, 'stale', 'Warm-stale GPU cap text');
    assertEq(warmStale.statusText, '195W CPU Active · GPU stale', 'Warm-stale main status must NEVER claim 175W GPU Active');
    assertEq(warmStale.gpuAdvancedLabel, 'Stale', 'R4-06: Advanced drawer GPU label must show Stale, never 175W');
    assertEq(warmStale.gpuCheckedLimitW, null, 'R4-06: Stale GPU must not check any wattage preset');
    assertEq(warmStale.gpuControlWritable, false, 'R4-06: Stale GPU disables wattage preset controls');
    assert(!warmStale.confirmText.includes('175W GPU'), `R4-06: Stale confirmText must not promise 175W GPU: ${warmStale.confirmText}`);

    const unverifiedGpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195,
        gpu_name: 'RTX 3080 Ti', gpu_limit_w: 175, gpu_max_w: 175, gpu_limit_writable: true,
        cpu_uncapped: true, gpu_uncapped: true, uncapped: true, gpu_limit_state: 'unverified_default',
    });
    assertEq(unverifiedGpu.gpuConfirmedMax, false, 'Unverified GPU default must not claim confirmed max');
    assertEq(unverifiedGpu.gpuCapStr, 'unverified', 'Unverified GPU cap text');
    assertEq(unverifiedGpu.statusText, '195W CPU Active · GPU unverified', 'Unverified GPU main status');
    assertEq(unverifiedGpu.gpuAdvancedLabel, 'Unverified', 'R4-06: Advanced drawer GPU label must show Unverified');
    assertEq(unverifiedGpu.gpuCheckedLimitW, null, 'R4-06: Unverified GPU must not check any preset');
    assertEq(unverifiedGpu.gpuControlWritable, false, 'R4-06: Unverified GPU disables preset controls');
    assert(unverifiedGpu.confirmText.includes('unverified') && !unverifiedGpu.confirmText.includes('175W GPU'), unverifiedGpu.confirmText);

    for (const [st, expectedLbl, expectedConfirmSub] of [
        ['unavailable', 'Unavailable', 'GPU power telemetry unavailable'],
        ['stale', 'Stale', 'GPU power telemetry stale'],
        ['unverified_default', 'Unverified', 'GPU boot default unverified'],
        ['suspended', 'Suspended', 'GPU asleep/suspended'],
        ['locked', 'Locked', 'GPU limit read-only/locked'],
    ]) {
        // R5-06: Test with gpu_limit_writable: false too so 'unavailable' NEVER falls through to 'read-only/locked'!
        const res = summarizePowerLimits({
            cpu_pl1_w: 65, cpu_pl_max_w: 195, gpu_name: 'RTX 3080 Ti', gpu_limit_w: 175, gpu_max_w: 175,
            gpu_limit_writable: false, cpu_uncapped: false, gpu_uncapped: true, gpu_limit_state: st,
        });
        assertEq(res.gpuAdvancedLabel, expectedLbl, `R4-06/R5-06: ${st} label`);
        assertEq(res.gpuCheckedLimitW, null, `R4-06: ${st} never checks cached 175W`);
        assertEq(res.gpuControlWritable, false, `R4-06: ${st} disables GPU controls`);
        assert(res.confirmText.includes(expectedConfirmSub),
            `R5-06 (${st}): expected '${expectedConfirmSub}' in confirmText, got: ${res.confirmText}`);
        if (st === 'unavailable')
            assert(!res.confirmText.includes('read-only/locked'), `R5-06: unavailable must NOT say read-only/locked: ${res.confirmText}`);
    }
    const confirmedGpu = summarizePowerLimits({
        cpu_pl1_w: 195, cpu_mmio_pl1_w: 195, cpu_pl_max_w: 195, gpu_name: 'RTX', gpu_limit_w: 175, gpu_max_w: 175,
        gpu_limit_writable: true, cpu_uncapped: true, gpu_uncapped: true, gpu_limit_state: 'confirmed_max',
    });
    assertEq(confirmedGpu.gpuAdvancedLabel, '175W', 'R4-06: confirmed_max displays 175W');
    assertEq(confirmedGpu.gpuCheckedLimitW, 175, 'R4-06: confirmed_max checks 175W preset');
    assertEq(confirmedGpu.gpuControlWritable, true, 'R4-06: confirmed_max enables GPU controls');

    assertEq(computeHardwareBadgeLevel({ok: true, power: {gpu_limit_state: 'stale'}}), 'warn', 'Stale GPU badge warns');
    assertEq(computeHardwareBadgeLevel({ok: true, power: {gpu_limit_state: 'unverified_default'}}), 'warn', 'Unverified GPU badge warns');

    // Hardware badge severity: boot_defaults, restore, gpu faults
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {boot_defaults: 'Corrupt boot_defaults.json'}}), 'bad', 'boot_defaults fault MUST be bad (never ok)');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {restore: 'PL1 restore failed'}}), 'bad', 'restore fault MUST be bad');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {gpu: 'NVML worker timeout'}}), 'warn', 'gpu fault MUST warn');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {safe_mode: 'safe'}}), 'bad', 'safe_mode badge is bad');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {fan_stall: 'Fan 1 0 RPM'}}), 'bad', 'fan_stall badge is bad');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {thermal_guard: 'watchdog'}}), 'warn', 'thermal_guard badge is warn');
    assertEq(computeHardwareBadgeLevel({ok: true, faults: {gpu_clamp: 'Confirmed GPU limit 79W below safety floor'}}), 'bad', 'R13-11: gpu_clamp badge is bad');
});

await runTest('Thermal Guard truthful fan floor, write-failure handling & faults.gpu_clamp priority (R13-11)', () => {
    // 1. 47% proactive fan floor (62°C with 70°C cap) must NEVER claim "100%"
    const proactive47 = formatGuardFanOverrideNote({
        thermal_guard_active: true,
        guard_fan_floor_pct: 47,
        guard_fans_applied: true,
    });
    assertEq(proactive47, 'Fan floor set to ≥47% by Max Temp Guard.', 'R13-11: 47% proactive floor copy');
    assert(!proactive47.includes('100%'), 'R13-11: 47% proactive floor must never mention 100%');

    // 2. Unverified proactive floor
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, guard_fan_floor_pct: 47, guard_fans_applied: null}),
        'Max Temp Guard requested ≥47% fan floor (unverified).',
        'R13-11: unverified 47% floor copy'
    );

    // 3. Fan write failure (even when 100% was requested!) must NEVER claim held at 100%
    const writeFail = formatGuardFanOverrideNote({
        thermal_guard_active: true,
        guard_fan_floor_pct: 100,
        guard_fans_applied: false,
    });
    assertEq(writeFail, 'Max Temp Guard requested fan ramp, but fan write failed.', 'R13-11: fan write failure copy');
    assert(!writeFail.includes('held at 100%'), 'R13-11: write failure must never claim held at 100%');

    // 4. 100% applied vs unverified vs 0% hidden vs inactive
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, guard_fan_floor_pct: 100, guard_fans_applied: true}),
        'Fans are held at 100% by Max Temp Guard.',
        'R13-11: confirmed 100% fans copy'
    );
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, guard_fan_floor_pct: 100, guard_fans_applied: null}),
        'Max Temp Guard requested 100% fans (unverified).',
        'R13-11: unverified 100% fans copy'
    );
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, guard_fan_floor_pct: 0, guard_fans_applied: true}),
        null,
        'R13-11: 0% fan floor hides override notice'
    );
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: false, guard_fan_floor_pct: 100, guard_fans_applied: true}),
        null,
        'R13-11: inactive thermal guard hides override notice'
    );

    // 5. Older daemon snapshot fallback (no guard_fan_floor_pct field)
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, thermal_guard_note: 'Proactive <= 70C: fan floor 47%'}),
        'Fan floor set to ≥47% by Max Temp Guard.',
        'R13-11: legacy note fan floor 47% fallback'
    );
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, thermal_guard_note: 'Clamping <= 70C: Fans write failed'}),
        'Max Temp Guard requested fan ramp, but fan write failed.',
        'R13-11: legacy note write failed fallback'
    );
    assertEq(
        formatGuardFanOverrideNote({thermal_guard_active: true, thermal_guard_note: 'Armed <= 70C'}),
        null,
        'R13-11: legacy snapshot without fan override must NOT fabricate 100%'
    );

    // 6. faults.gpu_clamp takes critical priority in notice handling AND suppresses reassuring >=80W / >=30W copy!
    const clampSnap = {
        ok: true,
        power: {
            max_temp_c: 70,
            thermal_guard_active: true,
            thermal_guard_note: 'Clamping <= 70C: GPU >= 80W safe floor',
        },
        faults: {
            gpu_clamp: 'Confirmed GPU limit 79W below 80W safety floor',
            thermal_guard: 'Secondary guard warning',
            gpu: 'NVML read retry',
        },
    };
    const notice = selectHardwareFaultNotice(clampSnap);
    assert(notice !== null && notice.critical === true, 'R13-11: faults.gpu_clamp must be critical');
    assertEq(notice.title, 'Thermal Guard GPU Clamp Fault', 'R13-11: faults.gpu_clamp notice title');
    assert(notice.text.includes('79W'), `R13-11: faults.gpu_clamp notice text preserved: ${notice.text}`);

    const cardNote = formatGuardCardNote(clampSnap, 70);
    assert(cardNote.includes('GPU Clamp Fault:') && cardNote.includes('79W'), `R13-11: guard card surfaces gpu_clamp: ${cardNote}`);
    assert(!cardNote.includes('≥ 80W') && !cardNote.includes('>= 80W') && !cardNote.includes('safe ≥ 30W'),
        `R13-11: guard card must suppress reassuring >=80W / >=30W floor copy when gpu_clamp active: ${cardNote}`);
});

await runTest('Optimize stream feedback surfaces immediate & delayed TRIM failures with 0-churn steady ticks (R14-09)', () => {
    // 1. Immediate Optimize failure (last_action_ok: false / faults.optimize)
    const imm = deriveOptimizeStreamFeedback({
        ok: true,
        last_action_domain: 'optimize',
        last_action_ok: false,
        last_action_note: 'Optimize trim rejected',
        faults: {optimize: 'fstrim: maintenance worker already busy'},
        sys_metrics: {last_optimize_ts_ms: 100},
    }, {lastSig: null, sawOptimizeFault: null, tracking: true});
    assert(imm.feedback !== null && imm.feedback.isErr === true, 'R14-09: immediate failure has error styling');
    assert(imm.feedback.text.includes('already busy'), `R14-09: immediate failure text preserved: ${imm.feedback.text}`);

    // 2. Async Quick Boost / TRIM start -> steady tick (0 churn) -> delayed streamed TRIM failure -> repeat tick (0 churn) -> recovery!
    let st = {lastSig: null, sawOptimizeFault: null, tracking: true};
    const startSnap = {
        ok: true,
        last_action_domain: 'optimize',
        last_action_ok: true,
        last_action_note: 'Quick Boost started (TRIM running)…',
        faults: {},
        sys_metrics: {last_optimize_ts_ms: 200},
    };
    let step = deriveOptimizeStreamFeedback(startSnap, st);
    st = step.nextState;
    assert(step.feedback !== null && step.feedback.isErr === false && step.feedback.text.includes('started'),
        `R14-09: initial async start surfaced as non-error: ${JSON.stringify(step.feedback)}`);
    assertEq(st.tracking, true, 'R14-09: tracking stays armed while async maintenance is still running');

    // Identical 1 Hz tick -> 0 feedback churn
    step = deriveOptimizeStreamFeedback(startSnap, st);
    st = step.nextState;
    assertEq(step.feedback, null, 'R14-09: identical steady-state tick emits null feedback');

    // Delayed streamed TRIM failure arrives!
    const delayedFailSnap = {
        ok: true,
        last_action_domain: 'optimize',
        last_action_ok: false,
        last_action_note: 'Quick Boost: VM+NVMe tuned · TRIM failed (exit 32)',
        faults: {optimize: 'fstrim -av failed (exit 32): discard not supported'},
        sys_metrics: {last_optimize_ts_ms: 201},
    };
    step = deriveOptimizeStreamFeedback(delayedFailSnap, st);
    st = step.nextState;
    assert(step.feedback !== null && step.feedback.isErr === true,
        `R14-09: delayed streamed TRIM failure MUST update feedback with error styling: ${JSON.stringify(step.feedback)}`);
    assert(step.feedback.text.includes('exit 32'), `R14-09: delayed TRIM failure surfaces exact fault: ${step.feedback.text}`);

    // Identical failed 1 Hz tick -> 0 feedback churn
    step = deriveOptimizeStreamFeedback(delayedFailSnap, st);
    st = step.nextState;
    assertEq(step.feedback, null, 'R14-09: repeated identical failure tick emits null (0 churn)');

    // Later successful TRIM clears fault and updates feedback cleanly
    const recoverySnap = {
        ok: true,
        last_action_domain: 'optimize',
        last_action_ok: true,
        last_action_note: 'NVMe TRIM: /: 4.2 GiB trimmed',
        faults: {},
        sys_metrics: {last_optimize_ts_ms: 300},
    };
    step = deriveOptimizeStreamFeedback(recoverySnap, st);
    st = step.nextState;
    assert(step.feedback !== null && step.feedback.isErr === false && step.feedback.text.includes('4.2 GiB trimmed'),
        `R14-09: subsequent successful optimize action clears fault & updates feedback: ${JSON.stringify(step.feedback)}`);
    assertEq(st.sawOptimizeFault, null, 'R14-09: fault tracking cleared after recovery');

    // R15-10 / Neon R15-01: Test ALL THREE verbatim production Rust daemon start notes + maint_running=true -> delayed success & failure!
    const verbatimStarts = [
        ['NVMe TRIM: running in background (non-blocking)', 'NVMe TRIM: /: 4.2 GiB trimmed'],
        ['Dropping clean caches in background (non-blocking)', 'Dropped clean caches (18.4 GiB reclaimed)'],
        ['Quick Boost: VM+NVMe tuned · dropping caches & trimming SSD in background', 'Quick Boost: VM+NVMe tuned · Caches dropped · TRIM ok'],
    ];
    for (const [startNote, doneNote] of verbatimStarts) {
        // Test WITHOUT maint_running (regex match on verbatim daemon note) -> delayed success
        let s1 = {lastSig: null, sawOptimizeFault: null, tracking: true};
        let r1 = deriveOptimizeStreamFeedback({
            ok: true, last_action_domain: 'optimize', last_action_ok: true,
            last_action_note: startNote, faults: {}, sys_metrics: {last_optimize_ts_ms: 400},
        }, s1);
        s1 = r1.nextState;
        assertEq(s1.tracking, true, `R15-10: verbatim start note MUST keep tracking=true: ${startNote}`);
        let r2 = deriveOptimizeStreamFeedback({
            ok: true, last_action_domain: 'optimize', last_action_ok: true,
            last_action_note: doneNote, faults: {}, sys_metrics: {last_optimize_ts_ms: 405},
        }, s1);
        assert(r2.feedback !== null && r2.feedback.isErr === false && r2.feedback.text === doneNote,
            `R15-10: delayed success after verbatim start note MUST surface completion: ${JSON.stringify(r2.feedback)}`);
        assertEq(r2.nextState.tracking, false, 'R15-10: tracking clears after terminal completion');

        // Test WITH typed maint_running: true -> maint_running: false (delayed success)
        let s2 = {lastSig: null, sawOptimizeFault: null, tracking: false};
        let m1 = deriveOptimizeStreamFeedback({
            ok: true, maint_running: true, last_action_domain: 'optimize', last_action_ok: true,
            last_action_note: startNote, faults: {}, sys_metrics: {last_optimize_ts_ms: 500},
        }, s2);
        assertEq(m1.nextState.tracking, true, `R15-10: maint_running=true sets tracking=true (${startNote})`);
        let m2 = deriveOptimizeStreamFeedback({
            ok: true, maint_running: false, last_action_domain: 'optimize', last_action_ok: true,
            last_action_note: doneNote, faults: {}, sys_metrics: {last_optimize_ts_ms: 505},
        }, m1.nextState);
        assert(m2.feedback !== null && m2.feedback.isErr === false && m2.feedback.text === doneNote,
            `R15-10: maint_running=true->false surfaces completion: ${JSON.stringify(m2.feedback)}`);
        assertEq(m2.nextState.tracking, false, 'R15-10: tracking clears when maint_running=false');

        // Test WITH typed maint_running: true -> delayed failure
        let mFail = deriveOptimizeStreamFeedback({
            ok: true, maint_running: false, last_action_domain: 'optimize', last_action_ok: false,
            last_action_note: 'Background maintenance failed', faults: {optimize: 'fstrim timed out'},
            sys_metrics: {last_optimize_ts_ms: 506},
        }, m1.nextState);
        assert(mFail.feedback !== null && mFail.feedback.isErr === true && mFail.feedback.text.includes('timed out'),
            `R15-10: delayed failure after maint_running=true surfaces error: ${JSON.stringify(mFail.feedback)}`);
    }
});

// =========================================================================
// 2. HwDragBar Stage Capture & Unified RPM Ceiling (AC-UI-3 Neon)
// =========================================================================
await runTest('DragController off-bar release commits once & never locks dragging', () => {
    let stageHandler = null;
    let commits = [];
    const ctrl = createDragController({
        getGeometry: () => ({x: 100, width: 200}),
        onPreview: () => {},
        onCommit: f => commits.push(f),
        attachStageCapture: fn => { stageHandler = fn; return 42; },
        detachStageCapture: id => { assertEq(id, 42, 'Detaches exact stage handle'); stageHandler = null; },
    });

    ctrl.startDrag(150);
    assertEq(ctrl.isDragging, true, 'Dragging started');
    stageHandler('motion', 250, 1);
    assertEq(ctrl.fraction, 0.75, 'Motion tracked via stage');
    stageHandler('button-release', 250, 1);
    assertEq(ctrl.isDragging, false, 'Dragging cleared after off-bar release');
    assert(stageHandler === null, 'Stage capture detached on release');
    assertEq(commits.length, 1, 'onCommit fired exactly once');
    assertEq(commits[0], 0.75, 'Committed exact fraction');

    ctrl.startDrag(200);
    ctrl.setDisabled(true);
    assertEq(ctrl.isDragging, false, 'Disabled cleared dragging');
    assert(stageHandler === null, 'Disabled detached stage capture');
    assertEq(commits.length, 1, 'Disabled must not commit');
});

await runTest('Unified fanRpmCeiling & exact bidirectional RPM/Atk.Value round-trip across 1,200..7,600 RPM (R2-18)', () => {
    const entry = {observedMax: 5700, hw_max_rpm: 4200, targetRpm: 3800};
    assertEq(fanRpmCeiling(entry, 3800), 5700, 'Ceiling for 5700 observedMax');
    const frac = rpmToFraction(entry, 3800);
    assertEq(fractionToTargetRpm(entry, frac, 3800), 3800, 'Round-trip RPM -> fraction -> RPM has zero thumb jump');
    assertEq(fanRpmCeiling({observedMax: 4000}, 3500), 5500, 'Minimum ceiling 5500');

    // Astra R2-18 Fan 3 exact reproduction: min=1200, max=7600, target=5400
    const fan3 = {observedMax: 7600, hw_max_rpm: 3000, targetRpm: 5400};
    const f3Ceiling = fanRpmCeiling(fan3, 5400);
    assertEq(f3Ceiling, 7600, 'Fan 3 ceiling');
    const f3Frac = rpmToFraction(fan3, 5400);
    assertEq(fractionToValue(f3Frac, MIN_FAN_TARGET_RPM, f3Ceiling, FAN_RPM_STEP), 5400,
        'Fan 3 Atk.Value get_current_value() MUST equal exact 5400 (never 5747)');
    const f3BackFrac = valueToFraction(5400, MIN_FAN_TARGET_RPM, f3Ceiling);
    assertEq(fractionToTargetRpm(fan3, f3BackFrac, 5400), 5400,
        'Fan 3 Atk.Value set_value(5400) MUST produce exact 5400 controller target (never 5000)');

    // Exhaustive round-trip across every 100-RPM step in [1200, 7600]
    for (let rpm = MIN_FAN_TARGET_RPM; rpm <= f3Ceiling; rpm += FAN_RPM_STEP) {
        const f = rpmToFraction(fan3, rpm);
        assertEq(fractionToValue(f, MIN_FAN_TARGET_RPM, f3Ceiling, FAN_RPM_STEP), rpm, `Forward Atk value mismatch at ${rpm}`);
        assertEq(fractionToTargetRpm(fan3, valueToFraction(rpm, MIN_FAN_TARGET_RPM, f3Ceiling), rpm), rpm, `Reverse set_value mismatch at ${rpm}`);
    }

    // Astra R4-08 Case 1: nonaligned learned ceiling 7,560 RPM MUST NEVER quantize/commit 7,600 RPM!
    const fanNonAligned = {observedMax: 7560, hw_max_rpm: 3000, targetRpm: 7560};
    assertEq(fanRpmCeiling(fanNonAligned, 7560), 7560, 'R4-08: nonaligned ceiling 7560');
    assertEq(fractionToTargetRpm(fanNonAligned, 1.0, 7560), 7560, 'R4-08: frac=1.0 never exceeds ceiling 7560');
    assertEq(fractionToTargetRpm(fanNonAligned, 0.999, 7560), 7560, 'R4-08: near-max drag never rounds up to 7600');
    assertEq(quantizeFanRpm(7560, 7560), 7560, 'R4-08: quantizeFanRpm(7560, 7560) === 7560');
    assertEq(quantizeFanRpm(7555, 7560), 7560, 'R4-08: quantizeFanRpm(7555, 7560) === 7560');
    assertEq(clampFanRpm(7560, 7560), 7560, 'R4-08: commit clampFanRpm(7560, 7560) === 7560');

    // Astra R4-08 Case 2: existing nonaligned target 5,450 RPM preserves exact 5,450 across display, Atk.Value & commit!
    assertEq(clampFanRpm(5450, 7600), 5450, 'R4-08: existing nonaligned target 5450 preserved without rounding to 5500');

    // Astra R5-09: Keyboard increments apply directly to exact current value, matching -/+ buttons 1:1 (zero extra grid drift)!
    assertEq(stepNumericValue(5450, +200, MIN_FAN_TARGET_RPM, 7600), 5650, 'R5-09: 5450 + 200 === 5650 (not 5700)');
    assertEq(stepNumericValue(7560, -200, MIN_FAN_TARGET_RPM, 7560), 7360, 'R5-09: 7560 - 200 === 7360 (not 7400)');
    assertEq(stepNumericValue(5400, +200, MIN_FAN_TARGET_RPM, 7600), 5600, 'R5-09: 5400 + 200 === 5600');
    assertEq(stepNumericValue(7500, +200, MIN_FAN_TARGET_RPM, 7560), 7560, 'R5-09: clamps cleanly at nonaligned ceiling 7560');
    assertEq(stepNumericValue(1300, -200, MIN_FAN_TARGET_RPM, 7600), 1200, 'R5-09: clamps cleanly at floor 1200');
});

// =========================================================================
// 3. Privileged Daemon Install Trust Boundary & Real UID Resolver (R2-01)
// =========================================================================
await runTest('getCurrentUid() uses Gio.Credentials reliably without injecting expectedUid (R2-01)', () => {
    const uid = installMod.getCurrentUid();
    const credUid = Gio.Credentials.new().get_unix_user();
    assertEq(uid, credUid, 'Default UID must match Gio.Credentials unix user');
    assert(uid >= 0 && uid !== 65534, `Default UID must not return 65534 overflow: got ${uid}`);
});

await runTest('buildDaemonInstallPlan NEVER authorizes mutable user checkout scripts/binaries via pkexec (R2-01)', () => {
    const HOME = '/home/daniel';
    const REPO = `${HOME}/Desktop/Workspace/ai-fedora-control-center`;
    const makeStats = (overrides = {}) => {
        const base = {
            [HOME]: {exists: true, isSymlink: false, isDir: true, isRegular: false, uid: 1000, mode: 0o40700},
            [`${HOME}/Desktop`]: {exists: true, isSymlink: false, isDir: true, isRegular: false, uid: 1000, mode: 0o40755},
            [`${HOME}/Desktop/Workspace`]: {exists: true, isSymlink: false, isDir: true, isRegular: false, uid: 1000, mode: 0o40755},
            [REPO]: {exists: true, isSymlink: false, isDir: true, isRegular: false, uid: 1000, mode: 0o40755},
            [`${REPO}/install.sh`]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 1000, mode: 0o100755},
            [`${REPO}/target/release/ai-controld`]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 1000, mode: 0o100755},
            [`${REPO}/systemd/ai-controld.service`]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 1000, mode: 0o100644},
            ...overrides,
        };
        return p => base[p] ?? {exists: false, isSymlink: false, isDir: false, isRegular: false, uid: -1, mode: 0};
    };

    // Even a pristine user checkout MUST return manual plan (no pkexec /bin/bash <checkout>/install.sh!)
    const checkoutPlan = installMod.buildDaemonInstallPlan({
        extPath: `${HOME}/.local/share/gnome-shell/extensions/ai-control@danielmapar`,
        homeDir: HOME,
        readFileText: () => `${REPO}\n`,
        lstatFn: makeStats(),
    });
    assertEq(checkoutPlan.ok, false, 'Mutable checkout must NEVER authorize automatic pkexec execution');
    assertEq(checkoutPlan.mode, 'manual', 'Fallback mode must be manual');
    assertEq(checkoutPlan.argv, null, 'Manual plan must carry argv=null');
    assert(checkoutPlan.manualCmd.includes('install.sh --daemon'), `Manual instructions missing: ${checkoutPlan.manualCmd}`);

    // Replaced/symlinked/writable checkout files also never reach privileged execution
    const tamperedPlan = installMod.buildDaemonInstallPlan({
        extPath: `${HOME}/.local/share/gnome-shell/extensions/ai-control@danielmapar`,
        homeDir: HOME,
        readFileText: () => '/tmp/evil-checkout\n',
        lstatFn: makeStats({
            [`${REPO}/install.sh`]: {exists: true, isSymlink: true, isDir: false, isRegular: false, uid: 1000, mode: 0o120777},
        }),
    });
    assertEq(tamperedPlan.ok, false, 'Tampered/out-of-HOME checkout rejected');
    assertEq(tamperedPlan.argv, null, 'Tampered checkout carries argv=null');
    assert(!tamperedPlan.manualCmd.includes('/tmp/evil-checkout'), 'Untrusted out-of-HOME path omitted from manualCmd');

    // Non-root or writable root helper is rejected
    const badHelper = installMod.buildDaemonInstallPlan({
        homeDir: HOME,
        lstatFn: makeStats({
            [installMod.ROOT_DAEMON_CTL]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 1000, mode: 0o100755},
        }),
    });
    assertEq(badHelper.ok, false, 'Non-root daemon-ctl helper rejected');

    const writableHelper = installMod.buildDaemonInstallPlan({
        homeDir: HOME,
        lstatFn: makeStats({
            [installMod.ROOT_DAEMON_CTL]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 0, mode: 0o100775},
        }),
    });
    assertEq(writableHelper.ok, false, 'Group-writable daemon-ctl helper rejected');

    const symHelper = installMod.buildDaemonInstallPlan({
        homeDir: HOME,
        lstatFn: makeStats({
            [installMod.ROOT_DAEMON_CTL]: {exists: true, isSymlink: true, isDir: false, isRegular: false, uid: 0, mode: 0o120777},
        }),
    });
    assertEq(symHelper.ok, false, 'Symlinked daemon-ctl helper rejected');

    // ONLY verified root-owned, non-symlink, non-group/world-writable, executable helper is allowed
    const goodHelper = installMod.buildDaemonInstallPlan({
        homeDir: HOME,
        lstatFn: makeStats({
            [installMod.ROOT_DAEMON_CTL]: {exists: true, isSymlink: false, isDir: false, isRegular: true, uid: 0, mode: 0o100755},
        }),
    });
    assert(goodHelper.ok && goodHelper.mode === 'helper', 'Trusted root helper authorized');
    assertEq(goodHelper.argv[0], '/usr/bin/pkexec', 'Uses absolute /usr/bin/pkexec');
    assertEq(goodHelper.argv[1], installMod.ROOT_DAEMON_CTL, 'Invokes root helper');
});

// =========================================================================
// 4. Socket Env Var, Bounded Frames & Zero Mutation Replay (R2-08, AC-UI-5)
// =========================================================================
await runTest('resolveSocketPath checks AI_CONTROL_SOCK before AI_CONTROL_SOCKET', () => {
    const p1 = ipcMod.resolveSocketPath(
        k => ({AI_CONTROL_SOCK: '/tmp/a.sock', AI_CONTROL_SOCKET: '/tmp/b.sock'}[k] || null),
        p => p === '/tmp/a.sock'
    );
    assertEq(p1, '/tmp/a.sock', 'AI_CONTROL_SOCK takes precedence');

    const p2 = ipcMod.resolveSocketPath(
        k => ({AI_CONTROL_SOCKET: '/tmp/b.sock'}[k] || null),
        p => p === '/tmp/b.sock'
    );
    assertEq(p2, '/tmp/b.sock', 'Falls back to AI_CONTROL_SOCKET');
});

await runTest('Mutation safety: lost reply, malformed reply & onSnapshot render throw each execute at most 1 mutation (R2-08)', async () => {
    const runSocketCase = async ({mode, onSnapshotThrows = false}) => {
        const tmpDir = GLib.dir_make_tmp('ac-unit-sock-XXXXXX');
        const sockPath = `${tmpDir}/daemon.sock`;
        const cliLog = `${tmpDir}/cli.log`;
        const fakeCli = `${tmpDir}/fake-cli.sh`;
        GLib.file_set_contents(fakeCli, `#!/bin/sh\necho "$*" >> "${cliLog}"\necho '{"ok":true,"daemon_connected":true,"read_only":false,"fans":[],"power":{"uncapped":true}}'\n`);
        GLib.chmod(fakeCli, 0o755);

        const receivedCmds = [];
        const listener = new Gio.SocketService();
        listener.add_address(Gio.UnixSocketAddress.new(sockPath), Gio.SocketType.STREAM, Gio.SocketProtocol.DEFAULT, null);
        const enc = new TextEncoder();
        const dec = new TextDecoder();

        listener.connect('incoming', (_svc, conn) => {
            const dis = new Gio.DataInputStream({base_stream: conn.get_input_stream()});
            dis.read_line_async(GLib.PRIORITY_DEFAULT, null, (s, res) => {
                try {
                    const [bytes] = s.read_line_finish(res);
                    if (!bytes) {
                        conn.close(null);
                        return;
                    }
                    const req = JSON.parse(dec.decode(bytes));
                    receivedCmds.push(req.cmd);
                    if (req.cmd === 'uncap_max_watts') {
                        if (mode === 'drop') {
                            conn.close(null);
                        } else if (mode === 'malformed') {
                            conn.get_output_stream().write_all(enc.encode('{not-valid-json\n'), null);
                            conn.close(null);
                        } else if (mode === 'ok') {
                            const okFrame = '{"ok":true,"daemon_connected":true,"read_only":false,"fans":[],"power":{"uncapped":true,"cpu_uncapped":true}}\n';
                            conn.get_output_stream().write_all(enc.encode(okFrame), null);
                            conn.close(null);
                        }
                    } else if (req.cmd === 'get_state') {
                        const reply = enc.encode('{"ok":true,"daemon_connected":true,"read_only":false,"fans":[],"power":{"uncapped":true,"cpu_uncapped":true}}\n');
                        conn.get_output_stream().write_all(reply, null);
                        conn.close(null);
                    }
                } catch {
                    try { conn.close(null); } catch {}
                }
            });
            return true;
        });
        listener.start();

        let reconciledSnap = null;
        const client = createHardwareClient({
            ipcMod,
            installMod,
            hwBin: fakeCli,
            getenv: k => (k === 'AI_CONTROL_SOCK' ? sockPath : null),
            onSnapshot: s => {
                reconciledSnap = s;
                if (onSnapshotThrows)
                    throw new Error('Synthetic UI render crash');
            },
        });

        let caught = null;
        try {
            await client.runHwCmd(['uncap']);
        } catch (e) {
            caught = e;
        }

        // CRITICAL (R2-08): check CLI canary BEFORE deleting temp files!
        const cliInvoked = GLib.file_test(cliLog, GLib.FileTest.EXISTS);
        const timersLeft = client.pendingTimerCount;
        client.destroy();
        const timersAfterDestroy = client.pendingTimerCount;
        const cancelsAfterDestroy = client.pendingCancellableCount;
        listener.stop();
        listener.close();
        try { GLib.unlink(sockPath); } catch {}
        try { GLib.unlink(fakeCli); } catch {}
        try { GLib.unlink(cliLog); } catch {}
        try { GLib.rmdir(tmpDir); } catch {}

        return {caught, receivedCmds, cliInvoked, reconciledSnap, timersLeft, timersAfterDestroy, cancelsAfterDestroy};
    };

    // Case A: Lost reply after send -> 1 mutation, 1 get_state, 0 CLI
    const dropRes = await runSocketCase({mode: 'drop'});
    assert(dropRes.caught !== null && dropRes.caught.ambiguous === true, `Drop expected ambiguous error, got: ${dropRes.caught}`);
    assertEq(dropRes.receivedCmds.filter(c => c === 'uncap_max_watts').length, 1, 'Drop: mutation sent once');
    assertEq(dropRes.receivedCmds.filter(c => c === 'get_state').length, 1, 'Drop: 1 get_state reconciliation');
    assertEq(dropRes.cliInvoked, false, 'Drop: CLI canary must NOT exist');
    assert(dropRes.reconciledSnap?.power?.uncapped === true, 'Drop: reconciled snapshot applied');
    assertEq(dropRes.timersAfterDestroy, 0, 'Drop: 0 timers leaked');
    assertEq(dropRes.cancelsAfterDestroy, 0, 'Drop: 0 cancellables leaked');

    // Case B: Malformed reply after send -> 1 mutation, 1 get_state, 0 CLI
    const badRes = await runSocketCase({mode: 'malformed'});
    assert(badRes.caught !== null && badRes.caught.ambiguous === true, `Malformed expected ambiguous error, got: ${badRes.caught}`);
    assertEq(badRes.receivedCmds.filter(c => c === 'uncap_max_watts').length, 1, 'Malformed: mutation sent once');
    assertEq(badRes.receivedCmds.filter(c => c === 'get_state').length, 1, 'Malformed: 1 get_state reconciliation');
    assertEq(badRes.cliInvoked, false, 'Malformed: CLI canary must NOT exist');

    // Case C: Confirmed reply + onSnapshot throws -> 1 mutation, 0 get_state, 0 CLI, original render error propagated!
    const renderErrRes = await runSocketCase({mode: 'ok', onSnapshotThrows: true});
    assert(renderErrRes.caught !== null && renderErrRes.caught.message === 'Synthetic UI render crash',
        `Render throw must propagate original error, got: ${renderErrRes.caught}`);
    assertEq(renderErrRes.receivedCmds.filter(c => c === 'uncap_max_watts').length, 1, 'Render throw: mutation sent EXACTLY once');
    assertEq(renderErrRes.receivedCmds.filter(c => c === 'get_state').length, 0, 'Render throw: no unnecessary reconciliation');
    assertEq(renderErrRes.cliInvoked, false, 'Render throw: CLI fallback MUST NOT replay confirmed mutation');
});

await runTest('BoundedLineReader & BoundedStreamReader use O(N) chunk accumulation for 2 MiB frames & reject oversized/EOF (R7-08)', async () => {
    const enc = new TextEncoder();
    const big = Gio.MemoryInputStream.new_from_bytes(new GLib.Bytes(enc.encode('x'.repeat(200) + '\n')));
    const r1 = new ipcMod.BoundedLineReader(big, 64);
    let err1 = null;
    try { await r1.readLineAsync(null); } catch (e) { err1 = e; }
    assert(err1 && err1.message.includes('exceeded 64 byte limit'), `Expected size error, got: ${err1}`);

    const trunc = Gio.MemoryInputStream.new_from_bytes(new GLib.Bytes(enc.encode('{"ok":true')));
    const r2 = new ipcMod.BoundedLineReader(trunc, 256, {requireNewline: true});
    let err2 = null;
    try { await r2.readLineAsync(null); } catch (e) { err2 = e; }
    assert(err2 && err2.message.includes('Truncated IPC frame'), `Expected EOF error, got: ${err2}`);

    // Chunked mock Gio input stream delivering fixed-size chunks to verify O(N) performance on 2 MiB frame!
    const makeChunkedStream = (bytes, chunkSize) => {
        let off = 0;
        let reads = 0;
        return {
            get readCount() { return reads; },
            read_bytes_async(count, _prio, _canc, cb) {
                reads++;
                const n = Math.min(count, chunkSize, bytes.length - off);
                const slice = n > 0 ? bytes.subarray(off, off + n) : new Uint8Array(0);
                off += n;
                const gb = new GLib.Bytes(slice);
                GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
                    cb(this, gb);
                    return GLib.SOURCE_REMOVE;
                });
            },
            read_bytes_finish(res) { return res; },
        };
    };

    // 2 MiB exact frame arriving in 16 KiB chunks (128+ chunks) through BoundedStreamReader
    const twoMiB = 2 * 1024 * 1024;
    const payload = new Uint8Array(twoMiB + 1);
    payload.fill(0x61, 0, twoMiB); // 'a' * 2 MiB
    payload[twoMiB] = 0x0a; // '\n'
    const stream2m = makeChunkedStream(payload, 16384);
    const t0 = GLib.get_monotonic_time();
    const r2m = new BoundedStreamReader(stream2m, twoMiB);
    const line2m = await r2m.readLineAsync(null);
    const elapsedMs = (GLib.get_monotonic_time() - t0) / 1000;
    assertEq(line2m.length, twoMiB, 'R7-08: 2 MiB chunked frame decoded cleanly');
    assert(stream2m.readCount >= 128, `R7-08: Expected >= 128 chunk reads, got ${stream2m.readCount}`);
    assert(elapsedMs < 1500, `R7-08: 2 MiB O(N) read should complete rapidly, took ${elapsedMs.toFixed(1)}ms`);
    assertEq(await r2m.readLineAsync(null), null, 'R7-08: Clean EOF after 2 MiB frame');

    // 2 MiB + 1 bytes MUST reject immediately without buffering past limit
    const overPayload = new Uint8Array(twoMiB + 2);
    overPayload.fill(0x62, 0, twoMiB + 1);
    overPayload[twoMiB + 1] = 0x0a;
    const rOver = new BoundedStreamReader(makeChunkedStream(overPayload, 16384), twoMiB);
    let overErr = null;
    try { await rOver.readLineAsync(null); } catch (e) { overErr = e; }
    assert(overErr && overErr.message.includes(`exceeded ${twoMiB} byte limit`), `R7-08: Expected 2 MiB limit rejection, got: ${overErr}`);

    // Multi-line burst inside one chunk + 512 KiB chunked frame on BoundedLineReader
    const burst = enc.encode('{"a":1}\r\n{"b":2}\n{"c":3}\n');
    const rBurst = new ipcMod.BoundedLineReader(makeChunkedStream(burst, 4096), 512);
    assertEq(await rBurst.readLineAsync(null), '{"a":1}', 'R7-08: Multi-line burst line 1 (CRLF stripped)');
    assertEq(await rBurst.readLineAsync(null), '{"b":2}', 'R7-08: Multi-line burst line 2');
    assertEq(await rBurst.readLineAsync(null), '{"c":3}', 'R7-08: Multi-line burst line 3');
    assertEq(await rBurst.readLineAsync(null), null, 'R7-08: Multi-line burst EOF');

    const halfMiB = 512 * 1024;
    const ipcPayload = new Uint8Array(halfMiB + 1);
    ipcPayload.fill(0x63, 0, halfMiB);
    ipcPayload[halfMiB] = 0x0a;
    const rIpc = new ipcMod.BoundedLineReader(makeChunkedStream(ipcPayload, 8192), halfMiB);
    const ipcLine = await rIpc.readLineAsync(null);
    assertEq(ipcLine.length, halfMiB, 'R7-08: BoundedLineReader handles 512 KiB chunked frame in O(N)');
});

// =========================================================================
// 5. Updater Stream Contract & Cooperative Teardown (R2-09, AC-R2-2, R2-14)
// =========================================================================
await runTest('UpdaterStream enforces Frame-0 selection binding & all 7 Astra R2-09 truth-table cases (R2-09, AC-R2-2)', async () => {
    const tmpDir = GLib.dir_make_tmp('ac-unit-upd-XXXXXX');
    const runScript = async (body, extraArgs = null) => {
        const script = `${tmpDir}/upd-${Math.random().toString(36).slice(2)}.sh`;
        GLib.file_set_contents(script, `#!/bin/sh\n${body}\n`);
        GLib.chmod(script, 0o755);
        const progressFrames = [];
        const res = await new Promise(resolve => {
            const client = createUpdaterStreamClient({
                updaterBin: script,
                onProgress: (frame, complete) => progressFrames.push({frame, complete}),
                onFinish: out => {
                    client.destroy();
                    try { GLib.unlink(script); } catch {}
                    resolve(out);
                },
            });
            client.start(extraArgs);
        });
        return {...res, progressFrames};
    };

    const locked = await runScript('exit 3');
    assert(!locked.ok && locked.error.includes('already running'), `Lock conflict: ${JSON.stringify(locked)}`);

    const empty = await runScript('exit 0');
    assert(!empty.ok && empty.error.includes('no output'), `Empty output: ${JSON.stringify(empty)}`);

    const malformed = await runScript('echo "not-json {{{" ; exit 0');
    assert(!malformed.ok && malformed.error.includes('malformed'), `Malformed JSON: ${JSON.stringify(malformed)}`);

    const badSchema = await runScript('echo \'{"schema_version":2,"pending":[],"results":[]}\' ; exit 0');
    assert(!badSchema.ok, `Unsupported schema_version must fail: ${JSON.stringify(badSchema)}`);

    const incomplete = await runScript('echo \'{"schema_version":1,"pending":["dnf"],"results":[]}\' ; exit 0');
    assert(!incomplete.ok && incomplete.error.includes('before completing'), `Incomplete stream: ${JSON.stringify(incomplete)}`);

    // Build realistic 37-task dashboard selection matching Rust registry
    const fullTasks37 = [
        makeTask('dnf', 'system', 'DNF', 'UP_TO_DATE'),
        makeTask('needs-restarting', 'system', 'Reboot', 'UP_TO_DATE'),
        makeTask('akmods', 'drivers', 'Akmods', 'UP_TO_DATE'),
        makeTask('displaylink', 'drivers', 'DisplayLink', 'UP_TO_DATE'),
        makeTask('fwupd', 'drivers', 'Firmware', 'UP_TO_DATE'),
        makeTask('claude-desktop', 'apps-rpm', 'Claude Desktop', 'UP_TO_DATE'),
        makeTask('flatpak-system', 'flatpak', 'Flatpak Sys', 'UP_TO_DATE'),
        makeTask('flatpak-user', 'flatpak', 'Flatpak User', 'UP_TO_DATE'),
        makeTask('gnome-extensions', 'desktop', 'EGO', 'UP_TO_DATE'),
        makeTask('rustup', 'runtimes', 'Rustup', 'UP_TO_DATE'),
        makeTask('cargo-deny', 'runtimes', 'cargo-deny', 'UP_TO_DATE'),
        makeTask('kani', 'runtimes', 'Kani', 'UP_TO_DATE'),
        makeTask('verus', 'runtimes', 'Verus', 'UP_TO_DATE'),
        makeTask('nodejs', 'runtimes', 'Node', 'UP_TO_DATE'),
        makeTask('uv-python', 'runtimes', 'uv', 'UP_TO_DATE'),
        makeTask('aws-cli', 'clis', 'AWS', 'UP_TO_DATE'),
        makeTask('gcloud', 'clis', 'GCloud', 'UP_TO_DATE'),
        makeTask('gh', 'clis', 'gh', 'UP_TO_DATE'),
        makeTask('android-sdk', 'clis', 'Android', 'UP_TO_DATE'),
        makeTask('claude', 'ai-tools', 'Claude', 'UP_TO_DATE'),
        makeTask('codex', 'ai-tools', 'Codex', 'UP_TO_DATE'),
        makeTask('agy', 'ai-tools', 'agy', 'UP_TO_DATE'),
        makeTask('antigravity-ide', 'ai-tools', 'IDE', 'UP_TO_DATE'),
        makeTask('ai-memory', 'ai-tools', 'ai-memory', 'UP_TO_DATE'),
        makeTask('rex', 'ai-tools', 'Rex', 'UP_TO_DATE'),
        makeTask('rex-rune', 'ai-tools', 'Rune', 'UP_TO_DATE'),
        makeTask('signal', 'apps-manual', 'Signal', 'UP_TO_DATE'),
        makeTask('postman', 'apps-manual', 'Postman', 'UP_TO_DATE'),
        makeTask('kitty', 'apps-manual', 'Kitty', 'UP_TO_DATE'),
        makeTask('git-repos', 'code', 'Repos', 'UP_TO_DATE'),
        makeTask('ai-skills', 'code', 'Skills', 'UP_TO_DATE'),
        makeTask('ai-tracker', 'code', 'Tracker', 'UP_TO_DATE'),
        makeTask('clean-system', 'cleanup-safe', 'Clean Sys', 'UP_TO_DATE'),
        makeTask('clean-podman', 'cleanup-safe', 'Clean Podman', 'UP_TO_DATE'),
        makeTask('clean-versions', 'cleanup-safe', 'Clean Ver', 'UP_TO_DATE'),
        makeTask('clean-safe-caches', 'cleanup-safe', 'Clean Safe', 'UP_TO_DATE'),
        makeTask('clean-deep', 'cleanup-deep', 'Clean Deep', 'UP_TO_DATE'),
    ];
    const ids37 = fullTasks37.map(t => t.id);
    const frame0 = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: ids37,
        pending: ids37,
        results: [],
    };
    const emitStream = (f0, fTerm) =>
        `printf '%s\\n%s\\n' '${JSON.stringify(f0)}' '${JSON.stringify(fTerm)}' ; exit 0`;

    // Row 1: Complete 37-task report -> ok=true, isFullReport=true
    const complete37 = makeReport(fullTasks37);
    assertEq(isFullDashboardReport(complete37, ids37), true, 'Row 1: complete 37-task report accepted');
    const r1 = await runScript(emitStream(frame0, complete37));
    assert(r1.ok && r1.isFullReport === true, `Row 1 failed: ${JSON.stringify(r1)}`);

    // Row 2: Explicit is_subset_run: true -> isFullReport=false (cache never replaced)
    const explicitSubset = {
        schema_version: 1,
        is_subset_run: true,
        requested_task_ids: ['dnf', 'clean-deep'],
        pending: [],
        results: [makeTask('dnf', 'system', 'DNF', 'UP_TO_DATE'), makeTask('clean-deep', 'cleanup-deep', 'Deep', 'UP_TO_DATE')],
    };
    assertEq(isFullDashboardReport(explicitSubset), false, 'Row 2: explicit is_subset_run rejected as full report');
    const r2 = await runScript(`printf '%s\\n' '${JSON.stringify(explicitSubset)}' ; exit 0`);
    assert(r2.ok && r2.isFullReport === false, `Row 2 failed: ${JSON.stringify(r2)}`);

    // Row 3: One missing requested task -> ok=false, isFullReport=false, NEVER emitted to onProgress as complete!
    const missingOne = makeReport(fullTasks37.slice(0, 36), {requested_task_ids: ids37});
    const r3 = await runScript(emitStream(frame0, missingOne));
    assertEq(r3.ok, false, 'Row 3: missing requested task MUST fail');
    assertEq(r3.isFullReport, false, 'Row 3: isFullReport must be false');
    assert(!r3.progressFrames.some(p => p.complete), 'Row 3: invalid terminal frame must not flash to onProgress');

    // Row 4: Duplicate result added -> ok=false, isFullReport=false
    const dupTask = makeReport([...fullTasks37, makeTask('dnf', 'system', 'DNF dup', 'UP_TO_DATE')], {requested_task_ids: ids37});
    assertEq(isFullDashboardReport(dupTask, ids37), false, 'Row 4: duplicate result rejected');
    const r4 = await runScript(emitStream(frame0, dupTask));
    assertEq(r4.ok, false, 'Row 4: duplicate result MUST fail');
    assertEq(r4.isFullReport, false, 'Row 4: duplicate isFullReport=false');

    // Row 5: Unexpected task added -> ok=false, isFullReport=false
    const unexpected = makeReport([...fullTasks37, makeTask('rogue-task', 'system', 'Rogue', 'UP_TO_DATE')], {requested_task_ids: ids37});
    assertEq(isFullDashboardReport(unexpected, ids37), false, 'Row 5: unexpected task rejected');
    const r5 = await runScript(emitStream(frame0, unexpected));
    assertEq(r5.ok, false, 'Row 5: unexpected task MUST fail');
    assertEq(r5.isFullReport, false, 'Row 5: unexpected isFullReport=false');

    // Row 6: Requested selection silently reduced to 4 tasks after 37-task Frame 0 -> ok=false, isFullReport=false
    const fourTasks = [fullTasks37[0], fullTasks37[19], fullTasks37[29], fullTasks37[36]];
    const reduced4 = makeReport(fourTasks, {requested_task_ids: fourTasks.map(t => t.id)});
    assertEq(isFullDashboardReport(reduced4, ids37), false, 'Row 6: reduced 4-task selection rejected against Frame 0');
    assertEq(isFullDashboardReport(reduced4), false, 'Row 6: standalone 4-task report rejected (< MIN_FULL_DASHBOARD_TASKS)');
    const r6 = await runScript(emitStream(frame0, reduced4));
    assertEq(r6.ok, false, 'Row 6: reduced selection MUST fail');
    assertEq(r6.isFullReport, false, 'Row 6: reduced isFullReport=false');

    // Row 7: 4 tasks without requested_task_ids -> ok=false, isFullReport=false
    const fourNoReq = {schema_version: 1, is_subset_run: false, pending: [], results: fourTasks};
    assertEq(isFullDashboardReport(fourNoReq), false, 'Row 7: 4 tasks without requested_task_ids rejected');
    const r7 = await runScript(emitStream(frame0, fourNoReq));
    assertEq(r7.ok, false, 'Row 7: 4 tasks without requested IDs MUST fail');
    assertEq(r7.isFullReport, false, 'Row 7: isFullReport=false');

    // R4-05 Adversarial Row A: Valid 37-task Frame 0 -> 10-task terminal (even with multi-layer + cleanup!) -> REJECTED!
    const tenTasks = [...fullTasks37.slice(0, 9), fullTasks37[36]];
    const tenIds = tenTasks.map(t => t.id);
    const term10 = makeReport(tenTasks, {requested_task_ids: tenIds});
    const rAdvA = await runScript(emitStream(frame0, term10));
    assertEq(rAdvA.ok, false, 'R4-05 A: 37-task Frame 0 -> 10-task terminal MUST fail');
    assertEq(rAdvA.isFullReport, false, 'R4-05 A: isFullReport=false');

    // R4-05 Adversarial Row B: Duplicate Frame 0 requested_task_ids -> 10-task terminal -> REJECTED immediately!
    const dupFrame0 = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: [...ids37, ids37[0]],
        pending: ids37,
        results: [],
    };
    const rAdvB = await runScript(emitStream(dupFrame0, term10));
    assertEq(rAdvB.ok, false, 'R4-05 B: duplicate Frame 0 requested_task_ids MUST reject immediately (no fallback to 10-task floor)');
    assertEq(rAdvB.isFullReport, false, 'R4-05 B: isFullReport=false');

    // R4-05 Adversarial Row C: 37 pending tasks with 10 declared requested_task_ids -> matching 10-task terminal -> REJECTED!
    const mismatchFrame0 = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: tenIds,
        pending: ids37,
        results: [],
    };
    const rAdvC = await runScript(emitStream(mismatchFrame0, term10));
    assertEq(rAdvC.ok, false, 'R4-05 C: 37 pending vs 10 declared requested_task_ids MUST fail immediately');
    assertEq(rAdvC.isFullReport, false, 'R4-05 C: isFullReport=false');

    // R4-05 Adversarial Row D: Complete 37-task terminal frame MISSING requested_task_ids -> REJECTED!
    const complete37NoReq = {
        schema_version: 1,
        is_subset_run: false,
        pending: [],
        results: fullTasks37,
    };
    assertEq(isFullDashboardReport(complete37NoReq), false, 'R4-05 D: terminal missing requested_task_ids rejected standalone');
    assertEq(isFullDashboardReport(complete37NoReq, ids37), false, 'R4-05 D: terminal missing requested_task_ids rejected against Frame 0');
    const rAdvD = await runScript(emitStream(frame0, complete37NoReq));
    assertEq(rAdvD.ok, false, 'R4-05 D: complete terminal missing requested_task_ids MUST fail');
    assertEq(rAdvD.isFullReport, false, 'R4-05 D: isFullReport=false');

    // R5-05 Bypass 1: Invalid JSON first nonempty record -> later valid 10-task terminal -> REJECTED!
    const rBypass1 = await runScript(`printf '%s\\n%s\\n' 'not-json {{{ broken' '${JSON.stringify(term10)}' ; exit 0`);
    assertEq(rBypass1.ok, false, 'R5-05 1: Invalid JSON first nonempty record MUST permanently reject run');
    assertEq(rBypass1.isFullReport, false, 'R5-05 1: isFullReport=false');

    // R5-05 Bypass 2: Initial JSON frame missing `results` -> later valid 10-task terminal -> REJECTED!
    const missingResultsFrame0 = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: ids37,
        pending: ids37,
    };
    const rBypass2 = await runScript(emitStream(missingResultsFrame0, term10));
    assertEq(rBypass2.ok, false, 'R5-05 2: Initial frame missing results MUST permanently reject run');
    assertEq(rBypass2.isFullReport, false, 'R5-05 2: isFullReport=false');

    // R5-05 Bypass 3: Initial subset declaration (is_subset_run: true) -> terminal claiming is_subset_run: false -> REJECTED!
    const subsetFrame0 = {
        schema_version: 1,
        is_subset_run: true,
        requested_task_ids: tenIds,
        pending: tenIds,
        results: [],
    };
    const rBypass3 = await runScript(emitStream(subsetFrame0, term10));
    assertEq(rBypass3.ok, false, 'R5-05 3: Initial subset declaration MUST forbid promotion to full dashboard report');
    assertEq(rBypass3.isFullReport, false, 'R5-05 3: isFullReport=false');

    // R6-05 Bypass 1: Non-boolean is_subset_run: "true" (string) on initial record -> later valid full terminal -> REJECTED!
    assertEq(validateUpdaterReport({schema_version: 1, is_subset_run: 'true', pending: [], results: []}), false,
        'R6-05: validateUpdaterReport must reject string is_subset_run');
    assertEq(validateUpdaterReport({schema_version: 1, is_subset_run: 1, pending: [], results: []}), false,
        'R6-05: validateUpdaterReport must reject numeric is_subset_run');
    assertEq(validateUpdaterReport({schema_version: 1, is_subset_run: null, pending: [], results: []}), false,
        'R6-05: validateUpdaterReport must reject null is_subset_run');
    const stringSubsetFrame0 = {
        schema_version: 1,
        is_subset_run: 'true',
        requested_task_ids: ids37,
        pending: ids37,
        results: [],
    };
    const rR6Bypass1 = await runScript(emitStream(stringSubsetFrame0, complete37));
    assertEq(rR6Bypass1.ok, false, 'R6-05 1: Non-boolean is_subset_run: "true" on initial frame MUST reject run');
    assertEq(rR6Bypass1.isFullReport, false, 'R6-05 1: isFullReport=false');

    // R6-05 Bypass 2: Boolean subset (is_subset_run: true) with duplicate initial pending IDs -> REJECTED!
    const dupSubsetFrame0 = {
        schema_version: 1,
        is_subset_run: true,
        pending: ['dnf', 'dnf', 'clean-deep'],
        results: [],
    };
    const rR6Bypass2 = await runScript(emitStream(dupSubsetFrame0, explicitSubset));
    assertEq(rR6Bypass2.ok, false, 'R6-05 2: Boolean subset with duplicate initial pending IDs MUST reject run');
    assertEq(rR6Bypass2.isFullReport, false, 'R6-05 2: isFullReport=false');

    // R6-05 Consistency: Boolean subset with valid unique initial pending IDs dropping a task on terminal -> REJECTED!
    const validSubsetFrame0 = {
        schema_version: 1,
        is_subset_run: true,
        requested_task_ids: ['dnf', 'clean-deep'],
        pending: ['dnf', 'clean-deep'],
        results: [],
    };
    const droppedSubsetTerm = {
        schema_version: 1,
        is_subset_run: true,
        requested_task_ids: ['dnf'],
        pending: [],
        results: [makeTask('dnf', 'system', 'DNF', 'UP_TO_DATE')],
    };
    const rR6Drop = await runScript(emitStream(validSubsetFrame0, droppedSubsetTerm));
    assertEq(rR6Drop.ok, false, 'R6-05: Subset terminal dropping an initially bound task MUST fail');
    assertEq(rR6Drop.isFullReport, false, 'R6-05: dropped subset isFullReport=false');

    // R6-05: Non-boolean is_subset_run on terminal frame -> REJECTED!
    const badTermSubset = {...complete37, is_subset_run: 'false'};
    const rR6BadTerm = await runScript(emitStream(frame0, badTermSubset));
    assertEq(rR6BadTerm.ok, false, 'R6-05: Non-boolean is_subset_run on terminal frame MUST fail');
    assertEq(rR6BadTerm.isFullReport, false, 'R6-05: bad terminal isFullReport=false');

    // R7-05 Sequence 1: Initial -> mismatched terminal -> valid terminal -> REJECTED (cannot rescue!)
    const emitLines = (...lines) =>
        `printf '%s\\n' ${lines.map(l => `'${typeof l === 'string' ? l : JSON.stringify(l)}'`).join(' ')} ; exit 0`;
    const r705Seq1 = await runScript(emitLines(frame0, missingOne, complete37));
    assertEq(r705Seq1.ok, false, 'R7-05 Seq 1: Initial -> mismatched terminal -> valid terminal MUST fail');
    assertEq(r705Seq1.isFullReport, false, 'R7-05 Seq 1: isFullReport=false');

    // R7-05 Sequence 2: Initial -> valid terminal -> malformed JSON -> REJECTED!
    const r705Seq2 = await runScript(emitLines(frame0, complete37, 'not-json {{{ trailing'));
    assertEq(r705Seq2.ok, false, 'R7-05 Seq 2: Initial -> valid terminal -> malformed JSON MUST fail');
    assertEq(r705Seq2.isFullReport, false, 'R7-05 Seq 2: isFullReport=false');

    // R7-05 Sequence 3: Initial -> valid terminal -> pending frame -> REJECTED (and no post-terminal onProgress)!
    const trailingPending = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: ids37,
        pending: [ids37[0]],
        results: fullTasks37.slice(1),
    };
    const r705Seq3 = await runScript(emitLines(frame0, complete37, trailingPending));
    assertEq(r705Seq3.ok, false, 'R7-05 Seq 3: Initial -> valid terminal -> pending frame MUST fail');
    assertEq(r705Seq3.isFullReport, false, 'R7-05 Seq 3: isFullReport=false');
    assertEq(r705Seq3.progressFrames.length, 1, 'R7-05 Seq 3: Trailing pending frame after terminal must not invoke onProgress');

    // R7-05 Sequence 4: Initial -> changed intermediate selection -> valid terminal -> REJECTED!
    const alteredMid = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: tenIds,
        pending: tenIds.slice(1),
        results: [tenTasks[0]],
    };
    const r705Seq4 = await runScript(emitLines(frame0, alteredMid, complete37));
    assertEq(r705Seq4.ok, false, 'R7-05 Seq 4: Initial -> changed intermediate selection -> valid terminal MUST fail');
    assertEq(r705Seq4.isFullReport, false, 'R7-05 Seq 4: isFullReport=false');

    // R7-05 Bonus: Initial -> valid terminal -> valid terminal (duplicate terminal) -> REJECTED!
    const r705DupTerm = await runScript(emitLines(frame0, complete37, complete37));
    assertEq(r705DupTerm.ok, false, 'R7-05: Duplicate valid terminal records MUST fail');
    assertEq(r705DupTerm.isFullReport, false, 'R7-05: Duplicate terminal isFullReport=false');

    // R8-05 Sequence 1: Initial 37 declared IDs -> Intermediate requested_task_ids: null -> Terminal 37 IDs -> REJECTED!
    const midNullReq = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: null,
        pending: ids37.slice(1),
        results: [fullTasks37[0]],
    };
    const r805Null = await runScript(emitLines(frame0, midNullReq, complete37));
    assertEq(r805Null.ok, false, 'R8-05 Seq 1: Intermediate requested_task_ids: null MUST reject stream');
    assertEq(r805Null.isFullReport, false, 'R8-05 Seq 1: isFullReport=false');

    // R8-05 Sequence 2: Initial 37 declared IDs -> Intermediate requested_task_ids omitted -> Terminal 37 IDs -> REJECTED!
    const midOmittedReq = {
        schema_version: 1,
        is_subset_run: false,
        pending: ids37.slice(1),
        results: [fullTasks37[0]],
    };
    const r805Omitted = await runScript(emitLines(frame0, midOmittedReq, complete37));
    assertEq(r805Omitted.ok, false, 'R8-05 Seq 2: Intermediate omitting bound requested_task_ids MUST reject stream');
    assertEq(r805Omitted.isFullReport, false, 'R8-05 Seq 2: isFullReport=false');

    // R8-05 Positive control: Initial 37 declared IDs -> Intermediate WITH matching 37 IDs -> Terminal 37 IDs -> ACCEPTED!
    const midValidReq = {
        schema_version: 1,
        is_subset_run: false,
        requested_task_ids: ids37,
        pending: ids37.slice(1),
        results: [fullTasks37[0]],
    };
    const r805Valid = await runScript(emitLines(frame0, midValidReq, complete37));
    assertEq(r805Valid.ok, true, 'R8-05 positive: Consistent requested_task_ids across all frames succeeds');
    assertEq(r805Valid.isFullReport, true, 'R8-05 positive: isFullReport=true');

    // R21-05: Malformed non-array task.notes (string / object / non-string element) MUST be rejected by isFullDashboardReport & stream!
    const badStrNotesTasks = tenTasks.map((t, i) => (i === 0 ? {...t, notes: 'Clean.'} : t));
    const badStrNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: badStrNotesTasks};
    const badObjNotesTasks = tenTasks.map((t, i) => (i === 0 ? {...t, notes: {msg: 'Clean.'}} : t));
    const badObjNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: badObjNotesTasks};
    const badElemNotesTasks = tenTasks.map((t, i) => (i === 0 ? {...t, notes: ['ok', 42]} : t));
    const badElemNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: badElemNotesTasks};
    const badNullNotesTasks = tenTasks.map((t, i) => (i === 0 ? {...t, notes: null} : t));
    const badNullNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: badNullNotesTasks};
    const validOmittedNotesTasks = tenTasks.map((t, i) => {
        if (i !== 0) return t;
        const copy = {...t};
        delete copy.notes;
        return copy;
    });
    const validOmittedNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: validOmittedNotesTasks};
    const validArrNotesRep = {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: [], results: tenTasks.map((t, i) => (i === 0 ? {...t, notes: ['ok']} : t))};
    assertEq(isFullDashboardReport(badStrNotesRep), false, 'R21-05: notes: "Clean." rejected by isFullDashboardReport');
    assertEq(isFullDashboardReport(badObjNotesRep), false, 'R21-05: notes: {msg: "Clean."} rejected by isFullDashboardReport');
    assertEq(isFullDashboardReport(badElemNotesRep), false, 'R21-05: notes: ["ok", 42] rejected by isFullDashboardReport');
    assertEq(isFullDashboardReport(badNullNotesRep), false, 'R22-05: explicit notes: null rejected by isFullDashboardReport');
    assertEq(isFullDashboardReport(validOmittedNotesRep), true, 'R22-05 positive: omitted notes accepted by isFullDashboardReport');
    assertEq(isFullDashboardReport(validArrNotesRep), true, 'R22-05 positive: notes: ["ok"] accepted by isFullDashboardReport');

    const badNotesStream = await runScript(emitLines(
        {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: tenIds, results: []},
        badStrNotesRep
    ));
    assertEq(badNotesStream.ok, false, 'R21-05: Stream with malformed string task.notes rejects cleanly so prior cache is preserved');
    assertEq(badNotesStream.isFullReport, false, 'R21-05: Stream with malformed notes sets isFullReport=false');

    const nullNotesStream = await runScript(emitLines(
        {schema_version: 1, is_subset_run: false, requested_task_ids: tenIds, pending: tenIds, results: []},
        badNullNotesRep
    ));
    assertEq(nullNotesStream.ok, false, 'R22-05: Stream with explicit notes: null rejects cleanly so prior cache is preserved');
    assertEq(nullNotesStream.isFullReport, false, 'R22-05: Stream with notes: null sets isFullReport=false');

    try { GLib.rmdir(tmpDir); } catch {}
});

await runTest('UpdaterStream destroy() preserves cooperative SIGTERM grace period & fires 0 post-destroy UI callbacks (R2-14)', async () => {
    const makeMockProc = ({exitOnTerm = true} = {}) => {
        const events = [];
        let waitCb = null;
        let exited = false;
        const pipe = Gio.MemoryInputStream.new_from_bytes(new GLib.Bytes(new Uint8Array(0)));
        const finishExit = () => {
            if (exited)
                return;
            exited = true;
            if (waitCb) {
                const cb = waitCb;
                waitCb = null;
                GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
                    cb(proc, {});
                    return GLib.SOURCE_REMOVE;
                });
            }
        };
        const proc = {
            events,
            get_stdout_pipe: () => pipe,
            get_stderr_pipe: () => pipe,
            get_successful: () => false,
            get_exit_status: () => 143,
            send_signal(sig) {
                events.push(`sig:${sig}`);
                if (sig === 15 && exitOnTerm)
                    GLib.timeout_add(GLib.PRIORITY_DEFAULT, 25, () => { finishExit(); return GLib.SOURCE_REMOVE; });
            },
            force_exit() {
                events.push('force_exit');
                finishExit();
            },
            wait_async(_cancel, cb) {
                events.push('wait_async');
                waitCb = cb;
                if (exited)
                    finishExit();
            },
            wait_finish() { return true; },
        };
        return proc;
    };

    // Case A: Cooperative child exits promptly after SIGTERM -> force_exit NEVER called!
    const procA = makeMockProc({exitOnTerm: true});
    let postDestroyCallbacksA = 0;
    let destroyedA = false;
    const clientA = createUpdaterStreamClient({
        updaterBin: '/mock/updater',
        stopGraceMs: 250,
        fileTest: () => true,
        spawnSubprocess: () => procA,
        onProgress: () => { if (destroyedA) postDestroyCallbacksA++; },
        onFinish: () => { if (destroyedA) postDestroyCallbacksA++; },
    });
    clientA.start();
    destroyedA = true;
    clientA.destroy();
    assert(procA.events.includes('sig:15'), `SIGTERM must be sent first: ${JSON.stringify(procA.events)}`);
    assert(!procA.events.includes('force_exit'), `force_exit MUST NOT be called immediately on destroy: ${JSON.stringify(procA.events)}`);
    assertEq(clientA.pendingTimerCount, 0, 'UI client tracks 0 owned timers after destroy');
    await sleepMs(120);
    assert(!procA.events.includes('force_exit'), `Cooperative child must NOT be force_exit'd: ${JSON.stringify(procA.events)}`);
    assertEq(postDestroyCallbacksA, 0, 'Zero post-destroy UI callbacks (Case A)');

    // Case B: Hung child ignores SIGTERM -> grace period elapses THEN force_exit fires!
    const procB = makeMockProc({exitOnTerm: false});
    let postDestroyCallbacksB = 0;
    let destroyedB = false;
    const clientB = createUpdaterStreamClient({
        updaterBin: '/mock/updater',
        stopGraceMs: 120,
        fileTest: () => true,
        spawnSubprocess: () => procB,
        onProgress: () => { if (destroyedB) postDestroyCallbacksB++; },
        onFinish: () => { if (destroyedB) postDestroyCallbacksB++; },
    });
    clientB.start();
    destroyedB = true;
    clientB.destroy();
    assert(procB.events.includes('sig:15'), 'Case B: SIGTERM sent first');
    assert(!procB.events.includes('force_exit'), 'Case B: force_exit NOT called before grace expires');
    await sleepMs(220);
    assert(procB.events.includes('force_exit'), `Case B: force_exit must fire after grace expires: ${JSON.stringify(procB.events)}`);
    assertEq(procB.events.indexOf('sig:15') < procB.events.indexOf('force_exit'), true, 'SIGTERM strictly precedes force_exit');
    assertEq(postDestroyCallbacksB, 0, 'Zero post-destroy UI callbacks (Case B)');

    // Case C: Real cooperative script with grandchild process -> SIGTERM trap reaps grandchild cleanly!
    const tmpDir = GLib.dir_make_tmp('ac-unit-term-XXXXXX');
    const pidFile = `${tmpDir}/grandchild.pid`;
    const termMarker = `${tmpDir}/got-sigterm`;
    const script = `${tmpDir}/coop-updater.sh`;
    GLib.file_set_contents(script, [
        '#!/bin/sh',
        'sleep 30 &',
        'CHILD=$!',
        `echo "$CHILD" > "${pidFile}"`,
        `trap 'echo term > "${termMarker}"; kill -TERM "$CHILD" 2>/dev/null; wait "$CHILD" 2>/dev/null; exit 143' TERM`,
        'wait "$CHILD"',
        '',
    ].join('\n'));
    GLib.chmod(script, 0o755);

    let postDestroyCallbacksC = 0;
    let destroyedC = false;
    const clientC = createUpdaterStreamClient({
        updaterBin: script,
        stopGraceMs: 800,
        onProgress: () => { if (destroyedC) postDestroyCallbacksC++; },
        onFinish: () => { if (destroyedC) postDestroyCallbacksC++; },
    });
    clientC.start();
    for (let i = 0; i < 40 && !GLib.file_test(pidFile, GLib.FileTest.EXISTS); i++)
        await sleepMs(25);
    assert(GLib.file_test(pidFile, GLib.FileTest.EXISTS), 'Case C: grandchild pid recorded');
    const childPid = new TextDecoder().decode(GLib.file_get_contents(pidFile)[1]).trim();
    destroyedC = true;
    clientC.destroy();
    await sleepMs(350);
    assert(GLib.file_test(termMarker, GLib.FileTest.EXISTS), 'Case C: child received cooperative SIGTERM (not immediate SIGKILL)');
    assert(!GLib.file_test(`/proc/${childPid}`, GLib.FileTest.EXISTS), `Case C: grandchild PID ${childPid} must not survive teardown`);
    assertEq(postDestroyCallbacksC, 0, 'Case C: zero post-destroy UI callbacks');
    for (const p of [pidFile, termMarker, script]) {
        try { GLib.unlink(p); } catch {}
    }
    try { GLib.rmdir(tmpDir); } catch {}
});

// =========================================================================
// 6. Real Production DOM Mutation Guards from model/dom-helpers.js (R2-17, AC-SPD-3)
// =========================================================================
await runTest('Production dom-helpers setters produce 0 mutations across 9 identical frames & guard unparented visibility', () => {
    let classWrites = 0;
    let textWrites = 0;
    let labelWrites = 0;
    let visWrites = 0;
    let checkedWrites = 0;
    let pseudoWrites = 0;
    const makeActor = (parent = {}) => {
        let _cls = '';
        let _txt = '';
        let _lbl = '';
        let _vis = true;
        let _chk = false;
        let _ins = false;
        const children = [];
        return {
            get style_class() { return _cls; },
            set style_class(v) { classWrites++; _cls = v; },
            get text() { return _txt; },
            set text(v) { textWrites++; _txt = v; },
            get label() { return _lbl; },
            set label(v) { labelWrites++; _lbl = v; },
            get visible() { return _vis; },
            set visible(v) { visWrites++; _vis = v; },
            get checked() { return _chk; },
            set checked(v) { checkedWrites++; _chk = v; },
            reactive: true,
            can_focus: true,
            get_parent: () => parent,
            get_children: () => children,
            has_style_pseudo_class(p) { return p === 'insensitive' ? _ins : false; },
            change_style_pseudo_class(p, on) { if (p === 'insensitive') { pseudoWrites++; _ins = on; } },
        };
    };

    const card = makeActor({});
    const btn = makeActor({});
    const chip = makeActor({});
    const chipDot = makeActor(chip);
    const chipLbl = makeActor(chip);
    chip.get_children().push(chipDot, chipLbl);

    for (let i = 0; i < 10; i++) {
        setClass(card, 'ac-card ac-upd-hero ac-level-ok');
        setStyleFlag(card, 'ac-flagged', true);
        setText(card, 'All up to date');
        setLabel(btn, 'Apply');
        setVisible(card, true);
        setChecked(btn, true);
        setBtnEnabled(btn, false);
        setChip(chip, 'Current', 'ok');
        if (i === 0)
            classWrites = textWrites = labelWrites = visWrites = checkedWrites = pseudoWrites = 0;
    }
    assertEq(classWrites, 0, 'Zero style_class writes across 9 identical frames');
    assertEq(textWrites, 0, 'Zero text writes across 9 identical frames');
    assertEq(labelWrites, 0, 'Zero label writes across 9 identical frames');
    assertEq(visWrites, 0, 'Zero visible writes across 9 identical frames');
    assertEq(checkedWrites, 0, 'Zero checked writes across 9 identical frames');
    assertEq(pseudoWrites, 0, 'Zero pseudo-class writes across 9 identical frames');
    assertEq(btn.can_focus, false, 'Disabled button has can_focus === false');
    assertEq(btn.has_style_pseudo_class('insensitive'), true, 'Disabled button has :insensitive');

    // Unparented Clutter show_on_set_parent guard: visible=false MUST still write when get_parent() === null!
    const unparented = makeActor(null);
    unparented.visible = false;
    visWrites = 0;
    setVisible(unparented, false);
    assertEq(visWrites, 1, 'Unparented setVisible(false) must write to clear Clutter show_on_set_parent');
});

print(`\nac-unit: ${passed} passed, ${failed} failed`);
if (failed > 0)
    imports.system.exit(1);
