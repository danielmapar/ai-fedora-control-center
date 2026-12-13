use crate::ctx::{RunContext, snip};
use crate::model::{RepoCounts, Status, TaskResult};
use crate::sys::run_bounded_pool;
use crate::tasks::code::git_ssh::{
    RepoTransportPolicy, batch_github_graphql_remotes, classify_repo_transport,
    ensure_private_ssh_control_dir, load_approved_transport_profiles, repo_label, run_git_isolated,
};
use crate::tasks::code::git_sync::update_single_repo;
use std::collections::HashMap;
use std::path::PathBuf;

/// Pure truthful repository aggregation (AC-UI-2 + R2-12):
/// Never folds skipped/unchecked repos into `UpToDate`, and preserves accurate
/// partial-completion status/notes/counts when updates and skips coexist!
pub fn aggregate_git_repo_results(
    total: usize,
    results: &[(String, Status, String, bool)],
    dry_run: bool,
) -> (TaskResult, RepoCounts) {
    let updated = results.iter().filter(|r| r.1 == Status::Updated).count();
    let avail = results.iter().filter(|r| r.1 == Status::Available).count();
    let skipped = results.iter().filter(|r| r.1 == Status::Skipped).count();
    let failed = results.iter().filter(|r| r.1 == Status::Failed).count();
    let synced = results.iter().filter(|r| r.1 == Status::UpToDate).count();
    let mut notes: Vec<String> = results
        .iter()
        .filter(|r| r.3)
        .take(12)
        .map(|r| format!("{}: {}", r.0, r.2))
        .collect();
    let counts = RepoCounts {
        total,
        updated,
        behind: avail,
        skipped,
        failed,
    };
    let before = format!("{total} repos");

    if failed > 0 {
        let after = if skipped > 0 {
            format!("{updated} updated, {failed} failed, {skipped} skipped")
        } else {
            format!("{updated} updated, {failed} failed")
        };
        let mut tr = TaskResult::new(
            "git-repos",
            "code",
            "Primary Git repositories",
            Status::Failed,
        )
        .with_before_after(before, after)
        .with_failed_count(failed)
        .with_notes(notes)
        .with_error(format!("{failed} repo(s) failed"));
        if updated > 0 {
            tr = tr.with_item_count(updated);
        }
        if skipped > 0 {
            tr = tr.with_skipped_count(skipped);
        }
        return (tr, counts);
    }
    if dry_run && avail > 0 {
        let after = if skipped > 0 {
            format!("{avail} behind, {skipped} skipped")
        } else {
            format!("{avail} behind")
        };
        let mut tr = TaskResult::new(
            "git-repos",
            "code",
            "Primary Git repositories",
            Status::Available,
        )
        .with_before_after(before, after)
        .with_item_count(avail)
        .with_notes(notes);
        if skipped > 0 {
            tr = tr.with_skipped_count(skipped);
        }
        return (tr, counts);
    }
    if updated > 0 {
        let after = if skipped > 0 {
            notes.insert(
                0,
                format!(
                    "Partial completion: {updated} updated, {skipped} skipped ({synced} synced)"
                ),
            );
            format!("{updated} updated, {skipped} skipped")
        } else {
            format!("{updated} updated")
        };
        let mut tr = TaskResult::new(
            "git-repos",
            "code",
            "Primary Git repositories",
            Status::Updated,
        )
        .with_before_after(before, after)
        .with_item_count(updated)
        .with_notes(notes);
        if skipped > 0 {
            tr = tr.with_skipped_count(skipped);
        }
        return (tr, counts);
    }
    if skipped > 0 {
        let tr = TaskResult::new(
            "git-repos",
            "code",
            "Primary Git repositories",
            Status::Skipped,
        )
        .with_before_after(before, format!("{synced} synced, {skipped} skipped"))
        .with_skipped_count(skipped)
        .with_notes(notes);
        return (tr, counts);
    }
    let final_notes = if notes.is_empty() {
        vec![format!("All {total} primary repos up to date & clean")]
    } else {
        notes
    };
    let tr = TaskResult::new(
        "git-repos",
        "code",
        "Primary Git repositories",
        Status::UpToDate,
    )
    .with_before_after(before, format!("{total} synced"))
    .with_notes(final_notes);
    (tr, counts)
}

