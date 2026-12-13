use crate::ctx::{InheritedPath, RunContext};
use crate::model::{Status, TaskResult, fmt_bytes};
use crate::paths::RPM_BIN;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn read_dir_entries_strict(
    dir: &Path,
    label: &str,
    dry_run: bool,
    scan_issues: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> Vec<fs::DirEntry> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            let msg = format!("cannot read {label} ({}): {e}", dir.display());
            if dry_run {
                scan_issues.push(msg);
            } else {
                errors.push(msg);
            }
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for entry_res in rd {
        match entry_res {
            Ok(e) => out.push(e),
            Err(e) => {
                let msg = format!("cannot read entry in {label} ({}): {e}", dir.display());
                if dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
            }
        }
    }
    out
}

/// Strictly match numeric dotted semver strings `^\d+(\.\d+){1,3}$` (e.g. `2.1.104`, `2.24.1`).
/// Rejects arbitrary non-version names (`notes`, `backup`, `current`, `v2`, etc.) (R12-06).
pub(crate) fn parse_strict_semver(name: &str) -> Option<Vec<u64>> {
    let parts: Vec<&str> = name.split('.').collect();
    if !(2..=4).contains(&parts.len()) {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for p in parts {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(p.parse::<u64>().ok()?);
    }
    Some(nums)
}

type CpythonFamily = (u64, u64, String);

struct CpythonCandidate {
    patch: u64,
    name: String,
    path: PathBuf,
    real: PathBuf,
}

/// Strictly parse uv Python directory names `cpython-<major>.<minor>.<patch>-<platform>` (R12-06).
/// Returns `((major, minor, platform_suffix), patch)` so supersession only compares patches within
/// the EXACT SAME `(major, minor, platform_suffix)` compatible family!
pub(crate) fn parse_cpython_dirname(name: &str) -> Option<(CpythonFamily, u64)> {
    let rest = name.strip_prefix("cpython-")?;
    let (ver_str, platform) = rest.split_once('-')?;
    if platform.is_empty()
        || !platform
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    let vparts: Vec<&str> = ver_str.split('.').collect();
    if vparts.len() != 3
        || vparts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let major = vparts[0].parse::<u64>().ok()?;
    let minor = vparts[1].parse::<u64>().ok()?;
    let patch = vparts[2].parse::<u64>().ok()?;
    Some(((major, minor, platform.to_string()), patch))
}

/// Verify expected AWS CLI v2 directory layout: `<dir>/bin` is a non-symlink directory containing
/// non-symlink regular file `<dir>/bin/aws`, distinguishing `NotFound` (`Ok(false)`) from
/// permission/I/O errors (`Err(...)`) (R12-06 / R17-09).
fn has_valid_aws_cli_layout_strict(dir: &Path) -> Result<bool, String> {
    let bin_dir = dir.join("bin");
    match fs::symlink_metadata(&bin_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot stat {}: {e}", bin_dir.display())),
    }
    let aws_bin = bin_dir.join("aws");
    match fs::symlink_metadata(&aws_bin) {
        Ok(m) => Ok(!m.file_type().is_symlink() && m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot stat {}: {e}", aws_bin.display())),
    }
}

/// Verify expected uv CPython installation layout (R12-06 / R13-05):
/// Verify expected CPython installation layout strictly (R13-05 / R18-08):
/// - `<dir>/bin` MUST be a non-symlink directory.
/// - `<dir>/bin/python3` or `<dir>/bin/python` MUST resolve (following internal symlinks) to a
///   regular executable file (`is_file()` AND `mode & 0o111 != 0`, NEVER a directory or dangling
///   symlink!) whose canonical path resides STRICTLY inside `<dir>`!
///
/// Distinguishes confirmed absence (`ErrorKind::NotFound` -> `Ok(false)`) from permission/I/O
/// errors (`Err(...)`) so unreadable installations fail closed instead of silently disappearing!
fn has_valid_cpython_layout_strict(dir: &Path) -> Result<bool, String> {
    let dir_real = match fs::canonicalize(dir) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot canonicalize {}: {e}", dir.display())),
    };
    let bin_dir = dir.join("bin");
    match fs::symlink_metadata(&bin_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot stat {}: {e}", bin_dir.display())),
    }
    for name in ["python3", "python"] {
        let p = bin_dir.join(name);
        let p_meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot stat {}: {e}", p.display())),
        };
        let target = match fs::canonicalize(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Dangling python symlink inside installation -> invalid layout (not a working slot)
                if p_meta.file_type().is_symlink() {
                    continue;
                }
                return Ok(false);
            }
            Err(e) => return Err(format!("cannot canonicalize {}: {e}", p.display())),
        };
        if !target.starts_with(&dir_real) {
            continue;
        }
        match fs::metadata(&target) {
            Ok(m) if m.is_file() && (m.mode() & 0o111) != 0 => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot stat {}: {e}", target.display())),
        }
    }
    Ok(false)
}

/// Tokenize a shebang / `env -S` split-string payload according to GNU coreutils `env -S`
/// quoting and escape rules (R18-02 / R19-01 / R21-01).
/// - Outside quotes: `\_` acts as an argument separator (just like whitespace); `\\`, `\"`, `\'`,
///   `\$`, `\#`, and `\ ` produce literal characters; unquoted `#` at word start begins a comment;
///   `\c` or any unrecognized escape fails closed (`Err(...)`).
/// - Unterminated quotes, trailing backslashes, OR unescaped `$` / `` ` `` outside single quotes
///   fail closed so ambiguous or dynamic launcher shebangs defer uv Python pruning!
pub(crate) fn tokenize_env_split_string(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                match chars.next() {
                    Some(esc) if matches!(esc, '"' | '\\' | '$' | '`') => cur.push(esc),
                    Some('_') => cur.push(' '),
                    Some('c') => {
                        return Err(
                            "GNU env -S \\c escape inside double quotes in shebang (failing closed)"
                                .to_string(),
                        );
                    }
                    Some(other) => {
                        return Err(format!(
                            "unrecognized GNU env -S escape \\{other} inside double quotes in shebang (failing closed)"
                        ));
                    }
                    None => {
                        return Err(
                            "unterminated backslash escape inside double quotes in shebang"
                                .to_string(),
                        );
                    }
                }
            } else if matches!(c, '$' | '`') {
                return Err(format!(
                    "dynamic variable/command expansion ({c}) inside double-quoted env -S shebang cannot be resolved statically"
                ));
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                in_word = true;
            }
            '"' => {
                in_double = true;
                in_word = true;
            }
            '#' if !in_word => break,
            '\\' => match chars.next() {
                Some('_') => {
                    // GNU coreutils `env -S`: unquoted `\_` splits arguments like whitespace!
                    if in_word {
                        tokens.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                Some(esc) if matches!(esc, '\\' | '"' | '\'' | '$' | '#' | ' ') => {
                    cur.push(esc);
                    in_word = true;
                }
                Some('c') => {
                    return Err(
                        "GNU env -S \\c escape in shebang cannot be resolved statically (failing closed)"
                            .to_string(),
                    );
                }
                Some(other) => {
                    return Err(format!(
                        "unrecognized GNU env -S escape \\{other} in shebang (failing closed)"
                    ));
                }
                None => {
                    return Err("dangling trailing backslash in shebang".to_string());
                }
            },
            '$' | '`' => {
                return Err(format!(
                    "dynamic variable/command expansion ({c}) in env -S shebang cannot be resolved statically"
                ));
            }
            ch if ch.is_ascii_whitespace() => {
                if in_word {
                    tokens.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            ch => {
                cur.push(ch);
                in_word = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unterminated quote in env -S shebang".to_string());
    }
    if in_word {
        tokens.push(cur);
    }
    Ok(tokens)
}

fn is_venv_dir_name(name: &str) -> bool {
    name == ".venv" || name == "venv" || name.starts_with(".venv") || name.starts_with("venv")
}

/// Standard virtualenv internal subtrees skipped when `root` itself contains `pyvenv.cfg`
/// so deep `lib/pythonX.Y/site-packages` trees do not trigger false depth-limit truncation,
/// while ANY other sibling/nested directory beside `pyvenv.cfg` is STILL traversed (R15-05).
fn is_venv_internal_subdir(name: &str) -> bool {
    matches!(
        name,
        "bin" | "lib" | "lib64" | "include" | "share" | "Scripts"
    )
}

/// Check whether `p` is a real non-symlink directory, strictly distinguishing `ErrorKind::NotFound`
/// (absent) from permission/I/O errors (R17-09).
fn stat_real_dir_strict(
    p: &Path,
    label: &str,
    dry_run: bool,
    scan_issues: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> bool {
    match fs::symlink_metadata(p) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            let msg = format!("cannot stat {label} ({}): {e}", p.display());
            if dry_run {
                scan_issues.push(msg);
            } else {
                errors.push(msg);
            }
            false
        }
    }
}

/// Linux `include/uapi/linux/binfmts.h` (`BINPRM_BUF_SIZE = 256`, max 255 non-NUL bytes).
const LINUX_SHEBANG_MAX_LINE_BYTES: usize = 255;

/// Bounded inspection ceiling for POSIX shell launcher bodies (R31-02): read up to 64 KiB from
/// the same open file descriptor and fail closed if exceeded without a completed distlib handoff!
const MAX_SHELL_LAUNCHER_BYTES: usize = 65_536;

/// Linux `fs/binfmt_script.c` (`spacetab`) trims ONLY ASCII space and tab on `#!` lines — NEVER
/// Unicode whitespace such as U+00A0 (NBSP), which can legitimately appear in Unix filenames (R26-03).
const SHEBANG_WS: [char; 2] = [' ', '\t'];

fn is_posix_shell_name(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "dash" | "ash" | "zsh" | "ksh")
}

fn is_posix_shell_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_posix_shell_name)
}

/// Consume from an already-consumed `'('` through its matching `')'` while respecting `'...'`,
/// `"..."` (including `\"` / `\\`), and unquoted `\` escapes (R33-03). Fails closed on unbalanced
/// parentheses or unterminated quotes!
fn consume_balanced_parens(
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    word: &mut String,
    label: &str,
) -> Result<(), String> {
    let mut depth = 1usize;
    while let Some((_, ch)) = chars.next() {
        word.push(ch);
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            '\'' => {
                let mut closed = false;
                for (_, qch) in chars.by_ref() {
                    word.push(qch);
                    if qch == '\'' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return Err(format!("unterminated single quote in {label}"));
                }
            }
            '"' => {
                let mut closed = false;
                while let Some((_, qch)) = chars.next() {
                    word.push(qch);
                    if qch == '"' {
                        closed = true;
                        break;
                    }
                    if qch == '\\' {
                        if let Some((_, esc)) = chars.next() {
                            word.push(esc);
                        } else {
                            return Err(format!("trailing backslash in double quote in {label}"));
                        }
                    }
                }
                if !closed {
                    return Err(format!("unterminated double quote in {label}"));
                }
            }
            '\\' => {
                if let Some((_, esc)) = chars.next() {
                    word.push(esc);
                } else {
                    return Err(format!("trailing backslash in {label}"));
                }
            }
            _ => {}
        }
    }
    Err(format!("unbalanced `(` in {label}"))
}

