//! Direct sysfs + NVML + HID hardware abstraction for Alienware / Linux workstations.
//!
//! Organized into focused submodules:
//! - `sysfs`: zero-alloc `pread(2)` helpers and hardened `O_EXCL|O_NOFOLLOW` `0o600` atomic writes
//! - `discovery`: hwmon/RAPL/cpufreq/PCI/G-Mode discovery and fd pre-opening
//! - `sensors`: fan RPM/boost, rate-limited platform profiles, temperatures, AC, conflicts
//! - `rapl`: Intel RAPL (MSR + MMIO), `cpufreq`, `intel_pstate`, `proc_thermal` TCC, 5s cache
//! - `gpu`: single-thread bounded `NvmlWorker` isolation, RTD3 zero-wake gating, and lazy reopen
//! - `defaults`: crash-safe boot-default capture, verified persistence, and CPU-first recovery

pub mod defaults;
mod discovery;
pub mod gpu;
pub mod rapl;
mod sensors;
pub mod sysfs;

pub use defaults::{HardwareDefaults, PendingGpuDispatch, PendingGpuOpKind};
pub use gpu::{
    GPU_PROTECTIVE_CONFIRM_TOLERANCE_W, GpuBackend, GpuBackendFactory, GpuClampOutcome,
    GpuClampPersistCtx, GpuManualWriteOutcome, GpuStockRestoreOutcome, NvmlWorkerConfig,
    default_nvml_factory, is_confirmed_gpu_reduction,
};

use self::gpu::{GpuWriteState, NvmlWorker};
use self::rapl::CachedPowerKnobs;
use crate::lights::HidRoots;
use crate::nvml::NvmlSnapshot;
use crate::protocol::{DEFAULT_SAFE_MODE_FILE, MIN_SAFE_GPU_LIMIT_W, PowerTelemetry, TempReading};
use crate::sys_opt::ProcRoots;
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const SLOW_TIER_TTL: Duration = Duration::from_millis(5000);
pub(super) const REDISCOVER_INTERVAL: Duration = Duration::from_secs(5);
pub(super) const PROFILE_BG_WINDOW: Duration = Duration::from_secs(5);
pub(super) const PROFILE_BG_MAX_WRITES_PER_WINDOW: u32 = 2;
pub(super) const PROFILE_FG_MAX_WRITES_PER_WINDOW: u32 = 4;
pub(super) const PROFILE_FORCE_COOLDOWN: Duration = Duration::from_secs(10);
pub(super) const PROFILE_FAIL_BACKOFF: Duration = Duration::from_secs(30);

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
pub(crate) struct HwmonDev {
    pub path: PathBuf,
    pub attrs: HashSet<String>,
}

