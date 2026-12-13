pub mod fd_ops;
pub mod priv_ops;

pub use fd_ops::{
    CleanerErrorKind, DEFAULT_MAX_INSPECT_DEPTH, DEFAULT_MAX_INSPECT_ENTRIES, ProtectedPathError,
    assert_no_mount_boundary,
};

use crate::cleaner::fd_ops::{
    FdRemoveError, InspectedEntry, RemovalProgress, format_recovery_path, inspect_dir_subtree_fd,
    inspect_dir_subtree_fd_with_limits, inspect_dir_subtree_fd_with_options, next_quarantine_name,
    open_beneath_dir_fd, open_trusted_root_fd, preflight_inspected_dir_contents_fd,
    read_dir_entry_names, remove_inspected_dir_contents_fd_tracked, safe_rollback_rename_fd,
    verify_fd_matches_path,
};
use crate::cleaner::priv_ops::{
    remove_privileged_dir, remove_privileged_file, remove_via_podman_unshare,
};
use crate::model::fmt_bytes;
use crate::paths::{PODMAN_BIN, ProtectedRegistry, system_bin_exists};
use crate::sys::{CancelToken, Console, OpenHandlesSnapshot};
use rayon::prelude::*;
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, FileType, RenameFlags, fstat, renameat_with, statat, unlinkat};
use rustix::io::Errno;
use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const OPEN_HANDLES_TTL: Duration = Duration::from_millis(500);

/// Strict apparent size computation (respects mount boundaries, never follows symlinks) that
/// distinguishes `ErrorKind::NotFound` (`Ok(0)`) from permission/I/O errors (`Err(...)`) (R16-11).
pub fn apparent_size_bytes_strict(path: &Path) -> Result<u64, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("cannot stat {}: {e}", path.display())),
    };
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    dir_size_strict(path, meta.dev())
}

fn dir_size_strict(dir: &Path, root_dev: u64) -> Result<u64, String> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    let mut total = 0u64;
    for entry_res in entries {
        let entry =
            entry_res.map_err(|e| format!("cannot read entry in {}: {e}", dir.display()))?;
        let p = entry.path();
        let st = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot stat {}: {e}", p.display())),
        };
        if st.file_type().is_dir() {
            if st.dev() == root_dev {
                total = total.saturating_add(dir_size_strict(&p, root_dev)?);
            }
        } else {
            total = total.saturating_add(st.len());
        }
    }
    Ok(total)
}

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

/// Strict recursive descriptor-relative subtree inspection (`openat2(BENEATH|NO_SYMLINKS|NO_XDEV)`).
/// Returns `Ok(None)` ONLY on `ErrorKind::NotFound`, `Ok(Some(age_days))` for the newest
/// modification time across ALL descendants, and `Err(...)` on ANY unreadable directory, mount
/// boundary, symlink trap, or entry/depth cap overflow so scan failures NEVER silently become
/// `0.0` / zero work (R9-04 / R17-09).
pub fn newest_mtime_age_days_strict_with_limits(
    path: &Path,
    max_entries: usize,
    max_depth: usize,
) -> Result<Option<f64>, String> {
    let st = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot stat {}: {e}", path.display())),
    };
    if !st.is_dir() {
        return Ok(Some(
            ((now_epoch_secs() - st.mtime() as f64) / 86400.0).max(0.0),
        ));
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| lexical_abspath(path));
    let (dir_fd, root_st) = open_trusted_root_fd(&abs).map_err(|e| e.message)?;
    let insp = inspect_dir_subtree_fd_with_limits(
        &dir_fd,
        root_st.st_dev,
        &abs,
        root_st.st_mtime,
        max_entries,
        max_depth,
    )
    .map_err(|e| e.message)?;
    Ok(Some(
        ((now_epoch_secs() - insp.newest_mtime_secs as f64) / 86400.0).max(0.0),
    ))
}

pub fn newest_mtime_age_days_strict(path: &Path) -> Result<Option<f64>, String> {
    newest_mtime_age_days_strict_with_limits(
        path,
        DEFAULT_MAX_INSPECT_ENTRIES,
        DEFAULT_MAX_INSPECT_DEPTH,
    )
}

/// Test-only convenience wrapper over `newest_mtime_age_days_strict_with_limits` (production
/// cleanup callers MUST use `newest_mtime_age_days_strict` so scan failures never become `0.0` — R18-08).
#[cfg(test)]
pub fn newest_mtime_age_days_with_limits(path: &Path, max_entries: usize, max_depth: usize) -> f64 {
    newest_mtime_age_days_strict_with_limits(path, max_entries, max_depth)
        .ok()
        .flatten()
        .unwrap_or(0.0)
}

#[cfg(test)]
pub fn newest_mtime_age_days(path: &Path) -> f64 {
    newest_mtime_age_days_with_limits(path, DEFAULT_MAX_INSPECT_ENTRIES, DEFAULT_MAX_INSPECT_DEPTH)
}