/// Parse the next POSIX shell word from `input` (R27-01 / R28-01 / R32-01 / R33-03):
/// - Handles single-quoted `'...'` segments (including adjacent `'\''` distlib quote escapes),
///   double-quoted `"..."` segments, unquoted `\x` escapes, balanced `$(...)` command
///   substitutions, adjacent Bash process substitutions (`<(...)`, `>(...)`), and all 5 Bash
///   extglobs (`*(...)`, `?(...)`, `@(...)`, `+(...)`, `!(...)`).
/// - Sets `has_expansion = true` on unquoted/double-quoted `$` / `` ` ``, unquoted leading `~`
///   (`~`, `~/...`, `~user/...`, `~+`, `~-`), unquoted brace/glob metacharacters (`{`, `}`, `*`,
///   `?`, `[` excluding standalone `{`/`}`/`[`/`[[`), unquoted process substitutions, and unquoted
///   extglobs.
/// - Returns `Ok(None)` if only spaces/tabs, a comment `#...`, or a shell operator (`;`, `&`, `|`,
///   `(`, `)`, or `<`/`>` not starting `<(`/`>(`) starts the remaining slice.
/// - Returns `Err(...)` on unterminated single/double quotes, unbalanced parens, or trailing lone `\`.
fn parse_posix_shell_word(input: &str) -> Result<Option<(String, bool, &str)>, String> {
    let s = input.trim_start_matches(SHEBANG_WS);
    if s.is_empty() {
        return Ok(None);
    }
    let first = s.as_bytes()[0];
    if matches!(
        first,
        b'#' | b';' | b'&' | b'|' | b'(' | b')' | b'\r' | b'\n'
    ) || (matches!(first, b'<' | b'>') && !s.starts_with("<(") && !s.starts_with(">("))
    {
        return Ok(None);
    }
    let mut word = String::new();
    let mut has_expansion = false;
    let mut saw_unquoted_expansion_meta = false;
    let mut chars = s.char_indices().peekable();
    let mut started_quoted = false;
    let mut is_first_char = true;
    let mut end_byte = s.len();

    while let Some((idx, ch)) = chars.next() {
        match ch {
            ' ' | '\t' | ';' | '&' | '|' | '(' | ')' | '\r' | '\n' => {
                end_byte = idx;
                break;
            }
            '<' | '>' => {
                if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '(') {
                    has_expansion = true;
                    word.push(ch);
                    let (_, open_ch) = chars.next().unwrap();
                    word.push(open_ch);
                    consume_balanced_parens(&mut chars, &mut word, "process substitution")?;
                } else {
                    end_byte = idx;
                    break;
                }
            }
            '\'' => {
                if is_first_char {
                    started_quoted = true;
                }
                let mut closed = false;
                for (_, qch) in chars.by_ref() {
                    if qch == '\'' {
                        closed = true;
                        break;
                    }
                    word.push(qch);
                }
                if !closed {
                    return Err("unterminated single quote in shell launcher".to_string());
                }
            }
            '"' => {
                if is_first_char {
                    started_quoted = true;
                }
                let mut closed = false;
                while let Some((_, qch)) = chars.next() {
                    match qch {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            if let Some((_, esc)) = chars.next() {
                                if matches!(esc, '"' | '\\' | '$' | '`') {
                                    word.push(esc);
                                } else {
                                    word.push('\\');
                                    word.push(esc);
                                }
                            } else {
                                return Err(
                                    "trailing backslash in double-quoted shell word".to_string()
                                );
                            }
                        }
                        '$' | '`' => {
                            has_expansion = true;
                            word.push(qch);
                        }
                        other => word.push(other),
                    }
                }
                if !closed {
                    return Err("unterminated double quote in shell launcher".to_string());
                }
            }
            '\\' => {
                if is_first_char {
                    started_quoted = true;
                }
                if let Some((_, esc)) = chars.next() {
                    word.push(esc);
                } else {
                    return Err("trailing backslash in shell launcher".to_string());
                }
            }
            '$' => {
                has_expansion = true;
                word.push('$');
                if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '(') {
                    let (_, open_ch) = chars.next().unwrap();
                    word.push(open_ch);
                    consume_balanced_parens(&mut chars, &mut word, "command substitution")?;
                }
            }
            '`' => {
                has_expansion = true;
                word.push('`');
            }
            '*' | '?' | '@' | '+' | '!'
                if chars.peek().is_some_and(|&(_, next_ch)| next_ch == '(') =>
            {
                saw_unquoted_expansion_meta = true;
                word.push(ch);
                let (_, open_ch) = chars.next().unwrap();
                word.push(open_ch);
                consume_balanced_parens(&mut chars, &mut word, "extglob pattern")?;
            }
            '{' | '}' | '*' | '?' | '[' => {
                saw_unquoted_expansion_meta = true;
                word.push(ch);
            }
            other => word.push(other),
        }
        is_first_char = false;
    }
    if !started_quoted && word.starts_with('~') {
        has_expansion = true;
    }
    if saw_unquoted_expansion_meta && !matches!(word.as_str(), "{" | "}" | "[" | "[[") {
        has_expansion = true;
    }
    Ok(Some((word, has_expansion, &s[end_byte..])))
}

fn is_shell_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_posix_shell_builtin_or_keyword(cmd: &str) -> bool {
    matches!(
        cmd,
        "if" | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "in"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "{"
            | "}"
            | "!"
            | ":"
            | "cd"
            | "set"
            | "unset"
            | "export"
            | "readonly"
            | "local"
            | "shift"
            | "test"
            | "["
            | "[["
            | "echo"
            | "printf"
            | "true"
            | "false"
            | "exit"
            | "return"
            | "break"
            | "continue"
            | "trap"
            | "umask"
            | "pwd"
            | "read"
            | "wait"
            | "times"
            | "ulimit"
            | "hash"
            | "alias"
            | "unalias"
            | "type"
    )
}

struct ParsedShellLine {
    segments: Vec<Vec<(String, bool)>>,
    has_control_op: bool,
    has_redirection: bool,
}

