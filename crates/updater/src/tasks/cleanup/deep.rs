use crate::cleaner::{apparent_size_bytes, newest_mtime_age_days_strict};
use crate::ctx::{RunContext, snip};
use crate::model::{DiskSnapshot, Status, TaskResult, fmt_bytes};
use crate::paths::{BTRFS_BIN, SUDO_BIN};
use crate::sys::{run_bounded_pool, snapshot_disk_with};
use crate::tasks::cleanup::builds::{
    clean_build_artifacts_and_dev_caches, is_real_dir, read_dir_paths_strict, stat_real_dir_strict,
};
use crate::tasks::cleanup::worktrees::{
    WORKTREE_MIN_AGE_DAYS, check_worktree_5_gates, compute_ancestor_set,
    ensure_repo_trusted_for_cleanup, existing_merge_refs, parse_worktree_list,
    resolve_worktree_gitdir,
};
use crate::tasks::code::git_ssh::{load_approved_transport_profiles, run_git_isolated};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BtrfsBalanceOutcome {
    NotNeeded,
    WouldRun,
    Succeeded,
    SkippedNoSudo,
    Failed,
}

/// Evaluate and (in live mode) execute filtered root Btrfs balance, explicitly distinguishing
/// success, no-sudo skip, and command failure so a failed balance NEVER masquerades as `Cleaned`
/// (R13-13).
pub(crate) fn run_btrfs_balance_step(
    ctx: &RunContext,
    snap: &DiskSnapshot,
    sudo_bin: &str,
    btrfs_bin: &str,
    notes: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> BtrfsBalanceOutcome {
    let (Some(alloc), Some(used), Some(total), Some(unalloc)) = (
        snap.btrfs_allocated_bytes,
        snap.btrfs_used_bytes,
        snap.btrfs_total_bytes,
        snap.btrfs_unallocated_bytes,
    ) else {
        return BtrfsBalanceOutcome::NotNeeded;
    };
    let gap = alloc.saturating_sub(used);
    let unalloc_ratio = unalloc as f64 / total.max(1) as f64;
    if unalloc_ratio >= 0.15 && gap <= 200 * GIB {
        return BtrfsBalanceOutcome::NotNeeded;
    }
    if ctx.dry_run {
        notes.push(format!(
            "[dry-run] Would run filtered Btrfs balance (-dusage=10 -dlimit=20; gap={})",
            fmt_bytes(gap)
        ));
        return BtrfsBalanceOutcome::WouldRun;
    }
    if !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo btrfs balance start -dusage=10 -dlimit=20 /");
        notes.push("Filtered Btrfs balance skipped (no sudo)".to_string());
        return BtrfsBalanceOutcome::SkippedNoSudo;
    }
    let bal = ctx.run(
        &[
            sudo_bin,
            btrfs_bin,
            "balance",
            "start",
            "-dusage=10",
            "-dlimit=20",
            "/",
        ],
        600.0,
    );
    if bal.code == 0 {
        notes.push("Ran filtered Btrfs balance (-dusage=10 -dlimit=20)".to_string());
        BtrfsBalanceOutcome::Succeeded
    } else {
        errors.push(format!(
            "Filtered Btrfs balance failed (rc={}): {}",
            bal.code,
            snip(&bal.stderr, 160)
        ));
        BtrfsBalanceOutcome::Failed
    }
}

