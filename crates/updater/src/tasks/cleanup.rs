use crate::cleaner::{apparent_size_bytes, newest_mtime_age_days, path_age_days};
use crate::ctx::{RunContext, snip};
use crate::model::{
    CLAUDE_BUILD_SCRATCH_PREFIXES, DOWNLOADS_INSTALLER_EXTS, EPHEMERAL_CONTAINER_PREFIXES,
    PROTECTED_CONTAINER_NAMES, Status, TaskResult, VAR_TMP_SAFE_PREFIXES, fmt_bytes,
    parse_version_tuple,
};
use crate::paths::{HostPaths, discover_uv_bin};
use crate::sys::{
    current_uid, io_join, kernel_release, matching_running_processes, snapshot_disk,
    sync_filesystems,
};
use rayon::prelude::*;
use rustix::fs::statvfs;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const GIB: u64 = 1024 * 1024 * 1024;

fn resolve_worktree_gitdir(wt_dir: &Path) -> Option<PathBuf> {
    let gitf = wt_dir.join(".git");
    if gitf.is_symlink() || !gitf.is_file() {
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
        fs::canonicalize(wt_dir.join(p)).ok().or_else(|| Some(wt_dir.join(p)))
    }
}

#[derive(Debug, Clone)]
struct WorktreeEntry {
    path: PathBuf,
    locked: bool,
    head: Option<String>,
}

