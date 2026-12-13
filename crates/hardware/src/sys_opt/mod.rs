//! Zero-alloc hot-path kernel responsiveness metrics & allowlisted speed optimizations.
//!
//! Uses reusable open file descriptors + `pread(2)` (`FileExt::read_at(..., 0)`) and a
//! two-tier cache (fast volatile `/proc` metrics every tick, slow sysctls/NVMe/tuned every
//! 2.5s and immediately invalidated on writes) for < 50 µs P50 metrics reads with ZERO forks.

mod actions;

#[cfg(test)]
pub(crate) use self::actions::run_command_with_timeout;
pub use self::actions::{
    TrimOutcome, apply_optimize_speed, drop_page_cache, reset_speed_defaults, trim_nvme,
    trim_nvme_for_roots,
};

use crate::protocol::{NvmeSchedulerInfo, SysMetrics};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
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
    /// Optional override binary path for `fstrim` (used in deterministic unit tests).
    pub fstrim_bin: Option<PathBuf>,
}

impl Default for ProcRoots {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            sys_block: PathBuf::from("/sys/block"),
            thp_enabled: PathBuf::from("/sys/kernel/mm/transparent_hugepage/enabled"),
            tuned_active: PathBuf::from("/etc/tuned/active_profile"),
            fstrim_bin: None,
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
        *slot = File::open(path).ok();
        let f = slot.as_ref()?;
        f.read_at(buf, 0).ok()?
    };
    std::str::from_utf8(&buf[..n]).ok().map(str::trim)
}

pub(super) fn read_u64_stack(path: &Path) -> Option<u64> {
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
    let secs = raw.split_whitespace().next()?.parse::<f64>().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(secs)
    } else {
        None
    }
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
    #[cfg(test)]
    full_reads: u64,
    #[cfg(test)]
    loadavg_reads: u64,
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
            #[cfg(test)]
            full_reads: 0,
            #[cfg(test)]
            loadavg_reads: 0,
        }
    }

    pub fn invalidate_slow(&mut self) {
        self.slow = None;
    }

    #[cfg(test)]
    pub fn full_read_count(&self) -> u64 {
        self.full_reads
    }

    #[cfg(test)]
    pub fn loadavg_read_count(&self) -> u64 {
        self.loadavg_reads
    }

    /// Zero-allocation 1-minute load average read reusing `fd_loadavg` via `pread(2)`.
    pub fn read_load_avg_1m(&mut self) -> Option<f32> {
        #[cfg(test)]
        {
            self.loadavg_reads = self.loadavg_reads.saturating_add(1);
        }
        let mut small = [0u8; 256];
        let load = read_fd_stack(&mut self.fd_loadavg, &self.loadavg_path, &mut small)?;
        load.split_whitespace().next()?.parse::<f32>().ok()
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
        #[cfg(test)]
        {
            self.full_reads = self.full_reads.saturating_add(1);
        }
        let mut m = SysMetrics {
            last_trim_result,
            last_optimize_ts_ms,
            ..Default::default()
        };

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

        let mut small = [0u8; 256];
        if let Some(stat) = read_fd_stack(&mut self.fd_zram_mm, &self.zram_mm_path, &mut small) {
            let mut it = stat
                .split_whitespace()
                .filter_map(|s| s.parse::<u64>().ok());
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

        if let Some(txt) = read_fd_stack(&mut self.fd_psi_cpu, &self.psi_cpu_path, &mut small) {
            m.psi_cpu_some_avg10 = parse_psi_text(txt);
        }
        if let Some(txt) = read_fd_stack(&mut self.fd_psi_mem, &self.psi_mem_path, &mut small) {
            m.psi_mem_some_avg10 = parse_psi_text(txt);
        }
        if let Some(txt) = read_fd_stack(&mut self.fd_psi_io, &self.psi_io_path, &mut small) {
            m.psi_io_some_avg10 = parse_psi_text(txt);
        }

        if let Some(load) = read_fd_stack(&mut self.fd_loadavg, &self.loadavg_path, &mut small) {
            let mut it = load
                .split_whitespace()
                .take(3)
                .filter_map(|s| s.parse::<f32>().ok());
            m.load_avg_1m = it.next();
            m.load_avg_5m = it.next();
            m.load_avg_15m = it.next();
        }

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
        thp_mode: read_str_owned(&roots.thp_enabled).map(|s| active_bracket_token(&s).to_string()),
        nvme_schedulers,
    }
}

pub fn read_sys_metrics(
    roots: &ProcRoots,
    last_trim_result: Option<String>,
    last_optimize_ts_ms: Option<u64>,
) -> SysMetrics {
    SysMetricsCache::new(roots.clone()).read(last_trim_result, last_optimize_ts_ms)
}
