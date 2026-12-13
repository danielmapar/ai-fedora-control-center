use crate::ctx::RunContext;
use crate::paths::{HostPaths, SSH_BIN};
use crate::sys::{CmdOutput, current_uid, ensure_private_dir, hex_lower};
use regex::Regex;
use sha2::Digest as _;
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Safe Git CLI overrides applied to ALL unattended repository commands so repo-local
/// executable helpers, tag-pruning, and unapproved transport protocols can never execute during automated checks or pulls (R2-05/R4-01/R6-01/R7-02).
pub(crate) const GIT_ISOLATION_ARGS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.askPass=",
    "-c",
    "core.gitProxy=",
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=/usr/bin/true",
    "-c",
    "core.alternateRefsCommand=",
    "-c",
    "credential.helper=",
    "-c",
    "diff.external=",
    "-c",
    "fetch.pruneTags=false",
    "-c",
    "gpg.program=/usr/bin/false",
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "protocol.ssh.allow=always",
];

/// Build a dedicated sanitized Git execution environment (R7-02):
/// strips ALL inherited `GIT_*` env vars (including `GIT_ALLOW_PROTOCOL`, `GIT_DIR`, `GIT_WORK_TREE`,
/// `GIT_SSH_COMMAND`, `GIT_CONFIG_PARAMETERS`, `GIT_EXTERNAL_DIFF`, etc.) and explicitly sets
/// `GIT_ALLOW_PROTOCOL=https:ssh` (plus `:file` ONLY under `#[cfg(test)]` opt-in).
pub(crate) fn sanitized_git_env(
    ctx: &RunContext,
    isolate_host_config: bool,
) -> HashMap<String, String> {
    let mut env = ctx.env.clone();
    env.retain(|k, _| !k.starts_with("GIT_"));
    env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    env.insert("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string());
    let allow_proto = if ctx.allow_local_git_remotes() {
        "https:ssh:file"
    } else {
        "https:ssh"
    };
    env.insert("GIT_ALLOW_PROTOCOL".to_string(), allow_proto.to_string());
    if isolate_host_config {
        env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
        env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    }
    env
}

/// Execute a local read-only or status Git command in `repo_s` isolated from executable repo config.
pub(crate) fn run_git_isolated(
    ctx: &RunContext,
    repo_s: &str,
    args: &[&str],
    timeout: f64,
) -> CmdOutput {
    let git_bin = ctx.git_bin();
    let mut argv = Vec::with_capacity(7 + GIT_ISOLATION_ARGS.len() + args.len());
    argv.push(git_bin);
    argv.push("-C");
    argv.push(repo_s);
    argv.extend_from_slice(GIT_ISOLATION_ARGS);
    if ctx.allow_local_git_remotes() {
        argv.push("-c");
        argv.push("protocol.file.allow=always");
    }
    argv.push("-c");
    argv.push("core.sshCommand=/usr/bin/false");
    argv.extend_from_slice(args);
    let env = sanitized_git_env(ctx, false);
    ctx.run_with_env(&argv, &env, None, timeout)
}

/// Verify that `git rev-parse --show-toplevel` for `repo` canonicalizes strictly to `repo` itself,
/// rejecting any `core.worktree` / `GIT_WORK_TREE` working-tree redirection (R6-01).
pub(crate) fn verify_git_toplevel(ctx: &RunContext, repo: &Path) -> Result<PathBuf, String> {
    let expected = fs::canonicalize(repo).map_err(|e| {
        format!(
            "cannot canonicalize expected repo path {}: {e}",
            repo.display()
        )
    })?;
    let repo_s = repo.to_string_lossy().to_string();
    let out = run_git_isolated(ctx, &repo_s, &["rev-parse", "--show-toplevel"], 10.0);
    if out.code != 0 || out.truncated {
        return Err(format!(
            "git rev-parse --show-toplevel failed (rc={}, truncated={}); failing closed",
            out.code, out.truncated
        ));
    }
    let raw_top = out.stdout.trim();
    if raw_top.is_empty() {
        return Err(
            "git rev-parse --show-toplevel returned empty path; failing closed".to_string(),
        );
    }
    let actual = fs::canonicalize(raw_top).map_err(|e| {
        format!("cannot canonicalize reported git toplevel {raw_top}: {e}; failing closed")
    })?;
    if actual != expected {
        return Err(format!(
            "git working tree redirection detected: expected {}, got {}; failing closed",
            expected.display(),
            actual.display()
        ));
    }
    Ok(actual)
}

/// Inspect repository + worktree Git configuration scopes isolated from system/global config files
/// so large or unrelated host `~/.gitconfig` files cannot bloat or mask repository/worktree entries (R4-01).
fn run_git_config_inspect(ctx: &RunContext, repo_s: &str) -> CmdOutput {
    let git_bin = ctx.git_bin();
    let mut argv = Vec::with_capacity(10 + GIT_ISOLATION_ARGS.len());
    argv.push(git_bin);
    argv.push("-C");
    argv.push(repo_s);
    argv.extend_from_slice(GIT_ISOLATION_ARGS);
    argv.push("-c");
    argv.push("core.sshCommand=/usr/bin/false");
    argv.extend_from_slice(&["config", "--list", "--show-scope", "--null", "--includes"]);
    let env = sanitized_git_env(ctx, true);
    ctx.run_with_env(&argv, &env, None, 10.0)
}

/// Create or verify a private `0o700` SSH ControlPath directory outside `/tmp`:
/// prefers `$XDG_RUNTIME_DIR/ai-control-ssh`, falling back to `~/.cache/ai-control/ssh`.
pub fn ensure_private_ssh_control_dir(hp: &HostPaths) -> io::Result<PathBuf> {
    let uid = current_uid();
    if let Ok(xdg_rt) = env::var("XDG_RUNTIME_DIR")
        && !xdg_rt.is_empty()
    {
        let rt = PathBuf::from(&xdg_rt);
        if rt.is_absolute()
            && !rt.starts_with("/tmp")
            && let Ok(meta) = fs::symlink_metadata(&rt)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
            && meta.uid() == uid
        {
            let dir = rt.join("ai-control-ssh");
            if ensure_private_dir(&dir).is_ok() {
                return Ok(dir);
            }
        }
    }
    let fallback = hp.cache.join("ai-control").join("ssh");
    ensure_private_dir(&fallback)?;
    Ok(fallback)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoTransportPolicy {
    /// Ordinary repository with no repo-local executable config overrides.
    Standard,
    /// Explicitly approved SSH identity key profile from user's `0o600` trust file.
    ApprovedIdentity { identity_file: PathBuf },
    /// Repository defines unapproved executable/dangerous local config OR config inspection failed.
    UntrustedCustomTransport { reason: String },
}

pub(crate) fn load_approved_transport_profiles(hp: &HostPaths) -> HashMap<PathBuf, PathBuf> {
    let mut out = HashMap::new();
    let cfg_path = hp
        .home
        .join(".config")
        .join("ai-control")
        .join("trusted-git-transports.json");
    let Ok(meta) = fs::symlink_metadata(&cfg_path) else {
        return out;
    };
    // Trust file must be a regular non-symlink file owned by current user and not group/world-writable.
    if !meta.is_file() || meta.uid() != current_uid() || (meta.mode() & 0o022 != 0) {
        return out;
    }
    let Ok(raw) = fs::read_to_string(&cfg_path) else {
        return out;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&raw) else {
        return out;
    };
    let ssh_dir = fs::canonicalize(hp.home.join(".ssh")).unwrap_or_else(|_| hp.home.join(".ssh"));
    for (repo_raw, val) in map {
        let Some(key_raw) = val.as_str() else {
            continue;
        };
        let repo_canon = fs::canonicalize(&repo_raw).unwrap_or_else(|_| PathBuf::from(&repo_raw));
        let key_path = PathBuf::from(key_raw);
        let Ok(key_canon) = fs::canonicalize(&key_path) else {
            continue;
        };
        // Only approve real identity key files strictly inside `~/.ssh`
        if key_canon.starts_with(&ssh_dir) && key_canon.is_file() {
            out.insert(repo_canon, key_canon);
        }
    }
    out
}

fn split_subsection_with_name<'a>(key_low: &'a str, section: &str) -> Option<(&'a str, &'a str)> {
    let rest = key_low.strip_prefix(section)?.strip_prefix('.')?;
    let (sub, leaf) = rest.rsplit_once('.')?;
    if sub.is_empty() || leaf.is_empty() {
        return None;
    }
    Some((sub, leaf))
}

fn split_subsection_key<'a>(key_low: &'a str, section: &str) -> Option<&'a str> {
    split_subsection_with_name(key_low, section).map(|(_, leaf)| leaf)
}

