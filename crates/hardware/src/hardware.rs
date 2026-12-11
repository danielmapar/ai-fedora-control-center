//! Direct sysfs + NVML + HID hardware abstraction for Alienware / Linux workstations.

use crate::lights::HidRoots;
use crate::nvml::{NvmlClient, NvmlSnapshot, PowerSetOutcome};
use crate::protocol::{PowerTelemetry, TempReading, raw_to_pct};
use crate::sys_opt::ProcRoots;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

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
    pub min_rpm: u32,
    pub hw_max_rpm: u32,
    pub boost_raw: u8,
    pub boost_pct: u8,
}

#[derive(Debug, Clone, Default)]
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

#[derive(Debug, Clone)]
struct FanMeta {
    index: u8,
    label: String,
    role: String,
    min_rpm: u32,
    hw_max_rpm: u32,
    input_path: PathBuf,
    boost_path: PathBuf,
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
    nvml: Option<NvmlClient>,
    gpu_writable: Option<bool>,
    last_energy_uj: Option<(u64, Instant)>,
    last_cpu_watts: Option<f32>,
    model_name: String,
    dry_run: bool,
}

#[inline]
fn read_small_buf(path: &Path, buf: &mut [u8; 256]) -> Option<usize> {
    let mut f = File::open(path).ok()?;
    let n = f.read(buf).ok()?;
    Some(n)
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
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse::<u64>().ok()
}

fn read_i64(path: &Path) -> Option<i64> {
    let mut buf = [0u8; 256];
    let n = read_small_buf(path, &mut buf)?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse::<i64>().ok()
}

