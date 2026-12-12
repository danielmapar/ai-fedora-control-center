use crate::model::fmt_bytes;
use crate::paths::{ProtectedRegistry, which_in_path};
use crate::sys::{Console, OpenHandlesSnapshot, find_open_handles_live, run_cmd};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct ProtectedPathError(pub String);

impl std::fmt::Display for ProtectedPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ProtectedPathError {}

/// Parallel work-stealing apparent size computation (respects mount boundaries, never follows symlinks).
pub fn apparent_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let root_dev = meta.dev();
    dir_size_par(path, root_dev, 0)
}

fn dir_size_par(dir: &Path, root_dev: u64, depth: usize) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut subdirs = Vec::new();
    let mut file_bytes = 0u64;
    for entry in entries.flatten() {
        // entry.metadata() uses fstatat(AT_SYMLINK_NOFOLLOW) on Linux — 1 syscall, zero symlink follow!
        let Ok(st) = entry.metadata() else {
            continue;
        };
        if st.file_type().is_dir() {
            if st.dev() == root_dev {
                subdirs.push(entry.path());
            }
        } else {
            file_bytes = file_bytes.saturating_add(st.len());
        }
    }
    let sub_bytes: u64 = if depth < 3 && subdirs.len() >= 4 {
        subdirs
            .par_iter()
            .map(|d| dir_size_par(d, root_dev, depth + 1))
            .sum()
    } else {
        subdirs
            .iter()
            .map(|d| dir_size_par(d, root_dev, depth + 1))
            .sum()
    };
    file_bytes.saturating_add(sub_bytes)
}

fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn path_age_days(path: &Path) -> f64 {
    let Ok(st) = fs::symlink_metadata(path) else {
        return 0.0;
    };
    let mt = st.mtime() as f64;
    ((now_epoch_secs() - mt) / 86400.0).max(0.0)
}

pub fn newest_mtime_age_days(path: &Path) -> f64 {
    let Ok(st) = fs::symlink_metadata(path) else {
        return 0.0;
    };
    let mut newest = st.mtime() as f64;
    if !st.is_dir() {
        return ((now_epoch_secs() - newest) / 86400.0).max(0.0);
    }
    let mut inspect = vec![path.to_path_buf()];
    for sub in [
        "debug",
        "debug/.fingerprint",
        "debug/deps",
        "debug/build",
        "release",
        "release/.fingerprint",
        "release/deps",
        "release/build",
        ".system_generated/logs",
        "scratch",
    ] {
        let cand = path.join(sub);
        if cand.is_dir() && !cand.is_symlink() {
            inspect.push(cand);
        }
    }
    for d in inspect {
        if let Ok(entries) = fs::read_dir(&d) {
            for entry in entries.flatten().take(400) {
                if let Ok(est) = entry.metadata() {
                    let mt = est.mtime() as f64;
                    if mt > newest {
                        newest = mt;
                    }
                }
            }
        }
    }
    ((now_epoch_secs() - newest) / 86400.0).max(0.0)
}

/// Verify no nested subdirectory inside `root` crosses onto a different filesystem (`st_dev`),
/// without ever following symlinks.
pub fn assert_no_nested_mounts(root: &Path, expected_dev: u64) -> Result<(), ProtectedPathError> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if meta.dev() != expected_dev {
                    return Err(ProtectedPathError(format!(
                        "Refusing deletion: nested mount point detected at {}",
                        entry.path().display()
                    )));
                }
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Safe recursive directory removal that verifies `st_dev == expected_dev` on every descended
/// directory and never follows symlinks (prevents crossing nested bind/FUSE mounts).
fn remove_dir_all_same_dev(dir: &Path, expected_dev: u64) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return fs::remove_file(dir);
    }
    if meta.dev() != expected_dev {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refused mount boundary crossing at {}", dir.display()),
        ));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let em = fs::symlink_metadata(&p)?;
        if em.file_type().is_symlink() || !em.is_dir() {
            fs::remove_file(&p)?;
        } else {
            if em.dev() != expected_dev {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refused nested mount at {}", p.display()),
                ));
            }
            remove_dir_all_same_dev(&p, expected_dev)?;
        }
    }
    fs::remove_dir(dir)
}

