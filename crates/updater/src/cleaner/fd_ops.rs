use crate::sys::CancelToken;
use rustix::fd::{AsFd, AsRawFd, OwnedFd};
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RawDir, RenameFlags, ResolveFlags, SeekFrom, Stat, fstat,
    openat, openat2, renameat_with, seek, statat, unlinkat,
};
use rustix::io::Errno;
use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static QUARANTINE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generate a process-unique atomic quarantine leaf name `.ai-control-rm-<pid>-<seq>` shared
/// across top-level and nested parent-FD file/directory quarantines (R14-04).
pub(crate) fn next_quarantine_name() -> Result<CString, ProtectedPathError> {
    let qname_str = format!(
        ".ai-control-rm-{}-{:x}",
        std::process::id(),
        QUARANTINE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    CString::new(qname_str)
        .map_err(|_| ProtectedPathError::io("Internal error building quarantine name"))
}

/// Typed classification for cleaner errors so callers never rely on brittle substring checks to
/// separate intentional policy retentions from actionable permission/I/O, partial-removal,
/// cancellation, or quarantine-rollback failures (R14-11 / R17-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanerErrorKind {
    PolicyProtected,
    PermissionOrIo,
    PartialRemoval,
    RollbackFailed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct ProtectedPathError {
    pub message: String,
    pub kind: CleanerErrorKind,
}

impl ProtectedPathError {
    pub fn policy(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            kind: CleanerErrorKind::PolicyProtected,
        }
    }

    pub fn io(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            kind: CleanerErrorKind::PermissionOrIo,
        }
    }

    pub fn rollback_failed(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            kind: CleanerErrorKind::RollbackFailed,
        }
    }

    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            kind: CleanerErrorKind::Cancelled,
        }
    }

    pub fn with_kind(kind: CleanerErrorKind, msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            kind,
        }
    }

    /// True for actionable failures (`PermissionOrIo`, `PartialRemoval`, `RollbackFailed`) that
    /// cleanup tasks MUST surface instead of silently discarding (R14-11).
    pub fn is_actionable(&self) -> bool {
        !matches!(self.kind, CleanerErrorKind::PolicyProtected)
    }
}

impl std::fmt::Display for ProtectedPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProtectedPathError {}

#[derive(Debug)]
pub enum FdRemoveError {
    Protected(ProtectedPathError),
    PermissionDenied(String),
    EntryLimitExceeded(usize),
    Io(String),
    RollbackFailed {
        msg: String,
        inner_qrel: Option<PathBuf>,
    },
    Cancelled(String),
}

fn push_escaped_utf8_segment(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

/// Unambiguously and reversibly format raw Unix path bytes (R23-03):
/// - `\` -> `\\`, `\n` -> `\n`, `\r` -> `\r`, `\t` -> `\t`
/// - Any other ASCII control byte (`< 0x20` or `0x7f`) or invalid UTF-8 byte -> `\xNN`
/// - Valid printable UTF-8 -> verbatim
///
/// Produces distinct injective outputs for `b"bad\xffsub"` vs `b"bad\\xffsub"`!
pub(crate) fn format_recovery_path_bytes(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut slice = raw;
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(valid) => {
                push_escaped_utf8_segment(&mut out, valid);
                break;
            }
            Err(err) => {
                let (valid, rest) = slice.split_at(err.valid_up_to());
                if let Ok(s) = std::str::from_utf8(valid) {
                    push_escaped_utf8_segment(&mut out, s);
                }
                let bad_len = err.error_len().unwrap_or(rest.len());
                for &b in &rest[..bad_len] {
                    out.push_str(&format!("\\x{b:02x}"));
                }
                slice = &rest[bad_len..];
            }
        }
    }
    out
}

/// Format a Unix `Path` via unambiguous reversible escaping (`format_recovery_path_bytes`, R23-03).
pub(crate) fn format_recovery_path(p: &Path) -> String {
    format_recovery_path_bytes(p.as_os_str().as_bytes())
}

/// Verify that quarantined entry `qname` inside `parent_fd` STILL matches exact
/// `(expected_type, expected_dev, expected_ino)` before reverse-renaming `qname -> orig_name`
/// (R18-06 / R23-03). Refuses to move an unrelated replacement entry back over `orig_name`!
pub(crate) fn safe_rollback_rename_fd<Fd: AsFd>(
    parent_fd: Fd,
    qname: &CStr,
    orig_name: &CStr,
    expected_type: FileType,
    expected_dev: u64,
    expected_ino: u64,
    recovery_path: &Path,
) -> Result<(), String> {
    let recovery_fmt = format_recovery_path(recovery_path);
    let st = statat(&parent_fd, qname, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
        format!("quarantine rollback failed — quarantined entry missing at {recovery_fmt} ({e})")
    })?;
    if FileType::from_raw_mode(st.st_mode) != expected_type
        || st.st_dev != expected_dev
        || st.st_ino != expected_ino
    {
        return Err(format!(
            "quarantine rollback refused — identity mismatch at {recovery_fmt} (not renaming unrelated entry over target)"
        ));
    }
    renameat_with(
        &parent_fd,
        qname,
        &parent_fd,
        orig_name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| {
        format!("quarantine rollback failed — remaining data quarantined at {recovery_fmt} ({e})")
    })
}

