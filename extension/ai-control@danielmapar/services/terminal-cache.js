// AI Fedora Control Center — Safe Cache File I/O, Terminal Launcher & Panel Cleanup helpers.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

export const BASH_BIN = '/usr/bin/bash';

export const APP_DBUS_PATH = '/io/github/danielmapar/AiControl';
export const APP_DBUS_XML = `<node>
  <interface name="io.github.danielmapar.AiControl">
    <method name="Open"/>
    <method name="OpenTab">
      <arg type="s" direction="in" name="tab"/>
      <arg type="s" direction="in" name="subtab"/>
    </method>
  </interface>
</node>`;

const TERMINAL_RUNNER = [
    'bin="$1"; shift',
    '"$bin" "$@"',
    'rc=$?',
    'printf "\\n--- Finished (exit %d). Press Enter to close. ---\\n" "$rc"',
    'read -r _',
    'exit "$rc"',
].join('\n');

const TEXT_DECODER = new TextDecoder('utf-8');
const TEXT_ENCODER = new TextEncoder();

export function readJsonFile(path) {
    try {
        if (!GLib.file_test(path, GLib.FileTest.IS_REGULAR))
            return null;
        const [ok, bytes] = GLib.file_get_contents(path);
        if (!ok || !bytes)
            return null;
        return JSON.parse(TEXT_DECODER.decode(bytes));
    } catch {
        return null;
    }
}

export function writeJsonFileAsync(path, obj) {
    try {
        const dir = GLib.path_get_dirname(path);
        GLib.mkdir_with_parents(dir, 0o700);
        const bytes = new GLib.Bytes(TEXT_ENCODER.encode(`${JSON.stringify(obj)}\n`));
        const file = Gio.File.new_for_path(path);
        file.replace_contents_bytes_async(
            bytes,
            null,
            false,
            Gio.FileCreateFlags.REPLACE_DESTINATION | Gio.FileCreateFlags.PRIVATE,
            null,
            (f, res) => {
                try {
                    f.replace_contents_finish(res);
                } catch {
                    // Best-effort cache write.
                }
            }
        );
    } catch {
        // Best-effort cache write.
    }
}

export function findTerminal() {
    for (const term of ['ghostty', 'ptyxis', 'gnome-terminal', 'kitty']) {
        const found = GLib.find_program_in_path(term);
        if (found)
            return {name: term, path: found};
    }
    return null;
}

export function buildTerminalArgv(term, updaterBin, extraArgs, title = 'AI Fedora Control Center') {
    const runnerArgs = [BASH_BIN, '-c', TERMINAL_RUNNER, '_', updaterBin, ...extraArgs];
    if (term.name === 'ghostty')
        return [term.path, `--title=${title}`, '-e', ...runnerArgs];
    if (term.name === 'ptyxis')
        return [term.path, '--new-window', '--', ...runnerArgs];
    return [term.path, '--title', title, '--', ...runnerArgs];
}

export function spawnUpdaterTerminal(updaterBin, extraArgs, title, onExit) {
    const term = findTerminal();
    if (!term)
        return {ok: false, error: 'No terminal found (install ghostty, ptyxis, or gnome-terminal).'};
    try {
        const proc = Gio.Subprocess.new(
            buildTerminalArgv(term, updaterBin, extraArgs, title),
            Gio.SubprocessFlags.NONE
        );
        proc.wait_async(null, () => onExit?.());
        return {ok: true, term};
    } catch (e) {
        return {ok: false, error: `Failed to launch ${term.name}: ${e?.message || e}`};
    }
}

export function removeLeftovers(panel, uuid) {
    try {
        const area = panel?.statusArea;
        if (!area)
            return;
        for (const key of Object.keys(area)) {
            if (key === uuid || key.startsWith('ai-control@')) {
                try {
                    area[key]?.destroy?.();
                } catch {
                    // Ignore already-destroyed actor.
                }
                delete area[key];
            }
        }
    } catch {
        // Ignore in minimal test harnesses.
    }
}

export function exportAppDbus(handlers) {
    try {
        const exp = Gio.DBusExportedObject.wrapJSObject(APP_DBUS_XML, handlers);
        exp.export(Gio.DBus.session, APP_DBUS_PATH);
        return exp;
    } catch (e) {
        logError(e, 'AI Control: D-Bus export failed');
        return null;
    }
}

export function computeViewportMaxHeight(layoutManager) {
    try {
        const mon = layoutManager?.primaryMonitor;
        return mon ? Math.max(380, Math.round(mon.height * 0.84) - 96) : 740;
    } catch {
        return 580;
    }
}
