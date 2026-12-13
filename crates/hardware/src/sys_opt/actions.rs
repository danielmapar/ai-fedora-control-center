//! Allowlisted kernel speed tuning, page-cache drop, and timeout-bounded SSD TRIM.

use super::{
    OPT_COMPACTION_PROACTIVENESS, OPT_DIRTY_BG_BYTES, OPT_DIRTY_BYTES, OPT_PAGE_CLUSTER,
    OPT_SWAPPINESS, OPT_THP_MODE, OPT_VFS_CACHE_PRESSURE, OPT_WATERMARK_BOOST_FACTOR, ProcRoots,
    SpeedDefaults, read_nvme_schedulers, read_sys_metrics, read_u64_stack,
};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const FSTRIM_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SUBPROC_CAPTURE_BYTES: usize = 256 * 1024;

/// Structured outcome of an SSD TRIM run so maintenance callers can truthfully distinguish
/// succeeded, skipped, and failed steps (`R13-13`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimOutcome {
    Succeeded(String),
    Skipped(String),
    Failed(String),
}

fn write_if_exists(path: &Path, val: &str, dry_run: bool) -> Result<(), String> {
    if !path.exists() || dry_run {
        return Ok(());
    }
    fs::write(path, val).map_err(|e| format!("write {} failed: {e}", path.display()))
}

pub fn apply_optimize_speed(roots: &ProcRoots, dry_run: bool) -> Result<String, String> {
    let vm = roots.proc_root.join("sys/vm");
    write_if_exists(&vm.join("swappiness"), &OPT_SWAPPINESS.to_string(), dry_run)?;
    write_if_exists(
        &vm.join("vfs_cache_pressure"),
        &OPT_VFS_CACHE_PRESSURE.to_string(),
        dry_run,
    )?;
    write_if_exists(
        &vm.join("dirty_background_bytes"),
        &OPT_DIRTY_BG_BYTES.to_string(),
        dry_run,
    )?;
    write_if_exists(
        &vm.join("dirty_bytes"),
        &OPT_DIRTY_BYTES.to_string(),
        dry_run,
    )?;
    write_if_exists(
        &vm.join("watermark_boost_factor"),
        &OPT_WATERMARK_BOOST_FACTOR.to_string(),
        dry_run,
    )?;
    write_if_exists(
        &vm.join("compaction_proactiveness"),
        &OPT_COMPACTION_PROACTIVENESS.to_string(),
        dry_run,
    )?;
    write_if_exists(
        &vm.join("page-cluster"),
        &OPT_PAGE_CLUSTER.to_string(),
        dry_run,
    )?;
    let _ = write_if_exists(&roots.thp_enabled, OPT_THP_MODE, dry_run);

    for info in read_nvme_schedulers(roots) {
        if info.scheduler != "none" {
            let p = roots.sys_block.join(&info.device).join("queue/scheduler");
            let _ = write_if_exists(&p, "none", dry_run);
        }
    }

    Ok("Applied low-latency VM/NVMe tuning (dirty 64/256 MiB, vfs=50, page-cluster=0, compaction=0, NVMe=none)".into())
}

pub fn reset_speed_defaults(
    roots: &ProcRoots,
    defaults: &SpeedDefaults,
    dry_run: bool,
) -> Result<String, String> {
    let vm = roots.proc_root.join("sys/vm");
    let mut errs: Vec<String> = Vec::new();
    let try_write = |errs: &mut Vec<String>, path: PathBuf, val: &str| {
        if let Err(e) = write_if_exists(&path, val, dry_run) {
            errs.push(e);
        }
    };

    if let Some(ref v) = defaults.swappiness {
        try_write(&mut errs, vm.join("swappiness"), v);
    }
    if let Some(ref v) = defaults.vfs_cache_pressure {
        try_write(&mut errs, vm.join("vfs_cache_pressure"), v);
    }

    if defaults.dirty_background_bytes.as_deref() == Some("0") {
        let mut ratio_ok = false;
        if let Some(ref r) = defaults.dirty_background_ratio {
            match write_if_exists(&vm.join("dirty_background_ratio"), r, dry_run) {
                Ok(()) => ratio_ok = true,
                Err(e) => errs.push(e),
            }
        }
        let bg_bytes_path = vm.join("dirty_background_bytes");
        if bg_bytes_path.exists()
            && !dry_run
            && read_u64_stack(&bg_bytes_path) != Some(0)
            && let Err(e) = fs::write(&bg_bytes_path, "0")
            && !(ratio_ok && e.raw_os_error() == Some(libc::EINVAL))
        {
            errs.push(format!("write {} failed: {e}", bg_bytes_path.display()));
        }
    } else if let Some(ref v) = defaults.dirty_background_bytes {
        try_write(&mut errs, vm.join("dirty_background_bytes"), v);
    }

    if defaults.dirty_bytes.as_deref() == Some("0") {
        let mut ratio_ok = false;
        if let Some(ref r) = defaults.dirty_ratio {
            match write_if_exists(&vm.join("dirty_ratio"), r, dry_run) {
                Ok(()) => ratio_ok = true,
                Err(e) => errs.push(e),
            }
        }
        let bytes_path = vm.join("dirty_bytes");
        if bytes_path.exists()
            && !dry_run
            && read_u64_stack(&bytes_path) != Some(0)
            && let Err(e) = fs::write(&bytes_path, "0")
            && !(ratio_ok && e.raw_os_error() == Some(libc::EINVAL))
        {
            errs.push(format!("write {} failed: {e}", bytes_path.display()));
        }
    } else if let Some(ref v) = defaults.dirty_bytes {
        try_write(&mut errs, vm.join("dirty_bytes"), v);
    }

    if let Some(ref v) = defaults.watermark_boost_factor {
        try_write(&mut errs, vm.join("watermark_boost_factor"), v);
    }
    if let Some(ref v) = defaults.compaction_proactiveness {
        try_write(&mut errs, vm.join("compaction_proactiveness"), v);
    }
    if let Some(ref v) = defaults.page_cluster {
        try_write(&mut errs, vm.join("page-cluster"), v);
    }
    if let Some(ref v) = defaults.thp_mode {
        let _ = write_if_exists(&roots.thp_enabled, v, dry_run);
    }
    for (dev, sched) in &defaults.nvme_schedulers {
        let p = roots.sys_block.join(dev).join("queue/scheduler");
        let _ = write_if_exists(&p, sched, dry_run);
    }

    if errs.is_empty() {
        Ok("Restored boot VM & NVMe scheduler defaults".into())
    } else {
        Err(errs.join("; "))
    }
}