/// Tokenize a single POSIX shell line into simple-command word segments split on unquoted list,
/// pipeline, and grouping operators (`&&`, `||`, `;`, `|`, `&`, `(`, `)`), while recording
/// `has_control_op` and `has_redirection` for unconditional distlib handoff validation (R28-01 /
/// R33-02 / R33-03).
fn tokenize_posix_shell_line_segments(line: &str) -> Result<ParsedShellLine, String> {
    let mut segments: Vec<Vec<(String, bool)>> = Vec::new();
    let mut current: Vec<(String, bool)> = Vec::new();
    let mut has_control_op = false;
    let mut has_redirection = false;
    let mut rem = line;

    loop {
        rem = rem.trim_start_matches(SHEBANG_WS);
        if rem.is_empty() {
            break;
        }
        let b0 = rem.as_bytes()[0];
        if b0 == b'#' || b0 == b'\r' || b0 == b'\n' {
            break;
        }
        // List / pipeline / subshell separators start a new command segment!
        if matches!(b0, b';' | b'&' | b'|' | b'(' | b')') {
            has_control_op = true;
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            let adv = if rem.starts_with("&&") || rem.starts_with("||") || rem.starts_with(";;") {
                2
            } else {
                1
            };
            rem = &rem[adv..];
            continue;
        }
        // Redirection operators (`<`, `>`, `<<`, `>>`, `>&`, `<&`, `<>`, `>|`) attach to the
        // current command (skip their optional target word without splitting the command!),
        // excluding Bash process substitutions `<(` / `>(` handled inside `parse_posix_shell_word`!
        if (b0 == b'<' || b0 == b'>') && !rem.starts_with("<(") && !rem.starts_with(">(") {
            has_redirection = true;
            let adv = if rem.starts_with("<<-") {
                3
            } else if rem.starts_with("<<")
                || rem.starts_with(">>")
                || rem.starts_with(">&")
                || rem.starts_with("<&")
                || rem.starts_with("<>")
                || rem.starts_with(">|")
            {
                2
            } else {
                1
            };
            rem = &rem[adv..];
            if let Ok(Some((_, _, after_redir))) = parse_posix_shell_word(rem) {
                rem = after_redir;
            }
            continue;
        }
        match parse_posix_shell_word(rem)? {
            Some((word, has_exp, next_rem)) => {
                // Skip pure numeric FD prefix immediately preceding `<` or `>` redirection
                // (e.g. `2>/dev/null`), never skipping before `<(` / `>(` process substitutions!
                if !has_exp
                    && word.bytes().all(|b| b.is_ascii_digit())
                    && next_rem.starts_with(['<', '>'])
                    && !next_rem.starts_with("<(")
                    && !next_rem.starts_with(">(")
                {
                    rem = next_rem;
                    continue;
                }
                current.push((word, has_exp));
                rem = next_rem;
            }
            None => break,
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    Ok(ParsedShellLine {
        segments,
        has_control_op,
        has_redirection,
    })
}

/// Inspect a single resolved POSIX shell command word (from either `exec <cmd>` OR a direct
/// command invocation in any compound segment, R27-01 / R28-01).
#[allow(clippy::too_many_arguments)]
fn inspect_shell_command_word(
    cmd: &str,
    cmd_has_exp: bool,
    args_have_exp: bool,
    is_exec: bool,
    exec_clears_env: bool,
    is_distlib_line: bool,
    body_mentions_python: bool,
    src_launcher: &Path,
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
    depth: u8,
    override_dirs: Option<&[PathBuf]>,
    targets: &mut Vec<PathBuf>,
) -> Result<(), String> {
    // Astra R29-01: Unconditionally fail closed whenever the executed command target word itself
    // relies on shell expansion (e.g. `exec "$RUNTIME"` or `"$RUNNER" "$@"`) regardless of
    // variable name! Benign literal commands with expanded arguments (`echo "$MSG"`, `cd "$DIR"`)
    // have `cmd_has_exp == false` and continue cleanly with zero false-positive deferrals.
    if cmd_has_exp {
        return Err(format!(
            "shell launcher {} uses dynamic command target {cmd:?} (failing closed)",
            src_launcher.display()
        ));
    }
    if cmd == "env" || is_env_bin_name(Path::new(cmd)) {
        if is_distlib_line || body_mentions_python {
            return Err(format!(
                "shell launcher {} invokes env ({cmd:?}) in Python/distlib bootstrap (failing closed)",
                src_launcher.display()
            ));
        }
        return Ok(());
    }
    if cmd.starts_with('/') {
        let cmd_p = Path::new(cmd);
        match fs::canonicalize(cmd_p) {
            Ok(canon) if is_env_bin_name(&canon) => {
                if is_distlib_line || body_mentions_python {
                    return Err(format!(
                        "shell launcher {} invokes env symlink {cmd:?} -> {} (failing closed)",
                        src_launcher.display(),
                        canon.display()
                    ));
                }
            }
            Ok(canon) if canon.starts_with(uv_py_real) => {
                targets.push(canon);
            }
            Ok(canon) => match fs::metadata(&canon) {
                Ok(cm) if cm.is_file() => {
                    let cname = cmd_p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    scan_launcher_file_for_uv_python(
                        &canon,
                        cname,
                        local_bin,
                        uv_py_real,
                        inherited_path_raw,
                        false,
                        depth + 1,
                        override_dirs,
                        targets,
                    )?;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!(
                        "cannot stat shell command target {} from {} (failing closed: {err})",
                        canon.display(),
                        src_launcher.display()
                    ));
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(cmd_p).is_ok() {
                    return Err(format!(
                        "dangling symlink command target {cmd:?} in {} (failing closed)",
                        src_launcher.display()
                    ));
                }
                if cmd_p.starts_with(uv_py_real) {
                    targets.push(cmd_p.to_path_buf());
                }
            }
            Err(err) => {
                return Err(format!(
                    "cannot canonicalize shell command target {cmd:?} from {} (failing closed: {err})",
                    src_launcher.display()
                ));
            }
        }
        return Ok(());
    }
    if cmd.contains('/') {
        if is_distlib_line || body_mentions_python {
            return Err(format!(
                "shell launcher {} uses relative command path {cmd:?} (failing closed)",
                src_launcher.display()
            ));
        }
        return Ok(());
    }
    if cmd == "eval" || matches!(cmd, "." | "source") {
        if cmd == "eval" || is_distlib_line || body_mentions_python || args_have_exp {
            return Err(format!(
                "shell launcher {} uses dynamic shell builtin {cmd:?} (failing closed)",
                src_launcher.display()
            ));
        }
        return Ok(());
    }
    if !is_exec && is_posix_shell_builtin_or_keyword(cmd) {
        return Ok(());
    }
    let should_search_path = if is_exec {
        is_distlib_line || body_mentions_python || cmd.to_ascii_lowercase().starts_with("python")
    } else {
        cmd.to_ascii_lowercase().starts_with("python")
    };
    if should_search_path {
        if exec_clears_env {
            return Err(format!(
                "shell launcher {} uses `exec -c` with bare command {cmd:?} (failing closed)",
                src_launcher.display()
            ));
        }
        if let Some(dirs) = override_dirs {
            let _ = inspect_path_candidates(
                cmd,
                dirs,
                false,
                "shell command PATH",
                src_launcher,
                local_bin,
                uv_py_real,
                inherited_path_raw,
                depth,
                Some(dirs),
                targets,
            )?;
        } else {
            let ambient_dirs = resolve_validated_inherited_path_dirs(
                inherited_path_raw,
                local_bin,
                cmd,
                src_launcher,
            )?;
            let _ = inspect_path_candidates(
                cmd,
                &ambient_dirs,
                false,
                "shell command inherited PATH",
                src_launcher,
                local_bin,
                uv_py_real,
                inherited_path_raw,
                depth,
                None,
                targets,
            )?;
        }
    }
    Ok(())
}

/// Join POSIX shell `\<newline>` (and `\<CR><LF>`) line continuations while strictly respecting
/// single quotes, double quotes, `#` comments at word boundaries, and consecutive backslash
/// parity (Neon R29-01):
/// - Inside `# ...` comments and `'...'` single quotes, backslashes are ALWAYS preserved verbatim.
/// - Outside comments/single quotes (unquoted OR inside `"..."`), escaped pairs (`\\`, `\"`, `\'`,
///   `\#`, etc.) are consumed atomically so an even run of backslashes (e.g. `echo \\` + `\n`)
///   NEVER fuses with the next line, while an unescaped trailing `\` (odd run) joins cleanly!
fn join_posix_shell_continuations(body_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body_bytes.len());
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_comment = false;
    let mut at_word_boundary = true;
    let mut bi = 0usize;

    while bi < body_bytes.len() {
        let b = body_bytes[bi];
        if in_comment {
            out.push(b);
            if b == b'\n' {
                in_comment = false;
                at_word_boundary = true;
            }
            bi += 1;
            continue;
        }
        if in_single_quote {
            out.push(b);
            if b == b'\'' {
                in_single_quote = false;
            }
            at_word_boundary = false;
            bi += 1;
            continue;
        }
        if b == b'\\' {
            if bi + 1 < body_bytes.len() && body_bytes[bi + 1] == b'\n' {
                bi += 2;
                continue;
            }
            if bi + 2 < body_bytes.len()
                && body_bytes[bi + 1] == b'\r'
                && body_bytes[bi + 2] == b'\n'
            {
                bi += 3;
                continue;
            }
            out.push(b);
            if bi + 1 < body_bytes.len() {
                out.push(body_bytes[bi + 1]);
                bi += 2;
            } else {
                bi += 1;
            }
            at_word_boundary = false;
            continue;
        }
        if in_double_quote {
            out.push(b);
            if b == b'"' {
                in_double_quote = false;
            }
            at_word_boundary = false;
            bi += 1;
            continue;
        }
        match b {
            b'#' if at_word_boundary => {
                in_comment = true;
                out.push(b);
            }
            b'\'' => {
                in_single_quote = true;
                at_word_boundary = false;
                out.push(b);
            }
            b'"' => {
                in_double_quote = true;
                at_word_boundary = false;
                out.push(b);
            }
            _ => {
                out.push(b);
                at_word_boundary = matches!(
                    b,
                    b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
                );
            }
        }
        bi += 1;
    }
    out
}

/// Inspect the bounded POSIX shell body (read up to `MAX_SHELL_LAUNCHER_BYTES` = 64 KiB from the
/// same open descriptor) of a POSIX shell launcher (`#!/bin/sh`, `#!/usr/bin/env bash`,
/// pip/distlib `'''exec'` console scripts, compound `cd / && exec ...` / `set -e; exec ...` /
/// `test ... || '...'` / subshell `(cd / && exec ...)` wrappers) for Python/uv references
/// regardless of the launcher's own filename (R27-01 / R28-01 / R29-01 / R31-02 / R32-02 / R32-03).
/// Fails closed on ANY dynamic/expanded executed command target or `exec -a` operand (including
/// brace/glob/tilde/extglob/process-substitution expansions), `UV_PYTHON=` / `PATH=` mutations,
/// non-UTF-8 exec/python lines, OR when `body_truncated == true` (> 64 KiB) without a validated
/// complete pip/distlib `'''exec'` + `' '''` handoff on the first shell statement; returns
/// `Ok(())` with zero false positives on ordinary benign shell scripts!
#[allow(clippy::too_many_arguments)]
fn inspect_posix_shell_wrapper_body(
    body_bytes: &[u8],
    body_truncated: bool,
    src_launcher: &Path,
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
    depth: u8,
    override_dirs: Option<&[PathBuf]>,
    targets: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let uv_py_str = uv_py_real.to_string_lossy();
    let body_lossy = String::from_utf8_lossy(body_bytes);
    let body_lower = body_lossy.to_ascii_lowercase();
    let body_mentions_python = body_lossy.contains(uv_py_str.as_ref())
        || body_lower.contains("cpython-")
        || body_lower.contains("python")
        || body_lossy.contains("UV_PYTHON");

    let joined_body = join_posix_shell_continuations(body_bytes);
    let lines: Vec<&[u8]> = joined_body.split(|&b| b == b'\n').collect();
    let mut saw_prior_shell_stmt = false;

    for (line_idx, raw_line) in lines.iter().enumerate() {
        let line_str = match std::str::from_utf8(raw_line) {
            Ok(s) => s,
            Err(err) => {
                // R33-01: Any non-empty non-UTF-8 line that does NOT start with `#` (after ASCII
                // space/tab) is an undecodable executable shell statement -> fail closed! Even a
                // pure `#` comment with non-UTF-8 bytes marks `saw_prior_shell_stmt = true` so it
                // can never precede a `validated_distlib_handoff` early-exit.
                let trimmed_raw = raw_line
                    .iter()
                    .position(|&b| b != b' ' && b != b'\t')
                    .map_or(&[][..], |start| &raw_line[start..]);
                if !trimmed_raw.is_empty() && !trimmed_raw.starts_with(b"#") {
                    return Err(format!(
                        "shell launcher {} contains non-UTF-8 bytes in executable shell line (failing closed): {err}",
                        src_launcher.display()
                    ));
                }
                saw_prior_shell_stmt = true;
                continue;
            }
        };
        let line = line_str
            .trim_end_matches('\r')
            .trim_start_matches(SHEBANG_WS);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let is_distlib_prefix = line.starts_with("'''exec'");
        let is_distlib_cmd_line = line.starts_with("'''exec' ") || line.starts_with("'''exec'\t");

        // Inspect shell `UV_PYTHON=` / `UV_PYTHON_INSTALL_DIR=` / `PYTHONHOME=` or `PATH=`
        // mutations inside Python shell wrappers (before any validated distlib handoff terminates
        // shell execution!).
        if line.contains("UV_PYTHON=")
            || line.contains("UV_PYTHON_INSTALL_DIR=")
            || line.contains("PYTHONHOME=")
        {
            return Err(format!(
                "shell launcher {} sets Python selection environment variable (failing closed)",
                src_launcher.display()
            ));
        }

        let parsed = match tokenize_posix_shell_line_segments(line) {
            Ok(p) => p,
            Err(err) => {
                let low = line.to_ascii_lowercase();
                if is_distlib_prefix
                    || low.contains("exec ")
                    || low.contains("exec\t")
                    || line.contains(uv_py_str.as_ref())
                    || low.contains("cpython-")
                {
                    return Err(format!(
                        "malformed shell command line in {} (failing closed): {err}",
                        src_launcher.display()
                    ));
                }
                saw_prior_shell_stmt = true;
                continue;
            }
        };

        let single_unconditional_fg =
            parsed.segments.len() == 1 && !parsed.has_control_op && !parsed.has_redirection;
        let mut validated_distlib_handoff = false;
        for seg in parsed.segments {
            let mut idx = 0usize;
            // R28-01 + R30-01: Peel leading POSIX compound keywords (`if`/`then`/`elif`/`else`/
            // `while`/`until`/`do`/`{`/`}`/`!`), command-wrapper builtins (`command`, `time`,
            // `builtin` with their options!), and inline `NAME=VALUE` assignments in any order!
            let mut skip_segment_execution = false;
            while idx < seg.len() {
                let (ref w, exp) = seg[idx];
                if !exp {
                    if matches!(
                        w.as_str(),
                        "if" | "then"
                            | "elif"
                            | "else"
                            | "while"
                            | "until"
                            | "do"
                            | "{"
                            | "}"
                            | "!"
                    ) {
                        idx += 1;
                        continue;
                    }
                    if w == "coproc" {
                        return Err(format!(
                            "shell launcher {} uses `coproc` command wrapper (failing closed)",
                            src_launcher.display()
                        ));
                    }
                    if w == "command" {
                        idx += 1;
                        let mut query_only = false;
                        while idx < seg.len() {
                            let (ref opt, opt_exp) = seg[idx];
                            if !opt_exp && opt == "--" {
                                idx += 1;
                                break;
                            }
                            if opt.starts_with('-') && opt != "-" {
                                if opt_exp {
                                    return Err(format!(
                                        "shell launcher {} uses expanded `command` option {opt:?} (failing closed)",
                                        src_launcher.display()
                                    ));
                                }
                                for ch in opt[1..].chars() {
                                    match ch {
                                        'p' => {}
                                        'v' | 'V' => query_only = true,
                                        other => {
                                            return Err(format!(
                                                "shell launcher {} uses unsupported `command` option `-{other}` in {opt:?} (failing closed)",
                                                src_launcher.display()
                                            ));
                                        }
                                    }
                                }
                                idx += 1;
                                continue;
                            }
                            break;
                        }
                        if query_only {
                            skip_segment_execution = true;
                            break;
                        }
                        continue;
                    }
                    if w == "time" {
                        idx += 1;
                        while idx < seg.len() {
                            let (ref opt, opt_exp) = seg[idx];
                            if !opt_exp && opt == "--" {
                                idx += 1;
                                break;
                            }
                            if !opt_exp && opt == "-p" {
                                idx += 1;
                                continue;
                            }
                            if opt.starts_with('-') && opt != "-" {
                                return Err(format!(
                                    "shell launcher {} uses unsupported `time` option {opt:?} (failing closed)",
                                    src_launcher.display()
                                ));
                            }
                            break;
                        }
                        continue;
                    }
                    if w == "builtin" {
                        idx += 1;
                        if idx < seg.len() {
                            let (ref opt, opt_exp) = seg[idx];
                            if !opt_exp && opt == "--" {
                                idx += 1;
                            } else if opt.starts_with('-') && opt != "-" {
                                return Err(format!(
                                    "shell launcher {} uses unsupported `builtin` option {opt:?} (failing closed)",
                                    src_launcher.display()
                                ));
                            }
                        }
                        continue;
                    }
                }
                if let Some((var_name, var_val)) = w.split_once('=')
                    && is_shell_ident(var_name)
                {
                    if matches!(
                        var_name,
                        "UV_PYTHON" | "UV_PYTHON_INSTALL_DIR" | "PYTHONHOME" | "VIRTUAL_ENV"
                    ) {
                        record_if_uv(var_val, uv_py_real, targets);
                        return Err(format!(
                            "shell launcher {} sets {var_name}= in command segment (failing closed)",
                            src_launcher.display()
                        ));
                    }
                    if var_name == "PATH" && body_mentions_python {
                        return Err(format!(
                            "shell launcher {} modifies PATH in Python wrapper (failing closed)",
                            src_launcher.display()
                        ));
                    }
                    for part in var_val.split(':') {
                        record_if_uv(part, uv_py_real, targets);
                    }
                    idx += 1;
                    continue;
                }
                break;
            }

            if skip_segment_execution || idx >= seg.len() {
                continue;
            }
            let idx_before_exec = idx;
            let (ref first_cmd, first_exp) = seg[idx];
            idx += 1;

            // Catch `export PATH=...` / `export UV_PYTHON=...` inside Python wrappers
            if !first_exp && first_cmd == "export" {
                for (arg_w, _) in &seg[idx..] {
                    if let Some((var_name, var_val)) = arg_w.split_once('=')
                        && is_shell_ident(var_name)
                    {
                        if matches!(
                            var_name,
                            "UV_PYTHON" | "UV_PYTHON_INSTALL_DIR" | "PYTHONHOME" | "VIRTUAL_ENV"
                        ) {
                            record_if_uv(var_val, uv_py_real, targets);
                            return Err(format!(
                                "shell launcher {} exports {var_name}= (failing closed)",
                                src_launcher.display()
                            ));
                        }
                        if var_name == "PATH" && body_mentions_python {
                            return Err(format!(
                                "shell launcher {} exports modified PATH in Python wrapper (failing closed)",
                                src_launcher.display()
                            ));
                        }
                        for part in var_val.split(':') {
                            record_if_uv(part, uv_py_real, targets);
                        }
                    }
                }
                continue;
            }

            // R30-01 + R31-01 + R32-02: Parse grouped (`-cl`, `-lc`), attached (`-amytool`,
            // `-clamytool`), separated (`-a mytool`), and `--` `exec` options, failing closed
            // UNCONDITIONALLY on expanded or unrecognized `exec` options / `-a` operands!
            let (is_exec, exec_clears_env, consumed_exec_opts, cmd_opt) = if !first_exp
                && first_cmd == "exec"
            {
                let mut clears_env = false;
                let mut saw_exec_opts = false;
                let mut found: Option<(&str, bool)> = None;
                while idx < seg.len() {
                    let (ref tok, tok_exp) = seg[idx];
                    idx += 1;
                    if tok.starts_with('-') && tok != "-" {
                        saw_exec_opts = true;
                        if tok_exp {
                            return Err(format!(
                                "shell launcher {} uses expanded exec option {tok:?} (failing closed)",
                                src_launcher.display()
                            ));
                        }
                        if tok == "--" {
                            if idx < seg.len() {
                                let (ref next_tok, next_exp) = seg[idx];
                                idx += 1;
                                found = Some((next_tok.as_str(), next_exp));
                            }
                            break;
                        }
                        let mut chars = tok[1..].chars().peekable();
                        while let Some(ch) = chars.next() {
                            match ch {
                                'c' => clears_env = true,
                                'l' => {}
                                'a' => {
                                    if chars.peek().is_some() {
                                        // Attached argv0 (e.g. `-amytool` / `-clamytool`) consumes
                                        // the remainder of this option word! (Attached expansions
                                        // such as `-a"$@"` already failed closed via `tok_exp`.)
                                        break;
                                    }
                                    if idx < seg.len() {
                                        let (ref argv0, argv0_exp) = seg[idx];
                                        // R31-01 + R32-01: A separated `exec -a` operand containing
                                        // ANY shell expansion (param/brace/glob/tilde/extglob/procsub)
                                        // can split into multiple words including the executed command
                                        // target — fail closed unconditionally!
                                        if argv0_exp {
                                            return Err(format!(
                                                "shell launcher {} uses expanded `exec -a` operand {argv0:?} (failing closed)",
                                                src_launcher.display()
                                            ));
                                        }
                                        idx += 1;
                                    } else {
                                        return Err(format!(
                                            "malformed `exec -a` missing argv0 in {} (failing closed)",
                                            src_launcher.display()
                                        ));
                                    }
                                }
                                other => {
                                    return Err(format!(
                                        "shell launcher {} uses unsupported exec option `-{other}` in {tok:?} (failing closed)",
                                        src_launcher.display()
                                    ));
                                }
                            }
                        }
                        continue;
                    }
                    found = Some((tok.as_str(), tok_exp));
                    break;
                }
                (true, clears_env, saw_exec_opts, found)
            } else {
                (false, false, false, Some((first_cmd.as_str(), first_exp)))
            };

            if let Some((cmd, cmd_exp)) = cmd_opt {
                let args_have_exp = seg[idx..].iter().any(|(_, e)| *e);
                inspect_shell_command_word(
                    cmd,
                    cmd_exp,
                    args_have_exp,
                    is_exec,
                    exec_clears_env,
                    is_distlib_prefix,
                    body_mentions_python,
                    src_launcher,
                    local_bin,
                    uv_py_real,
                    inherited_path_raw,
                    depth,
                    override_dirs,
                    targets,
                )?;
                // R32-02 + R33-02: Only treat a line as a validated, complete pip/distlib handoff
                // when ALL invariants hold simultaneously:
                //  1. First non-empty, non-comment statement in the script (`!saw_prior_shell_stmt`)
                //  2. `'''exec' ` / `'''exec'\t` prefix (not bare commandless `'''exec'`)
                //  3. Single unconditional foreground simple command (`segments.len() == 1`, no
                //     unquoted control/grouping ops `;`/`&`/`|`/`(`/`)`, and no redirections `<`/`>`)
                //  4. Pure distlib `exec` with no leading wrappers/assignments, `exec` options, or
                //     command/process substitutions in its arguments
                //  5. Non-empty literal command target `cmd` (already validated above!)
                //  6. Immediately followed by canonical distlib triple-quote closer `' '''`
                //  7. When truncated at 64 KiB, BOTH lines completed cleanly before truncation!
                let distlib_args_no_subshell = !seg[idx..].iter().any(|(w, e)| {
                    *e && (w.contains("$(")
                        || w.contains('`')
                        || w.contains("<(")
                        || w.contains(">("))
                });
                if !saw_prior_shell_stmt
                    && is_distlib_cmd_line
                    && single_unconditional_fg
                    && idx_before_exec == 0
                    && is_exec
                    && !exec_clears_env
                    && !consumed_exec_opts
                    && !cmd_exp
                    && !cmd.is_empty()
                    && distlib_args_no_subshell
                {
                    let has_distlib_closer = lines
                        .get(line_idx + 1)
                        .and_then(|next_raw| std::str::from_utf8(next_raw).ok())
                        .is_some_and(|next_s| {
                            next_s.trim_end_matches('\r').trim_matches(SHEBANG_WS) == "' '''"
                        });
                    if has_distlib_closer && (!body_truncated || line_idx + 2 < lines.len()) {
                        validated_distlib_handoff = true;
                    }
                }
            }

            // Inspect trailing literal arguments on this segment
            for (arg_w, arg_exp) in &seg[idx..] {
                if !arg_exp {
                    let mentions_uv = arg_w.contains(uv_py_str.as_ref())
                        || arg_w.contains("cpython-")
                        || arg_w.starts_with("--python=");
                    if (is_exec || body_mentions_python || mentions_uv)
                        && (arg_w.contains('/') || mentions_uv)
                    {
                        inspect_shebang_arg_for_uv(
                            arg_w,
                            src_launcher,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            depth,
                            override_dirs,
                            targets,
                        )?;
                    }
                }
            }
        }
        if validated_distlib_handoff {
            // Everything after a validated, complete pip/distlib `'''exec' <cmd> ...\n' '''`
            // handoff is Python source code never executed by `/bin/sh` — safe to stop even on
            // >64 KiB distlib shims (R31-02 / R32-02)!
            return Ok(());
        }
        saw_prior_shell_stmt = true;
    }
    if body_truncated {
        return Err(format!(
            "POSIX shell launcher {} exceeds {MAX_SHELL_LAUNCHER_BYTES}-byte shell-body inspection limit without completed distlib handoff (failing closed)",
            src_launcher.display()
        ));
    }
    Ok(())
}

fn resolve_validated_inherited_path_dirs(
    inherited_path_raw: &InheritedPath,
    local_bin: &Path,
    cmd: &str,
    src_launcher: &Path,
) -> Result<Vec<PathBuf>, String> {
    let raw_path_str = match inherited_path_raw {
        InheritedPath::Unset => {
            return Err(format!(
                "launcher {} cannot resolve bare command {cmd:?} with unset inherited PATH (failing closed)",
                src_launcher.display()
            ));
        }
        InheritedPath::NonUtf8 => {
            return Err(format!(
                "launcher {} cannot resolve bare command {cmd:?} with non-UTF-8 inherited PATH (failing closed)",
                src_launcher.display()
            ));
        }
        InheritedPath::Present(s) if s.is_empty() => {
            return Err(format!(
                "launcher {} cannot resolve bare command {cmd:?} with empty inherited PATH (failing closed)",
                src_launcher.display()
            ));
        }
        InheritedPath::Present(s) => s.as_str(),
    };
    let mut ambient_dirs = Vec::new();
    for raw_dir in raw_path_str.split(':') {
        if raw_dir.is_empty() || !raw_dir.starts_with('/') {
            return Err(format!(
                "launcher {} encountered relative/empty inherited PATH entry {raw_dir:?} while resolving {cmd:?} (failing closed)",
                src_launcher.display()
            ));
        }
        ambient_dirs.push(PathBuf::from(raw_dir));
    }
    if !ambient_dirs.iter().any(|d| d == local_bin) {
        ambient_dirs.push(local_bin.to_path_buf());
    }
    Ok(ambient_dirs)
}

/// Unwrap a single matching pair of `"..."` or `'...'` quotes around a space/tab-trimmed string.
fn unquote_matching(s: &str) -> &str {
    let t = s.trim_matches(SHEBANG_WS);
    t.strip_prefix('"')
        .and_then(|u| u.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|u| u.strip_suffix('\'')))
        .unwrap_or(t)
}

