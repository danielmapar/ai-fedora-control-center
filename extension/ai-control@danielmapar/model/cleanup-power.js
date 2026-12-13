// AI Fedora Control Center — Pure Cleanup & Hardware Power Presentation Reducers (zero GI imports).
// Directly unit-testable in standalone GJS (`gjs -m`).

export const CLEAN_ROWS = [
    {id: 'clean-safe-caches', title: 'Browser & App Caches', icon: 'user-trash-symbolic', tier: 'safe'},
    {id: 'clean-system', title: 'System & Package Caches', icon: 'drive-harddisk-symbolic', tier: 'safe'},
    {id: 'clean-podman', title: 'Containers & Images', icon: 'package-x-generic-symbolic', tier: 'safe'},
    {id: 'clean-versions', title: 'Old Tool Versions', icon: 'document-open-recent-symbolic', tier: 'safe'},
    {id: 'clean-deep', title: 'Dev Builds & Worktrees', icon: 'applications-development-symbolic', tier: 'deep'},
];

// Mirrors crates/updater/src/tasks/mod.rs::select_tasks exactly.
export const CLEANUP_TIER_IDS = {
    safe: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions'],
    deep: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep'],
    aggressive: ['clean-safe-caches', 'clean-system', 'clean-podman', 'clean-versions', 'clean-deep', 'clean-aggressive'],
};

export const normalizeTypography = text => `${text ?? ''}`.replace(/<=/g, '≤').replace(/>=/g, '≥');

export function fmtBytesPure(bytes) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n <= 0) return '0 B';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let v = n, idx = 0;
    while (v >= 1024 && idx < units.length - 1) { v /= 1024; idx++; }
    return `${v.toFixed(v >= 100 || idx === 0 ? 0 : (v >= 10 ? 1 : 2))} ${units[idx]}`;
}

