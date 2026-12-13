use crate::cleaner::{CleanerErrorKind, apparent_size_bytes, newest_mtime_age_days_strict};
use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult, VAR_TMP_SAFE_PREFIXES, fmt_bytes};
use crate::paths::discover_uv_bin_in_env;
use crate::sys::{current_uid, run_bounded_pool};
use crate::tasks::cleanup::worktrees::{
    WORKTREE_MIN_AGE_DAYS, check_worktree_5_gates, ensure_repo_trusted_for_cleanup,
    existing_merge_refs, parse_worktree_list, resolve_worktree_gitdir,
};
use crate::tasks::code::git_ssh::{load_approved_transport_profiles, run_git_isolated};
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Check whether `p` is a real non-symlink directory, strictly distinguishing `ErrorKind::NotFound`
/// (absent) from permission/I/O errors so unreadable browser/app cache roots are NEVER silently
/// ignored or reported as `UpToDate` / `estimate_complete = true` (R16-11).
fn stat_real_dir_strict(p: &Path, label: &str, scan_issues: &mut Vec<String>) -> bool {
    match fs::symlink_metadata(p) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            scan_issues.push(format!("cannot stat {label} ({}): {e}", p.display()));
            false
        }
    }
}

/// Read immediate directory entries strictly distinguishing `ErrorKind::NotFound` (absent) from
/// permission/I/O errors so unreadable cache/Trash directories are NEVER coerced to `0 B` (R15-12).
fn collect_dir_entries_strict(
    dir: &Path,
    label: &str,
    scan_issues: &mut Vec<String>,
) -> Vec<PathBuf> {
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => return Vec::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            scan_issues.push(format!("cannot stat {label} ({}): {e}", dir.display()));
            return Vec::new();
        }
    }
    match fs::read_dir(dir) {
        Ok(rd) => {
            let mut out = Vec::new();
            for entry_res in rd {
                match entry_res {
                    Ok(e) => out.push(e.path()),
                    Err(e) => {
                        scan_issues.push(format!(
                            "cannot read entry in {label} ({}): {e}",
                            dir.display()
                        ));
                    }
                }
            }
            out
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            scan_issues.push(format!("cannot read {label} ({}): {e}", dir.display()));
            Vec::new()
        }
    }
}

/// Parse an anchored `removed <N>` summary count (e.g. `Removed 42 files (12.3 MiB)` or
/// `Removed 1 directory`), returning `true` ONLY when `<N>` parses as a strictly positive integer
/// (`N >= 1`) so `Removed 0` and `Removed 0 files` never trigger a redundant `sync()` (R21-03).
fn line_reports_positive_removal(lower_line: &str) -> bool {
    let Some(rest) = lower_line.strip_prefix("removed ") else {
        return false;
    };
    rest.split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<u64>().ok())
        .is_some_and(|n| n > 0)
}

/// Determine whether `uv cache prune` actually removed cache entries rather than exiting 0 as a
/// no-op (R19-12 / R20-08 / R21-03).
/// Ignores purely informational lines (`Pruning cache at: ...`, `warning: ...`, `note: ...`) FIRST
/// so path names or warnings like `/tmp/already clean/uv` or `warning: already clean` can NEVER
/// override an affirmative removal line (`Removed 1 file (12.3 MiB)`), and requires a strictly
/// positive numeric removal count (`> 0`).
pub(crate) fn uv_cache_prune_did_mutate(stdout: &str, stderr: &str) -> bool {
    let substantive: Vec<String> = stdout
        .lines()
        .chain(stderr.lines())
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("pruning cache at:")
                && !l.starts_with("warning:")
                && !l.starts_with("note:")
        })
        .collect();
    if substantive.is_empty() {
        return false;
    }
    if substantive.iter().any(|l| {
        l.contains("no unused entries")
            || l.contains("no cache found")
            || l.contains("nothing to prune")
            || l.contains("already clean")
    }) {
        return false;
    }
    substantive.iter().any(|l| line_reports_positive_removal(l))
}

