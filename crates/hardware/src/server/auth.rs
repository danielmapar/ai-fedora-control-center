//! Socket TOCTOU-free binding, thread-safe `getgrnam_r` group resolution, and `SO_PEERCRED`
//! peer credential authorization (`AC-SEC-2`).

use std::ffi::{CStr, CString};
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Strictly recognize only our unmistakable socket staging directory names
/// (`.ai-control-stage-<pid>-<seq>`) or the legacy `.s0` name (`R3-01`).
fn is_recognized_staging_dir_name(name: &str) -> bool {
    if name == ".s0" {
        return true;
    }
    let Some(rest) = name.strip_prefix(".ai-control-stage-") else {
        return false;
    };
    let Some((pid_part, seq_part)) = rest.split_once('-') else {
        return false;
    };
    !pid_part.is_empty()
        && pid_part.bytes().all(|b| b.is_ascii_digit())
        && !seq_part.is_empty()
        && seq_part.bytes().all(|b| b.is_ascii_digit())
}

/// Best-effort cleanup of stale self-owned socket staging directories left behind by a previous
/// `SIGKILL` under `RuntimeDirectoryPreserve=yes` (`AC-R2-3`, `R3-01`).
///
/// Never follows symlinks, never touches unrelated directories (e.g., `.state`), and only removes
/// a recognized staging directory owned by our effective UID when it is empty or contains solely
/// an owned Unix domain socket (`S_IFSOCK`) named `s` — NEVER a regular file.
fn cleanup_stale_staging_dirs(parent: &Path) {
    // SAFETY: `geteuid` has no preconditions.
    let my_euid = unsafe { libc::geteuid() };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_recognized_staging_dir_name(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != my_euid {
            continue;
        }
        let Ok(inner) = fs::read_dir(&path) else {
            continue;
        };
        let mut safe_to_remove = true;
        let mut has_owned_socket = false;
        for child in inner {
            let Ok(child) = child else {
                safe_to_remove = false;
                break;
            };
            if child.file_name() != "s" || has_owned_socket {
                safe_to_remove = false;
                break;
            }
            let Ok(cmeta) = fs::symlink_metadata(child.path()) else {
                safe_to_remove = false;
                break;
            };
            if cmeta.file_type().is_symlink()
                || !cmeta.file_type().is_socket()
                || cmeta.uid() != my_euid
            {
                safe_to_remove = false;
                break;
            }
            has_owned_socket = true;
        }
        if safe_to_remove {
            if has_owned_socket {
                let _ = fs::remove_file(path.join("s"));
            }
            let _ = fs::remove_dir(&path);
        }
    }
}

/// Bind the Unix socket without any window where unauthorized users could `connect()`.
///
/// Primary path: clean up recognized stale staging dirs (empty or containing only an owned socket
/// `s`), bind inside a PID-scoped private `0o700` sibling staging directory
/// `.ai-control-stage-{pid}-{seq}`, apply `chown` + `chmod 0o660`, then atomically `rename(2)`
/// into `socket_path`.
/// Fallback (when staging path would exceed `UNIX_PATH_MAX`): serialize `umask(0o177)` around
/// `bind`, apply `chown` + `chmod 0o660`, and restore `umask`.
pub(super) fn bind_socket_without_toctou(
    socket_path: &Path,
    allowed_gid: Option<libc::gid_t>,
) -> Result<UnixListener, String> {
    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    cleanup_stale_staging_dirs(parent);

    let pid = std::process::id();
    for attempt in 0..4 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = parent.join(format!(".ai-control-stage-{pid}-{seq}"));
        let stage_sock = stage_dir.join("s");

        if stage_sock.as_os_str().len() >= 104 {
            break;
        }

        match DirBuilder::new().mode(0o700).create(&stage_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 3 => continue,
            Err(e) => {
                return Err(format!(
                    "create socket staging dir {} failed: {e}",
                    stage_dir.display()
                ));
            }
        }
        let _ = fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700));

        let bind_res = (|| -> Result<UnixListener, String> {
            let listener = UnixListener::bind(&stage_sock)
                .map_err(|e| format!("bind staging socket {} failed: {e}", stage_sock.display()))?;
            apply_socket_owner_and_mode(&stage_sock, allowed_gid)?;
            fs::rename(&stage_sock, socket_path).map_err(|e| {
                format!(
                    "publish socket {} -> {} failed: {e}",
                    stage_sock.display(),
                    socket_path.display()
                )
            })?;
            Ok(listener)
        })();

        let _ = fs::remove_file(&stage_sock);
        let _ = fs::remove_dir(&stage_dir);
        return bind_res;
    }

    // Long-path fallback: hold `UMASK_LOCK` and bind under `0o177` (creates socket `0o600`).
    let _umask_guard = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    struct UmaskReset(libc::mode_t);
    impl Drop for UmaskReset {
        fn drop(&mut self) {
            // SAFETY: Restoring previous process umask.
            unsafe {
                libc::umask(self.0);
            }
        }
    }
    // SAFETY: Protected by `UMASK_LOCK` and restored unconditionally by `UmaskReset`.
    let old_mask = unsafe { libc::umask(0o177) };
    let _reset = UmaskReset(old_mask);

    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("bind {} failed: {e}", socket_path.display()))?;
    if let Err(e) = apply_socket_owner_and_mode(socket_path, allowed_gid) {
        let _ = fs::remove_file(socket_path);
        return Err(e);
    }
    Ok(listener)
}