/// Strictly validate `remote.<name>.fetch` refspecs (R7-02):
/// ONLY permits standard remote-tracking branch mappings (`[+]refs/heads/...:refs/remotes/<name>/...`)
/// and NEVER permits touching `refs/tags/*`, local `refs/heads/*`, or negative/delete refspecs.
pub fn is_safe_git_fetch_refspec(remote_name: &str, val_trim: &str) -> bool {
    if remote_name.is_empty()
        || val_trim.is_empty()
        || val_trim.starts_with('^')
        || val_trim.contains("..")
        || val_trim
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let body = val_trim.strip_prefix('+').unwrap_or(val_trim);
    let Some((src, dst)) = body.split_once(':') else {
        return false;
    };
    if !src.starts_with("refs/heads/") || src.len() <= "refs/heads/".len() {
        return false;
    }
    let dst_prefix = format!("refs/remotes/{remote_name}/");
    let dst_low = dst.to_ascii_lowercase();
    dst_low.starts_with(&dst_prefix) && dst_low.len() > dst_prefix.len()
}

fn is_valid_git_host(host: &str, require_dot: bool) -> bool {
    if host.is_empty() || host.starts_with('-') || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.starts_with('[') && host.ends_with(']') {
        let inner = &host[1..host.len() - 1];
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
    }
    if require_dot && !host.contains('.') {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn is_valid_git_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// Strictly validate Git remote URLs (R6-01).
/// Production (`allow_local_file_for_tests == false`) permits ONLY:
/// - `https://[user@]<host>[:port]/<path>`
/// - `ssh://[user@]<host>[:port]/<path>`
/// - SCP-style `[user@]<host>:<path>` (strict DNS/SSH host; rejects `::` remote-helper syntax and bare scheme names)
///
/// Arbitrary transport schemes (`hg://`, `s3://`, `custom://`, `git://`, `http://`, `fd::`, `ext::`,
/// and `file://`/local paths in production) are ALL rejected fail-closed!
pub fn is_safe_git_remote_url(val_trim: &str, allow_local_file_for_tests: bool) -> bool {
    if val_trim.is_empty()
        || val_trim.starts_with('-')
        || val_trim
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    // Reject Git remote-helper `helper::...` syntax (e.g. `ext::sh -c ...`, `fd::3`, `hg::...`)
    if val_trim
        .split(['/', '@'])
        .next()
        .is_some_and(|prefix| prefix.contains("::"))
    {
        return false;
    }

    if let Some((scheme, rest)) = val_trim.split_once("://") {
        let scheme_low = scheme.to_ascii_lowercase();
        return match scheme_low.as_str() {
            "https" | "ssh" => {
                let Some((authority, path)) = rest.split_once('/') else {
                    return false;
                };
                if authority.is_empty() || path.is_empty() {
                    return false;
                }
                let host_port = match authority.split_once('@') {
                    Some((user, hp)) => {
                        if !is_valid_git_user(user) {
                            return false;
                        }
                        hp
                    }
                    None => authority,
                };
                let host = if host_port.starts_with('[') {
                    match host_port.find(']') {
                        Some(end) => {
                            let tail = &host_port[end + 1..];
                            if !tail.is_empty() {
                                let Some(port_s) = tail.strip_prefix(':') else {
                                    return false;
                                };
                                if port_s.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                                    return false;
                                }
                            }
                            &host_port[..=end]
                        }
                        None => return false,
                    }
                } else if let Some((h, port_s)) = host_port.rsplit_once(':') {
                    if port_s.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                        return false;
                    }
                    h
                } else {
                    host_port
                };
                is_valid_git_host(host, false)
            }
            "file" if allow_local_file_for_tests => rest.starts_with('/'),
            _ => false,
        };
    }

    if allow_local_file_for_tests && val_trim.starts_with('/') {
        return true;
    }

    // SCP-style `[user@]<host>:<path>` (strictly no `/` before `:`, no `::`, non-empty path)
    if let Some((lhs, path)) = val_trim.split_once(':') {
        if lhs.is_empty()
            || lhs.contains('/')
            || path.is_empty()
            || path.starts_with(':')
            || path.starts_with("//")
        {
            return false;
        }
        return match lhs.split_once('@') {
            Some((user, host)) => is_valid_git_user(user) && is_valid_git_host(host, false),
            None => is_valid_git_host(lhs, true),
        };
    }

    false
}

