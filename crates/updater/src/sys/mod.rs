pub mod cancel;
pub mod console;
pub mod disk;
pub mod fs_atomic;
pub mod gpg;
pub mod http;
pub mod http_util;
pub mod proc;
pub mod proc_scan;
pub mod redact;

pub use cancel::{CancelToken, ConcurrencyBudget, install_cancel_watcher};
pub use console::{Console, InstanceLock, SudoSession};
pub use disk::{BtrfsProbe, snapshot_disk_instant, snapshot_disk_with};
pub use fs_atomic::{
    atomic_replace_file, atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir,
    copy_dir_recursive, ensure_private_dir, parse_simple_yaml_manifest, read_asar_package_version,
    write_private_atomic, write_private_file_in_user_dir,
};
pub use gpg::gpg_verify_isolated;
pub use http::HttpClient;
pub use http_util::{
    file_sha256_hex, file_sha512_b64, hex_lower, percent_encode_segment, validate_https_url,
};
pub use proc::{CmdOutput, io_join, run_bounded_pool, run_cmd_budgeted};
#[cfg(test)]
pub use proc::{run_cmd, run_cmd_cancelable};
pub use proc_scan::{OpenHandlesSnapshot, is_process_running, matching_running_processes};
pub use redact::{redact_secrets, sanitize_task_result};

use std::collections::HashMap;
use std::fs;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn tmp_tag() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}.{seq}", std::process::id())
}

pub fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn hostname_string() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "localhost".to_string())
}

pub fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

pub fn sync_filesystems() {
    rustix::fs::sync();
}

pub fn stdin_is_tty() -> bool {
    rustix::termios::isatty(io::stdin())
}

pub fn stdout_is_tty() -> bool {
    rustix::termios::isatty(io::stdout())
}

pub fn rpm_ver_cmp(
    installed: &str,
    candidate: &str,
    _env_map: &HashMap<String, String>,
) -> std::cmp::Ordering {
    // Returns Ordering::Greater iff candidate > installed
    crate::model::rpmvercmp_evr(candidate, installed)
}