fn has_parent_dir_component(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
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

/// Re-resolve the authorized parent directory starting from the independently trusted `root_path`
/// via `openat2(BENEATH | NO_SYMLINKS | NO_XDEV)` and verify its live `(st_dev, st_ino)` STILL
/// match `expected_parent_ino` (R12-04). Fails closed if any ancestor moved the parent outside
/// `root_path`, swapped it, or crossed a mount boundary!
fn reverify_parent_binding_from_root(
    root_path: &Path,
    rel_path: &Path,
    expected_dev: u64,
    expected_parent_ino: u64,
) -> Result<OwnedFd, ProtectedPathError> {
    let (root_fd, root_st) = open_trusted_root_fd(root_path)?;
    if root_st.st_dev != expected_dev {
        return Err(ProtectedPathError::policy(format!(
            "Refusing deletion: trusted root device changed at {}",
            root_path.display()
        )));
    }
    let parent_rel = rel_path.parent().filter(|p| !p.as_os_str().is_empty());
    let live_parent_fd = if let Some(prel) = parent_rel {
        match open_beneath_dir_fd(&root_fd, prel, root_path) {
            Ok(fd) => fd,
            Err(FdRemoveError::Protected(e)) => return Err(e),
            Err(FdRemoveError::EntryLimitExceeded(limit)) => {
                return Err(ProtectedPathError::policy(format!(
                    "Refusing deletion: entry limit ({limit}) resolving parent under {}",
                    root_path.display()
                )));
            }
            Err(FdRemoveError::PermissionDenied(m)) => {
                return Err(ProtectedPathError::io(format!(
                    "Refusing deletion: authorized parent unreadable under {}: {m}",
                    root_path.display()
                )));
            }
            Err(FdRemoveError::Cancelled(m)) => return Err(ProtectedPathError::cancelled(m)),
            Err(FdRemoveError::Io(m)) | Err(FdRemoveError::RollbackFailed { msg: m, .. }) => {
                return Err(ProtectedPathError::policy(format!(
                    "Refusing deletion: authorized parent no longer reachable under {}: {m}",
                    root_path.display()
                )));
            }
        }
    } else {
        root_fd
    };
    let live_st = fstat(&live_parent_fd).map_err(|e| {
        ProtectedPathError::io(format!(
            "Refusing deletion: fstat on live parent under {} failed: {e}",
            root_path.display()
        ))
    })?;
    if live_st.st_dev != expected_dev || live_st.st_ino != expected_parent_ino {
        return Err(ProtectedPathError::policy(format!(
            "Refusing deletion: authorized parent relocated or replaced outside {} (expected ino {expected_parent_ino}, live ino {})",
            root_path.display(),
            live_st.st_ino
        )));
    }
    assert_no_mount_boundary(root_path, &root_path.join(rel_path))?;
    Ok(live_parent_fd)
}

/// Pinned, inspected aged/no-Git scratch container produced by `SafeCleaner::inspect_aged_no_git_root`
/// and consumed by `SafeCleaner::empty_approved_scratch_container` with ZERO second `fs::read_dir()` (R12-03).
#[derive(Debug)]
pub struct ApprovedScratchContainer {
    root_path: PathBuf,
    rel_path: PathBuf,
    verified_path: PathBuf,
    leaf_name: CString,
    parent_ino: u64,
    root_fd: OwnedFd,
    root_dev: u64,
    root_ino: u64,
    root_mtime_secs: i64,
    root_mtime_nsec: u64,
    total_bytes: u64,
    approved_children: Vec<InspectedEntry>,
}

/// Verified FD-anchored deletion target produced by `SafeCleaner::resolve_target_fd`.
struct VerifiedTarget {
    root_path: PathBuf,
    rel_path: PathBuf,
    verified_path: PathBuf,
    parent_fd: OwnedFd,
    parent_ino: u64,
    leaf_name: CString,
    target_fd: Option<OwnedFd>,
    file_type: FileType,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_secs: i64,
    mtime_nsec: u64,
}

/// Structured outcome of emptying an `ApprovedScratchContainer` (R13-08 / R14-11): distinguishes
/// zero-mutation preflight retention from mid-removal partial failures with typed `CleanerErrorKind`!
#[derive(Debug)]
pub enum ContainerEmptyOutcome {
    Completed {
        bytes: u64,
    },
    Retained {
        reason: String,
        kind: CleanerErrorKind,
    },
    PartialFailure {
        removed_entries: usize,
        removed_bytes: u64,
        reason: String,
        kind: CleanerErrorKind,
    },
}

/// Quarantine-rename + pre/post parent-binding + exact `(file_type, dev, ino, mtime_secs, mtime_nsec)`
/// verification for EVERY unprivileged non-directory deletion (regular files AND allowed symlinks!)
/// (R13-04 / R14-11 / R15-04):
/// Re-resolves parent fresh from `root_path` BEFORE & AFTER `renameat2(RENAME_NOREPLACE)`,
/// verifies exact entry type, identity & optional age on the quarantined entry (without ever
/// following symlink targets!), and surfaces any permission/I/O or rollback failure with typed
/// `CleanerErrorKind` and exact recovery path!
#[allow(clippy::too_many_arguments)]
fn unlink_verified_non_dir_entry(
    cleaner: &SafeCleaner,
    root_path: &Path,
    rel_path: &Path,
    verified_path: &Path,
    parent_ino: u64,
    leaf_name: &CStr,
    expected_file_type: FileType,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    min_age_days: Option<f64>,
) -> Result<(), ProtectedPathError> {
    #[cfg(not(test))]
    let _ = cleaner;
    let live_parent_pre =
        reverify_parent_binding_from_root(root_path, rel_path, expected_dev, parent_ino)?;
    let pre =
        statat(&live_parent_pre, leaf_name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| match e {
            Errno::NOENT => ProtectedPathError::policy(format!(
                "Refusing unlink: target vanished at {}: {e}",
                verified_path.display()
            )),
            _ => ProtectedPathError::io(format!(
                "Refusing unlink: target unreadable at {}: {e}",
                verified_path.display()
            )),
        })?;
    let pre_age_days = ((now_epoch_secs() - pre.st_mtime as f64) / 86400.0).max(0.0);
    if FileType::from_raw_mode(pre.st_mode) != expected_file_type
        || pre.st_dev != expected_dev
        || pre.st_ino != expected_ino
        || pre.st_mtime != expected_mtime_secs
        || pre.st_mtime_nsec != expected_mtime_nsec
        || min_age_days.is_some_and(|min_age| pre_age_days < min_age)
    {
        return Err(ProtectedPathError::policy(format!(
            "Refusing unlink: concurrent replacement, type change, or edit at {}",
            verified_path.display()
        )));
    }
    let qname = next_quarantine_name()?;
    renameat_with(
        &live_parent_pre,
        leaf_name,
        &live_parent_pre,
        qname.as_c_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| match e {
        Errno::NOENT => ProtectedPathError::policy(format!(
            "Refusing unlink: target moved before atomic quarantine at {}: {e}",
            verified_path.display()
        )),
        Errno::ACCESS | Errno::PERM => ProtectedPathError::io(format!(
            "Permission denied quarantining {} for unlink: {e}",
            verified_path.display()
        )),
        other => ProtectedPathError::io(format!(
            "Atomic quarantine rename failed at {}: {other}",
            verified_path.display()
        )),
    })?;

    #[cfg(test)]
    if let Some(hook) = cleaner
        .after_quarantine_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let q_full = verified_path
            .parent()
            .unwrap_or(root_path)
            .join(qname.to_string_lossy().as_ref());
        hook(&q_full, verified_path);
    }

    let attach_rb = |base_kind: CleanerErrorKind, base_msg: String| -> ProtectedPathError {
        let recovery = verified_path
            .parent()
            .unwrap_or(root_path)
            .join(qname.to_string_lossy().as_ref());
        // R18-06: Verify exact `(file_type, dev, ino)` before reverse-renaming `qname -> leaf_name`!
        match safe_rollback_rename_fd(
            &live_parent_pre,
            qname.as_c_str(),
            leaf_name,
            expected_file_type,
            expected_dev,
            expected_ino,
            &recovery,
        ) {
            Ok(()) => ProtectedPathError::with_kind(base_kind, base_msg),
            Err(rb_msg) => ProtectedPathError::rollback_failed(format!("{base_msg}; {rb_msg}")),
        }
    };

    if cleaner.cancel.is_cancelled() {
        return Err(attach_rb(
            CleanerErrorKind::Cancelled,
            format!(
                "Cleanup cancelled before unlinking {}",
                verified_path.display()
            ),
        ));
    }

    let live_parent_post =
        match reverify_parent_binding_from_root(root_path, rel_path, expected_dev, parent_ino) {
            Ok(fd) => fd,
            Err(e) => return Err(attach_rb(e.kind, e.message)),
        };
    let q_st = match statat(
        &live_parent_post,
        qname.as_c_str(),
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(s) => s,
        Err(e) => {
            return Err(attach_rb(
                CleanerErrorKind::PermissionOrIo,
                format!(
                    "Refusing unlink: quarantine verification failed at {}: {e}",
                    verified_path.display()
                ),
            ));
        }
    };
    let q_age_days = ((now_epoch_secs() - q_st.st_mtime as f64) / 86400.0).max(0.0);
    if FileType::from_raw_mode(q_st.st_mode) != expected_file_type
        || q_st.st_dev != expected_dev
        || q_st.st_ino != expected_ino
        || q_st.st_mtime != expected_mtime_secs
        || q_st.st_mtime_nsec != expected_mtime_nsec
        || min_age_days.is_some_and(|min_age| q_age_days < min_age)
    {
        return Err(attach_rb(
            CleanerErrorKind::PolicyProtected,
            format!(
                "Refusing unlink: concurrent replacement detected during quarantine at {}",
                verified_path.display()
            ),
        ));
    }
    unlinkat(&live_parent_post, qname.as_c_str(), AtFlags::empty()).map_err(|e| {
        attach_rb(
            CleanerErrorKind::PermissionOrIo,
            format!("unlinkat failed at {}: {e}", verified_path.display()),
        )
    })
}

#[cfg(test)]
type AfterInspectHook = Box<dyn FnOnce(&Path) + Send>;

#[cfg(test)]
type AfterQuarantineHook = Box<dyn FnOnce(&Path, &Path) + Send>;

pub struct SafeCleaner {
    ancestors_raw: Vec<PathBuf>,
    ancestors_resolved: Vec<PathBuf>,
    subtrees_raw: Vec<PathBuf>,
    subtrees_resolved: Vec<PathBuf>,
    env: HashMap<String, String>,
    console: Arc<Console>,
    cancel: Arc<CancelToken>,
    pub dry_run: bool,
    open_handles_cache: Mutex<Option<(Instant, OpenHandlesSnapshot)>>,
    open_handles_scans: AtomicU64,
    #[cfg(test)]
    after_inspect_hook: Mutex<Option<AfterInspectHook>>,
    #[cfg(test)]
    after_quarantine_hook: Mutex<Option<AfterQuarantineHook>>,
    #[cfg(test)]
    after_first_child_removed_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_nested_quarantine_hook: Mutex<Option<AfterQuarantineHook>>,
}