const DIAGNOSTIC_OR_NEGATION_RE = /[\/\\]|\b(?:not|never|no\s+longer|isn['’]?t|aren['’]?t|wasn['’]?t|weren['’]?t|cannot|can['’]?t|failed|error|unable|denied|permission|eacces|eperm|enoent|timeout|timed\s+out|busy|refused|unreadable|missing|invalid|broken|corrupt)\b/i;
const RECOVERY_PATH_RE = /(?:\.ai-control-rm-|\b(?:quarantine|recovery\s+path|left\s+(?:at|in)|preserved\s+at|backup\s+(?:dir|path|at)|staging|truncat\w*)\b)/i;
const DIAG_PATH_CUE_RE = /\b(?:path=|cannot\s+|failed\b|error\b|permission\b|denied\b|unable\s+)/i;
const STRUCTURED_METRIC_RE = /^(?:journal|logs?|caches?|podman|snapshots?|downloads?|worktrees?|vacuum|keep|retain|limit|cap|core\s+dumps?|flatpaks?|kernels?|builds?|images?|layers?|volumes?)\s+(?:<=|>=)\s*\d+(?:\.\d+)?\s*[KMGTkmgt]?(?:i?B|[dhm])?(?:\/\d+[dhm])?(?:\s*\([^)]{1,32}\))?$/i;
const CLEAN_CLAIM_RE = /^(?:(?:[\w& -]{1,32}(?::\s*|\s+))?already\s+clean|clean|nothing(?:\s+\w+)?\s+to\s+clean|no\s+[\w\s-]{1,24}\s+to\s+clean|0(?:\.0+)?\s*(?:bytes?|[KMGT]i?B|B)\s+(?:freed|reclaimed|reclaimable|to\s+clean|cleaned))(?:(?:\s*[:(—–-]\s*|\s+)\d+(?:\.\d+)?\s*(?:bytes?|[KMGT]i?B|B)\s*\)?|\s*[:—–-]\s*)?$/i;
const TRAIL_SIZE_RE = /^(.*?)(?:\s*:\s*|\s*\(\s*)\d+(?:\.\d+)?\s*(?:bytes?|[KMGT]i?B|B)\s*\)?$/i;
const MID_SIZE_RE = /: ?\d+(?:\.\d+)? ?(?:bytes?|[KMGT]i?B|B)(?=\s*[·|,])/gi;
const posNum = v => { const n = Number(v); return Number.isFinite(n) && n > 0 ? n : 0; };
const isSp = c => c <= 32 || c === 0x0085 || c === 0x00a0 || c === 0x1680 || (c >= 0x2000 && c <= 0x200a) || c === 0x2028 || c === 0x2029 || c === 0x202f || c === 0x205f || c === 0x3000 || c === 0xfeff;
const isSentP = c => c === 46 || c === 33 || c === 63 || c === 59 || c === 0x2026;
const isTrailP = c => isSp(c) || isSentP(c) || c === 58;
function trimBy(s, rightPred) {
    const str = `${s ?? ''}`;
    let a = 0, b = str.length;
    while (a < b && isSp(str.charCodeAt(a))) a++;
    while (b > a && rightPred(str.charCodeAt(b - 1))) b--;
    return str.slice(a, b);
}
const trimSp = s => trimBy(s, isSp), trimLeftSp = s => trimBy(s, () => false), trimTrailPunct = s => trimBy(s, isTrailP);
function stripPreviewPrefix(s) {
    let cur = trimLeftSp(`${s ?? ''}`);
    while (cur.charCodeAt(0) === 91) {
        const m = /^\[(?:dry-run|preview)\]/i.exec(cur);
        if (!m) break;
        let j = m[0].length;
        while (j < cur.length && isSp(cur.charCodeAt(j))) j++;
        cur = cur.slice(j);
    }
    return cur;
}
function findAbsPathIndex(line) {
    for (let i = 0; i + 1 < line.length; i++) {
        if (line.charCodeAt(i) !== 47 || isSp(line.charCodeAt(i + 1))) continue;
        if (i === 0) return 0;
        const p = line.charCodeAt(i - 1);
        if (isSp(p) || p === 58 || p === 61 || p === 39 || p === 34 || p === 40) return i;
    }
    return -1;
}
function findProtectedSpanIndex(line) {
    const hasSlash = line.includes('/') || line.includes('\\');
    const recIdx = hasSlash ? (RECOVERY_PATH_RE.exec(line)?.index ?? -1) : -1;
    const pathIdx = line.includes('/') ? findAbsPathIndex(line) : -1;
    return (recIdx >= 0 && pathIdx >= 0) ? Math.min(recIdx, pathIdx) : (recIdx >= 0 ? recIdx : pathIdx);
}
const hasDiagProtectedSpan = (line, preserveDiag = false) => {
    const pIdx = findProtectedSpanIndex(line);
    return pIdx >= 0 && (preserveDiag || RECOVERY_PATH_RE.test(line) || DIAG_PATH_CUE_RE.test(line.slice(0, pIdx)));
};
function normalizeNoteTypography(line, preserveDiagPaths = false) {
    if (!line.includes('<=') && !line.includes('>=')) return line;
    if ((line.includes('/') || line.includes('\\')) && RECOVERY_PATH_RE.test(line)) return line;
    const pIdx = findProtectedSpanIndex(line);
    if (pIdx < 0) return normalizeTypography(line);
    const prefix = line.slice(0, pIdx);
    if (preserveDiagPaths || DIAG_PATH_CUE_RE.test(prefix)) return normalizeTypography(prefix) + line.slice(pIdx);
    let splitAt = line.length, tailOut = '';
    while (splitAt > pIdx) {
        const sep = line.lastIndexOf(' · ', splitAt - 1);
        if (sep < pIdx) break;
        const chunk = line.slice(sep, splitAt), seg = trimSp(chunk.slice(3));
        if (seg.length <= 64 && STRUCTURED_METRIC_RE.test(seg)) { tailOut = normalizeTypography(chunk) + tailOut; splitAt = sep; }
        else break;
    }
    return normalizeTypography(prefix) + line.slice(pIdx, splitAt) + tailOut;
}
function stripSizes(s) {
    let out = trimTrailPunct(s);
    if (!out) return '';
    if (out.includes(':')) out = out.replace(MID_SIZE_RE, '');
    const cut = Math.max(0, out.length - 48), m = TRAIL_SIZE_RE.exec(out.slice(cut));
    if (m) out = trimTrailPunct(out.slice(0, cut) + m[1]);
    return trimSp(out.replace(/[\s\u0085]{2,}/g, ' '));
}
function splitSentences(line) {
    const segs = [], n = line.length;
    let start = 0;
    for (let i = 0; i < n; i++) {
        if (!isSentP(line.charCodeAt(i))) continue;
        let end = i;
        while (end + 1 < n && isSentP(line.charCodeAt(end + 1))) end++;
        const next = end + 1 < n ? line.charCodeAt(end + 1) : -1;
        if (next !== -1 && !isSp(next)) { i = end; continue; }
        const seg = trimSp(line.slice(start, end + 1));
        if (seg) segs.push(seg);
        i = end; start = end + 1;
    }
    const tail = trimSp(line.slice(start));
    if (tail) segs.push(tail);
    return segs;
}
const cleanNoteLines = (v, d = false) => `${v ?? ''}`.split(/\r?\n/).map(l => {
    const s = stripPreviewPrefix(l), base = hasDiagProtectedSpan(s, d) ? s : trimSp(s);
    return base ? normalizeNoteTypography(base, d) : '';
}).filter(Boolean);
function isCleanClaimSeg(seg) {
    const v = trimTrailPunct(stripPreviewPrefix(seg));
    if (!v) return true;
    const norm = v.replace(/[\s\u0085]+/g, ' ');
    if (DIAGNOSTIC_OR_NEGATION_RE.test(norm) || norm.length > 140) return false;
    const stripped = trimTrailPunct(stripSizes(norm));
    return !stripped || CLEAN_CLAIM_RE.test(norm) || CLEAN_CLAIM_RE.test(stripped);
}
function filterLineNonClean(line, preserveDiag = false) {
    const anchor = findProtectedSpanIndex(line);
    if (anchor >= 0) {
        let clauseStart = 0;
        for (let i = anchor - 1; i >= 0; i--) {
            if (isSentP(line.charCodeAt(i)) && i + 1 < line.length && isSp(line.charCodeAt(i + 1))) { clauseStart = i + 1; break; }
        }
        const prefix = clauseStart > 0 ? trimSp(line.slice(0, clauseStart)) : '';
        const span = hasDiagProtectedSpan(line, preserveDiag) ? trimLeftSp(line.slice(clauseStart)) : trimSp(line.slice(clauseStart));
        const kept = prefix ? splitSentences(prefix).filter(seg => !isCleanClaimSeg(seg)).join(' ') : '';
        return kept ? `${kept} ${span}` : span;
    }
    return splitSentences(line).filter(seg => !isCleanClaimSeg(seg)).join(' ');
}
const filterNonCleanLines = (v, preserveDiag = true) => cleanNoteLines(v, preserveDiag).map(l => filterLineNonClean(l, preserveDiag)).filter(Boolean);

export function formatCleanupDetail(task) {
    if (!task) return {shortText: 'Waiting for check…', fullText: 'Waiting for check…'};
    const st = `${task.status ?? ''}`.toUpperCase();
    const isDiag = st === 'FAILED' || st === 'ERROR' || st === 'DEFERRED' || st === 'SKIPPED' || st === 'PARTIAL' || !isSuccessfulScanStatus(st);
    const rawNotes = (Array.isArray(task.notes) ? task.notes.filter(n => typeof n === 'string') : []).flatMap(n => cleanNoteLines(n, isDiag));
    const nonCleanNotes = rawNotes.map(l => filterLineNonClean(l, isDiag)).filter(Boolean);
    const deferLines = filterNonCleanLines(task.defer_reason, true), errLines = filterNonCleanLines(task.error, true);
    const joinUnique = (head, list) => [head, ...list.filter(n => n !== head)].join('\n');
    if (isDiag) {
        const isFail = st === 'FAILED' || st === 'ERROR';
        const fb = isFail ? 'Cleanup scan failed' : (st === 'DEFERRED' ? 'Scan deferred — check permissions' : (st === 'SKIPPED' ? 'Scan skipped' : 'Scan incomplete'));
        const primary = isFail ? (errLines.length ? errLines : deferLines) : (deferLines.length ? deferLines : errLines);
        const msg = primary[0] || nonCleanNotes[0] || fb;
        return {shortText: msg, fullText: joinUnique(msg, [...primary, ...nonCleanNotes])};
    }
    const est = Math.max(posNum(task.estimated_reclaim_bytes), posNum(task.reclaimable_bytes));
    const rec = Math.max(posNum(task.reclaimed_bytes), posNum(task.freed_bytes)), bytes = Math.max(est, rec);
    if ((st === 'UP_TO_DATE' || st === 'CLEAN') && bytes === 0) {
        const first = rawNotes[0] || 'Already clean';
        return {shortText: hasDiagProtectedSpan(first, false) ? first : (stripSizes(first) || first), fullText: rawNotes.join('\n') || first};
    }
    const fallback = (st === 'CLEANED' || st === 'UPDATED' || (rec > 0 && est === 0)) ? (bytes > 0 ? `Freed ${fmtBytesPure(bytes)}` : 'Cleanup complete')
        : (st === 'AVAILABLE' && bytes === 0 ? 'Cleanup available (size unknown)' : (bytes > 0 ? 'Items ready to clean' : 'Scan complete'));
    const first = nonCleanNotes[0] || fallback, shortCand = hasDiagProtectedSpan(first, false) ? first : stripSizes(first);
    return {shortText: isCleanClaimSeg(shortCand) ? fallback : shortCand, fullText: nonCleanNotes.join('\n') || fallback};
}

const SUCCESS_SCAN_STATUSES = new Set(['OK', 'UP_TO_DATE', 'CLEAN', 'CLEANED', 'AVAILABLE', 'UPDATED']);
export const isSuccessfulScanStatus = status => SUCCESS_SCAN_STATUSES.has(`${status ?? ''}`.toUpperCase());

// R9-08..R12-09: Cumulative canonical destructive scope per tier aligned 1:1 with Rust cleanup tasks.
// Always disclosed unconditionally; backend scope_items are clause-split (incl. umbrella parens) before dedup.
export const CANONICAL_TIER_SCOPE = {
    safe: [
        'Trash (files & info)',
        'Browser, Electron & app caches',
        'Aged /var/tmp scratch (>7d) & merged temp worktrees',
        'System DNF5 caches, systemd journal (≤500M/14d), aged core dumps (≥7d), unused Flatpaks & TRIM',
        'Stopped/created ephemeral Podman containers, dangling layers & anonymous volumes',
        'Superseded tool versions',
    ],
    deep: [
        'Everything in Safe Clean (Trash, caches, systemd journal ≤500M/14d, aged core dumps ≥7d, aged /var/tmp scratch & merged temp worktrees, unused Flatpaks, TRIM, stopped/created ephemeral containers & anonymous volumes, old tool versions)',
        'Unused CI/aged tagged Podman images & dangling layers',
        'Stale dev builds, home/build scratch, merged workspace Git worktrees & conditional root Btrfs balance',
    ],
    aggressive: [
        'Everything in Safe & Deep Clean (Trash, caches, systemd journal ≤500M/14d, aged core dumps ≥7d, aged /var/tmp & home/build scratch, unused Flatpaks, TRIM, stopped/created ephemeral containers & anonymous volumes, old tool versions, dev builds, merged Git worktrees & conditional root Btrfs balance)',
        'All unused Podman images (any age)',
        'Downloads installers (>30d)',
        'Old Linux kernels (keeps 2 newest incl. active + rescue)',
        'Hidden migration scratch dirs',
    ],
};

// Cumulative atomic clauses already disclosed in CANONICAL_TIER_SCOPE[tier].
const SAFE_ATOMS = 'trash(?:\\s*\\([^)]*\\))?|browser(?:\\s+caches?)?|electron(?:\\s+caches?)?|(?:(?:user|system)\\s+)?(?:app\\s+|dnf5\\s+)?caches?|(?:systemd\\s+)?journal(?:\\s+(?:logs?|vacuum))?(?:\\s*\\(?[≤<=][^,)]*\\)?)?|(?:aged\\s+)?(?:system\\s+)?core\\s*dumps?(?:\\s*\\(?[≥>=][^,)]*\\)?)?|unused\\s+flatpaks?|(?:ssd\\s+)?(?:fs)?trim(?:\\s*\\([^)]*\\))?|(?:aged\\s+)?\\/var\\/tmp(?:\\s+scratch)?(?:\\s*\\([^)]*\\))?|(?:verified\\s+clean\\+merged\\s+|merged\\s+)(?:(?:temp|workspace|ephemeral)\\s+)?(?:git\\s+)?worktrees?|(?:stopped|exited|created|ephemeral|podman)[^,;]*containers?|dangling\\s+(?:podman\\s+)?(?:images?|layers?)|(?:unused\\s+)?anonymous\\s+(?:podman\\s+)?volumes?|(?:superseded|old)\\s+(?:claude|aws\\s+cli|uv\\s+python|tool)[^,;]*|aws\\s+cli|uv\\s+python\\s+versions?';
const DEEP_ATOMS = `${SAFE_ATOMS}|(?:podman\\s+)?unused\\s+ci\\/aged[^,;]*images?|(?:stale\\s+)?(?:workspace\\s+|dev\\s+)?(?:rust\\s+target\\/|builds?)|cargo\\/gradle\\s+caches?|(?:home\\/)?build\\s+scratch|(?:conditional\\s+)?(?:root\\s+)?btrfs\\s+balance(?:\\s*\\([^)]*\\))?`;
const AGGR_ATOMS = `${DEEP_ATOMS}|(?:only\\s+)?untagged\\s+(?:podman\\s+)?images?|all\\s+(?:eligible\\s+)?unused\\s+(?:tagged\\s+)?podman\\s+images?(?:\\s*\\([^)]*\\))?|build\\s+cache(?:\\s*\\([^)]*\\))?|downloads?\\s+installers?\\b.*|old\\s+(?:linux\\s+)?kernels?(?:\\s*\\([^)]*\\))?|(?:hidden\\s+)?(?:lab-rust-)?migration\\s+scratch(?:\\s+dirs?)?(?:\\s*\\([^)]*\\))?`;
const ATOMIC_COVERED_RE = {
    safe: new RegExp(`^(?:${SAFE_ATOMS})$`, 'i'),
    deep: new RegExp(`^(?:${DEEP_ATOMS})$`, 'i'),
    aggressive: new RegExp(`^(?:${AGGR_ATOMS})$`, 'i'),
};
const UMBRELLA_CLAUSE_RE = /^(?:everything\s+in\s+(?:safe|deep)(?:\s+clean)?|(?:safe|deep)\s+clean)(?:\s*\((.*)\))?$/i;
const MAX_SUPPLEMENTARY_CLAUSES = 24;

function splitScopeClauses(text) {
    const parts = [];
    let depth = 0, start = 0;
    const push = end => { const seg = text.slice(start, end).trim(); if (seg) parts.push(seg); };
    for (let i = 0; i < text.length; i++) {
        const ch = text[i];
        if (ch === '(') { depth++; continue; }
        if (ch === ')' && depth > 0) { depth--; continue; }
        if (depth > 0) continue;
        if (ch === ';' || ch === ',' || ch === '&') { push(i); start = i + 1; }
        else if (text.slice(i, i + 3) === ' + ') { push(i); start = i + 3; i += 2; }
        else if (text.slice(i, i + 5).toLowerCase() === ' and ') { push(i); start = i + 5; i += 4; }
    }
    push(text.length);
    return parts;
}

function buildTierScopeItems(tier, backendPlan, hasBackendPlan) {
    const out = [...(CANONICAL_TIER_SCOPE[tier] || CANONICAL_TIER_SCOPE.deep)];
    if (!hasBackendPlan) return out;
    const atomicRe = ATOMIC_COVERED_RE[tier] || ATOMIC_COVERED_RE.deep, seen = new Set(out.map(s => s.toLowerCase()));
    let added = 0;
    const addClause = (clause, depth = 0) => {
        if (!clause || added >= MAX_SUPPLEMENTARY_CLAUSES) return;
        const umb = UMBRELLA_CLAUSE_RE.exec(clause);
        if (umb) { if (umb[1] && depth < 2) for (const sub of splitScopeClauses(umb[1])) addClause(sub, depth + 1); return; }
        const key = clause.toLowerCase();
        if (seen.has(key) || atomicRe.test(clause) || /^only\s+untagged\b/i.test(clause)) return;
        seen.add(key); out.push(clause); added++;
    };
    for (const raw of backendPlan.scope_items) {
        if (added >= MAX_SUPPLEMENTARY_CLAUSES) break;
        const clean = normalizeTypography(raw.trim());
        if (!clean || seen.has(clean.toLowerCase())) continue;
        for (const clause of splitScopeClauses(clean)) addClause(clause, 0);
    }
    return out;
}

function resolveActiveCleanupTier(snap, byId) {
    const t = typeof snap?.cleanup_tier === 'string' ? snap.cleanup_tier.trim().toLowerCase() : '';
    return (t === 'safe' || t === 'deep' || t === 'aggressive') ? t : (byId?.has('clean-aggressive') ? 'aggressive' : 'deep');
}

export function validateCleanupTierPlan(tier, plan) {
    const requiredIds = CLEANUP_TIER_IDS[tier];
    if (!requiredIds || !plan || typeof plan !== 'object' || Array.isArray(plan))
        return {ok: false, tierMatches: false, missingIds: [], extraIds: [], validScope: false};
    const tierMatches = typeof plan.tier === 'string' && plan.tier === tier;
    const rawIds = Array.isArray(plan.task_ids) ? plan.task_ids : null;
    const uniqueIds = (rawIds && rawIds.length > 0 && rawIds.every(id => typeof id === 'string' && id.trim().length > 0)) ? new Set(rawIds) : null;
    const reqSet = new Set(requiredIds);
    const missingIds = uniqueIds ? requiredIds.filter(id => !uniqueIds.has(id)) : [];
    const extraIds = uniqueIds ? Array.from(uniqueIds).filter(id => !reqSet.has(id)) : [];
    const exactTaskIds = Boolean(uniqueIds && uniqueIds.size === rawIds.length && missingIds.length === 0 && extraIds.length === 0);
    const validEst = typeof plan.estimated_reclaim_bytes === 'number' && Number.isFinite(plan.estimated_reclaim_bytes) && plan.estimated_reclaim_bytes >= 0;
    const validComplete = typeof plan.estimate_complete === 'boolean';
    const validScope = Array.isArray(plan.scope_items) && plan.scope_items.length > 0 && plan.scope_items.every(s => typeof s === 'string' && s.trim().length > 0);
    const validUnscanned = plan.unscanned_categories === undefined || (Array.isArray(plan.unscanned_categories) && plan.unscanned_categories.every(s => typeof s === 'string'));
    const unkRaw = plan.unknown_size_items ?? plan.unknown_size_count;
    const validUnk = unkRaw === undefined || (Number.isInteger(unkRaw) && unkRaw >= 0);
    return {ok: tierMatches && exactTaskIds && validEst && validComplete && validScope && validUnscanned && validUnk, tierMatches, missingIds, extraIds, validScope};
}

export function hasMalformedCleanupPlans(snap) {
    if (!snap || !Object.prototype.hasOwnProperty.call(snap, 'cleanup_tier_plan') || snap.cleanup_tier_plan === undefined) return false;
    const rawPlans = snap.cleanup_tier_plan;
    if (rawPlans === null || typeof rawPlans !== 'object' || Array.isArray(rawPlans)) return true;
    const keys = Object.keys(rawPlans);
    return keys.length === 0 || keys.some(k => !Object.prototype.hasOwnProperty.call(CLEANUP_TIER_IDS, k) || !validateCleanupTierPlan(k, rawPlans[k]).ok);
}

const CLEANUP_TASK_LABELS = {
    'clean-safe-caches': 'Browser & app caches', 'clean-system': 'System & package caches',
    'clean-podman': 'Containers & images', 'clean-versions': 'Old tool versions',
    'clean-deep': 'Dev builds & worktrees', 'clean-aggressive': 'Aggressive cleanup',
};

export function describeCleanupTier(tier, resultsById, snap = null) {
    const requiredIds = CLEANUP_TIER_IDS[tier] || CLEANUP_TIER_IDS.deep;
    const hasPlansProp = Boolean(snap && Object.prototype.hasOwnProperty.call(snap, 'cleanup_tier_plan') && snap.cleanup_tier_plan !== undefined);
    const rawPlans = hasPlansProp ? snap.cleanup_tier_plan : undefined;
    const badPlansBox = hasPlansProp && (rawPlans === null || typeof rawPlans !== 'object' || Array.isArray(rawPlans) || Object.keys(rawPlans).length === 0);
    const hasRawPlanProp = !badPlansBox && rawPlans != null && Object.prototype.hasOwnProperty.call(rawPlans, tier) && rawPlans[tier] !== undefined;
    const backendPlan = hasRawPlanProp ? rawPlans[tier] : null;
    const planCheck = hasRawPlanProp ? validateCleanupTierPlan(tier, backendPlan) : {ok: false, tierMatches: false, missingIds: [], extraIds: [], validScope: false};

    const malformedPresentPlan = badPlansBox || (hasRawPlanProp && !planCheck.ok), hasBackendPlan = hasRawPlanProp && planCheck.ok;
    const missingFromPlanIds = planCheck.missingIds, ids = [...requiredIds], missingTaskIds = [], failedScanLabels = [];
    let successfulSum = 0, nonPodmanSuccessfulSum = 0, podmanSuccessfulBytes = 0, podmanSucceeded = false, unknownSizeSum = 0, nonPodmanUnknownSum = 0;
    for (const id of ids) {
        const r = resultsById.get(id);
        if (!r) { missingTaskIds.push(id); continue; }
        if (!isSuccessfulScanStatus(r.status)) {
            const label = CLEANUP_TASK_LABELS[id] || r.name || id, st = `${r.status ?? ''}`.toUpperCase();
            const why = st === 'FAILED' || st === 'ERROR' ? 'scan failed' : (st === 'DEFERRED' ? 'scan deferred' : (st === 'SKIPPED' ? 'scan skipped' : 'scan incomplete'));
            failedScanLabels.push(`${label} (${why})`);
        } else {
            const b = Math.max(0, Number(r.estimated_reclaim_bytes || 0)), u = Math.max(0, Number(r.unknown_size_items ?? r.unknown_size_count ?? 0));
            successfulSum += b; unknownSizeSum += u;
            if (id === 'clean-podman') { podmanSucceeded = true; podmanSuccessfulBytes = b; }
            else { nonPodmanSuccessfulSum += b; nonPodmanUnknownSum += u; }
        }
    }
    const snapTier = typeof snap?.cleanup_tier === 'string' ? snap.cleanup_tier.toLowerCase() : '';
    const isDeeperScan = snapTier === 'deep' || snapTier === 'aggressive' || (!snapTier && (resultsById.has('clean-deep') || resultsById.has('clean-aggressive')));
    const safeNeedsTierPodman = tier === 'safe' && isDeeperScan && podmanSucceeded && podmanSuccessfulBytes > 0;
    let totalEst = successfulSum, safePodmanUnavailable = false;
    const planUnkRaw = hasBackendPlan ? (backendPlan.unknown_size_items ?? backendPlan.unknown_size_count) : undefined;
    let unknownSizeItems = (Number.isInteger(planUnkRaw) && planUnkRaw >= 0) ? planUnkRaw : unknownSizeSum;
    if (hasBackendPlan) totalEst = backendPlan.estimated_reclaim_bytes;
    else if (safeNeedsTierPodman) {
        const pt = snap?.podman_tier_breakdown;
        if (typeof pt?.safe_est_bytes === 'number' && Number.isFinite(pt.safe_est_bytes) && pt.safe_est_bytes >= 0) {
            totalEst = nonPodmanSuccessfulSum + pt.safe_est_bytes;
            if (Number.isInteger(pt.safe_unknown_size_items) && pt.safe_unknown_size_items >= 0) unknownSizeItems = nonPodmanUnknownSum + pt.safe_unknown_size_items;
        } else { totalEst = nonPodmanSuccessfulSum; safePodmanUnavailable = true; }
    }
    const scopeItems = buildTierScopeItems(tier, backendPlan, hasBackendPlan);
    const estimateComplete = !malformedPresentPlan && !safePodmanUnavailable && missingTaskIds.length === 0
        && missingFromPlanIds.length === 0 && failedScanLabels.length === 0 && (!hasBackendPlan || backendPlan.estimate_complete === true);
    const unscannedCategories = [];
    const pushUnique = s => { const v = normalizeTypography(`${s ?? ''}`.trim()); if (v && !unscannedCategories.includes(v)) unscannedCategories.push(v); };
    if (Array.isArray(backendPlan?.unscanned_categories)) backendPlan.unscanned_categories.forEach(pushUnique);
    if (malformedPresentPlan) pushUnique('Cleanup tier plan metadata (incomplete)');
    if (safePodmanUnavailable) pushUnique('Containers & images (safe-tier estimate unavailable)');
    failedScanLabels.forEach(pushUnique);
    missingFromPlanIds.forEach(mpid => pushUnique(`${CLEANUP_TASK_LABELS[mpid] || mpid} (omitted from plan)`));
    for (const mid of missingTaskIds) {
        if (mid === 'clean-aggressive') {
            if (!unscannedCategories.some(u => /Downloads|kernel/i.test(u)))
                ['Downloads >30d', 'old kernels', 'all unused Podman images', 'migration scratch'].forEach(pushUnique);
        } else pushUnique(CLEANUP_TASK_LABELS[mid] || mid);
    }

    const scopeText = `${scopeItems.join('; ')}.`, unkLabel = unknownSizeItems > 0 ? `${unknownSizeItems} unknown-size item${unknownSizeItems === 1 ? '' : 's'}` : '';
    let summary;
    if (!estimateComplete || unknownSizeItems > 0) {
        const tag = failedScanLabels.length > 0 ? 'unscanned/failed' : 'unscanned';
        const parts = [unscannedCategories.length > 0 ? `${tag}: ${unscannedCategories.join(', ')}` : '', unkLabel].filter(Boolean);
        const note = parts.length > 0 ? ` (+ ${parts.join('; ')})` : ' (estimate incomplete)';
        summary = totalEst > 0 ? `At least ~${fmtBytesPure(totalEst)}${note}: ${scopeText}`
            : (estimateComplete && unkLabel ? `Cleanup available (${unkLabel}): ${scopeText}` : `Estimate incomplete${note}: ${scopeText}`);
    } else summary = totalEst > 0 ? `Frees ~${fmtBytesPure(totalEst)} total: ${scopeText}` : `Includes: ${scopeText}`;
    return {tier, taskIds: ids, estimatedBytes: totalEst, unknownSizeItems, estimateComplete, unscannedCategories, scopeItems, summary, fromBackend: hasBackendPlan};
}

export function reduceCleanupPresentation(snap, loading = false, errorMsg = null) {
    const byId = new Map((snap?.results || snap?.tasks || []).map(r => [r.id, r]));
    const pendingSet = new Set(snap?.pending || []), cleanupPending = CLEAN_ROWS.some(spec => pendingSet.has(spec.id));
    const rows = new Map();
    let totalEst = 0, totalRec = 0, presentCount = 0, failedCount = 0, skippedCount = 0, deferredCount = 0, availableCount = 0, unknownSizeAvailableCount = 0, cleanedCount = 0, upToDateCount = 0;

    for (const spec of CLEAN_ROWS) {
        const r = byId.get(spec.id);
        if (!r) {
            const isChecking = loading || pendingSet.has(spec.id), hasErr = Boolean(errorMsg && !snap);
            const errFull = hasErr ? (filterNonCleanLines(errorMsg).join('\n') || 'Scan failed') : '';
            rows.set(spec.id, {
                detail: hasErr ? 'Scan failed' : (isChecking ? 'Checking…' : 'Waiting for check…'),
                fullDetail: hasErr ? errFull : (isChecking ? 'Checking…' : 'Waiting for check…'),
                chipText: hasErr ? 'Failed' : (isChecking ? 'Checking' : '—'), chipLevel: hasErr ? 'bad' : 'idle',
                status: hasErr ? 'FAILED' : (isChecking ? 'PENDING' : 'MISSING'), estimatedBytes: 0,
            });
            continue;
        }
        presentCount++;
        const st = `${r.status ?? ''}`.toUpperCase(), scanSucceeded = isSuccessfulScanStatus(st);
        const est = scanSucceeded ? Math.max(posNum(r.estimated_reclaim_bytes), posNum(r.reclaimable_bytes)) : 0;
        const rec = scanSucceeded ? Math.max(posNum(r.reclaimed_bytes), posNum(r.freed_bytes)) : 0;
        const bytes = est > 0 ? est : rec;
        totalEst += est; totalRec += rec;

        const {shortText, fullText} = formatCleanupDetail(r);
        let chipText = 'Clean', chipLevel = 'ok';
        if (st === 'FAILED' || st === 'ERROR') { failedCount++; chipText = 'Failed'; chipLevel = 'bad'; }
        else if (st === 'DEFERRED') { deferredCount++; chipText = 'Deferred'; chipLevel = 'warn'; }
        else if (st === 'SKIPPED') { skippedCount++; chipText = 'Skipped'; chipLevel = 'warn'; }
        else if (st === 'PARTIAL') { skippedCount++; chipText = 'Partial'; chipLevel = 'warn'; }
        else if (!scanSucceeded) { skippedCount++; chipText = 'Incomplete'; chipLevel = 'warn'; }
        else if (st === 'AVAILABLE') {
            availableCount++;
            if (bytes > 0) { chipText = fmtBytesPure(bytes); chipLevel = bytes >= 1024 * 1024 * 1024 ? 'warn' : 'ok'; }
            else { unknownSizeAvailableCount++; chipText = 'Available'; chipLevel = 'warn'; }
        } else if (st === 'CLEANED' || st === 'UPDATED') { cleanedCount++; chipText = bytes > 0 ? fmtBytesPure(bytes) : 'Cleaned'; }
        else if (bytes > 0) { if (rec > 0 && est === 0) cleanedCount++; chipText = fmtBytesPure(bytes); chipLevel = bytes >= 1024 * 1024 * 1024 ? 'warn' : 'ok'; }
        else if (st === 'UP_TO_DATE' || st === 'CLEAN') upToDateCount++;
        else chipText = 'OK';
        rows.set(spec.id, {detail: shortText, fullDetail: fullText, chipText, chipLevel, status: r.status, estimatedBytes: est});
    }

    const tiers = {safe: describeCleanupTier('safe', byId, snap), deep: describeCleanupTier('deep', byId, snap), aggressive: describeCleanupTier('aggressive', byId, snap)};
    const missingCount = CLEAN_ROWS.length - presentCount, malformedPlans = hasMalformedCleanupPlans(snap);
    const activeTier = resolveActiveCleanupTier(snap, byId);
    const activePlanIncomplete = Boolean(snap && !loading && !cleanupPending && !tiers[activeTier].estimateComplete);
    const scanIncomplete = deferredCount > 0 || skippedCount > 0 || missingCount > 0 || malformedPlans || activePlanIncomplete;
    let totalText = 'Waiting for check', totalLevel = 'idle';
    if (!snap) { if (errorMsg) { totalText = 'Scan failed'; totalLevel = 'bad'; } else if (loading) { totalText = 'Checking…'; totalLevel = 'cyan'; } }
    else if (loading || cleanupPending) { totalText = totalEst > 0 ? `${fmtBytesPure(totalEst)} · Checking…` : 'Checking…'; totalLevel = 'cyan'; }
    else if (failedCount > 0) { totalText = totalEst > 0 ? `${fmtBytesPure(totalEst)} · Scan failed` : 'Scan failed'; totalLevel = 'bad'; }
    else if (presentCount === 0) { totalText = errorMsg ? 'Scan failed' : 'Not scanned'; totalLevel = errorMsg ? 'bad' : 'idle'; }
    else if (totalEst > 0) {
        if (scanIncomplete) { totalText = `${fmtBytesPure(totalEst)}+ · Scan incomplete`; totalLevel = 'warn'; }
        else { totalText = `${fmtBytesPure(totalEst)}${unknownSizeAvailableCount > 0 ? '+' : ''} ready to free`; totalLevel = totalEst >= 5 * 1024 * 1024 * 1024 ? 'warn' : 'ok'; }
    } else if (availableCount > 0) { totalText = 'Cleanup available · size unknown'; totalLevel = 'warn'; }
    else if (deferredCount > 0) { totalText = 'Scan deferred'; totalLevel = 'warn'; }
    else if (scanIncomplete) { totalText = 'Scan incomplete'; totalLevel = 'warn'; }
    else if (cleanedCount > 0 || totalRec > 0) { totalText = totalRec > 0 ? `Freed ${fmtBytesPure(totalRec)}` : 'Cleanup complete'; totalLevel = 'ok'; }
    else if (upToDateCount === presentCount) { totalText = 'Already clean'; totalLevel = 'ok'; }
    else { totalText = 'Scan complete'; totalLevel = 'ok'; }

    return {
        totalText, totalLevel, totalEst, rows, tiers,
        counts: {presentCount, missingCount, malformedPlans, activePlanIncomplete, failedCount, skippedCount, deferredCount, availableCount, unknownSizeAvailableCount, pending: cleanupPending},
    };
}

export function computeOptimizeUpdaterBadgeLevel(uSnap) {
    if (!uSnap) return 'idle';
    const rank = {idle: 0, ok: 1, warn: 2, bad: 3};
    let lv = 'ok';
    const bump = next => { if ((rank[next] ?? 0) > (rank[lv] ?? 0)) lv = next; };
    const d = uSnap.disk_after || uSnap.disk_before;
    const rTot = Number(d?.root_total_bytes), rUsed = Number(d?.root_used_bytes);
    if (Number.isFinite(rTot) && rTot > 0 && Number.isFinite(rUsed)) {
        const pct = (rUsed / rTot) * 100;
        bump(pct >= 92 ? 'bad' : (pct >= 82 ? 'warn' : 'ok'));
    }
    const results = Array.isArray(uSnap.results) ? uSnap.results : [];
    const byId = new Map(results.map(r => [r.id, r]));
    const canonicalIds = new Set(CLEAN_ROWS.map(s => s.id));
    let est = 0;
    for (const r of results) {
        if (!canonicalIds.has(r.id) && !(typeof r.layer === 'string' && r.layer.startsWith('cleanup-'))) continue;
        const st = `${r.status ?? ''}`.toUpperCase();
        if (st === 'FAILED' || st === 'ERROR') bump('bad');
        else if (!isSuccessfulScanStatus(st)) bump('warn');
        else est += Math.max(0, Number(r.estimated_reclaim_bytes || 0));
    }
    const pendingSet = new Set(uSnap.pending || []);
    const cleanupPending = CLEAN_ROWS.some(spec => pendingSet.has(spec.id));
    if (CLEAN_ROWS.some(spec => !byId.has(spec.id) && !pendingSet.has(spec.id)) || hasMalformedCleanupPlans(uSnap)) bump('warn');
    if (!cleanupPending && !describeCleanupTier(resolveActiveCleanupTier(uSnap, byId), byId, uSnap).estimateComplete) bump('warn');
    if (est >= 5 * 1024 * 1024 * 1024) bump('warn');
    return lv;
}

const GPU_UNCONFIRMED = new Set(['stale', 'unavailable', 'suspended', 'unverified_default', 'locked']);
const GPU_CAP_MAP = {suspended: 'asleep', stale: 'stale', unverified_default: 'unverified', unavailable: 'unavailable'};
const GPU_ADV_MAP = {stale: 'Stale', unverified_default: 'Unverified', unavailable: 'Unavailable', suspended: 'Suspended', locked: 'Locked'};
const GPU_CONFIRM_MAP = {
    unavailable: 'GPU power telemetry unavailable', stale: 'GPU power telemetry stale',
    unverified_default: 'GPU boot default unverified', suspended: 'GPU asleep/suspended', locked: 'GPU limit read-only/locked',
};

export function summarizePowerLimits(pwr) {
    const p = pwr ?? {};
    const cpuMaxW = Number(p.cpu_pl_max_w) > 0 ? Math.round(Number(p.cpu_pl_max_w)) : 195;
    const gpuMaxW = Number(p.gpu_max_w) > 0 ? Math.round(Number(p.gpu_max_w)) : null;
    const cpuPl1Msr = Number.isFinite(Number(p.cpu_pl1_w)) && p.cpu_pl1_w !== null ? Math.round(Number(p.cpu_pl1_w)) : null;
    const cpuPl1Mmio = Number.isFinite(Number(p.cpu_mmio_pl1_w)) && p.cpu_mmio_pl1_w !== null ? Math.round(Number(p.cpu_mmio_pl1_w)) : null;
    const effectiveCpuPl1 = cpuPl1Msr !== null && cpuPl1Mmio !== null ? Math.min(cpuPl1Msr, cpuPl1Mmio) : (cpuPl1Msr ?? cpuPl1Mmio);
    const cpuMmioClamped = cpuPl1Msr !== null && cpuPl1Mmio !== null && cpuPl1Mmio < cpuPl1Msr;

    const gpuLim = Number.isFinite(Number(p.gpu_limit_w)) && p.gpu_limit_w !== null ? Math.round(Number(p.gpu_limit_w)) : null;
    const gpuWritable = Boolean(p.gpu_limit_writable);
    const gpuState = typeof p.gpu_limit_state === 'string' && p.gpu_limit_state.trim().length > 0 ? p.gpu_limit_state.trim().toLowerCase() : null;
    const gpuAsleep = gpuState === 'suspended' || (!gpuState && gpuLim === null && p.gpu_temp_c == null && p.gpu_watts_live == null);
    const hasAuthoritativeCpu = typeof p.cpu_uncapped === 'boolean', hasAuthoritativeGpu = typeof p.gpu_uncapped === 'boolean';
    const gpuTelemetryUnconfirmed = GPU_UNCONFIRMED.has(gpuState);
    const cpuConfirmedMax = hasAuthoritativeCpu ? p.cpu_uncapped : (effectiveCpuPl1 !== null && effectiveCpuPl1 >= cpuMaxW - 5);
    const gpuConfirmedMax = gpuTelemetryUnconfirmed ? false
        : (hasAuthoritativeGpu ? p.gpu_uncapped : (gpuWritable && gpuLim !== null && gpuMaxW !== null && gpuLim >= gpuMaxW - 2));

    const cpuCapStr = effectiveCpuPl1 !== null ? `${effectiveCpuPl1}W cap` : 'auto';
    let gpuCapStr = GPU_CAP_MAP[gpuState] ?? 'auto';
    if (gpuState === 'locked') gpuCapStr = gpuLim !== null ? `${gpuLim}W locked` : 'locked';
    else if (!GPU_CAP_MAP[gpuState]) {
        if (gpuLim !== null) gpuCapStr = gpuWritable ? `${gpuLim}W cap` : `${gpuLim}W locked`;
        else if (gpuAsleep && p.gpu_name) gpuCapStr = 'asleep';
        else if (!p.gpu_name) gpuCapStr = 'unavailable';
    }
    const uncappedActive = (hasAuthoritativeCpu || hasAuthoritativeGpu) ? (cpuConfirmedMax || gpuConfirmedMax) : (Boolean(p.uncapped) || cpuConfirmedMax);
    let statusText = gpuState === 'stale' ? 'Stock Limits · GPU stale' : (gpuState === 'unverified_default' ? 'Stock Limits · GPU unverified' : 'Stock Thermal Limits');
    if (uncappedActive) {
        const cpuPart = effectiveCpuPl1 !== null ? `${effectiveCpuPl1}W CPU` : `${cpuMaxW}W CPU`;
        if (cpuConfirmedMax && gpuConfirmedMax) statusText = `${cpuPart} / ${gpuLim ?? gpuMaxW}W GPU Active`;
        else if (cpuConfirmedMax) {
            if (gpuState === 'stale') statusText = `${cpuPart} Active · GPU stale`;
            else if (gpuState === 'unverified_default') statusText = `${cpuPart} Active · GPU unverified`;
            else if (gpuState === 'locked' || (!gpuState && !gpuWritable && gpuLim !== null)) statusText = `${cpuPart} Active · GPU locked${gpuLim !== null ? ` (${gpuLim}W)` : ''}`;
            else if (gpuState === 'suspended' || (!gpuState && gpuAsleep && p.gpu_name)) statusText = `${cpuPart} Active · GPU asleep`;
            else if (gpuState === 'unavailable' || (!gpuState && !p.gpu_name)) statusText = `${cpuPart} Active · GPU unavailable`;
            else if (!gpuWritable && p.gpu_name) statusText = `${cpuPart} Active · GPU locked`;
            else if (gpuLim !== null && gpuMaxW !== null) statusText = `${cpuPart} Active · GPU ${gpuLim}W/${gpuMaxW}W`;
            else if (gpuLim !== null) statusText = `${cpuPart} Active · GPU ${gpuLim}W`;
            else statusText = `${cpuPart} Active · GPU limited`;
        } else if (gpuConfirmedMax) statusText = `GPU ${gpuLim ?? gpuMaxW}W Active · ${effectiveCpuPl1 !== null ? `CPU ${effectiveCpuPl1}W cap` : 'CPU stock'}`;
        else statusText = `${cpuPart} Active`;
    }

    const gpuControlWritable = gpuWritable && !gpuTelemetryUnconfirmed && !gpuAsleep;
    const gpuCheckedLimitW = gpuTelemetryUnconfirmed ? null : (gpuWritable ? gpuLim : null);
    let gpuAdvancedLabel = GPU_ADV_MAP[gpuState] ?? null;
    if (!gpuAdvancedLabel) {
        if (gpuLim !== null) gpuAdvancedLabel = gpuWritable ? `${gpuLim}W` : 'Locked';
        else if (gpuAsleep && p.gpu_name) gpuAdvancedLabel = 'Suspended';
        else gpuAdvancedLabel = !p.gpu_name ? 'Unavailable' : (gpuWritable ? '–' : 'Locked');
    }
    let gpuTargetDesc = '';
    if (gpuControlWritable && gpuMaxW) gpuTargetDesc = ` / ${gpuMaxW}W GPU`;
    else if (GPU_CONFIRM_MAP[gpuState]) gpuTargetDesc = ` (${GPU_CONFIRM_MAP[gpuState]} — CPU-only override)`;
    else if (gpuAsleep && p.gpu_name) gpuTargetDesc = ' (GPU asleep/suspended — CPU-only override)';
    else if (!gpuWritable && p.gpu_name) gpuTargetDesc = ' (GPU limit read-only/locked — CPU-only override)';
    const confirmText = p.max_temp_c ? `Unlocks up to ${cpuMaxW}W CPU${gpuTargetDesc} and turns off your ${p.max_temp_c}°C Max Temp Guard.`
        : `Unlocks up to ${cpuMaxW}W CPU${gpuTargetDesc} and Performance governor.`;
    return {
        cpuMaxW, gpuMaxW, effectiveCpuPl1, cpuMmioClamped, gpuState, gpuTelemetryUnconfirmed, gpuControlWritable, gpuCheckedLimitW,
        gpuAdvancedLabel, cpuConfirmedMax, gpuConfirmedMax, uncappedActive, statusText, confirmText, cpuCapStr, gpuCapStr,
    };
}

export function computeHardwareBadgeLevel(snap) {
    if (!snap) return 'idle';
    const hot = Math.max(snap.cpu_temp_c ?? 0, snap.gpu_temp_c ?? 0), faults = snap.faults ?? {}, pwr = snap.power ?? {};
    if (hot >= 94 || (!snap.ok && !snap.read_only) || faults.fan_stall || faults.safe_mode || faults.boot_defaults || faults.restore || faults.gpu_clamp) return 'bad';
    if ((snap.conflicts?.length ?? 0) > 0 || Object.values(faults).some(Boolean) || Boolean(snap.persist_error) || Boolean(pwr.uncapped || pwr.cpu_uncapped || pwr.gpu_uncapped)
        || pwr.gpu_limit_state === 'stale' || pwr.gpu_limit_state === 'unverified_default' || hot >= 85) return 'warn';
    return 'ok';
}