fn parse_worktree_list(ctx: &RunContext, repo: &Path) -> Vec<WorktreeEntry> {
    let repo_s = repo.to_string_lossy().to_string();
    let p = ctx.run(&["git", "-C", &repo_s, "worktree", "list", "--porcelain"], 30.0);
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

fn existing_merge_refs(repo: &Path) -> Vec<&'static str> {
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

/// Compute the exact reachable ancestor commit set of `merge_refs` in ONE `git rev-list` call,
/// eliminating 100+ redundant `git merge-base --is-ancestor` subprocesses per repo!
fn compute_ancestor_set(ctx: &RunContext, repo: &Path, merge_refs: &[&str]) -> Option<HashSet<String>> {
    let repo_s = repo.to_string_lossy().to_string();
    let mut argv = vec!["git", "-C", &repo_s, "rev-list"];
    argv.extend_from_slice(merge_refs);
    let out = ctx.run(&argv, 20.0);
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
fn check_worktree_5_gates(
    ctx: &RunContext,
    wt_path: &Path,
    main_repo: &Path,
    allowed_roots: &[PathBuf],
    locked_paths: &HashSet<PathBuf>,
    known_head: Option<&str>,
    merge_refs: &[&str],
    ancestor_set: Option<&HashSet<String>>,
) -> (&'static str, String) {
    let real = match ctx.cleaner.assert_safe(wt_path, allowed_roots, false, true) {
        Ok((r, _)) => r,
        Err(e) => return ("protected", e.0),
    };
    if locked_paths.contains(&real) {
        return ("locked", "worktree is locked".to_string());
    }
    let real_s = real.to_string_lossy().to_string();
    let st = ctx.run(
        &["git", "-C", &real_s, "status", "--porcelain", "--untracked-files=normal"],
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
        let head = ctx.run(&["git", "-C", &real_s, "rev-parse", "HEAD"], 10.0);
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
            ctx.run(
                &["git", "-C", &main_s, "merge-base", "--is-ancestor", &wt_sha, r],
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

// ---------------------------------------------------------------------------
// 1. clean-system (Tier 1 safe)
// ---------------------------------------------------------------------------

pub fn task_cleanup_system_caches(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut reclaimed = 0u64;
    let mut user_work_done = false;

    let user_dnf_cache = ctx.hp.cache.join("libdnf5");
    if user_dnf_cache.is_dir() && !user_dnf_cache.is_symlink() {
        let children: Vec<PathBuf> = fs::read_dir(&user_dnf_cache)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        let ud_sz: u64 = if ctx.dry_run {
            children
                .par_iter()
                .map(|c| {
                    ctx.cleaner
                        .safe_delete(c, std::slice::from_ref(&user_dnf_cache), false, false, false)
                        .map(|(ok, sz, _)| if ok { sz } else { 0 })
                        .unwrap_or(0)
                })
                .sum()
        } else {
            let mut s = 0u64;
            for c in children {
                if let Ok((true, sz, _)) =
                    ctx.cleaner
                        .safe_delete(&c, std::slice::from_ref(&user_dnf_cache), false, false, false)
                {
                    s = s.saturating_add(sz);
                }
            }
            s
        };
        if ud_sz > 0 {
            reclaimed = reclaimed.saturating_add(ud_sz);
            user_work_done = true;
            notes.push(format!("~/.cache/libdnf5: {}", fmt_bytes(ud_sz)));
        }
    }

    if ctx.which("flatpak").is_some() {
        if ctx.dry_run {
            notes.push("Would run: flatpak uninstall --user --unused -y".to_string());
        } else {
            let r_fu = ctx.run(
                &["flatpak", "uninstall", "--user", "--unused", "-y", "--noninteractive"],
                180.0,
            );
            if r_fu.code != 0 {
                errors.push(format!(
                    "flatpak uninstall --user --unused failed: {}",
                    snip(&r_fu.stderr, 120)
                ));
            } else {
                if !format!("{}{}", r_fu.stdout, r_fu.stderr)
                    .to_ascii_lowercase()
                    .contains("nothing unused")
                {
                    user_work_done = true;
                }
                notes.push("Pruned unused user Flatpak runtimes".to_string());
            }
        }
    }

    if ctx.dry_run {
        let ((libdnf_sz, d5_sz), (cd_sz, j_out)) = io_join(
            || {
                io_join(
                    || {
                        let p = Path::new("/var/cache/libdnf5");
                        if p.is_dir() { apparent_size_bytes(p) } else { 0 }
                    },
                    || {
                        let p = Path::new("/var/cache/dnf5daemon-server");
                        if p.is_dir()
                            && ctx
                                .run(&["systemctl", "is-active", "--quiet", "dnf5daemon-server.service"], 10.0)
                                .code
                                != 0
                        {
                            fs::read_dir(p)
                                .into_iter()
                                .flatten()
                                .flatten()
                                .map(|e| e.path())
                                .filter(|c| path_age_days(c) >= 7.0)
                                .map(|c| apparent_size_bytes(&c))
                                .sum()
                        } else {
                            0
                        }
                    },
                )
            },
            || {
                io_join(
                    || {
                        let p = Path::new("/var/lib/systemd/coredump");
                        if p.is_dir() {
                            fs::read_dir(p)
                                .into_iter()
                                .flatten()
                                .flatten()
                                .map(|e| e.path())
                                .filter(|c| path_age_days(c) >= 7.0)
                                .map(|c| apparent_size_bytes(&c))
                                .sum()
                        } else {
                            0
                        }
                    },
                    || ctx.run(&["journalctl", "--disk-usage"], 15.0),
                )
            },
        );
        if libdnf_sz > 0 {
            reclaimed = reclaimed.saturating_add(libdnf_sz);
            notes.push(format!("[dry-run] /var/cache/libdnf5: {}", fmt_bytes(libdnf_sz)));
        }
        if d5_sz > 0 {
            reclaimed = reclaimed.saturating_add(d5_sz);
            notes.push(format!(
                "[dry-run] /var/cache/dnf5daemon-server (>7d): {}",
                fmt_bytes(d5_sz)
            ));
        }
        if cd_sz > 0 {
            reclaimed = reclaimed.saturating_add(cd_sz);
            notes.push(format!(
                "[dry-run] /var/lib/systemd/coredump (>7d): {}",
                fmt_bytes(cd_sz)
            ));
        }
        if j_out.code == 0 {
            notes.push(format!(
                "[dry-run] journal vacuum -> 500M/14d ({})",
                j_out.stdout.trim()
            ));
        }
        notes.push("[dry-run] Would run fstrim -v / and /boot".to_string());
        return TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Available,
        )
        .with_sudo(true)
        .with_estimated(reclaimed)
        .with_notes(notes);
    }

    let mut priv_work_done = false;
    if ctx.sudo.is_available() {
        let r1 = ctx.run(&["sudo", "dnf5", "clean", "all"], 120.0);
        if r1.code != 0 {
            errors.push(format!("dnf5 clean all failed: {}", snip(&r1.stderr, 120)));
        } else {
            priv_work_done = true;
            notes.push("dnf5 clean all".to_string());
        }

        let d5d = PathBuf::from("/var/cache/dnf5daemon-server");
        if d5d.is_dir()
            && ctx
                .run(&["systemctl", "is-active", "--quiet", "dnf5daemon-server.service"], 10.0)
                .code
                != 0
        {
            let mut d5_reclaimed = 0u64;
            for child in fs::read_dir(&d5d).into_iter().flatten().flatten().map(|e| e.path()) {
                if path_age_days(&child) >= 7.0
                    && let Ok((true, sz, _)) =
                        ctx.cleaner
                            .safe_delete(&child, std::slice::from_ref(&d5d), false, false, true)
                {
                    d5_reclaimed = d5_reclaimed.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
            }
            if d5_reclaimed > 0 {
                priv_work_done = true;
                notes.push(format!(
                    "/var/cache/dnf5daemon-server (>7d): {}",
                    fmt_bytes(d5_reclaimed)
                ));
            }
        }

        let cd = PathBuf::from("/var/lib/systemd/coredump");
        if cd.is_dir() {
            let mut cd_sz = 0u64;
            for child in fs::read_dir(&cd).into_iter().flatten().flatten().map(|e| e.path()) {
                if path_age_days(&child) >= 7.0
                    && let Ok((true, sz, _)) =
                        ctx.cleaner
                            .safe_delete(&child, std::slice::from_ref(&cd), false, false, true)
                {
                    cd_sz = cd_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
            }
            if cd_sz > 0 {
                priv_work_done = true;
                notes.push(format!("coredumps (>7d): {}", fmt_bytes(cd_sz)));
            }
        }

        let jv = ctx.run(
            &["sudo", "journalctl", "--vacuum-size=500M", "--vacuum-time=14d"],
            120.0,
        );
        if jv.code != 0 {
            errors.push(format!("journalctl vacuum failed: {}", snip(&jv.stderr, 120)));
        } else {
            priv_work_done = true;
            notes.push("Vacuumed systemd journal to <=500M / 14d".to_string());
        }

        if ctx.which("flatpak").is_some() {
            let r_fs = ctx.run(
                &["sudo", "flatpak", "uninstall", "--system", "--unused", "-y", "--noninteractive"],
                180.0,
            );
            if r_fs.code != 0 {
                errors.push(format!(
                    "flatpak uninstall --system --unused failed: {}",
                    snip(&r_fs.stderr, 120)
                ));
            } else {
                priv_work_done = true;
                notes.push("Pruned unused system Flatpak runtimes".to_string());
            }
        }

        for mp in ["/", "/boot"] {
            if Path::new(mp).is_dir() {
                let tr = ctx.run(&["sudo", "fstrim", "-v", mp], 300.0);
                if tr.code != 0 {
                    errors.push(format!("fstrim {mp} failed: {}", snip(&tr.stderr, 120)));
                } else if !tr.stdout.trim().is_empty() {
                    priv_work_done = true;
                    notes.push(format!("fstrim {mp}: {}", tr.stdout.trim()));
                }
            }
        }
    } else {
        ctx.sudo.add_manual_command(
            "sudo dnf5 clean all && sudo journalctl --vacuum-size=500M --vacuum-time=14d && sudo flatpak uninstall --system --unused -y && sudo fstrim -v / && sudo fstrim -v /boot",
        );
        notes.push("Privileged system cleanups skipped (no sudo)".to_string());
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Failed,
        )
        .with_sudo(true)
        .with_reclaimed(reclaimed)
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    if !ctx.sudo.is_available() && !user_work_done {
        return TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Skipped,
        )
        .with_sudo(true)
        .with_notes(notes);
    }
    TaskResult::new(
        "clean-system",
        "cleanup-safe",
        "System caches, journal, Flatpak unused & TRIM",
        if priv_work_done || user_work_done {
            Status::Cleaned
        } else {
            Status::UpToDate
        },
    )
    .with_sudo(true)
    .with_reclaimed(reclaimed)
    .with_notes(notes)
}

// ---------------------------------------------------------------------------
// 2. clean-podman (Tiers 1–3)
// ---------------------------------------------------------------------------

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn task_cleanup_podman(ctx: &RunContext) -> TaskResult {
    if ctx.which("podman").is_none() {
        return TaskResult::new(
            "clean-podman",
            "cleanup-safe",
            "Podman images, containers & volumes",
            Status::Skipped,
        )
        .with_note("podman not installed");
    }
    let level = ctx.args.cleanup.as_str();
    let layer = format!("cleanup-{level}");
    let rank = ctx.args.cleanup.rank();
    let mut notes = Vec::new();
    let mut errors = Vec::new();

    // Run read-only Podman inspection queries in parallel on OS threads!
    // Uses `podman images --format json` directly instead of slow `podman system df` (~5.5s faster!).
    let ((ps_p, vol_p), (dang_vol_p, (dang_imgs_p, all_imgs_p))) = io_join(
        || {
            io_join(
                || ctx.run(&["podman", "ps", "-a", "--format", "json"], 30.0),
                || ctx.run(&["podman", "volume", "ls", "--format", "json"], 30.0),
            )
        },
        || {
            io_join(
                || {
                    ctx.run(
                        &[
                            "podman",
                            "volume",
                            "ls",
                            "--filter",
                            "dangling=true",
                            "--format",
                            "{{.Name}}",
                        ],
                        30.0,
                    )
                },
                || {
                    io_join(
                        || {
                            ctx.run(
                                &["podman", "images", "-a", "--filter", "dangling=true", "-q"],
                                30.0,
                            )
                        },
                        || ctx.run(&["podman", "images", "-a", "--format", "json"], 30.0),
                    )
                },
            )
        },
    );

    if ps_p.code != 0 {
        return TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            Status::Failed,
        )
        .with_error(format!("podman ps failed: {}", snip(&ps_p.stderr, 160)));
    }
    let containers: Vec<serde_json::Value> = serde_json::from_str(&ps_p.stdout).unwrap_or_default();
    let mut ephemeral_cids = Vec::new();
    let mut protected_mounts = HashSet::new();
    let mut protected_images = HashSet::new();

    for c in &containers {
        let cid = c.get("Id").and_then(|v| v.as_str()).unwrap_or("");
        let names: Vec<&str> = c
            .get("Names")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        let state = c
            .get("State")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let img_id = c.get("ImageID").and_then(|v| v.as_str()).unwrap_or("");
        let is_running = state == "running";
        let is_protected_name = names
            .iter()
            .any(|n| PROTECTED_CONTAINER_NAMES.contains(n));
        let is_ephemeral = !is_running
            && !is_protected_name
            && names.iter().any(|n| {
                EPHEMERAL_CONTAINER_PREFIXES
                    .iter()
                    .any(|p| n.starts_with(p))
            });
        if is_ephemeral {
            ephemeral_cids.push(cid.to_string());
        } else {
            if !img_id.is_empty() {
                protected_images.insert(img_id.to_string());
            }
            if let Some(mounts) = c.get("Mounts").and_then(|v| v.as_array()) {
                for m in mounts {
                    if let Some(s) = m.as_str() {
                        protected_mounts.insert(s.to_string());
                    }
                }
            }
        }
    }

    let volumes: Vec<serde_json::Value> = if vol_p.code == 0 {
        serde_json::from_str(&vol_p.stdout).unwrap_or_default()
    } else {
        Vec::new()
    };
    let dangling_vols: HashSet<String> = dang_vol_p
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut anon_dangling_vols: Vec<String> = volumes
        .iter()
        .filter_map(|v| {
            let vname = v.get("Name")?.as_str()?;
            if !is_hex64(vname) {
                return None;
            }
            if let Some(anon) = v.get("Anonymous")
                && anon.as_bool() != Some(true)
            {
                return None;
            }
            if dangling_vols.contains(vname) && !protected_mounts.contains(vname) {
                return Some(vname.to_string());
            }
            None
        })
        .collect();
    anon_dangling_vols.sort();

    let dang_imgs: Vec<String> = dang_imgs_p
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();

    let all_imgs: Vec<serde_json::Value> = if all_imgs_p.code == 0 {
        serde_json::from_str(&all_imgs_p.stdout).unwrap_or_default()
    } else {
        Vec::new()
    };
    let dang_set: HashSet<&str> = dang_imgs.iter().map(String::as_str).collect();
    let mut dang_est = 0u64;
    let mut deep_img_ids = Vec::new();
    let mut deep_img_est = 0u64;

    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let age_cutoff = (now_s - ctx.args.podman_image_age * 86400.0) as i64;
    const EPHEM_REPOS: &[&str] = &[
        "localhost/standin",
        "localhost/ci-local/",
        "localhost/sigtunnel-api-rust-test",
        "localhost/sigtunnel-api-buildtime",
        "localhost/mytakes-api-ci",
        "localhost/lab-",
    ];
    for im in &all_imgs {
        let iid = im.get("Id").and_then(|v| v.as_str()).unwrap_or("");
        if iid.is_empty() || protected_images.contains(iid) {
            continue;
        }
        let sz = im
            .get("VirtualSize")
            .or_else(|| im.get("Size"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let names: Vec<&str> = im
            .get("Names")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        if names.is_empty()
            || dang_set.contains(iid)
            || dang_set.contains(&iid[..iid.len().min(12)])
        {
            dang_est = dang_est.saturating_add(sz);
            continue;
        }
        if rank >= 2 {
            let created = im.get("Created").and_then(|v| v.as_i64()).unwrap_or(0);
            let is_ephem_tag = names
                .iter()
                .any(|n| EPHEM_REPOS.iter().any(|p| n.starts_with(p)));
            if rank >= 3 || is_ephem_tag || (created > 0 && created < age_cutoff) {
                deep_img_ids.push(iid.to_string());
                deep_img_est = deep_img_est.saturating_add(sz);
            }
        }
    }

    let est_bytes = if rank >= 2 {
        dang_est.saturating_add(deep_img_est)
    } else {
        dang_est
    };

    if ctx.dry_run {
        notes.push(format!(
            "Ephemeral exited containers to remove: {} (protected: {})",
            ephemeral_cids.len(),
            containers.len().saturating_sub(ephemeral_cids.len())
        ));
        notes.push(format!("Dangling images/layers to prune: {}", dang_imgs.len()));
        notes.push(format!(
            "Unused anonymous (64-hex) volumes to remove: {} (named volumes protected)",
            anon_dangling_vols.len()
        ));
        if rank >= 2 {
            notes.push(format!(
                "[tier={level}] Unused tagged/CI images to remove: {} + builder prune -af",
                deep_img_ids.len()
            ));
        }
        let any_work = !ephemeral_cids.is_empty()
            || !dang_imgs.is_empty()
            || !anon_dangling_vols.is_empty()
            || !deep_img_ids.is_empty();
        return TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            if any_work { Status::Available } else { Status::UpToDate },
        )
        .with_estimated(est_bytes)
        .with_notes(notes);
    }

    let avail_before = statvfs("/")
        .map(|s| s.f_bavail.saturating_mul(s.f_frsize))
        .unwrap_or(0);

    if !ephemeral_cids.is_empty() {
        let mut argv = vec!["podman", "rm", "-f", "--"];
        argv.extend(ephemeral_cids.iter().map(String::as_str));
        let r = ctx.run(&argv, 120.0);
        if r.code != 0 {
            errors.push(format!("podman rm failed: {}", snip(&r.stderr, 120)));
        } else {
            notes.push(format!("Removed {} ephemeral exited container(s)", ephemeral_cids.len()));
        }
    }
    if !dang_imgs.is_empty() {
        let r = ctx.run(&["podman", "image", "prune", "-f"], 600.0);
        if r.code != 0 {
            errors.push(format!("podman image prune failed: {}", snip(&r.stderr, 120)));
        } else {
            notes.push(format!("Pruned {} dangling image/layer(s)", dang_imgs.len()));
        }
    }
    if rank == 2 && !deep_img_ids.is_empty() {
        for chunk in deep_img_ids.chunks(50) {
            let mut argv = vec!["podman", "rmi", "--"];
            argv.extend(chunk.iter().map(String::as_str));
            let r = ctx.run(&argv, 300.0);
            if r.code != 0 {
                ctx.console.debug(&format!("podman rmi chunk partial: {}", snip(&r.stderr, 140)));
            }
        }
        let r_p2 = ctx.run(&["podman", "image", "prune", "-f"], 600.0);
        if r_p2.code != 0 {
            errors.push(format!("podman follow-up prune failed: {}", snip(&r_p2.stderr, 120)));
        }
        notes.push(format!(
            "Cleaned unused CI/aged tagged images ({} targeted)",
            deep_img_ids.len()
        ));
    } else if rank >= 3 {
        let r = ctx.run(&["podman", "image", "prune", "-af"], 600.0);
        if r.code != 0 {
            errors.push(format!("podman image prune -af failed: {}", snip(&r.stderr, 120)));
        } else {
            notes.push("Pruned all unused tagged & dangling images (protected container images kept)".to_string());
        }
    }

    if rank >= 2 {
        let r_b = ctx.run(&["podman", "builder", "prune", "-af"], 300.0);
        if r_b.code != 0
            && format!("{}{}", r_b.stderr, r_b.stdout)
                .to_ascii_lowercase()
                .contains("in use by a container")
        {
            let r_fb = ctx.run(&["podman", "builder", "prune", "-f"], 300.0);
            if r_fb.code == 0 {
                notes.push("Pruned unused Podman builder cache (protected container layers kept)".to_string());
            } else {
                errors.push(format!("podman builder prune -f failed: {}", snip(&r_fb.stderr, 120)));
            }
        } else if r_b.code != 0 {
            errors.push(format!("podman builder prune -af failed: {}", snip(&r_b.stderr, 120)));
        } else {
            notes.push("Pruned all Podman builder cache".to_string());
        }
    } else {
        let r_b = ctx.run(&["podman", "builder", "prune", "-f", "--filter", "until=168h"], 300.0);
        if r_b.code != 0 {
            errors.push(format!("podman builder prune failed: {}", snip(&r_b.stderr, 120)));
        } else {
            notes.push("Pruned Podman builder cache (>7d)".to_string());
        }
    }

    if !anon_dangling_vols.is_empty() {
        let mut v_err = false;
        for chunk in anon_dangling_vols.chunks(50) {
            let mut argv = vec!["podman", "volume", "rm", "--"];
            argv.extend(chunk.iter().map(String::as_str));
            let r_v = ctx.run(&argv, 180.0);
            if r_v.code != 0 {
                v_err = true;
                errors.push(format!("podman volume rm failed: {}", snip(&r_v.stderr, 120)));
            }
        }
        if !v_err {
            notes.push(format!(
                "Removed {} unused anonymous volume(s)",
                anon_dangling_vols.len()
            ));
        }
    }

    sync_filesystems();
    let avail_after = statvfs("/")
        .map(|s| s.f_bavail.saturating_mul(s.f_frsize))
        .unwrap_or(0);
    let reclaimed = avail_after.saturating_sub(avail_before);

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-podman",
            &layer,
            "Podman images, containers & volumes",
            Status::Failed,
        )
        .with_reclaimed(reclaimed)
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let has_notes = !notes.is_empty();
    TaskResult::new(
        "clean-podman",
        &layer,
        "Podman images, containers & volumes",
        if has_notes { Status::Cleaned } else { Status::UpToDate },
    )
    .with_reclaimed(reclaimed)
    .with_notes(if has_notes {
        notes
    } else {
        vec!["Podman storage already clean".to_string()]
    })
}

// ---------------------------------------------------------------------------
// 3. clean-versions (Tier 1 safe)
// ---------------------------------------------------------------------------

fn collect_pyvenv_cfgs(root: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth > max_depth || !root.is_dir() || root.is_symlink() {
        return;
    }
    let cfg = root.join("pyvenv.cfg");
    if cfg.is_file() {
        out.push(cfg);
    }
    if depth == max_depth {
        return;
    }
    if let Ok(entries) = fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && !p.is_symlink() {
                let name = e.file_name();
                let ns = name.to_string_lossy();
                if matches!(ns.as_ref(), ".git" | "node_modules" | "target" | "iphone-backup" | "pi-backups") {
                    continue;
                }
                collect_pyvenv_cfgs(&p, depth + 1, max_depth, out);
            }
        }
    }
}

pub fn task_cleanup_versioned_tools(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut reclaimed = 0u64;

    // 1. Claude Code versions (keep active + 1 newest rollback)
    let cv_dir = &ctx.hp.claude_versions;
    let claude_bin = ctx.hp.local_bin.join("claude");
    if cv_dir.is_dir() && !cv_dir.is_symlink() && claude_bin.exists()
        && let Ok(active_ver) = fs::canonicalize(&claude_bin)
    {
        let mut others: Vec<(Vec<u64>, i64, PathBuf)> = fs::read_dir(cv_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && !p.is_symlink() && fs::canonicalize(p).ok().as_ref() != Some(&active_ver))
            .map(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                let mt = fs::metadata(&p).map(|m| m.mtime()).unwrap_or(0);
                (parse_version_tuple(&name), mt, p)
            })
            .collect();
        others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, old) in others.into_iter().skip(1) {
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&old, std::slice::from_ref(cv_dir), false, false, false)
            {
                reclaimed = reclaimed.saturating_add(sz);
                let n = old.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                notes.push(format!("claude old version {n} ({})", fmt_bytes(sz)));
            }
        }
    }

    // 2. Claude Desktop setup staging
    let cds = &ctx.hp.claude_desktop_setup;
    if cds.is_dir() && !cds.is_symlink() {
        let inst = ctx.run(
            &["rpm", "-q", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", "claude-desktop"],
            15.0,
        );
        if inst.code == 0 && !inst.stdout.trim().is_empty() {
            let inst_nvra = inst.stdout.trim();
            for rel_junk in ["data", "control", "data.tar.xz", "control.tar.xz"] {
                let p = cds.join(rel_junk);
                if p.exists() && !p.is_symlink()
                    && let Ok((true, sz, _)) =
                        ctx.cleaner
                            .safe_delete(&p, std::slice::from_ref(cds), false, false, false)
                {
                    reclaimed = reclaimed.saturating_add(sz);
                    notes.push(format!("claude-desktop-setup/{rel_junk} ({})", fmt_bytes(sz)));
                }
            }
            for e in fs::read_dir(cds).into_iter().flatten().flatten() {
                let deb = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if !deb.is_symlink() && name.starts_with("claude-desktop_") && name.ends_with(".deb")
                    && let Ok((true, sz, _)) =
                        ctx.cleaner
                            .safe_delete(&deb, std::slice::from_ref(cds), false, false, false)
                {
                    reclaimed = reclaimed.saturating_add(sz);
                    notes.push(format!("superseded {name} ({})", fmt_bytes(sz)));
                }
            }
            let rpm_dir = cds.join("rpmbuild").join("RPMS").join("x86_64");
            if rpm_dir.is_dir() && !rpm_dir.is_symlink() {
                let keep_rpm = format!("{inst_nvra}.rpm");
                for e in fs::read_dir(&rpm_dir).into_iter().flatten().flatten() {
                    let rpm_f = e.path();
                    let name = e.file_name().to_string_lossy().to_string();
                    if !rpm_f.is_symlink()
                        && name.starts_with("claude-desktop-")
                        && name.ends_with(".rpm")
                        && name != keep_rpm
                        && let Ok((true, sz, _)) =
                            ctx.cleaner
                                .safe_delete(&rpm_f, std::slice::from_ref(cds), false, false, false)
                    {
                        reclaimed = reclaimed.saturating_add(sz);
                        notes.push(format!("superseded {name} ({})", fmt_bytes(sz)));
                    }
                }
            }
        }
    }

    // 3. AWS CLI v2 superseded versions
    let aws_v2 = ctx.hp.local_share.join("aws-cli").join("v2");
    let aws_cur = aws_v2.join("current");
    if aws_v2.is_dir() && !aws_v2.is_symlink() && aws_cur.is_symlink()
        && let Ok(cur_real) = fs::canonicalize(&aws_cur)
    {
        let mut vers: Vec<(Vec<u64>, PathBuf)> = fs::read_dir(&aws_v2)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.is_symlink() && fs::canonicalize(p).ok().as_ref() != Some(&cur_real))
            .map(|p| {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
                (parse_version_tuple(&n), p)
            })
            .collect();
        vers.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, old) in vers.into_iter().skip(1) {
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&old, std::slice::from_ref(&aws_v2), false, false, false)
            {
                reclaimed = reclaimed.saturating_add(sz);
                let n = old.file_name().and_then(|s| s.to_str()).unwrap_or("?");
                notes.push(format!("aws-cli old v2/{n} ({})", fmt_bytes(sz)));
            }
        }
    }

    // 4. UV Python superseded patch dirs not symlinked and not referenced in any pyvenv.cfg
    let uv_py = &ctx.hp.uv_python;
    if uv_py.is_dir() && !uv_py.is_symlink() {
        let mut referenced: HashSet<PathBuf> = HashSet::new();
        let mut cands: Vec<(String, PathBuf, PathBuf)> = Vec::new();
        for e in fs::read_dir(uv_py).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_symlink() {
                if let Ok(r) = fs::canonicalize(&p) {
                    referenced.insert(r);
                }
            } else if p.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Ok(r) = fs::canonicalize(&p) {
                    cands.push((name, p, r));
                }
            }
        }
        let mut cfgs = Vec::new();
        collect_pyvenv_cfgs(&ctx.hp.workspace, 0, 4, &mut cfgs);
        collect_pyvenv_cfgs(&ctx.hp.local_share.join("uv").join("tools"), 0, 3, &mut cfgs);
        let ref_from_cfgs: Vec<PathBuf> = cfgs
            .par_iter()
            .flat_map_iter(|cfg| {
                let txt = fs::read_to_string(cfg).unwrap_or_default();
                cands
                    .iter()
                    .filter(|(name, _, _)| txt.contains(name.as_str()))
                    .map(|(_, _, real)| real.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        for r in ref_from_cfgs {
            referenced.insert(r);
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, cand, real) in cands {
            if name.starts_with("cpython-") && !referenced.contains(&real)
                && let Ok((true, sz, _)) =
                    ctx.cleaner
                        .safe_delete(&cand, std::slice::from_ref(uv_py), false, false, false)
            {
                reclaimed = reclaimed.saturating_add(sz);
                notes.push(format!("uv superseded {name} ({})", fmt_bytes(sz)));
            }
        }
    }

    let has_notes = !notes.is_empty();
    let status = if has_notes {
        if ctx.dry_run { Status::Available } else { Status::Cleaned }
    } else {
        Status::UpToDate
    };
    TaskResult::new(
        "clean-versions",
        "cleanup-safe",
        "Superseded tool versions & staging",
        status,
    )
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if has_notes {
        notes
    } else {
        vec!["No superseded tool versions to prune".to_string()]
    })
}