impl SafeCleaner {
    pub fn new(
        registry: ProtectedRegistry,
        env: HashMap<String, String>,
        console: Arc<Console>,
        dry_run: bool,
        cancel: Arc<CancelToken>,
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
            cancel,
            dry_run,
            open_handles_cache: Mutex::new(None),
            open_handles_scans: AtomicU64::new(0),
            #[cfg(test)]
            after_inspect_hook: Mutex::new(None),
            #[cfg(test)]
            after_quarantine_hook: Mutex::new(None),
            #[cfg(test)]
            after_first_child_removed_hook: Mutex::new(None),
            #[cfg(test)]
            after_nested_quarantine_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn set_after_first_child_removed_hook<F: FnOnce() + Send + 'static>(&self, f: F) {
        *self
            .after_first_child_removed_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    #[cfg(test)]
    pub fn set_after_nested_quarantine_hook(
        &self,
        hook: impl FnOnce(&Path, &Path) + Send + 'static,
    ) {
        *self
            .after_nested_quarantine_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub fn open_handles_scan_count(&self) -> u64 {
        self.open_handles_scans.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn set_after_inspect_hook(&self, hook: impl FnOnce(&Path) + Send + 'static) {
        let mut g = self
            .after_inspect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub fn set_after_quarantine_hook(&self, hook: impl FnOnce(&Path, &Path) + Send + 'static) {
        let mut g = self
            .after_quarantine_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = Some(Box::new(hook));
    }

    fn check_open_handles(&self, target_real: &Path) -> Result<(), ProtectedPathError> {
        let pids = {
            let mut guard = self
                .open_handles_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let needs_refresh = match &*guard {
                None => true,
                Some((ts, _)) => !self.dry_run && ts.elapsed() >= OPEN_HANDLES_TTL,
            };
            if needs_refresh {
                self.open_handles_scans.fetch_add(1, Ordering::Relaxed);
                *guard = Some((Instant::now(), OpenHandlesSnapshot::capture()));
            }
            guard
                .as_ref()
                .map(|(_, snap)| snap.find_pids_in(target_real))
                .unwrap_or_default()
        };
        if pids.is_empty() {
            return Ok(());
        }
        // Cheap targeted re-check of only the matching PIDs (zero full /proc rescan!)
        // so recently exited processes never falsely stall deletion.
        let live = if self.dry_run {
            pids
        } else {
            OpenHandlesSnapshot::verify_pids_still_open(&pids, target_real)
        };
        if !live.is_empty() {
            return Err(ProtectedPathError::policy(format!(
                "Target has active open handles (PIDs {:?}): {}",
                &live[..live.len().min(5)],
                target_real.display()
            )));
        }
        Ok(())
    }

    fn check_protected(&self, candidate: &Path) -> Result<(), ProtectedPathError> {
        for (a_raw, a_res) in self
            .ancestors_raw
            .iter()
            .zip(self.ancestors_resolved.iter())
        {
            if candidate == a_raw || a_raw.starts_with(candidate) {
                return Err(ProtectedPathError::policy(format!(
                    "Target equals or contains protected root {}: {}",
                    a_raw.display(),
                    candidate.display()
                )));
            }
            if candidate == a_res || a_res.starts_with(candidate) {
                return Err(ProtectedPathError::policy(format!(
                    "Target equals or contains protected root {}: {}",
                    a_res.display(),
                    candidate.display()
                )));
            }
        }
        for (s_raw, s_res) in self.subtrees_raw.iter().zip(self.subtrees_resolved.iter()) {
            if paths_overlap(candidate, s_raw) || paths_overlap(candidate, s_res) {
                return Err(ProtectedPathError::policy(format!(
                    "Target overlaps protected subtree {}: {}",
                    s_raw.display(),
                    candidate.display()
                )));
            }
        }
        Ok(())
    }

    /// Resolve `target` strictly beneath an independently trusted `allowed_root` FD using
    /// `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV)`.
    fn resolve_target_fd(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        check_open_fds: bool,
    ) -> Result<VerifiedTarget, ProtectedPathError> {
        if has_parent_dir_component(target) {
            return Err(ProtectedPathError::policy(format!(
                "Refusing path containing '..' traversal: {}",
                target.display()
            )));
        }
        let target_abs = lexical_abspath(target);
        self.check_protected(&target_abs)?;

        let mut last_err: Option<ProtectedPathError> = None;
        for root in allowed_roots {
            let root_abs = lexical_abspath(root);
            let Ok(rel) = target_abs.strip_prefix(&root_abs) else {
                continue;
            };
            if rel.as_os_str().is_empty() {
                last_err = Some(ProtectedPathError::policy(format!(
                    "Target {} equals allowed root {}",
                    target_abs.display(),
                    root_abs.display()
                )));
                continue;
            }
            let (root_fd, root_st) = match open_trusted_root_fd(&root_abs) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            let Some(leaf_os) = rel.file_name() else {
                last_err = Some(ProtectedPathError::policy(format!(
                    "Target has no filename: {}",
                    target_abs.display()
                )));
                continue;
            };
            let leaf_cstr = CString::new(leaf_os.as_bytes()).map_err(|_| {
                ProtectedPathError::policy(format!(
                    "Target filename contains NUL byte: {}",
                    target_abs.display()
                ))
            })?;
            let parent_rel = rel.parent().filter(|p| !p.as_os_str().is_empty());
            let parent_fd = if let Some(prel) = parent_rel {
                match open_beneath_dir_fd(&root_fd, prel, &root_abs) {
                    Ok(fd) => fd,
                    Err(FdRemoveError::Protected(e)) => return Err(e),
                    Err(FdRemoveError::EntryLimitExceeded(limit)) => {
                        return Err(ProtectedPathError::policy(format!(
                            "Directory entry limit ({limit}) exceeded beneath {}",
                            root_abs.display()
                        )));
                    }
                    Err(FdRemoveError::Cancelled(m)) => {
                        return Err(ProtectedPathError::cancelled(m));
                    }
                    Err(FdRemoveError::PermissionDenied(m))
                    | Err(FdRemoveError::Io(m))
                    | Err(FdRemoveError::RollbackFailed { msg: m, .. }) => {
                        return Err(ProtectedPathError::io(m));
                    }
                }
            } else {
                root_fd
            };

            let parent_st = fstat(&parent_fd).map_err(|e| {
                ProtectedPathError::io(format!(
                    "fstat parent failed for {}: {e}",
                    target_abs.display()
                ))
            })?;
            if parent_st.st_dev != root_st.st_dev {
                return Err(ProtectedPathError::policy(format!(
                    "Parent crosses mount point from {}: {}",
                    root_abs.display(),
                    target_abs.display()
                )));
            }

            let st = statat(&parent_fd, leaf_cstr.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(
                |e| match e {
                    Errno::NOENT => ProtectedPathError::policy(format!(
                        "statat target vanished for {}: {e}",
                        target_abs.display()
                    )),
                    _ => ProtectedPathError::io(format!(
                        "statat failed for {}: {e}",
                        target_abs.display()
                    )),
                },
            )?;
            let ftype = FileType::from_raw_mode(st.st_mode);
            if ftype == FileType::Symlink && !allow_symlink {
                return Err(ProtectedPathError::policy(format!(
                    "Refusing symlink target: {}",
                    target_abs.display()
                )));
            }
            if st.st_dev != root_st.st_dev {
                return Err(ProtectedPathError::policy(format!(
                    "Target crosses mount point from {}: {}",
                    root_abs.display(),
                    target_abs.display()
                )));
            }

            let verified_path = root_abs.join(rel);
            self.check_protected(&verified_path)?;
            assert_no_mount_boundary(&root_abs, &verified_path)?;

            let target_fd = if ftype == FileType::Directory {
                let tfd = match open_beneath_dir_fd(&parent_fd, Path::new(leaf_os), &root_abs) {
                    Ok(fd) => fd,
                    Err(FdRemoveError::Protected(e)) => return Err(e),
                    Err(FdRemoveError::EntryLimitExceeded(limit)) => {
                        return Err(ProtectedPathError::policy(format!(
                            "Directory entry limit ({limit}) exceeded beneath {}",
                            root_abs.display()
                        )));
                    }
                    Err(FdRemoveError::Cancelled(m)) => {
                        return Err(ProtectedPathError::cancelled(m));
                    }
                    Err(FdRemoveError::PermissionDenied(m))
                    | Err(FdRemoveError::Io(m))
                    | Err(FdRemoveError::RollbackFailed { msg: m, .. }) => {
                        return Err(ProtectedPathError::io(m));
                    }
                };
                let tst = fstat(&tfd).map_err(|e| {
                    ProtectedPathError::io(format!(
                        "fstat failed for {}: {e}",
                        verified_path.display()
                    ))
                })?;
                if tst.st_dev != root_st.st_dev || tst.st_ino != st.st_ino {
                    return Err(ProtectedPathError::policy(format!(
                        "Concurrent replacement detected at {}",
                        verified_path.display()
                    )));
                }
                Some(tfd)
            } else {
                None
            };

            if check_open_fds && ftype != FileType::Symlink {
                self.check_open_handles(&verified_path)?;
            }

            return Ok(VerifiedTarget {
                root_path: root_abs,
                rel_path: rel.to_path_buf(),
                verified_path,
                parent_fd,
                parent_ino: parent_st.st_ino,
                leaf_name: leaf_cstr,
                target_fd,
                file_type: ftype,
                dev: root_st.st_dev,
                ino: st.st_ino,
                len: st.st_size.max(0) as u64,
                mtime_secs: st.st_mtime,
                mtime_nsec: st.st_mtime_nsec,
            });
        }

        Err(last_err.unwrap_or_else(|| {
            ProtectedPathError::policy(format!(
                "Target {} is outside allowed roots",
                target_abs.display()
            ))
        }))
    }

    pub fn assert_safe(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        check_open_fds: bool,
    ) -> Result<(PathBuf, fs::Metadata), ProtectedPathError> {
        let verified =
            self.resolve_target_fd(target, allowed_roots, allow_symlink, check_open_fds)?;
        let lst = fs::symlink_metadata(&verified.verified_path).map_err(|e| {
            ProtectedPathError::io(format!(
                "lstat failed for {}: {e}",
                verified.verified_path.display()
            ))
        })?;
        Ok((verified.verified_path, lst))
    }

    /// Recursively inspect a linked Git worktree via `openat2(BENEATH|NO_SYMLINKS|NO_XDEV)`:
    /// validates that ONLY depth-0 `.git` is a regular `gitdir:` pointer file, rejects ANY
    /// nested `.git` entry at `depth >= 1` (including ignored repos under `build/` or `vendor/`!),
    /// ALWAYS enforces mandatory `min_age_days` across ALL descendants (including `.gitignore`'d
    /// files!), fails closed on unreadable descendants / mount crossings / entry caps, and returns
    /// the recursive newest-mtime age in days (R10-04 / R11-05 / R12-05).
    pub fn verify_worktree_no_nested_git(
        &self,
        wt_path: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
    ) -> Result<f64, ProtectedPathError> {
        let verified = self.resolve_target_fd(wt_path, allowed_roots, false, true)?;
        let Some(tfd) = verified.target_fd.as_ref() else {
            return Err(ProtectedPathError::policy(format!(
                "Worktree path is not a directory: {}",
                verified.verified_path.display()
            )));
        };
        let insp = inspect_dir_subtree_fd_with_options(
            tfd,
            verified.dev,
            &verified.verified_path,
            verified.mtime_secs,
            true,
            DEFAULT_MAX_INSPECT_ENTRIES,
            DEFAULT_MAX_INSPECT_DEPTH,
        )?;
        if insp.has_nested_git {
            return Err(ProtectedPathError::policy(format!(
                "Refusing worktree removal: nested .git repository detected inside {}",
                verified.verified_path.display()
            )));
        }
        let age_days = ((now_epoch_secs() - insp.newest_mtime_secs as f64) / 86400.0).max(0.0);
        if age_days < min_age_days {
            return Err(ProtectedPathError::policy(format!(
                "Refusing worktree removal: recent descendant detected ({age_days:.1}d < {min_age_days:.1}d) inside {}",
                verified.verified_path.display()
            )));
        }
        Ok(age_days)
    }

    /// Bounded descriptor-relative whole-root inspection for aged scratch containers whose children
    /// are cleaned while preserving the container directory itself (`.t-audit`, `.tmp_op`,
    /// `.tmp_v2`, Buildah cache) (R11-03 / R12-03):
    /// - Rejects `.git` as either the container leaf or any descendant at any depth.
    /// - Verifies recursive newest mtime >= `min_age_days` and fails closed on unreadable/capped
    ///   or mount-crossing subtrees.
    /// - Returns a pinned `ApprovedScratchContainer` holding the open `root_fd` and exact bounded
    ///   child inventory so `empty_approved_scratch_container()` never runs a second `fs::read_dir()`!
    pub fn inspect_aged_no_git_root(
        &self,
        root_dir: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
    ) -> Result<Option<ApprovedScratchContainer>, ProtectedPathError> {
        let verified = self.resolve_target_fd(root_dir, allowed_roots, false, true)?;
        if verified.leaf_name.as_bytes() == b".git" {
            return Err(ProtectedPathError::policy(format!(
                "Refusing cleanup: scratch container leaf is .git at {}",
                verified.verified_path.display()
            )));
        }
        let Some(tfd) = verified.target_fd else {
            return Err(ProtectedPathError::policy(format!(
                "Scratch root is not a directory: {}",
                verified.verified_path.display()
            )));
        };
        let insp = inspect_dir_subtree_fd(
            &tfd,
            verified.dev,
            &verified.verified_path,
            verified.mtime_secs,
        )?;
        if insp.has_nested_git {
            return Err(ProtectedPathError::policy(format!(
                "Refusing cleanup: nested .git repository detected inside {}",
                verified.verified_path.display()
            )));
        }
        let age_days = ((now_epoch_secs() - insp.newest_mtime_secs as f64) / 86400.0).max(0.0);
        if age_days < min_age_days {
            return Ok(None);
        }
        Ok(Some(ApprovedScratchContainer {
            root_path: verified.root_path,
            rel_path: verified.rel_path,
            verified_path: verified.verified_path,
            leaf_name: verified.leaf_name,
            parent_ino: verified.parent_ino,
            root_fd: tfd,
            root_dev: verified.dev,
            root_ino: verified.ino,
            root_mtime_secs: verified.mtime_secs,
            root_mtime_nsec: verified.mtime_nsec,
            total_bytes: insp.total_bytes,
            approved_children: insp.entries,
        }))
    }

    /// Empty an `ApprovedScratchContainer` using ONLY its pinned `root_fd` and exact bounded
    /// `approved_children` inventory (ZERO second `fs::read_dir()`!) (R12-03 / R13-08 / R14-11):
    /// 1. Re-verifies the container is still anchored beneath its trusted root with unchanged
    ///    `(dev, ino, mtime_secs, mtime_nsec)`.
    /// 2. Preflight-verifies EVERY approved child and recursive descendant BEFORE deleting child #1!
    /// 3. Tracks exact progress during removal so any mid-removal race reports `PartialFailure`
    ///    honestly with exact removed entry count, bytes, and typed `CleanerErrorKind`.
    pub fn empty_approved_scratch_container_with_progress(
        &self,
        approved: &ApprovedScratchContainer,
    ) -> ContainerEmptyOutcome {
        if self.cancel.is_cancelled() {
            return ContainerEmptyOutcome::Retained {
                reason: format!(
                    "Cleanup cancelled before emptying {}",
                    approved.verified_path.display()
                ),
                kind: CleanerErrorKind::Cancelled,
            };
        }
        if approved
            .approved_children
            .iter()
            .any(|e| e.name.as_bytes() == b".git")
        {
            return ContainerEmptyOutcome::Retained {
                reason: format!(
                    "Refusing cleanup: .git leaf present in container {}",
                    approved.verified_path.display()
                ),
                kind: CleanerErrorKind::PolicyProtected,
            };
        }
        if self.dry_run {
            return ContainerEmptyOutcome::Completed {
                bytes: approved.total_bytes,
            };
        }
        #[cfg(test)]
        if let Some(hook) = self
            .after_inspect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook(&approved.verified_path);
        }
        if self.cancel.is_cancelled() {
            return ContainerEmptyOutcome::Retained {
                reason: format!(
                    "Cleanup cancelled before emptying {}",
                    approved.verified_path.display()
                ),
                kind: CleanerErrorKind::Cancelled,
            };
        }
        let live_parent_fd = match reverify_parent_binding_from_root(
            &approved.root_path,
            &approved.rel_path,
            approved.root_dev,
            approved.parent_ino,
        ) {
            Ok(fd) => fd,
            Err(e) => {
                return ContainerEmptyOutcome::Retained {
                    reason: e.message,
                    kind: e.kind,
                };
            }
        };
        let cur_outer = match statat(
            &live_parent_fd,
            approved.leaf_name.as_c_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(s) => s,
            Err(Errno::NOENT) => {
                return ContainerEmptyOutcome::Retained {
                    reason: format!(
                        "Refusing cleanup: container moved or vanished at {}",
                        approved.verified_path.display()
                    ),
                    kind: CleanerErrorKind::PolicyProtected,
                };
            }
            Err(e) => {
                return ContainerEmptyOutcome::Retained {
                    reason: format!(
                        "Refusing cleanup: cannot stat container {}: {e}",
                        approved.verified_path.display()
                    ),
                    kind: CleanerErrorKind::PermissionOrIo,
                };
            }
        };
        let cur_root = match fstat(&approved.root_fd) {
            Ok(s) => s,
            Err(e) => {
                return ContainerEmptyOutcome::Retained {
                    reason: format!(
                        "Refusing cleanup: fstat failed for container {}: {e}",
                        approved.verified_path.display()
                    ),
                    kind: CleanerErrorKind::PermissionOrIo,
                };
            }
        };
        if cur_outer.st_dev != approved.root_dev
            || cur_outer.st_ino != approved.root_ino
            || FileType::from_raw_mode(cur_outer.st_mode) != FileType::Directory
            || cur_outer.st_mtime != approved.root_mtime_secs
            || cur_outer.st_mtime_nsec != approved.root_mtime_nsec
            || cur_root.st_dev != approved.root_dev
            || cur_root.st_ino != approved.root_ino
            || cur_root.st_mtime != approved.root_mtime_secs
            || cur_root.st_mtime_nsec != approved.root_mtime_nsec
        {
            return ContainerEmptyOutcome::Retained {
                reason: format!(
                    "Refusing cleanup: container modified, replaced, or relocated after inspection at {}",
                    approved.verified_path.display()
                ),
                kind: CleanerErrorKind::PolicyProtected,
            };
        }
        // R13-08: Preflight-verify EVERY approved child & descendant BEFORE deleting child #1!
        let map_fd_err = |err: FdRemoveError| -> (CleanerErrorKind, String) {
            match err {
                FdRemoveError::Protected(e) => (e.kind, e.message),
                FdRemoveError::EntryLimitExceeded(limit) => (
                    CleanerErrorKind::PolicyProtected,
                    format!(
                        "Refusing cleanup: container entry count exceeded approved budget ({limit}) at {}",
                        approved.verified_path.display()
                    ),
                ),
                FdRemoveError::PermissionDenied(m) | FdRemoveError::Io(m) => {
                    (CleanerErrorKind::PermissionOrIo, m)
                }
                FdRemoveError::RollbackFailed { msg, inner_qrel } => {
                    let resolved = if let Some(rel) = inner_qrel {
                        format!(
                            "{msg} (quarantine recovery path: {})",
                            format_recovery_path(&approved.verified_path.join(rel))
                        )
                    } else {
                        msg
                    };
                    (CleanerErrorKind::RollbackFailed, resolved)
                }
                FdRemoveError::Cancelled(m) => (CleanerErrorKind::Cancelled, m),
            }
        };
        if let Err(err) = preflight_inspected_dir_contents_fd(
            &approved.root_fd,
            approved.root_dev,
            &approved.verified_path,
            &approved.approved_children,
            true,
            Some(&self.cancel),
        ) {
            let (kind, reason) = map_fd_err(err);
            return ContainerEmptyOutcome::Retained { reason, kind };
        }
        let mut progress = RemovalProgress::default();
        #[cfg(test)]
        let child_cb = |removed: usize| {
            if removed == 1
                && let Some(h) = self
                    .after_first_child_removed_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            {
                h();
            }
        };
        match remove_inspected_dir_contents_fd_tracked(
            &approved.root_fd,
            approved.root_dev,
            &approved.verified_path,
            &approved.approved_children,
            &mut progress,
            Some(&self.cancel),
            #[cfg(test)]
            Some(&child_cb),
            #[cfg(test)]
            None,
        ) {
            Ok(()) => ContainerEmptyOutcome::Completed {
                bytes: approved.total_bytes,
            },
            Err(err) => {
                let (base_kind, reason) = map_fd_err(err);
                if progress.removed_entries > 0 {
                    let kind = match base_kind {
                        CleanerErrorKind::RollbackFailed => CleanerErrorKind::RollbackFailed,
                        CleanerErrorKind::Cancelled => CleanerErrorKind::Cancelled,
                        _ => CleanerErrorKind::PartialRemoval,
                    };
                    ContainerEmptyOutcome::PartialFailure {
                        removed_entries: progress.removed_entries,
                        removed_bytes: progress.removed_bytes,
                        reason,
                        kind,
                    }
                } else {
                    ContainerEmptyOutcome::Retained {
                        reason,
                        kind: base_kind,
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub fn empty_approved_scratch_container(
        &self,
        approved: &ApprovedScratchContainer,
    ) -> Result<(u64, String), ProtectedPathError> {
        match self.empty_approved_scratch_container_with_progress(approved) {
            ContainerEmptyOutcome::Completed { bytes } => Ok((
                bytes,
                format!(
                    "{} {} ({})",
                    if self.dry_run {
                        "[dry-run] would empty"
                    } else {
                        "emptied"
                    },
                    approved.verified_path.display(),
                    fmt_bytes(bytes)
                ),
            )),
            ContainerEmptyOutcome::Retained { reason, kind } => {
                Err(ProtectedPathError::with_kind(kind, reason))
            }
            ContainerEmptyOutcome::PartialFailure {
                removed_entries,
                removed_bytes,
                reason,
                kind,
            } => Err(ProtectedPathError::with_kind(
                kind,
                format!(
                    "Partial cleanup failure (removed {removed_entries} item(s), {} before abort): {reason}",
                    fmt_bytes(removed_bytes)
                ),
            )),
        }
    }

    /// Strict descriptor-relative regular-file deletion gated by `S_ISREG`, exact `(dev, ino)`
    /// identity, and minimum age (R11-05 / R13-04 — used for Aggressive Downloads installer pruning):
    /// NEVER follows symlinks, NEVER enters recursive directory deletion, re-verifies parent binding
    /// from trusted root BEFORE & AFTER atomic quarantine rename, and verifies exact `(dev, ino,
    /// S_ISREG, mtime_secs, mtime_nsec, age)` immediately before `unlinkat(..., 0)`.
    pub fn safe_delete_aged_regular_file(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
        expected_identity: Option<(u64, u64)>,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        if self.cancel.is_cancelled() {
            return Err(ProtectedPathError::cancelled(format!(
                "Cleanup cancelled before processing {}",
                target.display()
            )));
        }
        match fs::symlink_metadata(target) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((false, 0, "already absent".to_string()));
            }
            Err(e) => {
                return Err(ProtectedPathError::io(format!(
                    "Cannot stat {}: {e}",
                    target.display()
                )));
            }
        }
        let verified = self.resolve_target_fd(target, allowed_roots, false, true)?;
        if verified.file_type != FileType::RegularFile {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: target is not a regular file (S_ISREG required) at {}",
                verified.verified_path.display()
            )));
        }
        if let Some((exp_dev, exp_ino)) = expected_identity
            && (verified.dev != exp_dev || verified.ino != exp_ino)
        {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: concurrent file replacement (dev/ino mismatch) at {}",
                verified.verified_path.display()
            )));
        }
        let age_days = ((now_epoch_secs() - verified.mtime_secs as f64) / 86400.0).max(0.0);
        if age_days < min_age_days {
            return Ok((
                false,
                0,
                format!("retained recent file ({age_days:.1}d < {min_age_days:.1}d)"),
            ));
        }
        if self.dry_run {
            return Ok((
                true,
                verified.len,
                format!(
                    "[dry-run] would remove {} ({})",
                    verified.verified_path.display(),
                    fmt_bytes(verified.len)
                ),
            ));
        }
        #[cfg(test)]
        if let Some(hook) = self
            .after_inspect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook(&verified.verified_path);
        }
        if self.cancel.is_cancelled() {
            return Err(ProtectedPathError::cancelled(format!(
                "Cleanup cancelled before unlinking {}",
                verified.verified_path.display()
            )));
        }
        unlink_verified_non_dir_entry(
            self,
            &verified.root_path,
            &verified.rel_path,
            &verified.verified_path,
            verified.parent_ino,
            verified.leaf_name.as_c_str(),
            FileType::RegularFile,
            verified.dev,
            verified.ino,
            verified.mtime_secs,
            verified.mtime_nsec,
            Some(min_age_days),
        )?;
        Ok((
            true,
            verified.len,
            format!(
                "removed {} ({})",
                verified.verified_path.display(),
                fmt_bytes(verified.len)
            ),
        ))
    }