fn lexical_abspath(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

pub struct SafeCleaner {
    ancestors_raw: Vec<PathBuf>,
    ancestors_resolved: Vec<PathBuf>,
    subtrees_raw: Vec<PathBuf>,
    subtrees_resolved: Vec<PathBuf>,
    env: HashMap<String, String>,
    console: Arc<Console>,
    pub dry_run: bool,
    lazy_open_handles: OnceLock<OpenHandlesSnapshot>,
    root_cache: Mutex<HashMap<PathBuf, Option<(PathBuf, u64)>>>,
}

impl SafeCleaner {
    pub fn new(
        registry: ProtectedRegistry,
        env: HashMap<String, String>,
        console: Arc<Console>,
        dry_run: bool,
    ) -> Self {
        let ancestors_resolved = registry
            .ancestors
            .iter()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        let subtrees_resolved = registry
            .subtrees
            .iter()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        Self {
            ancestors_raw: registry.ancestors,
            ancestors_resolved,
            subtrees_raw: registry.subtrees,
            subtrees_resolved,
            env,
            console,
            dry_run,
            lazy_open_handles: OnceLock::new(),
            root_cache: Mutex::new(HashMap::new()),
        }
    }

    fn resolve_allowed_root(&self, root: &Path) -> Option<(PathBuf, u64)> {
        if let Ok(g) = self.root_cache.lock()
            && let Some(cached) = g.get(root)
        {
            return cached.clone();
        }
        let val = fs::canonicalize(root).ok().and_then(|r_res| {
            let st = fs::symlink_metadata(&r_res).ok()?;
            Some((r_res, st.dev()))
        });
        if let Ok(mut g) = self.root_cache.lock() {
            g.insert(root.to_path_buf(), val.clone());
        }
        val
    }

    fn check_protected(&self, candidate: &Path) -> Result<(), ProtectedPathError> {
        for (a_raw, a_res) in self.ancestors_raw.iter().zip(self.ancestors_resolved.iter()) {
            if candidate == a_raw || a_raw.starts_with(candidate) {
                return Err(ProtectedPathError(format!(
                    "Target equals or contains protected root {}: {}",
                    a_raw.display(),
                    candidate.display()
                )));
            }
            if candidate == a_res || a_res.starts_with(candidate) {
                return Err(ProtectedPathError(format!(
                    "Target equals or contains protected root {}: {}",
                    a_res.display(),
                    candidate.display()
                )));
            }
        }
        for (s_raw, s_res) in self.subtrees_raw.iter().zip(self.subtrees_resolved.iter()) {
            if paths_overlap(candidate, s_raw) || paths_overlap(candidate, s_res) {
                return Err(ProtectedPathError(format!(
                    "Target overlaps protected subtree {}: {}",
                    s_raw.display(),
                    candidate.display()
                )));
            }
        }
        Ok(())
    }

    pub fn assert_safe(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        check_open_fds: bool,
    ) -> Result<(PathBuf, fs::Metadata), ProtectedPathError> {
        let lst = fs::symlink_metadata(target)
            .map_err(|e| ProtectedPathError(format!("lstat failed for {}: {e}", target.display())))?;
        let is_link = lst.file_type().is_symlink();
        if is_link && !allow_symlink {
            return Err(ProtectedPathError(format!(
                "Refusing symlink target: {}",
                target.display()
            )));
        }

        let target_abs = lexical_abspath(target);
        self.check_protected(&target_abs)?;

        if is_link {
            let parent = target.parent().ok_or_else(|| {
                ProtectedPathError(format!("Symlink has no parent: {}", target.display()))
            })?;
            let parent_real = fs::canonicalize(parent).map_err(|e| {
                ProtectedPathError(format!("Cannot resolve symlink parent {}: {e}", parent.display()))
            })?;
            let fname = target.file_name().ok_or_else(|| {
                ProtectedPathError(format!("Symlink has no filename: {}", target.display()))
            })?;
            let link_path = parent_real.join(fname);
            self.check_protected(&link_path)?;
            let parent_st = fs::symlink_metadata(&parent_real)
                .map_err(|e| ProtectedPathError(e.to_string()))?;

            let mut contained = false;
            for root in allowed_roots {
                let Some((r_res, r_dev)) = self.resolve_allowed_root(root) else {
                    continue;
                };
                if link_path != r_res && link_path.starts_with(&r_res) {
                    if parent_st.dev() != r_dev {
                        return Err(ProtectedPathError(format!(
                            "Symlink parent crosses mount point from {}: {}",
                            r_res.display(),
                            link_path.display()
                        )));
                    }
                    contained = true;
                    break;
                }
            }
            if !contained {
                return Err(ProtectedPathError(format!(
                    "Symlink {} is outside allowed roots",
                    link_path.display()
                )));
            }
            return Ok((link_path, lst));
        }

        let real = fs::canonicalize(target)
            .map_err(|e| ProtectedPathError(format!("Cannot resolve {}: {e}", target.display())))?;
        self.check_protected(&real)?;

        let mut contained = false;
        for root in allowed_roots {
            let Some((r_res, r_dev)) = self.resolve_allowed_root(root) else {
                continue;
            };
            if real != r_res && real.starts_with(&r_res) {
                if lst.dev() != r_dev {
                    return Err(ProtectedPathError(format!(
                        "Target crosses mount point from {}: {}",
                        r_res.display(),
                        real.display()
                    )));
                }
                contained = true;
                break;
            }
        }
        if !contained {
            return Err(ProtectedPathError(format!(
                "Target {} is outside allowed roots",
                real.display()
            )));
        }

        if check_open_fds {
            let pids = if self.dry_run {
                self.lazy_open_handles
                    .get_or_init(OpenHandlesSnapshot::capture)
                    .find_pids_in(&real.to_string_lossy())
            } else {
                find_open_handles_live(&real)
            };
            if !pids.is_empty() {
                return Err(ProtectedPathError(format!(
                    "Target has active open handles (PIDs {:?}): {}",
                    &pids[..pids.len().min(5)],
                    real.display()
                )));
            }
        }
        Ok((real, lst))
    }

    pub fn safe_delete(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        allow_subuid: bool,
        use_sudo: bool,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        if fs::symlink_metadata(target).is_err() {
            return Ok((false, 0, "already absent".to_string()));
        }
        let (safe_path, lst) = self.assert_safe(target, allowed_roots, allow_symlink, true)?;
        let is_link = lst.file_type().is_symlink();
        let est = if is_link {
            0
        } else {
            apparent_size_bytes(&safe_path)
        };
        if self.dry_run {
            return Ok((
                true,
                est,
                format!(
                    "[dry-run] would remove {} ({})",
                    safe_path.display(),
                    fmt_bytes(est)
                ),
            ));
        }

        let safe_str = safe_path.to_string_lossy().to_string();
        if is_link || !lst.is_dir() {
            if use_sudo {
                let p = run_cmd(
                    &["sudo", "rm", "-f", "--", &safe_str],
                    60.0,
                    Some(&self.env),
                    None,
                    None,
                    Some(&self.console),
                    1.0,
                );
                if p.code != 0 {
                    return Err(ProtectedPathError(format!(
                        "sudo rm failed for {}: {}",
                        safe_path.display(),
                        p.stderr.trim()
                    )));
                }
            } else {
                fs::remove_file(&safe_path).map_err(|e| ProtectedPathError(e.to_string()))?;
            }
            return Ok((
                true,
                est,
                format!("removed {} ({})", safe_path.display(), fmt_bytes(est)),
            ));
        }

        // Always verify no nested mount point exists inside directory targets before deletion
        if !is_link && lst.is_dir() {
            assert_no_nested_mounts(&safe_path, lst.dev())?;
        }

        if use_sudo {
            let p = run_cmd(
                &["sudo", "rm", "-rf", "--one-file-system", "--", &safe_str],
                300.0,
                Some(&self.env),
                None,
                None,
                Some(&self.console),
                1.0,
            );
            if p.code != 0 {
                return Err(ProtectedPathError(format!(
                    "sudo rm -rf failed for {}: {}",
                    safe_path.display(),
                    p.stderr.trim()
                )));
            }
            return Ok((
                true,
                est,
                format!("removed {} ({})", safe_path.display(), fmt_bytes(est)),
            ));
        }

        match remove_dir_all_same_dev(&safe_path, lst.dev()) {
            Ok(()) => Ok((
                true,
                est,
                format!("removed {} ({})", safe_path.display(), fmt_bytes(est)),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Re-check mount boundary so we never pass a mount-crossing dir to podman unshare
                assert_no_nested_mounts(&safe_path, lst.dev())?;
                let path_var = self.env.get("PATH").map(|s| s.as_str()).unwrap_or("");
                if !allow_subuid || which_in_path("podman", path_var).is_none() {
                    return Err(ProtectedPathError(e.to_string()));
                }
                self.assert_safe(&safe_path, allowed_roots, false, true)?;
                let p = run_cmd(
                    &["podman", "unshare", "rm", "-rf", "--one-file-system", "--", &safe_str],
                    600.0,
                    Some(&self.env),
                    None,
                    None,
                    Some(&self.console),
                    1.0,
                );
                if p.code != 0 || safe_path.exists() {
                    return Err(ProtectedPathError(format!(
                        "podman unshare rm failed for {}: {}",
                        safe_path.display(),
                        p.stderr.trim()
                    )));
                }
                Ok((
                    true,
                    est,
                    format!(
                        "removed via podman unshare {} ({})",
                        safe_path.display(),
                        fmt_bytes(est)
                    ),
                ))
            }
            Err(e) => Err(ProtectedPathError(e.to_string())),
        }
    }
}