/// Finalize `clean-deep` `TaskResult` cleanly from exact reclaimed, worktree, balance, and error
/// counters — NEVER returning `Status::Cleaned` if any step failed or if required balance was
/// skipped with zero other work done (R13-09 / R13-13).
pub(crate) fn finalize_deep_result(
    dry_run: bool,
    reclaimed: u64,
    wt_removed: usize,
    btrfs_outcome: BtrfsBalanceOutcome,
    notes: Vec<String>,
    errors: Vec<String>,
) -> TaskResult {
    if !errors.is_empty() {
        return TaskResult::new(
            "clean-deep",
            "cleanup-deep",
            "Deep dev caches, build dirs & ephemeral worktrees",
            Status::Failed,
        )
        .with_reclaimed(if dry_run { 0 } else { reclaimed })
        .with_estimated(if dry_run { reclaimed } else { 0 })
        .with_failed_count(errors.len())
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let has_work = if dry_run {
        reclaimed > 0 || wt_removed > 0 || btrfs_outcome == BtrfsBalanceOutcome::WouldRun
    } else {
        reclaimed > 0 || wt_removed > 0 || btrfs_outcome == BtrfsBalanceOutcome::Succeeded
    };
    let status = if !has_work && btrfs_outcome == BtrfsBalanceOutcome::SkippedNoSudo {
        Status::Deferred
    } else if has_work {
        if dry_run {
            Status::Available
        } else {
            Status::Cleaned
        }
    } else {
        Status::UpToDate
    };
    let mut tr = TaskResult::new(
        "clean-deep",
        "cleanup-deep",
        "Deep dev caches, build dirs & ephemeral worktrees",
        status,
    )
    .with_reclaimed(if dry_run { 0 } else { reclaimed })
    .with_estimated(if dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["No deep targets eligible".to_string()]
    });
    if btrfs_outcome == BtrfsBalanceOutcome::SkippedNoSudo {
        tr = tr
            .with_skipped_count(1)
            .with_defer_reason("filtered Btrfs balance requires sudo");
    }
    tr
}