impl From<ProtectedPathError> for FdRemoveError {
    fn from(e: ProtectedPathError) -> Self {
        Self::Protected(e)
    }
}

/// Unescape octal escapes (e.g. `\040` for space) used by Linux `/proc/self/mountinfo`,
/// preserving raw non-UTF-8 filename bytes via `OsString::from_vec`.
fn unescape_mountinfo_path(raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Parse mount points from `/proc/self/mountinfo` (field 5 in standard Linux mountinfo format).
pub fn parse_mountinfo_points(content: &str) -> Result<Vec<PathBuf>, ProtectedPathError> {
    let mut points = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let _id = fields.next();
        let _parent = fields.next();
        let _dev = fields.next();
        let _root = fields.next();
        let Some(mp) = fields.next() else {
            return Err(ProtectedPathError::policy(
                "Malformed /proc/self/mountinfo entry (failing closed)",
            ));
        };
        points.push(unescape_mountinfo_path(mp));
    }
    if points.is_empty() {
        return Err(ProtectedPathError::policy(
            "Empty /proc/self/mountinfo (failing closed)",
        ));
    }
    Ok(points)
}

/// Verify no mount boundary (including same-device bind mounts!) separates `root` from `target`,
/// and no mount point sits at or inside `target`. Fails closed if mount table is unavailable.
pub fn assert_no_mount_boundary_with_table(
    root: &Path,
    target: &Path,
    mountinfo_content: &str,
) -> Result<(), ProtectedPathError> {
    let points = parse_mountinfo_points(mountinfo_content)?;
    let owning_mount = |p: &Path| -> Option<PathBuf> {
        points
            .iter()
            .filter(|mp| p == *mp || p.starts_with(mp))
            .max_by_key(|mp| mp.as_os_str().len())
            .cloned()
    };
    let root_mp = owning_mount(root).ok_or_else(|| {
        ProtectedPathError::policy(format!(
            "Could not resolve owning mount for root {} (failing closed)",
            root.display()
        ))
    })?;
    let target_mp = owning_mount(target).ok_or_else(|| {
        ProtectedPathError::policy(format!(
            "Could not resolve owning mount for target {} (failing closed)",
            target.display()
        ))
    })?;
    if root_mp != target_mp {
        return Err(ProtectedPathError::policy(format!(
            "Refusing deletion: mount boundary between {} ({}) and {} ({})",
            root.display(),
            root_mp.display(),
            target.display(),
            target_mp.display()
        )));
    }
    for mp in &points {
        if *mp == target || (mp.starts_with(target) && *mp != root_mp) {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: mount point {} is at or beneath target {}",
                mp.display(),
                target.display()
            )));
        }
    }
    Ok(())
}

pub fn assert_no_mount_boundary(root: &Path, target: &Path) -> Result<(), ProtectedPathError> {
    let content = fs::read_to_string("/proc/self/mountinfo").map_err(|e| {
        ProtectedPathError::io(format!(
            "Cannot read /proc/self/mountinfo to verify mount boundaries (failing closed): {e}"
        ))
    })?;
    assert_no_mount_boundary_with_table(root, target, &content)
}

/// Open an independently trusted base directory `root` from `/` using `openat2` with
/// `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` — fails closed if ANY ancestor or `root` itself is a symlink!
pub fn open_trusted_root_fd(root: &Path) -> Result<(OwnedFd, Stat), ProtectedPathError> {
    if !root.is_absolute() || root == Path::new("/") {
        return Err(ProtectedPathError::policy(format!(
            "Invalid allowed root: {}",
            root.display()
        )));
    }
    let rel = root.strip_prefix("/").map_err(|_| {
        ProtectedPathError::policy(format!("Allowed root not absolute: {}", root.display()))
    })?;
    let slash_fd = openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| ProtectedPathError::io(format!("open(/) failed: {e}")))?;

    let root_fd = openat2(
        &slash_fd,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| match e {
        Errno::ACCESS | Errno::PERM => ProtectedPathError::io(format!(
            "Refusing allowed root {} (permission denied: {e})",
            root.display()
        )),
        _ => ProtectedPathError::policy(format!(
            "Refusing allowed root {} (openat2 NO_SYMLINKS failed: {e})",
            root.display()
        )),
    })?;
    let st = fstat(&root_fd).map_err(|e| {
        ProtectedPathError::io(format!("fstat root {} failed: {e}", root.display()))
    })?;
    Ok((root_fd, st))
}