fn apply_socket_owner_and_mode(
    path: &Path,
    allowed_gid: Option<libc::gid_t>,
) -> Result<(), String> {
    if let Some(gid) = allowed_gid {
        let c_path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| format!("invalid socket path '{}'", path.display()))?;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        if unsafe { libc::chown(c_path.as_ptr(), libc::uid_t::MAX, gid) } != 0 {
            return Err(format!(
                "chown {} to gid {gid} failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))
        .map_err(|e| format!("chmod 0660 {} failed: {e}", path.display()))
}

/// Thread-safe group GID lookup using `getgrnam_r(3)` (never `getgrnam`).
pub(crate) fn resolve_group_gid(group: &str) -> Result<libc::gid_t, String> {
    let c_group = CString::new(group).map_err(|_| format!("invalid group name '{group}'"))?;
    let mut buf_len: usize = 4096;
    loop {
        let mut buf = vec![0u8; buf_len];
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: All pointers are valid for the duration of the `getgrnam_r` call.
        let rc = unsafe {
            libc::getgrnam_r(
                c_group.as_ptr(),
                &mut grp,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 {
            return Err(format!(
                "getgrnam_r('{group}') failed: {}",
                std::io::Error::from_raw_os_error(rc)
            ));
        }
        if result.is_null() {
            return Err(format!("socket group '{group}' not found"));
        }
        return Ok(grp.gr_gid);
    }
}

/// Pure testable `SO_PEERCRED` peer authorization policy (`AC-SEC-2`).
pub(crate) fn is_peer_authorized(
    peer_uid: u32,
    peer_gid: u32,
    peer_supp_gids: &[u32],
    server_euid: u32,
    allowed_gid: Option<u32>,
) -> bool {
    if peer_uid == 0 {
        return true;
    }
    if server_euid != 0 && peer_uid == server_euid {
        return true;
    }
    if let Some(req_gid) = allowed_gid {
        peer_gid == req_gid || peer_supp_gids.contains(&req_gid)
    } else {
        peer_uid == server_euid
    }
}

fn read_peer_ucred(fd: RawFd) -> Result<libc::ucred, String> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: Valid socket fd and writable `ucred` buffer of exact size `len`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        Err(format!(
            "SO_PEERCRED failed: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(cred)
    }
}

fn peer_supplementary_gids(
    pid: libc::pid_t,
    uid: libc::uid_t,
    primary_gid: libc::gid_t,
) -> Vec<u32> {
    // 1. Prefer live kernel process credentials from `/proc/<pid>/status` (verifying Uid matches).
    if pid > 0
        && let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status"))
    {
        let mut uid_matched = false;
        let mut groups: Option<Vec<u32>> = None;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let real_uid = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u32>().ok());
                uid_matched = real_uid == Some(uid);
            } else if let Some(rest) = line.strip_prefix("Groups:") {
                groups = Some(
                    rest.split_whitespace()
                        .filter_map(|s| s.parse::<u32>().ok())
                        .collect(),
                );
            }
        }
        if uid_matched && let Some(g) = groups {
            return g;
        }
    }

    // 2. Fallback: thread-safe `getpwuid_r` + `getgrouplist`.
    let mut buf_len: usize = 4096;
    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut res: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: Valid buffers for `getpwuid_r`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut res,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || res.is_null() || pwd.pw_name.is_null() {
            return Vec::new();
        }
        // SAFETY: `pwd.pw_name` is a NUL-terminated C string inside `buf`.
        let Ok(name) = unsafe { CStr::from_ptr(pwd.pw_name) }.to_str() else {
            return Vec::new();
        };
        let Ok(c_name) = CString::new(name) else {
            return Vec::new();
        };
        let mut ngroups: libc::c_int = 32;
        let mut gids = vec![0 as libc::gid_t; ngroups as usize];
        // SAFETY: `c_name` and `gids` are valid for `getgrouplist`.
        let ret = unsafe {
            libc::getgrouplist(
                c_name.as_ptr(),
                primary_gid,
                gids.as_mut_ptr(),
                &mut ngroups,
            )
        };
        if ret < 0 && ngroups > 0 && ngroups <= 4096 {
            gids.resize(ngroups as usize, 0);
            // SAFETY: Resized to exact required `ngroups`.
            let ret2 = unsafe {
                libc::getgrouplist(
                    c_name.as_ptr(),
                    primary_gid,
                    gids.as_mut_ptr(),
                    &mut ngroups,
                )
            };
            if ret2 < 0 {
                return Vec::new();
            }
        }
        gids.truncate(ngroups.max(0) as usize);
        return gids;
    }
}

pub(super) fn authorize_peer_stream(
    stream: &UnixStream,
    server_euid: libc::uid_t,
    allowed_gid: Option<libc::gid_t>,
) -> bool {
    let Ok(cred) = read_peer_ucred(stream.as_raw_fd()) else {
        return false;
    };
    if is_peer_authorized(cred.uid, cred.gid, &[], server_euid, allowed_gid) {
        return true;
    }
    let supp = peer_supplementary_gids(cred.pid, cred.uid, cred.gid);
    is_peer_authorized(cred.uid, cred.gid, &supp, server_euid, allowed_gid)
}
