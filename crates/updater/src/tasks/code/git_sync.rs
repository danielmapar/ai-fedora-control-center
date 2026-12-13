use crate::ctx::{RunContext, snip};
use crate::model::Status;
use crate::tasks::code::git_ssh::{
    GraphQlRemoteInfo, RepoTransportPolicy, read_git_branch_fast, read_git_head_sha_fast,
    read_origin_default_branch_fast, repo_label, run_git_isolated, run_git_remote,
    verify_git_toplevel,
};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

pub(crate) fn update_single_repo(
    ctx: &RunContext,
    repo: &Path,
    policy: &RepoTransportPolicy,
    control_dir: &Path,
    gql_remote: Option<&GraphQlRemoteInfo>,
    precomputed_dirty: Option<Result<usize, String>>,
) -> (String, Status, String, bool) {
    let label = repo_label(&ctx.hp, repo);
    let identity_file = match policy {
        RepoTransportPolicy::Standard => None,
        RepoTransportPolicy::ApprovedIdentity { identity_file } => Some(identity_file.as_path()),
        RepoTransportPolicy::UntrustedCustomTransport { reason } => {
            ctx.add_notice(format!("Git repo {}: {reason}", repo.display()));
            return (label, Status::Skipped, reason.clone(), true);
        }
    };
    let repo_s = repo.to_string_lossy().to_string();
    if let Err(reason) = verify_git_toplevel(ctx, repo) {
        ctx.add_notice(format!("Git repo {}: {reason}", repo.display()));
        return (label, Status::Skipped, reason, true);
    }

    let branch = match read_git_branch_fast(repo) {
        Some(b) => b,
        None => {
            let br_p = run_git_isolated(
                ctx,
                &repo_s,
                &["symbolic-ref", "--short", "-q", "HEAD"],
                10.0,
            );
            if br_p.code != 0 {
                ctx.add_notice(format!("Git repo {}: detached HEAD", repo.display()));
                return (label, Status::Skipped, "detached HEAD".to_string(), true);
            }
            br_p.stdout.trim().to_string()
        }
    };

    let head_full = read_git_head_sha_fast(repo, &branch).unwrap_or_else(|| {
        run_git_isolated(ctx, &repo_s, &["rev-parse", "HEAD"], 10.0)
            .stdout
            .trim()
            .to_string()
    });
    let head_short: String = head_full.chars().take(10).collect();

    if ctx.dry_run {
        return check_single_repo_dry_run(
            ctx,
            repo,
            &repo_s,
            label,
            &branch,
            &head_full,
            &head_short,
            control_dir,
            identity_file,
            gql_remote,
            precomputed_dirty,
        );
    }

    update_single_repo_live(
        ctx,
        repo,
        &repo_s,
        label,
        &branch,
        &head_short,
        control_dir,
        identity_file,
    )
}