    /// Descriptor-bound aged privileged deletion strictly restricted to allowlisted system cache
    /// roots (`/var/cache/dnf5daemon-server`, `/var/lib/systemd/coredump`) (R17-04):
    /// computes the exact integer `max_mtime_secs` cutoff once, validates EVERY verified descriptor
    /// and recursive descendant against it during inspection, AND passes both `max_mtime_secs` and
    /// `min_age_days` into the privileged FD-relative helper for preflight & post-quarantine recheck!
    pub fn safe_delete_aged_privileged(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        self.safe_delete_inner(
            target,
            allowed_roots,
            false,
            false,
            true,
            Some(min_age_days),
            false,
            DEFAULT_MAX_INSPECT_ENTRIES,
            DEFAULT_MAX_INSPECT_DEPTH,
        )
    }

    pub fn safe_delete(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        allow_subuid: bool,
        use_sudo: bool,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        self.safe_delete_inner(
            target,
            allowed_roots,
            allow_symlink,
            allow_subuid,
            use_sudo,
            None,
            false,
            DEFAULT_MAX_INSPECT_ENTRIES,
            DEFAULT_MAX_INSPECT_DEPTH,
        )
    }

    /// Descriptor-relative age- and nested-Git-gated safe deletion (R9-04):
    /// inspects ALL descendants on the exact open directory FD (`openat2(BENEATH|NO_SYMLINKS|NO_XDEV)`),
    /// rejecting and retaining the candidate if ANY descendant was modified within `min_age_days`,
    /// ANY `.git` file/dir/symlink exists at ANY depth, ANY descendant is unreadable/crosses mounts,
    /// or traversal exceeds `max_entries`/`max_depth`! Identical predicate runs in both dry-run and live mode.
    pub fn safe_delete_aged_no_git_with_limits(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
        allow_subuid: bool,
        max_entries: usize,
        max_depth: usize,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        self.safe_delete_inner(
            target,
            allowed_roots,
            false,
            allow_subuid,
            false,
            Some(min_age_days),
            true,
            max_entries,
            max_depth,
        )
    }