pub fn task_git_repos(ctx: &RunContext) -> TaskResult {
    let repos = ctx.primary_git_repos();
    if repos.is_empty() {
        return TaskResult::new(
            "git-repos",
            "code",
            "Primary Git repositories",
            Status::Skipped,
        )
        .with_note("No primary repos found");
    }
    let control_dir = match ensure_private_ssh_control_dir(&ctx.hp) {
        Ok(d) => d,
        Err(e) => {
            return TaskResult::new(
                "git-repos",
                "code",
                "Primary Git repositories",
                Status::Failed,
            )
            .with_error(format!("Could not create private SSH control dir: {e}"));
        }
    };
    let approved = load_approved_transport_profiles(&ctx.hp);
    let pool_limit = ctx.args.workers.clamp(1, 8);
    let classified: Vec<(PathBuf, RepoTransportPolicy)> =
        run_bounded_pool(repos.clone(), pool_limit, Some(&ctx.cancel), |repo| {
            let pol = classify_repo_transport(ctx, repo, &approved);
            (repo.clone(), pol)
        });

    let mut results: Vec<(String, Status, String, bool)> = if ctx.dry_run {
        let mut standard_repos = Vec::new();
        let mut approved_repos = Vec::new();
        let mut untrusted_results = Vec::new();
        for (repo, pol) in classified {
            match pol {
                RepoTransportPolicy::Standard => standard_repos.push(repo),
                RepoTransportPolicy::ApprovedIdentity { .. } => approved_repos.push((repo, pol)),
                RepoTransportPolicy::UntrustedCustomTransport { reason } => {
                    let lbl = repo_label(&ctx.hp, &repo);
                    ctx.add_notice(format!("Git repo {}: {reason}", repo.display()));
                    untrusted_results.push((lbl, Status::Skipped, reason, true));
                }
            }
        }

        let ((gql_map, dirty_map), approved_results) = ctx.io_join(
            || {
                ctx.io_join(
                    || batch_github_graphql_remotes(ctx, &standard_repos),
                    || {
                        let pairs = run_bounded_pool(
                            standard_repos.clone(),
                            pool_limit,
                            Some(&ctx.cancel),
                            |repo| {
                                let repo_s = repo.to_string_lossy().to_string();
                                let st = run_git_isolated(
                                    ctx,
                                    &repo_s,
                                    &["status", "--porcelain"],
                                    15.0,
                                );
                                let res = if st.code != 0 {
                                    Err(format!("rc={}: {}", st.code, snip(&st.stderr, 100)))
                                } else {
                                    Ok(st.stdout.lines().filter(|l| !l.trim().is_empty()).count())
                                };
                                (repo.clone(), res)
                            },
                        );
                        pairs.into_iter().collect::<HashMap<_, _>>()
                    },
                )
            },
            || {
                run_bounded_pool(
                    approved_repos,
                    ctx.args.workers.clamp(1, 5),
                    Some(&ctx.cancel),
                    |(repo, pol)| update_single_repo(ctx, repo, pol, &control_dir, None, None),
                )
            },
        );

        let std_workers = if gql_map.len() == standard_repos.len() {
            ctx.args.workers.clamp(1, 16)
        } else {
            ctx.args.workers.clamp(1, 5)
        };
        let mut all = untrusted_results;
        all.extend(approved_results);
        all.extend(run_bounded_pool(
            standard_repos,
            std_workers,
            Some(&ctx.cancel),
            |repo| {
                update_single_repo(
                    ctx,
                    repo,
                    &RepoTransportPolicy::Standard,
                    &control_dir,
                    gql_map.get(repo),
                    dirty_map.get(repo).cloned(),
                )
            },
        ));
        all
    } else {
        run_bounded_pool(
            classified,
            ctx.args.workers.clamp(1, 5),
            Some(&ctx.cancel),
            |(repo, pol)| update_single_repo(ctx, repo, pol, &control_dir, None, None),
        )
    };
    results.sort_by(|a, b| a.0.cmp(&b.0));

    let (task_res, counts) = aggregate_git_repo_results(repos.len(), &results, ctx.dry_run);
    ctx.set_repo_counts(counts);
    task_res
}