/// Strict safe-key ALLOWLIST for repository-local and worktree Git configuration (R5-01/R6-01).
/// Every unapproved key — including `core.worktree` (working-tree redirection!), `hook.*`
/// (`hook.<name>.command`/`.event`), `http.proxy`, `remote.<name>.vcs`, `remote.<name>.proxy`,
/// `remote.<name>.uploadpack`, `filter.*`, `diff.*`, `merge.*.driver`, `credential.*`,
/// `include.*`, `includeIf.*`, `alias.*`, `protocol.*`, `gpg.*`, `ssh.*`, `uploadpack.*`,
/// `submodule.*.update`, and any future Git executable/transport key — is rejected fail-closed!
fn is_allowed_local_git_config_entry(
    key_low: &str,
    val_trim: &str,
    allow_local_file_for_tests: bool,
) -> bool {
    // Exact benign `core.*` metadata keys (explicitly excluding `core.worktree`, sshCommand,
    // fsmonitor!=false, hooksPath, gitProxy, askPass, editor, pager, alternateRefsCommand, etc.)
    if key_low == "core.fsmonitor" {
        return val_trim.eq_ignore_ascii_case("false");
    }
    if key_low == "core.repositoryformatversion" {
        return matches!(val_trim, "0" | "1");
    }
    if matches!(
        key_low,
        "core.filemode"
            | "core.bare"
            | "core.logallrefupdates"
            | "core.ignorecase"
            | "core.precomposeunicode"
            | "core.autocrlf"
            | "core.eol"
            | "core.safecrlf"
            | "core.quotepath"
            | "core.symlinks"
            | "core.sparsecheckout"
            | "core.sparsecheckoutcone"
            | "core.splitindex"
            | "core.untrackedcache"
            | "core.hidedotfiles"
            | "core.longpaths"
            | "core.trustctime"
            | "core.checkstat"
            | "core.protectntfs"
            | "core.protecthfs"
            | "core.compression"
            | "core.loosecompression"
            | "core.bigfilethreshold"
            | "core.preloadindex"
            | "core.fscache"
            | "core.commitgraph"
            | "core.multipackindex"
            | "user.name"
            | "user.email"
            | "user.signingkey"
            | "pull.rebase"
            | "pull.ff"
            | "pull.autostash"
            | "push.default"
            | "push.autosetupremote"
            | "push.followtags"
            | "fetch.prune"
            | "fetch.all"
            | "fetch.parallel"
            | "fetch.negotiationalgorithm"
            | "fetch.writecommitgraph"
            | "fetch.fsck.zeropaddedfilemode"
            | "fsck.zeropaddedfilemode"
            | "receive.fsck.zeropaddedfilemode"
            | "init.defaultbranch"
            | "extensions.objectformat"
            | "extensions.worktreeconfig"
            | "extensions.refstorage"
            | "merge.ff"
            | "merge.conflictstyle"
            | "merge.renamelimit"
            | "rebase.autostash"
            | "rebase.autosquash"
            | "rebase.updaterefs"
            | "rerere.enabled"
            | "rerere.autoupdate"
            | "gc.auto"
            | "gc.autopacklimit"
            | "gc.autodetach"
            | "gc.pruneexpire"
            | "pack.threads"
            | "pack.windowmemory"
            | "pack.deltacachesize"
            | "status.showuntrackedfiles"
            | "status.submodulesummary"
            | "tag.sort"
            | "tag.gpgsign"
            | "commit.gpgsign"
            | "checkout.defaultremote"
            | "oh-my-zsh.branch"
            | "oh-my-zsh.lastversion"
            | "oh-my-zsh.remote"
    ) {
        return true;
    }

    // Benign `remote.<name>.*` metadata (explicitly EXCLUDING `vcs`, `proxy`, `uploadpack`,
    // `receivepack`, `prunetags`, `mirror`, and non-standard fetch refspecs — R5-01/R6-01/R7-02)
    if let Some((remote_name, leaf)) = split_subsection_with_name(key_low, "remote") {
        return match leaf {
            "url" | "pushurl" => is_safe_git_remote_url(val_trim, allow_local_file_for_tests),
            "fetch" => is_safe_git_fetch_refspec(remote_name, val_trim),
            "tagopt" | "prune" | "skipfetchall" | "skipdefaultupdate" | "promisor"
            | "partialclonefilter" => true,
            _ => false,
        };
    }

    // Benign `branch.<name>.*` tracking metadata
    if let Some(leaf) = split_subsection_key(key_low, "branch") {
        return matches!(
            leaf,
            "remote"
                | "merge"
                | "rebase"
                | "pushremote"
                | "description"
                | "autosetupmerge"
                | "autosetuprebase"
                | "vscode-merge-base"
                | "gk-last-accessed"
                | "gk-last-modified"
        );
    }

    // Benign `submodule.<name>.*` metadata (explicitly EXCLUDING `update` which can execute `!cmd`)
    if let Some(leaf) = split_subsection_key(key_low, "submodule") {
        return match leaf {
            "url" => is_safe_git_remote_url(val_trim, allow_local_file_for_tests),
            "active" | "branch" | "ignore" | "shallow" | "fetchrecursesubmodules" => true,
            _ => false,
        };
    }

    // Benign display-only `advice.<name>` and `color.<slot>` / `color.<slot>.<attr>` keys
    if let Some(suffix) = key_low.strip_prefix("advice.") {
        return !suffix.is_empty()
            && !suffix.contains('.')
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    if let Some(suffix) = key_low.strip_prefix("color.") {
        return !suffix.is_empty()
            && suffix.split('.').count() <= 2
            && suffix.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            });
    }

    false
}

