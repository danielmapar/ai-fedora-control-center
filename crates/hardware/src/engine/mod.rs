//! Unified control engine for `ai-controld`:
//! independent fans, uncapped thermal power, AlienFX RGB lights, and kernel speed optimizer.
//!
//! Organized into focused submodules:
//! - `startup`: safe-mode detection, boot-default establishment, config sanitization
//! - `thermal_guard`: boot-safe Thermal Guard tiers, unified effective-guard policy, CPU-first watchdog
//! - `fans`: independent per-fan control, G-Mode/WMAX coordination, RPM controller, stall faults
//! - `power`: power field commands, Uncap/Stock, zero-redundancy `apply_power`
//! - `maint`: kernel speed tuning, background TRIM/cache maintenance, AlienFX light commands
//! - `snapshot`: monotonic `state_generation` publication, single serialization, read-only snapshots

mod fans;
mod maint;
mod power;
mod snapshot;
mod startup;
mod thermal_guard;

pub use snapshot::PublishedFrame;

use self::snapshot::serialize_frame_line;
use self::thermal_guard::{
    CpuGuardStatus, PreDispatchGpuState, reconcile_pending_gpu_clamp, reset_guard_runtime_state,
};
use crate::config::ConfigStore;
use crate::hardware::{Hardware, HardwareDefaults};
use crate::lights::LightsWorker;
use crate::nvml::NvmlSnapshot;
use crate::protocol::{FanMode, Request, Snapshot};
use crate::rpm_controller::RpmController;
use crate::sys_opt::{SpeedDefaults, SysMetricsCache, apply_optimize_speed};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const IDLE_SNAPSHOT_TTL: Duration = Duration::from_secs(10);
pub(super) const RPM_STEP_MIN_INTERVAL: Duration = Duration::from_millis(280);
pub(super) const MAINT_ACTION_COOLDOWN: Duration = Duration::from_secs(10);
pub(super) const SENSOR_LOSS_MAX_TICKS: u8 = 3;

/// RAII subscriber reservation permit acquired atomically via `ControlEngine::try_acquire_subscriber`.
pub struct SubscriberPermit {
    subscribers: Arc<AtomicUsize>,
}

