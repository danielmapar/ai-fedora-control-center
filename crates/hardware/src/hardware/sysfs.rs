//! Low-level zero-allocation sysfs / procfs I/O and hardened atomic private file writes.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn read_small_buf(path: &Path, buf: &mut [u8; 256]) -> Option<usize> {
    let mut f = File::open(path).ok()?;
    let n = f.read(buf).ok()?;
    Some(n)
}

#[inline]
pub(crate) fn read_fd_str<'a>(
    slot: &mut Option<File>,
    path: &Path,
    buf: &'a mut [u8; 256],
) -> Option<&'a str> {
    if slot.is_none() {
        *slot = File::open(path).ok();
    }
    let n = if let Some(f) = slot.as_ref()
        && let Ok(n) = f.read_at(buf, 0)
        && n > 0
    {
        n
    } else {
        *slot = File::open(path).ok();
        let f = slot.as_ref()?;
        f.read_at(buf, 0).ok()?
    };
    std::str::from_utf8(&buf[..n]).ok().map(str::trim)
}

pub(crate) fn read_fd_u64(slot: &mut Option<File>, path: &Path) -> Option<u64> {
    let mut buf = [0u8; 256];
    read_fd_str(slot, path, &mut buf)?.parse::<u64>().ok()
}

pub(crate) fn read_fd_i64(slot: &mut Option<File>, path: &Path) -> Option<i64> {
    let mut buf = [0u8; 256];
    read_fd_str(slot, path, &mut buf)?.parse::<i64>().ok()
}

pub(crate) fn read_trimmed(path: &Path) -> Option<String> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    let s = std::str::from_utf8(&buf[..n]).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub(crate) fn read_u64(path: &Path) -> Option<u64> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

pub(crate) fn read_i64(path: &Path) -> Option<i64> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
}

pub(crate) fn write_sysfs(path: &Path, value: &str, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    fs::write(path, value).map_err(|e| format!("write {} failed: {e}", path.display()))
}

/// Read current sysfs attribute into a stack buffer and skip the write when identical.
/// Eliminates redundant kernel IPI/cpufreq/RAPL/EC writes during steady control ticks.
pub(crate) fn write_sysfs_if_changed(
    path: &Path,
    value: &str,
    dry_run: bool,
) -> Result<bool, String> {
    if dry_run {
        return Ok(false);
    }
    let mut buf = [0u8; 256];
    if let Some(n) = read_small_buf(path, &mut buf)
        && let Ok(cur) = std::str::from_utf8(&buf[..n])
        && cur.trim() == value
    {
        return Ok(false);
    }
    fs::write(path, value).map_err(|e| format!("write {} failed: {e}", path.display()))?;
    Ok(true)
}

/// Read a private state file without following symlinks (`O_NOFOLLOW`).
pub(crate) fn read_file_no_follow(path: &Path) -> std::io::Result<String> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let mut out = String::new();
    f.read_to_string(&mut out)?;
    Ok(out)
}

/// Atomically persist private state (`0o600`) via `O_CREAT | O_EXCL | O_NOFOLLOW` unique
/// temporary file, `fsync(2)`, atomic `rename(2)`, and best-effort parent directory `fsync(2)`.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)
            .map_err(|e| format!("create_dir_all {} failed: {e}", dir.display()))?;
    }

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let pid = std::process::id();

    let mut opened: Option<(PathBuf, File)> = None;
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..8 {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{file_name}.tmp.{pid}.{seq}");
        let tmp_path = match parent {
            Some(dir) => dir.join(&tmp_name),
            None => PathBuf::from(&tmp_name),
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp_path)
        {
            Ok(f) => {
                opened = Some((tmp_path, f));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => {
                return Err(format!("create temp {} failed: {e}", tmp_path.display()));
            }
        }
    }

    let (tmp_path, mut file) = opened.ok_or_else(|| {
        format!(
            "allocate unique temp file for {} failed: {}",
            path.display(),
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "exhausted attempts".into())
        )
    })?;

    let write_res = file
        .write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("write/sync {} failed: {e}", tmp_path.display()));
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "rename {} -> {} failed: {e}",
            tmp_path.display(),
            path.display()
        )
    })?;

    if let Some(dir) = parent
        && let Ok(dir_fd) = File::open(dir)
    {
        let _ = dir_fd.sync_all();
    }
    Ok(())
}
