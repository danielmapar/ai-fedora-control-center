use crate::ctx::{RunContext, snip};
use crate::model::{DISABLED_SKILLS, Status, TaskResult};
use crate::paths::HostPaths;
use crate::sys::io_join;
use rayon::prelude::*;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

/// Fast zero-spawn reader for `.git/HEAD` -> branch name (None if detached).
fn read_git_branch_fast(repo: &Path) -> Option<String> {
    let head = fs::read_to_string(repo.join(".git").join("HEAD")).ok()?;
    let trimmed = head.trim();
    trimmed
        .strip_prefix("ref: refs/heads/")
        .map(|s| s.to_string())
}

/// Fast zero-spawn reader for local HEAD SHA (loose ref or packed-refs).
fn read_git_head_sha_fast(repo: &Path, branch: &str) -> Option<String> {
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

/// Fast zero-spawn reader for `.git/refs/remotes/origin/HEAD` -> default branch.
fn read_origin_default_branch_fast(repo: &Path) -> Option<String> {
    let raw = fs::read_to_string(repo.join(".git").join("refs").join("remotes").join("origin").join("HEAD")).ok()?;
    raw.trim()
        .strip_prefix("ref: refs/remotes/origin/")
        .map(|s| s.to_string())
}

#[derive(Debug, Clone)]
struct GraphQlRemoteInfo {
    default_branch: String,
    branch_sha: String,
}

fn parse_github_owner_repo(repo: &Path) -> Option<(String, String)> {
    static ORIGIN_URL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?s)\[remote "origin"\][^\[]*?url\s*=\s*(\S+)"#).unwrap());
    static GH_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"github\.com[:/]([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?$").unwrap());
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

