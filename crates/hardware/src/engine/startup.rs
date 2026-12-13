//! Safe-mode detection, boot-default establishment, config sanitization, and `ControlEngine` startup.

use super::snapshot::serialize_frame_line;
use super::{ControlEngine, Inner, PublishedFrame, now_epoch_ms};
use crate::config::ConfigStore;
use crate::hardware::{
    GpuBackendFactory, Hardware, HardwareDefaults, NvmlWorkerConfig, SysfsRoots,
    default_nvml_factory,
};
use crate::lights::LightsWorker;
use crate::protocol::{
    GUARD_WATCHDOG_SECS, MAX_TEMP_CAP_C, MIN_SAFE_CPU_PL1_W, MIN_SAFE_CPU_PL2_W,
    MIN_SAFE_GPU_LIMIT_W, MIN_TEMP_CAP_C, Snapshot, VERSION,
};
use crate::rpm_controller::RpmController;
use crate::sys_opt::{SpeedDefaults, SysMetricsCache, read_boot_id, read_cmdline};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Detect explicit boot-recovery escape hatches:
/// 1) Sentinel file `/etc/ai-control-safe` (or `roots.safe_mode_file`)
/// 2) Kernel cmdline flag `ai_control.safe=1` (or `ai_control.safe` / `ai-control.safe=1`)
fn detect_safe_mode(roots: &SysfsRoots) -> Option<String> {
    if roots.safe_mode_file.exists() {
        return Some(format!(
            "sentinel file {} present",
            roots.safe_mode_file.display()
        ));
    }
    let cmdline = read_cmdline(&roots.proc_roots);
    for tok in cmdline.split_whitespace() {
        if matches!(
            tok,
            "ai_control.safe=1" | "ai_control.safe" | "ai-control.safe=1" | "ai-control.safe"
        ) {
            return Some(format!("kernel cmdline flag '{tok}'"));
        }
    }
    None
}

impl ControlEngine {
    pub fn new(
        roots: SysfsRoots,
        config_path: impl Into<std::path::PathBuf>,
        dry_run: bool,
    ) -> Arc<Self> {
        Self::new_with_gpu(
            roots,
            config_path,
            dry_run,
            default_nvml_factory(),
            NvmlWorkerConfig::default(),
        )
    }

