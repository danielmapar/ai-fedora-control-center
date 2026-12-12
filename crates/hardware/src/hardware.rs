//! Direct sysfs + NVML + HID hardware abstraction for Alienware / Linux workstations.
//!
//! Uses 3-tier sensor caching + reusable `pread(2)` file descriptors + read-compare-skip
//! writes to keep daemon hot-path polling under ~2 ms while remaining 100% responsive to
//! CPU/GPU thermal spikes and manual controls.

use crate::lights::HidRoots;
use crate::nvml::{NvmlClient, NvmlSnapshot, PowerSetOutcome};
use crate::protocol::{
    DEFAULT_SAFE_MODE_FILE, MIN_SAFE_CPU_PL1_W, MIN_SAFE_CPU_PL2_W, MIN_SAFE_GPU_LIMIT_W,
    MIN_SAFE_MAX_PERF_PCT, MIN_SAFE_PL1_WINDOW_US, PowerTelemetry, TempReading, raw_to_pct,
};
use crate::sys_opt::{ProcRoots, SpeedDefaults, capture_speed_defaults, read_boot_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GPU_CACHE_TTL: Duration = Duration::from_millis(1000);
const SLOW_TIER_TTL: Duration = Duration::from_millis(5000);
const REDISCOVER_INTERVAL: Duration = Duration::from_secs(5);
const PROFILE_BG_WINDOW: Duration = Duration::from_secs(5);
const PROFILE_BG_MAX_WRITES_PER_WINDOW: u32 = 2;
const PROFILE_FG_MAX_WRITES_PER_WINDOW: u32 = 4;
const PROFILE_FORCE_COOLDOWN: Duration = Duration::from_secs(10);
const PROFILE_FAIL_BACKOFF: Duration = Duration::from_secs(30);
const GPU_WRITE_COOLDOWN: Duration = Duration::from_secs(5);
const GPU_FAIL_BACKOFF: Duration = Duration::from_secs(60);
const NVML_OPEN_RETRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct SysfsRoots {
    pub hwmon: PathBuf,
    pub platform_profile: PathBuf,
    pub platform_profile_choices: PathBuf,
    pub powercap: PathBuf,
    pub cpu_base: PathBuf,
    pub power_supply: PathBuf,
    pub dmi_id: PathBuf,
    pub pci_devices: PathBuf,
    pub awcc_socket: PathBuf,
    pub legacy_fan_socket: PathBuf,
    pub gmode_param: PathBuf,
    pub gmode_modprobe_conf: PathBuf,
    pub boot_defaults_path: PathBuf,
    pub safe_mode_file: PathBuf,
    pub proc_roots: ProcRoots,
    pub hid_roots: HidRoots,
    pub enable_nvml: bool,
}

impl Default for SysfsRoots {
    fn default() -> Self {
        Self {
            hwmon: PathBuf::from("/sys/class/hwmon"),
            platform_profile: PathBuf::from("/sys/firmware/acpi/platform_profile"),
            platform_profile_choices: PathBuf::from("/sys/firmware/acpi/platform_profile_choices"),
            powercap: PathBuf::from("/sys/class/powercap"),
            cpu_base: PathBuf::from("/sys/devices/system/cpu"),
            power_supply: PathBuf::from("/sys/class/power_supply"),
            dmi_id: PathBuf::from("/sys/devices/virtual/dmi/id"),
            pci_devices: PathBuf::from("/sys/bus/pci/devices"),
            awcc_socket: PathBuf::from("/run/awcc/awccd.sock"),
            legacy_fan_socket: PathBuf::from("/run/ai-fan-control/daemon.sock"),
            gmode_param: PathBuf::from("/sys/module/alienware_wmi/parameters/force_gmode"),
            gmode_modprobe_conf: PathBuf::from("/etc/modprobe.d/alienware-wmi-gmode.conf"),
            boot_defaults_path: PathBuf::from("/run/ai-control/boot-defaults.json"),
            safe_mode_file: PathBuf::from(DEFAULT_SAFE_MODE_FILE),
            proc_roots: ProcRoots::default(),
            hid_roots: HidRoots::default(),
            enable_nvml: true,
        }
    }
}

#[derive(Debug, Clone)]
struct HwmonDev {
    path: PathBuf,
    attrs: HashSet<String>,
}

impl HwmonDev {
    fn attr(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn has(&self, name: &str) -> bool {
        self.attrs.contains(name)
    }
}

#[derive(Debug, Clone)]
pub struct RawFanReading {
    pub index: u8,
    pub label: String,
    pub role: String,
    pub rpm: u32,
    pub rpm_ok: bool,
    pub min_rpm: u32,
    pub hw_max_rpm: u32,
    pub boost_raw: u8,
    pub boost_pct: u8,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HardwareDefaults {
    pub profile: Option<String>,
    pub cpu_pl1_w: Option<u32>,
    pub cpu_pl2_w: Option<u32>,
    pub cpu_mmio_pl1_w: Option<u32>,
    pub cpu_mmio_pl2_w: Option<u32>,
    pub cpu_governor: Option<String>,
    pub cpu_epp: Option<String>,
    pub turbo_enabled: Option<bool>,
    pub hwp_dynamic_boost: Option<bool>,
    pub max_perf_pct: Option<u8>,
    pub min_perf_pct: Option<u8>,
    pub cpu_pl1_window_us: Option<u64>,
    pub tcc_offset_c: Option<u8>,
    pub gpu_default_w: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BootDefaultsBundle {
    boot_id: String,
    hardware: HardwareDefaults,
    speed: SpeedDefaults,
}

#[derive(Debug)]
struct FanMeta {
    index: u8,
    label: String,
    role: String,
    min_rpm: u32,
    hw_max_rpm: u32,
    input_path: PathBuf,
    boost_path: PathBuf,
    input_fd: Option<File>,
    boost_fd: Option<File>,
}

#[derive(Debug, Clone)]
struct SlowTempMeta {
    label: String,
    source: String,
    input_path: PathBuf,
}

pub struct Hardware {
    roots: SysfsRoots,
    aw: Option<HwmonDev>,
    fan_meta: Vec<FanMeta>,
    dell_smm: Option<HwmonDev>,
    dell_ddv: Option<HwmonDev>,
    coretemp: Option<HwmonDev>,
    nvmes: Vec<HwmonDev>,
    rapl_msr_pkg: Option<PathBuf>,
    rapl_mmio_pkg: Option<PathBuf>,
    proc_thermal_dir: Option<PathBuf>,
    cpu_pl_max_w: u32,
    cached_profile_choices: Vec<String>,
    cached_gov_choices: Vec<String>,
    cached_epp_choices: Vec<String>,
    cached_gov_paths: Vec<PathBuf>,
    cached_epp_paths: Vec<PathBuf>,
    cached_ac_online_paths: Vec<PathBuf>,
    cached_gmode_ready: bool,
    cached_cpu_crit_c: Option<f32>,
    cached_max_energy_uj: u64,
    cached_slow_temp_meta: Vec<SlowTempMeta>,
    fd_cpu_temp: Option<File>,
    cpu_temp_path: Option<PathBuf>,
    fd_rapl_energy: Option<File>,
    rapl_energy_path: Option<PathBuf>,
    nvml: Option<NvmlClient>,
    gpu_writable: Option<bool>,
    tcc_writable: Option<bool>,
    last_energy_uj: Option<(u64, Instant)>,
    last_cpu_watts: Option<f32>,
    last_rediscover_at: Instant,
    // Per-tick & tiered caches (invalidated by begin_tick / writes / TTL)
    tick_cpu_temp: Option<(Option<f32>, Option<f32>)>,
    tick_fans: Option<Vec<RawFanReading>>,
    cached_gpu: Option<(Instant, Option<NvmlSnapshot>)>,
    cached_slow_temps: Option<(Instant, Vec<TempReading>)>,
    cached_ac_online: Option<(Instant, Option<bool>)>,
    cached_conflicts: Option<(Instant, Vec<String>)>,
    cached_profile: Option<(Instant, Option<String>)>,
    profile_bg_window: Option<(Instant, u32)>,
    last_profile_force_at: Option<Instant>,
    profile_backoff_until: Option<Instant>,
    last_gpu_write_at: Option<Instant>,
    gpu_backoff_until: Option<Instant>,
    last_nvml_open_attempt: Option<Instant>,
    gpu_pci_runtime_status_path: Option<PathBuf>,
    model_name: String,
    dry_run: bool,
}

#[inline]
fn read_small_buf(path: &Path, buf: &mut [u8; 256]) -> Option<usize> {
    let mut f = File::open(path).ok()?;
    let n = f.read(buf).ok()?;
    Some(n)
}

#[inline]
fn read_fd_str<'a>(slot: &mut Option<File>, path: &Path, buf: &'a mut [u8; 256]) -> Option<&'a str> {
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

fn read_fd_u64(slot: &mut Option<File>, path: &Path) -> Option<u64> {
    let mut buf = [0u8; 256];
    read_fd_str(slot, path, &mut buf)?.parse::<u64>().ok()
}

fn read_fd_i64(slot: &mut Option<File>, path: &Path) -> Option<i64> {
    let mut buf = [0u8; 256];
    read_fd_str(slot, path, &mut buf)?.parse::<i64>().ok()
}

fn read_trimmed(path: &Path) -> Option<String> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    let s = std::str::from_utf8(&buf[..n]).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn read_i64(path: &Path) -> Option<i64> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
}

fn write_sysfs(path: &Path, value: &str, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    fs::write(path, value).map_err(|e| format!("write {} failed: {e}", path.display()))
}

/// Read current sysfs attribute into a stack buffer and skip the write when identical.
/// Eliminates redundant kernel IPI/cpufreq/RAPL/EC writes during steady 350ms ticks.
fn write_sysfs_if_changed(path: &Path, value: &str, dry_run: bool) -> Result<bool, String> {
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

impl Hardware {
    pub fn new(roots: SysfsRoots, dry_run: bool) -> Self {
        let mut hw = Self {
            roots,
            aw: None,
            fan_meta: Vec::new(),
            dell_smm: None,
            dell_ddv: None,
            coretemp: None,
            nvmes: Vec::new(),
            rapl_msr_pkg: None,
            rapl_mmio_pkg: None,
            proc_thermal_dir: None,
            cpu_pl_max_w: 0,
            cached_profile_choices: Vec::new(),
            cached_gov_choices: Vec::new(),
            cached_epp_choices: Vec::new(),
            cached_gov_paths: Vec::new(),
            cached_epp_paths: Vec::new(),
            cached_ac_online_paths: Vec::new(),
            cached_gmode_ready: false,
            cached_cpu_crit_c: None,
            cached_max_energy_uj: u64::MAX,
            cached_slow_temp_meta: Vec::new(),
            fd_cpu_temp: None,
            cpu_temp_path: None,
            fd_rapl_energy: None,
            rapl_energy_path: None,
            nvml: None,
            gpu_writable: None,
            tcc_writable: None,
            last_energy_uj: None,
            last_cpu_watts: None,
            last_rediscover_at: Instant::now(),
            tick_cpu_temp: None,
            tick_fans: None,
            cached_gpu: None,
            cached_slow_temps: None,
            cached_ac_online: None,
            cached_conflicts: None,
            cached_profile: None,
            profile_bg_window: None,
            last_profile_force_at: None,
            profile_backoff_until: None,
            last_gpu_write_at: None,
            gpu_backoff_until: None,
            last_nvml_open_attempt: None,
            gpu_pci_runtime_status_path: None,
            model_name: String::new(),
            dry_run,
        };
        hw.refresh_devices();
        hw
    }

    pub fn proc_roots(&self) -> &ProcRoots {
        &self.roots.proc_roots
    }

    pub fn boot_defaults_path(&self) -> &Path {
        &self.roots.boot_defaults_path
    }

    pub fn safe_mode_file(&self) -> &Path {
        &self.roots.safe_mode_file
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Start a new control/telemetry tick: clears per-tick fast-sensor memoization and
    /// periodically re-attempts fan discovery if no fans were present at boot.
    pub fn begin_tick(&mut self) {
        self.tick_cpu_temp = None;
        self.tick_fans = None;
        if self.fan_meta.is_empty() && self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL {
            self.refresh_devices();
        }
    }

    pub fn refresh_devices(&mut self) {
        self.last_rediscover_at = Instant::now();
        let mut by_name: BTreeMap<String, Vec<HwmonDev>> = BTreeMap::new();
        if let Ok(entries) = fs::read_dir(&self.roots.hwmon) {
            let mut dirs: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .collect();
            dirs.sort();
            for d in dirs {
                let Some(name) = read_trimmed(&d.join("name")) else {
                    continue;
                };
                let mut attrs = HashSet::new();
                if let Ok(list) = fs::read_dir(&d) {
                    for item in list.flatten() {
                        if let Some(n) = item.file_name().to_str() {
                            attrs.insert(n.to_string());
                        }
                    }
                }
                by_name
                    .entry(name)
                    .or_default()
                    .push(HwmonDev { path: d, attrs });
            }
        }

        self.aw = by_name.get("alienware_wmi").and_then(|v| v.first()).cloned();
        self.dell_smm = by_name.get("dell_smm").and_then(|v| v.first()).cloned();
        self.dell_ddv = by_name.get("dell_ddv").and_then(|v| v.first()).cloned();
        self.coretemp = by_name.get("coretemp").and_then(|v| v.first()).cloned();
        self.nvmes = by_name.get("nvme").cloned().unwrap_or_default();

        self.rapl_msr_pkg = self.find_rapl_pkg("intel-rapl:");
        self.rapl_mmio_pkg = self.find_rapl_pkg("intel-rapl-mmio:");
        self.proc_thermal_dir = self.find_proc_thermal();
        let detected_max = self.detect_cpu_pl_max_w();
        self.cpu_pl_max_w = self.cpu_pl_max_w.max(detected_max);
        self.model_name = read_trimmed(&self.roots.dmi_id.join("product_name"))
            .unwrap_or_else(|| "Linux Workstation".to_string());

        // Pre-open hot-path fast-tier file descriptors
        if let Some(ct) = &self.coretemp {
            let p = ct.attr("temp1_input");
            self.cached_cpu_crit_c = read_i64(&ct.attr("temp1_crit")).map(|c| (c as f32) / 1000.0);
            self.fd_cpu_temp = File::open(&p).ok();
            self.cpu_temp_path = Some(p);
        } else if let Some(aw) = &self.aw {
            let p = aw.attr("temp1_input");
            self.cached_cpu_crit_c = Some(100.0);
            self.fd_cpu_temp = File::open(&p).ok();
            self.cpu_temp_path = Some(p);
        } else {
            self.cpu_temp_path = None;
            self.fd_cpu_temp = None;
            self.cached_cpu_crit_c = None;
        }

        if let Some(rapl) = &self.rapl_msr_pkg {
            let p = rapl.join("energy_uj");
            self.cached_max_energy_uj =
                read_u64(&rapl.join("max_energy_range_uj")).unwrap_or(u64::MAX);
            self.fd_rapl_energy = File::open(&p).ok();
            self.rapl_energy_path = Some(p);
        } else {
            self.rapl_energy_path = None;
            self.fd_rapl_energy = None;
            self.cached_max_energy_uj = u64::MAX;
        }

        // Cache static fan metadata + open fds once (eliminates 12 WMI/EC traps + 8 opens/tick).
        self.fan_meta.clear();
        if let Some(aw) = &self.aw {
            for i in 1u8..=6 {
                let input_attr = format!("fan{i}_input");
                if !aw.has(&input_attr) {
                    continue;
                }
                let min_rpm = read_u64(&aw.attr(&format!("fan{i}_min"))).unwrap_or(0) as u32;
                let hw_max_rpm = read_u64(&aw.attr(&format!("fan{i}_max"))).unwrap_or(0) as u32;
                let base_label = read_trimmed(&aw.attr(&format!("fan{i}_label")))
                    .unwrap_or_else(|| "Fan".into());
                let low = base_label.to_ascii_lowercase();
                let role = if low.contains("cpu") || low.contains("processor") {
                    "cpu"
                } else if low.contains("gpu") || low.contains("video") {
                    "gpu"
                } else {
                    "other"
                }
                .to_string();
                let input_path = aw.attr(&input_attr);
                let boost_path = aw.attr(&format!("fan{i}_boost"));
                let input_fd = File::open(&input_path).ok();
                let boost_fd = File::open(&boost_path).ok();
                self.fan_meta.push(FanMeta {
                    index: i,
                    label: format!("{base_label} {i}"),
                    role,
                    min_rpm,
                    hw_max_rpm,
                    input_path,
                    boost_path,
                    input_fd,
                    boost_fd,
                });
            }
        }

        // Pre-discover slow-tier thermal sensor paths & labels once (zero label reads per tick!)
        self.cached_slow_temp_meta.clear();
        if let Some(aw) = &self.aw {
            for idx in 1..=2 {
                let input_path = aw.attr(&format!("temp{idx}_input"));
                if let Some(lbl) = read_trimmed(&aw.attr(&format!("temp{idx}_label")))
                    && input_path.exists()
                {
                    self.cached_slow_temp_meta.push(SlowTempMeta {
                        label: format!("{lbl} (EC)"),
                        source: "alienware_wmi".into(),
                        input_path,
                    });
                }
            }
        }
        if let Some(smm) = &self.dell_smm {
            for idx in [3u8, 4, 5, 6] {
                let input_path = smm.attr(&format!("temp{idx}_input"));
                if let Some(lbl) = read_trimmed(&smm.attr(&format!("temp{idx}_label")))
                    && input_path.exists()
                {
                    self.cached_slow_temp_meta.push(SlowTempMeta {
                        label: lbl,
                        source: "dell_smm".into(),
                        input_path,
                    });
                }
            }
        }
        if let Some(ddv) = &self.dell_ddv {
            for idx in 1..=10 {
                let input_path = ddv.attr(&format!("temp{idx}_input"));
                if let Some(lbl) = read_trimmed(&ddv.attr(&format!("temp{idx}_label")))
                    && input_path.exists()
                {
                    self.cached_slow_temp_meta.push(SlowTempMeta {
                        label: lbl,
                        source: "dell_ddv".into(),
                        input_path,
                    });
                }
            }
        }
        for (n, dev) in self.nvmes.iter().enumerate() {
            let input_path = dev.attr("temp1_input");
            if input_path.exists() {
                let label = if self.nvmes.len() > 1 {
                    format!("NVMe {}", n + 1)
                } else {
                    "NVMe".into()
                };
                self.cached_slow_temp_meta.push(SlowTempMeta {
                    label,
                    source: "nvme".into(),
                    input_path,
                });
            }
        }

        // Cache static kernel capability lists & CPU/AC paths once.
        // Filter out non-writable `custom` profile exposed by alienware_wmi (always fails EINVAL).
        let is_alienware = self.aw.is_some();
        self.cached_profile_choices = read_trimmed(&self.roots.platform_profile_choices)
            .map(|s| {
                s.split_whitespace()
                    .filter(|p| !(is_alienware && *p == "custom"))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        self.cached_gov_choices = read_trimmed(
            &self
                .roots
                .cpu_base
                .join("cpu0/cpufreq/scaling_available_governors"),
        )
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
        self.cached_epp_choices = read_trimmed(
            &self
                .roots
                .cpu_base
                .join("cpu0/cpufreq/energy_performance_available_preferences"),
        )
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
        self.cached_gov_paths = self.scan_cpu_cpufreq_paths("scaling_governor");
        self.cached_epp_paths = self.scan_cpu_cpufreq_paths("energy_performance_preference");
        self.cached_ac_online_paths = self.scan_ac_online_paths();
        self.cached_gmode_ready = self.detect_gmode_ready();

        // Invalidate tiered telemetry caches after rediscovery
        self.tick_cpu_temp = None;
        self.tick_fans = None;
        self.cached_slow_temps = None;
        self.cached_ac_online = None;
        self.cached_conflicts = None;
        self.cached_profile = None;

        // Discover NVIDIA PCI device runtime PM status path (allows skipping NVML when dGPU is suspended)
        self.gpu_pci_runtime_status_path = None;
        if let Ok(entries) = fs::read_dir(&self.roots.pci_devices) {
            for e in entries.flatten() {
                let dir = e.path();
                if read_trimmed(&dir.join("vendor")).as_deref() == Some("0x10de") {
                    let cls = read_trimmed(&dir.join("class")).unwrap_or_default();
                    if cls.starts_with("0x0300") || cls.starts_with("0x0302") {
                        let rs = dir.join("power/runtime_status");
                        if rs.exists() {
                            self.gpu_pci_runtime_status_path = Some(rs);
                            break;
                        }
                    }
                }
            }
        }

        self.ensure_nvml_open();
    }

    /// Lazily open NVML when enabled and the dGPU is awake (with 10s retry backoff),
    /// so starting the daemon while the dGPU is RTD3-suspended never disables GPU telemetry
    /// or GPU Thermal Guard once the dGPU later wakes up.
    fn ensure_nvml_open(&mut self) {
        if !self.roots.enable_nvml || self.nvml.is_some() || self.is_gpu_pci_suspended() {
            return;
        }
        let now = Instant::now();
        if self
            .last_nvml_open_attempt
            .is_some_and(|t| now.duration_since(t) < NVML_OPEN_RETRY_INTERVAL)
        {
            return;
        }
        self.last_nvml_open_attempt = Some(now);
        self.nvml = NvmlClient::open();
    }

    fn find_rapl_pkg(&self, prefix: &str) -> Option<PathBuf> {
        let mut entries: Vec<PathBuf> = fs::read_dir(&self.roots.powercap)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(prefix) && !n[prefix.len()..].contains(':'))
            })
            .collect();
        entries.sort();
        for dir in entries {
            if read_trimmed(&dir.join("name")).as_deref() == Some("package-0") {
                return Some(dir);
            }
        }
        None
    }

    fn find_proc_thermal(&self) -> Option<PathBuf> {
        let mut entries: Vec<PathBuf> = fs::read_dir(&self.roots.pci_devices)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for dir in entries {
            if dir.join("tcc_offset_degree_celsius").exists()
                || dir
                    .join("power_limits")
                    .join("power_limit_0_max_uw")
                    .exists()
            {
                return Some(dir);
            }
        }
        None
    }

    fn detect_cpu_pl_max_w(&self) -> u32 {
        let mut max_uw: u64 = 0;
        if let Some(pt) = &self.proc_thermal_dir {
            for attr in ["power_limit_0_max_uw", "power_limit_1_max_uw"] {
                if let Some(v) = read_u64(&pt.join("power_limits").join(attr)) {
                    max_uw = max_uw.max(v);
                }
            }
        }
        for rapl in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg]
            .into_iter()
            .flatten()
        {
            for attr in [
                "constraint_0_max_power_uw",
                "constraint_0_power_limit_uw",
                "constraint_1_power_limit_uw",
            ] {
                if let Some(v) = read_u64(&rapl.join(attr)) {
                    max_uw = max_uw.max(v);
                }
            }
        }
        let watts = ((max_uw + 500_000) / 1_000_000) as u32;
        watts.clamp(45, 300)
    }

    fn scan_cpu_cpufreq_paths(&self, attr: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.roots.cpu_base) {
            for e in entries.flatten() {
                let name = e.file_name();
                let Some(s) = name.to_str() else { continue };
                if let Some(rest) = s.strip_prefix("cpu")
                    && !rest.is_empty()
                    && rest.bytes().all(|b| b.is_ascii_digit())
                {
                    let p = e.path().join("cpufreq").join(attr);
                    if p.exists() {
                        out.push(p);
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn scan_ac_online_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.roots.power_supply) {
            for e in entries.flatten() {
                let d = e.path();
                if read_trimmed(&d.join("type")).as_deref() == Some("Mains") {
                    let online = d.join("online");
                    if online.exists() {
                        out.push(online);
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn detect_gmode_ready(&self) -> bool {
        if let Some(v) = read_trimmed(&self.roots.gmode_param) {
            return matches!(v.to_ascii_lowercase().as_str(), "y" | "1" | "true");
        }
        if let Ok(conf) = fs::read_to_string(&self.roots.gmode_modprobe_conf) {
            for line in conf.lines() {
                let s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                let low = s.to_ascii_lowercase();
                if (low.contains("alienware_wmi") || low.contains("alienware-wmi"))
                    && (low.contains("force_gmode=1")
                        || low.contains("force_gmode=y")
                        || low.contains("force_gmode=true"))
                {
                    return true;
                }
            }
        }
        if self.roots.hwmon == Path::new("/sys/class/hwmon")
            && let Ok(cmdline) = fs::read_to_string("/proc/cmdline")
        {
            let low = cmdline.to_ascii_lowercase();
            if low.contains("alienware_wmi.force_gmode=1")
                || low.contains("alienware-wmi.force_gmode=1")
                || low.contains("alienware_wmi.force_gmode=y")
            {
                return true;
            }
        }
        false
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    pub fn fan_control_available(&self) -> bool {
        self.aw.as_ref().is_some_and(|aw| aw.has("fan1_boost"))
    }

    pub fn fan_indices(&self) -> Vec<u8> {
        self.fan_meta.iter().map(|m| m.index).collect()
    }

    pub fn read_fans_live(&mut self) -> Vec<RawFanReading> {
        let mut out = Vec::with_capacity(self.fan_meta.len());
        for m in &mut self.fan_meta {
            let rpm_opt = read_fd_u64(&mut m.input_fd, &m.input_path);
            let boost_raw = read_fd_u64(&mut m.boost_fd, &m.boost_path)
                .unwrap_or(0)
                .min(255) as u8;
            out.push(RawFanReading {
                index: m.index,
                label: m.label.clone(),
                role: m.role.clone(),
                rpm: rpm_opt.unwrap_or(0) as u32,
                rpm_ok: rpm_opt.is_some(),
                min_rpm: m.min_rpm,
                hw_max_rpm: m.hw_max_rpm,
                boost_raw,
                boost_pct: raw_to_pct(boost_raw),
            });
        }
        out
    }

    /// Per-tick memoized fan reading (reads `alienware_wmi` at most once per tick;
    /// invalidated automatically whenever `set_fan_boost` modifies a fan).
    pub fn read_fans(&mut self) -> Vec<RawFanReading> {
        if let Some(ref cached) = self.tick_fans {
            return cached.clone();
        }
        let fresh = self.read_fans_live();
        self.tick_fans = Some(fresh.clone());
        fresh
    }

    pub fn set_fan_boost(&mut self, index: u8, raw: u8) -> Result<(), String> {
        let aw = self
            .aw
            .as_ref()
            .ok_or_else(|| "alienware_wmi hwmon device not found".to_string())?;
        let attr = format!("fan{index}_boost");
        if !aw.has(&attr) {
            return Err(format!("fan {index} does not expose {attr}"));
        }
        let path = aw.attr(&attr);
        let raw_s = raw.to_string();
        if write_sysfs_if_changed(&path, &raw_s, self.dry_run)? {
            self.tick_fans = None;
        }
        Ok(())
    }

    pub fn get_profile_live(&self) -> Option<String> {
        read_trimmed(&self.roots.platform_profile)
    }

    pub fn get_profile(&mut self) -> Option<String> {
        let now = Instant::now();
        if let Some((ts, ref val)) = self.cached_profile
            && now.duration_since(ts) < Duration::from_millis(2500)
        {
            return val.clone();
        }
        let val = self.get_profile_live();
        self.cached_profile = Some((now, val.clone()));
        val
    }

    pub fn get_profile_choices(&self) -> Vec<String> {
        self.cached_profile_choices.clone()
    }

    pub fn gmode_ready(&self) -> bool {
        self.cached_gmode_ready
    }

    fn record_profile_write(&mut self, now: Instant) {
        match self.profile_bg_window {
            Some((start, count)) if now.duration_since(start) < PROFILE_BG_WINDOW => {
                self.profile_bg_window = Some((start, count.saturating_add(1)));
            }
            _ => {
                self.profile_bg_window = Some((now, 1));
            }
        }
    }

    pub fn set_profile(&mut self, profile: &str) -> Result<(), String> {
        let choices = self.get_profile_choices();
        if !choices.iter().any(|c| c == profile) {
            return Err(format!("unsupported platform profile '{profile}'"));
        }
        if self.get_profile().as_deref() == Some(profile) {
            return Ok(());
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if let Some((start, count)) = self.profile_bg_window
            && now.duration_since(start) < PROFILE_BG_WINDOW
            && count >= PROFILE_FG_MAX_WRITES_PER_WINDOW
        {
            return Err("platform_profile write rate-limited (too many changes in 5s)".into());
        }
        let res = write_sysfs(&self.roots.platform_profile, profile, self.dry_run);
        self.cached_profile = None;
        self.record_profile_write(now);
        if let Err(e) = res {
            self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
            return Err(e);
        }
        if !self.dry_run {
            let actual = self.get_profile_live();
            if actual.as_deref() != Some(profile) {
                self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
            self.cached_profile = Some((now, actual));
        }
        self.profile_backoff_until = None;
        Ok(())
    }

    /// Rate-limited background profile setter: allows genuine enter/exit state transitions
    /// (up to 2 writes per 5s window), hard-throttles any ping-pong churn beyond that, and
    /// backs off for 30s after any firmware rejection so WMI/SBIOS is never spammed.
    pub fn set_profile_bg(&mut self, profile: &str) -> Result<(), String> {
        if self.get_profile().as_deref() == Some(profile) {
            return Ok(());
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if let Some((start, count)) = self.profile_bg_window
            && now.duration_since(start) < PROFILE_BG_WINDOW
            && count >= PROFILE_BG_MAX_WRITES_PER_WINDOW
        {
            return Err("platform_profile background write rate-limited".into());
        }
        self.set_profile(profile)
    }

    /// Force-retrigger a platform profile transition so WMAX G-Mode (`0xAB`) actually fires
    /// even when sysfs already reported `performance` before `force_gmode=1` was armed.
    /// Strictly gated on `gmode_ready`, rate-limited (`PROFILE_FORCE_COOLDOWN`), and backed
    /// off on firmware rejection so it can NEVER cause an ACPI/SBIOS write storm.
    pub fn set_profile_force(&mut self, profile: &str) -> Result<(), String> {
        if !self.cached_gmode_ready {
            return self.set_profile_bg(profile);
        }
        let choices = self.get_profile_choices();
        if !choices.iter().any(|c| c == profile) {
            return Err(format!("unsupported platform profile '{profile}'"));
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if self
            .last_profile_force_at
            .is_some_and(|t| now.duration_since(t) < PROFILE_FORCE_COOLDOWN)
            && self.get_profile().as_deref() == Some(profile)
        {
            return Ok(());
        }
        if self.get_profile().as_deref() == Some(profile) {
            let bounce = ["balanced-performance", "balanced"]
                .into_iter()
                .find(|c| *c != profile && choices.iter().any(|ch| ch == c));
            if let Some(alt) = bounce {
                let _ = write_sysfs(&self.roots.platform_profile, alt, self.dry_run);
            }
        }
        let res = write_sysfs(&self.roots.platform_profile, profile, self.dry_run);
        self.cached_profile = None;
        self.record_profile_write(now);
        self.last_profile_force_at = Some(now);
        if let Err(e) = res {
            self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
            return Err(e);
        }
        if !self.dry_run {
            let actual = self.get_profile_live();
            if actual.as_deref() != Some(profile) {
                self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
            self.cached_profile = Some((now, actual));
        }
        self.profile_backoff_until = None;
        Ok(())
    }

    pub fn sample_cpu_watts(&mut self) -> Option<f32> {
        let path = self.rapl_energy_path.clone()?;
        let cur_uj = read_fd_u64(&mut self.fd_rapl_energy, &path)?;
        let now = Instant::now();
        let max_range = self.cached_max_energy_uj;

        if let Some((prev_uj, prev_t)) = self.last_energy_uj {
            let dt = now.duration_since(prev_t).as_secs_f64();
            if dt >= 0.15 {
                let delta_uj = if cur_uj >= prev_uj {
                    cur_uj - prev_uj
                } else if max_range > prev_uj {
                    (max_range - prev_uj).saturating_add(cur_uj)
                } else {
                    0
                };
                let watts = (delta_uj as f64) / (dt * 1_000_000.0);
                if (0.0..=500.0).contains(&watts) {
                    self.last_cpu_watts = Some((watts * 10.0).round() as f32 / 10.0);
                }
                self.last_energy_uj = Some((cur_uj, now));
            }
        } else {
            self.last_energy_uj = Some((cur_uj, now));
        }
        self.last_cpu_watts
    }

    fn read_rapl_watts(dir: &Option<PathBuf>, idx: u8) -> Option<u32> {
        let p = dir.as_ref()?;
        let uw = read_u64(&p.join(format!("constraint_{idx}_power_limit_uw")))?;
        if uw == 0 {
            None
        } else {
            Some(((uw + 500_000) / 1_000_000) as u32)
        }
    }

    pub fn get_cpu_pl_msr(&self) -> (Option<u32>, Option<u32>) {
        (
            Self::read_rapl_watts(&self.rapl_msr_pkg, 0),
            Self::read_rapl_watts(&self.rapl_msr_pkg, 1),
        )
    }

    pub fn get_cpu_pl_mmio(&self) -> (Option<u32>, Option<u32>) {
        (
            Self::read_rapl_watts(&self.rapl_mmio_pkg, 0),
            Self::read_rapl_watts(&self.rapl_mmio_pkg, 1),
        )
    }

    pub fn cpu_pl_max_w(&self) -> u32 {
        self.cpu_pl_max_w
    }

    fn write_rapl_dir(&self, dir: &Path, idx: u8, uw_str: &str) -> Result<(), String> {
        let enabled = dir.join("enabled");
        if enabled.exists() {
            let _ = write_sysfs_if_changed(&enabled, "1", self.dry_run);
        }
        let target = dir.join(format!("constraint_{idx}_power_limit_uw"));
        if target.exists() {
            write_sysfs_if_changed(&target, uw_str, self.dry_run)?;
            Ok(())
        } else {
            Err(format!("{} not found", target.display()))
        }
    }

    fn clamp_cpu_pl_watts(&self, idx: u8, watts: u32) -> u32 {
        let hi = self.cpu_pl_max_w.max(1);
        let floor = if idx == 0 {
            MIN_SAFE_CPU_PL1_W
        } else {
            MIN_SAFE_CPU_PL2_W
        };
        let lo = floor.min(hi);
        watts.clamp(lo, hi)
    }

    pub fn set_cpu_pl_msr_watts(&self, idx: u8, watts: u32) -> Result<(), String> {
        let Some(dir) = self.rapl_msr_pkg.as_ref() else {
            return Err("no Intel RAPL MSR powercap interface found".into());
        };
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let uw_str = ((clamped as u64) * 1_000_000).to_string();
        self.write_rapl_dir(dir, idx, &uw_str)
    }

    pub fn set_cpu_pl_mmio_watts(&self, idx: u8, watts: u32) -> Result<(), String> {
        let Some(dir) = self.rapl_mmio_pkg.as_ref() else {
            return Err("no Intel RAPL MMIO powercap interface found".into());
        };
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let uw_str = ((clamped as u64) * 1_000_000).to_string();
        self.write_rapl_dir(dir, idx, &uw_str)
    }

    pub fn set_cpu_pl_watts(&self, idx: u8, watts: u32) -> Result<(), String> {
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let uw_str = ((clamped as u64) * 1_000_000).to_string();
        let mut wrote_any = false;
        let mut first_err: Option<String> = None;

        for dir in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg]
            .into_iter()
            .flatten()
        {
            match self.write_rapl_dir(dir, idx, &uw_str) {
                Ok(()) => wrote_any = true,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if wrote_any {
            Ok(())
        } else {
            Err(first_err.unwrap_or_else(|| "no Intel RAPL powercap interface found".into()))
        }
    }

    pub fn get_governor(&self) -> Option<String> {
        read_trimmed(&self.roots.cpu_base.join("cpu0/cpufreq/scaling_governor"))
    }

    pub fn governor_choices(&self) -> Vec<String> {
        self.cached_gov_choices.clone()
    }

    pub fn set_governor(&self, gov: &str) -> Result<(), String> {
        let choices = self.governor_choices();
        if !choices.iter().any(|c| c == gov) {
            return Err(format!("invalid governor '{gov}'"));
        }
        if self.cached_gov_paths.is_empty() {
            return Err("no cpufreq scaling_governor files found".into());
        }
        for p in &self.cached_gov_paths {
            write_sysfs_if_changed(p, gov, self.dry_run)?;
        }
        Ok(())
    }

    pub fn get_epp(&self) -> Option<String> {
        read_trimmed(
            &self
                .roots
                .cpu_base
                .join("cpu0/cpufreq/energy_performance_preference"),
        )
    }

    pub fn epp_choices(&self) -> Vec<String> {
        self.cached_epp_choices.clone()
    }

    pub fn set_epp(&self, epp: &str) -> Result<(), String> {
        let choices = self.epp_choices();
        if !choices.iter().any(|c| c == epp) {
            return Err(format!("invalid EPP '{epp}'"));
        }
        if self.cached_epp_paths.is_empty() {
            return Err("no cpufreq energy_performance_preference files found".into());
        }
        if epp != "performance" && self.get_governor().as_deref() == Some("performance") {
            return Err(
                "EPP cannot be changed away from 'performance' while CPU governor is 'performance' (switch governor to 'powersave' first)"
                    .into(),
            );
        }
        for p in &self.cached_epp_paths {
            write_sysfs_if_changed(p, epp, self.dry_run)?;
        }
        Ok(())
    }

    pub fn get_turbo_enabled(&self) -> Option<bool> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/no_turbo")).map(|v| v == 0)
    }

    pub fn set_turbo_enabled(&self, enabled: bool) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/no_turbo");
        if !p.exists() {
            return Err("intel_pstate/no_turbo not available".into());
        }
        write_sysfs_if_changed(&p, if enabled { "0" } else { "1" }, self.dry_run)?;
        Ok(())
    }

    pub fn get_cpu_pl1_window_us(&self) -> Option<u64> {
        let p = self.rapl_msr_pkg.as_ref()?;
        read_u64(&p.join("constraint_0_time_window_us"))
    }

    pub fn set_cpu_pl1_window_us(&self, us: u64) -> Result<(), String> {
        let clamped_u64 = us.clamp(MIN_SAFE_PL1_WINDOW_US, 60_000_000);
        let clamped = clamped_u64.to_string();
        let tol = (clamped_u64 / 20).max(10_000);
        let mut wrote = false;
        for dir in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg]
            .into_iter()
            .flatten()
        {
            let p = dir.join("constraint_0_time_window_us");
            if p.exists() {
                // Skip hardware write when RAPL's quantized read-back is already within 5%
                // (e.g., Intel RAPL rounds 2_000_000 µs to 1_998_848 µs).
                if let Some(cur) = read_u64(&p)
                    && cur.abs_diff(clamped_u64) <= tol
                {
                    wrote = true;
                    continue;
                }
                if write_sysfs_if_changed(&p, &clamped, self.dry_run).is_ok() {
                    wrote = true;
                }
            }
        }
        if wrote {
            Ok(())
        } else {
            Err("constraint_0_time_window_us not available".into())
        }
    }

    pub fn get_max_perf_pct(&self) -> Option<u8> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/max_perf_pct"))
            .map(|v| v.clamp(1, 100) as u8)
    }

    /// Set `intel_pstate/max_perf_pct` (floor `MIN_SAFE_MAX_PERF_PCT`) and return the
    /// actual read-back percentage. Clamps target up to OS `min_perf_pct` (e.g., tuned
    /// `throughput-performance` sets `min_perf_pct=100`, where writing 100 is skipped as no-op,
    /// while `min_perf_pct=50` still clamps 100% down to 50%).
    pub fn set_max_perf_pct(&self, pct: u8) -> Result<u8, String> {
        let p = self.roots.cpu_base.join("intel_pstate/max_perf_pct");
        if !p.exists() {
            return Err("intel_pstate/max_perf_pct not available".into());
        }
        let mut target = pct.clamp(MIN_SAFE_MAX_PERF_PCT, 100);
        if let Some(min_p) = self.get_min_perf_pct()
            && min_p > target
        {
            target = min_p;
        }
        write_sysfs_if_changed(&p, &target.to_string(), self.dry_run)?;
        Ok(self.get_max_perf_pct().unwrap_or(target))
    }

    pub fn get_min_perf_pct(&self) -> Option<u8> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/min_perf_pct"))
            .map(|v| v.clamp(1, 100) as u8)
    }

    pub fn get_hwp_dynamic_boost(&self) -> Option<bool> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost")).map(|v| v != 0)
    }

    pub fn set_hwp_dynamic_boost(&self, enabled: bool) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost");
        if !p.exists() {
            return Err("intel_pstate/hwp_dynamic_boost not available".into());
        }
        write_sysfs_if_changed(&p, if enabled { "1" } else { "0" }, self.dry_run)?;
        Ok(())
    }

    pub fn get_tcc_offset_c(&self) -> Option<u8> {
        let pt = self.proc_thermal_dir.as_ref()?;
        read_u64(&pt.join("tcc_offset_degree_celsius")).map(|v| v.min(30) as u8)
    }

    pub fn probe_tcc_writable(&mut self) -> bool {
        if let Some(w) = self.tcc_writable {
            return w;
        }
        let Some(pt) = &self.proc_thermal_dir else {
            self.tcc_writable = Some(false);
            return false;
        };
        let p = pt.join("tcc_offset_degree_celsius");
        let Some(cur) = read_u64(&p) else {
            self.tcc_writable = Some(false);
            return false;
        };
        if self.dry_run {
            self.tcc_writable = Some(true);
            return true;
        }
        let writable = fs::write(&p, cur.to_string()).is_ok();
        self.tcc_writable = Some(writable);
        writable
    }

    pub fn set_tcc_offset_c(&mut self, offset: u8) -> Result<(), String> {
        let pt = self
            .proc_thermal_dir
            .as_ref()
            .ok_or_else(|| "proc_thermal TCC interface not found".to_string())?;
        let p = pt.join("tcc_offset_degree_celsius");
        if !p.exists() {
            return Err("tcc_offset_degree_celsius not available".into());
        }
        if !self.probe_tcc_writable() {
            return Err("TCC offset is locked by BIOS firmware".into());
        }
        let clamped = offset.min(15);
        match write_sysfs_if_changed(&p, &clamped.to_string(), self.dry_run) {
            Ok(_) => Ok(()),
            Err(e) => {
                self.tcc_writable = Some(false);
                Err(e)
            }
        }
    }

    pub fn ac_online(&mut self) -> Option<bool> {
        let now = Instant::now();
        if let Some((ts, val)) = self.cached_ac_online
            && now.duration_since(ts) < SLOW_TIER_TTL
        {
            return val;
        }
        let mut found = false;
        let mut online = false;
        for p in &self.cached_ac_online_paths {
            if let Some(v) = read_u64(p) {
                found = true;
                if v != 0 {
                    online = true;
                }
            }
        }
        let res = found.then_some(online);
        self.cached_ac_online = Some((now, res));
        res
    }

    fn is_gpu_pci_suspended(&self) -> bool {
        let Some(ref p) = self.gpu_pci_runtime_status_path else {
            return false;
        };
        read_trimmed(p).as_deref() == Some("suspended")
    }

    pub fn read_gpu_live(&self) -> Option<NvmlSnapshot> {
        if self.is_gpu_pci_suspended() {
            return None;
        }
        self.nvml.as_ref().map(|c| c.snapshot())
    }

    /// Medium-tier (1000ms TTL) cached NVML read, invalidated immediately on GPU writes.
    /// Returns `None` without waking the dGPU if PCI runtime PM reports `suspended`,
    /// and lazily opens NVML once the dGPU wakes up.
    pub fn read_gpu(&mut self) -> Option<NvmlSnapshot> {
        if self.is_gpu_pci_suspended() {
            return None;
        }
        self.ensure_nvml_open();
        let now = Instant::now();
        if let Some((ts, ref snap)) = self.cached_gpu
            && now.duration_since(ts) < GPU_CACHE_TTL
        {
            return snap.clone();
        }
        let snap = self.read_gpu_live();
        self.cached_gpu = Some((now, snap.clone()));
        snap
    }

    /// Read-only capability probe: NEVER writes to NVML at startup (avoids pinning
    /// NVIDIA Dynamic Boost or waking a sleeping dGPU). Actual writeability is verified
    /// lazily via read-back on the first explicit limit change.
    pub fn probe_gpu_writable(&mut self) -> bool {
        if let Some(w) = self.gpu_writable {
            return w;
        }
        if !self.roots.enable_nvml {
            self.gpu_writable = Some(false);
            return false;
        }
        if self.is_gpu_pci_suspended() {
            return false;
        }
        self.ensure_nvml_open();
        let Some(client) = &self.nvml else {
            // Do NOT cache `Some(false)` just because NVML hasn't opened yet!
            return false;
        };
        let snap = client.snapshot();
        let plausible = snap.limit_w.is_some()
            && snap.min_w.zip(snap.max_w).is_some_and(|(lo, hi)| hi > lo);
        if !plausible {
            self.gpu_writable = Some(false);
        }
        plausible
    }

    /// Apply GPU power limit with cooldown, failure backoff, and read-back verification.
    /// If hardware ignores or rejects the write (common under NVIDIA Dynamic Boost), caches
    /// `gpu_writable = Some(false)` so the control loop NEVER retries in a tight storm.
    pub fn set_gpu_power_limit_w(&mut self, watts: u32) -> Result<u32, String> {
        self.set_gpu_power_limit_w_inner(watts, true)
    }

    /// Restore GPU power limit during guard release / shutdown: bypasses the 5s write cooldown
    /// so quick guard release NEVER leaves the GPU stranded at 80W, while still honoring
    /// firmware lock (`gpu_writable == Some(false)`) and failure backoff.
    pub fn restore_gpu_power_limit_w(&mut self, watts: u32) -> Result<u32, String> {
        self.set_gpu_power_limit_w_inner(watts, false)
    }

    fn set_gpu_power_limit_w_inner(&mut self, watts: u32, enforce_cooldown: bool) -> Result<u32, String> {
        if self.gpu_writable == Some(false) {
            return Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into());
        }
        let now = Instant::now();
        if self.gpu_backoff_until.is_some_and(|until| now < until) {
            return Err("GPU power limit write in failure backoff".into());
        }
        if enforce_cooldown
            && self
                .last_gpu_write_at
                .is_some_and(|t| now.duration_since(t) < GPU_WRITE_COOLDOWN)
        {
            return Err("GPU power limit write rate-limited".into());
        }
        self.ensure_nvml_open();
        let Some(client) = &self.nvml else {
            return Err("NVIDIA NVML unavailable".into());
        };
        let snap = client.snapshot();
        let hi = snap.max_w.unwrap_or(175).max(15);
        let hw_min = snap.min_w.unwrap_or(15).min(hi);
        let lo = hw_min.max(MIN_SAFE_GPU_LIMIT_W.min(hi));
        let target = watts.clamp(lo, hi);
        if snap.limit_w.is_some_and(|cur| cur.abs_diff(target) <= 2) {
            return Ok(target);
        }
        if self.dry_run {
            return Ok(target);
        }
        self.last_gpu_write_at = Some(now);
        match client.set_power_limit_w(target) {
            PowerSetOutcome::Ok => {
                self.cached_gpu = None;
                let after = client.snapshot().limit_w;
                if let Some(actual) = after
                    && actual.abs_diff(target) > 8
                {
                    self.gpu_writable = Some(false);
                    self.gpu_backoff_until = Some(now + GPU_FAIL_BACKOFF);
                    return Err(format!(
                        "GPU power limit write ({target}W) had no effect (remained {actual}W; managed by firmware/Dynamic Boost)"
                    ));
                }
                self.gpu_writable = Some(true);
                self.gpu_backoff_until = None;
                Ok(after.unwrap_or(target))
            }
            PowerSetOutcome::NotSupported => {
                self.gpu_writable = Some(false);
                self.gpu_backoff_until = Some(now + GPU_FAIL_BACKOFF);
                Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into())
            }
            PowerSetOutcome::NoPermission => {
                self.gpu_backoff_until = Some(now + GPU_FAIL_BACKOFF);
                Err(
                    "insufficient permission to set GPU power limit (requires root daemon)".into(),
                )
            }
            PowerSetOutcome::Failed(code) => {
                self.gpu_backoff_until = Some(now + GPU_FAIL_BACKOFF);
                Err(format!("NVML set power limit failed (code {code})"))
            }
        }
    }

    pub fn cpu_temp_and_crit_live(&mut self) -> (Option<f32>, Option<f32>) {
        if self.cpu_temp_path.is_none()
            && self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL
        {
            self.refresh_devices();
        }
        let Some(path) = self.cpu_temp_path.clone() else {
            return (None, None);
        };
        if let Some(mc) = read_fd_i64(&mut self.fd_cpu_temp, &path) {
            return (
                Some(((mc as f32) / 100.0).round() / 10.0),
                self.cached_cpu_crit_c,
            );
        }
        if self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL {
            self.refresh_devices();
        }
        (None, None)
    }

    pub fn cpu_temp_and_crit(&mut self) -> (Option<f32>, Option<f32>) {
        if let Some(v) = self.tick_cpu_temp {
            return v;
        }
        let v = self.cpu_temp_and_crit_live();
        self.tick_cpu_temp = Some(v);
        v
    }

    pub fn read_slow_temps_live(&self) -> Vec<TempReading> {
        let mut out = Vec::with_capacity(self.cached_slow_temp_meta.len());
        for m in &self.cached_slow_temp_meta {
            if let Some(mc) = read_i64(&m.input_path) {
                out.push(TempReading {
                    label: m.label.clone(),
                    temp_c: ((mc as f32) / 100.0).round() / 10.0,
                    source: m.source.clone(),
                    crit_c: None,
                });
            }
        }
        out
    }

    pub fn read_temps(&mut self, gpu_snap: Option<&NvmlSnapshot>) -> Vec<TempReading> {
        let mut temps = Vec::with_capacity(2 + self.cached_slow_temp_meta.len());
        let (cpu_t, cpu_crit) = self.cpu_temp_and_crit();
        if let Some(t) = cpu_t {
            temps.push(TempReading {
                label: "CPU Package".into(),
                temp_c: t,
                source: if self.coretemp.is_some() {
                    "coretemp".into()
                } else {
                    "alienware_wmi".into()
                },
                crit_c: cpu_crit,
            });
        }
        if let Some(g) = gpu_snap
            && let Some(t) = g.temp_c
        {
            temps.push(TempReading {
                label: "GPU (NVIDIA)".into(),
                temp_c: t,
                source: "nvml".into(),
                crit_c: Some(96.0),
            });
        }

        let now = Instant::now();
        let slow_fresh = self
            .cached_slow_temps
            .as_ref()
            .is_some_and(|(ts, _)| now.duration_since(*ts) < SLOW_TIER_TTL);
        if !slow_fresh {
            let slow = self.read_slow_temps_live();
            self.cached_slow_temps = Some((now, slow));
        }
        if let Some((_, ref slow)) = self.cached_slow_temps {
            temps.extend(slow.iter().cloned());
        }
        temps
    }

    pub fn detect_conflicts(&mut self) -> Vec<String> {
        let now = Instant::now();
        if let Some((ts, ref list)) = self.cached_conflicts
            && now.duration_since(ts) < SLOW_TIER_TTL
        {
            return list.clone();
        }
        let mut out = Vec::new();
        if self.roots.awcc_socket.exists() {
            out.push(
                "awccd.service is active (/run/awcc/awccd.sock) and may overwrite fan/power settings. Disable with: sudo systemctl disable --now awccd.service"
                    .to_string(),
            );
        }
        if self.roots.legacy_fan_socket.exists() {
            out.push(
                "Legacy ai-fan-controld.service is active. Disable with: sudo systemctl disable --now ai-fan-controld.service"
                    .to_string(),
            );
        }
        self.cached_conflicts = Some((now, out.clone()));
        out
    }

    pub fn capture_defaults(&self) -> HardwareDefaults {
        let (msr1, msr2) = self.get_cpu_pl_msr();
        let (mmio1, mmio2) = self.get_cpu_pl_mmio();
        let gpu = self.read_gpu_live();
        HardwareDefaults {
            profile: self.get_profile_live(),
            cpu_pl1_w: msr1,
            cpu_pl2_w: msr2,
            cpu_mmio_pl1_w: mmio1,
            cpu_mmio_pl2_w: mmio2,
            cpu_governor: self.get_governor(),
            cpu_epp: self.get_epp(),
            turbo_enabled: self.get_turbo_enabled(),
            hwp_dynamic_boost: self.get_hwp_dynamic_boost(),
            max_perf_pct: self.get_max_perf_pct(),
            min_perf_pct: self.get_min_perf_pct(),
            cpu_pl1_window_us: self.get_cpu_pl1_window_us(),
            tcc_offset_c: self.get_tcc_offset_c(),
            gpu_default_w: gpu.and_then(|g| g.default_w),
        }
    }

    /// Persist boot-captured hardware + VM defaults keyed by Linux kernel `boot_id` so
    /// restarting `ai-controld` mid-boot (e.g., while Thermal Guard or Optimize Speed is active)
    /// NEVER captures clamped/tuned values as stock defaults.
    /// Returns `(hardware_defaults, speed_defaults, is_fresh_boot, boot_id)`.
    pub fn load_or_capture_boot_defaults(&self) -> (HardwareDefaults, SpeedDefaults, bool, String) {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(bundle) = serde_json::from_str::<BootDefaultsBundle>(&raw)
            && bundle.boot_id == boot_id
        {
            return (bundle.hardware, bundle.speed, false, boot_id);
        }

        let hardware = self.capture_defaults();
        let speed = capture_speed_defaults(&self.roots.proc_roots);
        let bundle = BootDefaultsBundle {
            boot_id: boot_id.clone(),
            hardware: hardware.clone(),
            speed: speed.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&bundle) {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
            if let Ok(mut f) = File::create(&tmp)
                && f.write_all(json.as_bytes()).is_ok()
                && f.sync_all().is_ok()
            {
                let _ = fs::rename(&tmp, path);
            }
        }
        (hardware, speed, true, boot_id)
    }

    /// Backfill `gpu_default_w` in `/run/ai-control/boot-defaults.json` on the first wake of
    /// a dGPU that was RTD3-suspended at daemon startup.
    pub fn update_boot_default_gpu_w(&self, default_w: u32) {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };
        let Ok(mut bundle) = serde_json::from_str::<BootDefaultsBundle>(&raw) else {
            return;
        };
        if bundle.boot_id != boot_id || bundle.hardware.gpu_default_w.is_some() {
            return;
        }
        bundle.hardware.gpu_default_w = Some(default_w);
        if let Ok(json) = serde_json::to_string_pretty(&bundle) {
            let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
            if let Ok(mut f) = File::create(&tmp)
                && f.write_all(json.as_bytes()).is_ok()
                && f.sync_all().is_ok()
            {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    /// Read existing boot-captured defaults for the current `boot_id` WITHOUT creating or
    /// overwriting the file (used in safe mode and `--restore-defaults` shutdown recovery).
    pub fn load_existing_boot_defaults(&self) -> Option<(HardwareDefaults, SpeedDefaults)> {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let raw = fs::read_to_string(&self.roots.boot_defaults_path).ok()?;
        let bundle = serde_json::from_str::<BootDefaultsBundle>(&raw).ok()?;
        (bundle.boot_id == boot_id).then_some((bundle.hardware, bundle.speed))
    }

    /// Restore CPU RAPL (MSR + MMIO independently), P-State max, turbo, governor, EPP,
    /// GPU power limit (if writable), platform profile, and EC auto fans from captured boot defaults.
    pub fn restore_hardware_defaults(&mut self, defaults: &HardwareDefaults) {
        // Ensure `cpu_pl_max_w` is at least as high as boot-captured defaults so a crash restore
        // without `proc_thermal` limits is never truncated to a clamped current reading.
        for w in [
            defaults.cpu_pl1_w,
            defaults.cpu_pl2_w,
            defaults.cpu_mmio_pl1_w,
            defaults.cpu_mmio_pl2_w,
        ]
        .into_iter()
        .flatten()
        {
            if w > self.cpu_pl_max_w {
                self.cpu_pl_max_w = w;
            }
        }
        if let Some(w) = defaults.cpu_pl1_w {
            let _ = self.set_cpu_pl_msr_watts(0, w);
        }
        if let Some(w) = defaults.cpu_pl2_w {
            let _ = self.set_cpu_pl_msr_watts(1, w);
        }
        if let Some(w) = defaults.cpu_mmio_pl1_w {
            let _ = self.set_cpu_pl_mmio_watts(0, w);
        }
        if let Some(w) = defaults.cpu_mmio_pl2_w {
            let _ = self.set_cpu_pl_mmio_watts(1, w);
        }
        if let Some(win) = defaults.cpu_pl1_window_us {
            let _ = self.set_cpu_pl1_window_us(win);
        }
        let max_p = defaults.max_perf_pct.unwrap_or(100).max(MIN_SAFE_MAX_PERF_PCT);
        let _ = self.set_max_perf_pct(max_p);
        if let Some(ref gov) = defaults.cpu_governor {
            let _ = self.set_governor(gov);
        }
        if let Some(t) = defaults.turbo_enabled {
            let _ = self.set_turbo_enabled(t);
        }
        if let Some(hwp) = defaults.hwp_dynamic_boost {
            let _ = self.set_hwp_dynamic_boost(hwp);
        }
        if let Some(ref epp) = defaults.cpu_epp {
            let _ = self.set_epp(epp);
        }
        if self.gpu_writable == Some(true)
            && let Some(gw) = defaults.gpu_default_w
        {
            let _ = self.restore_gpu_power_limit_w(gw);
        }
        if let Some(ref prof) = defaults.profile {
            let _ = self.set_profile(prof);
        }
        let fan_indices: Vec<u8> = self.fan_meta.iter().map(|f| f.index).collect();
        for idx in fan_indices {
            let _ = self.set_fan_boost(idx, 0);
        }
    }

    /// Standalone recovery entry point used by `ai-controld --restore-defaults` (`ExecStopPost`).
    pub fn restore_boot_defaults_from_disk(
        mut roots: SysfsRoots,
        dry_run: bool,
    ) -> Result<bool, String> {
        let mut hw = Self::new(
            {
                roots.enable_nvml = false;
                roots.clone()
            },
            dry_run,
        );
        let Some((defaults, _)) = hw.load_existing_boot_defaults() else {
            return Ok(false);
        };
        // Always restore CPU RAPL, P-State, turbo, governor, EPP, profile & fans FIRST so an
        // NVML hang can NEVER block CPU/fan crash recovery before TimeoutStopSec!
        hw.restore_hardware_defaults(&defaults);
        // Then restore GPU limit only if boot defaults recorded one AND the GPU is awake.
        if let Some(gw) = defaults.gpu_default_w
            && !hw.is_gpu_pci_suspended()
        {
            hw.roots.enable_nvml = true;
            hw.nvml = NvmlClient::open();
            if hw.probe_gpu_writable() {
                let _ = hw.restore_gpu_power_limit_w(gw);
            }
        }
        Ok(true)
    }

    pub fn power_telemetry(
        &mut self,
        gpu_snap: Option<&NvmlSnapshot>,
        check_gpu_write: bool,
    ) -> PowerTelemetry {
        let (msr1, msr2) = self.get_cpu_pl_msr();
        let (mmio1, mmio2) = self.get_cpu_pl_mmio();
        let cpu_watts_live = self.sample_cpu_watts();
        let profile = self.get_profile();
        let profile_choices = self.get_profile_choices();
        let cpu_governor = self.get_governor();
        let cpu_governor_choices = self.governor_choices();
        let cpu_epp = self.get_epp();
        let cpu_epp_choices = self.epp_choices();
        let turbo_enabled = self.get_turbo_enabled();
        let hwp_dynamic_boost = self.get_hwp_dynamic_boost();
        let tcc_offset_c = self.get_tcc_offset_c();
        let tcc_ceiling_c = tcc_offset_c.map(|o| 100u8.saturating_sub(o));
        let tcc_writable = self.tcc_writable.unwrap_or(false);
        let gpu_limit_writable = if check_gpu_write {
            self.probe_gpu_writable()
        } else {
            match self.gpu_writable {
                Some(w) => w,
                None => gpu_snap.is_some_and(|g| {
                    g.limit_w.is_some()
                        && g.min_w.zip(g.max_w).is_some_and(|(lo, hi)| hi > lo)
                }),
            }
        };

        let effective_pl1 = match (msr1, mmio1) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let tcc_ok = !tcc_writable || tcc_offset_c.unwrap_or(0) == 0;
        let uncapped = profile.as_deref() == Some("performance")
            && effective_pl1.is_some_and(|w| w >= self.cpu_pl_max_w.saturating_sub(5))
            && cpu_governor.as_deref() == Some("performance")
            && cpu_epp.as_deref() == Some("performance")
            && turbo_enabled.unwrap_or(true)
            && tcc_ok;

        PowerTelemetry {
            ac_online: self.ac_online(),
            profile,
            profile_choices,
            cpu_watts_live,
            cpu_pl1_w: msr1,
            cpu_pl2_w: msr2,
            cpu_mmio_pl1_w: mmio1,
            cpu_mmio_pl2_w: mmio2,
            cpu_pl_max_w: self.cpu_pl_max_w,
            cpu_governor,
            cpu_governor_choices,
            cpu_epp,
            cpu_epp_choices,
            turbo_enabled,
            hwp_dynamic_boost,
            tcc_offset_c,
            tcc_ceiling_c,
            tcc_writable,
            gpu_name: gpu_snap.and_then(|g| g.name.clone()),
            gpu_temp_c: gpu_snap.and_then(|g| g.temp_c),
            gpu_watts_live: gpu_snap.and_then(|g| g.watts_live),
            gpu_util_pct: gpu_snap.and_then(|g| g.util_pct),
            gpu_clock_mhz: gpu_snap.and_then(|g| g.clock_mhz),
            gpu_limit_w: gpu_snap.and_then(|g| g.limit_w),
            gpu_default_w: gpu_snap.and_then(|g| g.default_w),
            gpu_min_w: gpu_snap.and_then(|g| g.min_w),
            gpu_max_w: gpu_snap.and_then(|g| g.max_w),
            gpu_limit_writable,
            uncapped,
            max_temp_c: None,
            thermal_guard_active: false,
            thermal_guard_note: None,
            gmode_ready: self.gmode_ready(),
            gmode_active: false,
        }
    }
}
