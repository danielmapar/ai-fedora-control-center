// AI Fedora Control Center — Progressive Updater Stream Runner.
// Handles per-invocation completion, Rust `is_subset_run` + `requested_task_ids` coverage
// validation (R2-09 / AC-R2-2), stale-cache preservation, and detached cooperative SIGTERM
// teardown surviving UI destruction (R2-14). Zero GNOME Shell/St imports.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

export const UPDATER_TIMEOUT_S = 90;
export const UPDATER_STOP_GRACE_MS = 600;
export const MAX_UPDATER_FRAME_BYTES = 2 * 1024 * 1024;
export const SUPPORTED_SCHEMA_VERSION = 1;
export const MIN_FULL_DASHBOARD_TASKS = 10;

export const EXIT_OK = 0;
export const EXIT_PARTIAL = 2;
export const EXIT_LOCKED = 3;
export const EXIT_UPDATES_AVAILABLE = 10;

const TEXT_DECODER = new TextDecoder('utf-8');

export function validateUpdaterReport(parsed) {
    return Boolean(
        parsed && typeof parsed === 'object'
        && parsed.schema_version === SUPPORTED_SCHEMA_VERSION
        && Array.isArray(parsed.results) && Array.isArray(parsed.pending)
        && (parsed.is_subset_run === undefined || typeof parsed.is_subset_run === 'boolean')
        && (parsed.subset === undefined || typeof parsed.subset === 'boolean')
        && (parsed.only === undefined || parsed.only === null || typeof parsed.only === 'string')
    );
}

export function validateUniqueTaskResults(tasks) {
    if (!Array.isArray(tasks)) return {ok: false, ids: new Set(), reason: 'results is not an array'};
    const ids = new Set();
    for (const t of tasks) {
        if (!t || typeof t !== 'object' || typeof t.id !== 'string' || t.id.trim().length === 0)
            return {ok: false, ids, reason: 'task entry missing valid id'};
        if (t.notes !== undefined && (!Array.isArray(t.notes) || !t.notes.every(n => typeof n === 'string')))
            return {ok: false, ids, reason: `task ${t.id} notes must be a string array`};
        if (ids.has(t.id)) return {ok: false, ids, reason: `duplicate task id: ${t.id}`};
        ids.add(t.id);
    }
    return {ok: true, ids, reason: ''};
}

function toUniqueIdSet(list) {
    const arr = list instanceof Set ? Array.from(list) : (Array.isArray(list) ? list : null);
    if (!arr || arr.length === 0) return null;
    const out = new Set();
    for (const id of arr) {
        if (typeof id !== 'string' || id.trim().length === 0 || out.has(id)) return null;
        out.add(id);
    }
    return out;
}

function setsEqual(a, b) {
    if (!a || !b || a.size !== b.size) return false;
    for (const item of a) if (!b.has(item)) return false;
    return true;
}

export function isExplicitSubsetReport(parsed) {
    return Boolean(parsed && typeof parsed === 'object'
        && (parsed.is_subset_run === true || parsed.subset === true
            || (typeof parsed.only === 'string' && parsed.only.trim().length > 0)));
}

export const extractExpectedTaskIds = frame => {
    const res = validateInitialFrameSelection(frame);
    return res.ok ? res.expectedIds : null;
};