    pub fn new_with_gpu(
        mut roots: SysfsRoots,
        config_path: impl Into<std::path::PathBuf>,
        dry_run: bool,
        gpu_factory: GpuBackendFactory,
        gpu_cfg: NvmlWorkerConfig,
    ) -> Arc<Self> {
        let config_path = config_path.into();
        let safe_mode_reason = detect_safe_mode(&roots);
        if safe_mode_reason.is_some() {
            roots.enable_nvml = false;
        }
        let mut hw = Hardware::new_with_gpu(roots.clone(), dry_run, gpu_factory, gpu_cfg);
        let mut initial_faults = BTreeMap::new();
        let mut startup_note: Option<String> = None;
        let mut recovery_restricted_reason: Option<String> = None;

        let (defaults, speed_defaults, is_fresh_boot, boot_id) = if safe_mode_reason.is_some() {
            let bid = read_boot_id(&roots.proc_roots);
            match hw.load_existing_boot_defaults_checked() {
                Ok(Some((hw_def, spd_def))) => {
                    if let Err(e) = hw.restore_hardware_defaults(&hw_def) {
                        eprintln!("[ai-controld] warning restoring defaults in safe mode: {e}");
                        initial_faults.insert("restore".to_string(), e);
                    }
                    (hw_def, spd_def, false, bid)
                }
                Ok(None) => (
                    HardwareDefaults::default(),
                    SpeedDefaults::default(),
                    true,
                    bid,
                ),
                Err(e) => {
                    eprintln!("[ai-controld] warning reading boot defaults in safe mode: {e}");
                    initial_faults.insert("boot_defaults".to_string(), e);
                    (
                        HardwareDefaults::default(),
                        SpeedDefaults::default(),
                        true,
                        bid,
                    )
                }
            }
        } else {
            match hw.load_or_capture_boot_defaults() {
                Ok(bundle) => bundle,
                Err(e) => {
                    let bid = read_boot_id(&roots.proc_roots);
                    let msg = format!(
                        "Restricted recovery state: failed to establish verified boot defaults ({e}); hardware overrides blocked"
                    );
                    eprintln!("[ai-controld] error: {msg}");
                    initial_faults.insert("boot_defaults".to_string(), msg.clone());
                    startup_note = Some(msg.clone());
                    recovery_restricted_reason = Some(msg);
                    (
                        HardwareDefaults::default(),
                        SpeedDefaults::default(),
                        true,
                        bid,
                    )
                }
            }
        };

        let is_restricted = safe_mode_reason.is_some() || recovery_restricted_reason.is_some();

        let mut cfg = if let Some(ref reason) = safe_mode_reason {
            let msg = format!(
                "Safe mode active ({reason}); skipped saved config — hardware left at stock defaults"
            );
            eprintln!("[ai-controld] warning: {msg}");
            initial_faults.insert("safe_mode".to_string(), msg.clone());
            startup_note = Some(msg);
            ConfigStore::new_safe_default(&config_path)
        } else if recovery_restricted_reason.is_some() {
            ConfigStore::new_safe_default(&config_path)
        } else {
            ConfigStore::load(&config_path)
        };

        if let Some(e) = cfg.active_error() {
            initial_faults.insert("config".to_string(), e.to_string());
        }

        if !is_restricted {
            let mut cfg_dirty = false;
            if let Some(cap) = cfg.data.power.max_temp_c {
                if !(MIN_TEMP_CAP_C..=MAX_TEMP_CAP_C).contains(&cap) {
                    let msg = format!(
                        "Cleared unsafe saved Thermal Guard cap ({cap}°C; valid range is {MIN_TEMP_CAP_C}..={MAX_TEMP_CAP_C}°C)"
                    );
                    eprintln!("[ai-controld] warning: {msg}");
                    cfg.data.power.max_temp_c = None;
                    cfg.data.power.max_temp_boot_id = None;
                    initial_faults.insert("thermal_guard".to_string(), msg.clone());
                    startup_note = Some(msg);
                    cfg_dirty = true;
                } else if is_fresh_boot
                    || cfg.data.power.max_temp_boot_id.as_deref() != Some(boot_id.as_str())
                {
                    let msg = format!(
                        "Thermal Guard ({cap}°C) disarmed after reboot for boot safety — re-arm in Cooling tab"
                    );
                    eprintln!("[ai-controld] info: {msg}");
                    cfg.data.power.max_temp_c = None;
                    cfg.data.power.max_temp_boot_id = None;
                    startup_note = Some(msg);
                    cfg_dirty = true;
                }
            } else if cfg.data.power.max_temp_boot_id.is_some() {
                cfg.data.power.max_temp_boot_id = None;
                cfg_dirty = true;
            }
            if let Some(w) = cfg.data.power.cpu_pl1_w
                && w < MIN_SAFE_CPU_PL1_W
            {
                cfg.data.power.cpu_pl1_w = Some(MIN_SAFE_CPU_PL1_W);
                cfg_dirty = true;
            }
            if let Some(w) = cfg.data.power.cpu_pl2_w
                && w < MIN_SAFE_CPU_PL2_W
            {
                cfg.data.power.cpu_pl2_w = Some(MIN_SAFE_CPU_PL2_W);
                cfg_dirty = true;
            }
            if let Some(w) = cfg.data.power.gpu_limit_w
                && w < MIN_SAFE_GPU_LIMIT_W
            {
                cfg.data.power.gpu_limit_w = Some(MIN_SAFE_GPU_LIMIT_W);
                cfg_dirty = true;
            }
            if cfg_dirty && !dry_run {
                let _ = cfg.save();
            }
            let _ = hw.probe_gpu_writable();
            let _ = hw.probe_tcc_writable();
        }

        let initial_pending_dispatch = if !is_restricted && !is_fresh_boot {
            hw.load_pending_gpu_dispatch()
        } else {
            None
        };
        let initial_gpu_obligation = !is_restricted
            && !is_fresh_boot
            && (hw.load_gpu_restore_obligation() || initial_pending_dispatch.is_some());
        let initial_pending_gpu_restore = initial_pending_dispatch.is_some()
            || (initial_gpu_obligation && cfg.data.power.gpu_limit_w.is_none());
        let (
            initial_pending_tier,
            initial_pending_target_w,
            initial_pending_pre_state,
            initial_pending_since,
        ) = if let Some(d) = initial_pending_dispatch {
            (
                d.tier,
                Some(d.target_w),
                Some(super::thermal_guard::PreDispatchGpuState {
                    prev_managed: d.prev_managed,
                    prev_pending_restore: d.prev_pending_restore,
                    prev_obligation: d.prev_obligation,
                    pre_dispatch_w: d.pre_dispatch_w,
                    op_kind: d.op_kind,
                }),
                Some(Instant::now()),
            )
        } else {
            (0, None, None, None)
        };

        let sys_cache = SysMetricsCache::new(hw.proc_roots().clone());
        let placeholder_snap = Snapshot {
            ok: true,
            timestamp_ms: now_epoch_ms(),
            daemon_connected: true,
            read_only: is_restricted,
            version: VERSION.to_string(),
            model: hw.model_name().to_string(),
            fan_control_available: hw.fan_control_available(),
            cpu_temp_c: None,
            cpu_crit_c: None,
            gpu_temp_c: None,
            temps: Vec::new(),
            fans: Vec::new(),
            power: Default::default(),
            sys_metrics: Default::default(),
            lights: Default::default(),
            config: cfg.data.clone(),
            conflicts: Vec::new(),
            last_action_note: startup_note.clone(),
            last_action_domain: None,
            last_action_ok: true,
            maint_running: false,
            persist_error: cfg.active_error().map(str::to_string),
            faults: initial_faults.clone(),
            error: None,
        };
        let placeholder_json = serialize_frame_line(&placeholder_snap);

        let hid_roots = roots.hid_roots;
        let engine = Arc::new_cyclic(|weak_eng: &std::sync::Weak<Self>| {
            let weak_cb = weak_eng.clone();
            let lights =
                LightsWorker::spawn(hid_roots, dry_run || is_restricted, move |res, _meta| {
                    if let Some(eng) = weak_cb.upgrade() {
                        let (state_gen, snap) = {
                            let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
                            match res {
                                Ok(msg) => {
                                    g.faults.remove("lights");
                                    g.last_action_note = Some(msg);
                                    g.last_action_domain = Some("lights".into());
                                    g.last_action_ok = true;
                                }
                                Err(e) => {
                                    g.faults.insert("lights".into(), e.clone());
                                    g.last_action_domain = Some("lights".into());
                                    g.last_action_ok = false;
                                }
                            }
                            let err = g.faults.get("lights").cloned();
                            eng.build_snapshot_locked(&mut g, err)
                        };
                        eng.publish_snapshot(state_gen, snap, true);
                    }
                });

            Self {
                inner: Mutex::new(Inner {
                    hw,
                    sys_cache,
                    cfg,
                    rpm: RpmController::default(),
                    defaults,
                    speed_defaults,
                    managed_pl1: false,
                    managed_pl2: false,
                    pending_rapl_enable_restore: false,
                    managed_gpu: initial_gpu_obligation,
                    pending_gpu_restore: initial_pending_gpu_restore,
                    managed_gov: false,
                    managed_epp: false,
                    managed_turbo: false,
                    managed_hwp: false,
                    managed_tcc: false,
                    gmode_engaged: false,
                    pre_gmode_profile: None,
                    cpu_guard_tier: 0,
                    pending_cpu_restore: false,
                    gpu_guard_tier: 0,
                    gpu_thermal_demand_active: false,
                    gpu_below_floor_active: false,
                    pending_gpu_clamp_tier: initial_pending_tier,
                    pending_gpu_clamp_target_w: initial_pending_target_w,
                    pending_gpu_clamp_pre_state: initial_pending_pre_state,
                    pending_gpu_clamp_since: initial_pending_since,
                    guard_fan_floor: 0,
                    guard_fans_applied: None,
                    guard_gmode: false,
                    guard_baseline_pl_applied: false,
                    thermal_guard_note: None,
                    boot_id,
                    safe_mode_reason,
                    recovery_restricted_reason,
                    user_armed_temp_cap: false,
                    tier3_since: None,
                    gpu_tier2_since: None,
                    cpu_sensor_miss_ticks: 0,
                    gpu_sensor_miss_ticks: 0,
                    last_effective_max_perf_pct: None,
                    last_cpu_guard_status: Default::default(),
                    watchdog_timeout: Duration::from_secs(GUARD_WATCHDOG_SECS),
                    daemon_started_at: Instant::now(),
                    #[cfg(test)]
                    test_clock_offset: Duration::ZERO,
                    observed_idle_cpu_c: None,
                    last_maint_at: None,
                    fan_stall_ticks: BTreeMap::new(),
                    last_trim_result: None,
                    last_optimize_ts_ms: None,
                    last_action_note: startup_note,
                    last_action_domain: None,
                    last_action_ok: true,
                    faults: initial_faults,
                    state_generation: 0,
                }),
                lights,
                published: RwLock::new(PublishedFrame {
                    generation: 0,
                    ver: 0,
                    mutation_seq: 0,
                    snap: Arc::new(placeholder_snap),
                    json_line: Arc::new(placeholder_json),
                    built_at: Instant::now(),
                }),
                sub_cv: (Mutex::new(0), Condvar::new()),
                loop_cv: (Mutex::new(0), Condvar::new()),
                stop: AtomicBool::new(false),
                subscribers: Arc::new(AtomicUsize::new(0)),
                publish_wake_fd: AtomicI32::new(-1),
                trim_running: AtomicBool::new(false),
                maint_running: AtomicBool::new(false),
                #[cfg(test)]
                before_publish_hook: Mutex::new(None),
                #[cfg(test)]
                serialization_count: std::sync::atomic::AtomicU64::new(0),
                #[cfg(test)]
                fail_maint_spawn: AtomicBool::new(false),
            }
        });

        engine.tick(true);
        engine
    }
}
