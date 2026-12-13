// AI Fedora Control Center — Hardware IPC Protocol, Socket Resolution & Bounded NDJSON Reader.
// Zero GNOME Shell / St imports so this module is directly unit-testable in standalone GJS (`gjs -m`).

import GLib from 'gi://GLib';

export const DEFAULT_SOCKET = '/run/ai-control/daemon.sock';
export const MAX_IPC_FRAME_BYTES = 512 * 1024; // 512 KiB hard bound on daemon responses

const TEXT_DECODER = new TextDecoder('utf-8');

export function resolveSocketPath(
    getenv = k => GLib.getenv(k),
    fileTest = (p, t) => GLib.file_test(p, t)
) {
    if (getenv('AC_LIVE') === '0' || getenv('AI_CONTROL_NO_SOCKET') === '1')
        return null;
    const sock = getenv('AI_CONTROL_SOCK') || getenv('AI_CONTROL_SOCKET') || DEFAULT_SOCKET;
    return fileTest(sock, GLib.FileTest.EXISTS) ? sock : null;
}

function parseBoolArg(raw) {
    const s = `${raw ?? ''}`.trim().toLowerCase();
    return s === 'on' || s === 'true' || s === '1' || s === 'yes';
}

export function isMutatingRequest(reqObj) {
    if (!reqObj || typeof reqObj !== 'object')
        return true;
    return reqObj.cmd !== 'ping' && reqObj.cmd !== 'get_state' && reqObj.cmd !== 'subscribe';
}

export function translateHwArgsToRequest(args) {
    const list = args.map(a => `${a}`);
    if (list.length === 0)
        return {cmd: 'get_state'};
    const cmd = list[0];
    switch (cmd) {
    case 'ping':
        return {cmd: 'ping'};
    case 'status':
        return {cmd: 'get_state'};
    case 'auto-all':
        return {cmd: 'set_all_fans', mode: 'auto'};
    case 'max-all':
        return {cmd: 'set_all_fans', mode: 'max'};
    case 'boost-all': {
        const isRaw = list.includes('--raw');
        const v = Number.parseInt(list[1], 10);
        if (!Number.isFinite(v))
            return null;
        return isRaw
            ? {cmd: 'set_all_fans', mode: 'boost', boost_raw: Math.max(0, Math.min(255, v))}
            : {cmd: 'set_all_fans', mode: 'boost', boost_pct: Math.max(0, Math.min(100, v))};
    }
    case 'fan': {
        const fan = Number.parseInt(list[1], 10);
        const mode = list[2];
        if (!Number.isFinite(fan) || !mode)
            return null;
        if (mode === 'auto' || mode === 'max')
            return {cmd: 'set_fan', fan, mode};
        if (mode === 'boost') {
            const isRaw = list.includes('--raw');
            const v = Number.parseInt(list[3], 10);
            if (!Number.isFinite(v))
                return null;
            return isRaw
                ? {cmd: 'set_fan', fan, mode: 'boost', boost_raw: Math.max(0, Math.min(255, v))}
                : {cmd: 'set_fan', fan, mode: 'boost', boost_pct: Math.max(0, Math.min(100, v))};
        }
        if (mode === 'rpm') {
            const rpm = Number.parseInt(list[3], 10);
            if (!Number.isFinite(rpm))
                return null;
            return {cmd: 'set_fan', fan, mode: 'rpm', target_rpm: Math.max(0, rpm)};
        }
        return null;
    }
    case 'temp-cap': {
        const raw = (list[1] || 'off').toLowerCase().replace(/[°c]/g, '');
        if (raw === 'off' || raw === 'none' || raw === 'auto' || raw === '0')
            return {cmd: 'set_temp_cap', max_temp_c: null};
        const c = Number.parseInt(raw, 10);
        if (!Number.isFinite(c))
            return null;
        return {cmd: 'set_temp_cap', max_temp_c: c};
    }
    case 'profile': {
        const p = list[1];
        if (!p)
            return null;
        return {cmd: 'set_profile', profile: p === 'auto' || p === 'none' ? null : p};
    }
    case 'power': {
        const field = list[1];
        const rawVal = list[2];
        if (!field || rawVal === undefined)
            return null;
        let value;
        if (rawVal === 'auto' || rawVal === 'none' || rawVal === 'null')
            value = null;
        else if (field === 'max_temp_c')
            value = rawVal.toLowerCase() === 'off' ? null : Number.parseInt(rawVal, 10);
        else if (field === 'turbo_enabled' || field === 'hwp_dynamic_boost')
            value = parseBoolArg(rawVal);
        else if (field === 'cpu_pl1_w' || field === 'cpu_pl2_w' || field === 'gpu_limit_w' || field === 'tcc_offset_c')
            value = Number.parseInt(rawVal, 10);
        else
            value = rawVal;
        return {cmd: 'set_power_field', field, value};
    }
    case 'uncap':
        return {cmd: 'uncap_max_watts'};
    case 'stock':
        return {cmd: 'reset_power_stock'};
    case 'optimize':
        return {cmd: 'optimize', action: list[1] || 'apply'};
    case 'light':
    case 'lights': {
        const sub = list[1];
        if (sub === 'set' || sub === 'color')
            return {cmd: 'light', op: 'set_color', color: list[2] || 'cyan'};
        if (sub === 'mode') {
            const req = {cmd: 'light', op: 'set_mode', mode: list[2] || 'static'};
            if (list[3])
                req.color1 = list[3];
            if (list[4])
                req.color2 = list[4];
            return req;
        }
        if (sub === 'brightness')
            return {cmd: 'light', op: 'set_brightness', brightness: Number.parseInt(list[2], 10) || 0};
        if (sub === 'speed')
            return {cmd: 'light', op: 'set_speed', speed: Number.parseInt(list[2], 10) || 50};
        if (sub === 'zone')
            return {cmd: 'light', op: 'set_zone', zone: list[2] || 'all', on: parseBoolArg(list[3])};
        if (sub === 'off')
            return {cmd: 'light', op: 'stealth_off'};
        if (sub === 'on')
            return {cmd: 'light', op: 'all_on'};
        return null;
    }
    default:
        return null;
    }
}