pub fn task_cleanup_deep_builds_and_worktrees(ctx: &RunContext) -> TaskResult {
    let tier = ctx.args.effective_cleanup();
    if tier.rank() < 2 {
        return TaskResult::new(
            "clean-deep",
            "cleanup-deep",
            "Deep dev caches, build dirs & ephemeral worktrees",
            Status::Skipped,
        )
        .with_note(format!("Skipped (--cleanup {})", tier.as_str()));
    }

    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut scan_issues = Vec::new();
    let mut reclaimed = 0u64;

    // 1. Clean+merged ephemeral & Workspace sibling Git worktrees (bounded concurrency!)
    let mut ephemeral_wt_roots: Vec<PathBuf> = Vec::new();
    if stat_real_dir_strict(
        &ctx.hp.claude_run_tools_build,
        "claude run-tools/build",
        &mut scan_issues,
    ) {
        ephemeral_wt_roots.push(ctx.hp.claude_run_tools_build.clone());
    }
    for p in read_dir_paths_strict(&ctx.hp.cache, "cache root", &mut scan_issues) {
        let n = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if (n.starts_with("task22-integration.") || n.starts_with("g1-"))
            && stat_real_dir_strict(&p, "ephemeral worktree root", &mut scan_issues)
        {
            ephemeral_wt_roots.push(p);
        }
    }
    let ephem_resolved: Vec<PathBuf> = ephemeral_wt_roots
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();

    let is_deep_wt_candidate = |wp: &Path| -> bool {
        if ephem_resolved.iter().any(|r| wp.starts_with(r)) {
            return true;
        }
        let name = wp.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if wp.parent() == Some(ctx.hp.workspace.as_path())
            && (name.starts_with("sigtunnel-") || name.starts_with(".task22-"))
        {
            return true;
        }
        if wp.parent() == Some(ctx.hp.sigtunnel.as_path()) && name.starts_with(".lab-") {
            return true;
        }
        false
    };

    // Trusted base roots for worktrees (never unverified nested directories!)
    let wt_allowed_roots = vec![
        ctx.hp.home.join(".claude"),
        ctx.hp.cache.clone(),
        ctx.hp.workspace.clone(),
        ctx.hp.sigtunnel.clone(),
    ];

    let repos = ctx.primary_git_repos();
    let approved = load_approved_transport_profiles(&ctx.hp);
    let pool_limit = ctx.args.workers.clamp(1, 8);
    let skipped_untrusted = std::sync::atomic::AtomicUsize::new(0);
    type RepoWorktreeBundle = (
        PathBuf,
        HashSet<PathBuf>,
        Vec<&'static str>,
        Option<HashSet<String>>,
        Vec<(PathBuf, Option<String>)>,
    );
    let repo_candidates: Vec<RepoWorktreeBundle> =
        run_bounded_pool(repos, pool_limit, Some(&ctx.cancel), |repo| {
            let wt_dir = repo.join(".git").join("worktrees");
            if !wt_dir.is_dir() {
                return None;
            }
            // R2-05: Apply centralized unattended Git trust classification before touching repo/worktrees!
            if let Err(reason) = ensure_repo_trusted_for_cleanup(ctx, repo, &approved) {
                skipped_untrusted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ctx.add_notice(format!(
                    "Cleanup skipped worktrees for {}: {reason}",
                    repo.display()
                ));
                return None;
            }
            let wts = parse_worktree_list(ctx, repo, &approved);
            let mrefs = existing_merge_refs(repo);
            let locked: HashSet<PathBuf> = wts
                .iter()
                .filter(|w| w.locked && w.path.exists())
                .filter_map(|w| fs::canonicalize(&w.path).ok())
                .collect();
            let cands: Vec<(PathBuf, Option<String>)> = wts
                .into_iter()
                .skip(1)
                .filter(|w| is_real_dir(&w.path))
                .filter_map(|w| fs::canonicalize(&w.path).ok().map(|r| (r, w.head)))
                .filter(|(w_real, _)| is_deep_wt_candidate(w_real))
                .collect();
            let anc = if !cands.is_empty() {
                compute_ancestor_set(ctx, repo, &mrefs)
            } else {
                None
            };
            Some((repo.clone(), locked, mrefs, anc, cands))
        })
        .into_iter()
        .flatten()
        .collect();

    let flat_cands: Vec<(usize, PathBuf, Option<String>)> = repo_candidates
        .iter()
        .enumerate()
        .flat_map(|(idx, (_, _, _, _, cands))| {
            cands
                .iter()
                .map(move |(w, head)| (idx, w.clone(), head.clone()))
        })
        .collect();

    let evaluated: Vec<(usize, PathBuf, &'static str, String, u64)> = run_bounded_pool(
        flat_cands,
        pool_limit,
        Some(&ctx.cancel),
        |(idx, w_real, head)| {
            let (repo, locked, mrefs, anc, _) = &repo_candidates[*idx];
            let (code, reason) = check_worktree_5_gates(
                ctx,
                w_real,
                repo,
                &wt_allowed_roots,
                locked,
                head.as_deref(),
                mrefs,
                anc.as_ref(),
                &approved,
                WORKTREE_MIN_AGE_DAYS,
            );
            let sz = if code == "ok" {
                apparent_size_bytes(w_real)
            } else {
                0
            };
            (*idx, w_real.clone(), code, reason, sz)
        },
    );

    let mut wt_removed = 0usize;
    let mut wt_skipped_dirty = 0usize;
    let mut wt_reclaimed = 0u64;
    for (idx, w_real, code, reason, sz) in evaluated {
        let repo = &repo_candidates[idx].0;
        if code != "ok" {
            if code == "untrusted" {
                skipped_untrusted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ctx.add_notice(format!(
                    "Cleanup skipped worktree {}: {reason}",
                    w_real.display()
                ));
            } else if code == "nested_git" {
                wt_skipped_dirty += 1;
                ctx.add_notice(format!(
                    "Cleanup skipped worktree {}: {reason}",
                    w_real.display()
                ));
            } else if code == "dirty" || code == "unmerged" {
                wt_skipped_dirty += 1;
            }
            continue;
        }
        if ctx.dry_run {
            wt_removed += 1;
            wt_reclaimed = wt_reclaimed.saturating_add(sz);
            reclaimed = reclaimed.saturating_add(sz);
        } else {
            if ctx.is_cancelled() {
                errors.push("clean-deep cancelled".to_string());
                break;
            }
            let mrefs = existing_merge_refs(repo);
            let wts_live = parse_worktree_list(ctx, repo, &approved);
            let locked_live: HashSet<PathBuf> = wts_live
                .iter()
                .filter(|w| w.locked && w.path.exists())
                .filter_map(|w| fs::canonicalize(&w.path).ok())
                .collect();
            let (re_code, re_reason) = check_worktree_5_gates(
                ctx,
                &w_real,
                repo,
                &wt_allowed_roots,
                &locked_live,
                None,
                &mrefs,
                None,
                &approved,
                WORKTREE_MIN_AGE_DAYS,
            );
            if re_code != "ok" {
                if re_code == "untrusted" {
                    skipped_untrusted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ctx.add_notice(format!(
                        "Cleanup skipped worktree {}: {re_reason}",
                        w_real.display()
                    ));
                } else {
                    wt_skipped_dirty += 1;
                }
                continue;
            }
            let rs = repo.to_string_lossy().to_string();
            let ws = w_real.to_string_lossy().to_string();
            let r_rm = run_git_isolated(ctx, &rs, &["worktree", "remove", &ws], 180.0);
            if r_rm.code == 0 {
                wt_removed += 1;
                wt_reclaimed = wt_reclaimed.saturating_add(sz);
                reclaimed = reclaimed.saturating_add(sz);
            } else {
                errors.push(format!(
                    "git worktree remove failed for {} (rc={}): {}",
                    w_real.display(),
                    r_rm.code,
                    snip(&r_rm.stderr, 120)
                ));
            }
        }
    }

    // Orphaned Workspace worktree dirs (>7d): KEEP AND REPORT
    let mut orphan_kept = 0usize;
    for (parent, prefixes) in [
        (&ctx.hp.workspace, &["sigtunnel-", ".task22-"][..]),
        (&ctx.hp.sigtunnel, &[".lab-"][..]),
    ] {
        let mut kids = read_dir_paths_strict(parent, "worktree parent", &mut scan_issues);
        kids.sort();
        for child in kids {
            let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !prefixes.iter().any(|p| name.starts_with(p))
                || !stat_real_dir_strict(&child, "orphan worktree", &mut scan_issues)
            {
                continue;
            }
            match newest_mtime_age_days_strict(&child) {
                Ok(Some(age)) if age < 7.0 => continue,
                Ok(None) => continue,
                Ok(Some(_)) => {}
                Err(reason) => {
                    scan_issues.push(format!("orphan worktree {}: {reason}", child.display()));
                    continue;
                }
            }
            if let Some(gd) = resolve_worktree_gitdir(&child) {
                let has_wt_comp = gd.components().any(|c| c.as_os_str() == "worktrees");
                if has_wt_comp && !gd.exists() {
                    orphan_kept += 1;
                }
            }
        }
    }
    let untrusted_repos = skipped_untrusted.load(std::sync::atomic::Ordering::Relaxed);
    if untrusted_repos > 0 {
        notes.push(format!(
            "Skipped worktree cleanup on {untrusted_repos} repo(s) with unapproved/unreadable local Git config"
        ));
    }
    if wt_removed > 0 || wt_skipped_dirty > 0 || orphan_kept > 0 {
        notes.push(format!(
            "Workspace & build worktrees: {wt_removed} clean+merged ({}), {orphan_kept} orphaned kept for review, {wt_skipped_dirty} dirty/unmerged protected",
            fmt_bytes(wt_reclaimed),
        ));
    }

    // 2-5. Build scratch, Antigravity brain targets, workspace targets & deep dev caches
    reclaimed = reclaimed.saturating_add(clean_build_artifacts_and_dev_caches(
        ctx,
        &mut notes,
        &mut errors,
        &mut scan_issues,
    ));

    // 6. Filtered Btrfs balance check (shares single in-flight probe in dry-run!)
    let btrfs_outcome = if ctx.hp.var_tmp == Path::new("/var/tmp") && !ctx.is_cancelled() {
        let snap = if ctx.dry_run {
            ctx.disk_snapshot_with_btrfs()
        } else {
            snapshot_disk_with(&ctx.env, Some(&ctx.cancel), Some(&ctx.budget))
        };
        run_btrfs_balance_step(ctx, &snap, SUDO_BIN, BTRFS_BIN, &mut notes, &mut errors)
    } else {
        BtrfsBalanceOutcome::NotNeeded
    };

    if !ctx.dry_run {
        errors.append(&mut scan_issues);
    }

    let mut tr = finalize_deep_result(
        ctx.dry_run,
        reclaimed,
        wt_removed,
        btrfs_outcome,
        notes,
        errors,
    );
    if !scan_issues.is_empty() && tr.status != Status::Failed {
        let issue_text = format!("incomplete deep cache scan: {}", scan_issues.join("; "));
        let combined = match tr.defer_reason.take() {
            Some(prev) => format!("{prev}; {issue_text}"),
            None => issue_text,
        };
        if tr.status == Status::UpToDate {
            tr.status = Status::Deferred;
        }
        tr = tr.with_defer_reason(combined);
    }
    tr
}