/// Open a relative directory beneath `base_fd` enforcing `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV`.
pub fn open_beneath_dir_fd<Fd: AsFd>(
    base_fd: Fd,
    rel: &Path,
    display_ctx: &Path,
) -> Result<OwnedFd, FdRemoveError> {
    openat2(
        base_fd,
        rel,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map_err(|e| match e {
        Errno::LOOP => FdRemoveError::Protected(ProtectedPathError::policy(format!(
            "Refusing symlink traversal beneath {}: {}",
            display_ctx.display(),
            rel.display()
        ))),
        Errno::XDEV => FdRemoveError::Protected(ProtectedPathError::policy(format!(
            "Refusing mount boundary crossing (RESOLVE_NO_XDEV) beneath {}: {}",
            display_ctx.display(),
            rel.display()
        ))),
        Errno::ACCESS | Errno::PERM => FdRemoveError::PermissionDenied(format!(
            "Unreadable directory beneath {}: {} ({e})",
            display_ctx.display(),
            rel.display()
        )),
        Errno::NOTDIR => FdRemoveError::Protected(ProtectedPathError::policy(format!(
            "Expected directory beneath {}: {}",
            display_ctx.display(),
            rel.display()
        ))),
        other => FdRemoveError::Io(format!(
            "openat2 failed beneath {} for {}: {other}",
            display_ctx.display(),
            rel.display()
        )),
    })
}

/// Stream entry names (excluding `.` and `..`) from an open directory FD using `RawDir`.
/// When `max_entries` is `Some(limit)`, aborts IMMEDIATELY on entry `limit + 1` with
/// `FdRemoveError::EntryLimitExceeded(limit)` without reading further `getdents64` chunks or
/// allocating beyond `O(min(entries, limit))` memory (R10-09).
pub fn read_dir_entry_names<Fd: AsFd>(
    dir_fd: Fd,
    max_entries: Option<usize>,
) -> Result<Vec<CString>, FdRemoveError> {
    seek(&dir_fd, SeekFrom::Start(0))
        .map_err(|e| FdRemoveError::Io(format!("lseek(dirfd, 0) failed: {e}")))?;
    let mut buf = Vec::with_capacity(8192);
    let mut names = Vec::new();
    'read: loop {
        'resize: {
            let mut iter = RawDir::new(&dir_fd, buf.spare_capacity_mut());
            while let Some(entry_res) = iter.next() {
                let entry = match entry_res {
                    Err(Errno::INVAL) => break 'resize,
                    Err(Errno::ACCESS | Errno::PERM) => {
                        return Err(FdRemoveError::PermissionDenied(
                            "Permission denied reading directory entries".to_string(),
                        ));
                    }
                    Err(e) => {
                        return Err(FdRemoveError::Io(format!("getdents64 failed: {e}")));
                    }
                    Ok(e) => e,
                };
                let cname: &CStr = entry.file_name();
                let bytes = cname.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                if let Some(limit) = max_entries
                    && names.len() >= limit
                {
                    return Err(FdRemoveError::EntryLimitExceeded(limit));
                }
                names.push(cname.to_owned());
            }
            break 'read;
        }
        let next_cap = buf.capacity().saturating_mul(2).max(16384);
        buf.reserve(next_cap);
    }
    Ok(names)
}

/// Generous yet bounded traversal caps for recursive FD-relative subtree inspection (R9-04/R10-09).
/// Exceeding either limit fails CLOSED immediately without reading past the budget.
pub const DEFAULT_MAX_INSPECT_ENTRIES: usize = 200_000;
pub const DEFAULT_MAX_INSPECT_DEPTH: usize = 64;

/// Bounded identity-and-mtime record captured during FD-relative inspection so subsequent deletion
/// ONLY removes entries that were actually inspected and verified unchanged (R10-05 / R13-08).
#[derive(Debug, Clone)]
pub struct InspectedEntry {
    pub name: CString,
    pub dev: u64,
    pub ino: u64,
    pub file_type: FileType,
    pub mtime_secs: i64,
    pub mtime_nsec: u64,
    pub size_bytes: u64,
    pub children: Option<Vec<InspectedEntry>>,
}

/// Progress counter for inventory-verified directory emptying so mid-removal races report exact
/// partial removals honestly instead of pretending nothing was touched (R13-08).
#[derive(Debug, Default, Clone, Copy)]
pub struct RemovalProgress {
    pub removed_entries: usize,
    pub removed_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct SubtreeInspection {
    pub total_bytes: u64,
    pub newest_mtime_secs: i64,
    pub has_nested_git: bool,
    pub entry_count: usize,
    pub entries: Vec<InspectedEntry>,
}

fn is_valid_linked_worktree_git_pointer<Fd: AsFd>(dir_fd: Fd, st: &Stat) -> bool {
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return false;
    }
    let Ok(f) = openat2(
        dir_fd,
        ".git",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    ) else {
        return false;
    };
    let mut buf = [0u8; 64];
    let Ok(n) = rustix::io::read(&f, &mut buf) else {
        return false;
    };
    buf[..n].starts_with(b"gitdir:")
}