export class BoundedLineReader {
    constructor(inputStream, maxBytes = MAX_IPC_FRAME_BYTES, {requireNewline = true} = {}) {
        this._stream = inputStream;
        this._maxBytes = maxBytes;
        this._requireNewline = requireNewline;
        this._chunks = [];
        this._pendingBytes = 0;
        this._rem = null;
    }

    _assemble(tailSlice, tailLen) {
        if (this._pendingBytes === 0)
            return tailLen > 0 ? tailSlice.subarray(0, tailLen) : new Uint8Array(0);
        const out = new Uint8Array(this._pendingBytes + tailLen);
        let off = 0;
        for (const c of this._chunks) {
            out.set(c, off);
            off += c.length;
        }
        if (tailLen > 0)
            out.set(tailSlice.subarray(0, tailLen), off);
        this._chunks = [];
        this._pendingBytes = 0;
        return out;
    }

    _reset() {
        this._chunks = [];
        this._pendingBytes = 0;
        this._rem = null;
    }

    readLineAsync(cancellable) {
        return new Promise((resolve, reject) => {
            // O(N) chunk-queue extraction: scan only newly arrived bytes, allocate once on newline.
            if (this._rem !== null) {
                const nl = this._rem.indexOf(0x0a);
                if (nl !== -1) {
                    if (nl > this._maxBytes) {
                        this._reset();
                        reject(new Error(`IPC frame exceeded ${this._maxBytes} byte limit`));
                        return;
                    }
                    const lineBytes = this._rem.subarray(0, nl);
                    this._rem = nl + 1 < this._rem.length ? this._rem.subarray(nl + 1) : null;
                    resolve(TEXT_DECODER.decode(lineBytes).replace(/\r$/, ''));
                    return;
                }
                if (this._rem.length > this._maxBytes) {
                    this._reset();
                    reject(new Error(`IPC frame exceeded ${this._maxBytes} byte limit`));
                    return;
                }
                this._chunks.push(this._rem);
                this._pendingBytes += this._rem.length;
                this._rem = null;
            }

            const readChunk = () => {
                this._stream.read_bytes_async(8192, GLib.PRIORITY_DEFAULT, cancellable, (stream, res) => {
                    try {
                        const gbytes = stream.read_bytes_finish(res);
                        const chunk = gbytes ? gbytes.get_data() : null;
                        if (!chunk || chunk.length === 0) {
                            if (this._pendingBytes > 0) {
                                if (this._requireNewline) {
                                    this._reset();
                                    reject(new Error('Truncated IPC frame before newline (EOF)'));
                                } else {
                                    const tail = this._assemble(null, 0);
                                    resolve(TEXT_DECODER.decode(tail).replace(/\r$/, ''));
                                }
                            } else {
                                resolve(null);
                            }
                            return;
                        }
                        const nl = chunk.indexOf(0x0a);
                        if (nl !== -1) {
                            if (this._pendingBytes + nl > this._maxBytes) {
                                this._reset();
                                reject(new Error(`IPC frame exceeded ${this._maxBytes} byte limit`));
                                return;
                            }
                            const lineBytes = this._assemble(chunk, nl);
                            this._rem = nl + 1 < chunk.length ? chunk.subarray(nl + 1) : null;
                            resolve(TEXT_DECODER.decode(lineBytes).replace(/\r$/, ''));
                            return;
                        }
                        if (this._pendingBytes + chunk.length > this._maxBytes) {
                            this._reset();
                            reject(new Error(`IPC frame exceeded ${this._maxBytes} byte limit`));
                            return;
                        }
                        this._chunks.push(chunk);
                        this._pendingBytes += chunk.length;
                        readChunk();
                    } catch (e) {
                        reject(e);
                    }
                });
            };
            readChunk();
        });
    }
}