impl HwmonDev {
    pub(crate) fn attr(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub(crate) fn has(&self, name: &str) -> bool {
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

#[derive(Debug)]
pub(crate) struct FanMeta {
    pub index: u8,
    pub label: String,
    pub role: String,
    pub min_rpm: u32,
    pub hw_max_rpm: u32,
    pub input_path: PathBuf,
    pub boost_path: PathBuf,
    pub input_fd: Option<File>,
    pub boost_fd: Option<File>,
}

#[derive(Debug, Clone)]
pub(crate) struct SlowTempMeta {
    pub label: String,
    pub source: String,
    pub input_path: PathBuf,
}

pub struct Hardware {
    pub(crate) roots: SysfsRoots,
    pub(crate) aw: Option<HwmonDev>,
    pub(crate) fan_meta: Vec<FanMeta>,
    pub(crate) dell_smm: Option<HwmonDev>,
    pub(crate) dell_ddv: Option<HwmonDev>,
    pub(crate) coretemp: Option<HwmonDev>,
    pub(crate) nvmes: Vec<HwmonDev>,
    pub(crate) rapl_msr_pkg: Option<PathBuf>,
    pub(crate) rapl_mmio_pkg: Option<PathBuf>,
    pub(crate) rapl_msr_touched: bool,
    pub(crate) rapl_mmio_touched: bool,
    pub(crate) last_rapl_any_touched: bool,
    pub(crate) proc_thermal_dir: Option<PathBuf>,
    pub(crate) cpu_pl_max_w: u32,
    pub(crate) cached_profile_choices: Vec<String>,
    pub(crate) cached_gov_choices: Vec<String>,
    pub(crate) cached_epp_choices: Vec<String>,
    pub(crate) cached_gov_paths: Vec<PathBuf>,
    pub(crate) cached_epp_paths: Vec<PathBuf>,
    pub(crate) cached_ac_online_paths: Vec<PathBuf>,
    pub(crate) cached_gmode_ready: bool,
    pub(crate) cached_cpu_crit_c: Option<f32>,
    pub(crate) cached_max_energy_uj: u64,
    pub(crate) cached_slow_temp_meta: Vec<SlowTempMeta>,
    pub(crate) fd_cpu_temp: Option<File>,
    pub(crate) cpu_temp_path: Option<PathBuf>,
    pub(crate) fd_rapl_energy: Option<File>,
    pub(crate) rapl_energy_path: Option<PathBuf>,
    pub(crate) nvml_worker: NvmlWorker,
    pub(crate) gpu_write_state: GpuWriteState,
    pub(crate) gpu_write_fail_backoff: Duration,
    pub(crate) gpu_write_cooldown: Duration,
    pub(crate) last_gpu_write_touched_hw: bool,
    pub(crate) last_gpu_write_lower_only: bool,
    pub(crate) last_gpu_write_thermal_demand: bool,
    pub(crate) last_dispatched_gpu_target_w: Option<u32>,
    pub(crate) last_gpu_pre_write_w: Option<u32>,
    pub(crate) gpu_restore_attempted_this_tick: bool,
    pub(crate) cpu_restore_attempted_this_tick: bool,
    pub(crate) gpu_stalled: bool,
    pub(crate) gpu_telemetry_stale: bool,
    pub(crate) tcc_writable: Option<bool>,
    pub(crate) last_energy_uj: Option<(u64, Instant)>,
    pub(crate) last_cpu_watts: Option<f32>,
    pub(crate) last_rediscover_at: Instant,
    pub(crate) tick_cpu_temp: Option<(Option<f32>, Option<f32>)>,
    pub(crate) tick_fans: Option<Vec<RawFanReading>>,
    pub(crate) cached_slow_temps: Option<(Instant, Vec<TempReading>)>,
    pub(crate) cached_ac_online: Option<(Instant, Option<bool>)>,
    pub(crate) cached_conflicts: Option<(Instant, Vec<String>)>,
    pub(crate) cached_profile: Option<(Instant, Option<String>)>,
    pub(crate) cached_power_knobs: Option<(Instant, CachedPowerKnobs)>,
    #[cfg(test)]
    pub(crate) power_knobs_sweeps: u64,
    #[cfg(test)]
    pub(crate) rapl_pl_readback_override_uw: (Option<u64>, Option<u64>),
    #[cfg(test)]
    pub(crate) rapl_win_readback_override_us: Option<u64>,
    pub(crate) profile_bg_window: Option<(Instant, u32)>,
    pub(crate) last_profile_force_at: Option<Instant>,
    pub(crate) profile_backoff_until: Option<Instant>,
    pub(crate) last_gpu_write_at: Option<Instant>,
    pub(crate) gpu_pci_runtime_status_path: Option<PathBuf>,
    pub(crate) model_name: String,
    pub(crate) dry_run: bool,
}

impl Hardware {
    pub fn new(roots: SysfsRoots, dry_run: bool) -> Self {
        Self::new_with_gpu(
            roots,
            dry_run,
            default_nvml_factory(),
            NvmlWorkerConfig::default(),
        )
    }

    pub fn new_with_gpu(
        roots: SysfsRoots,
        dry_run: bool,
        gpu_factory: GpuBackendFactory,
        gpu_cfg: NvmlWorkerConfig,
    ) -> Self {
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
            rapl_msr_touched: false,
            rapl_mmio_touched: false,
            last_rapl_any_touched: false,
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
            nvml_worker: NvmlWorker::new(gpu_factory, gpu_cfg),
            gpu_write_state: GpuWriteState::Unknown,
            gpu_write_fail_backoff: gpu_cfg.write_fail_backoff,
            gpu_write_cooldown: gpu_cfg.write_cooldown,
            last_gpu_write_touched_hw: false,
            last_gpu_write_lower_only: false,
            last_gpu_write_thermal_demand: false,
            last_dispatched_gpu_target_w: None,
            last_gpu_pre_write_w: None,
            gpu_restore_attempted_this_tick: false,
            cpu_restore_attempted_this_tick: false,
            gpu_stalled: false,
            gpu_telemetry_stale: false,
            tcc_writable: None,
            last_energy_uj: None,
            last_cpu_watts: None,
            last_rediscover_at: Instant::now(),
            tick_cpu_temp: None,
            tick_fans: None,
            cached_slow_temps: None,
            cached_ac_online: None,
            cached_conflicts: None,
            cached_profile: None,
            cached_power_knobs: None,
            #[cfg(test)]
            power_knobs_sweeps: 0,
            #[cfg(test)]
            rapl_pl_readback_override_uw: (None, None),
            #[cfg(test)]
            rapl_win_readback_override_us: None,
            profile_bg_window: None,
            last_profile_force_at: None,
            profile_backoff_until: None,
            last_gpu_write_at: None,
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

    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    pub fn fan_control_available(&self) -> bool {
        self.aw.as_ref().is_some_and(|aw| aw.has("fan1_boost"))
    }

    pub fn fan_indices(&self) -> Vec<u8> {
        self.fan_meta.iter().map(|m| m.index).collect()
    }

    pub fn begin_tick(&mut self) {
        self.tick_cpu_temp = None;
        self.tick_fans = None;
        self.gpu_restore_attempted_this_tick = false;
        self.cpu_restore_attempted_this_tick = false;
        if self.fan_meta.is_empty() && self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL {
            self.refresh_devices();
        }
    }

    pub fn cpu_restore_attempted_this_tick(&self) -> bool {
        self.cpu_restore_attempted_this_tick
    }

    pub fn mark_cpu_restore_attempted_this_tick(&mut self) {
        self.cpu_restore_attempted_this_tick = true;
    }

    pub fn ensure_cpu_pl_max_at_least(&mut self, watts: u32) {
        if watts > self.cpu_pl_max_w {
            self.cpu_pl_max_w = watts;
        }
    }

    pub fn power_telemetry(
        &mut self,
        gpu_snap: Option<&NvmlSnapshot>,
        check_gpu_write: bool,
    ) -> PowerTelemetry {
        let knobs = self.read_power_knobs_cached();
        let cpu_watts_live = self.sample_cpu_watts();
        let profile = self.get_profile();
        let tcc_ceiling_c = knobs.tcc_offset_c.map(|o| 100u8.saturating_sub(o));
        let tcc_writable = self.tcc_writable.unwrap_or(false);
        // Align `gpu_limit_writable` strictly with authoritative live `management_limit_w`,
        // verified hardware `(min_w, max_w)` constraints, AND `hi >= MIN_SAFE_GPU_LIMIT_W`
        // (`R5-02`, `R5-06`, `R6-03`, `R7-04`): NEVER report writable when live limit or
        // constraints are missing, stale, suspended, or below the mandatory protective floor.
        let has_verified_constraints = gpu_snap.is_some_and(|g| {
            g.min_w
                .zip(g.max_w)
                .is_some_and(|(lo, hi)| lo > 0 && hi > lo && hi >= MIN_SAFE_GPU_LIMIT_W)
        });
        let has_live_mgmt_limit = !self.is_gpu_pci_suspended()
            && !self.gpu_stalled
            && !self.gpu_telemetry_stale
            && has_verified_constraints
            && gpu_snap.is_some_and(|g| g.management_limit_w.is_some());
        let gpu_limit_writable = if !has_live_mgmt_limit {
            false
        } else if check_gpu_write {
            self.probe_gpu_writable()
        } else {
            match self.gpu_write_state {
                GpuWriteState::Writable => true,
                GpuWriteState::PermanentUnsupported => false,
                GpuWriteState::TransientBackoff { retry_after } => Instant::now() >= retry_after,
                GpuWriteState::Unknown => true,
            }
        };

        let effective_pl1 = match (knobs.msr1, knobs.mmio1) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let tcc_ok = !tcc_writable || knobs.tcc_offset_c.unwrap_or(0) == 0;
        let cpu_uncapped = profile.as_deref() == Some("performance")
            && effective_pl1.is_some_and(|w| w >= self.cpu_pl_max_w.saturating_sub(5))
            && knobs.governor.as_deref() == Some("performance")
            && knobs.epp.as_deref() == Some("performance")
            && knobs.turbo_enabled.unwrap_or(true)
            && tcc_ok;

        let gpu_limit_w = gpu_snap.and_then(|g| g.management_limit_w);
        let gpu_max_w = gpu_snap.and_then(|g| g.max_w);
        let raw_gpu_at_max = gpu_limit_writable
            && gpu_limit_w
                .zip(gpu_max_w)
                .is_some_and(|(cur, max)| cur >= max.saturating_sub(2));
        let gpu_limit_state_str =
            self.gpu_limit_state(gpu_snap, gpu_limit_writable, raw_gpu_at_max);
        // Stale, unavailable, suspended, locked, or unverified telemetry MUST override any cached
        // confirmation so `gpu_uncapped` is ONLY true when `gpu_limit_state == "confirmed_max"` (`R2-10`).
        let gpu_uncapped = gpu_limit_state_str == "confirmed_max";
        let gpu_limit_state = gpu_limit_state_str.to_string();

        let uncapped = match gpu_limit_state_str {
            "confirmed_max" => cpu_uncapped && gpu_uncapped,
            "confirmed_limited" | "stale" | "unverified_default" => false,
            _ => cpu_uncapped,
        };

        PowerTelemetry {
            ac_online: self.ac_online(),
            profile,
            profile_choices: self.cached_profile_choices.clone(),
            cpu_watts_live,
            cpu_pl1_w: knobs.msr1,
            cpu_pl2_w: knobs.msr2,
            cpu_mmio_pl1_w: knobs.mmio1,
            cpu_mmio_pl2_w: knobs.mmio2,
            cpu_pl_max_w: self.cpu_pl_max_w,
            cpu_governor: knobs.governor,
            cpu_governor_choices: self.cached_gov_choices.clone(),
            cpu_epp: knobs.epp,
            cpu_epp_choices: self.cached_epp_choices.clone(),
            turbo_enabled: knobs.turbo_enabled,
            hwp_dynamic_boost: knobs.hwp_dynamic_boost,
            tcc_offset_c: knobs.tcc_offset_c,
            tcc_ceiling_c,
            tcc_writable,
            gpu_name: gpu_snap.and_then(|g| g.name.clone()),
            gpu_temp_c: gpu_snap.and_then(|g| g.temp_c),
            gpu_watts_live: gpu_snap.and_then(|g| g.watts_live),
            gpu_util_pct: gpu_snap.and_then(|g| g.util_pct),
            gpu_clock_mhz: gpu_snap.and_then(|g| g.clock_mhz),
            gpu_limit_w,
            gpu_default_w: gpu_snap.and_then(|g| g.default_w),
            gpu_min_w: gpu_snap.and_then(|g| g.min_w),
            gpu_max_w,
            gpu_limit_writable,
            uncapped,
            cpu_uncapped,
            gpu_uncapped,
            gpu_limit_state: Some(gpu_limit_state),
            max_temp_c: None,
            thermal_guard_active: false,
            thermal_guard_note: None,
            guard_fan_floor_pct: 0,
            guard_fans_applied: None,
            gmode_ready: self.gmode_ready(),
            gmode_active: false,
        }
    }
}
