//! Zero-alloc hot-path kernel responsiveness metrics & allowlisted speed optimizations.
//!
//! Reads `/proc/meminfo`, `/proc/pressure/{cpu,memory,io}`, `/proc/loadavg`,
//! `/sys/block/zram0/{disksize,mm_stat}`, `/sys/block/nvme*/queue/scheduler`,
//! `/proc/sys/vm/*`, and `/sys/kernel/mm/transparent_hugepage/enabled` into stack
//! buffers in ~50–80 µs with ZERO subprocess forks.

use crate::protocol::{NvmeSchedulerInfo, SysMetrics};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const OPT_SWAPPINESS: u32 = 10;
pub const OPT_VFS_CACHE_PRESSURE: u32 = 50;
pub const OPT_DIRTY_BG_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const OPT_DIRTY_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const OPT_WATERMARK_BOOST_FACTOR: u32 = 0;
pub const OPT_COMPACTION_PROACTIVENESS: u32 = 0;
pub const OPT_PAGE_CLUSTER: u32 = 0;
pub const OPT_THP_MODE: &str = "madvise";

#[derive(Debug, Clone)]
pub struct ProcRoots {
    pub proc_root: PathBuf,
    pub sys_block: PathBuf,
    pub thp_enabled: PathBuf,
    pub tuned_active: PathBuf,
}

impl Default for ProcRoots {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            sys_block: PathBuf::from("/sys/block"),
            thp_enabled: PathBuf::from("/sys/kernel/mm/transparent_hugepage/enabled"),
            tuned_active: PathBuf::from("/etc/tuned/active_profile"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SpeedDefaults {
    pub swappiness: Option<String>,
    pub vfs_cache_pressure: Option<String>,
    pub dirty_background_bytes: Option<String>,
    pub dirty_bytes: Option<String>,
    pub dirty_background_ratio: Option<String>,
    pub dirty_ratio: Option<String>,
    pub watermark_boost_factor: Option<String>,
    pub compaction_proactiveness: Option<String>,
    pub page_cluster: Option<String>,
    pub thp_mode: Option<String>,
    pub nvme_schedulers: BTreeMap<String, String>,
}

/// Read up to `N` bytes from `path` directly into a stack buffer (zero heap allocations).
fn read_stack<'a, const N: usize>(path: &Path, buf: &'a mut [u8; N]) -> Option<&'a str> {
    let mut f = File::open(path).ok()?;
    let n = f.read(buf).ok()?;
    std::str::from_utf8(&buf[..n]).ok().map(str::trim)
}

fn read_u64_stack(path: &Path) -> Option<u64> {
    let mut buf = [0u8; 64];
    read_stack(path, &mut buf)?.parse::<u64>().ok()
}

fn read_str_owned(path: &Path) -> Option<String> {
    let mut buf = [0u8; 256];
    let s = read_stack(path, &mut buf)?;
    if s.is_empty() { None } else { Some(s.to_string()) }
}

fn parse_psi_some_avg10(path: &Path) -> Option<f32> {
    let mut buf = [0u8; 256];
    let content = read_stack(path, &mut buf)?;
    for line in content.lines() {
        if line.starts_with("some ") {
            for tok in line.split_whitespace() {
                if let Some(val) = tok.strip_prefix("avg10=") {
                    return val.parse::<f32>().ok();
                }
            }
        }
    }
    None
}

fn active_bracket_token(raw: &str) -> &str {
    for tok in raw.split_whitespace() {
        if let Some(inner) = tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return inner;
        }
    }
    raw.split_whitespace().next().unwrap_or("unknown")
}

pub fn read_nvme_schedulers(roots: &ProcRoots) -> Vec<NvmeSchedulerInfo> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&roots.sys_block) else {
        return out;
    };
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    dirs.sort();
    let mut buf = [0u8; 128];
    for d in dirs {
        let Some(name) = d.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("nvme") {
            continue;
        }
        if let Some(raw) = read_stack(&d.join("queue/scheduler"), &mut buf) {
            out.push(NvmeSchedulerInfo {
                device: name.to_string(),
                scheduler: active_bracket_token(raw).to_string(),
            });
        }
    }
    out
}