impl Drop for SubscriberPermit {
    fn drop(&mut self) {
        self.subscribers.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Inner {
    pub hw: Hardware,
    pub sys_cache: SysMetricsCache,
    pub cfg: ConfigStore,
    pub rpm: RpmController,
    pub defaults: HardwareDefaults,
    pub speed_defaults: SpeedDefaults,
    pub managed_pl1: bool,
    pub managed_pl2: bool,
    pub pending_rapl_enable_restore: bool,
    pub managed_gpu: bool,
    pub pending_gpu_restore: bool,
    pub managed_gov: bool,
    pub managed_epp: bool,
    pub managed_turbo: bool,
    pub managed_hwp: bool,
    pub managed_tcc: bool,
    pub gmode_engaged: bool,
    pub pre_gmode_profile: Option<String>,
    pub cpu_guard_tier: u8,
    pub pending_cpu_restore: bool,
    pub gpu_guard_tier: u8,
    pub gpu_thermal_demand_active: bool,
    pub gpu_below_floor_active: bool,
    pub pending_gpu_clamp_tier: u8,
    pub pending_gpu_clamp_target_w: Option<u32>,
    pub pending_gpu_clamp_pre_state: Option<PreDispatchGpuState>,
    pub pending_gpu_clamp_since: Option<Instant>,
    pub guard_fan_floor: u8,
    pub guard_fans_applied: Option<bool>,
    pub guard_gmode: bool,
    pub guard_baseline_pl_applied: bool,
    pub thermal_guard_note: Option<String>,
    pub boot_id: String,
    pub safe_mode_reason: Option<String>,
    pub recovery_restricted_reason: Option<String>,
    pub user_armed_temp_cap: bool,
    pub tier3_since: Option<Instant>,
    pub gpu_tier2_since: Option<Instant>,
    pub cpu_sensor_miss_ticks: u8,
    pub gpu_sensor_miss_ticks: u8,
    pub last_effective_max_perf_pct: Option<u8>,
    pub last_cpu_guard_status: CpuGuardStatus,
    pub watchdog_timeout: Duration,
    pub daemon_started_at: Instant,
    #[cfg(test)]
    pub test_clock_offset: Duration,
    pub observed_idle_cpu_c: Option<f32>,
    pub last_maint_at: Option<Instant>,
    pub fan_stall_ticks: BTreeMap<u8, u8>,
    pub last_trim_result: Option<String>,
    pub last_optimize_ts_ms: Option<u64>,
    pub last_action_note: Option<String>,
    pub last_action_domain: Option<String>,
    pub last_action_ok: bool,
    pub faults: BTreeMap<String, String>,
    pub state_generation: u64,
}

impl Inner {
    pub(super) fn is_restricted(&self) -> bool {
        self.safe_mode_reason.is_some() || self.recovery_restricted_reason.is_some()
    }

    pub(super) fn now(&self) -> Instant {
        #[cfg(test)]
        {
            Instant::now() + self.test_clock_offset
        }
        #[cfg(not(test))]
        {
            Instant::now()
        }
    }
}

#[cfg(test)]
type PublishHook = Arc<dyn Fn(u64, bool) + Send + Sync>;

pub struct ControlEngine {
    pub(super) inner: Mutex<Inner>,
    pub(super) lights: LightsWorker,
    pub(super) published: RwLock<PublishedFrame>,
    pub(super) sub_cv: (Mutex<u64>, Condvar),
    pub(super) loop_cv: (Mutex<u64>, Condvar),
    pub(super) stop: AtomicBool,
    pub(super) subscribers: Arc<AtomicUsize>,
    pub(super) publish_wake_fd: AtomicI32,
    pub(super) trim_running: AtomicBool,
    pub(super) maint_running: AtomicBool,
    #[cfg(test)]
    pub(super) before_publish_hook: Mutex<Option<PublishHook>>,
    #[cfg(test)]
    pub(super) serialization_count: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub(super) fail_maint_spawn: AtomicBool,
}

pub(super) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ControlEngine {
    /// Restore boot-captured stock power & fan defaults on clean daemon shutdown (`SIGTERM`/`SIGINT`)
    /// so stopping or upgrading `ai-controld` NEVER leaves thermal clamps stranded on hardware.
    pub fn restore_on_shutdown(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_restricted() {
            return;
        }
        // Reconcile any unresolved delayed GPU clamp BEFORE evaluating `gpu_touched` (`R12-01`, `R13-01`):
        // - If fresh telemetry proves hardware was untouched, ownership & persisted obligation roll
        //   back cleanly so shutdown leaves external GPU limits untouched!
        // - If the delayed dispatch STILL cannot be reconciled because NVML is stalled at shutdown
        //   (`g.pending_gpu_clamp_tier > 0`), skip blind GPU stock restoration here and leave
        //   `pending_gpu_dispatch` persisted on disk for `ExecStopPost --restore-defaults` to
        //   reconcile once live telemetry is readable!
        let now = g.now();
        let _ = reconcile_pending_gpu_clamp(&mut g, now, false);
        let gpu_dispatch_unresolved =
            g.pending_gpu_clamp_pre_state.is_some() || g.pending_gpu_clamp_tier > 0;
        let gpu_touched = g.managed_gpu
            || g.gpu_guard_tier > 0
            || g.gpu_below_floor_active
            || g.pending_gpu_restore
            || g.hw.has_uncertain_gpu_write();
        let clamped_or_boosted = g.cpu_guard_tier > 0
            || g.pending_cpu_restore
            || gpu_touched
            || gpu_dispatch_unresolved
            || g.guard_baseline_pl_applied
            || g.guard_fan_floor > 0
            || g.gmode_engaged;
        if clamped_or_boosted {
            reset_guard_runtime_state(&mut g, false);
            let mut defaults = g.defaults.clone();
            if !gpu_touched || gpu_dispatch_unresolved {
                // Never raise an externally lowered GPU limit (e.g. 81W/85W) on clean shutdown
                // when the daemon never modified the GPU OR a delayed dispatch is still unresolved
                // and persisted on disk for `ExecStopPost` reconciliation (`R9-02`, `R13-01`).
                defaults.gpu_default_w = None;
            }
            if let Err(e) = g.hw.restore_hardware_defaults(&defaults) {
                eprintln!("[ai-controld] warning restoring defaults on shutdown: {e}");
                g.faults.insert("restore".into(), e);
            }
        }
    }

    pub fn register_publish_wake_fd(&self, fd: libc::c_int) {
        self.publish_wake_fd.store(fd, Ordering::SeqCst);
    }

    pub(super) fn notify_publish_wake_fd(&self) {
        let fd = self.publish_wake_fd.load(Ordering::SeqCst);
        if fd >= 0 {
            let b: u8 = 1;
            // SAFETY: Non-blocking pipe fd registered by `SocketServer` while alive.
            unsafe {
                let _ = libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
            }
        }
    }

    pub(super) fn wake_control_loop(&self) {
        let (lock, cv) = &self.loop_cv;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.lights.stop();
        self.wake_control_loop();
        let (lock, cv) = &self.sub_cv;
        let mut sv = lock.lock().unwrap_or_else(|e| e.into_inner());
        *sv = sv.wrapping_add(1);
        cv.notify_all();
        self.notify_publish_wake_fd();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Atomically reserve a telemetry subscriber slot up to `max_subscribers`, returning an RAII
    /// permit that releases the slot on drop (`AC-SEC-6` / `AC-SEC-9`).
    pub fn try_acquire_subscriber(&self, max_subscribers: usize) -> Option<SubscriberPermit> {
        let mut cur = self.subscribers.load(Ordering::SeqCst);
        loop {
            if cur >= max_subscribers {
                return None;
            }
            match self.subscribers.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    if cur == 0 {
                        self.wake_control_loop();
                    }
                    return Some(SubscriberPermit {
                        subscribers: Arc::clone(&self.subscribers),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::SeqCst)
    }

    pub fn run_loop(&self) {
        while !self.is_stopped() {
            let (is_restricted, interval) = {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if g.is_restricted() {
                    (true, Duration::from_secs(60))
                } else {
                    let any_rpm = g.cfg.data.fans.values().any(|f| f.mode == FanMode::Rpm);
                    let has_temp_cap = g.cfg.data.power.max_temp_c.is_some();
                    let iv = if any_rpm {
                        Duration::from_millis(500)
                    } else if has_temp_cap || self.subscriber_count() > 0 {
                        Duration::from_millis(1000)
                    } else {
                        Duration::from_millis(2000)
                    };
                    (false, iv)
                }
            };

            {
                let (lock, cv) = &self.loop_cv;
                let seq = lock.lock().unwrap_or_else(|e| e.into_inner());
                let cur_seq = *seq;
                let _ = cv.wait_timeout_while(seq, interval, |s| {
                    !self.stop.load(Ordering::SeqCst) && *s == cur_seq
                });
            }

            if self.is_stopped() {
                break;
            }
            if is_restricted {
                continue;
            }
            self.tick_background();
        }
    }

    pub(super) fn sample_idle_cpu_baseline(st: &mut Inner) {
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();
        let Some(t) = cpu_temp_c else {
            return;
        };
        if !(15.0..=85.0).contains(&t) {
            return;
        }
        let cpu_watts = st.hw.sample_cpu_watts();
        let load_1m = st.sys_cache.read_load_avg_1m();
        let low_watts = cpu_watts.is_some_and(|w| w <= 18.0);
        let low_load = load_1m.is_some_and(|l| l <= 1.0) && t <= 65.0;
        if low_watts || low_load {
            st.observed_idle_cpu_c = Some(match st.observed_idle_cpu_c {
                Some(prev) => prev * 0.8 + t * 0.2,
                None => t,
            });
        }
    }

    pub(super) fn sync_gpu_fault(st: &mut Inner) {
        if st.hw.is_gpu_stalled() || st.hw.is_gpu_telemetry_stale() {
            st.faults.insert(
                "gpu".into(),
                "NVML worker timed out; GPU telemetry stale (CPU Thermal Guard and fan control remain active)"
                    .into(),
            );
        } else {
            st.faults.remove("gpu");
        }
    }

    /// Attempt to persist the awake GPU's stock default power limit into `boot-defaults.json`
    /// and commit `st.defaults.gpu_default_w` ONLY AFTER verified disk persistence succeeds
    /// (`R2-03`). Failed backfills leave `st.defaults.gpu_default_w == None` so subsequent ticks
    /// retry automatically while affected GPU overrides stay blocked.
    pub(super) fn backfill_gpu_default_w(
        st: &mut Inner,
        gpu_snap: Option<&NvmlSnapshot>,
    ) -> Result<Option<u32>, String> {
        if let Some(existing) = st.defaults.gpu_default_w {
            return Ok(Some(existing));
        }
        let Some(dw) = gpu_snap.and_then(|g| g.default_w) else {
            return Ok(None);
        };
        match st.hw.update_boot_default_gpu_w(dw) {
            Ok(verified_w) => {
                st.defaults.gpu_default_w = Some(verified_w);
                if st.recovery_restricted_reason.is_none() {
                    st.faults.remove("boot_defaults");
                }
                Ok(Some(verified_w))
            }
            Err(e) => {
                let msg = format!(
                    "failed to persist GPU boot default ({dw}W) to {}: {e}; refusing GPU power overrides until verified",
                    st.hw.boot_defaults_path().display()
                );
                st.faults.insert("boot_defaults".into(), msg.clone());
                Err(msg)
            }
        }
    }

    /// Require a disk-verified `gpu_default_w` for the current boot before permitting ANY GPU
    /// power-limit override so standalone `--restore-defaults` can always recover the GPU (`R2-03`).
    pub(super) fn ensure_verified_gpu_default_w(
        st: &mut Inner,
        gpu_snap: Option<&NvmlSnapshot>,
    ) -> Result<u32, String> {
        if let Some(w) = st.defaults.gpu_default_w {
            return Ok(w);
        }
        if st.hw.is_gpu_pci_suspended() {
            return Err("GPU is suspended (RTD3)".into());
        }
        let owned_snap;
        let snap_ref = match gpu_snap {
            Some(s) => Some(s),
            None => {
                owned_snap = st.hw.read_gpu();
                owned_snap.as_ref()
            }
        };
        let Some(snap) = snap_ref else {
            return Err(if st.hw.is_gpu_stalled() {
                "NVIDIA NVML worker stalled; GPU boot default unverified".into()
            } else {
                "NVIDIA NVML unavailable; GPU boot default unverified".into()
            });
        };
        match Self::backfill_gpu_default_w(st, Some(snap))? {
            Some(w) => Ok(w),
            None => {
                let msg = "GPU default power limit unavailable from NVML; refusing GPU power override without recovery baseline".to_string();
                st.faults.insert("boot_defaults".into(), msg.clone());
                Err(msg)
            }
        }
    }

    /// Ensure every present RAPL domain (MSR and/or MMIO) has a verified, persisted non-zero
    /// recoverable boot baseline in `boot-defaults.json` BEFORE modifying that domain (`R15-02`).
    ///
    /// Returns `(allow_msr, allow_mmio, errs)`:
    /// - If a domain is present and lacks a required baseline (`None`), attempts a fresh live
    ///   sysfs capture and atomic `0o600` persistence into `boot-defaults.json`.
    /// - If capture or atomic persistence fails for a domain, that domain is declined (`false`)
    ///   and an explicit error is returned + recorded in `faults["boot_defaults"]`.
    pub(super) fn ensure_verified_rapl_baseline(
        st: &mut Inner,
        need_pl1: bool,
        need_pl2: bool,
        need_window: bool,
    ) -> (bool, bool, Vec<String>) {
        let has_msr = st.hw.has_rapl_msr();
        let has_mmio = st.hw.has_rapl_mmio();
        if !has_msr && !has_mmio {
            return (false, false, Vec::new());
        }

        let need_msr_pl1 = has_msr && need_pl1 && st.hw.has_rapl_msr_constraint(0);
        let need_msr_pl2 = has_msr && need_pl2 && st.hw.has_rapl_msr_constraint(1);
        let need_msr_en = has_msr && (need_pl1 || need_pl2) && st.hw.has_rapl_msr_enabled_file();
        let need_msr_win = has_msr && need_window && st.hw.has_rapl_msr_window_file();

        let need_mmio_pl1 = has_mmio && need_pl1 && st.hw.has_rapl_mmio_constraint(0);
        let need_mmio_pl2 = has_mmio && need_pl2 && st.hw.has_rapl_mmio_constraint(1);
        let need_mmio_en = has_mmio && (need_pl1 || need_pl2) && st.hw.has_rapl_mmio_enabled_file();
        let need_mmio_win = has_mmio && need_window && st.hw.has_rapl_mmio_window_file();

        let msr_has_win = st.defaults.cpu_pl1_window_msr_us.is_some_and(|v| v > 0)
            || (st.defaults.cpu_pl1_window_mmio_us.is_none()
                && st.defaults.cpu_pl1_window_us.is_some_and(|v| v > 0));
        let mmio_has_win = st.defaults.cpu_pl1_window_mmio_us.is_some_and(|v| v > 0)
            || (st.defaults.cpu_pl1_window_msr_us.is_none()
                && st.defaults.cpu_pl1_window_us.is_some_and(|v| v > 0));

        let msr_missing = (need_msr_pl1 && !st.defaults.cpu_pl1_w.is_some_and(|w| w > 0))
            || (need_msr_pl2 && !st.defaults.cpu_pl2_w.is_some_and(|w| w > 0))
            || (need_msr_en && st.defaults.rapl_msr_enabled.is_none())
            || (need_msr_win && !msr_has_win);
        let mmio_missing = (need_mmio_pl1 && !st.defaults.cpu_mmio_pl1_w.is_some_and(|w| w > 0))
            || (need_mmio_pl2 && !st.defaults.cpu_mmio_pl2_w.is_some_and(|w| w > 0))
            || (need_mmio_en && st.defaults.rapl_mmio_enabled.is_none())
            || (need_mmio_win && !mmio_has_win);

        let mut errs: Vec<String> = Vec::new();
        if msr_missing || mmio_missing {
            let mut patch = HardwareDefaults::default();
            let mut any_fresh = false;
            if msr_missing {
                let (m1, m2) = st.hw.get_cpu_pl_msr();
                if need_msr_pl1 && st.defaults.cpu_pl1_w.is_none() && m1.is_some() {
                    patch.cpu_pl1_w = m1;
                    any_fresh = true;
                }
                if need_msr_pl2 && st.defaults.cpu_pl2_w.is_none() && m2.is_some() {
                    patch.cpu_pl2_w = m2;
                    any_fresh = true;
                }
                if need_msr_en
                    && st.defaults.rapl_msr_enabled.is_none()
                    && let Some(en) = st.hw.get_rapl_msr_enabled()
                {
                    patch.rapl_msr_enabled = Some(en);
                    any_fresh = true;
                }
                if need_msr_win
                    && st.defaults.cpu_pl1_window_msr_us.is_none()
                    && let Some(win) = st.hw.get_cpu_pl1_window_msr_us().filter(|&v| v > 0)
                {
                    patch.cpu_pl1_window_msr_us = Some(win);
                    if st.defaults.cpu_pl1_window_us.is_none() {
                        patch.cpu_pl1_window_us = Some(win);
                    }
                    any_fresh = true;
                }
            }
            if mmio_missing {
                let (mm1, mm2) = st.hw.get_cpu_pl_mmio();
                if need_mmio_pl1 && st.defaults.cpu_mmio_pl1_w.is_none() && mm1.is_some() {
                    patch.cpu_mmio_pl1_w = mm1;
                    any_fresh = true;
                }
                if need_mmio_pl2 && st.defaults.cpu_mmio_pl2_w.is_none() && mm2.is_some() {
                    patch.cpu_mmio_pl2_w = mm2;
                    any_fresh = true;
                }
                if need_mmio_en
                    && st.defaults.rapl_mmio_enabled.is_none()
                    && let Some(en) = st.hw.get_rapl_mmio_enabled()
                {
                    patch.rapl_mmio_enabled = Some(en);
                    any_fresh = true;
                }
                if need_mmio_win
                    && st.defaults.cpu_pl1_window_mmio_us.is_none()
                    && let Some(win) = st.hw.get_cpu_pl1_window_mmio_us().filter(|&v| v > 0)
                {
                    patch.cpu_pl1_window_mmio_us = Some(win);
                    if st.defaults.cpu_pl1_window_us.is_none() && patch.cpu_pl1_window_us.is_none()
                    {
                        patch.cpu_pl1_window_us = Some(win);
                    }
                    any_fresh = true;
                }
            }

            if any_fresh {
                match st.hw.backfill_boot_default_rapl(&patch) {
                    Ok(verified) => {
                        for w in [
                            verified.cpu_pl1_w,
                            verified.cpu_pl2_w,
                            verified.cpu_mmio_pl1_w,
                            verified.cpu_mmio_pl2_w,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            st.hw.ensure_cpu_pl_max_at_least(w);
                        }
                        st.defaults.cpu_pl1_w = st.defaults.cpu_pl1_w.or(verified.cpu_pl1_w);
                        st.defaults.cpu_pl2_w = st.defaults.cpu_pl2_w.or(verified.cpu_pl2_w);
                        st.defaults.cpu_mmio_pl1_w =
                            st.defaults.cpu_mmio_pl1_w.or(verified.cpu_mmio_pl1_w);
                        st.defaults.cpu_mmio_pl2_w =
                            st.defaults.cpu_mmio_pl2_w.or(verified.cpu_mmio_pl2_w);
                        st.defaults.cpu_pl1_window_us =
                            st.defaults.cpu_pl1_window_us.or(verified.cpu_pl1_window_us);
                        st.defaults.cpu_pl1_window_msr_us = st
                            .defaults
                            .cpu_pl1_window_msr_us
                            .or(verified.cpu_pl1_window_msr_us);
                        st.defaults.cpu_pl1_window_mmio_us = st
                            .defaults
                            .cpu_pl1_window_mmio_us
                            .or(verified.cpu_pl1_window_mmio_us);
                        st.defaults.rapl_msr_enabled =
                            st.defaults.rapl_msr_enabled.or(verified.rapl_msr_enabled);
                        st.defaults.rapl_mmio_enabled =
                            st.defaults.rapl_mmio_enabled.or(verified.rapl_mmio_enabled);
                    }
                    Err(e) => {
                        errs.push(format!("RAPL baseline persistence failed: {e}"));
                    }
                }
            }
        }

        let msr_has_win_after = st.defaults.cpu_pl1_window_msr_us.is_some_and(|v| v > 0)
            || (st.defaults.cpu_pl1_window_mmio_us.is_none()
                && st.defaults.cpu_pl1_window_us.is_some_and(|v| v > 0));
        let mmio_has_win_after = st.defaults.cpu_pl1_window_mmio_us.is_some_and(|v| v > 0)
            || (st.defaults.cpu_pl1_window_msr_us.is_none()
                && st.defaults.cpu_pl1_window_us.is_some_and(|v| v > 0));
        let msr_ok = has_msr
            && (!need_msr_pl1 || st.defaults.cpu_pl1_w.is_some_and(|w| w > 0))
            && (!need_msr_pl2 || st.defaults.cpu_pl2_w.is_some_and(|w| w > 0))
            && (!need_msr_en || st.defaults.rapl_msr_enabled.is_some())
            && (!need_msr_win || msr_has_win_after);
        let mmio_ok = has_mmio
            && (!need_mmio_pl1 || st.defaults.cpu_mmio_pl1_w.is_some_and(|w| w > 0))
            && (!need_mmio_pl2 || st.defaults.cpu_mmio_pl2_w.is_some_and(|w| w > 0))
            && (!need_mmio_en || st.defaults.rapl_mmio_enabled.is_some())
            && (!need_mmio_win || mmio_has_win_after);

        if has_msr && !msr_ok {
            errs.push(
                "MSR RAPL boot baseline unverified/unpersisted; declining MSR RAPL override".into(),
            );
        }
        if has_mmio && !mmio_ok {
            errs.push(
                "MMIO RAPL boot baseline unverified/unpersisted; declining MMIO RAPL override"
                    .into(),
            );
        }

        if !errs.is_empty() {
            st.faults.insert("boot_defaults".into(), errs.join("; "));
        } else if st
            .faults
            .get("boot_defaults")
            .is_some_and(|m| m.contains("RAPL"))
        {
            st.faults.remove("boot_defaults");
        }

        (msr_ok, mmio_ok, errs)
    }

    pub(super) fn tick_background(&self) {
        let has_subs = self.subscriber_count() > 0;
        let need_snapshot = has_subs || self.published_age() >= IDLE_SNAPSHOT_TTL;
        let maybe_snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            Self::sample_idle_cpu_baseline(&mut g);
            let poll_gpu = !g.is_restricted()
                && (has_subs
                    || g.cfg.data.power.max_temp_c.is_some()
                    || g.pending_gpu_restore
                    || g.gpu_thermal_demand_active
                    || g.gpu_below_floor_active
                    || g.pending_gpu_clamp_tier > 0
                    || g.pending_gpu_clamp_pre_state.is_some()
                    || g.hw.has_uncertain_gpu_write());
            if !g.is_restricted() {
                Self::apply_thermal_guard(&mut g, false);
                Self::apply_power(&mut g, false);
                Self::apply_fans(&mut g, false);
            }
            if need_snapshot {
                Some(self.build_snapshot_locked_opts(&mut g, None, poll_gpu))
            } else {
                None
            }
        };
        if let Some((state_gen, snap)) = maybe_snap {
            self.publish_snapshot(state_gen, snap, false);
        }
    }

    pub fn tick(&self, force: bool) -> Snapshot {
        let (state_gen, snap) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            Self::sample_idle_cpu_baseline(&mut g);
            let poll_gpu = !g.is_restricted()
                && (self.subscriber_count() > 0
                    || g.cfg.data.power.max_temp_c.is_some()
                    || g.pending_gpu_restore
                    || g.gpu_thermal_demand_active
                    || g.gpu_below_floor_active
                    || g.pending_gpu_clamp_tier > 0
                    || g.pending_gpu_clamp_pre_state.is_some()
                    || g.hw.has_uncertain_gpu_write());
            if !g.is_restricted() {
                Self::apply_thermal_guard(&mut g, force);
                Self::apply_power(&mut g, force);
                Self::apply_fans(&mut g, force);
                if force {
                    if g.cfg.data.speed_optimized {
                        let _ = apply_optimize_speed(g.hw.proc_roots(), g.hw.is_dry_run());
                        g.sys_cache.invalidate_slow();
                    }
                    if g.cfg.data.lights.managed {
                        let lcfg = g.cfg.data.lights.clone();
                        let _ = self.lights.submit(lcfg);
                    }
                }
            }
            self.build_snapshot_locked_opts(&mut g, None, poll_gpu)
        };
        let frame = self.publish_snapshot(state_gen, snap, force);
        (*frame.snap).clone()
    }

    /// Execute a request, publish monotonically, and return the pre-serialized `PublishedFrame`
    /// so `SocketServer` writes `frame.json_line` directly with ZERO double-serialization!
    pub fn handle_request_frame(self: &Arc<Self>, req: Request) -> PublishedFrame {
        if matches!(
            req,
            Request::Ping | Request::GetState | Request::Subscribe { .. }
        ) {
            return self.published_frame();
        }

        let domain = match &req {
            Request::SetFan { .. } | Request::SetAllFans { .. } => "fans",
            Request::SetProfile { .. }
            | Request::SetTempCap { .. }
            | Request::SetPowerField { .. }
            | Request::UncapMaxWatts
            | Request::ResetPowerStock => "power",
            Request::Optimize { .. } => "optimize",
            Request::Light { .. } => "lights",
            _ => "system",
        };

        let (state_gen, snap, restricted_denied) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            if let Some(ref reason) = g.safe_mode_reason {
                let msg = format!(
                    "safe mode active ({reason}); remove {} or reboot without ai_control.safe=1 to enable hardware writes",
                    g.hw.safe_mode_file().display()
                );
                g.last_action_domain = Some(domain.to_string());
                g.last_action_ok = false;
                let (state_gen, snap) = self.build_snapshot_locked(&mut g, Some(msg));
                (state_gen, snap, true)
            } else if let Some(ref reason) = g.recovery_restricted_reason {
                let msg = reason.clone();
                g.last_action_domain = Some(domain.to_string());
                g.last_action_ok = false;
                let (state_gen, snap) = self.build_snapshot_locked(&mut g, Some(msg));
                (state_gen, snap, true)
            } else {
                let err: Option<String> = match req {
                    Request::SetFan {
                        fan,
                        mode,
                        boost_raw,
                        boost_pct,
                        target_rpm,
                    } => {
                        Self::cmd_set_fan(&mut g, fan, mode, boost_raw, boost_pct, target_rpm).err()
                    }
                    Request::SetAllFans {
                        mode,
                        boost_raw,
                        boost_pct,
                        target_rpm,
                    } => {
                        Self::cmd_set_all_fans(&mut g, mode, boost_raw, boost_pct, target_rpm).err()
                    }
                    Request::SetProfile { profile } => Self::cmd_set_profile(&mut g, profile).err(),
                    Request::SetTempCap { max_temp_c } => {
                        Self::cmd_set_temp_cap(&mut g, max_temp_c).err()
                    }
                    Request::SetPowerField { field, value } => {
                        Self::cmd_set_power_field(&mut g, &field, value).err()
                    }
                    Request::UncapMaxWatts => Self::cmd_uncap_max_watts(&mut g).err(),
                    Request::ResetPowerStock => Self::cmd_reset_power_stock(&mut g).err(),
                    Request::Optimize { action } => self.cmd_optimize(&mut g, action).err(),
                    Request::Light { action } => self.cmd_light(&mut g, action).err(),
                    Request::Ping | Request::GetState | Request::Subscribe { .. } => None,
                };
                g.last_action_domain = Some(domain.to_string());
                g.last_action_ok = err.is_none();
                let persist_err = g.cfg.active_error().map(str::to_string);
                if let Some(pe) = persist_err {
                    g.faults.insert("config".into(), pe);
                } else {
                    g.faults.remove("config");
                }
                let (state_gen, snap) = self.build_snapshot_locked(&mut g, err);
                (state_gen, snap, false)
            }
        };

        if restricted_denied {
            let json_line = Arc::new(serialize_frame_line(&snap));
            return PublishedFrame {
                generation: state_gen,
                ver: self.published_frame().ver,
                mutation_seq: self.published_frame().mutation_seq,
                snap: Arc::new(snap),
                json_line,
                built_at: Instant::now(),
            };
        }

        let frame = self.publish_snapshot(state_gen, snap, true);
        self.wake_control_loop();
        frame
    }

    pub fn handle_request(self: &Arc<Self>, req: Request) -> Snapshot {
        (*self.handle_request_frame(req).snap).clone()
    }

    pub(super) fn save_cfg(st: &mut Inner) {
        let _ = st.cfg.save();
        if let Some(e) = st.cfg.active_error() {
            st.faults.insert("config".into(), e.to_string());
        } else {
            st.faults.remove("config");
        }
    }

    #[cfg(test)]
    pub(crate) fn set_watchdog_timeout_for_test(&self, timeout: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.watchdog_timeout = timeout;
    }

    #[cfg(test)]
    pub(crate) fn advance_test_clock(&self, delta: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.test_clock_offset += delta;
    }

    #[cfg(test)]
    pub(crate) fn set_before_publish_hook(&self, hook: Option<PublishHook>) {
        *self
            .before_publish_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(crate) fn serialization_count(&self) -> u64 {
        self.serialization_count.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn telemetry_counters_for_test(&self) -> (u64, u64, u64, usize) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.hw.power_telemetry_sweep_count(),
            g.sys_cache.full_read_count(),
            g.sys_cache.loadavg_read_count(),
            g.hw.nvml_worker_spawn_count(),
        )
    }

    #[cfg(test)]
    pub(crate) fn guard_internal_counters_for_test(&self) -> (bool, bool, u8, u8) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.tier3_since.is_some(),
            g.gpu_tier2_since.is_some(),
            g.cpu_sensor_miss_ticks,
            g.gpu_sensor_miss_ticks,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_guard_internal_counters_for_test(
        &self,
        gpu_tier2: bool,
        cpu_miss: u8,
        gpu_miss: u8,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.gpu_tier2_since = gpu_tier2.then(|| g.now());
        g.cpu_sensor_miss_ticks = cpu_miss;
        g.gpu_sensor_miss_ticks = gpu_miss;
    }

    #[cfg(test)]
    pub(crate) fn gpu_guard_state_for_test(&self) -> (u8, bool, bool, bool) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.gpu_guard_tier,
            g.gpu_thermal_demand_active,
            g.managed_gpu,
            g.pending_gpu_restore,
        )
    }

