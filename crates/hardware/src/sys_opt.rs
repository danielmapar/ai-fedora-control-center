//! Zero-alloc hot-path kernel responsiveness metrics & allowlisted speed optimizations.
//!
//! Uses reusable open file descriptors + `pread(2)` (`FileExt::read_at(..., 0)`) and a
//! two-tier cache (fast volatile `/proc` metrics every tick, slow sysctls/NVMe/tuned every
//! 2.5s and immediately invalidated on writes) for < 50 µs P50 metrics reads with ZERO forks.

use crate::protocol::{NvmeSchedulerInfo, SysMetrics};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const OPT_SWAPPINESS: u32 = 10;
pub const OPT_VFS_CACHE_PRESSURE: u32 = 50;
pub const OPT_DIRTY_BG_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const OPT_DIRTY_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const OPT_WATERMARK_BOOST_FACTOR: u32 = 0;
pub const OPT_COMPACTION_PROACTIVENESS: u32 = 0;
pub const OPT_PAGE_CLUSTER: u32 = 0;
pub const OPT_THP_MODE: &str = "madvise";

const SLOW_SYS_TTL: Duration = Duration::from_millis(2500);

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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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

fn read_fd_stack<'a, const N: usize>(
    slot: &mut Option<File>,
    path: &Path,
    buf: &'a mut [u8; N],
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
        // Reopen once on transient read failure (e.g., file recreated)
        *slot = File::open(path).ok();
        let f = slot.as_ref()?;
        f.read_at(buf, 0).ok()?
    };
    std::str::from_utf8(&buf[..n]).ok().map(str::trim)
}

fn read_u64_stack(path: &Path) -> Option<u64> {
    let mut buf = [0u8; 64];
    read_stack(path, &mut buf)?.parse::<u64>().ok()
}

fn read_str_owned(path: &Path) -> Option<String> {
    let mut buf = [0u8; 256];
    let s = read_stack(path, &mut buf)?;
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn parse_psi_text(content: &str) -> Option<f32> {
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

fn parse_psi_some_avg10(path: &Path) -> Option<f32> {
    let mut buf = [0u8; 256];
    let content = read_stack(path, &mut buf)?;
    parse_psi_text(content)
}

fn active_bracket_token(raw: &str) -> &str {
    for tok in raw.split_whitespace() {
        if let Some(inner) = tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return inner;
        }
    }
    raw.split_whitespace().next().unwrap_or("unknown")
}

pub fn read_boot_id(roots: &ProcRoots) -> String {
    read_str_owned(&roots.proc_root.join("sys/kernel/random/boot_id"))
        .unwrap_or_else(|| "ephemeral-boot".to_string())
}

pub fn read_cmdline(roots: &ProcRoots) -> String {
    fs::read_to_string(roots.proc_root.join("cmdline")).unwrap_or_default()
}

pub fn read_uptime_secs(roots: &ProcRoots) -> Option<f64> {
    let mut buf = [0u8; 128];
    let raw = read_stack(&roots.proc_root.join("uptime"), &mut buf)?;
    raw.split_whitespace().next()?.parse::<f64>().ok()
}

pub fn discover_nvme_sched_paths(roots: &ProcRoots) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&roots.sys_block) else {
        return out;
    };
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    dirs.sort();
    for d in dirs {
        let Some(name) = d.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("nvme") {
            continue;
        }
        let sched = d.join("queue/scheduler");
        if sched.exists() {
            out.push((name.to_string(), sched));
        }
    }
    out
}

