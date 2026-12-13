use crate::ctx::RunContext;
use crate::tasks::code::git_ssh::{
    RepoTransportPolicy, classify_repo_transport, run_git_isolated, verify_git_toplevel,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Mandatory minimum recursive descendant age (days) required before removing ANY linked Git
/// worktree in BOTH Safe (`/var/tmp`) and Deep (`Workspace` / build) cleanup (R12-05).
pub const WORKTREE_MIN_AGE_DAYS: f64 = 7.0;

/// Centralized unattended Git trust gate shared by both update and cleanup modules (R2-05).
/// Fails closed on ANY unapproved local executable/include configuration OR config query error.
pub fn ensure_repo_trusted_for_cleanup(
    ctx: &RunContext,
    repo: &Path,
    approved: &HashMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    match classify_repo_transport(ctx, repo, approved) {
        RepoTransportPolicy::Standard | RepoTransportPolicy::ApprovedIdentity { .. } => Ok(()),
        RepoTransportPolicy::UntrustedCustomTransport { reason } => Err(reason),
    }
}

pub fn resolve_worktree_gitdir(wt_dir: &Path) -> Option<PathBuf> {
    let gitf = wt_dir.join(".git");
    let meta = fs::symlink_metadata(&gitf).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let txt = fs::read_to_string(&gitf).ok()?;
    let raw = txt
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?
        .trim();
    let p = Path::new(raw);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        fs::canonicalize(wt_dir.join(p))
            .ok()
            .or_else(|| Some(wt_dir.join(p)))
    }
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub locked: bool,
    pub head: Option<String>,
}

pub fn parse_worktree_list(
    ctx: &RunContext,
    repo: &Path,
    approved: &HashMap<PathBuf, PathBuf>,
) -> Vec<WorktreeEntry> {
    if ensure_repo_trusted_for_cleanup(ctx, repo, approved).is_err() {
        return Vec::new();
    }
    let repo_s = repo.to_string_lossy().to_string();
    let p = run_git_isolated(ctx, &repo_s, &["worktree", "list", "--porcelain"], 30.0);
    if p.code != 0 {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_locked = false;
    let mut cur_head: Option<String> = None;
    for line in p.stdout.lines() {
        if line.trim().is_empty() {
            if let Some(path) = cur_path.take() {
                entries.push(WorktreeEntry {
                    path,
                    locked: cur_locked,
                    head: cur_head.take(),
                });
            }
            cur_locked = false;
            cur_head = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(rest.trim()));
        } else if line == "locked" || line.starts_with("locked ") {
            cur_locked = true;
        } else if let Some(rest) = line.strip_prefix("HEAD ") {
            let sha = rest.trim();
            if sha.len() == 40 {
                cur_head = Some(sha.to_string());
            }
        }
    }
    if let Some(path) = cur_path {
        entries.push(WorktreeEntry {
            path,
            locked: cur_locked,
            head: cur_head,
        });
    }
    entries
}

pub fn existing_merge_refs(repo: &Path) -> Vec<&'static str> {
    let git = repo.join(".git");
    let packed = fs::read_to_string(git.join("packed-refs")).unwrap_or_default();
    let has_ref = |full: &str| git.join(full).is_file() || packed.contains(full);
    let mut refs = Vec::new();
    if has_ref("refs/remotes/origin/dev") {
        refs.push("origin/dev");
    }
    if has_ref("refs/remotes/origin/main") {
        refs.push("origin/main");
    }
    if has_ref("refs/heads/dev") {
        refs.push("dev");
    }
    if has_ref("refs/heads/main") {
        refs.push("main");
    }
    if refs.is_empty() {
        vec!["origin/dev", "origin/main", "dev", "main"]
    } else {
        refs
    }
}