fn is_env_bin_name(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("env")
}

/// Inspect a candidate path or `--flag=<path>` value for uv Python membership (R23-02 / R24-02):
/// canonicalizes FIRST and NEVER falls back to lexical `tp.starts_with(uv_py_real)` when the
/// path exists and resolves outside `uv_py_real`!
fn record_if_uv(raw: &str, uv_py_real: &Path, targets: &mut Vec<PathBuf>) {
    let mut check_path = |candidate: &str| -> bool {
        let trimmed = unquote_matching(candidate);
        if trimmed.is_empty() {
            return false;
        }
        let tp = Path::new(trimmed);
        match fs::canonicalize(tp) {
            Ok(canon) => {
                if canon.starts_with(uv_py_real) {
                    targets.push(canon);
                    true
                } else {
                    false
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if tp.starts_with(uv_py_real) && fs::symlink_metadata(tp).is_err() {
                    targets.push(tp.to_path_buf());
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        }
    };
    if check_path(raw) {
        return;
    }
    if let Some((_, rhs)) = raw.split_once('=') {
        let _ = check_path(rhs);
    }
}

/// Inspect a shebang argument token (complete `argv[1]` OR whitespace-split token) for uv Python
/// references, `#!` wrapper targets, and unreadable/dangling absolute paths (R23-02 / R24-03).
#[allow(clippy::too_many_arguments)]
fn inspect_shebang_arg_for_uv(
    raw: &str,
    src_launcher: &Path,
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
    depth: u8,
    inherited_path: Option<&[PathBuf]>,
    targets: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let uv_py_str = uv_py_real.to_string_lossy();
    let mut candidates: Vec<&str> = Vec::with_capacity(2);
    let whole = unquote_matching(raw);
    if !whole.is_empty() {
        candidates.push(whole);
    }
    if let Some((_, rhs)) = raw.split_once('=') {
        let rhs_clean = unquote_matching(rhs);
        if !rhs_clean.is_empty() && !candidates.contains(&rhs_clean) {
            candidates.push(rhs_clean);
        }
    }
    if let Some((_, rhs)) = raw.rsplit_once('=') {
        let rhs_clean = unquote_matching(rhs);
        if !rhs_clean.is_empty() && !candidates.contains(&rhs_clean) {
            candidates.push(rhs_clean);
        }
    }
    for cand_s in candidates {
        if !(cand_s.contains('/')
            || cand_s.contains(uv_py_str.as_ref())
            || cand_s.contains("cpython-"))
        {
            continue;
        }
        if cand_s.starts_with('/') {
            let cp = Path::new(cand_s);
            match fs::canonicalize(cp) {
                Ok(canon) => {
                    if canon.starts_with(uv_py_real) {
                        targets.push(canon);
                    } else {
                        match fs::metadata(&canon) {
                            Ok(cm) if cm.is_file() => {
                                let cname = cp.file_name().and_then(|n| n.to_str()).unwrap_or("");
                                scan_launcher_file_for_uv_python(
                                    &canon,
                                    cname,
                                    local_bin,
                                    uv_py_real,
                                    inherited_path_raw,
                                    false,
                                    depth + 1,
                                    inherited_path,
                                    targets,
                                )?;
                            }
                            Ok(_) => {}
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(format!(
                                    "cannot stat shebang argument target {} from {} (failing closed: {err})",
                                    canon.display(),
                                    src_launcher.display()
                                ));
                            }
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(cp).is_ok() {
                        return Err(format!(
                            "dangling symlink shebang argument {cand_s:?} in {} (failing closed)",
                            src_launcher.display()
                        ));
                    }
                    if cp.starts_with(uv_py_real) {
                        targets.push(cp.to_path_buf());
                    }
                }
                Err(err) => {
                    return Err(format!(
                        "cannot canonicalize shebang argument {cand_s:?} from {} (failing closed: {err})",
                        src_launcher.display()
                    ));
                }
            }
        } else {
            record_if_uv(cand_s, uv_py_real, targets);
        }
    }
    Ok(())
}

/// Conservatively inspect EVERY matching executable candidate across ALL directories in
/// `search_dirs` (R26-01): NEVER stops at the first executable-mode match (so a stale script
/// whose `#!` interpreter disappeared cannot mask a later working Python shim or `env` alias on
/// `PATH`, matching glibc `execvp(3)` `ENOENT` fallback semantics!).
#[allow(clippy::too_many_arguments)]
fn inspect_path_candidates(
    arg: &str,
    search_dirs: &[PathBuf],
    require_match: bool,
    source_label: &str,
    src_launcher: &Path,
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
    depth: u8,
    recurse_override_dirs: Option<&[PathBuf]>,
    targets: &mut Vec<PathBuf>,
) -> Result<bool, String> {
    let mut resolved_any = false;
    let mut saw_posix_shell = is_posix_shell_name(arg);
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    for dir in search_dirs {
        let cand = dir.join(arg);
        match fs::metadata(&cand) {
            Ok(cm) => {
                if cm.is_file() && (cm.mode() & 0o111 != 0) {
                    let canon = fs::canonicalize(&cand).map_err(|err| {
                        format!(
                            "cannot canonicalize {source_label} interpreter {} from {} (failing closed: {err})",
                            cand.display(),
                            src_launcher.display()
                        )
                    })?;
                    resolved_any = true;
                    if is_posix_shell_path(&canon) {
                        saw_posix_shell = true;
                    }
                    if !seen_canon.insert(canon.clone()) {
                        continue;
                    }
                    if is_env_bin_name(&canon) {
                        return Err(format!(
                            "nested env symlink {} -> {} on {source_label} from {} cannot be resolved statically (failing closed)",
                            cand.display(),
                            canon.display(),
                            src_launcher.display()
                        ));
                    }
                    if canon.starts_with(uv_py_real) {
                        targets.push(canon);
                    } else {
                        scan_launcher_file_for_uv_python(
                            &canon,
                            arg,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            false,
                            depth + 1,
                            recurse_override_dirs,
                            targets,
                        )?;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "cannot inspect {source_label} interpreter {} from {} (failing closed: {err})",
                    cand.display(),
                    src_launcher.display()
                ));
            }
        }
    }
    if require_match && !resolved_any {
        return Err(format!(
            "env shebang PATH= in {} did not resolve interpreter {arg:?} (failing closed)",
            src_launcher.display()
        ));
    }
    Ok(saw_posix_shell)
}

/// Inspect a resolved regular launcher file via an initial 4,096-byte raw-byte prefix read
/// (`(&f).take(4096)`) for `#!` shebangs (direct or `/usr/bin/env`) and, for POSIX shell scripts
/// only, an extended same-FD read up to `MAX_SHELL_LAUNCHER_BYTES` (64 KiB) + 1 sentinel byte
/// (failing closed if exceeded without a validated complete pip/distlib handoff) plus `python*`
/// wrapper reference scanning into `uv_py_real` (R16-05 / R17-03 / R24-01 / R31-02 / R32-02 /
/// R32-03). Fails closed on ANY open/read error (only skips `NotFound` when `allow_vanished ==
/// true` for direct directory entries that vanished mid-scan).
#[allow(clippy::too_many_arguments)]
fn scan_launcher_file_for_uv_python(
    p: &Path,
    fname_s: &str,
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
    allow_vanished: bool,
    depth: u8,
    inherited_path: Option<&[PathBuf]>,
    targets: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > 2 {
        return Err(format!(
            "env PATH launcher indirection exceeded depth limit at {} (failing closed)",
            p.display()
        ));
    }
    let f = match fs::File::open(p) {
        Ok(f) => f,
        Err(err) if allow_vanished && err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "cannot read executable launcher {} (failing closed): {err}",
                p.display()
            ));
        }
    };
    let mut prefix = Vec::with_capacity(4096);
    if let Err(err) = (&f).take(4096).read_to_end(&mut prefix) {
        return Err(format!(
            "failed reading prefix of launcher {} (failing closed): {err}",
            p.display()
        ));
    }
    if !prefix.starts_with(b"#!") {
        return Ok(());
    }
    let uv_py_str = uv_py_real.to_string_lossy();
    // R23-02 + R27-02: Match Linux `fs/binfmt_script.c` (`BINPRM_BUF_SIZE = 256` -> max 255 bytes
    // before `\n`, no `\r` stripping, no embedded NULs) and strictly validate UTF-8 on shebang
    // line 1 ONLY (allowing arbitrary non-UTF-8 binary bytes after line 1!).
    let nl_pos = prefix.iter().position(|&b| b == b'\n');
    if nl_pos.map_or(prefix.len() >= LINUX_SHEBANG_MAX_LINE_BYTES, |idx| {
        idx >= LINUX_SHEBANG_MAX_LINE_BYTES
    }) {
        return Err(format!(
            "shebang line 1 in {} reaches/exceeds Linux BINPRM_BUF_SIZE ({} bytes) (failing closed)",
            p.display(),
            LINUX_SHEBANG_MAX_LINE_BYTES
        ));
    }
    let line_end = nl_pos.unwrap_or(prefix.len());
    let first_line_bytes = &prefix[2..line_end];
    if first_line_bytes.contains(&0) {
        return Err(format!(
            "shebang line 1 in {} contains NUL byte (failing closed)",
            p.display()
        ));
    }
    let first_line = std::str::from_utf8(first_line_bytes).map_err(|err| {
        format!(
            "shebang line 1 in {} contains non-UTF-8 bytes (failing closed): {err}",
            p.display()
        )
    })?;
    let mut is_posix_shell_script = false;
    let mut shell_override_dirs: Option<Vec<PathBuf>> = inherited_path.map(|d| d.to_vec());
    let trimmed_line = first_line.trim_start_matches(SHEBANG_WS);
    if !trimmed_line.is_empty() {
        let interp_end = trimmed_line.find(SHEBANG_WS).unwrap_or(trimmed_line.len());
        let interp = &trimmed_line[..interp_end];
        let args_tail = trimmed_line[interp_end..].trim_start_matches(SHEBANG_WS);
        if interp.contains('$') || interp.contains('`') {
            return Err(format!(
                "shebang interpreter in {} uses dynamic expansion syntax (failing closed)",
                p.display()
            ));
        }
        if !interp.starts_with('/') {
            return Err(format!(
                "relative shebang interpreter {interp:?} in {} cannot be resolved statically (failing closed)",
                p.display()
            ));
        }
        let interp_p = Path::new(interp);
        // R25-02: Canonicalize the shebang interpreter FIRST BEFORE deciding between the GNU `env`
        // parser and direct-interpreter inspection so an external symlink named `env` pointing to
        // a uv Python binary (e.g. `/opt/shims/env -> <py0_bin>/python3`) or a `#!` script NEVER
        // enters the GNU `env` parser and drops its uv Python target!
        let interp_canon: Option<PathBuf> = match fs::canonicalize(interp_p) {
            Ok(canon) => Some(canon),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if fs::symlink_metadata(interp_p).is_ok() {
                    return Err(format!(
                        "dangling shebang interpreter symlink {interp:?} in {} (failing closed)",
                        p.display()
                    ));
                }
                None
            }
            Err(err) => {
                return Err(format!(
                    "cannot canonicalize shebang interpreter {interp:?} from {} (failing closed: {err})",
                    p.display()
                ));
            }
        };
        let interp_base = interp_p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let env_arg = args_tail.trim_matches(SHEBANG_WS);
        let is_genuine_env_shebang = interp_base == "env"
            && !env_arg.is_empty()
            && interp_canon
                .as_ref()
                .is_some_and(|c| matches!(c.to_str(), Some("/usr/bin/env" | "/bin/env")));
        if is_genuine_env_shebang {
            // R18-02 / R20-01 / R21-01 / R22-01 / R22-02 / R25-03 / R26-03: Parse `env` / `env -S`
            // / bundled `-iS` / `--split-string` with strict two-tier fail-closed classification,
            // post-`--` assignments & legacy `"-"`, GNU `env -S` escape handling, validated
            // `effective_dirs`, and complete single-arg preservation when `-S` is NOT requested!
            let mut always_fail_closed_opt: Option<String> = None;
            let mut bare_cmd_fail_closed_opt: Option<String> = None;

            let first_arg_end = env_arg.find(SHEBANG_WS).unwrap_or(env_arg.len());
            let first_arg = &env_arg[..first_arg_end];
            let short_split_pos = if first_arg.starts_with('-') && !first_arg.starts_with("--") {
                first_arg[1..].find('S')
            } else {
                None
            };
            let is_long_split =
                first_arg == "--split-string" || first_arg.starts_with("--split-string=");
            let split_words: Vec<String> = if is_long_split || short_split_pos.is_some() {
                let split_payload: &str = if first_arg.starts_with("--split-string=") {
                    &env_arg["--split-string=".len()..]
                } else if first_arg == "--split-string" {
                    env_arg[first_arg_end..].trim_start_matches(SHEBANG_WS)
                } else if let Some(s_rel) = short_split_pos {
                    // Inspect any bundled short flags preceding `S` (e.g. `-iS`, `-vS`, `-aS`)
                    let prefix_flags = &first_arg[1..1 + s_rel];
                    for ch in prefix_flags.chars() {
                        match ch {
                            'v' => {}
                            'i' => {
                                bare_cmd_fail_closed_opt
                                    .get_or_insert_with(|| format!("-i (in {first_arg})"));
                            }
                            other => {
                                always_fail_closed_opt
                                    .get_or_insert_with(|| format!("-{other} (in {first_arg})"));
                            }
                        }
                    }
                    let rest_after_s = &env_arg[2 + s_rel..];
                    if first_arg.len() == 2 + s_rel {
                        rest_after_s.trim_start_matches(SHEBANG_WS)
                    } else {
                        rest_after_s
                    }
                } else {
                    ""
                };
                tokenize_env_split_string(split_payload).map_err(|err| {
                    format!(
                        "malformed env -S shebang in {} (failing closed): {err}",
                        p.display()
                    )
                })?
            } else {
                // R25-03: Without `-S` / `--split-string`, Linux `execve(2)` passes the ENTIRE
                // optional shebang argument as ONE `argv[1]` to `env` (preserving embedded spaces
                // in paths like `#!/usr/bin/env /opt/My Tools/python3`!).
                vec![env_arg.to_string()]
            };
            let mut found_cmd = false;
            let mut end_of_env_opts = false;
            let mut saw_env_assign = false;
            let mut override_path: Option<String> = None;
            let mut active_effective_dirs: Option<Vec<PathBuf>> = None;
            let mut idx = 0usize;
            while idx < split_words.len() {
                let arg = &split_words[idx];
                idx += 1;
                if !found_cmd {
                    // R22-01: Legacy single `"-"` clears environment both before AND right after
                    // `"--"` (as long as no `NAME=VALUE` assignment has appeared yet)!
                    if !saw_env_assign && arg == "-" {
                        bare_cmd_fail_closed_opt.get_or_insert_with(|| "-".to_string());
                        continue;
                    }
                    if !end_of_env_opts {
                        if arg == "--" {
                            end_of_env_opts = true;
                            continue;
                        }
                        if arg.starts_with('-') {
                            if matches!(arg.as_str(), "-v" | "--debug") {
                                continue;
                            }
                            if matches!(arg.as_str(), "-i" | "--ignore-environment") {
                                bare_cmd_fail_closed_opt.get_or_insert_with(|| arg.clone());
                                continue;
                            }
                            if matches!(arg.as_str(), "-u" | "--unset") {
                                if idx < split_words.len() {
                                    idx += 1;
                                }
                                bare_cmd_fail_closed_opt.get_or_insert_with(|| arg.clone());
                                continue;
                            }
                            if arg.starts_with("-u") || arg.starts_with("--unset=") {
                                bare_cmd_fail_closed_opt.get_or_insert_with(|| arg.clone());
                                continue;
                            }
                            // `-C` / `--chdir`, `-C<dir>`, `--chdir=<dir>`, `-a`, `-P`, `--argv0`, or
                            // ANY unrecognized option starting with `-`: fail closed immediately so
                            // option operands are NEVER misparsed as the command!
                            always_fail_closed_opt.get_or_insert_with(|| arg.clone());
                            break;
                        }
                    }
                    // R22-01: `env` processes `NAME=VALUE` assignments BOTH before AND after `--`!
                    if let Some((var_name, var_val)) = arg.split_once('=') {
                        saw_env_assign = true;
                        if var_name == "PATH" {
                            override_path = Some(var_val.to_string());
                        } else if matches!(
                            var_name,
                            "UV_PYTHON" | "UV_PYTHON_INSTALL_DIR" | "PYTHONHOME" | "VIRTUAL_ENV"
                        ) {
                            record_if_uv(var_val, uv_py_real, targets);
                            always_fail_closed_opt
                                .get_or_insert_with(|| format!("{var_name} assignment"));
                        } else if var_val.contains('/')
                            || var_val.contains(uv_py_str.as_ref())
                            || var_val.contains("cpython-")
                        {
                            record_if_uv(var_val, uv_py_real, targets);
                        }
                        continue;
                    }
                }
                if !found_cmd {
                    found_cmd = true;
                    if let Some(ref opt_desc) = always_fail_closed_opt {
                        return Err(format!(
                            "env shebang in {} uses resolution-altering {opt_desc} (failing closed)",
                            p.display()
                        ));
                    }
                    if arg.contains('$') || arg.contains('`') || arg.starts_with("~/") {
                        return Err(format!(
                            "env shebang command in {} uses dynamic expansion syntax (failing closed)",
                            p.display()
                        ));
                    }
                    if let Some(ref opt_desc) = bare_cmd_fail_closed_opt
                        && !arg.starts_with('/')
                    {
                        return Err(format!(
                            "env shebang in {} uses resolution-altering {opt_desc} with non-absolute command (failing closed)",
                            p.display()
                        ));
                    }
                    // R20-01 + R21-01 + R22-02: Validate & build `effective_dirs` BEFORE branching
                    // on command type so relative/empty `PATH=` entries fail closed AND absolute
                    // external launcher wrappers receive the overridden `PATH`!
                    active_effective_dirs = if let Some(ref custom_path) = override_path {
                        let mut dirs = Vec::new();
                        for raw_dir in custom_path.split(':') {
                            if raw_dir.is_empty() || !raw_dir.starts_with('/') {
                                return Err(format!(
                                    "env shebang in {} uses relative/empty PATH= entry {raw_dir:?} (failing closed)",
                                    p.display()
                                ));
                            }
                            record_if_uv(raw_dir, uv_py_real, targets);
                            dirs.push(PathBuf::from(raw_dir));
                        }
                        Some(dirs)
                    } else {
                        inherited_path.map(|dirs| dirs.to_vec())
                    };
                    let effective_dirs = active_effective_dirs.as_deref();
                    // R23-01 (Astra + Neon): Unconditionally fail closed on ANY nested `env`
                    // command (bare `env` OR path-qualified `/usr/bin/env`), REGARDLESS of whether
                    // `effective_dirs` is `Some` or `None`!
                    if arg == "env" || is_env_bin_name(Path::new(arg)) {
                        return Err(format!(
                            "nested env invocation {arg:?} in {} cannot be resolved statically (failing closed)",
                            p.display()
                        ));
                    }
                    if arg.contains('/') {
                        if !arg.starts_with('/') {
                            return Err(format!(
                                "env shebang in {} uses relative interpreter path {arg:?} (failing closed)",
                                p.display()
                            ));
                        }
                        let arg_p = Path::new(arg);
                        if is_posix_shell_path(arg_p) {
                            is_posix_shell_script = true;
                        }
                        // R24-02: ALWAYS canonicalize FIRST and reject canonical `env` BEFORE
                        // classifying uv membership (blocks `<uv_python>/env-link -> /usr/bin/env`!).
                        match fs::canonicalize(arg_p) {
                            Ok(canon) => {
                                if is_env_bin_name(&canon) {
                                    return Err(format!(
                                        "nested env symlink {arg:?} -> {} in {} cannot be resolved statically (failing closed)",
                                        canon.display(),
                                        p.display()
                                    ));
                                }
                                if is_posix_shell_path(&canon) {
                                    is_posix_shell_script = true;
                                }
                                if canon.starts_with(uv_py_real) {
                                    targets.push(canon);
                                } else {
                                    let cm = fs::metadata(&canon).map_err(|err| {
                                        format!(
                                            "cannot stat env launcher target {} from {} (failing closed: {err})",
                                            canon.display(),
                                            p.display()
                                        )
                                    })?;
                                    if cm.is_file() {
                                        let cname = arg_p
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("");
                                        scan_launcher_file_for_uv_python(
                                            &canon,
                                            cname,
                                            local_bin,
                                            uv_py_real,
                                            inherited_path_raw,
                                            false,
                                            depth + 1,
                                            effective_dirs,
                                            targets,
                                        )?;
                                    } else if override_path.is_some() {
                                        return Err(format!(
                                            "env launcher target {} from {} is not a regular file (failing closed)",
                                            canon.display(),
                                            p.display()
                                        ));
                                    }
                                }
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                if fs::symlink_metadata(arg_p).is_ok() {
                                    return Err(format!(
                                        "dangling env launcher symlink {arg:?} in {} (failing closed)",
                                        p.display()
                                    ));
                                }
                                if override_path.is_some() {
                                    return Err(format!(
                                        "env PATH= launcher target {arg:?} from {} does not exist (failing closed)",
                                        p.display()
                                    ));
                                }
                                if arg_p.starts_with(uv_py_real) {
                                    targets.push(arg_p.to_path_buf());
                                }
                            }
                            Err(err) => {
                                return Err(format!(
                                    "cannot canonicalize env launcher target {arg:?} from {} (failing closed: {err})",
                                    p.display()
                                ));
                            }
                        }
                    } else if let Some(search_dirs) = effective_dirs {
                        if inspect_path_candidates(
                            arg,
                            search_dirs,
                            true,
                            "env PATH",
                            p,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            depth,
                            Some(search_dirs),
                            targets,
                        )? {
                            is_posix_shell_script = true;
                        }
                    } else {
                        // R24-01 + R25-01 + R26-01: Without explicit `PATH=`, validate and search
                        // the RAW UNNORMALIZED original inherited `PATH` captured BEFORE
                        // `build_canonical_env()` — conservatively inspecting EVERY matching
                        // executable candidate across all directories!
                        let ambient_dirs = resolve_validated_inherited_path_dirs(
                            inherited_path_raw,
                            local_bin,
                            arg,
                            p,
                        )?;
                        if inspect_path_candidates(
                            arg,
                            &ambient_dirs,
                            false,
                            "inherited PATH",
                            p,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            depth,
                            None,
                            targets,
                        )? {
                            is_posix_shell_script = true;
                        }
                    }
                    if let Some(dirs) = effective_dirs {
                        shell_override_dirs = Some(dirs.to_vec());
                    }
                } else if arg.contains('/')
                    || arg.contains(uv_py_str.as_ref())
                    || arg.contains("cpython-")
                {
                    inspect_shebang_arg_for_uv(
                        arg,
                        p,
                        local_bin,
                        uv_py_real,
                        inherited_path_raw,
                        depth,
                        active_effective_dirs.as_deref().or(inherited_path),
                        targets,
                    )?;
                }
            }
            if let Some(ref opt_desc) = always_fail_closed_opt {
                return Err(format!(
                    "env shebang in {} uses resolution-altering {opt_desc} (failing closed)",
                    p.display()
                ));
            }
        } else {
            // R22-02 + R23-01 + R24-02 + R24-03 + R25-02: Direct non-`env` shebang wrapper
            // (using the already-canonicalized `interp_canon`!):
            // - Reject canonical `env` (blocks `<uv_python>/env-link -> /usr/bin/env` and bare
            //   `#!/usr/bin/env` with no args!)
            // - Record canonical uv targets (including `/opt/shims/env -> <py0_bin>/python3`!)
            // - Recurse external `#!` wrappers
            // - Inspect the COMPLETE trimmed `argv[1]` argument (preserving spaces in e.g.
            //   `--python=/opt/My Tools/python3`) before whitespace-split tokens!
            if is_posix_shell_name(interp_base)
                || interp_canon.as_deref().is_some_and(is_posix_shell_path)
            {
                is_posix_shell_script = true;
            }
            match interp_canon {
                Some(canon) if is_env_bin_name(&canon) => {
                    return Err(format!(
                        "shebang interpreter {interp:?} resolves to env ({}) in {} (failing closed)",
                        canon.display(),
                        p.display()
                    ));
                }
                Some(canon) if canon.starts_with(uv_py_real) => targets.push(canon),
                Some(canon) => match fs::metadata(&canon) {
                    Ok(cm) if cm.is_file() => {
                        scan_launcher_file_for_uv_python(
                            &canon,
                            interp_base,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            false,
                            depth + 1,
                            inherited_path,
                            targets,
                        )?;
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(format!(
                            "cannot stat shebang interpreter {} from {} (failing closed: {err})",
                            canon.display(),
                            p.display()
                        ));
                    }
                },
                None => {
                    if interp_p.starts_with(uv_py_real) {
                        targets.push(interp_p.to_path_buf());
                    }
                }
            }
            if !env_arg.is_empty() {
                inspect_shebang_arg_for_uv(
                    env_arg,
                    p,
                    local_bin,
                    uv_py_real,
                    inherited_path_raw,
                    depth,
                    inherited_path,
                    targets,
                )?;
                for tok in env_arg.split(SHEBANG_WS).filter(|s| !s.is_empty()) {
                    if tok != env_arg
                        && (tok.contains('/')
                            || tok.contains(uv_py_str.as_ref())
                            || tok.contains("cpython-"))
                    {
                        inspect_shebang_arg_for_uv(
                            tok,
                            p,
                            local_bin,
                            uv_py_real,
                            inherited_path_raw,
                            depth,
                            inherited_path,
                            targets,
                        )?;
                    }
                }
            }
        }
    }
    let mut body_end = prefix.len();
    if is_posix_shell_script {
        // R31-02: Continue reading up to `MAX_SHELL_LAUNCHER_BYTES` (64 KiB) from the SAME open
        // descriptor `f` (zero TOCTOU re-open) and fail closed if exceeded without a completed
        // distlib handoff! Non-shell shebangs & binaries remain bounded to the initial 4 KiB read.
        let mut body_truncated = false;
        if prefix.len() == 4096 {
            let extra_cap = (MAX_SHELL_LAUNCHER_BYTES - 4096 + 1) as u64;
            if let Err(err) = (&f).take(extra_cap).read_to_end(&mut prefix) {
                return Err(format!(
                    "failed reading shell launcher body {} (failing closed): {err}",
                    p.display()
                ));
            }
            if prefix.len() > MAX_SHELL_LAUNCHER_BYTES {
                body_truncated = true;
                body_end = MAX_SHELL_LAUNCHER_BYTES;
            } else {
                body_end = prefix.len();
            }
        }
        if line_end < body_end {
            inspect_posix_shell_wrapper_body(
                &prefix[line_end + 1..body_end],
                body_truncated,
                p,
                local_bin,
                uv_py_real,
                inherited_path_raw,
                depth,
                shell_override_dirs.as_deref(),
                targets,
            )?;
        }
    }
    if fname_s.to_ascii_lowercase().starts_with("python") {
        let prefix_lossy = String::from_utf8_lossy(&prefix[..body_end]);
        if prefix_lossy.contains(uv_py_str.as_ref()) || prefix_lossy.contains("cpython-") {
            for token in prefix_lossy.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            {
                record_if_uv(token, uv_py_real, targets);
            }
        }
    }
    Ok(())
}