pub fn read_nvme_schedulers(roots: &ProcRoots) -> Vec<NvmeSchedulerInfo> {
    let mut out = Vec::new();
    let mut buf = [0u8; 128];
    for (name, sched) in discover_nvme_sched_paths(roots) {
        if let Some(raw) = read_stack(&sched, &mut buf) {
            out.push(NvmeSchedulerInfo {
                device: name,
                scheduler: active_bracket_token(raw).to_string(),
            });
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct SlowSysCache {
    zram_disksize_mib: u64,
    swappiness: Option<u32>,
    vfs_cache_pressure: Option<u32>,
    dirty_bg_b: u64,
    dirty_b: u64,
    watermark_boost_factor: Option<u32>,
    compaction_proactiveness: Option<u32>,
    page_cluster: Option<u32>,
    thp_mode: Option<String>,
    nvme_schedulers: Vec<NvmeSchedulerInfo>,
    tuned_profile: Option<String>,
    speed_optimized: bool,
}

/// Persistent fd-reusing kernel metrics reader for the hot daemon loop (< 50 µs P50).
pub struct SysMetricsCache {
    roots: ProcRoots,
    meminfo_path: PathBuf,
    loadavg_path: PathBuf,
    psi_cpu_path: PathBuf,
    psi_mem_path: PathBuf,
    psi_io_path: PathBuf,
    zram_mm_path: PathBuf,
    nvme_paths: Vec<(String, PathBuf)>,
    fd_meminfo: Option<File>,
    fd_loadavg: Option<File>,
    fd_psi_cpu: Option<File>,
    fd_psi_mem: Option<File>,
    fd_psi_io: Option<File>,
    fd_zram_mm: Option<File>,
    slow: Option<(Instant, SlowSysCache)>,
}

impl SysMetricsCache {
    pub fn new(roots: ProcRoots) -> Self {
        let meminfo_path = roots.proc_root.join("meminfo");
        let loadavg_path = roots.proc_root.join("loadavg");
        let psi_cpu_path = roots.proc_root.join("pressure/cpu");
        let psi_mem_path = roots.proc_root.join("pressure/memory");
        let psi_io_path = roots.proc_root.join("pressure/io");
        let zram_mm_path = roots.sys_block.join("zram0/mm_stat");
        let nvme_paths = discover_nvme_sched_paths(&roots);
        Self {
            roots,
            meminfo_path,
            loadavg_path,
            psi_cpu_path,
            psi_mem_path,
            psi_io_path,
            zram_mm_path,
            nvme_paths,
            fd_meminfo: None,
            fd_loadavg: None,
            fd_psi_cpu: None,
            fd_psi_mem: None,
            fd_psi_io: None,
            fd_zram_mm: None,
            slow: None,
        }
    }

    pub fn invalidate_slow(&mut self) {
        self.slow = None;
    }

    fn refresh_slow(&mut self) -> &SlowSysCache {
        let now = Instant::now();
        let fresh = self
            .slow
            .as_ref()
            .is_some_and(|(ts, _)| now.duration_since(*ts) < SLOW_SYS_TTL);
        if !fresh {
            if self.nvme_paths.is_empty() {
                self.nvme_paths = discover_nvme_sched_paths(&self.roots);
            }
            let vm = self.roots.proc_root.join("sys/vm");
            let mut small = [0u8; 256];
            let zram_disksize_mib = read_u64_stack(&self.roots.sys_block.join("zram0/disksize"))
                .unwrap_or(0)
                / (1024 * 1024);
            let swappiness = read_u64_stack(&vm.join("swappiness")).map(|v| v as u32);
            let vfs_cache_pressure =
                read_u64_stack(&vm.join("vfs_cache_pressure")).map(|v| v as u32);
            let dirty_bg_b = read_u64_stack(&vm.join("dirty_background_bytes")).unwrap_or(0);
            let dirty_b = read_u64_stack(&vm.join("dirty_bytes")).unwrap_or(0);
            let watermark_boost_factor =
                read_u64_stack(&vm.join("watermark_boost_factor")).map(|v| v as u32);
            let compaction_proactiveness =
                read_u64_stack(&vm.join("compaction_proactiveness")).map(|v| v as u32);
            let page_cluster = read_u64_stack(&vm.join("page-cluster")).map(|v| v as u32);
            let thp_mode = read_stack(&self.roots.thp_enabled, &mut small)
                .map(|s| active_bracket_token(s).to_string());
            let mut nvme_schedulers = Vec::with_capacity(self.nvme_paths.len());
            for (name, sched) in &self.nvme_paths {
                if let Some(raw) = read_stack(sched, &mut small) {
                    nvme_schedulers.push(NvmeSchedulerInfo {
                        device: name.clone(),
                        scheduler: active_bracket_token(raw).to_string(),
                    });
                }
            }
            let tuned_profile = read_str_owned(&self.roots.tuned_active);
            let nvme_ok = nvme_schedulers.iter().all(|n| n.scheduler == "none");
            let speed_optimized = swappiness.unwrap_or(60) <= OPT_SWAPPINESS
                && vfs_cache_pressure.unwrap_or(100) <= OPT_VFS_CACHE_PRESSURE
                && dirty_bg_b > 0
                && dirty_bg_b <= OPT_DIRTY_BG_BYTES
                && dirty_b > 0
                && dirty_b <= OPT_DIRTY_BYTES
                && compaction_proactiveness.unwrap_or(20) == OPT_COMPACTION_PROACTIVENESS
                && nvme_ok;

            self.slow = Some((
                now,
                SlowSysCache {
                    zram_disksize_mib,
                    swappiness,
                    vfs_cache_pressure,
                    dirty_bg_b,
                    dirty_b,
                    watermark_boost_factor,
                    compaction_proactiveness,
                    page_cluster,
                    thp_mode,
                    nvme_schedulers,
                    tuned_profile,
                    speed_optimized,
                },
            ));
        }
        &self.slow.as_ref().expect("slow populated").1
    }

    pub fn read(
        &mut self,
        last_trim_result: Option<String>,
        last_optimize_ts_ms: Option<u64>,
    ) -> SysMetrics {
        let mut m = SysMetrics {
            last_trim_result,
            last_optimize_ts_ms,
            ..Default::default()
        };

        // 1. /proc/meminfo via pread into stack buffer (zero open/close, zero heap allocs)
        let mut mem_buf = [0u8; 4096];
        if let Some(text) = read_fd_stack(&mut self.fd_meminfo, &self.meminfo_path, &mut mem_buf) {
            let mut mem_total_kb = 0u64;
            let mut mem_avail_kb = 0u64;
            let mut cached_kb = 0u64;
            let mut swap_total_kb = 0u64;
            let mut swap_free_kb = 0u64;
            let mut found = 0u8;
            for line in text.lines() {
                let mut it = line.split_whitespace();
                let Some(k) = it.next() else { continue };
                let Some(v) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                match k {
                    "MemTotal:" => {
                        mem_total_kb = v;
                        found |= 1;
                    }
                    "MemAvailable:" => {
                        mem_avail_kb = v;
                        found |= 2;
                    }
                    "Cached:" => {
                        cached_kb = v;
                        found |= 4;
                    }
                    "SwapTotal:" => {
                        swap_total_kb = v;
                        found |= 8;
                    }
                    "SwapFree:" => {
                        swap_free_kb = v;
                        found |= 16;
                    }
                    _ => {}
                }
                if found == 31 {
                    break;
                }
            }
            m.mem_total_mib = mem_total_kb / 1024;
            m.mem_avail_mib = mem_avail_kb / 1024;
            m.mem_used_mib = mem_total_kb.saturating_sub(mem_avail_kb) / 1024;
            m.mem_cached_mib = cached_kb / 1024;
            m.swap_total_mib = swap_total_kb / 1024;
            m.swap_used_mib = swap_total_kb.saturating_sub(swap_free_kb) / 1024;
        }

        // 2. zram0 mm_stat (fast)
        let mut small = [0u8; 256];
        if let Some(stat) = read_fd_stack(&mut self.fd_zram_mm, &self.zram_mm_path, &mut small) {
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

        // 3. PSI (/proc/pressure/*) via pread
        if let Some(txt) = read_fd_stack(&mut self.fd_psi_cpu, &self.psi_cpu_path, &mut small) {
            m.psi_cpu_some_avg10 = parse_psi_text(txt);
        }
        if let Some(txt) = read_fd_stack(&mut self.fd_psi_mem, &self.psi_mem_path, &mut small) {
            m.psi_mem_some_avg10 = parse_psi_text(txt);
        }
        if let Some(txt) = read_fd_stack(&mut self.fd_psi_io, &self.psi_io_path, &mut small) {
            m.psi_io_some_avg10 = parse_psi_text(txt);
        }

        // 4. Load averages via pread
        if let Some(load) = read_fd_stack(&mut self.fd_loadavg, &self.loadavg_path, &mut small) {
            let mut it = load
                .split_whitespace()
                .take(3)
                .filter_map(|s| s.parse::<f32>().ok());
            m.load_avg_1m = it.next();
            m.load_avg_5m = it.next();
            m.load_avg_15m = it.next();
        }

        // 5. Cached slow tier (VM sysctls, THP, NVMe schedulers, tuned profile)
        let slow = self.refresh_slow().clone();
        m.zram_disksize_mib = slow.zram_disksize_mib;
        m.swappiness = slow.swappiness;
        m.vfs_cache_pressure = slow.vfs_cache_pressure;
        m.dirty_background_mib = (slow.dirty_bg_b > 0).then_some(slow.dirty_bg_b / (1024 * 1024));
        m.dirty_mib = (slow.dirty_b > 0).then_some(slow.dirty_b / (1024 * 1024));
        m.watermark_boost_factor = slow.watermark_boost_factor;
        m.compaction_proactiveness = slow.compaction_proactiveness;
        m.page_cluster = slow.page_cluster;
        m.thp_mode = slow.thp_mode;
        m.nvme_schedulers = slow.nvme_schedulers;
        m.tuned_profile = slow.tuned_profile;
        m.speed_optimized = slow.speed_optimized;

        m
    }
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

    let pressure = roots.proc_root.join("pressure");
    m.psi_cpu_some_avg10 = parse_psi_some_avg10(&pressure.join("cpu"));
    m.psi_mem_some_avg10 = parse_psi_some_avg10(&pressure.join("memory"));
    m.psi_io_some_avg10 = parse_psi_some_avg10(&pressure.join("io"));

    if let Some(load) = read_stack(&roots.proc_root.join("loadavg"), &mut small) {
        let mut it = load
            .split_whitespace()
            .take(3)
            .filter_map(|s| s.parse::<f32>().ok());
        m.load_avg_1m = it.next();
        m.load_avg_5m = it.next();
        m.load_avg_15m = it.next();
    }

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

    // On Linux kernels, restoring `dirty_*_ratio` automatically clears `dirty_*_bytes` to 0
    // whereas writing "0" directly to `dirty_*_bytes` can fail with EINVAL. Restore ratio first
    // when the boot default used ratio mode (`bytes == "0"`), and only best-effort clear bytes
    // for non-procfs test fixtures (ignoring EINVAL when ratio already succeeded).
    if defaults.dirty_background_bytes.as_deref() == Some("0") {
        let mut ratio_ok = false;
        if let Some(ref r) = defaults.dirty_background_ratio {
            match write_if_exists(&vm.join("dirty_background_ratio"), r, dry_run) {
                Ok(()) => ratio_ok = true,
                Err(e) => errs.push(e),
            }
        }
        let bg_bytes_path = vm.join("dirty_background_bytes");
        if bg_bytes_path.exists() && !dry_run && read_u64_stack(&bg_bytes_path) != Some(0) {
            if let Err(e) = fs::write(&bg_bytes_path, "0")
                && !(ratio_ok && e.raw_os_error() == Some(libc::EINVAL))
            {
                errs.push(format!("write {} failed: {e}", bg_bytes_path.display()));
            }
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
        if bytes_path.exists() && !dry_run && read_u64_stack(&bytes_path) != Some(0) {
            if let Err(e) = fs::write(&bytes_path, "0")
                && !(ratio_ok && e.raw_os_error() == Some(libc::EINVAL))
            {
                errs.push(format!("write {} failed: {e}", bytes_path.display()));
            }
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