/// Inspect ALL applicable repository AND worktree Git configuration scopes (`--show-scope --includes`).
/// Enforces a STRICT safe-key allowlist and fails CLOSED on ANY query error, truncated capture
/// (`q.truncated`), malformed output, or unapproved key in `local` OR `worktree` scope (R2-05/R4-01/R5-01).
pub fn classify_repo_transport(
    ctx: &RunContext,
    repo: &Path,
    approved: &HashMap<PathBuf, PathBuf>,
) -> RepoTransportPolicy {
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let repo_s = repo.to_string_lossy().to_string();
    let q = run_git_config_inspect(ctx, &repo_s);
    if q.code != 0 {
        return RepoTransportPolicy::UntrustedCustomTransport {
            reason: format!(
                "git config inspection failed (rc={}); failing closed",
                q.code
            ),
        };
    }
    if q.truncated {
        return RepoTransportPolicy::UntrustedCustomTransport {
            reason: "git config inspection output was truncated; failing closed".to_string(),
        };
    }

    let mut detected = BTreeSet::new();
    let mut local_ssh_only = true;
    if !q.stdout.is_empty() {
        let Some(trimmed) = q.stdout.strip_suffix('\0') else {
            return RepoTransportPolicy::UntrustedCustomTransport {
                reason: "malformed git config output (missing NUL terminator); failing closed"
                    .to_string(),
            };
        };
        let fields: Vec<&str> = trimmed.split('\0').collect();
        if !fields.len().is_multiple_of(2) {
            return RepoTransportPolicy::UntrustedCustomTransport {
                reason: "malformed git config output (unpaired scope/entry); failing closed"
                    .to_string(),
            };
        }
        for &[scope_raw, entry] in fields.as_chunks::<2>().0 {
            let scope = scope_raw.trim().to_ascii_lowercase();
            // Ignore ONLY host-level `system`/`global` and our own CLI `-c` (`command`) overrides;
            // inspect `local`, `worktree`, AND any unexpected/submodule/file scope fail-closed!
            if matches!(scope.as_str(), "system" | "global" | "command") {
                continue;
            }
            if entry.is_empty() {
                continue;
            }
            // In `git config --list --null`, a valueless entry means implicit boolean `true`.
            let (key_raw, val_raw) = match entry.split_once('\n') {
                Some((k, v)) => (k, v),
                None => (entry, "true"),
            };
            let key_low = key_raw.trim().to_ascii_lowercase();
            let val_trim = val_raw.trim();
            if !is_allowed_local_git_config_entry(&key_low, val_trim, ctx.allow_local_git_remotes())
            {
                if !(scope == "local" && key_low == "core.sshcommand") {
                    local_ssh_only = false;
                }
                if scope == "local" {
                    detected.insert(key_low);
                } else {
                    detected.insert(format!("{scope}:{key_low}"));
                }
            }
        }
    }

    if detected.is_empty() {
        if let Err(reason) = verify_git_toplevel(ctx, repo) {
            return RepoTransportPolicy::UntrustedCustomTransport { reason };
        }
        return RepoTransportPolicy::Standard;
    }
    if local_ssh_only
        && detected.len() == 1
        && detected.contains("core.sshcommand")
        && let Some(id_file) = approved.get(&repo_canon)
    {
        if let Err(reason) = verify_git_toplevel(ctx, repo) {
            return RepoTransportPolicy::UntrustedCustomTransport { reason };
        }
        return RepoTransportPolicy::ApprovedIdentity {
            identity_file: id_file.clone(),
        };
    }
    let list: Vec<String> = detected.into_iter().collect();
    RepoTransportPolicy::UntrustedCustomTransport {
        reason: format!(
            "untrusted local/worktree git config ({}); remote unchecked",
            list.join(", ")
        ),
    }
}

