// AI Fedora Control Center — Hardened Privileged Daemon Install Policy (R2-01 / AC-SEC-1 / AC-SEC-5).
// Strictly NEVER executes mutable user-writable checkout scripts under pkexec.
// Only permits `/usr/bin/pkexec /usr/local/libexec/ai-control-daemon-ctl upgrade` when that
// root-owned (uid 0), non-symlink, non-group/world-writable helper exists; otherwise returns a
// safe manual terminal instruction for developer checkout installs.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

export const PKEXEC_BIN = '/usr/bin/pkexec';
export const ROOT_DAEMON_CTL = '/usr/local/libexec/ai-control-daemon-ctl';

const TEXT_DECODER = new TextDecoder('utf-8');

export function defaultLstat(path) {
    try {
        const f = Gio.File.new_for_path(path);
        const info = f.query_info(
            'standard::is-symlink,standard::type,unix::uid,unix::mode',
            Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS,
            null
        );
        return {
            exists: true,
            isSymlink: info.get_is_symlink(),
            isDir: info.get_file_type() === Gio.FileType.DIRECTORY,
            isRegular: info.get_file_type() === Gio.FileType.REGULAR,
            uid: info.get_attribute_uint32('unix::uid'),
            mode: info.get_attribute_uint32('unix::mode'),
        };
    } catch {
        return {exists: false, isSymlink: false, isDir: false, isRegular: false, uid: -1, mode: 0};
    }
}

// Reliable process EUID via Gio.Credentials (works identically in normal sessions & user namespaces,
// avoiding the /proc/self NOFOLLOW_SYMLINKS 65534 overflow-uid pitfall).
export function getCurrentUid(lstatFn = defaultLstat, homeDir = GLib.get_home_dir()) {
    try {
        const creds = Gio.Credentials.new();
        const uid = creds.get_unix_user();
        if (Number.isInteger(uid) && uid >= 0)
            return uid;
    } catch {
        // Fallback below if Gio.Credentials is unavailable.
    }
    const homeStat = lstatFn(homeDir);
    return homeStat.exists && homeStat.uid >= 0 ? homeStat.uid : -1;
}

function normalizePosixPath(p) {
    if (!p || typeof p !== 'string' || !p.startsWith('/'))
        return null;
    const parts = p.split('/').filter(Boolean);
    if (parts.some(seg => seg === '..' || seg === '.'))
        return null;
    return `/${parts.join('/')}`;
}

export function validateTrustedCheckoutPath(targetPath, {
    homeDir = GLib.get_home_dir(),
    expectedUid = null,
    expectDir = false,
    lstatFn = defaultLstat,
} = {}) {
    const normHome = normalizePosixPath(homeDir);
    const normTarget = normalizePosixPath(targetPath);
    if (!normHome || !normTarget)
        return {ok: false, reason: 'Path must be an absolute normalized path without traversal segments'};

    if (normTarget !== normHome && !normTarget.startsWith(`${normHome}/`))
        return {ok: false, reason: `Refusing path outside home directory (${normHome})`};

    const uid = expectedUid ?? getCurrentUid(lstatFn, normHome);
    if (uid < 0)
        return {ok: false, reason: 'Could not verify current user UID'};

    const rel = normTarget.slice(normHome.length).split('/').filter(Boolean);
    const chain = [normHome];
    let cur = normHome;
    for (const seg of rel) {
        cur = `${cur}/${seg}`;
        chain.push(cur);
    }

    for (let i = 0; i < chain.length; i++) {
        const p = chain[i];
        const st = lstatFn(p);
        if (!st.exists)
            return {ok: false, reason: `Required path missing: ${p}`};
        if (st.isSymlink)
            return {ok: false, reason: `Refusing symlink in path: ${p}`};
        if (st.uid !== uid)
            return {ok: false, reason: `Refusing path not owned by current user (uid ${uid}): ${p}`};
        if ((st.mode & 0o022) !== 0)
            return {ok: false, reason: `Refusing group/world-writable path (mode ${(st.mode & 0o777).toString(8)}): ${p}`};
        if (i < chain.length - 1 && !st.isDir)
            return {ok: false, reason: `Expected directory in path: ${p}`};
    }

    const leaf = lstatFn(normTarget);
    if (expectDir && !leaf.isDir)
        return {ok: false, reason: `Expected directory: ${normTarget}`};
    if (!expectDir && !leaf.isRegular)
        return {ok: false, reason: `Expected regular file: ${normTarget}`};

    return {ok: true, path: normTarget};
}

export function buildDaemonInstallPlan({
    extPath = '',
    homeDir = GLib.get_home_dir(),
    expectedUid = null,
    readFileText = null,
    lstatFn = defaultLstat,
} = {}) {
    // 1. ONLY a verified root-owned, non-symlink, non-group/world-writable helper may run via pkexec.
    const helperSt = lstatFn(ROOT_DAEMON_CTL);
    if (
        helperSt.exists
        && !helperSt.isSymlink
        && helperSt.isRegular
        && helperSt.uid === 0
        && (helperSt.mode & 0o022) === 0
        && (helperSt.mode & 0o111) !== 0
    ) {
        return {
            ok: true,
            mode: 'helper',
            argv: [PKEXEC_BIN, ROOT_DAEMON_CTL, 'upgrade'],
            manualCmd: 'sudo /usr/local/libexec/ai-control-daemon-ctl upgrade',
        };
    }

    // 2. Mutable user checkouts NEVER execute automatically under pkexec (R2-01).
    // Resolve a verified checkout hint solely for a copyable manual terminal command.
    let checkoutDisplay = '~/Desktop/Workspace/ai-fedora-control-center';
    const rrPath = extPath ? GLib.build_filenamev([extPath, 'repo-root']) : '';
    if (rrPath) {
        try {
            let txt = null;
            if (readFileText) {
                txt = readFileText(rrPath);
            } else {
                const rrCheck = validateTrustedCheckoutPath(rrPath, {homeDir, expectedUid, expectDir: false, lstatFn});
                if (rrCheck.ok) {
                    const [ok, bytes] = GLib.file_get_contents(rrPath);
                    if (ok && bytes)
                        txt = TEXT_DECODER.decode(bytes);
                }
            }
            if (txt && txt.trim()) {
                const candidate = txt.trim();
                const dirCheck = validateTrustedCheckoutPath(candidate, {homeDir, expectedUid, expectDir: true, lstatFn});
                if (dirCheck.ok)
                    checkoutDisplay = dirCheck.path;
            }
        } catch {
            // Keep default manual hint.
        }
    }

    const manualCmd = `cd ${checkoutDisplay} && sudo ./install.sh --daemon`;
    return {
        ok: false,
        mode: 'manual',
        argv: null,
        manualCmd,
        reason: `Automatic privileged install requires root-owned ${ROOT_DAEMON_CTL}. Run in terminal: ${manualCmd}`,
    };
}