/// Scan the configured local binary directory (`~/.local/bin`) for active Python/uv launchers
/// pointing into `uv_py_real` (R15-05 / R16-05 / R17-03). Inspects BOTH direct regular files AND
/// resolved targets of symlinks (including external scripts whose `#!` references a uv Python!),
/// failing closed if `local_bin` is symlinked/unreadable or any launcher symlink/file cannot be
/// safely resolved and read!
fn collect_local_bin_uv_python_targets(
    local_bin: &Path,
    uv_py_real: &Path,
    inherited_path_raw: &InheritedPath,
) -> Result<Vec<PathBuf>, String> {
    let meta = match fs::symlink_metadata(local_bin) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot stat {}: {e}", local_bin.display())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "local bin path {} is symlinked or not a directory (failing closed)",
            local_bin.display()
        ));
    }
    let rd = fs::read_dir(local_bin)
        .map_err(|e| format!("cannot read local bin {}: {e}", local_bin.display()))?;
    let mut targets = Vec::new();
    for entry_res in rd {
        let e = entry_res
            .map_err(|err| format!("failed reading entry in {}: {err}", local_bin.display()))?;
        let p = e.path();
        let em = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("cannot stat {}: {err}", p.display())),
        };
        let fname = e.file_name();
        let fname_s = fname.to_string_lossy();
        if em.file_type().is_symlink() {
            match fs::canonicalize(&p) {
                Ok(target) => {
                    if target.starts_with(uv_py_real) {
                        targets.push(target);
                    } else {
                        // R17-03: A `~/.local/bin/<tool>` symlink pointing outside `uv/python/`
                        // may point to a launcher script whose `#!` references an older uv Python!
                        let tm = fs::metadata(&target).map_err(|err| {
                            format!(
                                "cannot stat symlinked launcher target {} -> {} (failing closed): {err}",
                                p.display(),
                                target.display()
                            )
                        })?;
                        if tm.is_file() {
                            scan_launcher_file_for_uv_python(
                                &target,
                                &fname_s,
                                local_bin,
                                uv_py_real,
                                inherited_path_raw,
                                false,
                                0,
                                None,
                                &mut targets,
                            )?;
                        } else {
                            // R18-02: Reject ALL unsupported non-regular external symlink targets
                            // (including directories, FIFOs, sockets, devices) fail-closed!
                            return Err(format!(
                                "symlinked launcher {} resolves to non-regular target {} (failing closed)",
                                p.display(),
                                target.display()
                            ));
                        }
                    }
                }
                Err(err) => {
                    let link_raw = fs::read_link(&p)
                        .map(|t| t.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    return Err(format!(
                        "cannot resolve launcher symlink {} -> {} (failing closed): {err}",
                        p.display(),
                        link_raw
                    ));
                }
            }
        } else if em.is_file() {
            scan_launcher_file_for_uv_python(
                &p,
                &fname_s,
                local_bin,
                uv_py_real,
                inherited_path_raw,
                true,
                0,
                None,
                &mut targets,
            )?;
        }
    }
    Ok(targets)
}