#[allow(clippy::too_many_arguments)]
fn inspect_dir_subtree_fd_inner<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    depth: usize,
    allow_top_level_git_pointer: bool,
    max_entries: usize,
    max_depth: usize,
    acc: &mut SubtreeInspection,
) -> Result<Vec<InspectedEntry>, ProtectedPathError> {
    if depth > max_depth {
        return Err(ProtectedPathError::policy(format!(
            "Refusing deletion: directory depth exceeds safety cap ({max_depth}) at {}",
            display_path.display()
        )));
    }
    let remaining = max_entries.saturating_sub(acc.entry_count);
    let names = match read_dir_entry_names(&dir_fd, Some(remaining)) {
        Ok(n) => n,
        Err(FdRemoveError::EntryLimitExceeded(_)) => {
            return Err(ProtectedPathError::policy(format!(
                "Refusing deletion: subtree entry count exceeds safety cap ({max_entries}) under {}",
                display_path.display()
            )));
        }
        Err(FdRemoveError::PermissionDenied(msg)) => {
            return Err(ProtectedPathError::io(format!(
                "Refusing deletion: unreadable directory {}: {msg}",
                display_path.display()
            )));
        }
        Err(FdRemoveError::Protected(e)) => return Err(e),
        Err(FdRemoveError::Cancelled(msg)) => return Err(ProtectedPathError::cancelled(msg)),
        Err(FdRemoveError::Io(msg)) | Err(FdRemoveError::RollbackFailed { msg, .. }) => {
            return Err(ProtectedPathError::io(format!(
                "Failed to read directory {}: {msg}",
                display_path.display()
            )));
        }
    };
    // Reserve allocated sibling names immediately so nested calls never exceed global `max_entries`!
    acc.entry_count = acc.entry_count.saturating_add(names.len());

    let mut inspected = Vec::with_capacity(names.len());
    for cname in names {
        let name_os = OsStr::from_bytes(cname.as_bytes());
        let child_display = display_path.join(name_os);
        let st = match statat(&dir_fd, cname.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(Errno::NOENT) => {
                // R10-05: Fail CLOSED on disappearing entries during inspection (concurrent mutation)!
                return Err(ProtectedPathError::policy(format!(
                    "Refusing deletion: entry vanished during inspection at {}",
                    child_display.display()
                )));
            }
            Err(e) => {
                return Err(ProtectedPathError::io(format!(
                    "Refusing deletion: cannot stat {}: {e}",
                    child_display.display()
                )));
            }
        };
        if cname.as_bytes() == b".git" {
            if allow_top_level_git_pointer && depth == 0 {
                if !is_valid_linked_worktree_git_pointer(&dir_fd, &st) {
                    acc.has_nested_git = true;
                }
            } else {
                acc.has_nested_git = true;
            }
        }
        acc.newest_mtime_secs = acc.newest_mtime_secs.max(st.st_mtime);
        let ftype = FileType::from_raw_mode(st.st_mode);
        if ftype == FileType::Symlink {
            inspected.push(InspectedEntry {
                name: cname,
                dev: st.st_dev,
                ino: st.st_ino,
                file_type: ftype,
                mtime_secs: st.st_mtime,
                mtime_nsec: st.st_mtime_nsec,
                size_bytes: 0,
                children: None,
            });
            continue;
        }
        if ftype == FileType::Directory {
            if st.st_dev != expected_dev {
                return Err(ProtectedPathError::policy(format!(
                    "Refusing deletion: nested mount point detected at {}",
                    child_display.display()
                )));
            }
            let child_fd = match open_beneath_dir_fd(&dir_fd, Path::new(name_os), display_path) {
                Ok(fd) => fd,
                Err(FdRemoveError::PermissionDenied(msg)) => {
                    return Err(ProtectedPathError::io(format!(
                        "Refusing deletion: unreadable descendant {}: {msg}",
                        child_display.display()
                    )));
                }
                Err(FdRemoveError::Protected(e)) => return Err(e),
                Err(FdRemoveError::EntryLimitExceeded(_)) => {
                    return Err(ProtectedPathError::policy(format!(
                        "Refusing deletion: subtree entry count exceeds safety cap ({max_entries}) under {}",
                        child_display.display()
                    )));
                }
                Err(FdRemoveError::Cancelled(msg)) => {
                    return Err(ProtectedPathError::cancelled(msg));
                }
                Err(FdRemoveError::Io(msg)) | Err(FdRemoveError::RollbackFailed { msg, .. }) => {
                    return Err(ProtectedPathError::io(format!(
                        "Refusing deletion: cannot open descendant {}: {msg}",
                        child_display.display()
                    )));
                }
            };
            let child_st = fstat(&child_fd).map_err(|e| {
                ProtectedPathError::io(format!(
                    "Refusing deletion: fstat failed for {}: {e}",
                    child_display.display()
                ))
            })?;
            if child_st.st_dev != expected_dev || child_st.st_ino != st.st_ino {
                return Err(ProtectedPathError::policy(format!(
                    "Refusing deletion: concurrent replacement or mount boundary at {}",
                    child_display.display()
                )));
            }
            acc.newest_mtime_secs = acc.newest_mtime_secs.max(child_st.st_mtime);
            let kids = inspect_dir_subtree_fd_inner(
                &child_fd,
                expected_dev,
                &child_display,
                depth + 1,
                allow_top_level_git_pointer,
                max_entries,
                max_depth,
                acc,
            )?;
            inspected.push(InspectedEntry {
                name: cname,
                dev: child_st.st_dev,
                ino: child_st.st_ino,
                file_type: FileType::Directory,
                mtime_secs: child_st.st_mtime,
                mtime_nsec: child_st.st_mtime_nsec,
                size_bytes: 0,
                children: Some(kids),
            });
        } else {
            let sz = st.st_size.max(0) as u64;
            acc.total_bytes = acc.total_bytes.saturating_add(sz);
            inspected.push(InspectedEntry {
                name: cname,
                dev: st.st_dev,
                ino: st.st_ino,
                file_type: ftype,
                mtime_secs: st.st_mtime,
                mtime_nsec: st.st_mtime_nsec,
                size_bytes: sz,
                children: None,
            });
        }
    }
    Ok(inspected)
}