/// Determine whether `git worktree prune --verbose` actually pruned stale metadata rather than
/// exiting 0 as a no-op (R19-12). On Git, `--verbose` prints `"Removing worktrees/..."` to stderr
/// (or stdout) ONLY when an entry is pruned; a no-op emits empty stdout and stderr.
pub(crate) fn git_worktree_prune_did_mutate(stdout: &str, stderr: &str) -> bool {
    !stdout.trim().is_empty() || !stderr.trim().is_empty()
}

pub fn task_cleanup_safe_caches_and_tmp(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut scan_issues = Vec::new();
    let mut reclaimed = 0u64;
    let mut did_prune_work = false;
    let uid = current_uid();
    let approved = load_approved_transport_profiles(&ctx.hp);

    // 1. Trash (trusted base root = ctx.hp.trash; symlinks unlinked safely without touching targets!)
    let mut trash_items: Vec<PathBuf> = Vec::new();
    for sub in ["files", "info"] {
        let tdir = ctx.hp.trash.join(sub);
        trash_items.extend(collect_dir_entries_strict(
            &tdir,
            &format!("Trash/{sub}"),
            &mut scan_issues,
        ));
    }
    let trusted_trash = std::slice::from_ref(&ctx.hp.trash);
    let trash_sz: u64 = if ctx.dry_run {
        let outcomes: Vec<(u64, Option<String>)> = trash_items
            .par_iter()
            .map(|child| {
                match ctx
                    .cleaner
                    .safe_delete(child, trusted_trash, true, false, false)
                {
                    Ok((true, sz, _)) => (sz, None),
                    Ok((false, _, _)) => (0, None),
                    Err(e) if e.is_actionable() => {
                        (0, Some(format!("Trash {}: {}", child.display(), e.message)))
                    }
                    Err(_) => (0, None),
                }
            })
            .collect();
        let mut s = 0u64;
        for (sz, issue) in outcomes {
            s = s.saturating_add(sz);
            if let Some(m) = issue {
                scan_issues.push(m);
            }
        }
        s
    } else {
        let mut s = 0u64;
        for child in trash_items {
            if ctx.is_cancelled() {
                errors.push("clean-safe-caches cancelled".to_string());
                break;
            }
            match ctx
                .cleaner
                .safe_delete(&child, trusted_trash, true, false, false)
            {
                Ok((true, sz, _)) => {
                    s = s.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    errors.push(format!("Trash {}: {}", child.display(), e.message));
                }
                Err(_) => {}
            }
        }
        s
    };
    if trash_sz > 0 {
        reclaimed = reclaimed.saturating_add(trash_sz);
        notes.push(format!("Trash emptied: {}", fmt_bytes(trash_sz)));
    }

    // 2. Owned /var/tmp ephemeral dirs > 7d (trusted base root = ctx.hp.var_tmp)
    let var_tmp = ctx.hp.var_tmp.clone();
    let mut entries = collect_dir_entries_strict(&var_tmp, "/var/tmp", &mut scan_issues);
    if !entries.is_empty() {
        let mut vt_sz = 0u64;
        entries.sort();
        for child in entries {
            if ctx.is_cancelled() {
                if !ctx.dry_run {
                    errors.push("clean-safe-caches cancelled".to_string());
                }
                break;
            }
            let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let st = match fs::symlink_metadata(&child) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    scan_issues.push(format!(
                        "cannot stat /var/tmp entry {}: {e}",
                        child.display()
                    ));
                    continue;
                }
            };
            if st.file_type().is_symlink()
                || !VAR_TMP_SAFE_PREFIXES.iter().any(|p| name.starts_with(p))
            {
                continue;
            }
            if st.uid() != uid {
                continue;
            }
            // FAIL-CLOSED: Any directory with top-level `.git` (regular file, dir, or symlink!)
            // MUST pass complete recursive age check AND full 5-gate worktree verification!
            let dot_git = child.join(".git");
            if st.is_dir() && fs::symlink_metadata(&dot_git).is_ok() {
                match newest_mtime_age_days_strict(&child) {
                    Ok(Some(age)) if age < 7.0 => continue,
                    Ok(None) => continue,
                    Ok(Some(_)) => {}
                    Err(reason) => {
                        scan_issues.push(format!("{}/{name}: {reason}", var_tmp.display()));
                        notes.push(format!(
                            "Kept {}/{name} (incomplete inspection — retained fail-closed)",
                            var_tmp.display()
                        ));
                        continue;
                    }
                }
                let dg_is_plain_file = fs::symlink_metadata(&dot_git)
                    .map(|m| m.is_file())
                    .unwrap_or(false);
                if !dg_is_plain_file {
                    notes.push(format!(
                        "Kept {}/{name} (unverified git repo/symlink metadata)",
                        var_tmp.display()
                    ));
                    continue;
                }
                let gd = resolve_worktree_gitdir(&child);
                let main_repo = gd.as_ref().and_then(|g| {
                    (g.parent()?.file_name()?.to_str() == Some("worktrees"))
                        .then(|| g.parent()?.parent()?.parent().map(Path::to_path_buf))
                        .flatten()
                });
                let Some(mr) = main_repo.filter(|m| m.join(".git").is_dir()) else {
                    notes.push(format!(
                        "Kept {}/{name} (unresolved worktree gitdir — refused blind delete)",
                        var_tmp.display()
                    ));
                    continue;
                };
                if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, &mr, &approved) {
                    notes.push(format!(
                        "Kept {}/{name} (untrusted main repo config: {reason})",
                        var_tmp.display()
                    ));
                    continue;
                }
                if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, &child, &approved) {
                    notes.push(format!(
                        "Kept {}/{name} (untrusted worktree config: {reason})",
                        var_tmp.display()
                    ));
                    continue;
                }
                let wts = parse_worktree_list(ctx, &mr, &approved);
                let locked: HashSet<PathBuf> = wts
                    .iter()
                    .filter(|w| w.locked && w.path.exists())
                    .filter_map(|w| fs::canonicalize(&w.path).ok())
                    .collect();
                let mrefs = existing_merge_refs(&mr);
                let (code, reason) = check_worktree_5_gates(
                    ctx,
                    &child,
                    &mr,
                    std::slice::from_ref(&var_tmp),
                    &locked,
                    None,
                    &mrefs,
                    None,
                    &approved,
                    WORKTREE_MIN_AGE_DAYS,
                );
                if code != "ok" {
                    notes.push(format!("Kept {}/{name} ({reason})", var_tmp.display()));
                    continue;
                }
                let sz = apparent_size_bytes(&child);
                if ctx.dry_run {
                    vt_sz = vt_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                } else {
                    let (re_code, re_reason) = check_worktree_5_gates(
                        ctx,
                        &child,
                        &mr,
                        std::slice::from_ref(&var_tmp),
                        &locked,
                        None,
                        &mrefs,
                        None,
                        &approved,
                        WORKTREE_MIN_AGE_DAYS,
                    );
                    if re_code != "ok" {
                        notes.push(format!(
                            "Kept {}/{name} (changed before removal: {re_reason})",
                            var_tmp.display()
                        ));
                        continue;
                    }
                    let mr_s = mr.to_string_lossy().to_string();
                    let ch_s = child.to_string_lossy().to_string();
                    let r_rm = run_git_isolated(ctx, &mr_s, &["worktree", "remove", &ch_s], 120.0);
                    if r_rm.code == 0 {
                        vt_sz = vt_sz.saturating_add(sz);
                        reclaimed = reclaimed.saturating_add(sz);
                    } else {
                        errors.push(format!(
                            "git worktree remove failed for {}/{name} (rc={}): {}",
                            var_tmp.display(),
                            r_rm.code,
                            snip(&r_rm.stderr, 120)
                        ));
                    }
                }
                continue;
            }
            // R9-04: Non-worktree `/var/tmp` candidates use complete descriptor-relative recursive
            // subtree inspection on the exact open FD: verifies ALL descendants are >= 7d old,
            // contains ZERO nested `.git` entries at any depth, and fails closed on errors/caps!
            match ctx.cleaner.safe_delete_aged_no_git(
                &child,
                std::slice::from_ref(&var_tmp),
                7.0,
                false,
            ) {
                Ok((true, sz, _)) => {
                    vt_sz = vt_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    if e.kind == CleanerErrorKind::PermissionOrIo
                        && (e.message.to_ascii_lowercase().contains("unreadable")
                            || e.message.contains("cannot stat")
                            || e.message.contains("cannot open"))
                    {
                        notes.push(format!(
                            "Kept {}/{name} (incomplete inspection — retained fail-closed: {})",
                            var_tmp.display(),
                            e.message
                        ));
                    }
                    if !ctx.dry_run {
                        errors.push(format!("{}/{name}: {}", var_tmp.display(), e.message));
                    } else {
                        scan_issues.push(format!("{}/{name}: {}", var_tmp.display(), e.message));
                    }
                }
                Err(e) if e.message.contains("nested .git") => {
                    notes.push(format!(
                        "Kept {}/{name} (contains nested .git repository)",
                        var_tmp.display()
                    ));
                }
                Err(e)
                    if e.message.to_ascii_lowercase().contains("unreadable")
                        || e.message.contains("safety cap")
                        || e.message.contains("cannot stat")
                        || e.message.contains("cannot open") =>
                {
                    notes.push(format!(
                        "Kept {}/{name} (incomplete inspection — retained fail-closed: {})",
                        var_tmp.display(),
                        e.message
                    ));
                }
                Err(_) => {}
            }
        }
        if vt_sz > 0 {
            notes.push(format!(
                "/var/tmp owned ephemeral (>7d): {}",
                fmt_bytes(vt_sz)
            ));
        }
    }

    // 3. Allowlisted lossless ~/.cache & Electron/browser/shader caches.
    // AC-SEC-1: ALWAYS pair every candidate with its independently trusted base root
    // (`hp.cache`, `~/.config`, `~/.codex`, `~/.npm`) — NEVER an unverified profile or leaf dir!
    let mut safe_cache_dirs: Vec<(PathBuf, PathBuf)> = vec![
        (ctx.hp.cache.join("thumbnails"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("pip"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("node-gyp"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("gnome-software"), ctx.hp.cache.clone()),
        (
            ctx.hp.cache.join("google-chrome-headless"),
            ctx.hp.cache.clone(),
        ),
        (ctx.hp.cache.join("flatpak"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("mesa_shader_cache"), ctx.hp.cache.clone()),
        (
            ctx.hp.cache.join("mesa_shader_cache_db"),
            ctx.hp.cache.clone(),
        ),
        (
            ctx.hp.cache.join("nvidia").join("GLCache"),
            ctx.hp.cache.clone(),
        ),
        (
            ctx.hp.home.join(".codex").join(".tmp"),
            ctx.hp.home.join(".codex"),
        ),
        (
            ctx.hp.home.join(".codex").join("cache"),
            ctx.hp.home.join(".codex"),
        ),
        (
            ctx.hp.home.join(".npm").join("_npx"),
            ctx.hp.home.join(".npm"),
        ),
    ];

    let cfg_root = ctx.hp.home.join(".config");
    for app_cfg in ["Claude", "Antigravity", "Code", "Signal", "Postman"] {
        let app_dir = cfg_root.join(app_cfg);
        if stat_real_dir_strict(&app_dir, app_cfg, &mut scan_issues) {
            for sub in [
                "Cache",
                "CachedData",
                "Code Cache",
                "GPUCache",
                "DawnGraphiteCache",
                "DawnWebGPUCache",
            ] {
                let cand = app_dir.join(sub);
                if stat_real_dir_strict(&cand, &format!("{app_cfg}/{sub}"), &mut scan_issues) {
                    safe_cache_dirs.push((cand, cfg_root.clone()));
                }
            }
        }
    }
    let cr_dir = ctx.hp.cache.join("codex-runtimes");
    for p in collect_dir_entries_strict(&cr_dir, "codex-runtimes", &mut scan_issues) {
        let fname = p
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        if fname.starts_with("codex-runtime-install-")
            && stat_real_dir_strict(&p, "codex-runtime", &mut scan_issues)
        {
            safe_cache_dirs.push((p, ctx.hp.cache.clone()));
        }
    }
    let gc_cache = ctx.hp.cache.join("google-chrome");
    for prof in collect_dir_entries_strict(&gc_cache, "google-chrome cache", &mut scan_issues) {
        let pn = prof
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if (pn == "Default" || pn.starts_with("Profile "))
            && stat_real_dir_strict(&prof, &format!("google-chrome/{pn}"), &mut scan_issues)
        {
            for sub in ["Cache", "Code Cache", "GPUCache"] {
                let cand = prof.join(sub);
                if stat_real_dir_strict(
                    &cand,
                    &format!("google-chrome/{pn}/{sub}"),
                    &mut scan_issues,
                ) {
                    safe_cache_dirs.push((cand, ctx.hp.cache.clone()));
                }
            }
        }
    }
    let moz_cache = ctx.hp.cache.join("mozilla").join("firefox");
    for prof in collect_dir_entries_strict(&moz_cache, "firefox cache", &mut scan_issues) {
        // Reject symlinked Firefox profile dir immediately AND enforce openat2 beneath hp.cache!
        if !stat_real_dir_strict(&prof, "firefox profile", &mut scan_issues) {
            continue;
        }
        let c2 = prof.join("cache2");
        if stat_real_dir_strict(&c2, "firefox cache2", &mut scan_issues) {
            safe_cache_dirs.push((c2, ctx.hp.cache.clone()));
        }
    }

    let mut cache_items: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (cdir, trusted_root) in safe_cache_dirs {
        for p in collect_dir_entries_strict(&cdir, "safe cache", &mut scan_issues) {
            cache_items.push((p, trusted_root.clone()));
        }
    }

    let cache_sz: u64 = if ctx.dry_run {
        let outcomes: Vec<(u64, Option<String>)> = cache_items
            .par_iter()
            .map(|(child, trusted_root)| {
                match ctx.cleaner.safe_delete(
                    child,
                    std::slice::from_ref(trusted_root),
                    false,
                    false,
                    false,
                ) {
                    Ok((true, sz, _)) => (sz, None),
                    Ok((false, _, _)) => (0, None),
                    Err(e) if e.is_actionable() => (
                        0,
                        Some(format!("Safe cache {}: {}", child.display(), e.message)),
                    ),
                    Err(_) => (0, None),
                }
            })
            .collect();
        let mut s = 0u64;
        for (sz, issue) in outcomes {
            s = s.saturating_add(sz);
            if let Some(m) = issue {
                scan_issues.push(m);
            }
        }
        s
    } else {
        let mut s = 0u64;
        for (child, trusted_root) in cache_items {
            if ctx.is_cancelled() {
                errors.push("clean-safe-caches cancelled".to_string());
                break;
            }
            match ctx.cleaner.safe_delete(
                &child,
                std::slice::from_ref(&trusted_root),
                false,
                false,
                false,
            ) {
                Ok((true, sz, _)) => {
                    s = s.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    errors.push(format!("Safe cache {}: {}", child.display(), e.message));
                }
                Err(_) => {}
            }
        }
        s
    };
    if cache_sz > 0 {
        reclaimed = reclaimed.saturating_add(cache_sz);
        notes.push(format!("Safe user caches: {}", fmt_bytes(cache_sz)));
    }

    if !ctx.dry_run && !ctx.is_cancelled() {
        if let Some(uv_bin) = discover_uv_bin_in_env(&ctx.hp, &ctx.env) {
            let uv_s = uv_bin.to_string_lossy().to_string();
            let r_uv = ctx.run(&[&uv_s, "cache", "prune"], 120.0);
            if r_uv.code == 0 {
                // R19-12: Only mark mutation when `uv cache prune` actually removed entries so
                // no-op prunes return `Status::UpToDate` and skip global `sync()`!
                if uv_cache_prune_did_mutate(&r_uv.stdout, &r_uv.stderr) {
                    did_prune_work = true;
                    notes.push("uv cache prune".to_string());
                }
            } else {
                errors.push(format!(
                    "uv cache prune failed (rc={}): {}",
                    r_uv.code,
                    snip(&r_uv.stderr, 120)
                ));
            }
        }
        enum WorktreePruneOutcome {
            PrunedMutated,
            CleanNoOp,
            SkippedUntrusted,
            Failed(String),
        }
        let repos = ctx.primary_git_repos();
        let prune_limit = ctx.args.workers.clamp(1, 8);
        let outcomes = run_bounded_pool(repos, prune_limit, Some(&ctx.cancel), |repo| {
            // R2-05: Enforce centralized unattended Git trust & isolation on worktree prune too.
            if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, repo, &approved) {
                ctx.add_notice(format!(
                    "Cleanup skipped worktree prune for {}: {reason}",
                    repo.display()
                ));
                return WorktreePruneOutcome::SkippedUntrusted;
            }
            let rs = repo.to_string_lossy().to_string();
            // R19-12: Pass `--verbose` so confirmed pruning is distinguished from a clean no-op!
            let r_git = run_git_isolated(ctx, &rs, &["worktree", "prune", "--verbose"], 30.0);
            if r_git.code == 0
                && !r_git.stderr.contains("error:")
                && !r_git.stderr.contains("fatal:")
            {
                if git_worktree_prune_did_mutate(&r_git.stdout, &r_git.stderr) {
                    WorktreePruneOutcome::PrunedMutated
                } else {
                    WorktreePruneOutcome::CleanNoOp
                }
            } else {
                WorktreePruneOutcome::Failed(format!(
                    "git worktree prune failed for {} (rc={}): {}",
                    repo.display(),
                    r_git.code,
                    snip(&r_git.stderr, 120)
                ))
            }
        });
        let mut pruned_mutated_count = 0usize;
        let mut checked_noop_count = 0usize;
        let mut skipped_untrusted = 0usize;
        for o in outcomes {
            match o {
                WorktreePruneOutcome::PrunedMutated => pruned_mutated_count += 1,
                WorktreePruneOutcome::CleanNoOp => checked_noop_count += 1,
                WorktreePruneOutcome::SkippedUntrusted => skipped_untrusted += 1,
                WorktreePruneOutcome::Failed(msg) => errors.push(msg),
            }
        }
        if pruned_mutated_count > 0 {
            did_prune_work = true;
        }
        if skipped_untrusted > 0 {
            notes.push(format!(
                "Ran lossless git worktree prune on {} primary repo(s) ({pruned_mutated_count} pruned, {skipped_untrusted} skipped: unapproved/unreadable local Git config)",
                pruned_mutated_count + checked_noop_count
            ));
        } else if pruned_mutated_count > 0 {
            notes.push(format!(
                "Ran lossless git worktree prune across primary repos ({pruned_mutated_count} repo(s) pruned)"
            ));
        }
    }

    if !ctx.dry_run {
        errors.append(&mut scan_issues);
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Trash, /var/tmp & safe user caches",
            Status::Failed,
        )
        .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
        .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
        .with_failed_count(errors.len())
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    // R14-11 / R15-12: Gate Status::Cleaned strictly on explicit successful work (reclaimed bytes
    // or confirmed prune commands), NEVER on retention-only `"Kept ..."` notes; in dry-run,
    // surface unreadable/I/O scan issues as `Status::Deferred` (0 B) or `defer_reason`!
    let has_work = reclaimed > 0 || (!ctx.dry_run && did_prune_work);
    let status = if !has_work && !scan_issues.is_empty() {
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
        "clean-safe-caches",
        "cleanup-safe",
        "Trash, /var/tmp & safe user caches",
        status,
    )
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["Safe caches already clean".to_string()]
    });
    if !scan_issues.is_empty() {
        tr = tr.with_defer_reason(format!("incomplete cache scan: {}", scan_issues.join("; ")));
    }
    tr
}