pub fn drop_page_cache(roots: &ProcRoots, dry_run: bool) -> Result<String, String> {
    if dry_run {
        return Ok("Dry-run: drop clean page caches".into());
    }
    let before = read_sys_metrics(roots, None, None).mem_cached_mib;
    // SAFETY: POSIX `sync()` flushes dirty pages to disk before dropping clean caches.
    unsafe {
        libc::sync();
    }
    let p = roots.proc_root.join("sys/vm/drop_caches");
    fs::write(&p, "3\n").map_err(|e| format!("write {} failed: {e}", p.display()))?;
    let after = read_sys_metrics(roots, None, None).mem_cached_mib;
    let freed = before.saturating_sub(after);
    Ok(format!("Dropped clean caches ({freed} MiB reclaimed)"))
}

fn read_bounded_pipe<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = n.min(cap - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            Err(_) => break,
        }
    }
    buf
}

pub(crate) fn run_command_with_timeout(
    bin: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output, String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run {bin}: {e}"))?;

    let stdout_handle = child
        .stdout
        .take()
        .map(|out| thread::spawn(move || read_bounded_pipe(out, MAX_SUBPROC_CAPTURE_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|err| thread::spawn(move || read_bounded_pipe(err, MAX_SUBPROC_CAPTURE_BYTES)));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!("{bin} timed out after {}ms", timeout.as_millis()));
                }
                let rem = deadline.saturating_duration_since(now);
                thread::sleep(rem.min(Duration::from_millis(20)));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(format!("wait failed for {bin}: {e}"));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

pub fn trim_nvme_for_roots(roots: &ProcRoots, dry_run: bool) -> TrimOutcome {
    if dry_run {
        return TrimOutcome::Skipped("Dry-run: fstrim -av".into());
    }
    let bin: PathBuf = if let Some(ref custom) = roots.fstrim_bin {
        if !custom.exists() {
            return TrimOutcome::Failed(format!("fstrim binary not found: {}", custom.display()));
        }
        custom.clone()
    } else if Path::new("/usr/bin/fstrim").exists() {
        PathBuf::from("/usr/bin/fstrim")
    } else if Path::new("/usr/sbin/fstrim").exists() {
        PathBuf::from("/usr/sbin/fstrim")
    } else {
        return TrimOutcome::Failed("fstrim binary not found".into());
    };
    let bin_str = bin.to_string_lossy();
    let out = match run_command_with_timeout(&bin_str, &["-a", "-v"], FSTRIM_TIMEOUT) {
        Ok(o) => o,
        Err(e) => return TrimOutcome::Failed(e),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return TrimOutcome::Failed(if detail.is_empty() {
            format!("fstrim exited with status {}", out.status)
        } else {
            format!("fstrim failed: {detail}")
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let summary: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .collect();
    if summary.is_empty() {
        TrimOutcome::Succeeded("0 B trimmed".into())
    } else {
        TrimOutcome::Succeeded(summary.join(" · "))
    }
}

pub fn trim_nvme(dry_run: bool) -> Result<String, String> {
    match trim_nvme_for_roots(&ProcRoots::default(), dry_run) {
        TrimOutcome::Succeeded(s) | TrimOutcome::Skipped(s) => Ok(s),
        TrimOutcome::Failed(e) => Err(e),
    }
}