/// Recursively inspect an already-open directory FD using `openat2(BENEATH|NO_SYMLINKS|NO_XDEV)`
/// and `statat(SYMLINK_NOFOLLOW)`. Collects total bytes, newest descendant mtime across ALL
/// descendants, nested `.git` detection (optionally permitting ONLY a depth-0 regular `gitdir:`
/// file for linked worktrees), and a bounded `InspectedEntry` tree for TOCTOU-safe deletion.
/// Fails CLOSED on mount crossings, symlink traps, unreadable descendants, vanishing entries,
/// or streaming entry/depth safety-cap overflow (R2-02 / R9-04 / R10-04 / R10-05 / R10-09).
#[allow(clippy::too_many_arguments)]
pub fn inspect_dir_subtree_fd_with_options<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    root_mtime_secs: i64,
    allow_top_level_git_pointer: bool,
    max_entries: usize,
    max_depth: usize,
) -> Result<SubtreeInspection, ProtectedPathError> {
    let mut acc = SubtreeInspection {
        total_bytes: 0,
        newest_mtime_secs: root_mtime_secs,
        has_nested_git: false,
        entry_count: 0,
        entries: Vec::new(),
    };
    let entries = inspect_dir_subtree_fd_inner(
        dir_fd,
        expected_dev,
        display_path,
        0,
        allow_top_level_git_pointer,
        max_entries,
        max_depth,
        &mut acc,
    )?;
    acc.entries = entries;
    Ok(acc)
}

pub fn inspect_dir_subtree_fd_with_limits<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    root_mtime_secs: i64,
    max_entries: usize,
    max_depth: usize,
) -> Result<SubtreeInspection, ProtectedPathError> {
    inspect_dir_subtree_fd_with_options(
        dir_fd,
        expected_dev,
        display_path,
        root_mtime_secs,
        false,
        max_entries,
        max_depth,
    )
}

pub fn inspect_dir_subtree_fd<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    root_mtime_secs: i64,
) -> Result<SubtreeInspection, ProtectedPathError> {
    inspect_dir_subtree_fd_with_options(
        dir_fd,
        expected_dev,
        display_path,
        root_mtime_secs,
        false,
        DEFAULT_MAX_INSPECT_ENTRIES,
        DEFAULT_MAX_INSPECT_DEPTH,
    )
}

/// Recursively preflight-verify an ENTIRE pinned `InspectedEntry` inventory BEFORE unlinking
/// even the first entry (R13-08):
/// - Verifies live directory entries match `expected_entries` with zero unexpected/new entries.
/// - Verifies zero `.git` entries exist when `forbid_git_entries` is true.
/// - Verifies every entry's `(st_dev, st_ino, file_type, st_mtime, st_mtime_nsec)` matches the
///   pinned inventory (and recurses into subdirectories) so modifying child #2 without changing
///   container mtime aborts BEFORE deleting child #1!
pub fn preflight_inspected_dir_contents_fd<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    expected_entries: &[InspectedEntry],
    forbid_git_entries: bool,
    cancel: Option<&CancelToken>,
) -> Result<(), FdRemoveError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FdRemoveError::Cancelled(format!(
            "Cleanup cancelled during preflight of {}",
            display_path.display()
        )));
    }
    let live_names = match read_dir_entry_names(&dir_fd, Some(expected_entries.len())) {
        Ok(n) => n,
        Err(FdRemoveError::EntryLimitExceeded(_)) => {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: uninspected entry appeared in {}",
                    display_path.display()
                ),
            )));
        }
        Err(e) => return Err(e),
    };
    let expected_set: HashSet<&[u8]> = expected_entries.iter().map(|e| e.name.as_bytes()).collect();
    for live in &live_names {
        if forbid_git_entries && live.as_bytes() == b".git" {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: nested .git entry appeared in {}",
                    display_path.display()
                ),
            )));
        }
        if !expected_set.contains(live.as_bytes()) {
            let live_os = OsStr::from_bytes(live.as_bytes());
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: unexpected uninspected entry '{}' appeared in {}",
                    Path::new(live_os).display(),
                    display_path.display()
                ),
            )));
        }
    }
    if live_names.len() != expected_entries.len() {
        return Err(FdRemoveError::Protected(ProtectedPathError::policy(
            format!(
                "Refusing deletion: inspected entry vanished before removal in {}",
                display_path.display()
            ),
        )));
    }

    for entry in expected_entries {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FdRemoveError::Cancelled(format!(
                "Cleanup cancelled during preflight of {}",
                display_path.display()
            )));
        }
        if forbid_git_entries && entry.name.as_bytes() == b".git" {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: .git entry in inventory under {}",
                    display_path.display()
                ),
            )));
        }
        let name_os = OsStr::from_bytes(entry.name.as_bytes());
        let child_display = display_path.join(name_os);
        let st = match statat(&dir_fd, entry.name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(Errno::NOENT) => {
                return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                    format!(
                        "Refusing deletion: inspected entry vanished before removal at {}",
                        child_display.display()
                    ),
                )));
            }
            Err(Errno::ACCESS | Errno::PERM) => {
                return Err(FdRemoveError::PermissionDenied(format!(
                    "Permission denied statting {}",
                    child_display.display()
                )));
            }
            Err(e) => {
                return Err(FdRemoveError::Io(format!(
                    "statat failed for {}: {e}",
                    child_display.display()
                )));
            }
        };
        let cur_type = FileType::from_raw_mode(st.st_mode);
        if st.st_dev != expected_dev
            || st.st_dev != entry.dev
            || st.st_ino != entry.ino
            || cur_type != entry.file_type
            || st.st_mtime != entry.mtime_secs
            || st.st_mtime_nsec != entry.mtime_nsec
        {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: concurrent modification or replacement detected at {}",
                    child_display.display()
                ),
            )));
        }
        if entry.file_type == FileType::Directory {
            let child_fd = open_beneath_dir_fd(&dir_fd, Path::new(name_os), display_path)?;
            let child_st = fstat(&child_fd).map_err(|e| {
                FdRemoveError::Io(format!("fstat failed for {}: {e}", child_display.display()))
            })?;
            if child_st.st_dev != expected_dev
                || child_st.st_ino != entry.ino
                || child_st.st_mtime != entry.mtime_secs
                || child_st.st_mtime_nsec != entry.mtime_nsec
            {
                return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                    format!(
                        "Refusing deletion: concurrent replacement detected on open at {}",
                        child_display.display()
                    ),
                )));
            }
            let kids = entry.children.as_deref().unwrap_or(&[]);
            preflight_inspected_dir_contents_fd(
                &child_fd,
                expected_dev,
                &child_display,
                kids,
                forbid_git_entries,
                cancel,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) type NestedQuarantineHook<'a> = &'a (dyn Fn(&Path, &Path) + Sync);