fn write_sysfs(path: &Path, value: &str, dry_run: bool) -> Result<(), String> {
    if dry_run {
        return Ok(());
    }
    fs::write(path, value).map_err(|e| format!("write {} failed: {e}", path.display()))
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
            cpu_pl_max_w: 195,
            cached_profile_choices: Vec::new(),
            cached_gov_choices: Vec::new(),
            cached_epp_choices: Vec::new(),
            nvml: None,
            gpu_writable: None,
            last_energy_uj: None,
            last_cpu_watts: None,
            model_name: String::new(),
            dry_run,
        };
        hw.refresh_devices();
        hw
    }

    pub fn proc_roots(&self) -> &ProcRoots {
        &self.roots.proc_roots
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn refresh_devices(&mut self) {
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
        self.cpu_pl_max_w = self.detect_cpu_pl_max_w();
        self.model_name = read_trimmed(&self.roots.dmi_id.join("product_name"))
            .unwrap_or_else(|| "Linux Workstation".to_string());

        // Cache static fan metadata once (avoids 12 redundant ACPI WMI/EC traps per tick!).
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
                self.fan_meta.push(FanMeta {
                    index: i,
                    label: format!("{base_label} {i}"),
                    role,
                    min_rpm,
                    hw_max_rpm,
                    input_path: aw.attr(&input_attr),
                    boost_path: aw.attr(&format!("fan{i}_boost")),
                });
            }
        }

        // Cache static kernel capability lists once.
        self.cached_profile_choices = read_trimmed(&self.roots.platform_profile_choices)
            .map(|s| s.split_whitespace().map(str::to_string).collect())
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

        if self.roots.enable_nvml && self.nvml.is_none() {
            self.nvml = NvmlClient::open();
        }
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
                || dir.join("power_limits").join("power_limit_0_max_uw").exists()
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
        for rapl in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg].into_iter().flatten() {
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

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    pub fn fan_control_available(&self) -> bool {
        self.aw.as_ref().is_some_and(|aw| aw.has("fan1_boost"))
    }

    pub fn fan_indices(&self) -> Vec<u8> {
        let Some(aw) = &self.aw else {
            return Vec::new();
        };
        (1u8..=6)
            .filter(|i| aw.has(&format!("fan{i}_input")) && aw.has(&format!("fan{i}_boost")))
            .collect()
    }

    pub fn read_fans(&self) -> Vec<RawFanReading> {
        let mut out = Vec::with_capacity(self.fan_meta.len());
        for m in &self.fan_meta {
            let rpm = read_u64(&m.input_path).unwrap_or(0) as u32;
            let boost_raw = read_u64(&m.boost_path).unwrap_or(0).min(255) as u8;
            out.push(RawFanReading {
                index: m.index,
                label: m.label.clone(),
                role: m.role.clone(),
                rpm,
                min_rpm: m.min_rpm,
                hw_max_rpm: m.hw_max_rpm,
                boost_raw,
                boost_pct: raw_to_pct(boost_raw),
            });
        }
        out
    }

    pub fn set_fan_boost(&self, index: u8, raw: u8) -> Result<(), String> {
        let aw = self
            .aw
            .as_ref()
            .ok_or_else(|| "alienware_wmi hwmon device not found".to_string())?;
        let attr = format!("fan{index}_boost");
        if !aw.has(&attr) {
            return Err(format!("fan {index} does not expose {attr}"));
        }
        write_sysfs(&aw.attr(&attr), &raw.to_string(), self.dry_run)
    }

    pub fn get_profile(&self) -> Option<String> {
        read_trimmed(&self.roots.platform_profile)
    }

    pub fn get_profile_choices(&self) -> Vec<String> {
        self.cached_profile_choices.clone()
    }

    pub fn gmode_ready(&self) -> bool {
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

    pub fn set_profile(&self, profile: &str) -> Result<(), String> {
        let choices = self.get_profile_choices();
        if !choices.iter().any(|c| c == profile) {
            return Err(format!("unknown platform profile '{profile}'"));
        }
        if self.get_profile().as_deref() == Some(profile) {
            return Ok(());
        }
        write_sysfs(&self.roots.platform_profile, profile, self.dry_run)?;
        if !self.dry_run {
            let actual = self.get_profile();
            if actual.as_deref() != Some(profile) {
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
        }
        Ok(())
    }

    /// Force-retrigger a platform profile transition so WMAX G-Mode (`0xAB`) actually fires
    /// even when sysfs already reported `performance` before `force_gmode=1` was armed.
    pub fn set_profile_force(&self, profile: &str) -> Result<(), String> {
        let choices = self.get_profile_choices();
        if !choices.iter().any(|c| c == profile) {
            return Err(format!("unknown platform profile '{profile}'"));
        }
        if self.get_profile().as_deref() == Some(profile) {
            let bounce = ["balanced-performance", "balanced"]
                .into_iter()
                .find(|c| *c != profile && choices.iter().any(|ch| ch == c));
            if let Some(alt) = bounce {
                let _ = write_sysfs(&self.roots.platform_profile, alt, self.dry_run);
            }
        }
        write_sysfs(&self.roots.platform_profile, profile, self.dry_run)?;
        if !self.dry_run {
            let actual = self.get_profile();
            if actual.as_deref() != Some(profile) {
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
        }
        Ok(())
    }

    pub fn sample_cpu_watts(&mut self) -> Option<f32> {
        let rapl = self.rapl_msr_pkg.as_ref()?;
        let cur_uj = read_u64(&rapl.join("energy_uj"))?;
        let now = Instant::now();
        let max_range = read_u64(&rapl.join("max_energy_range_uj")).unwrap_or(u64::MAX);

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

    pub fn set_cpu_pl_watts(&self, idx: u8, watts: u32) -> Result<(), String> {
        let clamped = watts.clamp(6, self.cpu_pl_max_w);
        let uw = (clamped as u64) * 1_000_000;
        let uw_str = uw.to_string();
        let mut wrote_any = false;
        let mut first_err: Option<String> = None;

        for dir in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg].into_iter().flatten() {
            let enabled = dir.join("enabled");
            if enabled.exists() {
                let _ = write_sysfs(&enabled, "1", self.dry_run);
            }
            let target = dir.join(format!("constraint_{idx}_power_limit_uw"));
            if target.exists() {
                match write_sysfs(&target, &uw_str, self.dry_run) {
                    Ok(()) => wrote_any = true,
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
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

    fn cpu_cpufreq_paths(&self, attr: &str) -> Vec<PathBuf> {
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
        let paths = self.cpu_cpufreq_paths("scaling_governor");
        if paths.is_empty() {
            return Err("no cpufreq scaling_governor files found".into());
        }
        for p in paths {
            write_sysfs(&p, gov, self.dry_run)?;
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
        let paths = self.cpu_cpufreq_paths("energy_performance_preference");
        if paths.is_empty() {
            return Err("no cpufreq energy_performance_preference files found".into());
        }
        for p in paths {
            write_sysfs(&p, epp, self.dry_run)?;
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
        write_sysfs(&p, if enabled { "0" } else { "1" }, self.dry_run)
    }

    pub fn get_cpu_pl1_window_us(&self) -> Option<u64> {
        let p = self.rapl_msr_pkg.as_ref()?;
        read_u64(&p.join("constraint_0_time_window_us"))
    }

    pub fn set_cpu_pl1_window_us(&self, us: u64) -> Result<(), String> {
        let clamped = us.clamp(100_000, 60_000_000).to_string();
        let mut wrote = false;
        for dir in [&self.rapl_msr_pkg, &self.rapl_mmio_pkg].into_iter().flatten() {
            let p = dir.join("constraint_0_time_window_us");
            if p.exists() && write_sysfs(&p, &clamped, self.dry_run).is_ok() {
                wrote = true;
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

    pub fn set_max_perf_pct(&self, pct: u8) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/max_perf_pct");
        if !p.exists() {
            return Err("intel_pstate/max_perf_pct not available".into());
        }
        write_sysfs(&p, &pct.clamp(10, 100).to_string(), self.dry_run)
    }

    pub fn get_min_perf_pct(&self) -> Option<u8> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/min_perf_pct"))
            .map(|v| v.clamp(1, 100) as u8)
    }

    pub fn set_min_perf_pct(&self, pct: u8) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/min_perf_pct");
        if !p.exists() {
            return Err("intel_pstate/min_perf_pct not available".into());
        }
        write_sysfs(&p, &pct.clamp(8, 100).to_string(), self.dry_run)
    }

    pub fn get_hwp_dynamic_boost(&self) -> Option<bool> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost")).map(|v| v != 0)
    }

    pub fn set_hwp_dynamic_boost(&self, enabled: bool) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost");
        if !p.exists() {
            return Err("intel_pstate/hwp_dynamic_boost not available".into());
        }
        write_sysfs(&p, if enabled { "1" } else { "0" }, self.dry_run)
    }

    pub fn get_tcc_offset_c(&self) -> Option<u8> {
        let pt = self.proc_thermal_dir.as_ref()?;
        read_u64(&pt.join("tcc_offset_degree_celsius")).map(|v| v.min(30) as u8)
    }

    pub fn set_tcc_offset_c(&self, offset: u8) -> Result<(), String> {
        let pt = self
            .proc_thermal_dir
            .as_ref()
            .ok_or_else(|| "proc_thermal TCC interface not found".to_string())?;
        let p = pt.join("tcc_offset_degree_celsius");
        if !p.exists() {
            return Err("tcc_offset_degree_celsius not available".into());
        }
        let clamped = offset.min(15);
        write_sysfs(&p, &clamped.to_string(), self.dry_run)
    }

    pub fn ac_online(&self) -> Option<bool> {
        let mut found = false;
        let mut online = false;
        if let Ok(entries) = fs::read_dir(&self.roots.power_supply) {
            for e in entries.flatten() {
                let d = e.path();
                if read_trimmed(&d.join("type")).as_deref() == Some("Mains")
                    && let Some(v) = read_u64(&d.join("online"))
                {
                    found = true;
                    if v != 0 {
                        online = true;
                    }
                }
            }
        }
        found.then_some(online)
    }

    pub fn read_gpu(&self) -> Option<NvmlSnapshot> {
        self.nvml.as_ref().map(|c| c.snapshot())
    }

    pub fn probe_gpu_writable(&mut self) -> bool {
        if let Some(w) = self.gpu_writable {
            return w;
        }
        let Some(client) = &self.nvml else {
            self.gpu_writable = Some(false);
            return false;
        };
        let snap = client.snapshot();
        let Some(cur) = snap.limit_w else {
            self.gpu_writable = Some(false);
            return false;
        };
        if self.dry_run {
            self.gpu_writable = Some(true);
            return true;
        }
        let writable = matches!(client.set_power_limit_w(cur), PowerSetOutcome::Ok);
        self.gpu_writable = Some(writable);
        writable
    }

    pub fn set_gpu_power_limit_w(&mut self, watts: u32) -> Result<(), String> {
        let Some(client) = &self.nvml else {
            return Err("NVIDIA NVML unavailable".into());
        };
        let snap = client.snapshot();
        let min_w = snap.min_w.unwrap_or(15);
        let max_w = snap.max_w.unwrap_or(175);
        let target = watts.clamp(min_w, max_w);
        if self.dry_run {
            return Ok(());
        }
        match client.set_power_limit_w(target) {
            PowerSetOutcome::Ok => {
                self.gpu_writable = Some(true);
                Ok(())
            }
            PowerSetOutcome::NotSupported => {
                self.gpu_writable = Some(false);
                Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into())
            }
            PowerSetOutcome::NoPermission => {
                Err("insufficient permission to set GPU power limit (requires root daemon)".into())
            }
            PowerSetOutcome::Failed(code) => {
                Err(format!("NVML set power limit failed (code {code})"))
            }
        }
    }

    pub fn cpu_temp_and_crit(&self) -> (Option<f32>, Option<f32>) {
        if let Some(ct) = &self.coretemp
            && let Some(mc) = read_i64(&ct.attr("temp1_input"))
        {
            let crit = read_i64(&ct.attr("temp1_crit")).map(|c| (c as f32) / 1000.0);
            return (Some(((mc as f32) / 100.0).round() / 10.0), crit);
        }
        if let Some(aw) = &self.aw
            && let Some(mc) = read_i64(&aw.attr("temp1_input"))
        {
            return (Some(((mc as f32) / 100.0).round() / 10.0), Some(100.0));
        }
        (None, None)
    }

    pub fn read_temps(&self, gpu_snap: Option<&NvmlSnapshot>) -> Vec<TempReading> {
        let mut temps = Vec::new();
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
        if let Some(aw) = &self.aw {
            for idx in 1..=2 {
                if let (Some(lbl), Some(mc)) = (
                    read_trimmed(&aw.attr(&format!("temp{idx}_label"))),
                    read_i64(&aw.attr(&format!("temp{idx}_input"))),
                ) {
                    temps.push(TempReading {
                        label: format!("{lbl} (EC)"),
                        temp_c: ((mc as f32) / 100.0).round() / 10.0,
                        source: "alienware_wmi".into(),
                        crit_c: None,
                    });
                }
            }
        }
        if let Some(smm) = &self.dell_smm {
            for idx in [3u8, 4, 5, 6] {
                if let (Some(lbl), Some(mc)) = (
                    read_trimmed(&smm.attr(&format!("temp{idx}_label"))),
                    read_i64(&smm.attr(&format!("temp{idx}_input"))),
                ) {
                    temps.push(TempReading {
                        label: lbl,
                        temp_c: ((mc as f32) / 100.0).round() / 10.0,
                        source: "dell_smm".into(),
                        crit_c: None,
                    });
                }
            }
        }
        if let Some(ddv) = &self.dell_ddv {
            for idx in 1..=10 {
                if let (Some(lbl), Some(mc)) = (
                    read_trimmed(&ddv.attr(&format!("temp{idx}_label"))),
                    read_i64(&ddv.attr(&format!("temp{idx}_input"))),
                ) {
                    temps.push(TempReading {
                        label: lbl,
                        temp_c: ((mc as f32) / 100.0).round() / 10.0,
                        source: "dell_ddv".into(),
                        crit_c: None,
                    });
                }
            }
        }
        for (n, dev) in self.nvmes.iter().enumerate() {
            if let Some(mc) = read_i64(&dev.attr("temp1_input")) {
                let label = if self.nvmes.len() > 1 {
                    format!("NVMe {}", n + 1)
                } else {
                    "NVMe".into()
                };
                temps.push(TempReading {
                    label,
                    temp_c: ((mc as f32) / 100.0).round() / 10.0,
                    source: "nvme".into(),
                    crit_c: None,
                });
            }
        }
        temps
    }

    pub fn detect_conflicts(&self) -> Vec<String> {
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
        out
    }

    pub fn capture_defaults(&self) -> HardwareDefaults {
        let (msr1, msr2) = self.get_cpu_pl_msr();
        let (mmio1, mmio2) = self.get_cpu_pl_mmio();
        let gpu = self.read_gpu();
        HardwareDefaults {
            profile: self.get_profile(),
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
        let gpu_limit_writable = if check_gpu_write {
            self.probe_gpu_writable()
        } else {
            self.gpu_writable.unwrap_or(false)
        };

        let effective_pl1 = match (msr1, mmio1) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let uncapped = profile.as_deref() == Some("performance")
            && effective_pl1.is_some_and(|w| w >= self.cpu_pl_max_w.saturating_sub(5))
            && cpu_governor.as_deref() == Some("performance")
            && cpu_epp.as_deref() == Some("performance")
            && turbo_enabled.unwrap_or(true)
            && tcc_offset_c.unwrap_or(0) == 0;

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