// ---------------------------------------------------------------------------
// 4. clean-safe-caches (Tier 1 safe)
// ---------------------------------------------------------------------------

pub fn task_cleanup_safe_caches_and_tmp(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut reclaimed = 0u64;
    let uid = current_uid();

    // 1. Trash (handles symlinks safely without touching targets!)
    let mut trash_items: Vec<(PathBuf, PathBuf)> = Vec::new();
    for sub in ["files", "info"] {
        let tdir = ctx.hp.trash.join(sub);
        if tdir.is_dir() && !tdir.is_symlink() {
            for e in fs::read_dir(&tdir).into_iter().flatten().flatten() {
                trash_items.push((e.path(), tdir.clone()));
            }
        }
    }
    let trash_sz: u64 = if ctx.dry_run {
        trash_items
            .par_iter()
            .map(|(child, root)| {
                ctx.cleaner
                    .safe_delete(child, std::slice::from_ref(root), true, false, false)
                    .map(|(ok, sz, _)| if ok { sz } else { 0 })
                    .unwrap_or(0)
            })
            .sum()
    } else {
        let mut s = 0u64;
        for (child, root) in trash_items {
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&child, std::slice::from_ref(&root), true, false, false)
            {
                s = s.saturating_add(sz);
            }
        }
        s
    };
    if trash_sz > 0 {
        reclaimed = reclaimed.saturating_add(trash_sz);
        notes.push(format!("Trash emptied: {}", fmt_bytes(trash_sz)));
    }

    // 2. Owned /var/tmp ephemeral dirs > 7d (uses ctx.hp.var_tmp so tests never touch host /var/tmp)
    let var_tmp = ctx.hp.var_tmp.clone();
    if var_tmp.is_dir() {
        let mut vt_sz = 0u64;
        let mut entries: Vec<PathBuf> = fs::read_dir(&var_tmp)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for child in entries {
            let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if child.is_symlink() || !VAR_TMP_SAFE_PREFIXES.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let Ok(st) = fs::symlink_metadata(&child) else {
                continue;
            };
            if st.uid() != uid || newest_mtime_age_days(&child) < 7.0 {
                continue;
            }
            // FAIL-CLOSED: Any directory containing `.git` (worktree pointer, symlink, or full repo)
            // MUST pass full 5-gate verification; unresolved/unverifiable git metadata is KEPT & REPORTED,
            // NEVER silently deleted via `safe_delete`!
            let dot_git = child.join(".git");
            if child.is_dir() && (dot_git.exists() || dot_git.is_symlink()) {
                if !dot_git.is_file() || dot_git.is_symlink() {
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
                let wts = parse_worktree_list(ctx, &mr);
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
                    if ctx.run(&["git", "-C", &mr_s, "worktree", "remove", &ch_s], 120.0).code == 0 {
                        vt_sz = vt_sz.saturating_add(sz);
                        reclaimed = reclaimed.saturating_add(sz);
                    }
                }
                continue;
            }
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&child, std::slice::from_ref(&var_tmp), false, true, false)
            {
                vt_sz = vt_sz.saturating_add(sz);
                reclaimed = reclaimed.saturating_add(sz);
            }
        }
        if vt_sz > 0 {
            notes.push(format!("/var/tmp owned ephemeral (>7d): {}", fmt_bytes(vt_sz)));
        }
    }

    // 3. Allowlisted lossless ~/.cache & Electron/shader app caches
    let mut safe_cache_dirs = vec![
        ctx.hp.cache.join("thumbnails"),
        ctx.hp.cache.join("pip"),
        ctx.hp.cache.join("node-gyp"),
        ctx.hp.cache.join("gnome-software"),
        ctx.hp.cache.join("google-chrome-headless"),
        ctx.hp.cache.join("flatpak"),
        ctx.hp.cache.join("mesa_shader_cache"),
        ctx.hp.cache.join("mesa_shader_cache_db"),
        ctx.hp.cache.join("nvidia").join("GLCache"),
        ctx.hp.home.join(".codex").join(".tmp"),
        ctx.hp.home.join(".codex").join("cache"),
        ctx.hp.home.join(".npm").join("_npx"),
    ];
    for app_cfg in ["Claude", "Antigravity", "Code", "Signal", "Postman"] {
        let app_dir = ctx.hp.home.join(".config").join(app_cfg);
        if app_dir.is_dir() && !app_dir.is_symlink() {
            for sub in ["Cache", "CachedData", "Code Cache", "GPUCache", "DawnGraphiteCache", "DawnWebGPUCache"] {
                let cand = app_dir.join(sub);
                if cand.is_dir() && !cand.is_symlink() {
                    safe_cache_dirs.push(cand);
                }
            }
        }
    }
    let cr_dir = ctx.hp.cache.join("codex-runtimes");
    if cr_dir.is_dir() && !cr_dir.is_symlink() {
        for e in fs::read_dir(&cr_dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir()
                && !p.is_symlink()
                && e.file_name().to_string_lossy().starts_with("codex-runtime-install-")
            {
                safe_cache_dirs.push(p);
            }
        }
    }
    let gc_cache = ctx.hp.cache.join("google-chrome");
    if gc_cache.is_dir() && !gc_cache.is_symlink() {
        for e in fs::read_dir(&gc_cache).into_iter().flatten().flatten() {
            let prof = e.path();
            let pn = e.file_name().to_string_lossy().to_string();
            if prof.is_dir() && !prof.is_symlink() && (pn == "Default" || pn.starts_with("Profile ")) {
                for sub in ["Cache", "Code Cache", "GPUCache"] {
                    let cand = prof.join(sub);
                    if cand.is_dir() && !cand.is_symlink() {
                        safe_cache_dirs.push(cand);
                    }
                }
            }
        }
    }
    let moz_cache = ctx.hp.cache.join("mozilla").join("firefox");
    if moz_cache.is_dir() && !moz_cache.is_symlink() {
        for e in fs::read_dir(&moz_cache).into_iter().flatten().flatten() {
            let c2 = e.path().join("cache2");
            if c2.is_dir() && !c2.is_symlink() {
                safe_cache_dirs.push(c2);
            }
        }
    }

    let cache_items: Vec<(PathBuf, PathBuf)> = safe_cache_dirs
        .into_iter()
        .filter(|d| d.is_dir() && !d.is_symlink())
        .flat_map(|cdir| {
            fs::read_dir(&cdir)
                .into_iter()
                .flatten()
                .flatten()
                .map(move |e| (e.path(), cdir.clone()))
        })
        .collect();

    let cache_sz: u64 = if ctx.dry_run {
        cache_items
            .par_iter()
            .map(|(child, cdir)| {
                ctx.cleaner
                    .safe_delete(child, std::slice::from_ref(cdir), false, false, false)
                    .map(|(ok, sz, _)| if ok { sz } else { 0 })
                    .unwrap_or(0)
            })
            .sum()
    } else {
        let mut s = 0u64;
        for (child, cdir) in cache_items {
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&child, std::slice::from_ref(&cdir), false, false, false)
            {
                s = s.saturating_add(sz);
            }
        }
        s
    };
    if cache_sz > 0 {
        reclaimed = reclaimed.saturating_add(cache_sz);
        notes.push(format!("Safe user caches: {}", fmt_bytes(cache_sz)));
    }

    if !ctx.dry_run {
        if let Some(uv_bin) = discover_uv_bin(&ctx.hp) {
            let uv_s = uv_bin.to_string_lossy().to_string();
            let _ = ctx.run(&[&uv_s, "cache", "prune"], 120.0);
            notes.push("uv cache prune".to_string());
        }
        let repos = ctx.primary_git_repos();
        repos.par_iter().for_each(|repo| {
            let rs = repo.to_string_lossy().to_string();
            let _ = ctx.run(&["git", "-C", &rs, "worktree", "prune"], 30.0);
        });
        notes.push("Ran lossless git worktree prune across primary repos".to_string());
    }

    let has_work = reclaimed > 0 || (!ctx.dry_run && !notes.is_empty());
    let status = if has_work {
        if ctx.dry_run { Status::Available } else { Status::Cleaned }
    } else {
        Status::UpToDate
    };
    TaskResult::new(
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
    })
}