    #[cfg(test)]
    pub(crate) fn pending_gpu_clamp_for_test(
        &self,
    ) -> (u8, Option<u32>, Option<Instant>, Option<Instant>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.pending_gpu_clamp_tier,
            g.pending_gpu_clamp_target_w,
            g.pending_gpu_clamp_since,
            g.gpu_tier2_since,
        )
    }

    #[cfg(test)]
    pub(crate) fn cpu_tier3_since_for_test(&self) -> Option<Instant> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.tier3_since
    }

    #[cfg(test)]
    pub(crate) fn cpu_guard_tier_for_test(&self) -> u8 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.cpu_guard_tier
    }

    #[cfg(test)]
    pub(crate) fn pending_cpu_restore_for_test(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pending_cpu_restore
    }

    #[cfg(test)]
    pub(crate) fn maint_running_for_test(&self) -> bool {
        self.maint_running.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn trim_running_for_test(&self) -> bool {
        self.trim_running.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn set_fail_maint_spawn_for_test(&self, fail: bool) {
        self.fail_maint_spawn.store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_rapl_readback_overrides_for_test(
        &self,
        pl1_uw: Option<u64>,
        pl2_uw: Option<u64>,
        win_us: Option<u64>,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.hw.rapl_pl_readback_override_uw = (pl1_uw, pl2_uw);
        g.hw.rapl_win_readback_override_us = win_us;
    }
}