export function validateInitialFrameSelection(frame, {requireRequestedIds = false} = {}) {
    if (!validateUpdaterReport(frame))
        return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Initial updater frame failed schema validation'};

    const uniqResults = validateUniqueTaskResults(frame.results);
    if (!uniqResults.ok)
        return {ok: false, expectedIds: null, hasRequestedIds: false, reason: `Initial frame invalid (${uniqResults.reason})`};

    const pendingIds = new Set();
    for (const p of frame.pending) {
        if (typeof p !== 'string' || p.trim().length === 0)
            return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Initial frame pending contains invalid task id'};
        if (pendingIds.has(p) || uniqResults.ids.has(p))
            return {ok: false, expectedIds: null, hasRequestedIds: false, reason: `Initial frame contains duplicate task id: ${p}`};
        pendingIds.add(p);
    }

    const unionIds = new Set([...uniqResults.ids, ...pendingIds]);
    if (unionIds.size === 0)
        return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Initial frame declared zero tasks'};

    // R8-05: Reject explicit null requested_task_ids everywhere; require non-null Array once bound!
    const hasOwnReq = Object.prototype.hasOwnProperty.call(frame, 'requested_task_ids')
        && frame.requested_task_ids !== undefined;
    if (hasOwnReq) {
        if (frame.requested_task_ids === null || !Array.isArray(frame.requested_task_ids))
            return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Updater frame requested_task_ids must be a non-null array'};
        const reqSet = toUniqueIdSet(frame.requested_task_ids);
        if (!reqSet)
            return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Updater frame requested_task_ids is empty or contains duplicates'};
        if (!setsEqual(reqSet, unionIds))
            return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Updater frame requested_task_ids does not match pending+results selection'};
        return {ok: true, expectedIds: reqSet, hasRequestedIds: true, reason: ''};
    }
    if (requireRequestedIds)
        return {ok: false, expectedIds: null, hasRequestedIds: false, reason: 'Updater frame omitted bound requested_task_ids declaration'};

    return {ok: true, expectedIds: unionIds, hasRequestedIds: false, reason: ''};
}

export function validateTerminalFrameIntegrity(parsed, expectedTaskIds = null, {requireRequestedIds = true} = {}) {
    if (!validateUpdaterReport(parsed))
        return {ok: false, reason: 'Updater report failed schema validation'};
    if (parsed.pending.length > 0)
        return {ok: false, reason: 'Updater check ended before completing all checks'};

    const uniq = validateUniqueTaskResults(parsed.results);
    if (!uniq.ok)
        return {ok: false, reason: `Updater report invalid (${uniq.reason})`};
    if (uniq.ids.size === 0)
        return {ok: false, reason: 'Updater report contained zero task results'};

    if (parsed.requested_task_ids === null)
        return {ok: false, reason: 'Updater report requested_task_ids must not be null'};
    const hasReqProp = parsed.requested_task_ids !== undefined;
    let reqSet = null;
    if (hasReqProp) {
        if (!Array.isArray(parsed.requested_task_ids))
            return {ok: false, reason: 'Updater report requested_task_ids must be an array'};
        reqSet = toUniqueIdSet(parsed.requested_task_ids);
        if (!reqSet || !setsEqual(uniq.ids, reqSet))
            return {ok: false, reason: 'Updater report results do not match requested_task_ids'};
    } else if (requireRequestedIds) {
        return {ok: false, reason: 'Updater report missing explicit requested_task_ids'};
    }

    const expSet = expectedTaskIds ? toUniqueIdSet(expectedTaskIds) : null;
    if (expectedTaskIds && !expSet)
        return {ok: false, reason: 'Expected task selection is invalid'};
    if (expSet) {
        if (!setsEqual(uniq.ids, expSet))
            return {ok: false, reason: 'Updater report results do not match expected task selection'};
        if (reqSet && !setsEqual(reqSet, expSet))
            return {ok: false, reason: 'Updater report requested_task_ids diverged from expected selection'};
        if (requireRequestedIds && !reqSet)
            return {ok: false, reason: 'Updater report missing explicit requested_task_ids'};
    }
    return {ok: true, ids: uniq.ids, reason: ''};
}

export function isFullDashboardReport(parsed, expectedTaskIds = null) {
    if (isExplicitSubsetReport(parsed))
        return false;
    const integrity = validateTerminalFrameIntegrity(parsed, expectedTaskIds, {requireRequestedIds: true});
    if (!integrity.ok || integrity.ids.size < MIN_FULL_DASHBOARD_TASKS)
        return false;

    const updateLayers = new Set();
    let hasCleanupTask = false;
    for (const t of parsed.results) {
        if (typeof t?.layer !== 'string') continue;
        if (t.layer.startsWith('cleanup-')) hasCleanupTask = true;
        else updateLayers.add(t.layer);
    }
    return hasCleanupTask && updateLayers.size >= 2;
}