pub(crate) fn read_git_branch_fast(repo: &Path) -> Option<String> {
    let head = fs::read_to_string(repo.join(".git").join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(|s| s.to_string())
}

pub(crate) fn read_git_head_sha_fast(repo: &Path, branch: &str) -> Option<String> {
    let git_dir = repo.join(".git");
    let ref_path = format!("refs/heads/{branch}");
    if let Ok(raw) = fs::read_to_string(git_dir.join(&ref_path)) {
        let s = raw.trim();
        if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(s.to_string());
        }
    }
    if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
        for line in packed.lines() {
            if line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((sha, rname)) = line.split_once(' ')
                && rname.trim() == ref_path
                && sha.len() == 40
            {
                return Some(sha.to_string());
            }
        }
    }
    None
}

pub(crate) fn read_origin_default_branch_fast(repo: &Path) -> Option<String> {
    let raw = fs::read_to_string(
        repo.join(".git")
            .join("refs")
            .join("remotes")
            .join("origin")
            .join("HEAD"),
    )
    .ok()?;
    raw.trim()
        .strip_prefix("ref: refs/remotes/origin/")
        .map(|s| s.to_string())
}

#[derive(Debug, Clone)]
pub(crate) struct GraphQlRemoteInfo {
    pub default_branch: String,
    pub branch_sha: String,
}