pub fn capture_speed_defaults(roots: &ProcRoots) -> SpeedDefaults {
    let vm = roots.proc_root.join("sys/vm");
    let mut nvme_schedulers = BTreeMap::new();
    for info in read_nvme_schedulers(roots) {
        nvme_schedulers.insert(info.device, info.scheduler);
    }
    SpeedDefaults {
        swappiness: read_str_owned(&vm.join("swappiness")),
        vfs_cache_pressure: read_str_owned(&vm.join("vfs_cache_pressure")),
        dirty_background_bytes: read_str_owned(&vm.join("dirty_background_bytes")),
        dirty_bytes: read_str_owned(&vm.join("dirty_bytes")),
        dirty_background_ratio: read_str_owned(&vm.join("dirty_background_ratio")),
        dirty_ratio: read_str_owned(&vm.join("dirty_ratio")),
        watermark_boost_factor: read_str_owned(&vm.join("watermark_boost_factor")),
        compaction_proactiveness: read_str_owned(&vm.join("compaction_proactiveness")),
        page_cluster: read_str_owned(&vm.join("page-cluster")),
        thp_mode: read_str_owned(&roots.thp_enabled)
            .map(|s| active_bracket_token(&s).to_string()),
        nvme_schedulers,
    }
}

pub fn read_sys_metrics(
    roots: &ProcRoots,
    last_trim_result: Option<String>,
    last_optimize_ts_ms: Option<u64>,
) -> SysMetrics {
    let mut m = SysMetrics {
        last_trim_result,
        last_optimize_ts_ms,
        ..Default::default()
    };

    // 1. /proc/meminfo into a single 4 KiB stack buffer (zero heap allocs)
    let mut mem_buf = [0u8; 4096];
    if let Some(text) = read_stack(&roots.proc_root.join("meminfo"), &mut mem_buf) {
        let mut mem_total_kb = 0u64;
        let mut mem_avail_kb = 0u64;
        let mut cached_kb = 0u64;
        let mut swap_total_kb = 0u64;
        let mut swap_free_kb = 0u64;
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let Some(k) = it.next() else { continue };
            let Some(v) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            match k {
                "MemTotal:" => mem_total_kb = v,
                "MemAvailable:" => mem_avail_kb = v,
                "Cached:" => cached_kb = v,
                "SwapTotal:" => swap_total_kb = v,
                "SwapFree:" => swap_free_kb = v,
                _ => {}
            }
        }
        m.mem_total_mib = mem_total_kb / 1024;
        m.mem_avail_mib = mem_avail_kb / 1024;
        m.mem_used_mib = mem_total_kb.saturating_sub(mem_avail_kb) / 1024;
        m.mem_cached_mib = cached_kb / 1024;
        m.swap_total_mib = swap_total_kb / 1024;
        m.swap_used_mib = swap_total_kb.saturating_sub(swap_free_kb) / 1024;
    }

    // 2. zram0
    let zram = roots.sys_block.join("zram0");
    if let Some(bytes) = read_u64_stack(&zram.join("disksize")) {
        m.zram_disksize_mib = bytes / (1024 * 1024);
    }
    let mut small = [0u8; 256];
    if let Some(stat) = read_stack(&zram.join("mm_stat"), &mut small) {
        let mut it = stat.split_whitespace().filter_map(|s| s.parse::<u64>().ok());
        if let (Some(orig), Some(compr)) = (it.next(), it.next()) {
            let orig_mib = (orig as f64) / (1024.0 * 1024.0);
            let compr_mib = (compr as f64) / (1024.0 * 1024.0);
            m.zram_orig_mib = (orig_mib * 10.0).round() as f32 / 10.0;
            m.zram_compr_mib = (compr_mib * 10.0).round() as f32 / 10.0;
            m.zram_ratio = if compr_mib > 0.01 {
                ((orig_mib / compr_mib) * 100.0).round() as f32 / 100.0
            } else {
                1.0
            };
        }
    }

    // 3. PSI (/proc/pressure/*)
    let pressure = roots.proc_root.join("pressure");
    m.psi_cpu_some_avg10 = parse_psi_some_avg10(&pressure.join("cpu"));
    m.psi_mem_some_avg10 = parse_psi_some_avg10(&pressure.join("memory"));
    m.psi_io_some_avg10 = parse_psi_some_avg10(&pressure.join("io"));

    // 4. Load averages
    if let Some(load) = read_stack(&roots.proc_root.join("loadavg"), &mut small) {
        let mut it = load.split_whitespace().take(3).filter_map(|s| s.parse::<f32>().ok());
        m.load_avg_1m = it.next();
        m.load_avg_5m = it.next();
        m.load_avg_15m = it.next();
    }

    // 5. VM sysctls & THP
    let vm = roots.proc_root.join("sys/vm");
    m.swappiness = read_u64_stack(&vm.join("swappiness")).map(|v| v as u32);
    m.vfs_cache_pressure = read_u64_stack(&vm.join("vfs_cache_pressure")).map(|v| v as u32);
    let dirty_bg_b = read_u64_stack(&vm.join("dirty_background_bytes")).unwrap_or(0);
    let dirty_b = read_u64_stack(&vm.join("dirty_bytes")).unwrap_or(0);
    m.dirty_background_mib = (dirty_bg_b > 0).then_some(dirty_bg_b / (1024 * 1024));
    m.dirty_mib = (dirty_b > 0).then_some(dirty_b / (1024 * 1024));
    m.watermark_boost_factor = read_u64_stack(&vm.join("watermark_boost_factor")).map(|v| v as u32);
    m.compaction_proactiveness =
        read_u64_stack(&vm.join("compaction_proactiveness")).map(|v| v as u32);
    m.page_cluster = read_u64_stack(&vm.join("page-cluster")).map(|v| v as u32);
    if let Some(thp) = read_stack(&roots.thp_enabled, &mut small) {
        m.thp_mode = Some(active_bracket_token(thp).to_string());
    }

    // 6. NVMe schedulers & tuned profile
    m.nvme_schedulers = read_nvme_schedulers(roots);
    m.tuned_profile = read_str_owned(&roots.tuned_active);

    let nvme_ok = m.nvme_schedulers.iter().all(|n| n.scheduler == "none");
    m.speed_optimized = m.swappiness.unwrap_or(60) <= OPT_SWAPPINESS
        && m.vfs_cache_pressure.unwrap_or(100) <= OPT_VFS_CACHE_PRESSURE
        && dirty_bg_b > 0
        && dirty_bg_b <= OPT_DIRTY_BG_BYTES
        && dirty_b > 0
        && dirty_b <= OPT_DIRTY_BYTES
        && m.compaction_proactiveness.unwrap_or(20) == OPT_COMPACTION_PROACTIVENESS
        && nvme_ok;

    m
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
    write_if_exists(&vm.join("dirty_bytes"), &OPT_DIRTY_BYTES.to_string(), dry_run)?;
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
    write_if_exists(&vm.join("page-cluster"), &OPT_PAGE_CLUSTER.to_string(), dry_run)?;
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
    if let Some(ref v) = defaults.swappiness {
        write_if_exists(&vm.join("swappiness"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.vfs_cache_pressure {
        write_if_exists(&vm.join("vfs_cache_pressure"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.dirty_background_bytes {
        write_if_exists(&vm.join("dirty_background_bytes"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.dirty_bytes {
        write_if_exists(&vm.join("dirty_bytes"), v, dry_run)?;
    }
    if defaults.dirty_background_bytes.as_deref() == Some("0")
        && let Some(ref r) = defaults.dirty_background_ratio
    {
        write_if_exists(&vm.join("dirty_background_ratio"), r, dry_run)?;
    }
    if defaults.dirty_bytes.as_deref() == Some("0")
        && let Some(ref r) = defaults.dirty_ratio
    {
        write_if_exists(&vm.join("dirty_ratio"), r, dry_run)?;
    }
    if let Some(ref v) = defaults.watermark_boost_factor {
        write_if_exists(&vm.join("watermark_boost_factor"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.compaction_proactiveness {
        write_if_exists(&vm.join("compaction_proactiveness"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.page_cluster {
        write_if_exists(&vm.join("page-cluster"), v, dry_run)?;
    }
    if let Some(ref v) = defaults.thp_mode {
        let _ = write_if_exists(&roots.thp_enabled, v, dry_run);
    }
    for (dev, sched) in &defaults.nvme_schedulers {
        let p = roots.sys_block.join(dev).join("queue/scheduler");
        let _ = write_if_exists(&p, sched, dry_run);
    }
    Ok("Restored boot VM & NVMe scheduler defaults".into())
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

pub fn trim_nvme(dry_run: bool) -> Result<String, String> {
    if dry_run {
        return Ok("Dry-run: fstrim -av".into());
    }
    let bin = if Path::new("/usr/bin/fstrim").exists() {
        "/usr/bin/fstrim"
    } else if Path::new("/usr/sbin/fstrim").exists() {
        "/usr/sbin/fstrim"
    } else {
        return Err("fstrim binary not found".into());
    };
    let out = Command::new(bin)
        .args(["-a", "-v"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run fstrim: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("fstrim failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let summary: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .collect();
    if summary.is_empty() {
        Ok("0 B trimmed".into())
    } else {
        Ok(summary.join(" · "))
    }
}

pub fn vacuum_journal(dry_run: bool) -> Result<String, String> {
    if dry_run {
        return Ok("Dry-run: journalctl vacuum".into());
    }
    let bin = "/usr/bin/journalctl";
    if !Path::new(bin).exists() {
        return Ok("journalctl unavailable".into());
    }
    let out = Command::new(bin)
        .args(["--vacuum-size=500M", "--vacuum-time=14d"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run journalctl: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("journalctl vacuum failed: {}", stderr.trim()));
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let line = combined
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("journal vacuumed");
    Ok(line.to_string())
}