export class BoundedStreamReader {
    constructor(inputStream, maxBytes = MAX_UPDATER_FRAME_BYTES) {
        this._stream = inputStream;
        this._maxBytes = maxBytes;
        this._chunks = [];
        this._pendingBytes = 0;
        this._rem = null;
    }

    _assemble(tailSlice, tailLen) {
        if (this._pendingBytes === 0)
            return tailLen > 0 ? tailSlice.subarray(0, tailLen) : new Uint8Array(0);
        const out = new Uint8Array(this._pendingBytes + tailLen);
        let off = 0;
        for (const c of this._chunks) { out.set(c, off); off += c.length; }
        if (tailLen > 0)
            out.set(tailSlice.subarray(0, tailLen), off);
        this._chunks = [];
        this._pendingBytes = 0;
        return out;
    }

    _reset() { this._chunks = []; this._pendingBytes = 0; this._rem = null; }

    readLineAsync(cancellable) {
        return new Promise((resolve, reject) => {
            // R7-08: O(N) chunk-queue reader — scans only newly arrived chunks, allocates once per line.
            if (this._rem !== null) {
                const nl = this._rem.indexOf(0x0a);
                if (nl !== -1) {
                    if (nl > this._maxBytes) { this._reset(); reject(new Error(`Updater frame exceeded ${this._maxBytes} byte limit`)); return; }
                    const lineBytes = this._rem.subarray(0, nl);
                    this._rem = nl + 1 < this._rem.length ? this._rem.subarray(nl + 1) : null;
                    resolve(TEXT_DECODER.decode(lineBytes).replace(/\r$/, ''));
                    return;
                }
                if (this._rem.length > this._maxBytes) { this._reset(); reject(new Error(`Updater frame exceeded ${this._maxBytes} byte limit`)); return; }
                this._chunks.push(this._rem);
                this._pendingBytes += this._rem.length;
                this._rem = null;
            }
            const readChunk = () => {
                this._stream.read_bytes_async(16384, GLib.PRIORITY_DEFAULT, cancellable, (stream, res) => {
                    try {
                        const gbytes = stream.read_bytes_finish(res);
                        const chunk = gbytes ? gbytes.get_data() : null;
                        if (!chunk || chunk.length === 0) {
                            if (this._pendingBytes > 0) resolve(TEXT_DECODER.decode(this._assemble(null, 0)).replace(/\r$/, ''));
                            else resolve(null);
                            return;
                        }
                        const nl = chunk.indexOf(0x0a);
                        if (nl !== -1) {
                            if (this._pendingBytes + nl > this._maxBytes) { this._reset(); reject(new Error(`Updater frame exceeded ${this._maxBytes} byte limit`)); return; }
                            const lineBytes = this._assemble(chunk, nl);
                            this._rem = nl + 1 < chunk.length ? chunk.subarray(nl + 1) : null;
                            resolve(TEXT_DECODER.decode(lineBytes).replace(/\r$/, ''));
                            return;
                        }
                        if (this._pendingBytes + chunk.length > this._maxBytes) { this._reset(); reject(new Error(`Updater frame exceeded ${this._maxBytes} byte limit`)); return; }
                        this._chunks.push(chunk);
                        this._pendingBytes += chunk.length;
                        readChunk();
                    } catch (e) { reject(e); }
                });
            };
            readChunk();
        });
    }
}

// R2-14: Detached cooperative shutdown controller — survives UI destroy() so SIGTERM gets its
// full grace window to reap child process groups before force_exit(), with ZERO UI callbacks.
const _detachedShutdowns = new Set();