/// Compute reachable ancestor commit set of `merge_refs` in ONE isolated `git rev-list` call.
pub fn compute_ancestor_set(
    ctx: &RunContext,
    repo: &Path,
    merge_refs: &[&str],
) -> Option<HashSet<String>> {
    let repo_s = repo.to_string_lossy().to_string();
    let mut args = vec!["rev-list"];
    args.extend_from_slice(merge_refs);
    let out = run_git_isolated(ctx, &repo_s, &args, 20.0);
    if out.code != 0 {
        return None;
    }
    Some(
        out.stdout
            .lines()
            .map(str::trim)
            .filter(|s| s.len() == 40)
            .map(String::from)
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn check_worktree_5_gates(
    ctx: &RunContext,
    wt_path: &Path,
    main_repo: &Path,
    allowed_roots: &[PathBuf],
    locked_paths: &HashSet<PathBuf>,
    known_head: Option<&str>,
    merge_refs: &[&str],
    ancestor_set: Option<&HashSet<String>>,
    approved: &HashMap<PathBuf, PathBuf>,
    min_age_days: f64,
) -> (&'static str, String) {
    let real = match ctx.cleaner.assert_safe(wt_path, allowed_roots, false, true) {
        Ok((r, _)) => r,
        Err(e) => return ("protected", e.message),
    };
    if locked_paths.contains(&real) {
        return ("locked", "worktree is locked".to_string());
    }
    // R10-04 / R11-05 / R12-05: Recursively inspect ALL descendants via FD-relative openat2 —
    // depth-0 `.git` MUST be a regular `gitdir:` file, ANY nested `.git` at depth >= 1 (even
    // ignored under `build/` or `vendor/`) fails closed, AND mandatory `min_age_days` is enforced
    // across ALL files (including `.gitignore`'d files!) in BOTH initial discovery AND live recheck!
    if let Err(e) = ctx
        .cleaner
        .verify_worktree_no_nested_git(&real, allowed_roots, min_age_days)
    {
        if e.message.contains("nested .git") {
            return ("nested_git", e.message);
        }
        if e.message.contains("recent descendant") {
            return ("recent", e.message);
        }
        return ("protected", e.message);
    }
    // R2-05: Enforce centralized unattended Git trust on BOTH main repo and worktree before any status/remove!
    if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, main_repo, approved) {
        return ("untrusted", reason);
    }
    if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, &real, approved) {
        return ("untrusted", reason);
    }
    if let Err(reason) = verify_git_toplevel(ctx, main_repo) {
        return ("untrusted", reason);
    }
    if let Err(reason) = verify_git_toplevel(ctx, &real) {
        return ("untrusted", reason);
    }

    let real_s = real.to_string_lossy().to_string();
    let st = run_git_isolated(
        ctx,
        &real_s,
        &["status", "--porcelain", "--untracked-files=normal"],
        20.0,
    );
    if st.code != 0 {
        return ("error", format!("git status failed (rc={})", st.code));
    }
    if !st.stdout.trim().is_empty() {
        let cnt = st.stdout.lines().filter(|l| !l.trim().is_empty()).count();
        return ("dirty", format!("dirty ({cnt} uncommitted file(s))"));
    }
    let wt_sha = if let Some(h) = known_head {
        h.to_string()
    } else {
        let head = run_git_isolated(ctx, &real_s, &["rev-parse", "HEAD"], 10.0);
        let s = head.stdout.trim().to_string();
        if head.code != 0 || s.is_empty() {
            return ("error", "cannot resolve worktree HEAD".to_string());
        }
        s
    };
    let merged = if let Some(anc) = ancestor_set {
        anc.contains(&wt_sha)
    } else {
        let main_s = main_repo.to_string_lossy().to_string();
        merge_refs.iter().any(|r| {
            run_git_isolated(
                ctx,
                &main_s,
                &["merge-base", "--is-ancestor", &wt_sha, r],
                15.0,
            )
            .code
                == 0
        })
    };
    let short: String = wt_sha.chars().take(10).collect();
    if !merged {
        return ("unmerged", format!("unmerged HEAD {short}"));
    }
    ("ok", format!("clean & merged ({short})"))
}