/// Inventory-verified FD-relative recursive deletion with cooperative cancellation, exact progress
/// tracking, and parent-FD atomic quarantine with identity-verified rollback (R10-05 / R13-08 /
/// R14-04 / R18-03 / R18-06 / R21-02).
#[allow(clippy::too_many_arguments)]
pub fn remove_inspected_dir_contents_fd_tracked<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    expected_entries: &[InspectedEntry],
    progress: &mut RemovalProgress,
    cancel: Option<&CancelToken>,
    #[cfg(test)] on_child_removed: Option<&(dyn Fn(usize) + Sync)>,
    #[cfg(test)] on_nested_quarantine: Option<NestedQuarantineHook<'_>>,
) -> Result<(), FdRemoveError> {
    remove_inspected_dir_contents_fd_tracked_rel(
        dir_fd,
        expected_dev,
        display_path,
        Path::new(""),
        expected_entries,
        progress,
        cancel,
        #[cfg(test)]
        on_child_removed,
        #[cfg(test)]
        on_nested_quarantine,
    )
}

#[allow(clippy::too_many_arguments)]
fn remove_inspected_dir_contents_fd_tracked_rel<Fd: AsFd>(
    dir_fd: Fd,
    expected_dev: u64,
    display_path: &Path,
    rel_prefix: &Path,
    expected_entries: &[InspectedEntry],
    progress: &mut RemovalProgress,
    cancel: Option<&CancelToken>,
    #[cfg(test)] on_child_removed: Option<&(dyn Fn(usize) + Sync)>,
    #[cfg(test)] on_nested_quarantine: Option<NestedQuarantineHook<'_>>,
) -> Result<(), FdRemoveError> {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FdRemoveError::Cancelled(format!(
            "Cleanup cancelled before emptying {}",
            display_path.display()
        )));
    }
    let live_names = match read_dir_entry_names(&dir_fd, Some(expected_entries.len())) {
        Ok(n) => n,
        Err(FdRemoveError::EntryLimitExceeded(_)) => {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: uninspected entry appeared in {}",
                    display_path.display()
                ),
            )));
        }
        Err(e) => return Err(e),
    };
    let expected_set: HashSet<&[u8]> = expected_entries.iter().map(|e| e.name.as_bytes()).collect();
    for live in &live_names {
        if !expected_set.contains(live.as_bytes()) {
            let live_os = OsStr::from_bytes(live.as_bytes());
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: unexpected uninspected entry '{}' appeared in {}",
                    Path::new(live_os).display(),
                    display_path.display()
                ),
            )));
        }
    }

    for entry in expected_entries {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(FdRemoveError::Cancelled(format!(
                "Cleanup cancelled during recursive deletion of {}",
                display_path.display()
            )));
        }
        let name_os = OsStr::from_bytes(entry.name.as_bytes());
        let child_display = display_path.join(name_os);
        let st = match statat(&dir_fd, entry.name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(Errno::NOENT) => {
                return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                    format!(
                        "Refusing deletion: inspected entry vanished before removal at {}",
                        child_display.display()
                    ),
                )));
            }
            Err(Errno::ACCESS | Errno::PERM) => {
                return Err(FdRemoveError::PermissionDenied(format!(
                    "Permission denied statting {}",
                    child_display.display()
                )));
            }
            Err(e) => {
                return Err(FdRemoveError::Io(format!(
                    "statat failed for {}: {e}",
                    child_display.display()
                )));
            }
        };
        let cur_type = FileType::from_raw_mode(st.st_mode);
        if st.st_dev != expected_dev
            || st.st_dev != entry.dev
            || st.st_ino != entry.ino
            || cur_type != entry.file_type
            || st.st_mtime != entry.mtime_secs
            || st.st_mtime_nsec != entry.mtime_nsec
        {
            return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                format!(
                    "Refusing deletion: concurrent modification or replacement detected at {}",
                    child_display.display()
                ),
            )));
        }
        if entry.file_type == FileType::Directory {
            let child_fd = open_beneath_dir_fd(&dir_fd, Path::new(name_os), display_path)?;
            let child_st = fstat(&child_fd).map_err(|e| {
                FdRemoveError::Io(format!("fstat failed for {}: {e}", child_display.display()))
            })?;
            if child_st.st_dev != expected_dev
                || child_st.st_ino != entry.ino
                || child_st.st_mtime != entry.mtime_secs
                || child_st.st_mtime_nsec != entry.mtime_nsec
            {
                return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                    format!(
                        "Refusing deletion: concurrent replacement detected on open at {}",
                        child_display.display()
                    ),
                )));
            }
            let kids = entry.children.as_deref().unwrap_or(&[]);
            let child_rel = if rel_prefix.as_os_str().is_empty() {
                PathBuf::from(name_os)
            } else {
                rel_prefix.join(name_os)
            };
            remove_inspected_dir_contents_fd_tracked_rel(
                &child_fd,
                expected_dev,
                &child_display,
                &child_rel,
                kids,
                progress,
                cancel,
                #[cfg(test)]
                on_child_removed,
                #[cfg(test)]
                on_nested_quarantine,
            )?;
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(FdRemoveError::Cancelled(format!(
                    "Cleanup cancelled before rmdir of {}",
                    child_display.display()
                )));
            }
            match read_dir_entry_names(&child_fd, Some(0)) {
                Ok(rem) if rem.is_empty() => {}
                Ok(_) | Err(FdRemoveError::EntryLimitExceeded(_)) => {
                    return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                        format!(
                            "Refusing deletion: uninspected entry raced into {} before rmdir",
                            child_display.display()
                        ),
                    )));
                }
                Err(e) => return Err(e),
            }
            drop(child_fd);
            let post =
                statat(&dir_fd, entry.name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
                    FdRemoveError::Io(format!(
                        "Refusing rmdir: post-statat failed for {}: {e}",
                        child_display.display()
                    ))
                })?;
            if post.st_dev != expected_dev || post.st_ino != entry.ino {
                return Err(FdRemoveError::Protected(ProtectedPathError::policy(
                    format!(
                        "Refusing rmdir: concurrent directory replacement at {}",
                        child_display.display()
                    ),
                )));
            }
            unlinkat(&dir_fd, entry.name.as_c_str(), AtFlags::REMOVEDIR).map_err(|e| match e {
                Errno::ACCESS | Errno::PERM => FdRemoveError::PermissionDenied(format!(
                    "Permission denied removing dir {}",
                    child_display.display()
                )),
                other => FdRemoveError::Io(format!(
                    "unlinkat(REMOVEDIR) failed for {}: {other}",
                    child_display.display()
                )),
            })?;
            progress.removed_entries = progress.removed_entries.saturating_add(1);
            #[cfg(test)]
            if let Some(cb) = on_child_removed {
                cb(progress.removed_entries);
            }
        } else {
            // R14-04 / R15-04 / R18-03 / R18-06: Parent-FD atomic quarantine (`renameat2(NOREPLACE)`)
            // + exact `(file_type, dev, ino, mtime_secs, mtime_nsec)` verification on the quarantined
            // entry before `unlinkat`, checking cancellation before unlink and verifying exact
            // `(file_type, dev, ino)` before ANY rollback reverse-rename!
            let qname = next_quarantine_name().map_err(FdRemoveError::Protected)?;
            renameat_with(
                &dir_fd,
                entry.name.as_c_str(),
                &dir_fd,
                qname.as_c_str(),
                RenameFlags::NOREPLACE,
            )
            .map_err(|e| match e {
                Errno::NOENT => FdRemoveError::Protected(ProtectedPathError::policy(format!(
                    "Refusing deletion: inspected entry vanished before quarantine at {}",
                    child_display.display()
                ))),
                Errno::ACCESS | Errno::PERM => FdRemoveError::PermissionDenied(format!(
                    "Permission denied quarantining {}",
                    child_display.display()
                )),
                other => FdRemoveError::Io(format!(
                    "renameat(NOREPLACE) quarantine failed for {}: {other}",
                    child_display.display()
                )),
            })?;

            let q_os = OsStr::from_bytes(qname.as_bytes());
            let inner_qrel = if rel_prefix.as_os_str().is_empty() {
                PathBuf::from(q_os)
            } else {
                rel_prefix.join(q_os)
            };
            #[cfg(test)]
            if let Some(cb) = on_nested_quarantine {
                let orig_rel = if rel_prefix.as_os_str().is_empty() {
                    PathBuf::from(name_os)
                } else {
                    rel_prefix.join(name_os)
                };
                cb(&inner_qrel, &orig_rel);
            }

            let rollback_nested = |base_err: FdRemoveError| -> FdRemoveError {
                // R21-02: Pass only the relative inner quarantine path here so the caller
                // resolves the authoritative absolute path AFTER knowing whether the outer
                // directory rolled back to its original name or remained quarantined!
                match safe_rollback_rename_fd(
                    &dir_fd,
                    qname.as_c_str(),
                    entry.name.as_c_str(),
                    entry.file_type,
                    entry.dev,
                    entry.ino,
                    &inner_qrel,
                ) {
                    Ok(()) => base_err,
                    Err(rb_msg) => {
                        let base_msg = match base_err {
                            FdRemoveError::Protected(e) => e.message,
                            FdRemoveError::PermissionDenied(m)
                            | FdRemoveError::Io(m)
                            | FdRemoveError::Cancelled(m) => m,
                            FdRemoveError::RollbackFailed { msg, .. } => msg,
                            FdRemoveError::EntryLimitExceeded(l) => {
                                format!("entry limit exceeded ({l})")
                            }
                        };
                        FdRemoveError::RollbackFailed {
                            msg: format!("{base_msg}; {rb_msg}"),
                            inner_qrel: Some(inner_qrel.clone()),
                        }
                    }
                }
            };

            if cancel.is_some_and(|c| c.is_cancelled()) {
                return Err(rollback_nested(FdRemoveError::Cancelled(format!(
                    "Cleanup cancelled before unlinking {}",
                    child_display.display()
                ))));
            }
            let qst = match statat(&dir_fd, qname.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => s,
                Err(Errno::ACCESS | Errno::PERM) => {
                    return Err(rollback_nested(FdRemoveError::PermissionDenied(format!(
                        "Permission denied verifying quarantined entry {}",
                        child_display.display()
                    ))));
                }
                Err(e) => {
                    return Err(rollback_nested(FdRemoveError::Io(format!(
                        "statat failed on quarantined entry {}: {e}",
                        child_display.display()
                    ))));
                }
            };
            if FileType::from_raw_mode(qst.st_mode) != entry.file_type
                || qst.st_dev != expected_dev
                || qst.st_dev != entry.dev
                || qst.st_ino != entry.ino
                || qst.st_mtime != entry.mtime_secs
                || qst.st_mtime_nsec != entry.mtime_nsec
            {
                return Err(rollback_nested(FdRemoveError::Protected(
                    ProtectedPathError::policy(format!(
                        "Refusing deletion: concurrent replacement detected during quarantine at {}",
                        child_display.display()
                    )),
                )));
            }
            if let Err(e) = unlinkat(&dir_fd, qname.as_c_str(), AtFlags::empty()) {
                let err = match e {
                    Errno::ACCESS | Errno::PERM => FdRemoveError::PermissionDenied(format!(
                        "Permission denied unlinking quarantined {}",
                        child_display.display()
                    )),
                    other => FdRemoveError::Io(format!(
                        "unlinkat failed for quarantined {}: {other}",
                        child_display.display()
                    )),
                };
                return Err(rollback_nested(err));
            }
            progress.removed_entries = progress.removed_entries.saturating_add(1);
            progress.removed_bytes = progress.removed_bytes.saturating_add(entry.size_bytes);
            #[cfg(test)]
            if let Some(cb) = on_child_removed {
                cb(progress.removed_entries);
            }
        }
    }

    // R19-04: Re-check cancellation right after completing child traversal so cancellation
    // arriving during or right after the last child halts BEFORE parent `rmdir`!
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(FdRemoveError::Cancelled(format!(
            "Cleanup cancelled before finalizing {}",
            display_path.display()
        )));
    }

    // Final check: ensure zero uninspected entries raced into `dir_fd` during verified removal
    match read_dir_entry_names(&dir_fd, Some(0)) {
        Ok(rem) if rem.is_empty() => Ok(()),
        Ok(_) | Err(FdRemoveError::EntryLimitExceeded(_)) => Err(FdRemoveError::Protected(
            ProtectedPathError::policy(format!(
                "Refusing deletion: uninspected entry raced into {}",
                display_path.display()
            )),
        )),
        Err(e) => Err(e),
    }
}

/// Verify via `/proc/self/fd/<fd>` that an open directory FD still points to the expected path
/// (guards against concurrent rename races before invoking privileged/Podman helpers).
pub fn verify_fd_matches_path<Fd: AsFd>(
    fd: Fd,
    expected_path: &Path,
) -> Result<(), ProtectedPathError> {
    let fd_link = format!("/proc/self/fd/{}", fd.as_fd().as_raw_fd());
    let actual = fs::read_link(&fd_link).map_err(|e| {
        ProtectedPathError::io(format!(
            "Could not verify open descriptor path {fd_link} (failing closed): {e}"
        ))
    })?;
    if actual != expected_path {
        return Err(ProtectedPathError::policy(format!(
            "Descriptor path mismatch (concurrent rename detected): expected {}, got {}",
            expected_path.display(),
            actual.display()
        )));
    }
    Ok(())
}