export function scheduleCooperativeShutdown(proc, graceMs = UPDATER_STOP_GRACE_MS) {
    if (!proc)
        return null;
    const entry = {proc, settled: false, killTimer: 0};
    _detachedShutdowns.add(entry);

    const cleanup = () => {
        if (entry.settled) return;
        entry.settled = true;
        _detachedShutdowns.delete(entry);
        if (entry.killTimer) { GLib.source_remove(entry.killTimer); entry.killTimer = 0; }
    };

    try {
        proc.send_signal(15); // SIGTERM first
    } catch {
        cleanup();
        try { proc.force_exit(); } catch {}
        return entry;
    }

    entry.killTimer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, graceMs, () => {
        entry.killTimer = 0;
        if (!entry.settled) { entry.settled = true; _detachedShutdowns.delete(entry); try { proc.force_exit(); } catch {} }
        return GLib.SOURCE_REMOVE;
    });

    try { proc.wait_async(null, () => cleanup()); } catch {}
    return entry;
}

export function createUpdaterStreamClient({
    updaterBin,
    timeoutSec = UPDATER_TIMEOUT_S,
    stopGraceMs = UPDATER_STOP_GRACE_MS,
    fileTest = (p, t) => GLib.file_test(p, t),
    spawnSubprocess = null,
    onProgress = () => {},
    onFinish = () => {},
} = {}) {
    const spawnProc = spawnSubprocess ?? ((argv, flags) => Gio.Subprocess.new(argv, flags));

    let destroyed = false;
    let currentRun = null;
    let nextRunId = 1;
    const activeTimers = new Set();
    const activeCancellables = new Set();

    const failFinish = (error, exitCode = -1) =>
        onFinish({ok: false, report: null, isFullReport: false, error, exitCode});
    const addTimeoutSec = (sec, fn) => {
        const id = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, sec, () => { activeTimers.delete(id); return fn(); });
        activeTimers.add(id);
        return id;
    };
    const clearTimer = id => { if (id && activeTimers.has(id)) { activeTimers.delete(id); GLib.source_remove(id); } };
    const cancelAndUntrack = canc => { if (!canc) return; activeCancellables.delete(canc); try { canc.cancel(); } catch {} };

    function finalizeRun(run) {
        if (currentRun !== run || run.finalized || !run.stdoutDone || !run.procDone)
            return;
        run.finalized = true;
        clearTimer(run.watchdogId);
        run.watchdogId = 0;
        activeCancellables.delete(run.canc);
        currentRun = null;

        if (destroyed || run.cancelled)
            return;

        const exitCode = run.exitCode;
        const okExit = exitCode === EXIT_OK || exitCode === EXIT_UPDATES_AVAILABLE;
        const partialExit = exitCode === EXIT_PARTIAL;

        if (exitCode === EXIT_LOCKED) { failFinish('Another update check is already running', exitCode); return; }
        if (run.streamError) { failFinish(run.streamError, exitCode); return; }
        if (run.readError) { failFinish(run.readError, exitCode); return; }

        if (run.terminalFrame && (okExit || partialExit)) {
            const explicitSubset = isExplicitSubsetReport(run.terminalFrame);
            if (run.initialWasSubset && !explicitSubset) {
                failFinish('Subset stream cannot promote itself to a full dashboard report', exitCode);
                return;
            }
            const integrity = validateTerminalFrameIntegrity(
                run.terminalFrame,
                run.expectedTaskIds,
                {requireRequestedIds: (!explicitSubset && !run.initialWasSubset) || run.boundRequestedIds}
            );
            if (!integrity.ok) { failFinish(integrity.reason, exitCode); return; }
            const isFull = !run.initialWasSubset && !explicitSubset
                && isFullDashboardReport(run.terminalFrame, run.expectedTaskIds);
            if (!run.initialWasSubset && !explicitSubset && run.isDashboardRun && !isFull) {
                failFinish('Updater check returned an incomplete dashboard report', exitCode);
                return;
            }
            onFinish({ok: true, report: run.terminalFrame, isFullReport: isFull, partial: partialExit, error: null, exitCode});
            return;
        }

        let error;
        if (run.malformedCount > 0 && !run.gotValidFrame) error = 'Updater check returned malformed JSON';
        else if (!run.gotValidFrame) error = okExit ? 'Updater check returned no output' : `Updater check failed (exit ${exitCode})`;
        else if (!run.terminalFrame) error = 'Updater check ended before completing all checks';
        else error = `Updater check failed (exit ${exitCode})`;

        failFinish(error, exitCode);
    }

    function start(extraArgs = null, opts = null) {
        if (destroyed)
            return false;
        stop();

        if (!fileTest(updaterBin, GLib.FileTest.IS_EXECUTABLE)) {
            failFinish(`Updater binary missing at ${updaterBin}`, -1);
            return false;
        }

        const isDashboardRun = !extraArgs;
        const argv = extraArgs
            ? [updaterBin, ...extraArgs]
            : [updaterBin, '--check', '--stream', '--cleanup', 'deep', '--no-sudo', '--snapshot-file', 'none'];

        const canc = new Gio.Cancellable();
        activeCancellables.add(canc);
        const run = {
            id: nextRunId++, isDashboardRun,
            expectedTaskIds: opts?.expectedTaskIds ? toUniqueIdSet(opts.expectedTaskIds) : null,
            boundRequestedIds: false,
            sawFirstRecord: false, sawTerminal: false, initialWasSubset: false, streamError: null,
            proc: null, canc, watchdogId: 0,
            gotValidFrame: false, malformedCount: 0, terminalFrame: null, readError: null,
            stdoutDone: false, procDone: false, exitCode: -1, cancelled: false, finalized: false,
        };
        currentRun = run;

        try {
            const proc = spawnProc(
                argv,
                Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE
            );
            run.proc = proc;

            run.watchdogId = addTimeoutSec(timeoutSec, () => {
                run.watchdogId = 0;
                if (currentRun === run && !run.finalized) {
                    run.cancelled = true;
                    run.finalized = true;
                    currentRun = null;
                    cancelAndUntrack(run.canc);
                    scheduleCooperativeShutdown(run.proc, stopGraceMs);
                    if (!destroyed)
                        failFinish('Update check timed out', -1);
                }
                return GLib.SOURCE_REMOVE;
            });

            const reader = new BoundedStreamReader(proc.get_stdout_pipe(), MAX_UPDATER_FRAME_BYTES);
            const readLoop = () => {
                reader.readLineAsync(canc).then(line => {
                    if (destroyed || run.cancelled || currentRun !== run)
                        return;
                    if (line === null) {
                        run.stdoutDone = true;
                        finalizeRun(run);
                        return;
                    }
                    const text = line.trim();
                    if (text.length > 0) {
                        // R7-05: Reject any trailing record after a terminal report (pending, duplicate terminal, or malformed).
                        if (run.sawTerminal) {
                            run.streamError = run.streamError || 'Unexpected trailing record after terminal updater report';
                            readLoop();
                            return;
                        }
                        const isFirstRecord = !run.sawFirstRecord;
                        run.sawFirstRecord = true;
                        let parsed = null;
                        try {
                            parsed = JSON.parse(text);
                        } catch {
                            run.malformedCount++;
                            run.streamError = run.streamError
                                || (isFirstRecord ? 'Updater check returned malformed JSON in initial record' : 'Updater check returned malformed JSON');
                            readLoop();
                            return;
                        }
                        if (!validateUpdaterReport(parsed)) {
                            run.malformedCount++;
                            run.streamError = run.streamError
                                || (isFirstRecord ? 'Initial updater record failed schema validation' : 'Updater record failed schema validation');
                            readLoop();
                            return;
                        }
                        if (isFirstRecord) {
                            if (isExplicitSubsetReport(parsed))
                                run.initialWasSubset = true;
                            const initCheck = validateInitialFrameSelection(parsed);
                            if (!initCheck.ok) {
                                run.streamError = run.streamError || initCheck.reason;
                            } else if (run.expectedTaskIds && !setsEqual(initCheck.expectedIds, run.expectedTaskIds)) {
                                run.streamError = run.streamError || 'Initial frame selection did not match expected task selection';
                            } else {
                                run.expectedTaskIds = initCheck.expectedIds;
                                if (initCheck.hasRequestedIds)
                                    run.boundRequestedIds = true;
                            }
                        } else if (run.initialWasSubset !== isExplicitSubsetReport(parsed)) {
                            run.streamError = run.streamError || (run.initialWasSubset
                                ? 'Subset stream cannot promote itself to a full dashboard report'
                                : 'Full dashboard stream unexpectedly switched to subset mode');
                        } else {
                            // R7-05 & R8-05: Enforce selection & bound requested_task_ids on EVERY intermediate/terminal frame.
                            const selCheck = validateInitialFrameSelection(parsed, {requireRequestedIds: run.boundRequestedIds});
                            if (!selCheck.ok) {
                                run.streamError = run.streamError || selCheck.reason;
                            } else if (run.expectedTaskIds && !setsEqual(selCheck.expectedIds, run.expectedTaskIds)) {
                                run.streamError = run.streamError || 'Updater stream altered task selection mid-run';
                            } else if (selCheck.hasRequestedIds) {
                                run.boundRequestedIds = true;
                            }
                        }
                        run.gotValidFrame = true;
                        if (parsed.pending.length === 0) {
                            run.sawTerminal = true;
                            if (!run.streamError) {
                                const integrity = validateTerminalFrameIntegrity(
                                    parsed, run.expectedTaskIds, {requireRequestedIds: !run.initialWasSubset || run.boundRequestedIds}
                                );
                                if (!integrity.ok) run.streamError = integrity.reason;
                                else run.terminalFrame = parsed;
                            }
                        } else if (!run.streamError) {
                            onProgress(parsed, false);
                        }
                    }
                    readLoop();
                }).catch(e => {
                    if (destroyed || run.cancelled || currentRun !== run)
                        return;
                    run.readError = `${e?.message || e}`;
                    run.stdoutDone = true;
                    finalizeRun(run);
                });
            };
            readLoop();

            proc.wait_async(null, (p, res) => {
                try {
                    p.wait_finish(res);
                    run.exitCode = p.get_if_exited() ? p.get_exit_status() : -1;
                } catch {
                    run.exitCode = -1;
                }
                run.procDone = true;
                finalizeRun(run);
            });
            return true;
        } catch (e) {
            currentRun = null;
            cancelAndUntrack(canc);
            failFinish(`${e?.message || e}`, -1);
            return false;
        }
    }

    function stop() {
        const run = currentRun;
        if (!run)
            return;
        currentRun = null;
        run.cancelled = run.finalized = true;
        clearTimer(run.watchdogId);
        run.watchdogId = 0;
        cancelAndUntrack(run.canc);
        if (run.proc)
            scheduleCooperativeShutdown(run.proc, stopGraceMs);
    }

    function destroy() {
        if (destroyed)
            return;
        destroyed = true;
        stop();
        for (const id of Array.from(activeTimers)) { activeTimers.delete(id); try { GLib.source_remove(id); } catch {} }
        for (const canc of Array.from(activeCancellables)) { activeCancellables.delete(canc); try { canc.cancel(); } catch {} }
    }

    return {
        start, stop, destroy,
        get isRunning() { return currentRun !== null; },
        get pendingTimerCount() { return activeTimers.size; },
        get pendingCancellableCount() { return activeCancellables.size; },
        get detachedShutdownCount() { return _detachedShutdowns.size; },
    };
}