#[allow(clippy::too_many_arguments)]
fn check_single_repo_dry_run(
    ctx: &RunContext,
    repo: &Path,
    repo_s: &str,
    label: String,
    branch: &str,
    head_full: &str,
    head_short: &str,
    control_dir: &Path,
    identity_file: Option<&Path>,
    gql_remote: Option<&GraphQlRemoteInfo>,
    precomputed_dirty: Option<Result<usize, String>>,
) -> (String, Status, String, bool) {
    let (def_branch, rem_sha, dirty_cnt) = if let Some(gql) = gql_remote {
        let dirty_cnt = match precomputed_dirty {
            Some(Ok(c)) => c,
            Some(Err(e)) => {
                return (
                    label,
                    Status::Failed,
                    format!("git status failed: {e}"),
                    true,
                );
            }
            None => {
                let st = run_git_isolated(ctx, repo_s, &["status", "--porcelain"], 15.0);
                if st.code != 0 {
                    return (
                        label,
                        Status::Failed,
                        format!(
                            "git status failed (rc={}): {}",
                            st.code,
                            snip(&st.stderr, 100)
                        ),
                        true,
                    );
                }
                st.stdout.lines().filter(|l| !l.trim().is_empty()).count()
            }
        };
        (
            gql.default_branch.clone(),
            gql.branch_sha.clone(),
            dirty_cnt,
        )
    } else {
        let ref_spec = format!("refs/heads/{branch}");
        let (f, dirty_res) = if let Some(pd) = precomputed_dirty {
            let mut res = run_git_remote(
                ctx,
                repo_s,
                control_dir,
                identity_file,
                &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                10.0,
            );
            if res.code != 0 && res.stderr.to_ascii_lowercase().contains("banner exchange") {
                thread::sleep(Duration::from_millis(800));
                res = run_git_remote(
                    ctx,
                    repo_s,
                    control_dir,
                    identity_file,
                    &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                    10.0,
                );
            }
            (res, pd)
        } else {
            let (res, st) = ctx.io_join(
                || {
                    let mut res = run_git_remote(
                        ctx,
                        repo_s,
                        control_dir,
                        identity_file,
                        &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                        10.0,
                    );
                    if res.code != 0 && res.stderr.to_ascii_lowercase().contains("banner exchange")
                    {
                        thread::sleep(Duration::from_millis(800));
                        res = run_git_remote(
                            ctx,
                            repo_s,
                            control_dir,
                            identity_file,
                            &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                            10.0,
                        );
                    }
                    res
                },
                || run_git_isolated(ctx, repo_s, &["status", "--porcelain"], 15.0),
            );
            let dres = if st.code != 0 {
                Err(format!("rc={}: {}", st.code, snip(&st.stderr, 100)))
            } else {
                Ok(st.stdout.lines().filter(|l| !l.trim().is_empty()).count())
            };
            (res, dres)
        };
        if f.code != 0 {
            let low = f.stderr.to_ascii_lowercase();
            if low.contains("permission denied")
                || low.contains("passphrase")
                || low.contains("sign_and_send_pubkey")
            {
                let note = format!("{branch} @ {head_short} (SSH key locked; remote unchecked)");
                return (label, Status::Skipped, note, true);
            }
            return (
                label,
                Status::Failed,
                format!("ls-remote failed: {}", snip(&f.stderr, 120)),
                true,
            );
        }
        let dirty_cnt = match dirty_res {
            Ok(c) => c,
            Err(e) => {
                return (
                    label,
                    Status::Failed,
                    format!("git status failed: {e}"),
                    true,
                );
            }
        };
        let mut def_branch =
            read_origin_default_branch_fast(repo).unwrap_or_else(|| branch.to_string());
        for line in f.stdout.lines() {
            if let Some(rest) = line.strip_prefix("ref: refs/heads/")
                && let Some(b) = rest.split_whitespace().next()
            {
                def_branch = b.to_string();
                break;
            }
        }
        let mut rem_sha = String::new();
        for line in f.stdout.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() == 2 && parts[1] == ref_spec {
                rem_sha = parts[0].to_string();
                break;
            }
        }
        if rem_sha.is_empty() {
            for line in f.stdout.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 2 && parts[1] == "HEAD" {
                    rem_sha = parts[0].to_string();
                    break;
                }
            }
        }
        (def_branch, rem_sha, dirty_cnt)
    };

    if branch != def_branch {
        let note = if dirty_cnt > 0 {
            format!("off default branch ({branch} != {def_branch}), dirty={dirty_cnt}")
        } else {
            format!("off default branch ({branch} != {def_branch})")
        };
        ctx.add_notice(format!("Git repo {}: {note}", repo.display()));
        return (label, Status::Skipped, note, true);
    }

    let rem_short: String = rem_sha.chars().take(10).collect();
    if !rem_sha.is_empty() && rem_sha == head_full {
        if dirty_cnt > 0 {
            ctx.add_notice(format!(
                "Git repo {}: clean HEAD ({branch}) with {dirty_cnt} uncommitted/untracked file(s)",
                repo.display()
            ));
            return (
                label,
                Status::UpToDate,
                format!("{branch} @ {head_short} (dirty: {dirty_cnt} file(s))"),
                true,
            );
        }
        return (
            label,
            Status::UpToDate,
            format!("{branch} @ {head_short}"),
            false,
        );
    }
    if !rem_sha.is_empty() {
        let anc = run_git_isolated(
            ctx,
            repo_s,
            &["merge-base", "--is-ancestor", &rem_sha, "HEAD"],
            10.0,
        );
        if anc.code == 0 {
            let mut msg = format!("{branch} @ {head_short} (ahead of origin/{branch} {rem_short})");
            if dirty_cnt > 0 {
                msg.push_str(&format!(" (dirty: {dirty_cnt})"));
            }
            ctx.add_notice(format!("Git repo {}: {msg}", repo.display()));
            return (label, Status::UpToDate, msg, true);
        }
    }
    if dirty_cnt > 0 {
        let note = format!("dirty ({dirty_cnt} file(s)), remote={rem_short}");
        ctx.add_notice(format!("Git repo {}: {note}", repo.display()));
        return (label, Status::Skipped, note, true);
    }
    (
        label,
        Status::Available,
        format!("{branch}: {head_short} -> {rem_short}"),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_single_repo_live(
    ctx: &RunContext,
    repo: &Path,
    repo_s: &str,
    label: String,
    branch: &str,
    head_short: &str,
    control_dir: &Path,
    identity_file: Option<&Path>,
) -> (String, Status, String, bool) {
    if branch.is_empty()
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return (
            label,
            Status::Skipped,
            format!("invalid branch name: {branch}"),
            true,
        );
    }
    // Constrained single-branch fetch: updates ONLY `refs/remotes/origin/<branch>`,
    // disables configured tracking refmaps (`--refmap=`) and submodule recursion,
    // and never deletes/clobbers local tags (R7-02 / R8-03).
    let fetch_refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let fetch_args = [
        "fetch",
        "--no-tags",
        "--no-prune",
        "--no-prune-tags",
        "--no-recurse-submodules",
        "--refmap=",
        "origin",
        "--",
        fetch_refspec.as_str(),
    ];
    let mut f = run_git_remote(ctx, repo_s, control_dir, identity_file, &fetch_args, 90.0);
    if f.code != 0 {
        let low = f.stderr.to_ascii_lowercase();
        if low.contains("timed out") || low.contains("banner exchange") {
            thread::sleep(Duration::from_secs(2));
            f = run_git_remote(ctx, repo_s, control_dir, identity_file, &fetch_args, 90.0);
        }
    }
    if f.code != 0 {
        return (
            label,
            Status::Failed,
            format!("fetch failed: {}", snip(&f.stderr, 120)),
            true,
        );
    }

    let def_branch = read_origin_default_branch_fast(repo).unwrap_or_else(|| {
        let dp = run_git_isolated(
            ctx,
            repo_s,
            &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
            10.0,
        );
        if dp.code == 0 {
            dp.stdout
                .trim()
                .strip_prefix("origin/")
                .unwrap_or(dp.stdout.trim())
                .to_string()
        } else {
            branch.to_string()
        }
    });
    let st = run_git_isolated(ctx, repo_s, &["status", "--porcelain"], 15.0);
    if st.code != 0 {
        return (
            label,
            Status::Failed,
            format!(
                "git status failed (rc={}): {}",
                st.code,
                snip(&st.stderr, 100)
            ),
            true,
        );
    }
    let dirty_cnt = st.stdout.lines().filter(|l| !l.trim().is_empty()).count();
    if branch != def_branch {
        let note = if dirty_cnt > 0 {
            format!("off default branch ({branch} != {def_branch}), dirty={dirty_cnt}")
        } else {
            format!("off default branch ({branch} != {def_branch})")
        };
        ctx.add_notice(format!("Git repo {}: {note}", repo.display()));
        return (label, Status::Skipped, note, true);
    }

    let remote_ref = format!("refs/remotes/origin/{branch}^{{commit}}");
    let target_p = run_git_isolated(ctx, repo_s, &["rev-parse", "--verify", &remote_ref], 10.0);
    if target_p.code != 0 || target_p.truncated {
        return (label, Status::Skipped, format!("no origin/{branch}"), true);
    }
    let target_oid = target_p.stdout.trim().to_string();
    if !(target_oid.len() == 40 || target_oid.len() == 64)
        || !target_oid.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return (
            label,
            Status::Failed,
            "invalid origin commit OID".to_string(),
            true,
        );
    }

    let rev_range = format!("HEAD...{target_oid}");
    let ab_p = run_git_isolated(
        ctx,
        repo_s,
        &["rev-list", "--left-right", "--count", &rev_range],
        15.0,
    );
    if ab_p.code != 0 || ab_p.truncated {
        return (label, Status::Skipped, format!("no origin/{branch}"), true);
    }
    let mut parts = ab_p.stdout.split_whitespace();
    let ahead: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let behind: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    if behind == 0 {
        let mut extras = Vec::new();
        if ahead > 0 {
            extras.push(format!("ahead +{ahead}"));
        }
        if dirty_cnt > 0 {
            extras.push(format!("dirty: {dirty_cnt} file(s)"));
        }
        let extra = if extras.is_empty() {
            String::new()
        } else {
            format!(" ({})", extras.join(", "))
        };
        if !extras.is_empty() {
            ctx.add_notice(format!(
                "Git repo {}: {branch} @ {head_short}{extra}",
                repo.display()
            ));
        }
        return (
            label,
            Status::UpToDate,
            format!("{branch} @ {head_short}{extra}"),
            !extras.is_empty(),
        );
    }
    if dirty_cnt > 0 {
        let note = format!("dirty ({dirty_cnt} file(s)); behind by {behind}");
        ctx.add_notice(format!("Git repo {}: {note}", repo.display()));
        return (label, Status::Skipped, note, true);
    }
    if ahead > 0 {
        let note = format!("diverged (+{ahead}/-{behind})");
        ctx.add_notice(format!("Git repo {}: {note}", repo.display()));
        return (label, Status::Skipped, note, true);
    }

    // Fast-forward ONLY to the exact checked `origin` commit OID — never implicit-upstream `git pull` (R7-02)!
    let ff = run_git_isolated(
        ctx,
        repo_s,
        &["merge", "--ff-only", "--no-edit", "--quiet", &target_oid],
        120.0,
    );
    if ff.code != 0 {
        return (
            label,
            Status::Failed,
            format!("ff-only merge failed: {}", snip(&ff.stderr, 120)),
            true,
        );
    }
    let new_short = run_git_isolated(ctx, repo_s, &["rev-parse", "--short=10", "HEAD"], 10.0)
        .stdout
        .trim()
        .to_string();
    if repo == ctx.hp.ai_tracker_repo && new_short != head_short {
        ctx.ai_tracker_head_changed.store(true, Ordering::Relaxed);
    }
    (
        label,
        Status::Updated,
        format!("{branch}: {head_short} -> {new_short} (+{behind})"),
        true,
    )
}
