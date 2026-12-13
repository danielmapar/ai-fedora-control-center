// Automated GJS static linter & hygiene gate for AI Fedora Control Center.
// Run with: gjs -m verify/lint-js.mjs

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';

const MAX_EXT_LINES = 550;
const DEC = new TextDecoder('utf-8');

const scriptFile = Gio.File.new_for_uri(import.meta.url);
const verifyDir = scriptFile.get_parent().get_path();
const repoRoot = GLib.path_get_dirname(verifyDir);
const extRoot = GLib.build_filenamev([repoRoot, 'extension', 'ai-control@danielmapar']);

const errors = [];
let filesChecked = 0;

function collectJsFiles(dir, out = []) {
    const f = Gio.File.new_for_path(dir);
    if (!f.query_exists(null))
        return out;
    const enumerator = f.enumerate_children('standard::name,standard::type', Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, null);
    let info;
    while ((info = enumerator.next_file(null)) !== null) {
        const name = info.get_name();
        const full = GLib.build_filenamev([dir, name]);
        if (info.get_file_type() === Gio.FileType.DIRECTORY) {
            if (!name.startsWith('out-'))
                collectJsFiles(full, out);
        } else if (name.endsWith('.js') || name.endsWith('.mjs')) {
            out.push(full);
        }
    }
    enumerator.close(null);
    return out;
}

function checkSyntax(filePath) {
    const nodeBin = GLib.find_program_in_path('node');
    if (!nodeBin)
        return;
    const proc = Gio.Subprocess.new(
        [nodeBin, '--input-type=module', '--check'],
        Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDERR_PIPE
    );
    const [, raw] = GLib.file_get_contents(filePath);
    const [, , stderr] = proc.communicate_utf8(DEC.decode(raw), null);
    if (!proc.get_successful())
        errors.push(`${filePath}: JS syntax error: ${(stderr || '').trim().split('\n')[0]}`);
}

const extFiles = collectJsFiles(extRoot).sort();
const verifyFiles = collectJsFiles(verifyDir).sort();

// 1. No generated stylesheet.css in source checkout
const genCss = GLib.build_filenamev([extRoot, 'stylesheet.css']);
if (GLib.file_test(genCss, GLib.FileTest.EXISTS))
    errors.push(`${genCss}: generated stylesheet.css must not exist in source checkout`);

// 2. Lint every extension module
for (const filePath of extFiles) {
    filesChecked++;
    const rel = filePath.slice(repoRoot.length + 1);
    const [, raw] = GLib.file_get_contents(filePath);
    const text = DEC.decode(raw);
    const lines = text.split('\n');

    checkSyntax(filePath);

    if (lines.length > MAX_EXT_LINES)
        errors.push(`${rel}: ${lines.length} lines exceeds max ${MAX_EXT_LINES}`);

    lines.forEach((line, idx) => {
        const ln = idx + 1;
        const trimmed = line.trim();
        if (trimmed.startsWith('//') || trimmed.startsWith('*'))
            return;

        // Zero static relative imports (ensures single-graph ?v=<tag> hot-reload)
        if (/^\s*import\s+.+\s+from\s+['"]\.\.?\//.test(line))
            errors.push(`${rel}:${ln}: static relative import breaks ?v=<tag> single-graph hot-reload`);

        // Security hygiene: never look up pkexec/sudo/bash in PATH or pass bare names
        if (/find_program_in_path\s*\(\s*['"](?:pkexec|sudo|bash|sh)['"]\s*\)/.test(line))
            errors.push(`${rel}:${ln}: forbidden PATH lookup for privileged/shell binary`);

        if (/\[\s*['"](?:pkexec|sudo|bash)['"]\s*,/.test(line))
            errors.push(`${rel}:${ln}: bare executable in argv[0]; use absolute /usr/bin/* path`);

        if (/pkexec.*install\.sh|PKEXEC_BIN.*install\.sh/.test(line))
            errors.push(`${rel}:${ln}: forbidden pkexec invocation of mutable checkout install.sh`);
    });
}

// 3. Syntax-check verify/*.js & verify/**/*.mjs
for (const filePath of verifyFiles) {
    filesChecked++;
    checkSyntax(filePath);
}

if (errors.length > 0) {
    for (const err of errors)
        printerr(`LINT FAIL: ${err}`);
    printerr(`\nlint-js: ${errors.length} violation(s) across ${filesChecked} files`);
    imports.system.exit(1);
}

print(`lint-js: PASS (${filesChecked} files checked, ${extFiles.length} extension modules <= ${MAX_EXT_LINES}L, 0 static sibling imports, 0 security violations)`);