/// Fail-closed `pyvenv.cfg` discovery (R12-06 / R13-05 / R14-05 / R15-05):
/// - Fails closed on symlinked or non-directory discovery roots or unreadable directories.
/// - Inspects symlinked `.venv`/`venv` directories directly when they resolve to a readable dir
///   containing a `pyvenv.cfg` (protecting referenced CPython patches!).
/// - Fails closed on dangling/unreadable `.venv`/`venv` symlinks OR any other non-excluded symlink
///   pointing to a directory that could conceal a virtual environment.
/// - When `root` contains `pyvenv.cfg`, records it and skips ONLY standard venv internal subtrees
///   (`bin`, `lib`, `lib64`, `include`, `share`, `Scripts`) while STILL traversing any sibling or
///   nested directories beside `pyvenv.cfg`!
/// - Fails closed if ANY non-excluded subdirectory exists at `depth >= max_depth` so traversal is
///   never silently truncated.
/// - Skips only irrelevant directories (`.git`, `node_modules`, `target`, `__pycache__`,
///   `iphone-backup`, `pi-backups`) — NEVER skips `.venv` or `venv`!
fn collect_pyvenv_cfgs(
    root: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot stat {}: {e}", root.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlinked discovery root {} (failing closed)",
            root.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "non-directory discovery root {} (failing closed)",
            root.display()
        ));
    }
    let cfg = root.join("pyvenv.cfg");
    let has_local_pyvenv = match fs::symlink_metadata(&cfg) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
            out.push(cfg);
            true
        }
        Ok(_) => {
            return Err(format!(
                "unexpected non-regular pyvenv.cfg at {}",
                cfg.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("cannot stat {}: {e}", cfg.display())),
    };
    let entries =
        fs::read_dir(root).map_err(|e| format!("cannot read directory {}: {e}", root.display()))?;
    for entry_res in entries {
        let e = entry_res
            .map_err(|err| format!("failed reading entry in {}: {err}", root.display()))?;
        let p = e.path();
        let child_meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("cannot stat {}: {err}", p.display())),
        };
        let name = e.file_name();
        let ns = name.to_string_lossy();
        let is_excluded = matches!(
            ns.as_ref(),
            ".git" | "node_modules" | "target" | "__pycache__" | "iphone-backup" | "pi-backups"
        ) || (has_local_pyvenv && is_venv_internal_subdir(ns.as_ref()));
        if child_meta.file_type().is_symlink() {
            if is_excluded {
                continue;
            }
            if is_venv_dir_name(ns.as_ref()) {
                let target_meta = fs::metadata(&p).map_err(|err| {
                    format!(
                        "dangling or unreadable symlinked venv {} (failing closed: {err})",
                        p.display()
                    )
                })?;
                if !target_meta.is_dir() {
                    return Err(format!(
                        "symlinked venv {} does not point to a directory (failing closed)",
                        p.display()
                    ));
                }
                let linked_cfg = p.join("pyvenv.cfg");
                let cfg_meta = fs::metadata(&linked_cfg).map_err(|err| {
                    format!(
                        "symlinked venv {} missing readable pyvenv.cfg (failing closed: {err})",
                        p.display()
                    )
                })?;
                if !cfg_meta.is_file() {
                    return Err(format!(
                        "symlinked venv {} has non-file pyvenv.cfg (failing closed)",
                        p.display()
                    ));
                }
                out.push(linked_cfg);
                continue;
            }
            // R19-08: Distinguish confirmed non-directory / genuinely dangling (`NotFound`)
            // symlinks from directory symlinks AND unreadable/unresolvable target metadata errors
            // (`EACCES`, `ELOOP`, I/O errors) that could conceal a virtualenv inside an external dir!
            match fs::metadata(&p) {
                Ok(target_meta) if target_meta.is_dir() => {
                    return Err(format!(
                        "symlinked directory {} encountered during reference discovery (failing closed)",
                        p.display()
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!(
                        "cannot inspect symlink target {} during reference discovery (failing closed: {err})",
                        p.display()
                    ));
                }
            }
            continue;
        }
        if child_meta.is_dir() {
            if is_excluded {
                continue;
            }
            if depth >= max_depth {
                return Err(format!(
                    "reference discovery truncated at depth limit ({max_depth}) at {}",
                    p.display()
                ));
            }
            collect_pyvenv_cfgs(&p, depth + 1, max_depth, out)?;
        }
    }
    Ok(())
}

