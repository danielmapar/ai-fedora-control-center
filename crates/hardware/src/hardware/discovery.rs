//! Hardware device, hwmon, RAPL, cpufreq, AC, PCI runtime PM, and G-Mode discovery.

use super::sysfs::{read_i64, read_trimmed, read_u64};
use super::{FanMeta, Hardware, HwmonDev, SlowTempMeta};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Instant;

impl Hardware {
    pub fn refresh_devices(&mut self) {
        self.last_rediscover_at = Instant::now();
        let mut by_name: BTreeMap<String, Vec<HwmonDev>> = BTreeMap::new();
        if let Ok(entries) = fs::read_dir(&self.roots.hwmon) {
            let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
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

        self.aw = by_name
            .get("alienware_wmi")
            .and_then(|v| v.first())
            .cloned();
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

        self.setup_fast_fds();
        self.setup_fan_meta();
        self.setup_slow_temp_meta();
        self.setup_static_capabilities();

        self.tick_cpu_temp = None;
        self.tick_fans = None;
        self.cached_slow_temps = None;
        self.cached_ac_online = None;
        self.cached_conflicts = None;
        self.cached_profile = None;
        self.cached_power_knobs = None;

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
    }

    fn setup_fast_fds(&mut self) {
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
    }

    fn setup_fan_meta(&mut self) {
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
    }

    fn setup_slow_temp_meta(&mut self) {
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
    }

    fn setup_static_capabilities(&mut self) {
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
        entries
            .into_iter()
            .find(|dir| read_trimmed(&dir.join("name")).as_deref() == Some("package-0"))
    }

    fn find_proc_thermal(&self) -> Option<PathBuf> {
        let mut entries: Vec<PathBuf> = fs::read_dir(&self.roots.pci_devices)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        entries.into_iter().find(|dir| {
            dir.join("tcc_offset_degree_celsius").exists()
                || dir
                    .join("power_limits")
                    .join("power_limit_0_max_uw")
                    .exists()
        })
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
}