    pub fn safe_delete_aged_no_git(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        min_age_days: f64,
        allow_subuid: bool,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        self.safe_delete_aged_no_git_with_limits(
            target,
            allowed_roots,
            min_age_days,
            allow_subuid,
            DEFAULT_MAX_INSPECT_ENTRIES,
            DEFAULT_MAX_INSPECT_DEPTH,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn safe_delete_inner(
        &self,
        target: &Path,
        allowed_roots: &[PathBuf],
        allow_symlink: bool,
        allow_subuid: bool,
        use_sudo: bool,
        min_age_days: Option<f64>,
        forbid_nested_git: bool,
        max_entries: usize,
        max_depth: usize,
    ) -> Result<(bool, u64, String), ProtectedPathError> {
        if self.cancel.is_cancelled() {
            return Err(ProtectedPathError::cancelled(format!(
                "Cleanup cancelled before processing {}",
                target.display()
            )));
        }
        match fs::symlink_metadata(target) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((false, 0, "already absent".to_string()));
            }
            Err(e) => {
                return Err(ProtectedPathError::io(format!(
                    "Cannot stat {}: {e}",
                    target.display()
                )));
            }
        }
        let verified = self.resolve_target_fd(target, allowed_roots, allow_symlink, true)?;
        if forbid_nested_git && verified.leaf_name.as_bytes() == b".git" {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: candidate leaf is a .git entry at {}",
                verified.verified_path.display()
            )));
        }
        let is_link = verified.file_type == FileType::Symlink;
        let is_dir = verified.file_type == FileType::Directory;

        let strict_aged_policy = min_age_days.is_some() || forbid_nested_git;
        // R17-04: Compute exact integer Unix-epoch cutoff once so descriptor inspection AND the
        // privileged helper enforce the exact same deterministic age boundary!
        let max_mtime_secs: Option<i64> =
            min_age_days.map(|days| (now_epoch_secs() - days.max(0.0) * 86400.0).floor() as i64);
        // Inspect entire directory subtree via openat2(BENEATH|NO_SYMLINKS|NO_XDEV) — ALWAYS fails
        // closed on nested mounts, symlink traps, unreadable directories, vanishing entries, and caps!
        let (est, newest_mtime, has_nested_git, inspected_entries) = if is_link {
            (0, verified.mtime_secs, false, Vec::new())
        } else if is_dir {
            let tfd = verified
                .target_fd
                .as_ref()
                .ok_or_else(|| ProtectedPathError::io("Missing verified directory descriptor"))?;
            let insp = if max_entries == DEFAULT_MAX_INSPECT_ENTRIES
                && max_depth == DEFAULT_MAX_INSPECT_DEPTH
            {
                inspect_dir_subtree_fd(
                    tfd,
                    verified.dev,
                    &verified.verified_path,
                    verified.mtime_secs,
                )?
            } else {
                inspect_dir_subtree_fd_with_limits(
                    tfd,
                    verified.dev,
                    &verified.verified_path,
                    verified.mtime_secs,
                    max_entries,
                    max_depth,
                )?
            };
            (
                insp.total_bytes,
                insp.newest_mtime_secs,
                insp.has_nested_git,
                insp.entries,
            )
        } else {
            (verified.len, verified.mtime_secs, false, Vec::new())
        };

        if forbid_nested_git && has_nested_git {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: nested .git repository detected inside {}",
                verified.verified_path.display()
            )));
        }
        if let Some(cutoff) = max_mtime_secs
            && newest_mtime > cutoff
        {
            let age_days = ((now_epoch_secs() - newest_mtime as f64) / 86400.0).max(0.0);
            return Ok((
                false,
                0,
                format!(
                    "retained recent descendant ({:.1}d < {:.1}d)",
                    age_days,
                    min_age_days.unwrap_or(0.0)
                ),
            ));
        }

        if self.dry_run {
            return Ok((
                true,
                est,
                format!(
                    "[dry-run] would remove {} ({})",
                    verified.verified_path.display(),
                    fmt_bytes(est)
                ),
            ));
        }

        #[cfg(test)]
        if let Some(hook) = self
            .after_inspect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook(&verified.verified_path);
        }
        if self.cancel.is_cancelled() {
            return Err(ProtectedPathError::cancelled(format!(
                "Cleanup cancelled before deleting {}",
                verified.verified_path.display()
            )));
        }

        // Non-directory (regular file or allowed Trash symlink):
        // R13-04: EVERY unprivileged regular-file deletion (whether `safe_delete` or aged/no-git)
        // re-resolves parent binding from trusted root BEFORE & AFTER atomic quarantine rename and
        // verifies exact `(S_ISREG, dev, ino, mtime_secs, mtime_nsec)` before unlinking!
        if is_link || !is_dir {
            if use_sudo {
                if forbid_nested_git {
                    return Err(ProtectedPathError::policy(
                        "Refusing privileged fallback for inventory-verified user scratch deletion",
                    ));
                }
                return remove_privileged_file(
                    &verified.parent_fd,
                    &verified.root_path,
                    &verified.rel_path,
                    &verified.verified_path,
                    verified.dev,
                    verified.ino,
                    verified.mtime_secs,
                    verified.mtime_nsec,
                    max_mtime_secs,
                    min_age_days,
                    is_link,
                    est,
                    &self.env,
                    &self.console,
                    &self.cancel,
                );
            }
            // R13-04 / R15-04: EVERY unprivileged non-directory deletion (regular files AND
            // permitted Trash symlinks!) uses root-anchored parent-binding + atomic quarantine
            // rename + exact `(file_type, dev, ino, mtime_secs, mtime_nsec)` verification before
            // unlinking — never following symlink targets and never directly unlinking by old name!
            unlink_verified_non_dir_entry(
                self,
                &verified.root_path,
                &verified.rel_path,
                &verified.verified_path,
                verified.parent_ino,
                verified.leaf_name.as_c_str(),
                verified.file_type,
                verified.dev,
                verified.ino,
                verified.mtime_secs,
                verified.mtime_nsec,
                min_age_days,
            )?;
            return Ok((
                true,
                est,
                format!(
                    "removed {} ({})",
                    verified.verified_path.display(),
                    fmt_bytes(est)
                ),
            ));
        }

        // Privileged directory removal: FD-relative `(dev, ino, mtime)`-pinned helper with
        // complete inspected inventory + age cutoff, allowlisted system cache roots ONLY!
        // NEVER permitted for user-scratch `forbid_nested_git` deletions (R10-05 / R17-04)!
        if use_sudo {
            if forbid_nested_git {
                return Err(ProtectedPathError::policy(
                    "Refusing privileged fallback for inventory-verified user scratch deletion",
                ));
            }
            let tfd = verified
                .target_fd
                .as_ref()
                .ok_or_else(|| ProtectedPathError::io("Missing verified directory descriptor"))?;
            return remove_privileged_dir(
                tfd,
                &verified.root_path,
                &verified.rel_path,
                &verified.verified_path,
                verified.dev,
                verified.ino,
                verified.mtime_secs,
                verified.mtime_nsec,
                &inspected_entries,
                forbid_nested_git,
                max_mtime_secs,
                min_age_days,
                est,
                &self.env,
                &self.console,
                &self.cancel,
            );
        }

        // Unprivileged directory removal (ALL recursive paths — R11-04 / R12-04 / R13-08 / R14-04):
        // ALWAYS re-resolve authorized parent from `verified.root_path` via
        // `openat2(BENEATH|NO_SYMLINKS|NO_XDEV)` BEFORE & AFTER atomic quarantine rename, run
        // whole-tree `preflight_inspected_dir_contents_fd()`, and delete ONLY the bounded inspected
        // inventory via `remove_inspected_dir_contents_fd_tracked()` (zero live re-enumeration!).
        let target_fd = verified
            .target_fd
            .ok_or_else(|| ProtectedPathError::io("Missing verified directory descriptor"))?;
        let live_parent_pre = reverify_parent_binding_from_root(
            &verified.root_path,
            &verified.rel_path,
            verified.dev,
            verified.parent_ino,
        )?;
        let pre_outer = statat(
            &live_parent_pre,
            verified.leaf_name.as_c_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| match e {
            Errno::NOENT => ProtectedPathError::policy(format!(
                "Refusing deletion: outer directory moved or vanished at {}: {e}",
                verified.verified_path.display()
            )),
            _ => ProtectedPathError::io(format!(
                "Refusing deletion: cannot stat outer directory at {}: {e}",
                verified.verified_path.display()
            )),
        })?;
        if pre_outer.st_dev != verified.dev
            || pre_outer.st_ino != verified.ino
            || FileType::from_raw_mode(pre_outer.st_mode) != FileType::Directory
        {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: outer directory moved or replaced before descent at {}",
                verified.verified_path.display()
            )));
        }
        if pre_outer.st_mtime != verified.mtime_secs
            || pre_outer.st_mtime_nsec != verified.mtime_nsec
        {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: directory modified after inspection at {}",
                verified.verified_path.display()
            )));
        }
        let cur_root = fstat(&target_fd).map_err(|e| {
            ProtectedPathError::io(format!(
                "Refusing deletion: fstat failed for {}: {e}",
                verified.verified_path.display()
            ))
        })?;
        if cur_root.st_dev != verified.dev
            || cur_root.st_ino != verified.ino
            || cur_root.st_mtime != verified.mtime_secs
            || cur_root.st_mtime_nsec != verified.mtime_nsec
        {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: directory modified after inspection at {}",
                verified.verified_path.display()
            )));
        }

        // Attempts to restore the quarantined directory entry name back to `leaf_name` (note: if
        // failure occurred mid-removal, already-unlinked children cannot be recovered; any
        // rollback rename error is surfaced verbatim with `CleanerErrorKind::RollbackFailed` and
        // the full quarantine recovery path!).
        let attach_rollback_with_inner = |base_kind: CleanerErrorKind,
                                          base_msg: String,
                                          progress: RemovalProgress,
                                          qopt: &Option<CString>,
                                          inner_qrel: Option<&Path>|
         -> ProtectedPathError {
            let final_kind = if progress.removed_entries > 0
                && !matches!(
                    base_kind,
                    CleanerErrorKind::RollbackFailed | CleanerErrorKind::Cancelled
                ) {
                CleanerErrorKind::PartialRemoval
            } else {
                base_kind
            };
            let full_msg = if progress.removed_entries > 0 {
                format!(
                    "Partial cleanup failure (removed {} item(s), {} before abort): {base_msg}",
                    progress.removed_entries,
                    fmt_bytes(progress.removed_bytes)
                )
            } else {
                base_msg
            };
            let Some(q) = qopt.as_ref() else {
                if let Some(rel) = inner_qrel {
                    return ProtectedPathError::rollback_failed(format!(
                        "{full_msg} (quarantine recovery path: {})",
                        format_recovery_path(&verified.verified_path.join(rel))
                    ));
                }
                return ProtectedPathError::with_kind(final_kind, full_msg);
            };
            let recovery_path = verified
                .verified_path
                .parent()
                .unwrap_or(&verified.root_path)
                .join(OsStr::from_bytes(q.as_bytes()));
            // R18-06 / R21-02 / R23-03: Verify exact `(Directory, dev, ino)` before reverse-renaming
            // `q -> leaf_name`, and format unambiguous recovery path(s) ONLY AFTER knowing whether
            // the outer directory was restored or stayed quarantined!
            match safe_rollback_rename_fd(
                &live_parent_pre,
                q.as_c_str(),
                verified.leaf_name.as_c_str(),
                FileType::Directory,
                verified.dev,
                verified.ino,
                &recovery_path,
            ) {
                Ok(()) => {
                    if let Some(rel) = inner_qrel {
                        ProtectedPathError::rollback_failed(format!(
                            "{full_msg} (quarantine recovery path: {})",
                            format_recovery_path(&verified.verified_path.join(rel))
                        ))
                    } else {
                        ProtectedPathError::with_kind(final_kind, full_msg)
                    }
                }
                Err(rb_msg) => {
                    if let Some(rel) = inner_qrel {
                        let inner_abs = recovery_path.join(rel);
                        ProtectedPathError::rollback_failed(format!(
                            "{full_msg}; {rb_msg} (quarantine recovery path: {}, {})",
                            format_recovery_path(&recovery_path),
                            format_recovery_path(&inner_abs)
                        ))
                    } else {
                        ProtectedPathError::rollback_failed(format!("{full_msg}; {rb_msg}"))
                    }
                }
            }
        };
        let attach_rollback = |base_kind: CleanerErrorKind,
                               base_msg: String,
                               progress: RemovalProgress,
                               qopt: &Option<CString>|
         -> ProtectedPathError {
            attach_rollback_with_inner(base_kind, base_msg, progress, qopt, None)
        };

        let qname = next_quarantine_name()?;
        renameat_with(
            &live_parent_pre,
            verified.leaf_name.as_c_str(),
            &live_parent_pre,
            qname.as_c_str(),
            RenameFlags::NOREPLACE,
        )
        .map_err(|e| match e {
            Errno::NOENT => ProtectedPathError::policy(format!(
                "Refusing deletion: outer directory moved before atomic quarantine at {}: {e}",
                verified.verified_path.display()
            )),
            Errno::ACCESS | Errno::PERM => ProtectedPathError::io(format!(
                "Permission denied quarantining directory {}: {e}",
                verified.verified_path.display()
            )),
            other => ProtectedPathError::io(format!(
                "Atomic directory quarantine rename failed at {}: {other}",
                verified.verified_path.display()
            )),
        })?;
        let quarantine_name = Some(qname.clone());

        // R12-04: Re-resolve authorized parent from trusted root AFTER quarantine rename too!
        let live_parent_post = match reverify_parent_binding_from_root(
            &verified.root_path,
            &verified.rel_path,
            verified.dev,
            verified.parent_ino,
        ) {
            Ok(fd) => fd,
            Err(e) => {
                return Err(attach_rollback(
                    e.kind,
                    e.message,
                    RemovalProgress::default(),
                    &quarantine_name,
                ));
            }
        };
        let q_st = match statat(
            &live_parent_post,
            qname.as_c_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(s) => s,
            Err(e) => {
                return Err(attach_rollback(
                    CleanerErrorKind::PermissionOrIo,
                    format!(
                        "Refusing deletion: quarantine verification failed at {}: {e}",
                        verified.verified_path.display()
                    ),
                    RemovalProgress::default(),
                    &quarantine_name,
                ));
            }
        };
        let post_q_root = match fstat(&target_fd) {
            Ok(s) => s,
            Err(e) => {
                return Err(attach_rollback(
                    CleanerErrorKind::PermissionOrIo,
                    format!(
                        "Refusing deletion: post-quarantine fstat failed at {}: {e}",
                        verified.verified_path.display()
                    ),
                    RemovalProgress::default(),
                    &quarantine_name,
                ));
            }
        };
        if q_st.st_dev != verified.dev
            || q_st.st_ino != verified.ino
            || FileType::from_raw_mode(q_st.st_mode) != FileType::Directory
            || post_q_root.st_dev != verified.dev
            || post_q_root.st_ino != verified.ino
            || post_q_root.st_mtime != verified.mtime_secs
            || post_q_root.st_mtime_nsec != verified.mtime_nsec
        {
            return Err(attach_rollback(
                CleanerErrorKind::PolicyProtected,
                format!(
                    "Refusing deletion: concurrent replacement detected during quarantine at {}",
                    verified.verified_path.display()
                ),
                RemovalProgress::default(),
                &quarantine_name,
            ));
        }
        #[cfg(test)]
        if let Some(hook) = self
            .after_quarantine_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let q_path = verified
                .verified_path
                .parent()
                .unwrap_or(&verified.root_path)
                .join(qname.to_string_lossy().as_ref());
            hook(&q_path, &verified.verified_path);
        }

        if self.cancel.is_cancelled() {
            return Err(attach_rollback(
                CleanerErrorKind::Cancelled,
                format!(
                    "Cleanup cancelled before emptying {}",
                    verified.verified_path.display()
                ),
                RemovalProgress::default(),
                &quarantine_name,
            ));
        }

        // R13-08 / R14-04 / R18-03: Preflight-verify entire pinned tree BEFORE removing child #1,
        // then delete strictly via bounded cancel-aware `remove_inspected_dir_contents_fd_tracked()`!
        let mut dir_progress = RemovalProgress::default();
        #[cfg(test)]
        let child_cb = |removed: usize| {
            if removed == 1
                && let Some(h) = self
                    .after_first_child_removed_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            {
                h();
            }
        };
        #[cfg(test)]
        let outer_q_abs_for_nested = verified
            .verified_path
            .parent()
            .unwrap_or(&verified.root_path)
            .join(qname.to_string_lossy().as_ref());
        #[cfg(test)]
        let nested_q_cb = |inner_qrel: &Path, orig_rel: &Path| {
            if let Some(h) = self
                .after_nested_quarantine_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let inner_q_abs = outer_q_abs_for_nested.join(inner_qrel);
                let orig_abs = outer_q_abs_for_nested.join(orig_rel);
                h(&inner_q_abs, &orig_abs);
            }
        };
        let rm_res = if let Err(err) = preflight_inspected_dir_contents_fd(
            &target_fd,
            verified.dev,
            &verified.verified_path,
            &inspected_entries,
            forbid_nested_git,
            Some(&self.cancel),
        ) {
            Err(err)
        } else {
            remove_inspected_dir_contents_fd_tracked(
                &target_fd,
                verified.dev,
                &verified.verified_path,
                &inspected_entries,
                &mut dir_progress,
                Some(&self.cancel),
                #[cfg(test)]
                Some(&child_cb),
                #[cfg(test)]
                Some(&nested_q_cb),
            )
        };

        match rm_res {
            Ok(()) => {
                // R19-04: Check cancellation immediately after traversal and right before final
                // `REMOVEDIR` so a signal arriving after the last child never deletes the outer dir!
                if self.cancel.is_cancelled() {
                    return Err(attach_rollback(
                        CleanerErrorKind::Cancelled,
                        format!(
                            "Cleanup cancelled before final rmdir of {}",
                            verified.verified_path.display()
                        ),
                        dir_progress,
                        &quarantine_name,
                    ));
                }
                match read_dir_entry_names(&target_fd, Some(0)) {
                    Ok(rem) if rem.is_empty() => {}
                    _ => {
                        return Err(attach_rollback(
                            CleanerErrorKind::PolicyProtected,
                            format!(
                                "Refusing final rmdir: uninspected entry raced into {}",
                                verified.verified_path.display()
                            ),
                            dir_progress,
                            &quarantine_name,
                        ));
                    }
                }
                let final_leaf = qname.as_c_str();
                // Verify outer directory inode did not swap before unlinking leaf
                let cur = statat(&live_parent_pre, final_leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(
                    |e| {
                        attach_rollback(
                            CleanerErrorKind::PermissionOrIo,
                            format!("post-statat failed: {e}"),
                            dir_progress,
                            &quarantine_name,
                        )
                    },
                )?;
                if cur.st_ino != verified.ino || cur.st_dev != verified.dev {
                    return Err(attach_rollback(
                        CleanerErrorKind::PolicyProtected,
                        format!(
                            "Refusing final rmdir: directory replaced at {}",
                            verified.verified_path.display()
                        ),
                        dir_progress,
                        &quarantine_name,
                    ));
                }
                if self.cancel.is_cancelled() {
                    return Err(attach_rollback(
                        CleanerErrorKind::Cancelled,
                        format!(
                            "Cleanup cancelled immediately before final rmdir of {}",
                            verified.verified_path.display()
                        ),
                        dir_progress,
                        &quarantine_name,
                    ));
                }
                drop(target_fd);
                unlinkat(&live_parent_pre, final_leaf, AtFlags::REMOVEDIR).map_err(|e| {
                    attach_rollback(
                        CleanerErrorKind::PermissionOrIo,
                        format!("unlinkat(REMOVEDIR) failed: {e}"),
                        dir_progress,
                        &quarantine_name,
                    )
                })?;
                Ok((
                    true,
                    est,
                    format!(
                        "removed {} ({})",
                        verified.verified_path.display(),
                        fmt_bytes(est)
                    ),
                ))
            }
            Err(FdRemoveError::Protected(e)) => Err(attach_rollback(
                e.kind,
                e.message,
                dir_progress,
                &quarantine_name,
            )),
            Err(FdRemoveError::EntryLimitExceeded(limit)) => Err(attach_rollback(
                CleanerErrorKind::PolicyProtected,
                format!(
                    "Refusing deletion: directory entry count exceeded verified budget ({limit}) at {}",
                    verified.verified_path.display()
                ),
                dir_progress,
                &quarantine_name,
            )),
            Err(FdRemoveError::RollbackFailed { msg, inner_qrel }) => {
                Err(attach_rollback_with_inner(
                    CleanerErrorKind::RollbackFailed,
                    msg,
                    dir_progress,
                    &quarantine_name,
                    inner_qrel.as_deref(),
                ))
            }
            Err(FdRemoveError::Cancelled(msg)) => Err(attach_rollback(
                CleanerErrorKind::Cancelled,
                msg,
                dir_progress,
                &quarantine_name,
            )),
            Err(FdRemoveError::PermissionDenied(msg)) => {
                if strict_aged_policy
                    || dir_progress.removed_entries > 0
                    || !allow_subuid
                    || !system_bin_exists(PODMAN_BIN)
                {
                    return Err(attach_rollback(
                        CleanerErrorKind::PermissionOrIo,
                        msg,
                        dir_progress,
                        &quarantine_name,
                    ));
                }
                // R19-07 / Neon R19-02: Identity-verified rollback BEFORE handing off to FD-relative
                // podman helper — refuse to reverse-rename an unrelated replacement over original name!
                let recovery_path = verified
                    .verified_path
                    .parent()
                    .unwrap_or(&verified.root_path)
                    .join(qname.to_string_lossy().as_ref());
                if let Err(rb_msg) = safe_rollback_rename_fd(
                    &live_parent_pre,
                    qname.as_c_str(),
                    verified.leaf_name.as_c_str(),
                    FileType::Directory,
                    verified.dev,
                    verified.ino,
                    &recovery_path,
                ) {
                    return Err(ProtectedPathError::rollback_failed(format!(
                        "{msg}; {rb_msg}"
                    )));
                }
                verify_fd_matches_path(&target_fd, &verified.verified_path)?;
                assert_no_mount_boundary(&verified.root_path, &verified.verified_path)?;
                drop(target_fd);
                let recheck =
                    self.resolve_target_fd(&verified.verified_path, allowed_roots, false, true)?;
                if recheck.ino != verified.ino
                    || recheck.dev != verified.dev
                    || recheck.mtime_secs != verified.mtime_secs
                    || recheck.mtime_nsec != verified.mtime_nsec
                {
                    return Err(ProtectedPathError::policy(format!(
                        "Refusing podman unshare fallback: concurrent replacement or modification at {}",
                        verified.verified_path.display()
                    )));
                }
                remove_via_podman_unshare(
                    &recheck.root_path,
                    &recheck.rel_path,
                    &recheck.verified_path,
                    recheck.dev,
                    recheck.ino,
                    recheck.mtime_secs,
                    recheck.mtime_nsec,
                    &inspected_entries,
                    forbid_nested_git,
                    max_mtime_secs,
                    min_age_days,
                    est,
                    &self.env,
                    &self.console,
                    &self.cancel,
                )
            }
            Err(FdRemoveError::Io(msg)) => Err(attach_rollback(
                CleanerErrorKind::PermissionOrIo,
                msg,
                dir_progress,
                &quarantine_name,
            )),
        }
    }
}