fn parse_github_owner_repo(repo: &Path) -> Option<(String, String)> {
    static ORIGIN_URL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?s)\[remote "origin"\][^\[]*?url\s*=\s*(\S+)"#).unwrap());
    static GH_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"github\.com[:/]([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?$").unwrap()
    });
    let cfg = fs::read_to_string(repo.join(".git").join("config")).ok()?;
    let url = ORIGIN_URL_RE.captures(&cfg)?.get(1)?.as_str();
    let cap = GH_RE.captures(url)?;
    Some((cap[1].to_string(), cap[2].to_string()))
}

fn is_safe_graphql_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

pub(crate) fn batch_github_graphql_remotes(
    ctx: &RunContext,
    repos: &[PathBuf],
) -> HashMap<PathBuf, GraphQlRemoteInfo> {
    let mut out = HashMap::new();
    let Some(gh_bin) = ctx.which("gh") else {
        return out;
    };
    let gh_s = gh_bin.to_string_lossy().to_string();

    let mut targets: Vec<(String, PathBuf, String, String, String)> = Vec::new();
    for (idx, repo) in repos.iter().enumerate() {
        let Some((owner, name)) = parse_github_owner_repo(repo) else {
            continue;
        };
        let Some(branch) = read_git_branch_fast(repo) else {
            continue;
        };
        if !is_safe_graphql_ident(&owner)
            || !is_safe_graphql_ident(&name)
            || !is_safe_graphql_ident(&branch)
        {
            continue;
        }
        targets.push((format!("r{idx}"), repo.clone(), owner, name, branch));
    }
    if targets.is_empty() {
        return out;
    }

    let run_chunk =
        |chunk: &[(String, PathBuf, String, String, String)]| -> Vec<(PathBuf, GraphQlRemoteInfo)> {
            if chunk.is_empty() || ctx.is_cancelled() {
                return Vec::new();
            }
            let mut q = String::from("query { ");
            for (alias, _, owner, name, branch) in chunk {
                q.push_str(&format!(
                    "{alias}: repository(owner: \"{owner}\", name: \"{name}\") {{ defaultBranchRef {{ name target {{ oid }} }} ref(qualifiedName: \"refs/heads/{branch}\") {{ target {{ oid }} }} }} "
                ));
            }
            q.push('}');
            let arg = format!("query={q}");
            let res = ctx.run(&[&gh_s, "api", "graphql", "-f", &arg], 20.0);
            let stdout = res.stdout.trim();
            if stdout.is_empty() || !stdout.starts_with('{') {
                return Vec::new();
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout) else {
                return Vec::new();
            };
            let Some(data) = val.get("data").and_then(|v| v.as_object()) else {
                return Vec::new();
            };
            let mut found = Vec::new();
            for (alias, repo, _, _, _) in chunk {
                let Some(node) = data.get(alias).and_then(|v| v.as_object()) else {
                    continue;
                };
                let def_ref = node.get("defaultBranchRef").and_then(|v| v.as_object());
                let Some(def_branch) = def_ref
                    .and_then(|d| d.get("name"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
                else {
                    continue;
                };
                let branch_sha = node
                    .get("ref")
                    .and_then(|r| r.get("target"))
                    .and_then(|t| t.get("oid"))
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        def_ref
                            .and_then(|d| d.get("target"))
                            .and_then(|t| t.get("oid"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                if !branch_sha.is_empty() {
                    found.push((
                        repo.clone(),
                        GraphQlRemoteInfo {
                            default_branch: def_branch,
                            branch_sha,
                        },
                    ));
                }
            }
            found
        };

    let (a, b) = if targets.len() > 35 {
        let mid = targets.len() / 2;
        ctx.io_join(|| run_chunk(&targets[..mid]), || run_chunk(&targets[mid..]))
    } else {
        (run_chunk(&targets), Vec::new())
    };
    for (p, info) in a.into_iter().chain(b) {
        out.insert(p, info);
    }
    out
}

fn build_safe_ssh_command(control_dir: &Path, identity_file: Option<&Path>) -> String {
    let mut cmd = format!("{SSH_BIN} -o BatchMode=yes -o ConnectTimeout=6");
    let sock_name = if let Some(id) = identity_file {
        let id_str = id.to_string_lossy();
        let digest = sha2::Sha256::digest(id_str.as_bytes());
        let tag = &hex_lower(&digest)[..12];
        let quoted = id_str.replace('\'', "'\\''");
        cmd.push_str(&format!(" -i '{quoted}' -o IdentitiesOnly=yes"));
        format!("cm-{tag}-%C")
    } else {
        "cm-%C".to_string()
    };
    let cpath = control_dir.join(sock_name);
    let cp_quoted = cpath.to_string_lossy().replace('\'', "'\\''");
    cmd.push_str(&format!(
        " -o ControlMaster=auto -o ControlPersist=30 -o ControlPath='{cp_quoted}'"
    ));
    cmd
}

pub(crate) fn run_git_remote(
    ctx: &RunContext,
    repo_s: &str,
    control_dir: &Path,
    identity_file: Option<&Path>,
    args: &[&str],
    timeout: f64,
) -> CmdOutput {
    let git_bin = ctx.git_bin();
    let ssh_cmd = build_safe_ssh_command(control_dir, identity_file);
    let cfg_arg = format!("core.sshCommand={ssh_cmd}");
    let mut argv = Vec::with_capacity(9 + GIT_ISOLATION_ARGS.len() + args.len());
    argv.push(git_bin);
    argv.push("-C");
    argv.push(repo_s);
    argv.extend_from_slice(GIT_ISOLATION_ARGS);
    if ctx.allow_local_git_remotes() {
        argv.push("-c");
        argv.push("protocol.file.allow=always");
    }
    argv.push("-c");
    argv.push("remote.origin.uploadpack=git-upload-pack");
    argv.push("-c");
    argv.push(&cfg_arg);
    argv.extend_from_slice(args);
    let env = sanitized_git_env(ctx, false);
    ctx.run_with_env(&argv, &env, None, timeout)
}

pub(crate) fn repo_label(hp: &HostPaths, repo: &Path) -> String {
    let comm_dir = hp.sigtunnel.join("community-repositories");
    if repo == hp.oh_my_zsh {
        "~/.oh-my-zsh".to_string()
    } else if repo.parent() == Some(comm_dir.as_path()) {
        format!(
            "community/{}",
            repo.file_name().and_then(|n| n.to_str()).unwrap_or("?")
        )
    } else {
        repo.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string()
    }
}