// ---------------------------------------------------------------------------
// 5. clean-deep (Tier 2 deep — parallelized across all CPU cores!)
// ---------------------------------------------------------------------------

fn find_workspace_cargo_tomls(hp: &HostPaths, max_depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !hp.workspace.is_dir() {
        return out;
    }
    walk_cargo_tomls(&hp.workspace, 0, max_depth, &mut out);
    out
}

fn walk_cargo_tomls(cur: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if depth >= 1 && cur.join("Cargo.toml").is_file() {
        out.push(cur.join("Cargo.toml"));
    }
    if depth >= max_depth {
        return;
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(cur)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            p.is_dir()
                && !p.is_symlink()
                && !matches!(
                    name,
                    ".git" | "node_modules" | "target" | "iphone-backup" | "pi-backups" | "lab-rust-migration"
                )
        })
        .collect();
    dirs.sort();
    for d in dirs {
        walk_cargo_tomls(&d, depth + 1, max_depth, out);
    }
}

fn is_brain_scratch_build_name(name: &str) -> bool {
    name == "target" || name.starts_with(".shared-target") || name.starts_with("cargo-target-")
}

pub fn task_cleanup_deep_builds_and_worktrees(ctx: &RunContext) -> TaskResult {
    if ctx.args.cleanup.rank() < 2 {
        return TaskResult::new(
            "clean-deep",
            "cleanup-deep",
            "Deep dev caches, build dirs & ephemeral worktrees",
            Status::Skipped,
        )
        .with_note(format!("Skipped (--cleanup {})", ctx.args.cleanup.as_str()));
    }

    let mut notes = Vec::new();
    let mut reclaimed = 0u64;
    let scratch_age = ctx.args.scratch_age;

    // 1. Clean+merged ephemeral & Workspace sibling Git worktrees (PARALLEL across repos & worktrees!)
    let mut ephemeral_wt_roots: Vec<PathBuf> = Vec::new();
    if ctx.hp.claude_run_tools_build.is_dir() && !ctx.hp.claude_run_tools_build.is_symlink() {
        ephemeral_wt_roots.push(ctx.hp.claude_run_tools_build.clone());
    }
    for e in fs::read_dir(&ctx.hp.cache).into_iter().flatten().flatten() {
        let p = e.path();
        let n = e.file_name().to_string_lossy().to_string();
        if p.is_dir() && !p.is_symlink() && (n.starts_with("task22-integration.") || n.starts_with("g1-")) {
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

    let mut wt_allowed_roots = ephemeral_wt_roots.clone();
    wt_allowed_roots.push(ctx.hp.workspace.clone());
    wt_allowed_roots.push(ctx.hp.sigtunnel.clone());

    let repos = ctx.primary_git_repos();
    // Parallel worktree discovery + single-pass DAG ancestor set per repo on OS threads!
    type RepoWorktreeBundle = (
        PathBuf,
        HashSet<PathBuf>,
        Vec<&'static str>,
        Option<HashSet<String>>,
        Vec<(PathBuf, Option<String>)>,
    );
    let repo_candidates: Vec<RepoWorktreeBundle> = {
        let q = Mutex::new(repos.iter());
        let out = Mutex::new(Vec::with_capacity(repos.len()));
        let nt = repos.len().clamp(1, 16);
        thread::scope(|s| {
            for _ in 0..nt {
                let q_ref = &q;
                let out_ref = &out;
                let cand_fn = &is_deep_wt_candidate;
                s.spawn(move || {
                    loop {
                        let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some(repo) = next else { break };
                        // Fast zero-spawn check: skip git worktree list if .git/worktrees doesn't exist!
                        let wt_dir = repo.join(".git").join("worktrees");
                        if !wt_dir.is_dir() {
                            continue;
                        }
                        let wts = parse_worktree_list(ctx, repo);
                        let mrefs = existing_merge_refs(repo);
                        let locked: HashSet<PathBuf> = wts
                            .iter()
                            .filter(|w| w.locked && w.path.exists())
                            .filter_map(|w| fs::canonicalize(&w.path).ok())
                            .collect();
                        let cands: Vec<(PathBuf, Option<String>)> = wts
                            .into_iter()
                            .skip(1)
                            .filter(|w| w.path.exists() && !w.path.is_symlink())
                            .filter_map(|w| fs::canonicalize(&w.path).ok().map(|r| (r, w.head)))
                            .filter(|(w_real, _)| cand_fn(w_real))
                            .collect();
                        let anc = if !cands.is_empty() {
                            compute_ancestor_set(ctx, repo, &mrefs)
                        } else {
                            None
                        };
                        out_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((repo.clone(), locked, mrefs, anc, cands));
                    }
                });
            }
        });
        out.into_inner().unwrap_or_default()
    };

    // Flatten and evaluate 5-Gate protocol across ALL candidate worktrees on OS threads (O(1) ancestor lookup!)
    type FlatCand<'a> = (
        &'a PathBuf,
        &'a HashSet<PathBuf>,
        &'a [&'static str],
        Option<&'a HashSet<String>>,
        &'a PathBuf,
        Option<&'a str>,
    );
    let flat_cands: Vec<FlatCand<'_>> = repo_candidates
        .iter()
        .flat_map(|(repo, locked, mrefs, anc, cands)| {
            cands.iter().map(move |(w, head)| {
                (repo, locked, mrefs.as_slice(), anc.as_ref(), w, head.as_deref())
            })
        })
        .collect();

    let evaluated: Vec<(&PathBuf, &PathBuf, &'static str, u64)> = {
        let q = Mutex::new(flat_cands.iter().copied());
        let out = Mutex::new(Vec::with_capacity(flat_cands.len()));
        let nt = flat_cands.len().clamp(1, 16);
        thread::scope(|s| {
            for _ in 0..nt {
                let q_ref = &q;
                let out_ref = &out;
                let allowed_ref = &wt_allowed_roots;
                s.spawn(move || {
                    loop {
                        let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some((repo, locked, mrefs, anc, w_real, head)) = next else {
                            break;
                        };
                        let (code, _reason) = check_worktree_5_gates(
                            ctx,
                            w_real,
                            repo,
                            allowed_ref,
                            locked,
                            head,
                            mrefs,
                            anc,
                        );
                        let sz = if code == "ok" {
                            apparent_size_bytes(w_real)
                        } else {
                            0
                        };
                        out_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((repo, w_real, code, sz));
                    }
                });
            }
        });
        out.into_inner().unwrap_or_default()
    };

    let mut wt_removed = 0usize;
    let mut wt_skipped_dirty = 0usize;
    let mut wt_reclaimed = 0u64;
    for (repo, w_real, code, sz) in evaluated {
        if code != "ok" {
            if code == "dirty" || code == "unmerged" {
                wt_skipped_dirty += 1;
            }
            continue;
        }
        if ctx.dry_run {
            wt_removed += 1;
            wt_reclaimed = wt_reclaimed.saturating_add(sz);
            reclaimed = reclaimed.saturating_add(sz);
        } else {
            let mrefs = existing_merge_refs(repo);
            let wts_live = parse_worktree_list(ctx, repo);
            let locked_live: HashSet<PathBuf> = wts_live
                .iter()
                .filter(|w| w.locked && w.path.exists())
                .filter_map(|w| fs::canonicalize(&w.path).ok())
                .collect();
            let (re_code, _) = check_worktree_5_gates(
                ctx,
                w_real,
                repo,
                &wt_allowed_roots,
                &locked_live,
                None,
                &mrefs,
                None,
            );
            if re_code != "ok" {
                wt_skipped_dirty += 1;
                continue;
            }
            let rs = repo.to_string_lossy().to_string();
            let ws = w_real.to_string_lossy().to_string();
            if ctx.run(&["git", "-C", &rs, "worktree", "remove", &ws], 180.0).code == 0 {
                wt_removed += 1;
                wt_reclaimed = wt_reclaimed.saturating_add(sz);
                reclaimed = reclaimed.saturating_add(sz);
            }
        }
    }

    // Orphaned Workspace worktree dirs (>7d): KEEP AND REPORT because missing parent gitdir
    // prevents verifying uncommitted changes or merge ancestry safely!
    let mut orphan_kept = 0usize;
    for (parent, prefixes) in [
        (&ctx.hp.workspace, &["sigtunnel-", ".task22-"][..]),
        (&ctx.hp.sigtunnel, &[".lab-"][..]),
    ] {
        if !parent.is_dir() || parent.is_symlink() {
            continue;
        }
        let mut kids: Vec<PathBuf> = fs::read_dir(parent)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        kids.sort();
        for child in kids {
            let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if child.is_symlink() || !child.is_dir() || !prefixes.iter().any(|p| name.starts_with(p)) {
                continue;
            }
            if newest_mtime_age_days(&child) < 7.0 {
                continue;
            }
            if let Some(gd) = resolve_worktree_gitdir(&child) {
                let has_wt_comp = gd.components().any(|c| c.as_os_str() == "worktrees");
                if has_wt_comp && !gd.exists() {
                    orphan_kept += 1;
                }
            }
        }
    }
    if wt_removed > 0 || wt_skipped_dirty > 0 || orphan_kept > 0 {
        notes.push(format!(
            "Workspace & build worktrees: {wt_removed} clean+merged ({}), {orphan_kept} orphaned kept for review, {wt_skipped_dirty} dirty/unmerged protected",
            fmt_bytes(wt_reclaimed),
        ));
    }

    // 2. Non-worktree ephemeral build scratch inside Claude run-tools/build
    let rtb = &ctx.hp.claude_run_tools_build;
    if rtb.is_dir() && !rtb.is_symlink() {
        let candidates: Vec<PathBuf> = fs::read_dir(rtb)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|child| {
                let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
                !child.is_symlink()
                    && child.is_dir()
                    && !child.join(".git").exists()
                    && CLAUDE_BUILD_SCRATCH_PREFIXES.iter().any(|p| name.starts_with(p))
                    && newest_mtime_age_days(child) >= scratch_age
            })
            .collect();
        let (rtb_cnt, rtb_sz): (usize, u64) = if ctx.dry_run {
            candidates
                .par_iter()
                .map(|c| {
                    ctx.cleaner
                        .safe_delete(c, std::slice::from_ref(rtb), false, true, false)
                        .map(|(ok, sz, _)| if ok { (1usize, sz) } else { (0, 0) })
                        .unwrap_or((0, 0))
                })
                .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1.saturating_add(b.1)))
        } else {
            let mut cnt = 0usize;
            let mut sz_tot = 0u64;
            for c in candidates {
                if let Ok((true, sz, _)) =
                    ctx.cleaner
                        .safe_delete(&c, std::slice::from_ref(rtb), false, true, false)
                {
                    cnt += 1;
                    sz_tot = sz_tot.saturating_add(sz);
                }
            }
            (cnt, sz_tot)
        };
        if rtb_cnt > 0 {
            reclaimed = reclaimed.saturating_add(rtb_sz);
            notes.push(format!(
                "Claude run-tools/build scratch ({rtb_cnt} dirs): {}",
                fmt_bytes(rtb_sz)
            ));
        }
    }

    // 3. Old Antigravity brain/*/scratch Cargo target dirs ONLY (parallel across all conversations!)
    let brain_root = &ctx.hp.antigravity_brain;
    if brain_root.is_dir() && !brain_root.is_symlink() {
        let convs: Vec<PathBuf> = fs::read_dir(brain_root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| !p.is_symlink() && p.is_dir())
            .collect();
        let (brain_cnt, brain_sz, deferred_brain_cnt): (usize, u64, usize) = convs
            .par_iter()
            .map(|conv_dir| {
                let scratch = conv_dir.join("scratch");
                if !scratch.is_dir() || scratch.is_symlink() {
                    return (0usize, 0u64, 0usize);
                }
                let conv_age = newest_mtime_age_days(conv_dir);
                let mut l_cnt = 0usize;
                let mut l_sz = 0u64;
                let mut l_def = 0usize;
                for e in fs::read_dir(&scratch).into_iter().flatten().flatten() {
                    let child = e.path();
                    let name = e.file_name().to_string_lossy().to_string();
                    if child.is_symlink() || !child.is_dir() || !is_brain_scratch_build_name(&name) {
                        continue;
                    }
                    let age = newest_mtime_age_days(&child);
                    if conv_age < scratch_age.min(3.0) || age < scratch_age {
                        l_def += 1;
                        continue;
                    }
                    if let Ok((true, sz, _)) =
                        ctx.cleaner
                            .safe_delete(&child, std::slice::from_ref(&scratch), false, true, false)
                    {
                        l_sz = l_sz.saturating_add(sz);
                        l_cnt += 1;
                    }
                }
                (l_cnt, l_sz, l_def)
            })
            .reduce(
                || (0, 0, 0),
                |a, b| (a.0 + b.0, a.1.saturating_add(b.1), a.2 + b.2),
            );
        reclaimed = reclaimed.saturating_add(brain_sz);
        if brain_cnt > 0 {
            notes.push(format!(
                "Antigravity brain/*/scratch Cargo targets ({brain_cnt}): {}",
                fmt_bytes(brain_sz)
            ));
        }
        if deferred_brain_cnt > 0 {
            notes.push(format!(
                "Deferred {deferred_brain_cnt} recent brain/*/scratch Cargo target dir(s) (<{scratch_age:.0}d; override with --scratch-age)"
            ));
        }
    }

    // Single /proc pass for ALL running-process guards (Java/Gradle, Buildah/Podman, Cargo/rustc)
    let procs_running =
        matching_running_processes(&["/java", "gradle", "buildah", "podman", "/cargo", "/rustc"]);
    let cargo_busy = procs_running[4] || procs_running[5];

    // 4. Workspace Rust target/ dirs & JS/Python caches
    let min_age = ctx.args.target_age;
    let target_cands: Vec<(PathBuf, PathBuf)> = if cargo_busy {
        Vec::new()
    } else {
        find_workspace_cargo_tomls(&ctx.hp, 3)
            .into_iter()
            .filter_map(|ct| {
                let parent = ct.parent()?.to_path_buf();
                let tdir = parent.join("target");
                (tdir.is_dir() && !tdir.is_symlink() && newest_mtime_age_days(&tdir) >= min_age)
                    .then_some((tdir, parent))
            })
            .collect()
    };
    let (tgt_cnt, tgt_sz): (usize, u64) = if ctx.dry_run {
        target_cands
            .par_iter()
            .map(|(tdir, parent)| {
                ctx.cleaner
                    .safe_delete(tdir, std::slice::from_ref(parent), false, false, false)
                    .map(|(ok, sz, _)| if ok { (1usize, sz) } else { (0, 0) })
                    .unwrap_or((0, 0))
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1.saturating_add(b.1)))
    } else {
        let mut cnt = 0usize;
        let mut sz_tot = 0u64;
        for (tdir, parent) in target_cands {
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&tdir, std::slice::from_ref(&parent), false, false, false)
            {
                cnt += 1;
                sz_tot = sz_tot.saturating_add(sz);
            }
        }
        (cnt, sz_tot)
    };
    if tgt_cnt > 0 {
        reclaimed = reclaimed.saturating_add(tgt_sz);
        notes.push(format!(
            "Workspace Rust target/ ({tgt_cnt} dirs, >={min_age:.0}d): {}",
            fmt_bytes(tgt_sz)
        ));
    }

    let mut ws_cache_sz = 0u64;
    for cpath in [ctx.hp.sigtunnel.join(".pytest_cache"), ctx.hp.sigtunnel.join(".ruff_cache")] {
        if cpath.is_dir() && !cpath.is_symlink()
            && let Ok((true, sz, _)) = ctx.cleaner.safe_delete(
                &cpath,
                std::slice::from_ref(&ctx.hp.sigtunnel),
                false,
                false,
                false,
            )
        {
            ws_cache_sz = ws_cache_sz.saturating_add(sz);
            reclaimed = reclaimed.saturating_add(sz);
        }
    }
    for e in fs::read_dir(&ctx.hp.sigtunnel).into_iter().flatten().flatten() {
        let nm = e.path().join("node_modules");
        let nm_cache = nm.join(".cache");
        if nm_cache.is_dir() && !nm_cache.is_symlink()
            && let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&nm_cache, std::slice::from_ref(&nm), false, false, false)
        {
            ws_cache_sz = ws_cache_sz.saturating_add(sz);
            reclaimed = reclaimed.saturating_add(sz);
        }
    }
    if ws_cache_sz > 0 {
        notes.push(format!(
            "Workspace .pytest_cache/.ruff_cache/node_modules/.cache: {}",
            fmt_bytes(ws_cache_sz)
        ));
    }

    // 5. Deep dev caches & ~/.tmp_* + buildah cache
    let mut deep_dirs: Vec<(PathBuf, bool)> = vec![
        (ctx.hp.cache.join("pre-commit"), false),
        (ctx.hp.cache.join("sigtunnel-ci"), false),
        (ctx.hp.cache.join("puppeteer"), false),
        (ctx.hp.cache.join("dotslash"), false),
        (ctx.hp.home.join(".tmp_op"), true),
        (ctx.hp.home.join(".tmp_v2"), true),
        (ctx.hp.home.join(".t-audit"), true),
    ];
    if !cargo_busy {
        deep_dirs.push((ctx.hp.home.join(".cargo").join("registry").join("cache"), false));
        deep_dirs.push((ctx.hp.home.join(".cargo").join("registry").join("src"), false));
    }
    if !procs_running[0] && !procs_running[1] {
        deep_dirs.push((ctx.hp.home.join(".gradle").join("caches"), false));
    }
    let bcache = ctx.hp.var_tmp.join(format!("buildah-cache-{}", current_uid()));
    if bcache.is_dir()
        && !bcache.is_symlink()
        && newest_mtime_age_days(&bcache) >= 1.0
        && !procs_running[2]
        && !procs_running[3]
    {
        deep_dirs.push((bcache, true));
    }

    let deep_items: Vec<(PathBuf, PathBuf, bool)> = deep_dirs
        .into_iter()
        .filter(|(t, _)| {
            if !t.is_dir() || t.is_symlink() {
                return false;
            }
            let n = t.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if matches!(n, ".tmp_op" | ".tmp_v2" | ".t-audit") && newest_mtime_age_days(t) < 3.0 {
                return false;
            }
            true
        })
        .flat_map(|(target, allow_subuid)| {
            fs::read_dir(&target)
                .into_iter()
                .flatten()
                .flatten()
                .map(move |e| (e.path(), target.clone(), allow_subuid))
        })
        .collect();

    let dev_sz: u64 = if ctx.dry_run {
        deep_items
            .par_iter()
            .map(|(child, target, allow_subuid)| {
                ctx.cleaner
                    .safe_delete(child, std::slice::from_ref(target), false, *allow_subuid, false)
                    .map(|(ok, sz, _)| if ok { sz } else { 0 })
                    .unwrap_or(0)
            })
            .sum()
    } else {
        let mut s = 0u64;
        for (child, target, allow_subuid) in deep_items {
            if let Ok((true, sz, _)) = ctx.cleaner.safe_delete(
                &child,
                std::slice::from_ref(&target),
                false,
                allow_subuid,
                false,
            ) {
                s = s.saturating_add(sz);
            }
        }
        s
    };
    if dev_sz > 0 {
        reclaimed = reclaimed.saturating_add(dev_sz);
        notes.push(format!("Deep dev caches & ~/.tmp_* dirs: {}", fmt_bytes(dev_sz)));
    }

    let npm_bin = ctx.hp.local_bin.join("npm");
    if npm_bin.exists() && !ctx.dry_run {
        let npm_s = npm_bin.to_string_lossy().to_string();
        let _ = ctx.run(&[&npm_s, "cache", "clean", "--force"], 120.0);
        notes.push("npm cache clean --force".to_string());
    }

    let mut btrfs_balance_needed = false;
    if ctx.hp.var_tmp == std::path::Path::new("/var/tmp") {
        let snap = if ctx.dry_run {
            ctx.disk_snapshot_with_btrfs()
        } else {
            snapshot_disk(&ctx.env)
        };
        if let (Some(alloc), Some(used), Some(total), Some(unalloc)) = (
            snap.btrfs_allocated_bytes,
            snap.btrfs_used_bytes,
            snap.btrfs_total_bytes,
            snap.btrfs_unallocated_bytes,
        ) {
            let gap = alloc.saturating_sub(used);
            let unalloc_ratio = unalloc as f64 / total.max(1) as f64;
            if unalloc_ratio < 0.15 || gap > 200 * GIB {
                btrfs_balance_needed = true;
                if ctx.dry_run {
                    notes.push(format!(
                        "[dry-run] Would run filtered Btrfs balance (-dusage=10 -dlimit=20; gap={})",
                        fmt_bytes(gap)
                    ));
                } else if ctx.sudo.is_available() {
                    let bal = ctx.run(
                        &["sudo", "btrfs", "balance", "start", "-dusage=10", "-dlimit=20", "/"],
                        600.0,
                    );
                    if bal.code == 0 {
                        notes.push("Ran filtered Btrfs balance (-dusage=10 -dlimit=20)".to_string());
                    }
                }
            }
        }
    }

    let has_work = reclaimed > 0 || wt_removed > 0 || btrfs_balance_needed;
    let status = if has_work {
        if ctx.dry_run { Status::Available } else { Status::Cleaned }
    } else {
        Status::UpToDate
    };
    TaskResult::new(
        "clean-deep",
        "cleanup-deep",
        "Deep dev caches, build dirs & ephemeral worktrees",
        status,
    )
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["No deep targets eligible".to_string()]
    })
}

