// AI Fedora Control Center — Hardware IPC Stream & Command Client.
// Receives ipcMod & installMod via factory opts (zero static sibling imports).
// R2-08: Snapshot rendering executes strictly outside transport fallback handling so a UI
// exception after a confirmed reply can NEVER replay a hardware mutation.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

export const HW_CMD_TIMEOUT_S = 20;
export const HW_STREAM_INTERVAL_MS = 1000;
export const HW_RECONNECT_MS = 1000;

const TEXT_ENCODER = new TextEncoder();

function clip(v, n = 160) {
    const s = `${v ?? ''}`;
    return s.length > n ? `${s.slice(0, n - 1)}…` : s;
}

export function createHardwareClient({
    ipcMod,
    installMod,
    hwBin,
    extPath = '',
    homeDir = GLib.get_home_dir(),
    getenv = k => GLib.getenv(k),
    fileTest = (p, t) => GLib.file_test(p, t),
    lstatFn = null,
    spawnSubprocess = null,
    onSnapshot = () => {},
    onStreamState = () => {},
    onError = () => {},
    shouldReconnect = () => false,
    onDaemonInstalled = () => {},
} = {}) {
    const {
        BoundedLineReader, MAX_IPC_FRAME_BYTES, isMutatingRequest,
        resolveSocketPath, translateHwArgsToRequest,
    } = ipcMod;
    const {buildDaemonInstallPlan, defaultLstat} = installMod;
    const effectiveLstat = lstatFn ?? defaultLstat;
    const spawnProc = spawnSubprocess ?? ((argv, flags) => Gio.Subprocess.new(argv, flags));

    let destroyed = false;
    let streamConn = null;
    let streamProc = null;
    let streamCanc = null;
    let streamActive = false;
    let viaSocket = false;
    let reconnectTimerId = 0;
    let pkexecInFlight = false;

    const activeCancellables = new Set();
    const activeTimers = new Set();

    const trackCanc = canc => { activeCancellables.add(canc); return canc; };
    const untrackCanc = canc => { activeCancellables.delete(canc); };
    const addTimer = (isSec, val, fn) => {
        const reg = isSec ? GLib.timeout_add_seconds : GLib.timeout_add;
        const id = reg(GLib.PRIORITY_DEFAULT, val, () => { activeTimers.delete(id); return fn(); });
        activeTimers.add(id);
        return id;
    };
    const clearTimer = id => { if (id && activeTimers.has(id)) { activeTimers.delete(id); GLib.source_remove(id); } };
    const notifyStream = () => onStreamState({active: streamActive, viaSocket});

    function scheduleReconnect() {
        if (destroyed || !shouldReconnect() || reconnectTimerId)
            return;
        reconnectTimerId = addTimer(false, HW_RECONNECT_MS, () => {
            reconnectTimerId = 0;
            if (!destroyed && shouldReconnect() && !streamConn && !streamProc)
                startStream();
            return GLib.SOURCE_REMOVE;
        });
    }

    function closeStreamConn(conn, tryReconnect) {
        if (streamConn !== conn)
            return;
        try { conn.close(null); } catch {}
        streamConn = null;
        streamActive = false;
        viaSocket = false;
        if (!destroyed) {
            notifyStream();
            if (tryReconnect)
                scheduleReconnect();
        }
    }

    function startSocketStream(sockPath) {
        const canc = trackCanc(new Gio.Cancellable());
        streamCanc = canc;
        const client = new Gio.SocketClient();
        const addr = Gio.UnixSocketAddress.new(sockPath);

        client.connect_async(addr, canc, (c, res) => {
            if (destroyed || canc.is_cancelled() || streamCanc !== canc) {
                untrackCanc(canc);
                return;
            }
            let conn;
            try {
                conn = c.connect_finish(res);
            } catch {
                untrackCanc(canc);
                if (streamCanc === canc) {
                    streamCanc = null;
                    startProcStream();
                }
                return;
            }
            streamConn = conn;
            viaSocket = true;
            streamActive = true;
            notifyStream();

            const reqBytes = TEXT_ENCODER.encode(
                `${JSON.stringify({cmd: 'subscribe', interval_ms: HW_STREAM_INTERVAL_MS})}\n`
            );
            conn.get_output_stream().write_all_async(reqBytes, GLib.PRIORITY_DEFAULT, canc, (os, wRes) => {
                if (destroyed || canc.is_cancelled() || streamConn !== conn)
                    return;
                try {
                    os.write_all_finish(wRes);
                } catch {
                    untrackCanc(canc);
                    closeStreamConn(conn, true);
                    return;
                }
                const reader = new BoundedLineReader(conn.get_input_stream(), MAX_IPC_FRAME_BYTES);
                const readLoop = () => {
                    reader.readLineAsync(canc).then(line => {
                        if (destroyed || canc.is_cancelled() || streamConn !== conn)
                            return;
                        if (line === null) {
                            untrackCanc(canc);
                            closeStreamConn(conn, true);
                            return;
                        }
                        const text = line.trim();
                        if (text.startsWith('{')) {
                            try {
                                const parsed = JSON.parse(text);
                                if (parsed.ok === false && parsed.error && !parsed.fans && !parsed.power) {
                                    onError(parsed.error);
                                    untrackCanc(canc);
                                    closeStreamConn(conn, true);
                                    return;
                                }
                                onSnapshot(parsed, false);
                            } catch {
                                // Ignore malformed frame.
                            }
                        }
                        readLoop();
                    }).catch(() => {
                        untrackCanc(canc);
                        closeStreamConn(conn, true);
                    });
                };
                readLoop();
            });
        });
    }

    function startProcStream() {
        if (destroyed || streamProc)
            return;
        if (!fileTest(hwBin, GLib.FileTest.IS_EXECUTABLE)) {
            streamActive = false;
            viaSocket = false;
            onError(`Hardware CLI missing at ${hwBin}`);
            notifyStream();
            return;
        }

        const canc = trackCanc(new Gio.Cancellable());
        streamCanc = canc;
        try {
            const proc = spawnProc(
                [hwBin, 'stream', '--interval-ms', `${HW_STREAM_INTERVAL_MS}`],
                Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE
            );
            streamProc = proc;
            viaSocket = false;
            streamActive = true;
            notifyStream();

            let procCleared = false;
            const clearProc = () => {
                if (procCleared)
                    return;
                procCleared = true;
                untrackCanc(canc);
                if (streamProc === proc) {
                    streamProc = null;
                    streamActive = false;
                    if (!destroyed) { notifyStream(); scheduleReconnect(); }
                }
            };
            const reader = new BoundedLineReader(proc.get_stdout_pipe(), MAX_IPC_FRAME_BYTES);
            const readLoop = () => {
                reader.readLineAsync(canc).then(line => {
                    if (destroyed || canc.is_cancelled() || streamProc !== proc)
                        return;
                    if (line === null) { clearProc(); return; }
                    const text = line.trim();
                    if (text.startsWith('{')) {
                        try { onSnapshot(JSON.parse(text), false); } catch {}
                    }
                    readLoop();
                }).catch(clearProc);
            };
            readLoop();
            // Pass null cancellable to wait_async so stdout read_bytes_async and subprocess
            // wait never share one Gio.Cancellable across GLib handler lists (avoids handler_unref_R).
            proc.wait_async(null, (p, res) => {
                try { p.wait_finish(res); } catch {}
                clearProc();
            });
        } catch (e) {
            untrackCanc(canc);
            streamActive = false;
            onError(clip(e?.message || `${e}`, 120));
            notifyStream();
        }
    }

    function startStream() {
        if (destroyed || streamConn || streamProc)
            return;
        clearTimer(reconnectTimerId);
        reconnectTimerId = 0;
        const sockPath = resolveSocketPath(getenv, fileTest);
        if (sockPath)
            startSocketStream(sockPath);
        else
            startProcStream();
    }

    function stopStream() {
        clearTimer(reconnectTimerId);
        reconnectTimerId = 0;
        if (streamCanc) {
            try { streamCanc.cancel(); } catch {}
            untrackCanc(streamCanc);
            streamCanc = null;
        }
        if (streamConn) {
            try { streamConn.close(null); } catch {}
            streamConn = null;
        }
        if (streamProc) {
            try { streamProc.send_signal(15); } catch {}
            try { streamProc.force_exit(); } catch {}
            streamProc = null;
        }
        streamActive = false;
        viaSocket = false;
        notifyStream();
    }

    function sendSocketRequest(sockPath, reqObj) {
        return new Promise((resolve, reject) => {
            if (destroyed) {
                const err = new Error('Hardware client destroyed');
                err.phase = 'pre-send';
                reject(err);
                return;
            }
            const canc = trackCanc(new Gio.Cancellable());
            let phase = 'pre-send';
            let settled = false;
            let conn = null;

            const timeoutId = addTimer(true, HW_CMD_TIMEOUT_S, () => {
                try { canc.cancel(); } catch {}
                return GLib.SOURCE_REMOVE;
            });

            const finish = (err, val) => {
                if (settled)
                    return;
                settled = true;
                clearTimer(timeoutId);
                untrackCanc(canc);
                if (conn) {
                    try { conn.close(null); } catch {}
                    conn = null;
                }
                if (err) {
                    if (!err.phase)
                        err.phase = phase;
                    err.ambiguous = phase === 'post-send';
                    reject(err);
                } else {
                    resolve(val);
                }
            };

            const client = new Gio.SocketClient();
            const addr = Gio.UnixSocketAddress.new(sockPath);
            client.connect_async(addr, canc, (c, res) => {
                try {
                    conn = c.connect_finish(res);
                } catch (e) {
                    finish(e);
                    return;
                }
                phase = 'post-send';
                const payload = TEXT_ENCODER.encode(`${JSON.stringify(reqObj)}\n`);
                conn.get_output_stream().write_all_async(payload, GLib.PRIORITY_DEFAULT, canc, (os, wRes) => {
                    try {
                        os.write_all_finish(wRes);
                    } catch (e) {
                        finish(e);
                        return;
                    }
                    const reader = new BoundedLineReader(conn.get_input_stream(), MAX_IPC_FRAME_BYTES);
                    reader.readLineAsync(canc).then(line => {
                        if (line === null || !line.trim()) {
                            finish(new Error('Empty reply from ai-controld'));
                            return;
                        }
                        try {
                            finish(null, JSON.parse(line.trim()));
                        } catch (e) {
                            finish(e);
                        }
                    }).catch(e => finish(e));
                });
            });
        });
    }

    function runHwCmdSubprocess(args) {
        return new Promise((resolve, reject) => {
            if (destroyed) {
                reject(new Error('Hardware client destroyed'));
                return;
            }
            if (!fileTest(hwBin, GLib.FileTest.IS_EXECUTABLE)) {
                reject(new Error(`Missing ${hwBin}`));
                return;
            }
            const argv = [hwBin, '--json', ...args.map(a => `${a}`)];
            const canc = trackCanc(new Gio.Cancellable());
            let timeoutId = 0;
            try {
                const proc = spawnProc(
                    argv,
                    Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
                );
                timeoutId = addTimer(true, HW_CMD_TIMEOUT_S, () => {
                    timeoutId = 0;
                    try { canc.cancel(); } catch {}
                    try { proc.force_exit(); } catch {}
                    return GLib.SOURCE_REMOVE;
                });
                proc.communicate_utf8_async(null, canc, (p, res) => {
                    clearTimer(timeoutId);
                    timeoutId = 0;
                    untrackCanc(canc);
                    let stdout = '';
                    let stderr = '';
                    try {
                        [, stdout, stderr] = p.communicate_utf8_finish(res);
                    } catch (e) {
                        reject(e);
                        return;
                    }
                    const out = (stdout || '').trim();
                    if (out.startsWith('{')) {
                        let parsed;
                        try {
                            parsed = JSON.parse(out);
                        } catch (e) {
                            reject(e);
                            return;
                        }
                        try {
                            if (!destroyed && (parsed.fans || parsed.power || parsed.sys_metrics))
                                onSnapshot(parsed, parsed.ok !== false);
                        } catch (renderErr) {
                            reject(renderErr);
                            return;
                        }
                        resolve(parsed);
                        return;
                    }
                    if (p.get_successful())
                        resolve({ok: true, output: out});
                    else
                        reject(new Error(clip((stderr || out || `exit ${p.get_exit_status()}`).trim(), 160)));
                });
            } catch (e) {
                clearTimer(timeoutId);
                untrackCanc(canc);
                reject(e);
            }
        });
    }

    async function runHwCmd(args) {
        if (destroyed)
            throw new Error('Hardware client destroyed');

        const sockPath = resolveSocketPath(getenv, fileTest);
        const reqObj = sockPath ? translateHwArgsToRequest(args) : null;
        if (sockPath && reqObj) {
            let parsed = null;
            let transportErr = null;
            try {
                parsed = await sendSocketRequest(sockPath, reqObj);
            } catch (err) {
                transportErr = err;
            }

            if (!transportErr) {
                // R2-08: Render strictly OUTSIDE transport fallback catch so UI throws never replay mutations!
                if (!destroyed && (parsed.fans || parsed.power || parsed.sys_metrics))
                    onSnapshot(parsed, parsed.ok !== false);
                return parsed;
            }

            if (destroyed)
                throw transportErr;

            // Only confirmed pre-transmission failures (or read-only queries) may fall back to CLI.
            if (!isMutatingRequest(reqObj) || transportErr.phase === 'pre-send')
                return runHwCmdSubprocess(args);

            // Ambiguous post-send mutation failure: reconcile read-only state ONLY, NEVER replay mutation.
            try {
                const fresh = await sendSocketRequest(sockPath, {cmd: 'get_state'});
                if (!destroyed && (fresh.fans || fresh.power || fresh.sys_metrics))
                    onSnapshot(fresh, fresh.ok !== false);
            } catch {
                try {
                    await runHwCmdSubprocess(['status']);
                } catch {
                    // Best-effort read-only reconciliation only.
                }
            }
            const ambiguousErr = new Error(
                'Command was sent, but the daemon reply was lost or invalid — refreshed live state; verify before retrying.'
            );
            ambiguousErr.ambiguous = true;
            throw ambiguousErr;
        }
        return runHwCmdSubprocess(args);
    }

    function getDaemonInstallPlan() {
        return buildDaemonInstallPlan({extPath, homeDir, lstatFn: effectiveLstat});
    }

    function installDaemonViaPkexec() {
        return new Promise((resolve, reject) => {
            if (destroyed) {
                reject(new Error('Hardware client destroyed'));
                return;
            }
            if (pkexecInFlight) {
                reject(new Error('Password prompt already open'));
                return;
            }
            const plan = getDaemonInstallPlan();
            if (!plan.ok || !plan.argv) {
                reject(new Error(plan.reason));
                return;
            }
            const canc = trackCanc(new Gio.Cancellable());
            pkexecInFlight = true;
            try {
                const proc = spawnProc(
                    plan.argv,
                    Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
                );
                proc.communicate_utf8_async(null, canc, (p, res) => {
                    pkexecInFlight = false;
                    untrackCanc(canc);
                    try {
                        const [, stdout, stderr] = p.communicate_utf8_finish(res);
                        if (p.get_successful()) {
                            if (!destroyed)
                                onDaemonInstalled();
                            resolve({ok: true, output: (stdout || '').trim()});
                        } else {
                            const code = p.get_exit_status();
                            const msg = code === 126 || code === 127
                                ? 'Authentication cancelled'
                                : clip((stderr || stdout || `exit ${code}`).trim(), 160);
                            reject(new Error(msg));
                        }
                    } catch (e) {
                        reject(e);
                    }
                });
            } catch (e) {
                pkexecInFlight = false;
                untrackCanc(canc);
                reject(e);
            }
        });
    }

    function destroy() {
        if (destroyed)
            return;
        destroyed = true;
        stopStream();
        for (const id of Array.from(activeTimers)) {
            activeTimers.delete(id);
            try { GLib.source_remove(id); } catch {}
        }
        for (const canc of Array.from(activeCancellables)) {
            activeCancellables.delete(canc);
            try { canc.cancel(); } catch {}
        }
    }

    return {
        startStream,
        stopStream,
        runHwCmd,
        sendSocketRequest,
        getDaemonInstallPlan,
        installDaemonViaPkexec,
        destroy,
        get isStreamActive() { return streamActive; },
        get isViaSocket() { return viaSocket; },
        get activeConn() { return streamConn; },
        get activeProc() { return streamProc; },
        get pendingTimerCount() { return activeTimers.size; },
        get pendingCancellableCount() { return activeCancellables.size; },
    };
}