/// Extract referenced interpreter paths from `pyvenv.cfg` (`home = ...`, `executable = ...`,
/// `base-executable = ...`, `base-prefix = ...`) and resolve via `canonicalize` so symlinks or
/// alias directories pointing into a CPython installation also protect it (R13-05).
fn extract_pyvenv_resolved_paths(cfg_text: &str) -> Vec<PathBuf> {
    let mut resolved = Vec::new();
    for line in cfg_text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        if !matches!(
            key.as_str(),
            "home" | "executable" | "base-executable" | "base-prefix" | "base-exec-prefix"
        ) {
            continue;
        }
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        let p = PathBuf::from(val);
        if let Ok(canon) = fs::canonicalize(&p) {
            resolved.push(canon);
        }
        resolved.push(p);
    }
    resolved
}

pub fn task_cleanup_versioned_tools(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut scan_issues = Vec::new();
    let mut reclaimed = 0u64;
    let mut uv_ref_incomplete_reason: Option<String> = None;
    let trusted_local_share = std::slice::from_ref(&ctx.hp.local_share);

    // 1. Claude Code versions (strict numeric semver regular files ONLY; keep active + 1 rollback)
    // Neon R18-02 / Astra R18-08: Strictly distinguish `ErrorKind::NotFound` from permission/I/O
    // errors on `claude_bin` and `canonicalize` calls (never swallow `EACCES` via `.exists()`!).
    let cv_dir = &ctx.hp.claude_versions;
    let claude_bin = ctx.hp.local_bin.join("claude");
    let cv_dir_ok = !ctx.is_cancelled()
        && stat_real_dir_strict(
            cv_dir,
            "claude versions",
            ctx.dry_run,
            &mut scan_issues,
            &mut errors,
        );
    let claude_active = if cv_dir_ok {
        match fs::symlink_metadata(&claude_bin) {
            Ok(_) => match (fs::canonicalize(cv_dir), fs::canonicalize(&claude_bin)) {
                (Ok(cv_dir_real), Ok(active_ver)) => Some((cv_dir_real, active_ver)),
                (Err(err), _) if err.kind() == std::io::ErrorKind::NotFound => None,
                (_, Err(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
                (Err(err), _) => {
                    let msg = format!("cannot canonicalize claude versions dir: {err}");
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    None
                }
                (_, Err(err)) => {
                    let msg = format!("cannot canonicalize {}: {err}", claude_bin.display());
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    None
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                let msg = format!("cannot stat {}: {err}", claude_bin.display());
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
                None
            }
        }
    } else {
        None
    };
    if let Some((cv_dir_real, active_ver)) = claude_active
        && active_ver.parent() == Some(cv_dir_real.as_path())
        && let Some(active_name) = active_ver.file_name().and_then(|n| n.to_str())
        && let Some(active_semver) = parse_strict_semver(active_name)
    {
        let mut older: Vec<(Vec<u64>, i64, PathBuf)> = Vec::new();
        for e in read_dir_entries_strict(
            cv_dir,
            "claude versions",
            ctx.dry_run,
            &mut scan_issues,
            &mut errors,
        ) {
            let p = e.path();
            let meta = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    let msg = format!("cannot stat claude version {}: {err}", p.display());
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    continue;
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let Some(name) = e.file_name().to_str().map(String::from) else {
                continue;
            };
            let Some(ver) = parse_strict_semver(&name) else {
                continue;
            };
            if fs::canonicalize(&p).ok().as_ref() == Some(&active_ver) {
                continue;
            }
            if ver >= active_semver {
                continue;
            }
            older.push((ver, meta.mtime(), p));
        }
        older.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        // Retain active + 1 newest older rollback version; prune strictly older entries only.
        for (_, _, old) in older.into_iter().skip(1) {
            if ctx.is_cancelled() {
                errors.push("clean-versions cancelled".to_string());
                break;
            }
            match ctx
                .cleaner
                .safe_delete(&old, trusted_local_share, false, false, false)
            {
                Ok((true, sz, _)) => {
                    reclaimed = reclaimed.saturating_add(sz);
                    let n = old.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                    notes.push(format!("claude old version {n} ({})", fmt_bytes(sz)));
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    if ctx.dry_run {
                        scan_issues.push(e.message);
                    } else {
                        errors.push(e.message);
                    }
                }
                Err(_) => {}
            }
        }
    }

    // 2. Claude Desktop setup staging
    let cds = &ctx.hp.claude_desktop_setup;
    if !ctx.is_cancelled()
        && stat_real_dir_strict(
            cds,
            "claude-desktop-setup",
            ctx.dry_run,
            &mut scan_issues,
            &mut errors,
        )
    {
        let inst = ctx.run(
            &[
                RPM_BIN,
                "-q",
                "--qf",
                "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}",
                "claude-desktop",
            ],
            15.0,
        );
        if inst.code == 0 && !inst.stdout.trim().is_empty() {
            let inst_nvra = inst.stdout.trim();
            for rel_junk in ["data", "control", "data.tar.xz", "control.tar.xz"] {
                if ctx.is_cancelled() {
                    errors.push("clean-versions cancelled".to_string());
                    break;
                }
                let p = cds.join(rel_junk);
                let is_non_link = match fs::symlink_metadata(&p) {
                    Ok(m) => !m.file_type().is_symlink(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => {
                        let msg = format!("cannot stat claude-desktop-setup/{rel_junk}: {err}");
                        if ctx.dry_run {
                            scan_issues.push(msg);
                        } else {
                            errors.push(msg);
                        }
                        false
                    }
                };
                if is_non_link {
                    match ctx
                        .cleaner
                        .safe_delete(&p, trusted_local_share, false, false, false)
                    {
                        Ok((true, sz, _)) => {
                            reclaimed = reclaimed.saturating_add(sz);
                            notes.push(format!(
                                "claude-desktop-setup/{rel_junk} ({})",
                                fmt_bytes(sz)
                            ));
                        }
                        Ok((false, _, _)) => {}
                        Err(e) if e.is_actionable() => {
                            if ctx.dry_run {
                                scan_issues.push(e.message);
                            } else {
                                errors.push(e.message);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            for e in read_dir_entries_strict(
                cds,
                "claude-desktop-setup",
                ctx.dry_run,
                &mut scan_issues,
                &mut errors,
            ) {
                if ctx.is_cancelled() {
                    errors.push("clean-versions cancelled".to_string());
                    break;
                }
                let deb = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                let is_plain_file = match fs::symlink_metadata(&deb) {
                    Ok(m) => !m.file_type().is_symlink() && m.is_file(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => {
                        let msg = format!("cannot stat {}: {err}", deb.display());
                        if ctx.dry_run {
                            scan_issues.push(msg);
                        } else {
                            errors.push(msg);
                        }
                        false
                    }
                };
                if is_plain_file && name.starts_with("claude-desktop_") && name.ends_with(".deb") {
                    match ctx
                        .cleaner
                        .safe_delete(&deb, trusted_local_share, false, false, false)
                    {
                        Ok((true, sz, _)) => {
                            reclaimed = reclaimed.saturating_add(sz);
                            notes.push(format!("superseded {name} ({})", fmt_bytes(sz)));
                        }
                        Ok((false, _, _)) => {}
                        Err(e) if e.is_actionable() => {
                            if ctx.dry_run {
                                scan_issues.push(e.message);
                            } else {
                                errors.push(e.message);
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            let rpm_dir = cds.join("rpmbuild").join("RPMS").join("x86_64");
            if !ctx.is_cancelled()
                && stat_real_dir_strict(
                    &rpm_dir,
                    "claude-desktop rpmbuild",
                    ctx.dry_run,
                    &mut scan_issues,
                    &mut errors,
                )
            {
                let keep_rpm = format!("{inst_nvra}.rpm");
                for e in read_dir_entries_strict(
                    &rpm_dir,
                    "claude-desktop rpmbuild",
                    ctx.dry_run,
                    &mut scan_issues,
                    &mut errors,
                ) {
                    if ctx.is_cancelled() {
                        errors.push("clean-versions cancelled".to_string());
                        break;
                    }
                    let rpm_f = e.path();
                    let name = e.file_name().to_string_lossy().to_string();
                    let is_plain_file = match fs::symlink_metadata(&rpm_f) {
                        Ok(m) => !m.file_type().is_symlink() && m.is_file(),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                        Err(err) => {
                            let msg = format!("cannot stat {}: {err}", rpm_f.display());
                            if ctx.dry_run {
                                scan_issues.push(msg);
                            } else {
                                errors.push(msg);
                            }
                            false
                        }
                    };
                    if is_plain_file
                        && name.starts_with("claude-desktop-")
                        && name.ends_with(".rpm")
                        && name != keep_rpm
                    {
                        match ctx.cleaner.safe_delete(
                            &rpm_f,
                            trusted_local_share,
                            false,
                            false,
                            false,
                        ) {
                            Ok((true, sz, _)) => {
                                reclaimed = reclaimed.saturating_add(sz);
                                notes.push(format!("superseded {name} ({})", fmt_bytes(sz)));
                            }
                            Ok((false, _, _)) => {}
                            Err(e) if e.is_actionable() => {
                                if ctx.dry_run {
                                    scan_issues.push(e.message);
                                } else {
                                    errors.push(e.message);
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }
    }

    // 3. AWS CLI v2 superseded versions (strict numeric semver + `<dir>/bin/aws` layout ONLY;
    //    keep active + 1 newest older rollback version; non-version dirs like `notes/` preserved!)
    //    R17-09: Distinguish `ErrorKind::NotFound` from permission/I/O errors on `aws-cli/v2` and
    //    every child entry!
    let aws_v2 = ctx.hp.local_share.join("aws-cli").join("v2");
    let aws_cur = aws_v2.join("current");
    let aws_v2_ok = !ctx.is_cancelled()
        && stat_real_dir_strict(
            &aws_v2,
            "aws-cli v2",
            ctx.dry_run,
            &mut scan_issues,
            &mut errors,
        );
    let aws_cur_is_link = if aws_v2_ok {
        match fs::symlink_metadata(&aws_cur) {
            Ok(m) => m.file_type().is_symlink(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                let msg = format!("cannot stat aws-cli v2/current: {err}");
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
                false
            }
        }
    } else {
        false
    };
    let aws_active = if aws_v2_ok && aws_cur_is_link {
        match (fs::canonicalize(&aws_v2), fs::canonicalize(&aws_cur)) {
            (Ok(aws_v2_real), Ok(cur_real)) => Some((aws_v2_real, cur_real)),
            (Err(err), _) if err.kind() == std::io::ErrorKind::NotFound => None,
            (_, Err(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
            (Err(err), _) => {
                let msg = format!("cannot canonicalize aws-cli v2: {err}");
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
                None
            }
            (_, Err(err)) => {
                let msg = format!("cannot canonicalize aws-cli v2/current: {err}");
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
                None
            }
        }
    } else {
        None
    };
    if let Some((aws_v2_real, cur_real)) = aws_active
        && cur_real.parent() == Some(aws_v2_real.as_path())
        && let Some(cur_name) = cur_real.file_name().and_then(|n| n.to_str())
        && let Some(cur_semver) = parse_strict_semver(cur_name)
    {
        let mut vers: Vec<(Vec<u64>, PathBuf)> = Vec::new();
        for e in read_dir_entries_strict(
            &aws_v2,
            "aws-cli v2",
            ctx.dry_run,
            &mut scan_issues,
            &mut errors,
        ) {
            let p = e.path();
            let meta = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    let msg = format!("cannot stat aws-cli version {}: {err}", p.display());
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    continue;
                }
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let Some(n) = e.file_name().to_str().map(String::from) else {
                continue;
            };
            let Some(ver) = parse_strict_semver(&n) else {
                continue;
            };
            if fs::canonicalize(&p).ok().as_ref() == Some(&cur_real) {
                continue;
            }
            if ver >= cur_semver {
                continue;
            }
            match has_valid_aws_cli_layout_strict(&p) {
                Ok(true) => vers.push((ver, p)),
                Ok(false) => {}
                Err(msg) => {
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                }
            }
        }
        vers.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, old) in vers.into_iter().skip(1) {
            if ctx.is_cancelled() {
                errors.push("clean-versions cancelled".to_string());
                break;
            }
            match ctx
                .cleaner
                .safe_delete(&old, trusted_local_share, false, false, false)
            {
                Ok((true, sz, _)) => {
                    reclaimed = reclaimed.saturating_add(sz);
                    let n = old.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                    notes.push(format!("aws-cli old v2/{n} ({})", fmt_bytes(sz)));
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    if ctx.dry_run {
                        scan_issues.push(e.message);
                    } else {
                        errors.push(e.message);
                    }
                }
                Err(_) => {}
            }
        }
    }

    // 4. UV Python superseded patch dirs ONLY within the EXACT SAME `(major, minor, platform)`
    //    compatible family, keeping newest + at least 1 rollback patch per family, never deleting
    //    a sole installation/minor series, and failing CLOSED if reference discovery cannot complete!
    let uv_py = &ctx.hp.uv_python;
    let uv_py_usable = match fs::symlink_metadata(uv_py) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Ok(_) => {
            uv_ref_incomplete_reason = Some(format!(
                "uv/python path {} is symlinked or not a directory",
                uv_py.display()
            ));
            false
        }
        Err(e) => {
            uv_ref_incomplete_reason = Some(format!("cannot stat {}: {e}", uv_py.display()));
            false
        }
    };
    if uv_py_usable {
        let uv_py_real = fs::canonicalize(uv_py).unwrap_or_else(|_| uv_py.clone());
        let mut referenced: HashSet<PathBuf> = HashSet::new();
        let mut by_family: BTreeMap<CpythonFamily, Vec<CpythonCandidate>> = BTreeMap::new();
        let mut ref_scan_ok = true;
        let mut uv_dir_read_failed = false;

        match fs::read_dir(uv_py) {
            Ok(rd) => {
                for entry_res in rd {
                    let Ok(e) = entry_res else {
                        ref_scan_ok = false;
                        uv_dir_read_failed = true;
                        break;
                    };
                    let p = e.path();
                    let Ok(meta) = fs::symlink_metadata(&p) else {
                        ref_scan_ok = false;
                        uv_dir_read_failed = true;
                        break;
                    };
                    if meta.file_type().is_symlink() {
                        match fs::canonicalize(&p) {
                            Ok(r) => {
                                referenced.insert(r);
                            }
                            Err(_) => {
                                // Broken/unresolvable symlink inside uv/python -> fail closed!
                                ref_scan_ok = false;
                            }
                        }
                    } else if meta.is_dir()
                        && let Some(name) = e.file_name().to_str()
                        && let Some((family, patch)) = parse_cpython_dirname(name)
                    {
                        match has_valid_cpython_layout_strict(&p) {
                            Ok(true) => match fs::canonicalize(&p) {
                                Ok(r) => {
                                    by_family.entry(family).or_default().push(CpythonCandidate {
                                        patch,
                                        name: name.to_string(),
                                        path: p,
                                        real: r,
                                    });
                                }
                                Err(err) => {
                                    ref_scan_ok = false;
                                    uv_ref_incomplete_reason = Some(format!(
                                        "cannot canonicalize uv Python {}: {err}",
                                        p.display()
                                    ));
                                }
                            },
                            Ok(false) => {}
                            Err(reason) => {
                                // R18-08: Fail closed on interpreter-layout metadata/permission errors!
                                ref_scan_ok = false;
                                uv_ref_incomplete_reason = Some(reason);
                            }
                        }
                    }
                }
            }
            Err(_) => {
                ref_scan_ok = false;
                uv_dir_read_failed = true;
            }
        }

        let has_prunable_uv_family = by_family.values().any(|m| m.len() > 2);
        let mut cfgs = Vec::new();
        if uv_dir_read_failed {
            uv_ref_incomplete_reason = Some("cannot inspect uv/python directory".to_string());
        } else if has_prunable_uv_family {
            if ref_scan_ok {
                if let Err(reason) = collect_pyvenv_cfgs(&ctx.hp.workspace, 0, 4, &mut cfgs) {
                    ref_scan_ok = false;
                    uv_ref_incomplete_reason = Some(reason);
                } else if let Err(reason) = collect_pyvenv_cfgs(
                    &ctx.hp.local_share.join("uv").join("tools"),
                    0,
                    3,
                    &mut cfgs,
                ) {
                    ref_scan_ok = false;
                    uv_ref_incomplete_reason = Some(reason);
                } else {
                    match collect_local_bin_uv_python_targets(
                        &ctx.hp.local_bin,
                        &uv_py_real,
                        ctx.raw_inherited_path(),
                    ) {
                        Ok(launcher_targets) => referenced.extend(launcher_targets),
                        Err(reason) => {
                            ref_scan_ok = false;
                            uv_ref_incomplete_reason = Some(reason);
                        }
                    }
                }
            } else {
                uv_ref_incomplete_reason
                    .get_or_insert_with(|| "unreadable or broken symlink in uv/python".to_string());
            }

            if ref_scan_ok {
                let mut all_cands: Vec<(&str, &PathBuf)> = Vec::new();
                for members in by_family.values() {
                    for cand in members {
                        all_cands.push((cand.name.as_str(), &cand.real));
                    }
                }
                for cfg in &cfgs {
                    let Ok(txt) = fs::read_to_string(cfg) else {
                        // Fail closed if any discovered pyvenv.cfg cannot be read!
                        ref_scan_ok = false;
                        uv_ref_incomplete_reason = Some(format!("cannot read {}", cfg.display()));
                        break;
                    };
                    let resolved_paths = extract_pyvenv_resolved_paths(&txt);
                    for (name, real) in &all_cands {
                        if txt.contains(*name)
                            || resolved_paths.iter().any(|rp| rp.starts_with(real))
                        {
                            referenced.insert((*real).clone());
                        }
                    }
                }
            }
        }

        if uv_dir_read_failed || (has_prunable_uv_family && !ref_scan_ok) {
            let detail = uv_ref_incomplete_reason
                .as_deref()
                .unwrap_or("incomplete reference discovery");
            notes.push(format!(
                "Retained uv Python installations (incomplete reference discovery — fail-closed: {detail})"
            ));
        } else if has_prunable_uv_family {
            'uv_prune: for (_family, mut members) in by_family {
                // Sort descending by patch: index 0 = newest, index 1 = rollback (ALWAYS preserved!).
                members.sort_by(|a, b| b.patch.cmp(&a.patch).then_with(|| b.name.cmp(&a.name)));
                for cand in members.into_iter().skip(2) {
                    if ctx.is_cancelled() {
                        errors.push("clean-versions cancelled".to_string());
                        break 'uv_prune;
                    }
                    let is_referenced = referenced
                        .iter()
                        .any(|r| r == &cand.real || r.starts_with(&cand.real));
                    if !is_referenced {
                        match ctx.cleaner.safe_delete(
                            &cand.path,
                            trusted_local_share,
                            false,
                            false,
                            false,
                        ) {
                            Ok((true, sz, _)) => {
                                reclaimed = reclaimed.saturating_add(sz);
                                notes.push(format!(
                                    "uv superseded {} ({})",
                                    cand.name,
                                    fmt_bytes(sz)
                                ));
                            }
                            Ok((false, _, _)) => {}
                            Err(e) if e.is_actionable() => {
                                if ctx.dry_run {
                                    scan_issues.push(e.message);
                                } else {
                                    errors.push(e.message);
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-versions",
            "cleanup-safe",
            "Superseded tool versions & staging",
            Status::Failed,
        )
        .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
        .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
        .with_failed_count(errors.len())
        .with_notes(notes)
        .with_error(errors.join("; "));
    }

    // R13-13 / Neon R13-01 / R16-11: Gate Available/Cleaned strictly on `reclaimed > 0`; report
    // `Deferred` when uv Python reference discovery or directory scan failed closed with 0 B
    // reclaimed, and propagate `defer_reason` so `build_cleanup_tier_plan()` sets
    // `estimate_complete=false`!
    let combined_defer: Option<String> = match (uv_ref_incomplete_reason, scan_issues.is_empty()) {
        (Some(uv), true) => Some(format!("uv Python reference scan incomplete ({uv})")),
        (Some(uv), false) => Some(format!(
            "uv Python reference scan incomplete ({uv}); {}",
            scan_issues.join("; ")
        )),
        (None, false) => Some(format!(
            "incomplete version scan: {}",
            scan_issues.join("; ")
        )),
        (None, true) => None,
    };
    let has_work = reclaimed > 0;
    let status = if !has_work && combined_defer.is_some() {
        Status::Deferred
    } else if has_work {
        if ctx.dry_run {
            Status::Available
        } else {
            Status::Cleaned
        }
    } else {
        Status::UpToDate
    };
    let mut tr = TaskResult::new(
        "clean-versions",
        "cleanup-safe",
        "Superseded tool versions & staging",
        status,
    )
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["No superseded tool versions to prune".to_string()]
    });
    if let Some(reason) = combined_defer {
        tr = tr.with_defer_reason(reason);
    }
    tr
}