/// Batch-query GitHub GraphQL via `gh api graphql` in 2 parallel halves (no tokens touched in-process).
/// Returns map of repo PathBuf -> (default_branch, remote_branch_sha) for every resolved GitHub repo.
fn batch_github_graphql_remotes(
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
        // Repos with a custom per-repo `core.sshCommand` typically belong to a separate GitHub
        // identity than `gh` CLI; let them use their own SSH key directly without polluting GraphQL.
        if read_repo_custom_ssh_cmd(repo).is_some() {
            continue;
        }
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

    let run_chunk = |chunk: &[(String, PathBuf, String, String, String)]| -> Vec<(PathBuf, GraphQlRemoteInfo)> {
        if chunk.is_empty() {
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
        // NOTE: `gh api graphql` exits 1 whenever ANY single alias in a batched query returns
        // NOT_FOUND (e.g. a private repo belonging to a different GitHub account), even though
        // stdout still contains HTTP 200 JSON with valid `data` for every other repository!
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

    // Single `gh api graphql` batch for up to 35 repos (avoids 2x Go CLI startups)
    let (a, b) = if targets.len() > 35 {
        let mid = targets.len() / 2;
        io_join(|| run_chunk(&targets[..mid]), || run_chunk(&targets[mid..]))
    } else {
        (run_chunk(&targets), Vec::new())
    };
    for (p, info) in a.into_iter().chain(b.into_iter()) {
        out.insert(p, info);
    }
    out
}

fn read_repo_custom_ssh_cmd(repo: &Path) -> Option<String> {
    let txt = fs::read_to_string(repo.join(".git").join("config")).ok()?;
    for line in txt.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case("sshcommand")
        {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn run_git_remote(
    ctx: &RunContext,
    repo: &Path,
    repo_s: &str,
    args: &[&str],
    timeout: f64,
) -> crate::sys::CmdOutput {
    let mux = " -o ControlMaster=auto -o ControlPersist=30 -o ControlPath=/tmp/ac-ssh-%C";
    let ssh_cmd = match read_repo_custom_ssh_cmd(repo) {
        Some(existing) => {
            let mut s = existing;
            if !s.contains("BatchMode=") {
                s.push_str(" -o BatchMode=yes");
            }
            if !s.contains("ConnectTimeout=") {
                s.push_str(" -o ConnectTimeout=6");
            }
            if !s.contains("ControlMaster=") {
                s.push_str(mux);
            }
            s
        }
        None => format!("ssh -o BatchMode=yes -o ConnectTimeout=6{mux}"),
    };
    let cfg_arg = format!("core.sshCommand={ssh_cmd}");
    let mut argv = vec!["git", "-C", repo_s, "-c", &cfg_arg];
    argv.extend_from_slice(args);
    ctx.run(&argv, timeout)
}

fn update_single_repo(
    ctx: &RunContext,
    repo: &Path,
    gql_remote: Option<&GraphQlRemoteInfo>,
    precomputed_dirty: Option<Result<usize, String>>,
) -> (String, Status, String, bool) {
    let comm_dir = ctx.hp.sigtunnel.join("community-repositories");
    let label = if repo == ctx.hp.oh_my_zsh {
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
    };
    let repo_s = repo.to_string_lossy().to_string();

    let branch = match read_git_branch_fast(repo) {
        Some(b) => b,
        None => {
            let br_p = ctx.run(&["git", "-C", &repo_s, "symbolic-ref", "--short", "-q", "HEAD"], 10.0);
            if br_p.code != 0 {
                ctx.add_notice(format!("Git repo {}: detached HEAD", repo.display()));
                return (label, Status::Skipped, "detached HEAD".to_string(), true);
            }
            br_p.stdout.trim().to_string()
        }
    };

    let head_full = read_git_head_sha_fast(repo, &branch).unwrap_or_else(|| {
        ctx.run(&["git", "-C", &repo_s, "rev-parse", "HEAD"], 10.0)
            .stdout
            .trim()
            .to_string()
    });
    let head_short: String = head_full.chars().take(10).collect();

    if ctx.dry_run {
        // Fast path: if batched GitHub GraphQL already resolved default branch + remote SHA,
        // reuse the concurrently-computed `git status --porcelain` result (zero SSH handshakes)!
        let (def_branch, rem_sha, dirty_cnt) = if let Some(gql) = gql_remote {
            let dirty_cnt = match precomputed_dirty {
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    return (label, Status::Failed, format!("git status failed: {e}"), true);
                }
                None => {
                    let st = ctx.run(&["git", "-C", &repo_s, "status", "--porcelain"], 15.0);
                    if st.code != 0 {
                        return (
                            label,
                            Status::Failed,
                            format!("git status failed (rc={}): {}", st.code, snip(&st.stderr, 100)),
                            true,
                        );
                    }
                    st.stdout.lines().filter(|l| !l.trim().is_empty()).count()
                }
            };
            (gql.default_branch.clone(), gql.branch_sha.clone(), dirty_cnt)
        } else {
            // Fallback: reuse precomputed_dirty if available; otherwise run `ls-remote` + `status` in parallel!
            let ref_spec = format!("refs/heads/{branch}");
            let (f, dirty_res) = if let Some(pd) = precomputed_dirty {
                let mut res = run_git_remote(
                    ctx,
                    repo,
                    &repo_s,
                    &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                    10.0,
                );
                if res.code != 0 && res.stderr.to_ascii_lowercase().contains("banner exchange") {
                    thread::sleep(Duration::from_millis(800));
                    res = run_git_remote(
                        ctx,
                        repo,
                        &repo_s,
                        &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                        10.0,
                    );
                }
                (res, pd)
            } else {
                let (res, st) = io_join(
                    || {
                        let mut res = run_git_remote(
                            ctx,
                            repo,
                            &repo_s,
                            &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                            10.0,
                        );
                        if res.code != 0
                            && res.stderr.to_ascii_lowercase().contains("banner exchange")
                        {
                            thread::sleep(Duration::from_millis(800));
                            res = run_git_remote(
                                ctx,
                                repo,
                                &repo_s,
                                &["ls-remote", "--symref", "origin", "HEAD", &ref_spec],
                                10.0,
                            );
                        }
                        res
                    },
                    || ctx.run(&["git", "-C", &repo_s, "status", "--porcelain"], 15.0),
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
                    // Return Skipped (NOT UpToDate) so unverified SSH-locked remotes are reported honestly!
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
                    return (label, Status::Failed, format!("git status failed: {e}"), true);
                }
            };
            let mut def_branch =
                read_origin_default_branch_fast(repo).unwrap_or_else(|| branch.clone());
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
            return (label, Status::UpToDate, format!("{branch} @ {head_short}"), false);
        }
        if !rem_sha.is_empty() {
            let anc = ctx.run(
                &["git", "-C", &repo_s, "merge-base", "--is-ancestor", &rem_sha, "HEAD"],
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
        return (
            label,
            Status::Available,
            format!("{branch}: {head_short} -> {rem_short}"),
            true,
        );
    }

    // Live mode: fetch --prune --tags + status
    let mut f = run_git_remote(
        ctx,
        repo,
        &repo_s,
        &["fetch", "--prune", "--tags", "origin"],
        90.0,
    );
    if f.code != 0 {
        let low = f.stderr.to_ascii_lowercase();
        if low.contains("timed out") || low.contains("banner exchange") {
            thread::sleep(Duration::from_secs(2));
            f = run_git_remote(
                ctx,
                repo,
                &repo_s,
                &["fetch", "--prune", "--tags", "origin"],
                90.0,
            );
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
        let dp = ctx.run(
            &["git", "-C", &repo_s, "symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
            10.0,
        );
        if dp.code == 0 {
            dp.stdout
                .trim()
                .strip_prefix("origin/")
                .unwrap_or(dp.stdout.trim())
                .to_string()
        } else {
            branch.clone()
        }
    });
    let st = ctx.run(&["git", "-C", &repo_s, "status", "--porcelain"], 15.0);
    if st.code != 0 {
        return (
            label,
            Status::Failed,
            format!("git status failed (rc={}): {}", st.code, snip(&st.stderr, 100)),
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

    let rev_range = format!("HEAD...origin/{branch}");
    let ab_p = ctx.run(
        &["git", "-C", &repo_s, "rev-list", "--left-right", "--count", &rev_range],
        15.0,
    );
    if ab_p.code != 0 {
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

    let pull = run_git_remote(ctx, repo, &repo_s, &["pull", "--ff-only", "--quiet"], 120.0);
    if pull.code != 0 {
        return (
            label,
            Status::Failed,
            format!("ff-only pull failed: {}", snip(&pull.stderr, 120)),
            true,
        );
    }
    let new_short = ctx
        .run(&["git", "-C", &repo_s, "rev-parse", "--short=10", "HEAD"], 10.0)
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

pub fn task_git_repos(ctx: &RunContext) -> TaskResult {
    let repos = ctx.primary_git_repos();
    if repos.is_empty() {
        return TaskResult::new("git-repos", "code", "Primary Git repositories", Status::Skipped)
            .with_note("No primary repos found");
    }

    // In dry-run mode, run batched GitHub GraphQL, local `git status --porcelain`, AND
    // custom-SSH repos concurrently so GraphQL (~2s) overlaps completely with SSH (~4s)!
    let mut results: Vec<(String, Status, String, bool)> = if ctx.dry_run {
        let (custom_ssh_repos, gql_candidate_repos): (Vec<&PathBuf>, Vec<&PathBuf>) = repos
            .iter()
            .partition(|r| read_repo_custom_ssh_cmd(r).is_some());
        let gql_owned: Vec<PathBuf> = gql_candidate_repos.iter().map(|r| (*r).clone()).collect();

        let ((gql_map, dirty_map), custom_results) = io_join(
            || {
                io_join(
                    || batch_github_graphql_remotes(ctx, &gql_owned),
                    || {
                        let q = Mutex::new(gql_candidate_repos.iter().copied());
                        let out: Mutex<HashMap<PathBuf, Result<usize, String>>> =
                            Mutex::new(HashMap::with_capacity(gql_candidate_repos.len()));
                        let nt = gql_candidate_repos.len().clamp(1, 8);
                        thread::scope(|s| {
                            for _ in 0..nt {
                                let q_ref = &q;
                                let out_ref = &out;
                                s.spawn(move || {
                                    loop {
                                        let next =
                                            q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                                        let Some(repo) = next else { break };
                                        let repo_s = repo.to_string_lossy().to_string();
                                        let st = ctx.run(
                                            &["git", "-C", &repo_s, "status", "--porcelain"],
                                            15.0,
                                        );
                                        let res = if st.code != 0 {
                                            Err(format!(
                                                "rc={}: {}",
                                                st.code,
                                                snip(&st.stderr, 100)
                                            ))
                                        } else {
                                            Ok(st
                                                .stdout
                                                .lines()
                                                .filter(|l| !l.trim().is_empty())
                                                .count())
                                        };
                                        out_ref
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .insert(repo.clone(), res);
                                    }
                                });
                            }
                        });
                        out.into_inner().unwrap_or_default()
                    },
                )
            },
            || {
                if custom_ssh_repos.is_empty() {
                    return Vec::new();
                }
                let q = Mutex::new(custom_ssh_repos.iter().copied());
                let out: Mutex<Vec<(String, Status, String, bool)>> =
                    Mutex::new(Vec::with_capacity(custom_ssh_repos.len()));
                let nt = custom_ssh_repos.len().clamp(1, 5);
                thread::scope(|s| {
                    for _ in 0..nt {
                        let q_ref = &q;
                        let out_ref = &out;
                        s.spawn(move || {
                            loop {
                                let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                                let Some(repo) = next else { break };
                                let res = update_single_repo(ctx, repo, None, None);
                                out_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(res);
                            }
                        });
                    }
                });
                out.into_inner().unwrap_or_default()
            },
        );

        let n_threads = if gql_map.len() == gql_candidate_repos.len() {
            gql_candidate_repos.len().clamp(1, 16)
        } else {
            ctx.args.workers.clamp(1, 5)
        };
        let queue = Mutex::new(gql_candidate_repos.iter().copied());
        let collected: Mutex<Vec<(String, Status, String, bool)>> =
            Mutex::new(custom_results);
        thread::scope(|s| {
            for _ in 0..n_threads {
                let q_ref = &queue;
                let c_ref = &collected;
                let gql_ref = &gql_map;
                let dirty_ref = &dirty_map;
                s.spawn(move || {
                    loop {
                        let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some(repo) = next else { break };
                        let res = update_single_repo(
                            ctx,
                            repo,
                            gql_ref.get(repo),
                            dirty_ref.get(repo).cloned(),
                        );
                        c_ref.lock().unwrap_or_else(|e| e.into_inner()).push(res);
                    }
                });
            }
        });
        collected.into_inner().unwrap_or_default()
    } else {
        let n_threads = ctx.args.workers.clamp(1, 5);
        let queue = Mutex::new(repos.iter());
        let collected: Mutex<Vec<(String, Status, String, bool)>> =
            Mutex::new(Vec::with_capacity(repos.len()));
        thread::scope(|s| {
            for _ in 0..n_threads {
                let q_ref = &queue;
                let c_ref = &collected;
                s.spawn(move || {
                    loop {
                        let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some(repo) = next else { break };
                        let res = update_single_repo(ctx, repo, None, None);
                        c_ref.lock().unwrap_or_else(|e| e.into_inner()).push(res);
                    }
                });
            }
        });
        collected.into_inner().unwrap_or_default()
    };
    results.sort_by(|a, b| a.0.cmp(&b.0));

    let updated = results.iter().filter(|r| r.1 == Status::Updated).count();
    let avail = results.iter().filter(|r| r.1 == Status::Available).count();
    let failed = results.iter().filter(|r| r.1 == Status::Failed).count();
    let notes: Vec<String> = results
        .iter()
        .filter(|r| r.3)
        .take(12)
        .map(|r| format!("{}: {}", r.0, r.2))
        .collect();

    let before = format!("{} repos", repos.len());
    if failed > 0 {
        return TaskResult::new("git-repos", "code", "Primary Git repositories", Status::Failed)
            .with_before_after(before, format!("{updated} updated, {failed} failed"))
            .with_notes(notes)
            .with_error(format!("{failed} repo(s) failed"));
    }
    if ctx.dry_run && avail > 0 {
        return TaskResult::new("git-repos", "code", "Primary Git repositories", Status::Available)
            .with_before_after(before, format!("{avail} behind"))
            .with_notes(notes);
    }
    if updated > 0 {
        return TaskResult::new("git-repos", "code", "Primary Git repositories", Status::Updated)
            .with_before_after(before, format!("{updated} updated"))
            .with_notes(notes);
    }
    let final_notes = if notes.is_empty() {
        vec![format!("All {} primary repos up to date & clean", repos.len())]
    } else {
        notes
    };
    TaskResult::new("git-repos", "code", "Primary Git repositories", Status::UpToDate)
        .with_before_after(before, format!("{} synced", repos.len()))
        .with_notes(final_notes)
}

fn collect_skill_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name_s = name.to_string_lossy();
        if name_s == "__pycache__" {
            continue;
        }
        if p.is_dir() && !p.is_symlink() {
            collect_skill_files(root, &p, out);
        } else if p.is_file() && !name_s.ends_with(".pyc") && !name_s.ends_with(".pyo")
            && let Ok(rel) = p.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
}

fn count_skill_diffs(hp: &HostPaths) -> (usize, usize) {
    let src = hp.ai_skills_repo.join("skills");
    if !src.is_dir() {
        return (0, 0);
    }
    let mut skill_dirs: Vec<PathBuf> = fs::read_dir(&src)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| d.is_dir() && d.join("SKILL.md").is_file())
        .collect();
    skill_dirs.sort();

    // Pre-collect file lists once per skill in parallel
    let skill_files: Vec<(String, PathBuf, Vec<(PathBuf, u64)>)> = skill_dirs
        .par_iter()
        .map(|sk| {
            let name = sk.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
            let mut rels = Vec::new();
            collect_skill_files(sk, sk, &mut rels);
            let sized = rels
                .into_iter()
                .map(|r| {
                    let sz = fs::metadata(sk.join(&r)).map(|m| m.len()).unwrap_or(0);
                    (r, sz)
                })
                .collect();
            (name, sk.clone(), sized)
        })
        .collect();

    let targets = [
        hp.home.join(".agents").join("skills"),
        hp.home.join(".claude").join("skills"),
        hp.home.join(".gemini").join("config").join("skills"),
    ];

    let drift: usize = targets
        .par_iter()
        .map(|tgt| {
            let mut local_drift = 0usize;
            for disabled in DISABLED_SKILLS {
                let dp = tgt.join(disabled);
                if dp.exists() || dp.is_symlink() {
                    local_drift += 1;
                }
            }
            local_drift
                + skill_files
                    .par_iter()
                    .filter(|(sk_name, sk_path, files)| {
                        let dst = tgt.join(sk_name);
                        if !dst.is_dir() {
                            return true;
                        }
                        for (rel, src_len) in files {
                            let df = dst.join(rel);
                            let Ok(meta) = fs::metadata(&df) else {
                                return true;
                            };
                            if !meta.is_file() || meta.len() != *src_len {
                                return true;
                            }
                            let Ok(b1) = fs::read(sk_path.join(rel)) else {
                                return true;
                            };
                            let Ok(b2) = fs::read(&df) else {
                                return true;
                            };
                            if b1 != b2 {
                                return true;
                            }
                        }
                        false
                    })
                    .count()
        })
        .sum();
    (skill_dirs.len(), drift)
}

pub fn task_ai_skills(ctx: &RunContext) -> TaskResult {
    let installer = ctx.hp.ai_skills_repo.join("scripts").join("install.py");
    if !installer.is_file() {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Skipped)
            .with_note("ai-skills installer not found");
    }
    let (total, drift) = count_skill_diffs(&ctx.hp);
    if drift == 0 {
        let s = format!("{total} skills");
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::UpToDate)
            .with_before_after(&s, &s)
            .with_note("0 diffs across Codex, Claude, and Antigravity skill roots");
    }
    if ctx.dry_run {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Available)
            .with_before_after(format!("{drift} drifted"), "0 diffs")
            .with_note("Would run install.py sigtunnel-test-all-skills --agent all --update");
    }
    let inst_s = installer.to_string_lossy().to_string();
    let res = ctx.run(
        &["python3", &inst_s, "sigtunnel-test-all-skills", "--agent", "all", "--update"],
        120.0,
    );
    if res.code != 0 {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Failed)
            .with_error(snip(&res.stderr, 200));
    }
    let (total2, drift2) = count_skill_diffs(&ctx.hp);
    if drift2 != 0 {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Failed)
            .with_before_after(format!("{drift} drifted"), format!("{drift2} drifted"))
            .with_error("Skill diffs remained after install.py");
    }
    ctx.add_notice("AI skills updated — run `/skills reload` in active agent sessions.");
    TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Updated)
        .with_before_after(format!("{drift} drifted"), format!("{total2} synced"))
        .with_note("Synced all 3 agent skill directories with 0 diffs")
}

pub fn task_ai_tracker(ctx: &RunContext) -> TaskResult {
    let install_sh = ctx.hp.ai_tracker_repo.join("install.sh");
    if !install_sh.is_file() {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Skipped,
        )
        .with_note("ai-tracker repo not found");
    }
    let missing = !ctx.hp.local_bin.join("agent-usage").exists()
        || !ctx.hp.gnome_extensions.join("ai-tracker@danielmapar").is_dir();
    if !ctx.ai_tracker_head_changed.load(Ordering::Relaxed) && !missing && !ctx.args.force_ai_tracker {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::UpToDate,
        )
        .with_before_after("synced", "synced")
        .with_note("Repo HEAD unchanged and binaries/extension present");
    }
    if ctx.dry_run {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Available,
        )
        .with_before_after("stale/forced", "rebuilt");
    }
    let mut env = ctx.env.clone();
    let cargo = ctx.hp.cargo_bin.join("cargo");
    if cargo.exists() {
        env.insert("CARGO".to_string(), cargo.to_string_lossy().to_string());
    }
    let sh_s = install_sh.to_string_lossy().to_string();
    let res = ctx.run_with_env(&["bash", &sh_s], &env, Some(&ctx.hp.ai_tracker_repo), 600.0);
    if res.code != 0 {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Failed,
        )
        .with_error(snip(&res.stderr, 200));
    }
    TaskResult::new(
        "ai-tracker",
        "code",
        "AI Tracker (CLI + GNOME ext)",
        Status::Updated,
    )
    .with_before_after("old", "rebuilt")
}