// ---------------------------------------------------------------------------
// 6. clean-aggressive (Tier 3 opt-in)
// ---------------------------------------------------------------------------

pub fn task_cleanup_aggressive(ctx: &RunContext) -> TaskResult {
    if ctx.args.cleanup.rank() < 3 {
        return TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggressive reclamation (opt-in)",
            Status::Skipped,
        )
        .with_note(format!("Skipped (--cleanup {})", ctx.args.cleanup.as_str()));
    }

    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut reclaimed = 0u64;
    let scratch_age = ctx.args.scratch_age;

    // 1. lab-rust-migration HIDDEN scratch dirs ONLY
    let lrm = &ctx.hp.lab_rust_migration;
    if lrm.is_dir() && !lrm.is_symlink() {
        let mut lrm_sz = 0u64;
        let mut deferred_lrm_sz = 0u64;
        for hidden_name in [".tmp", ".preflight", ".review_snaps", ".stage_a", ".reviews"] {
            let cand = lrm.join(hidden_name);
            if !cand.is_dir() || cand.is_symlink() {
                continue;
            }
            if newest_mtime_age_days(&cand) < scratch_age {
                let sz_def = apparent_size_bytes(&cand);
                if sz_def >= GIB {
                    deferred_lrm_sz = deferred_lrm_sz.saturating_add(sz_def);
                }
                continue;
            }
            match ctx
                .cleaner
                .safe_delete(&cand, std::slice::from_ref(lrm), false, true, false)
            {
                Ok((true, sz, _)) => {
                    lrm_sz = lrm_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) => notes.push(format!("Skipped {hidden_name}: {e}")),
            }
        }
        if lrm_sz > 0 {
            notes.push(format!(
                "lab-rust-migration hidden scratch (evidence preserved): {}",
                fmt_bytes(lrm_sz)
            ));
        }
        if deferred_lrm_sz >= GIB {
            notes.push(format!(
                "Deferred recent lab-rust-migration scratch (<{scratch_age:.0}d): {} (override with --scratch-age)",
                fmt_bytes(deferred_lrm_sz)
            ));
        }
    }

    // 2. Old kernel pruning (keep >= 2 regular kernels + rescue; never remove running kernel)
    let mut kernels_prunable = false;
    let k_p = ctx.run(
        &["rpm", "-q", "kernel-core", "--qf", "%{VERSION}-%{RELEASE}.%{ARCH}\n"],
        15.0,
    );
    if k_p.code == 0 {
        let mut kernels: Vec<String> = k_p
            .stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        kernels.sort_by_key(|k| parse_version_tuple(k));
        let running_k = kernel_release();
        if kernels.len() > 2 && kernels[kernels.len() - 2..].iter().any(|k| k == &running_k) {
            let old_evrs: Vec<&str> = kernels[..kernels.len() - 2]
                .iter()
                .map(String::as_str)
                .filter(|k| *k != running_k)
                .collect();
            if !old_evrs.is_empty() {
                kernels_prunable = true;
                let mut explicit_pkgs: Vec<String> = Vec::new();
                for evr in &old_evrs {
                    for prefix in [
                        "kernel",
                        "kernel-core",
                        "kernel-modules",
                        "kernel-modules-core",
                        "kernel-modules-extra",
                        "kernel-devel",
                    ] {
                        let nevra = format!("{prefix}-{evr}");
                        if ctx.run(&["rpm", "-q", "--quiet", &nevra], 10.0).code == 0 {
                            explicit_pkgs.push(nevra);
                        }
                    }
                }
                if ctx.dry_run {
                    notes.push(format!(
                        "[dry-run] Would prune {} old kernel(s) ({} RPMs) keeping {:?}",
                        old_evrs.len(),
                        explicit_pkgs.len(),
                        &kernels[kernels.len() - 2..]
                    ));
                } else if ctx.sudo.is_available() {
                    if !explicit_pkgs.is_empty() {
                        let mut argv = vec!["sudo", "dnf5", "remove", "-y", "--"];
                        argv.extend(explicit_pkgs.iter().map(String::as_str));
                        let rm_k = ctx.run(&argv, 300.0);
                        if rm_k.code != 0 {
                            errors.push(format!(
                                "dnf5 old kernel removal failed: {}",
                                snip(&rm_k.stderr, 140)
                            ));
                        } else {
                            notes.push(format!(
                                "Pruned {} old kernel(s) (kept 2 + rescue)",
                                old_evrs.len()
                            ));
                        }
                    }
                } else if !explicit_pkgs.is_empty() {
                    ctx.sudo.add_manual_command(format!(
                        "sudo dnf5 remove -y -- {}",
                        explicit_pkgs.join(" ")
                    ));
                    notes.push("Old kernel pruning skipped (no sudo)".to_string());
                }
            }
        }
    }

    // 3. Installer-only Downloads pruning (>30d, strictly {.rpm, .deb, .AppImage, .iso})
    let dl = &ctx.hp.downloads;
    if dl.is_dir() && !dl.is_symlink() {
        let mut dl_sz = 0u64;
        let mut dl_cnt = 0usize;
        let mut items: Vec<PathBuf> = fs::read_dir(dl)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        items.sort();
        for item in items {
            if !item.is_file() || item.is_symlink() {
                continue;
            }
            let ext = item
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !DOWNLOADS_INSTALLER_EXTS.contains(&ext.as_str()) {
                continue;
            }
            if path_age_days(&item) < 30.0 {
                continue;
            }
            if let Ok((true, sz, _)) =
                ctx.cleaner
                    .safe_delete(&item, std::slice::from_ref(dl), false, false, false)
            {
                dl_sz = dl_sz.saturating_add(sz);
                reclaimed = reclaimed.saturating_add(sz);
                dl_cnt += 1;
            }
        }
        if dl_cnt > 0 {
            notes.push(format!(
                "Downloads installers (>30d, {dl_cnt} files): {}",
                fmt_bytes(dl_sz)
            ));
        }
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggressive reclamation (opt-in)",
            Status::Failed,
        )
        .with_sudo(true)
        .with_reclaimed(reclaimed)
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let has_work = reclaimed > 0 || kernels_prunable;
    let status = if has_work {
        if ctx.dry_run { Status::Available } else { Status::Cleaned }
    } else {
        Status::UpToDate
    };
    TaskResult::new(
        "clean-aggressive",
        "cleanup-aggressive",
        "Aggressive reclamation (opt-in)",
        status,
    )
    .with_sudo(true)
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["No aggressive targets eligible".to_string()]
    })
}
