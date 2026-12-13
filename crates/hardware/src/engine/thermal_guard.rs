//! Boot-safe Thermal Guard state machine, unified effective-guard policy (`AC-SEC-4`),
//! CPU-first watchdog evaluation independent of NVML (`AC-SEC-3`), and gradual cool-down
//! profile restoration (`F-4-1`).

use super::{ControlEngine, Inner, SENSOR_LOSS_MAX_TICKS};
use crate::hardware::{
    GPU_PROTECTIVE_CONFIRM_TOLERANCE_W, GpuClampOutcome, GpuClampPersistCtx, GpuManualWriteOutcome,
    GpuStockRestoreOutcome, PendingGpuDispatch, PendingGpuOpKind, is_confirmed_gpu_reduction,
};
use crate::nvml::NvmlSnapshot;
use crate::protocol::{
    BOOT_GRACE_SECS, FanMode, MAX_TEMP_CAP_C, MIN_SAFE_CPU_PL1_W, MIN_SAFE_CPU_PL2_W,
    MIN_SAFE_GPU_LIMIT_W, MIN_SAFE_MAX_PERF_PCT, MIN_SAFE_PL1_WINDOW_US, MIN_TEMP_CAP_C,
    raw_to_pct,
};
use crate::sys_opt::read_uptime_secs;
use std::time::Instant;

/// Truthful record of which CPU Thermal Guard actuators actually succeeded on the latest guard
/// evaluation, preventing `thermal_guard_note` from overstating unapplied protection (`R9-11`).
#[derive(Debug, Default, Clone)]
pub(crate) struct CpuGuardStatus {
    pub pl1_applied_w: Option<u32>,
    pub pl2_applied_w: Option<u32>,
    pub pstate_requested_pct: Option<u8>,
    pub pstate_applied_pct: Option<u8>,
    pub turbo_off_applied: bool,
    pub failed_labels: Vec<&'static str>,
    pub errors: Vec<String>,
}

/// Complete pre-dispatch GPU ownership & obligation snapshot captured before any guard clamp
/// attempt so unchanged writes (`Ok(Unchanged)`) and delayed negative reconciliations restore
/// ALL pre-dispatch state including persisted `gpu_restore_obligation` (`R11-01`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PreDispatchGpuState {
    pub prev_managed: bool,
    pub prev_pending_restore: bool,
    pub prev_obligation: bool,
    pub pre_dispatch_w: u32,
    pub op_kind: PendingGpuOpKind,
}

/// Explicit typed outcome of `try_restore_gpu_after_override` so ordinary cool-down AND
/// sensor-loss paths NEVER discard a confirmed tier-2 clamp or 120s watchdog when restoration is
/// suppressed by a hot recheck or deferred (`R11-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GpuRestoreOutcome {
    VerifiedRestored,
    NotOwned,
    SuppressedThermalDemand,
    DeferredOrFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EffectiveGuardState {
    Inactive,
    DeferredBootGrace { remaining_secs: u64, cap_c: u8 },
    InvalidCap { cap_c: u8 },
    Active { cap_c: u8 },
}

/// Single authoritative guard-activation policy covering Thermal Guard tiers AND
/// `apply_power()`'s `anti_spike_cap` (`AC-SEC-4`).
pub(super) fn effective_guard_state(st: &Inner) -> EffectiveGuardState {
    if st.is_restricted() {
        return EffectiveGuardState::Inactive;
    }
    let Some(cap_u8) = st.cfg.data.power.max_temp_c else {
        return EffectiveGuardState::Inactive;
    };
    if !(MIN_TEMP_CAP_C..=MAX_TEMP_CAP_C).contains(&cap_u8) {
        return EffectiveGuardState::InvalidCap { cap_c: cap_u8 };
    }
    if !st.user_armed_temp_cap {
        // Fail safe when `/proc/uptime` is missing, unreadable, or malformed (`R4-10`):
        // fall back to monotonic elapsed time since daemon start so a persisted guard NEVER
        // bypasses the 90-second boot grace deferral.
        let effective_uptime_secs = read_uptime_secs(st.hw.proc_roots()).unwrap_or_else(|| {
            st.now()
                .saturating_duration_since(st.daemon_started_at)
                .as_secs_f64()
        });
        if effective_uptime_secs < (BOOT_GRACE_SECS as f64) {
            let remaining_secs = ((BOOT_GRACE_SECS as f64) - effective_uptime_secs)
                .ceil()
                .max(1.0) as u64;
            return EffectiveGuardState::DeferredBootGrace {
                remaining_secs,
                cap_c: cap_u8,
            };
        }
    }
    EffectiveGuardState::Active { cap_c: cap_u8 }
}

pub(super) fn effective_guard_cap(st: &Inner) -> Option<u8> {
    match effective_guard_state(st) {
        EffectiveGuardState::Active { cap_c } => Some(cap_c),
        _ => None,
    }
}

/// Check live (fresh) GPU temperature against the active Thermal Guard ceiling right before any
/// potentially upward GPU power write (`SetPowerField`, `UncapMaxWatts`, `ResetPowerStock`,
/// `apply_power`, `try_restore_gpu_after_override`).
///
/// If Thermal Guard is currently active and live GPU temperature already meets/exceeds the guard
/// clamp threshold (`>= cap - 4.0`, or still above the cool-down release threshold `> cap - 7.0`
/// while demand/clamp is active), immediately latch `st.gpu_thermal_demand_active = true` and
/// return `true` so callers refuse/suppress upward GPU writes BEFORE touching NVML or burning
/// the 5-second write cooldown (`R8-01`).
pub(super) fn refresh_live_gpu_thermal_demand(st: &mut Inner) -> bool {
    let Some(cap_u8) = effective_guard_cap(st) else {
        return false;
    };
    let cap = cap_u8 as f32;
    let fresh_snap = st.hw.read_gpu_fresh();
    ControlEngine::sync_gpu_fault(st);
    if let Some(gpu) = fresh_snap.as_ref().and_then(|g| g.temp_c) {
        let hot_now = gpu >= cap - 4.0
            || ((st.gpu_guard_tier > 0 || st.gpu_thermal_demand_active) && gpu > cap - 7.0);
        if hot_now {
            st.gpu_thermal_demand_active = true;
            return true;
        }
    }
    st.gpu_guard_tier > 0 || st.gpu_thermal_demand_active
}

/// Active GPU thermal-guard clamp target (in watts) for live temperature checks, used so manual
/// `SetPowerField("gpu_limit_w", ...)` never burns the 5s write cooldown on a value that
/// `apply_thermal_guard` is about to clamp lower (`R8-01`).
pub(super) fn live_gpu_guard_clamp_target_w(st: &mut Inner) -> Option<u32> {
    let cap = effective_guard_cap(st)? as f32;
    let snap = st.hw.read_gpu();
    let gpu = snap.and_then(|g| g.temp_c);
    if gpu.is_some_and(|t| t >= cap) || st.gpu_guard_tier >= 2 {
        Some(MIN_SAFE_GPU_LIMIT_W)
    } else if gpu.is_some_and(|t| t >= cap - 4.0)
        || st.gpu_guard_tier == 1
        || st.gpu_thermal_demand_active
    {
        Some(95)
    } else {
        None
    }
}

/// Unified Thermal Guard runtime-state reset used by EVERY disarm, uncap, reset,
/// boot-grace, watchdog, and shutdown path.
///
/// Deliberately preserves any unresolved `pending_gpu_clamp_*` / `pending_gpu_clamp_pre_state`
/// record (`R12-01`) AND any unresolved `pending_cpu_restore` obligation (`R15-01`) so delayed
/// GPU reconciliation and failed CPU restoration continue retrying across guard disarm/watchdog!
pub(super) fn reset_guard_runtime_state(st: &mut Inner, clear_note: bool) {
    st.cpu_guard_tier = 0;
    st.gpu_guard_tier = 0;
    st.gpu_thermal_demand_active = false;
    if !st.pending_gpu_restore {
        st.gpu_below_floor_active = false;
    }
    st.guard_fan_floor = 0;
    st.guard_fans_applied = None;
    st.guard_gmode = false;
    st.guard_baseline_pl_applied = false;
    st.tier3_since = None;
    st.gpu_tier2_since = None;
    st.cpu_sensor_miss_ticks = 0;
    st.gpu_sensor_miss_ticks = 0;
    st.last_effective_max_perf_pct = None;
    st.last_cpu_guard_status = CpuGuardStatus::default();
    if clear_note {
        st.thermal_guard_note = None;
    }
}

/// True when our daemon owns/clamped the GPU AND confirmed physical hardware power is in or
/// below the heavy tier-2 / below-floor clamp band (`<= MIN_SAFE_GPU_LIMIT_W + 8W`), OR an
/// active below-floor clamp fault (`gpu_below_floor_active` / `faults["gpu_clamp"]`) is held —
/// independent of whether the logical thermal tier is 1 or 2 (`R13-03`)!
fn is_physically_heavy_or_below_floor_gpu_clamp(st: &Inner, cur_w: Option<u32>) -> bool {
    let heavy_band_max = MIN_SAFE_GPU_LIMIT_W.saturating_add(GPU_PROTECTIVE_CONFIRM_TOLERANCE_W);
    let cur_below_floor = cur_w.is_some_and(|w| w < MIN_SAFE_GPU_LIMIT_W);
    let cur_in_heavy_band = cur_w.is_some_and(|w| w <= heavy_band_max);
    if !st.managed_gpu && st.gpu_guard_tier == 0 && !st.gpu_below_floor_active {
        return false;
    }
    cur_below_floor
        || (cur_in_heavy_band && (st.gpu_guard_tier > 0 || st.gpu_below_floor_active))
        || (cur_w.is_none()
            && (st.gpu_below_floor_active
                || st.gpu_guard_tier >= 2
                || st.faults.contains_key("gpu_clamp")))
}

/// Clear `st.gpu_tier2_since` ONLY when no confirmed heavy or managed below-floor GPU condition
/// persists, independent of `prev_gpu_tier` (`R13-03`, `R16-03`).
fn clear_gpu_watchdog_if_unheld(st: &mut Inner, cur_w: Option<u32>) {
    if !is_physically_heavy_or_below_floor_gpu_clamp(st, cur_w) {
        st.gpu_tier2_since = None;
    }
}

/// Apply all CPU actuators for `tier` (`0..=4`), capturing EVERY write result so failed writes
/// surface in `faults["thermal_guard"]` and `thermal_guard_note` never claims unapplied limits (`R9-11`).
fn apply_cpu_guard_tier(
    st: &mut Inner,
    tier: u8,
    prev_cpu_tier: u8,
    cap_u8: u8,
    force: bool,
) -> CpuGuardStatus {
    let mut status = CpuGuardStatus::default();
    let user_pl1 = st.cfg.data.power.cpu_pl1_w.unwrap_or(st.hw.cpu_pl_max_w());
    let user_pl2 = st.cfg.data.power.cpu_pl2_w.unwrap_or(st.hw.cpu_pl_max_w());
    let gov_choices = st.hw.governor_choices();
    let epp_choices = st.hw.epp_choices();
    let has_powersave = gov_choices.iter().any(|g| g == "powersave");
    let has_balance_power = epp_choices.iter().any(|e| e == "balance_power");

    if tier >= 1 {
        let (pl1_cap, pl2_cap, target_pct, disable_turbo, disable_hwp) = match tier {
            4 => (
                MIN_SAFE_CPU_PL1_W,
                MIN_SAFE_CPU_PL2_W,
                MIN_SAFE_MAX_PERF_PCT,
                true,
                true,
            ),
            3 => (
                user_pl1.clamp(MIN_SAFE_CPU_PL1_W, 35),
                user_pl2.clamp(MIN_SAFE_CPU_PL2_W, 50),
                55,
                true,
                true,
            ),
            2 => (
                user_pl1.clamp(MIN_SAFE_CPU_PL1_W, 42),
                user_pl2.clamp(MIN_SAFE_CPU_PL2_W, 60),
                70,
                true,
                true,
            ),
            _ => (
                user_pl1.clamp(MIN_SAFE_CPU_PL1_W, 50),
                user_pl2.clamp(MIN_SAFE_CPU_PL2_W, 70),
                85,
                false,
                false,
            ),
        };
        status.pstate_requested_pct = Some(target_pct);

        if has_powersave && let Err(e) = st.hw.set_governor("powersave") {
            status.failed_labels.push("Governor");
            status.errors.push(format!("cpu_governor: {e}"));
        }

        match st.hw.set_max_perf_pct(target_pct) {
            Ok(actual) => {
                st.last_effective_max_perf_pct = Some(actual);
                status.pstate_applied_pct = Some(actual);
            }
            Err(e) => {
                st.last_effective_max_perf_pct = None;
                status.failed_labels.push("P-State");
                status.errors.push(format!("max_perf_pct: {e}"));
            }
        }

        if disable_turbo {
            match st.hw.set_turbo_enabled(false) {
                Ok(()) => status.turbo_off_applied = true,
                Err(e) => {
                    status.failed_labels.push("Turbo");
                    status.errors.push(format!("turbo_enabled: {e}"));
                }
            }
        } else if tier == 1 && prev_cpu_tier >= 2 {
            let want_turbo = st
                .cfg
                .data
                .power
                .turbo_enabled
                .or(st.defaults.turbo_enabled)
                .unwrap_or(true);
            if let Err(e) = st.hw.set_turbo_enabled(want_turbo) {
                status.failed_labels.push("Turbo");
                status.errors.push(format!("turbo_enabled: {e}"));
            }
        }

        if disable_hwp
            && st.hw.get_hwp_dynamic_boost().is_some()
            && let Err(e) = st.hw.set_hwp_dynamic_boost(false)
        {
            status.failed_labels.push("HWP");
            status.errors.push(format!("hwp_dynamic_boost: {e}"));
        }

        let has_any_rapl = st.hw.has_rapl_msr() || st.hw.has_rapl_mmio();
        let (allow_msr, allow_mmio, rapl_base_errs) = ControlEngine::ensure_verified_rapl_baseline(
            st,
            true,
            true,
            st.hw.has_cpu_pl1_window_us(),
        );
        if !rapl_base_errs.is_empty() {
            status.errors.extend(rapl_base_errs);
        }

        if st.hw.has_cpu_pl1_window_us() {
            if allow_msr || allow_mmio {
                match st.hw.set_cpu_pl1_window_us_domains(
                    MIN_SAFE_PL1_WINDOW_US,
                    allow_msr,
                    allow_mmio,
                ) {
                    Ok(()) => {
                        if st.hw.last_rapl_any_touched() {
                            st.guard_baseline_pl_applied = true;
                        }
                    }
                    Err(e) => {
                        if st.hw.last_rapl_any_touched() {
                            st.guard_baseline_pl_applied = true;
                        }
                        status.failed_labels.push("PL1-Window");
                        status.errors.push(format!("pl1_window: {e}"));
                    }
                }
            } else {
                status.failed_labels.push("PL1-Window");
            }
        }

        if allow_msr || allow_mmio {
            match st
                .hw
                .set_cpu_pl_watts_domains(0, pl1_cap, allow_msr, allow_mmio)
            {
                Ok(measured_w) => {
                    status.pl1_applied_w = Some(measured_w);
                    st.guard_baseline_pl_applied = true;
                }
                Err(e) => {
                    if st.hw.last_rapl_any_touched() {
                        st.guard_baseline_pl_applied = true;
                    }
                    status.failed_labels.push("PL1");
                    status.errors.push(format!("cpu_pl1: {e}"));
                }
            }

            match st
                .hw
                .set_cpu_pl_watts_domains(1, pl2_cap, allow_msr, allow_mmio)
            {
                Ok(measured_w) => {
                    status.pl2_applied_w = Some(measured_w);
                    st.guard_baseline_pl_applied = true;
                }
                Err(e) => {
                    if st.hw.last_rapl_any_touched() {
                        st.guard_baseline_pl_applied = true;
                    }
                    status.failed_labels.push("PL2");
                    status.errors.push(format!("cpu_pl2: {e}"));
                }
            }
        } else if has_any_rapl {
            status.failed_labels.push("PL1");
            status.failed_labels.push("PL2");
        }

        if has_balance_power && let Err(e) = st.hw.set_epp("balance_power") {
            status.failed_labels.push("EPP");
            status.errors.push(format!("cpu_epp: {e}"));
        }
    } else {
        st.last_effective_max_perf_pct = None;
        // Restore prior CPU baseline when releasing from tier >= 1, retrying a prior failed CPU
        // release (`pending_cpu_restore`), OR crossing above the anti-spike threshold (`<= 75°C ->
        // > 75°C`) at tier 0 (`R13-07`, `R14-02`)!
        if prev_cpu_tier > 0
            || st.pending_cpu_restore
            || (cap_u8 > 75 && st.guard_baseline_pl_applied)
        {
            st.hw.mark_cpu_restore_attempted_this_tick();
            match ControlEngine::restore_guard_released_power(st, false) {
                Ok(()) => {
                    if cap_u8 > 75 {
                        st.guard_baseline_pl_applied = false;
                    }
                }
                Err(e) => {
                    if st.pending_cpu_restore {
                        status.failed_labels.push("Restore");
                        status.errors.push(e);
                    } else if cap_u8 > 75 {
                        st.guard_baseline_pl_applied = false;
                    }
                }
            }
        }
        // Gentle anti-spike shield for ≤ 75°C caps while keeping 100% P-State & turbo.
        if cap_u8 <= 75 {
            let (msr1, msr2) = st.hw.get_cpu_pl_msr();
            let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();
            let cap_pl1 = user_pl1.clamp(MIN_SAFE_CPU_PL1_W, 55);
            let cap_pl2 = user_pl2.clamp(MIN_SAFE_CPU_PL2_W, 75);
            let want_pl1 =
                force || msr1.is_some_and(|w| w > cap_pl1) || mmio1.is_some_and(|w| w > cap_pl1);
            let want_pl2 =
                force || msr2.is_some_and(|w| w > cap_pl2) || mmio2.is_some_and(|w| w > cap_pl2);
            if want_pl1 || want_pl2 {
                let has_any_rapl = st.hw.has_rapl_msr() || st.hw.has_rapl_mmio();
                let (allow_msr, allow_mmio, rapl_base_errs) =
                    ControlEngine::ensure_verified_rapl_baseline(st, want_pl1, want_pl2, false);
                if !rapl_base_errs.is_empty() {
                    status.errors.extend(rapl_base_errs);
                }
                if want_pl1 {
                    if allow_msr || allow_mmio {
                        match st
                            .hw
                            .set_cpu_pl_watts_domains(0, cap_pl1, allow_msr, allow_mmio)
                        {
                            Ok(measured_w) => {
                                status.pl1_applied_w = Some(measured_w);
                                st.guard_baseline_pl_applied = true;
                            }
                            Err(e) => {
                                if st.hw.last_rapl_any_touched() {
                                    st.guard_baseline_pl_applied = true;
                                }
                                status.failed_labels.push("PL1");
                                status.errors.push(format!("cpu_pl1: {e}"));
                            }
                        }
                    } else if has_any_rapl {
                        status.failed_labels.push("PL1");
                    }
                }
                if want_pl2 {
                    if allow_msr || allow_mmio {
                        match st
                            .hw
                            .set_cpu_pl_watts_domains(1, cap_pl2, allow_msr, allow_mmio)
                        {
                            Ok(measured_w) => {
                                status.pl2_applied_w = Some(measured_w);
                                st.guard_baseline_pl_applied = true;
                            }
                            Err(e) => {
                                if st.hw.last_rapl_any_touched() {
                                    st.guard_baseline_pl_applied = true;
                                }
                                status.failed_labels.push("PL2");
                                status.errors.push(format!("cpu_pl2: {e}"));
                            }
                        }
                    } else if has_any_rapl {
                        status.failed_labels.push("PL2");
                    }
                }
            }
        }
    }

    if !status.errors.is_empty() {
        st.faults.insert(
            "thermal_guard".into(),
            format!(
                "CPU guard actuator write failed: {}",
                status.errors.join("; ")
            ),
        );
    } else if st
        .faults
        .get("thermal_guard")
        .is_some_and(|m| m.starts_with("CPU guard actuator write failed:"))
    {
        st.faults.remove("thermal_guard");
    }

    status
}

pub(super) fn restore_profile_if_unpinned(st: &mut Inner, force: bool) -> Result<(), String> {
    let any_manual = st
        .cfg
        .data
        .fans
        .values()
        .any(|f| matches!(f.mode, FanMode::Boost | FanMode::Rpm | FanMode::Max));
    if !any_manual
        && !st.gmode_engaged
        && st.guard_fan_floor == 0
        && st.cfg.data.power.profile.is_none()
        && let Some(ref prof) = st.defaults.profile.clone()
    {
        let res = if force {
            st.hw.set_profile(prof)
        } else {
            st.hw.set_profile_bg(prof)
        };
        if let Err(e) = res {
            return Err(format!("platform_profile: {e}"));
        }
    }
    Ok(())
}

/// Rebuild `st.thermal_guard_note` strictly from confirmed applied CPU/fan/GPU actuators
/// (`R9-11`, `R10-07`). Called after `apply_thermal_guard()` (with fans still pending confirmation
/// as `"requested"`) and again after `apply_fans()` confirms or fails EC fan boost writes!
pub(super) fn refresh_thermal_guard_note(st: &mut Inner) {
    let Some(cap_u8) = effective_guard_cap(st) else {
        return;
    };
    let cpu_status = &st.last_cpu_guard_status;
    st.thermal_guard_note = Some(if st.cpu_guard_tier >= 1 {
        let prefix = match st.cpu_guard_tier {
            4.. => format!("Safe clamp ≤ {cap_u8}°C"),
            3 => format!("Hard clamp ≤ {cap_u8}°C"),
            2 => format!("Holding ≤ {cap_u8}°C"),
            _ => format!("Cooling ≤ {cap_u8}°C"),
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(pl1_w) = cpu_status.pl1_applied_w {
            parts.push(format!("{pl1_w}W"));
        }
        if let Some(actual) = cpu_status.pstate_applied_pct {
            let req = cpu_status.pstate_requested_pct.unwrap_or(actual);
            if actual > req {
                parts.push(format!("P-State pinned {actual}% by OS"));
            } else {
                parts.push(format!("{actual}% P-State"));
            }
        }
        if cpu_status.turbo_off_applied {
            parts.push("Turbo OFF".into());
        }
        let mut failed_labels = cpu_status.failed_labels.clone();
        if st.cpu_guard_tier >= 3 {
            match st.guard_fans_applied {
                Some(true) => parts.push("Max Fans".into()),
                Some(false) => failed_labels.push("Fans"),
                None => parts.push("Max Fans requested".into()),
            }
        } else if st.cpu_guard_tier == 1 {
            match st.guard_fans_applied {
                Some(true) => parts.push("Fans ramped".into()),
                Some(false) => failed_labels.push("Fans"),
                None => parts.push("Fans requested".into()),
            }
        }
        if !failed_labels.is_empty() {
            parts.push(format!("{} write failed", failed_labels.join("/")));
        }
        if st.faults.contains_key("gpu_clamp") {
            parts.push("GPU out-of-bounds clamp".into());
        }
        format!("{prefix} ({})", parts.join(" · "))
    } else if st.gpu_guard_tier > 0 || st.gpu_below_floor_active {
        if let Some(clamp_fault) = st.faults.get("gpu_clamp") {
            format!("GPU clamp fault ≤ {cap_u8}°C ({clamp_fault})")
        } else {
            format!("GPU clamped ≤ {cap_u8}°C (≥ {MIN_SAFE_GPU_LIMIT_W}W)")
        }
    } else if st.guard_fan_floor > 0 {
        let pct = raw_to_pct(st.guard_fan_floor);
        match st.guard_fans_applied {
            Some(true) => format!("Pre-cooling ≤ {cap_u8}°C (fan floor {pct}%)"),
            Some(false) => {
                format!("Pre-cooling ≤ {cap_u8}°C (fan floor {pct}% · Fans write failed)")
            }
            None => format!("Pre-cooling ≤ {cap_u8}°C (fan floor {pct}% requested)"),
        }
    } else if !cpu_status.failed_labels.is_empty() {
        format!(
            "Armed ≤ {cap_u8}°C ({} write failed)",
            cpu_status.failed_labels.join("/")
        )
    } else {
        format!("Armed ≤ {cap_u8}°C (boot-safe · ≥ {MIN_SAFE_CPU_PL1_W}W floor)")
    });
}

fn clear_pending_gpu_clamp(st: &mut Inner) {
    st.pending_gpu_clamp_tier = 0;
    st.pending_gpu_clamp_target_w = None;
    st.pending_gpu_clamp_pre_state = None;
    st.pending_gpu_clamp_since = None;
}

/// Roll back ALL GPU ownership fields (`managed_gpu`, `pending_gpu_restore`, persisted
/// `pending_gpu_dispatch`, and persisted `gpu_restore_obligation`) to their captured pre-dispatch
/// snapshot whenever synchronous `Unchanged` or delayed negative reconciliation proves hardware
/// was NOT modified (`R11-01`, `R13-01`).
fn rollback_untouched_gpu_state(st: &mut Inner, snap: PreDispatchGpuState) {
    st.managed_gpu = snap.prev_managed;
    st.pending_gpu_restore = snap.prev_pending_restore;
    let target_obligation = snap.prev_obligation || st.managed_gpu || st.pending_gpu_restore;
    if let Err(e) = st
        .hw
        .set_pending_gpu_dispatch(None, Some(target_obligation))
    {
        st.faults.insert(
            "boot_defaults".into(),
            format!("failed to clear GPU restoration obligation after unchanged write: {e}"),
        );
    } else if st
        .faults
        .get("boot_defaults")
        .is_some_and(|m| m.starts_with("failed to clear GPU restoration obligation"))
    {
        st.faults.remove("boot_defaults");
    }
    if !target_obligation
        && st
            .faults
            .get("restore")
            .is_some_and(|m| m.contains("gpu_limit_w:") && !m.contains("; "))
    {
        st.faults.remove("restore");
    }
}

/// Reconcile any unresolved delayed/uncertain GPU guard clamp against fresh non-stalled
/// `management_limit_w` telemetry — invoked on EVERY tick (including after guard disarm), before
/// `try_restore_gpu_after_override()`, and before `restore_on_shutdown()` (`R8-01`, `R9-01`,
/// `R10-01`, `R10-02`, `R11-01`, `R12-01`).
///
/// - If NVML is still stalled, stale, suspended, or missing live `management_limit_w`: preserves
///   `pending_gpu_clamp_*` and `pending_gpu_clamp_pre_state` intact until definitive reconciliation.
/// - If fresh telemetry confirms hardware WAS reduced (`cur_w < pre_w`): retains `managed_gpu = true`
///   and `pending_gpu_restore = true`, exits backoff/uncertainty so stock restoration or guard
///   promotion proceeds immediately, and when `guard_armed` promotes `gpu_guard_tier` and preserves
///   `gpu_tier2_since` from the original dispatch timestamp.
/// - If fresh telemetry confirms hardware was NOT reduced (`cur_w >= pre_w`): rolls back ALL
///   pre-dispatch ownership fields (`managed_gpu`, `pending_gpu_restore`, and persisted
///   `gpu_restore_obligation`) so untouched external GPU limits are NEVER raised to stock!
pub(super) fn reconcile_pending_gpu_clamp(
    st: &mut Inner,
    now: Instant,
    guard_armed: bool,
) -> Option<NvmlSnapshot> {
    if st.pending_gpu_clamp_tier == 0 && st.pending_gpu_clamp_pre_state.is_none() {
        return None;
    }
    let gpu_snap = st.hw.read_gpu_fresh();
    ControlEngine::sync_gpu_fault(st);
    if !st.hw.is_gpu_stalled()
        && !st.hw.is_gpu_telemetry_stale()
        && let Some(target_w) = st.pending_gpu_clamp_target_w
        && let Some(cur_w) = gpu_snap.as_ref().and_then(|g| g.management_limit_w)
    {
        let pre_state = st.pending_gpu_clamp_pre_state;
        let pre_w = pre_state.map_or(u32::MAX, |s| s.pre_dispatch_w);
        let untouched = pre_state.is_some_and(|s| {
            PendingGpuDispatch {
                pre_dispatch_w: s.pre_dispatch_w,
                prev_managed: s.prev_managed,
                prev_pending_restore: s.prev_pending_restore,
                prev_obligation: s.prev_obligation,
                target_w,
                tier: st.pending_gpu_clamp_tier,
                op_kind: s.op_kind,
            }
            .is_confirmed_untouched(cur_w)
        });
        if !untouched {
            st.managed_gpu = true;
            st.pending_gpu_restore = true;
            st.hw.confirm_reconciled_gpu_clamp();
            let _ = st.hw.set_pending_gpu_dispatch(None, Some(true));
            if cur_w < MIN_SAFE_GPU_LIMIT_W {
                st.gpu_below_floor_active = true;
            }
            if guard_armed && st.pending_gpu_clamp_tier > 0 {
                let promoted_tier = st.gpu_guard_tier.max(st.pending_gpu_clamp_tier);
                let dispatch_since = st.pending_gpu_clamp_since.unwrap_or(now);
                st.gpu_guard_tier = promoted_tier;
                if promoted_tier >= 2
                    || cur_w
                        <= MIN_SAFE_GPU_LIMIT_W.saturating_add(GPU_PROTECTIVE_CONFIRM_TOLERANCE_W)
                {
                    st.gpu_tier2_since = Some(match st.gpu_tier2_since {
                        Some(existing) if existing < dispatch_since => existing,
                        _ => dispatch_since,
                    });
                }
                if cur_w < MIN_SAFE_GPU_LIMIT_W {
                    st.faults.insert(
                        "gpu_clamp".into(),
                        format!(
                            "GPU clamp landed below safe floor ({cur_w}W < {MIN_SAFE_GPU_LIMIT_W}W); retaining stock restoration obligation"
                        ),
                    );
                } else if is_confirmed_gpu_reduction(pre_w, target_w, cur_w) {
                    st.gpu_below_floor_active = false;
                    st.faults.remove("gpu_clamp");
                    if st
                        .faults
                        .get("restore")
                        .is_some_and(|m| m.contains("gpu_limit_w:") && !m.contains("; "))
                    {
                        st.faults.remove("restore");
                    }
                }
            } else if cur_w < MIN_SAFE_GPU_LIMIT_W {
                if guard_armed {
                    st.gpu_tier2_since.get_or_insert(now);
                }
                st.faults.insert(
                    "gpu_clamp".into(),
                    format!(
                        "GPU clamp landed below safe floor ({cur_w}W < {MIN_SAFE_GPU_LIMIT_W}W); restoring stock default"
                    ),
                );
            }
        } else {
            st.hw.clear_uncertain_gpu_write();
            if let Some(snap) = pre_state {
                rollback_untouched_gpu_state(st, snap);
            }
        }
        clear_pending_gpu_clamp(st);
    }
    gpu_snap
}

/// Unified GPU clamp release helper used by BOTH ordinary cool-down (`next_gpu == 0`) AND
/// GPU sensor-loss (`R10-02`, `R11-02`, `R12-01`): never drops confirmed `gpu_guard_tier` or
/// original `gpu_tier2_since` unless stock/override restoration returns `VerifiedRestored` or
/// `NotOwned`, and never discards unresolved `pending_gpu_clamp_*` state on deferred errors!
fn release_gpu_clamp_with_restore(st: &mut Inner) {
    let saved_tier = st.gpu_guard_tier;
    let saved_tier2_since = st.gpu_tier2_since;
    let saved_demand = st.gpu_thermal_demand_active;
    let had_pending_clamp =
        st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some();
    let gpu_was_clamped = saved_tier > 0 || had_pending_clamp;

    st.gpu_thermal_demand_active = false;
    st.gpu_guard_tier = 0;
    st.gpu_tier2_since = None;

    match ControlEngine::try_restore_gpu_after_override(st, gpu_was_clamped) {
        GpuRestoreOutcome::VerifiedRestored | GpuRestoreOutcome::NotOwned => {
            clear_pending_gpu_clamp(st);
            if st
                .faults
                .get("restore")
                .is_some_and(|m| m.contains("gpu_limit_w:") && !m.contains("; "))
            {
                st.faults.remove("restore");
            }
        }
        GpuRestoreOutcome::SuppressedThermalDemand => {
            // Fresh live GPU probe detected GPU is STILL overheated (`R11-02`): preserve confirmed
            // clamp tier, original 120s watchdog timestamp, and active thermal demand!
            st.gpu_guard_tier = saved_tier;
            st.gpu_tier2_since = saved_tier2_since;
            st.gpu_thermal_demand_active = true;
        }
        GpuRestoreOutcome::DeferredOrFailed(e) => {
            st.gpu_guard_tier = saved_tier;
            st.gpu_tier2_since = saved_tier2_since;
            st.gpu_thermal_demand_active = saved_demand;
            st.faults.insert(
                "restore".into(),
                format!("incomplete hardware restoration: {e}"),
            );
        }
    }
}

impl ControlEngine {
    pub(super) fn auto_release_guard(st: &mut Inner, msg: String) {
        eprintln!("[ai-controld] warning: {msg}");
        let now = st.now();
        let _ = reconcile_pending_gpu_clamp(st, now, false);
        let gpu_was_clamped = st.gpu_guard_tier > 0
            || st.pending_gpu_clamp_tier > 0
            || st.pending_gpu_clamp_pre_state.is_some()
            || st.pending_gpu_restore
            || st.hw.has_uncertain_gpu_write();
        st.cfg.data.power.max_temp_c = None;
        st.cfg.data.power.max_temp_boot_id = None;
        st.user_armed_temp_cap = false;
        reset_guard_runtime_state(st, false);
        st.hw.mark_cpu_restore_attempted_this_tick();
        if let Err(re) = Self::restore_guard_released_power(st, gpu_was_clamped) {
            eprintln!("[ai-controld] warning during guard auto-release restore: {re}");
        }
        Self::save_cfg(st);
        st.faults.insert("thermal_guard".into(), msg.clone());
        st.thermal_guard_note = Some(msg.clone());
        st.last_action_note = Some(msg);
    }

    /// Boot-safe closed-loop software Thermal Guard enforcing `max_temp_c` (`60..=95°C`) even when
    /// Dell BIOS locks Intel TCC.
    ///
    /// Evaluates CPU sensor-loss fail-safe, CPU tiers, and the 120s CPU sustained-clamp watchdog
    /// BEFORE any NVML query, then queries GPU telemetry through the bounded `NvmlWorker` so a
    /// wedged NVIDIA driver can NEVER delay CPU recovery or fan safety (`AC-SEC-3`).
    pub(super) fn apply_thermal_guard(st: &mut Inner, force: bool) {
        let now = st.now();
        let cap_u8 = match effective_guard_state(st) {
            EffectiveGuardState::Inactive => {
                // Reconcile any unresolved delayed GPU clamp EVEN WHEN DISARMED (`R12-01`, `R15-03`)
                // so untouched external limits roll back cleanly and late modifications restore stock!
                let _ = reconcile_pending_gpu_clamp(st, now, false);
                let has_pending_gpu =
                    st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some();
                let gpu_was_clamped = st.gpu_guard_tier > 0
                    || has_pending_gpu
                    || (st.hw.has_uncertain_gpu_write() && !st.pending_gpu_restore);
                let was_active = st.cpu_guard_tier > 0
                    || gpu_was_clamped
                    || st.gpu_thermal_demand_active
                    || st.guard_fan_floor > 0
                    || st.guard_gmode
                    || st.guard_baseline_pl_applied;
                reset_guard_runtime_state(st, !st.faults.contains_key("thermal_guard"));
                if was_active {
                    st.hw.mark_cpu_restore_attempted_this_tick();
                    let _ = Self::restore_guard_released_power(st, gpu_was_clamped);
                } else if st.pending_cpu_restore && !st.hw.cpu_restore_attempted_this_tick() {
                    // Retry unresolved post-disarm CPU restoration on subsequent inactive ticks
                    // until physical readback confirms stock (`R15-01`).
                    st.hw.mark_cpu_restore_attempted_this_tick();
                    let _ = Self::restore_guard_released_power(st, false);
                }
                return;
            }
            EffectiveGuardState::InvalidCap { cap_c } => {
                Self::auto_release_guard(
                    st,
                    format!(
                        "Cleared unsafe Thermal Guard cap ({cap_c}°C; minimum allowed is {MIN_TEMP_CAP_C}°C)"
                    ),
                );
                return;
            }
            EffectiveGuardState::DeferredBootGrace {
                remaining_secs,
                cap_c,
            } => {
                let _ = reconcile_pending_gpu_clamp(st, now, false);
                let has_pending_gpu =
                    st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some();
                let gpu_was_clamped =
                    st.gpu_guard_tier > 0 || has_pending_gpu || st.hw.has_uncertain_gpu_write();
                let was_active = st.cpu_guard_tier > 0
                    || gpu_was_clamped
                    || st.gpu_thermal_demand_active
                    || st.guard_fan_floor > 0
                    || st.guard_gmode
                    || st.guard_baseline_pl_applied;
                reset_guard_runtime_state(st, false);
                if was_active {
                    st.hw.mark_cpu_restore_attempted_this_tick();
                    let _ = Self::restore_guard_released_power(st, gpu_was_clamped);
                } else if st.pending_cpu_restore && !st.hw.cpu_restore_attempted_this_tick() {
                    st.hw.mark_cpu_restore_attempted_this_tick();
                    let _ = Self::restore_guard_released_power(st, false);
                }
                st.thermal_guard_note = Some(format!(
                    "Boot grace ({remaining_secs}s left) — ≤ {cap_c}°C deferred until boot settles"
                ));
                return;
            }
            EffectiveGuardState::Active { cap_c } => cap_c,
        };

        let cap = cap_u8 as f32;
        let prev_guard_fan_floor = st.guard_fan_floor;
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();

        // 1. CPU fail-safe sensor-loss & sustained-clamp watchdog + CPU power tiers FIRST,
        //    strictly independent of GPU/NVML completion (`AC-SEC-3`).
        if cpu_temp_c.is_none() {
            if st.cpu_guard_tier > 0
                || st.guard_baseline_pl_applied
                || st.pending_cpu_restore
                || st.tier3_since.is_some()
            {
                st.cpu_sensor_miss_ticks = st.cpu_sensor_miss_ticks.saturating_add(1);
                let watchdog_expired = st
                    .tier3_since
                    .is_some_and(|s| now.saturating_duration_since(s) >= st.watchdog_timeout);
                if st.cpu_sensor_miss_ticks >= SENSOR_LOSS_MAX_TICKS || watchdog_expired {
                    Self::auto_release_guard(
                        st,
                        format!(
                            "Auto-released ≤ {cap_u8}°C Thermal Guard: CPU temperature sensor read failed"
                        ),
                    );
                    return;
                }
            }
        } else {
            st.cpu_sensor_miss_ticks = 0;
        }

        let prev_cpu_tier = st.cpu_guard_tier;
        if let Some(cpu) = cpu_temp_c {
            let next_tier = if cpu >= cap + 4.0 {
                4
            } else if cpu >= cap {
                if prev_cpu_tier == 4 && cpu > cap + 1.5 {
                    4
                } else {
                    3
                }
            } else if cpu >= cap - 3.0 {
                if prev_cpu_tier >= 3 && cpu > cap - 3.0 {
                    3
                } else {
                    2
                }
            } else if cpu >= cap - 6.0 {
                if prev_cpu_tier >= 3 && cpu > cap - 3.0 {
                    3
                } else if prev_cpu_tier >= 2 && cpu > cap - 5.5 {
                    2
                } else {
                    1
                }
            } else if cpu > cap - 8.0 {
                if prev_cpu_tier >= 2 && cpu > cap - 5.5 {
                    2
                } else if prev_cpu_tier >= 1 {
                    1
                } else {
                    0
                }
            } else {
                0
            };

            // Sustained heavy-clamp auto-release watchdog (runs BEFORE any NVML call!).
            // Evaluate EVERY existing `tier3_since` deadline on EVERY tick until physical release
            // or tier lift is verified without actuator/restoration errors (`R13-02`, `R14-02`).
            if next_tier >= 3 || st.tier3_since.is_some() {
                if let Some(started) = st.tier3_since
                    && now.saturating_duration_since(started) >= st.watchdog_timeout
                {
                    let secs = st.watchdog_timeout.as_secs().max(1);
                    Self::auto_release_guard(
                        st,
                        format!(
                            "Auto-released ≤ {cap_u8}°C Thermal Guard after {secs}s of sustained heavy clamping to keep system responsive"
                        ),
                    );
                    return;
                }
                if next_tier >= 3 {
                    st.tier3_since.get_or_insert(now);
                }
            }

            st.cpu_guard_tier = next_tier;
            let cpu_status = apply_cpu_guard_tier(st, next_tier, prev_cpu_tier, cap_u8, force);
            let cpu_release_failed = st.pending_cpu_restore
                || (next_tier > 0
                    && (!cpu_status.failed_labels.is_empty() || !cpu_status.errors.is_empty()));
            if next_tier < 3 && !cpu_release_failed {
                st.tier3_since = None;
            }
            st.last_cpu_guard_status = cpu_status;
        }

        // 2. Bounded GPU telemetry read via isolated `NvmlWorker` (never blocks CPU watchdog!)
        // Reconcile any delayed/uncertain GPU clamp FIRST so late hardware completion is promoted
        // and watchdog-tracked BEFORE `probe_gpu_writable()` and BEFORE watchdog evaluation (`R8-01`, `R12-01`).
        let gpu_snap = if st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some()
        {
            reconcile_pending_gpu_clamp(st, now, true)
        } else {
            let snap = st.hw.read_gpu();
            Self::sync_gpu_fault(st);
            snap
        };
        let _ = Self::backfill_gpu_default_w(st, gpu_snap.as_ref());
        // Always surface `gpu_below_floor_active` AND `faults["gpu_clamp"]` whenever an owned GPU
        // clamp is observed below `MIN_SAFE_GPU_LIMIT_W` (`< 80W`), and preserve/arm the watchdog
        // without issuing upward hot writes (`R15-06`).
        if (st.managed_gpu || st.gpu_guard_tier > 0)
            && let Some(cur_w) = gpu_snap.as_ref().and_then(|g| g.management_limit_w)
            && cur_w < MIN_SAFE_GPU_LIMIT_W
        {
            st.gpu_below_floor_active = true;
            st.pending_gpu_restore = true;
            st.gpu_tier2_since.get_or_insert(now);
            st.faults.insert(
                "gpu_clamp".into(),
                format!(
                    "GPU clamp observed below safe floor ({cur_w}W < {MIN_SAFE_GPU_LIMIT_W}W); retaining stock restoration obligation"
                ),
            );
        }
        let gpu_temp_c = gpu_snap.as_ref().and_then(|g| g.temp_c);

        // Centralized 120s GPU sustained-clamp watchdog (`R12-02`, `R13-03`): evaluated on EVERY
        // active tick right after pending-clamp reconciliation — BEFORE branching on `gpu_temp_c`
        // so continuous missing GPU telemetry OR physical below-floor clamping at logical tier 1
        // still auto-releases on schedule while preserving `pending_gpu_restore` & disk obligation!
        if (st.gpu_guard_tier > 0 || st.gpu_below_floor_active)
            && let Some(started) = st.gpu_tier2_since
            && now.saturating_duration_since(started) >= st.watchdog_timeout
        {
            let secs = st.watchdog_timeout.as_secs().max(1);
            Self::auto_release_guard(
                st,
                format!(
                    "Auto-released ≤ {cap_u8}°C Thermal Guard after {secs}s of sustained GPU clamping"
                ),
            );
            return;
        }

        // 3. Continuous proactive fan floor (CPU + fresh GPU temp)
        let hot = match (cpu_temp_c, gpu_temp_c) {
            (Some(c), Some(g)) => Some(c.max(g)),
            (c, g) => c.or(g),
        };
        if let Some(t) = hot {
            if t >= cap - 2.0 {
                st.guard_fan_floor = 255;
                st.guard_gmode = st.hw.gmode_ready();
            } else if t >= cap - 8.0 {
                let frac = ((t - (cap - 8.0)) / 6.0).clamp(0.0, 1.0);
                st.guard_fan_floor = (120.0 + frac * (255.0 - 120.0)).round() as u8;
                st.guard_gmode = st.guard_gmode && st.hw.gmode_ready() && t > cap - 5.0;
            } else if st.guard_fan_floor > 0 && t > cap - 11.0 {
                st.guard_fan_floor = 80;
                st.guard_gmode = false;
            } else {
                st.guard_fan_floor = 0;
                st.guard_gmode = false;
            }
        }
        if st.cpu_guard_tier >= 3 {
            st.guard_fan_floor = 255;
            st.guard_gmode = st.hw.gmode_ready();
        }

        // 4. GPU Power thermal clamping (NVML, safe floor ≥ 80W, sensor-loss & watchdog)
        let prev_gpu_tier = st.gpu_guard_tier;
        let prev_gpu_demand = st.gpu_thermal_demand_active;
        if let Some(gpu) = gpu_temp_c {
            st.gpu_sensor_miss_ticks = 0;
            let next_gpu = if gpu >= cap {
                2
            } else if gpu >= cap - 4.0 {
                if prev_gpu_tier == 2 && gpu > cap - 3.5 {
                    2
                } else {
                    1
                }
            } else if gpu <= cap - 7.0 {
                0
            } else if prev_gpu_tier > 0 {
                prev_gpu_tier
            } else if prev_gpu_demand {
                1
            } else {
                0
            };

            if next_gpu == 2 {
                // Always engage maximum fan cooling on GPU over-temperature even if GPU power
                // clamping is skipped (e.g., sub-floor GPU or already below clamp target) (`R6-02`).
                st.guard_fan_floor = 255;
                st.guard_gmode = st.hw.gmode_ready();
            }

            if next_gpu > 0 {
                // Track active GPU thermal demand independently from `gpu_guard_tier` and clamp
                // write outcomes so cooldowns, transient NVML errors, or failed writability probes
                // NEVER drop an active clamp, reset the 120s watchdog, or trigger upward
                // restoration while the GPU remains overheated (`R7-01`).
                st.gpu_thermal_demand_active = true;

                // Do NOT clear `gpu_tier2_since` on `next_gpu == 1` BEFORE `probe_gpu_writable()`
                // confirms hardware is actually out of the tier-2 clamp band (`R12-02`)!
                if next_gpu == 2 && prev_gpu_tier > 0 {
                    let started = *st.gpu_tier2_since.get_or_insert(now);
                    if now.saturating_duration_since(started) >= st.watchdog_timeout {
                        let secs = st.watchdog_timeout.as_secs().max(1);
                        Self::auto_release_guard(
                            st,
                            format!(
                                "Auto-released ≤ {cap_u8}°C Thermal Guard after {secs}s of sustained GPU clamping"
                            ),
                        );
                        return;
                    }
                }

                if st.hw.probe_gpu_writable() {
                    let target_w = if next_gpu == 2 {
                        MIN_SAFE_GPU_LIMIT_W
                    } else {
                        95
                    };
                    let user_gpu = st.cfg.data.power.gpu_limit_w.unwrap_or(target_w);
                    let hw_min = gpu_snap
                        .as_ref()
                        .and_then(|g| g.min_w)
                        .filter(|&mn| mn > 0)
                        .unwrap_or(MIN_SAFE_GPU_LIMIT_W);
                    let effective_floor = hw_min.max(MIN_SAFE_GPU_LIMIT_W);
                    let clamp_w = user_gpu.min(target_w).max(effective_floor);
                    let cur_mgmt_w = gpu_snap.as_ref().and_then(|g| g.management_limit_w);
                    let max_ok = gpu_snap
                        .as_ref()
                        .and_then(|g| g.max_w)
                        .is_some_and(|mx| mx >= MIN_SAFE_GPU_LIMIT_W);

                    // Automatic thermal intervention MUST ONLY lower an existing verified
                    // `management_limit_w` — NEVER write a clamp target `>= cur_mgmt_w` (even with
                    // `force == true`) and NEVER claim a GPU clamp when no lowering occurred (`R6-02`).
                    if let Some(cur_w) = cur_mgmt_w {
                        // Use unified `GPU_PROTECTIVE_CONFIRM_TOLERANCE_W` (`8W`) so a converged
                        // reduction (e.g. `150W -> 82W` against `80W` target) is held cleanly
                        // without thrashing while `95W -> 80W` tier escalation still fires (`R10-02`).
                        let already_held_by_guard = prev_gpu_tier > 0
                            && cur_w <= clamp_w.saturating_add(GPU_PROTECTIVE_CONFIRM_TOLERANCE_W);
                        let can_lower = max_ok && cur_w > clamp_w;

                        if (!can_lower && !already_held_by_guard)
                            || Self::ensure_verified_gpu_default_w(st, gpu_snap.as_ref()).is_err()
                        {
                            // Preserve any previously established clamp tier while overheated; if
                            // never clamped (`prev == 0`), do not claim a clamp, but NEVER clear
                            // `gpu_tier2_since` while a managed below-floor condition persists
                            // (`R6-02`, `R7-01`, `R16-03`).
                            st.gpu_guard_tier = prev_gpu_tier;
                            if prev_gpu_tier == 0 {
                                clear_gpu_watchdog_if_unheld(st, Some(cur_w));
                            }
                        } else {
                            let has_unresolved_dispatch = st.pending_gpu_clamp_tier > 0
                                || st.pending_gpu_clamp_pre_state.is_some()
                                || st.hw.load_pending_gpu_dispatch().is_some();
                            let need_write = can_lower
                                && !already_held_by_guard
                                && !has_unresolved_dispatch
                                && (cur_w > clamp_w + 2 || force);
                            if need_write {
                                // Capture pre-dispatch ownership snapshot; `clamp_gpu_power_limit_w`
                                // will atomically persist `PendingGpuDispatch` using the
                                // AUTHORITATIVE FRESH live `management_limit_w` and normalized
                                // `target_w` immediately BEFORE queueing the modifying NVML write
                                // (never a stale 1s cached sample!) (`R4-04`, `R11-01`, `R14-01`).
                                let pre_snap = PreDispatchGpuState {
                                    prev_managed: st.managed_gpu,
                                    prev_pending_restore: st.pending_gpu_restore,
                                    prev_obligation: st.hw.load_gpu_restore_obligation(),
                                    pre_dispatch_w: cur_w,
                                    op_kind: PendingGpuOpKind::LowerOnly,
                                };
                                let hw_max =
                                    gpu_snap.as_ref().and_then(|g| g.max_w).unwrap_or(clamp_w);
                                let normalized_target_w =
                                    clamp_w.clamp(effective_floor, hw_max.max(effective_floor));
                                let persist_ctx = GpuClampPersistCtx {
                                    prev_managed: pre_snap.prev_managed,
                                    prev_pending_restore: pre_snap.prev_pending_restore,
                                    prev_obligation: pre_snap.prev_obligation,
                                    tier: next_gpu,
                                    persist_pending_record: st.pending_gpu_clamp_tier == 0
                                        && st.pending_gpu_clamp_pre_state.is_none(),
                                    op_kind: PendingGpuOpKind::LowerOnly,
                                };
                                st.managed_gpu = true;
                                match st.hw.clamp_gpu_power_limit_w(clamp_w, Some(persist_ctx)) {
                                    Ok(GpuClampOutcome::Applied(actual_w)) => {
                                        st.gpu_guard_tier = next_gpu;
                                        st.pending_gpu_restore = false;
                                        st.gpu_below_floor_active = false;
                                        st.faults.remove("gpu_clamp");
                                        clear_pending_gpu_clamp(st);
                                        let _ = st.hw.set_pending_gpu_dispatch(None, Some(true));
                                        if next_gpu == 2
                                            || is_physically_heavy_or_below_floor_gpu_clamp(
                                                st,
                                                Some(actual_w),
                                            )
                                        {
                                            st.gpu_tier2_since.get_or_insert(now);
                                        } else {
                                            st.gpu_tier2_since = None;
                                        }
                                    }
                                    Ok(GpuClampOutcome::AppliedOutOfBand(actual_w)) => {
                                        // Hardware WAS modified outside safe protective bounds
                                        // (e.g. `150W -> 79W < MIN_SAFE_GPU_LIMIT_W`): NEVER roll
                                        // back ownership or persisted obligation (`R12-01`, `R13-03`)!
                                        st.managed_gpu = true;
                                        st.pending_gpu_restore = true;
                                        if actual_w < MIN_SAFE_GPU_LIMIT_W {
                                            st.gpu_below_floor_active = true;
                                        }
                                        clear_pending_gpu_clamp(st);
                                        let _ = st.hw.set_pending_gpu_dispatch(None, Some(true));
                                        st.gpu_guard_tier = prev_gpu_tier.max(next_gpu);
                                        if next_gpu == 2
                                            || is_physically_heavy_or_below_floor_gpu_clamp(
                                                st,
                                                Some(actual_w),
                                            )
                                        {
                                            st.gpu_tier2_since.get_or_insert(now);
                                        }
                                        st.faults.insert(
                                            "gpu_clamp".into(),
                                            format!(
                                                "GPU clamp landed out of safe bounds ({actual_w}W; floor {MIN_SAFE_GPU_LIMIT_W}W); retaining stock restoration obligation"
                                            ),
                                        );
                                    }
                                    Ok(GpuClampOutcome::Unchanged(actual_w)) => {
                                        // Hardware confirmed genuinely unchanged (`R9-02`, `R11-01`, `R12-01`):
                                        // roll back ALL pre-dispatch state including persisted
                                        // `pending_gpu_dispatch` and `gpu_restore_obligation`!
                                        rollback_untouched_gpu_state(st, pre_snap);
                                        if prev_gpu_tier > 0 || st.gpu_below_floor_active {
                                            let heavy_phys =
                                                is_physically_heavy_or_below_floor_gpu_clamp(
                                                    st,
                                                    Some(actual_w),
                                                );
                                            st.gpu_guard_tier = if prev_gpu_tier >= 2 && heavy_phys
                                            {
                                                prev_gpu_tier
                                            } else {
                                                next_gpu
                                            };
                                            if heavy_phys || st.gpu_guard_tier >= 2 {
                                                st.gpu_tier2_since.get_or_insert(now);
                                            } else {
                                                st.gpu_below_floor_active = false;
                                                st.gpu_tier2_since = None;
                                            }
                                        } else {
                                            st.gpu_guard_tier = 0;
                                            clear_gpu_watchdog_if_unheld(st, Some(actual_w));
                                        }
                                    }
                                    Err(err_msg) => {
                                        Self::sync_gpu_fault(st);
                                        if err_msg
                                            .contains("failed to persist pending GPU dispatch")
                                        {
                                            st.faults.insert("boot_defaults".into(), err_msg);
                                        }
                                        let uncertain = st.hw.has_uncertain_gpu_write()
                                            || st.hw.last_gpu_write_touched_hw();
                                        if !uncertain {
                                            rollback_untouched_gpu_state(st, pre_snap);
                                        } else {
                                            // Retain delayed/uncertain clamp state both in memory
                                            // AND on disk (`pending_gpu_dispatch`) with the fresh
                                            // pre-write limit (`last_gpu_pre_write_w`), exact
                                            // hardware-normalized target, and earliest timestamp
                                            // (`R8-01`, `R9-01`, `R10-01`, `R13-01`, `R14-01`).
                                            let dispatched_target_w = st
                                                .hw
                                                .last_dispatched_gpu_target_w()
                                                .unwrap_or(normalized_target_w);
                                            let pre_dispatch_w =
                                                st.hw.last_gpu_pre_write_w().unwrap_or(cur_w);
                                            if st.pending_gpu_clamp_tier == 0
                                                && st.pending_gpu_clamp_pre_state.is_none()
                                            {
                                                let mut stored = pre_snap;
                                                stored.pre_dispatch_w = pre_dispatch_w;
                                                st.pending_gpu_clamp_pre_state = Some(stored);
                                            }
                                            if st.pending_gpu_clamp_tier != next_gpu {
                                                st.pending_gpu_clamp_since = Some(now);
                                            } else {
                                                st.pending_gpu_clamp_since.get_or_insert(now);
                                            }
                                            st.pending_gpu_clamp_tier =
                                                st.pending_gpu_clamp_tier.max(next_gpu);
                                            st.pending_gpu_clamp_target_w = Some(
                                                st.pending_gpu_clamp_target_w
                                                    .map_or(dispatched_target_w, |prev_w| {
                                                        prev_w.min(dispatched_target_w)
                                                    }),
                                            );
                                            if let Some(stored) = st.pending_gpu_clamp_pre_state {
                                                let _ = st.hw.set_pending_gpu_dispatch(
                                                    Some(PendingGpuDispatch {
                                                        pre_dispatch_w: stored.pre_dispatch_w,
                                                        prev_managed: stored.prev_managed,
                                                        prev_pending_restore: stored
                                                            .prev_pending_restore,
                                                        prev_obligation: stored.prev_obligation,
                                                        target_w: st
                                                            .pending_gpu_clamp_target_w
                                                            .unwrap_or(dispatched_target_w),
                                                        tier: st.pending_gpu_clamp_tier,
                                                        op_kind: stored.op_kind,
                                                    }),
                                                    Some(true),
                                                );
                                            }
                                        }
                                        // Preserve existing clamp tier & watchdog timer on
                                        // cooldown or transient write error (`R7-01`).
                                        st.gpu_guard_tier = prev_gpu_tier;
                                        if prev_gpu_tier == 0 {
                                            clear_gpu_watchdog_if_unheld(st, Some(cur_w));
                                        }
                                    }
                                }
                            } else if already_held_by_guard {
                                // Track sustained-clamp watchdog retention from CONFIRMED PHYSICAL
                                // hardware state (`cur_w <= MIN_SAFE_GPU_LIMIT_W + 8W` or active
                                // below-floor fault), NOT `prev_gpu_tier >= 2`, so logical tier 1
                                // holding a physical 79W clamp NEVER drops `gpu_tier2_since` (`R13-03`)!
                                let heavy_phys =
                                    is_physically_heavy_or_below_floor_gpu_clamp(st, Some(cur_w));
                                if cur_w < MIN_SAFE_GPU_LIMIT_W {
                                    st.gpu_below_floor_active = true;
                                    st.pending_gpu_restore = true;
                                    st.faults.insert(
                                        "gpu_clamp".into(),
                                        format!(
                                            "GPU clamp observed below safe floor ({cur_w}W < {MIN_SAFE_GPU_LIMIT_W}W); retaining stock restoration obligation"
                                        ),
                                    );
                                } else if !heavy_phys {
                                    st.gpu_below_floor_active = false;
                                    st.faults.remove("gpu_clamp");
                                }
                                st.gpu_guard_tier =
                                    if next_gpu < 2 && prev_gpu_tier >= 2 && heavy_phys {
                                        prev_gpu_tier
                                    } else {
                                        next_gpu
                                    };
                                if heavy_phys || st.gpu_guard_tier >= 2 {
                                    st.gpu_tier2_since.get_or_insert(now);
                                } else {
                                    st.gpu_tier2_since = None;
                                }
                            } else {
                                // `cur_w` is already within <=2W of `clamp_w` and not previously clamped:
                                // do not claim an active GPU clamp when no write occurred, while
                                // preserving any managed below-floor watchdog (`R16-03`).
                                st.gpu_guard_tier = 0;
                                clear_gpu_watchdog_if_unheld(st, Some(cur_w));
                            }
                        }
                    } else {
                        st.gpu_guard_tier = prev_gpu_tier;
                        if prev_gpu_tier == 0 {
                            clear_gpu_watchdog_if_unheld(st, None);
                        }
                    }
                } else {
                    // Failed writability probe while overheated: preserve existing clamp tier &
                    // any managed below-floor watchdog timer and NEVER trigger upward restoration
                    // (`R7-01`, `R16-03`).
                    st.gpu_guard_tier = prev_gpu_tier;
                    if prev_gpu_tier == 0 {
                        clear_gpu_watchdog_if_unheld(
                            st,
                            gpu_snap.as_ref().and_then(|g| g.management_limit_w),
                        );
                    }
                }
            } else {
                let had_pending_clamp =
                    st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some();
                if prev_gpu_tier > 0
                    || prev_gpu_demand
                    || had_pending_clamp
                    || st.gpu_below_floor_active
                {
                    release_gpu_clamp_with_restore(st);
                    if (st.gpu_guard_tier >= 2 || st.gpu_below_floor_active)
                        && let Some(started) = st.gpu_tier2_since
                        && now.saturating_duration_since(started) >= st.watchdog_timeout
                    {
                        let secs = st.watchdog_timeout.as_secs().max(1);
                        Self::auto_release_guard(
                            st,
                            format!(
                                "Auto-released ≤ {cap_u8}°C Thermal Guard after {secs}s of sustained GPU clamping"
                            ),
                        );
                        return;
                    }
                } else {
                    st.gpu_thermal_demand_active = false;
                    clear_gpu_watchdog_if_unheld(
                        st,
                        gpu_snap.as_ref().and_then(|g| g.management_limit_w),
                    );
                    st.gpu_guard_tier = 0;
                }
            }
        } else if prev_gpu_tier > 0
            || prev_gpu_demand
            || st.pending_gpu_clamp_tier > 0
            || st.pending_gpu_clamp_pre_state.is_some()
            || st.gpu_below_floor_active
        {
            st.gpu_sensor_miss_ticks = st.gpu_sensor_miss_ticks.saturating_add(1);
            if st.gpu_sensor_miss_ticks >= SENSOR_LOSS_MAX_TICKS {
                st.gpu_sensor_miss_ticks = 0;
                release_gpu_clamp_with_restore(st);
            }
        }

        // Fix `F-4-1`: restore `defaults.profile` on the `guard_fan_floor > 0 -> 0` edge
        // (covers both gradual cool-down after tier 1->0 and pre-cool-only episodes).
        if prev_guard_fan_floor > 0
            && st.guard_fan_floor == 0
            && let Err(e) = restore_profile_if_unpinned(st, force)
        {
            st.faults.insert(
                "restore".into(),
                format!("incomplete hardware restoration: {e}"),
            );
        }

        // 5. Truthful telemetry status note (`R9-11`, `R10-07`): fans start as unconfirmed until
        //    `apply_fans()` confirms or fails EC fan boost writes and refreshes the note!
        st.guard_fans_applied = None;
        refresh_thermal_guard_note(st);
    }

    /// Reapply a verified non-stock GPU override or restore a previously managed/clamped GPU back
    /// to its stock boot default (`R2-03`, `R2-04`).
    ///
    /// - Never reapplies a saved non-stock `gpu_limit_w` unless `ensure_verified_gpu_default_w`
    ///   succeeds for the current boot (`R2-03`).
    /// - Never silently skips a previously managed/clamped GPU when stalled, suspended, or
    ///   unwritable: retains `pending_gpu_restore = true` and `managed_gpu = true` until confirmed
    ///   restored (`R2-04`).
    pub(super) fn try_restore_gpu_after_override(
        st: &mut Inner,
        gpu_was_clamped: bool,
    ) -> GpuRestoreOutcome {
        if st.gpu_guard_tier != 0
            || st.gpu_thermal_demand_active
            || refresh_live_gpu_thermal_demand(st)
        {
            return GpuRestoreOutcome::SuppressedThermalDemand;
        }
        // Reconcile any unresolved delayed GPU clamp BEFORE deciding whether stock restoration is
        // owed (`R12-01`): if still stalled, defer without dropping `pending_gpu_clamp_pre_state`;
        // if fresh telemetry proves hardware was untouched, return `NotOwned` so an external GPU
        // limit is NEVER raised to stock!
        let had_pending_clamp =
            st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some();
        if had_pending_clamp {
            let _ = reconcile_pending_gpu_clamp(st, st.now(), effective_guard_cap(st).is_some());
            if st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some() {
                st.pending_gpu_restore = true;
                st.managed_gpu = true;
                return GpuRestoreOutcome::DeferredOrFailed(
                    "gpu_limit_w: delayed clamp reconciliation pending (NVML telemetry unavailable or stalled)"
                        .into(),
                );
            }
            if !st.managed_gpu
                && !st.pending_gpu_restore
                && !st.hw.has_uncertain_gpu_write()
                && st.cfg.data.power.gpu_limit_w.is_none()
            {
                return GpuRestoreOutcome::NotOwned;
            }
        }
        if let Some(saved_w) = st.cfg.data.power.gpu_limit_w {
            let gpu_snap = st.hw.read_gpu();
            Self::sync_gpu_fault(st);
            if Self::ensure_verified_gpu_default_w(st, gpu_snap.as_ref()).is_err() {
                return if gpu_was_clamped || st.pending_gpu_restore {
                    st.pending_gpu_restore = true;
                    GpuRestoreOutcome::DeferredOrFailed(
                        "gpu_limit_w: GPU boot default unverified (restoration pending)".into(),
                    )
                } else {
                    GpuRestoreOutcome::NotOwned
                };
            }
            if st.hw.is_gpu_stalled() {
                if gpu_was_clamped || st.pending_gpu_restore {
                    st.pending_gpu_restore = true;
                    return GpuRestoreOutcome::DeferredOrFailed(
                        "gpu_limit_w: NVML worker stalled (restoration pending)".into(),
                    );
                }
                return GpuRestoreOutcome::NotOwned;
            }
            let needs_reconcile =
                gpu_was_clamped || st.pending_gpu_restore || st.gpu_below_floor_active;
            if !needs_reconcile && !st.hw.probe_gpu_writable() {
                return GpuRestoreOutcome::NotOwned;
            }
            // Route pending/clamped/below-floor saved overrides straight into
            // `dispatch_manual_gpu_write(st, saved_w, true)` even during `TransientBackoff` so
            // fresh read-only reconciliation (`cur >= 80W`) works immediately, `< 80W` readbacks
            // are rejected cleanly, and mid-write stalls persist `PendingGpuDispatch` (`R14-03`, `R15-03`).
            match Self::dispatch_manual_gpu_write(st, saved_w, true, false) {
                Ok(GpuManualWriteOutcome::Applied(_)) => {
                    st.pending_gpu_restore = false;
                    GpuRestoreOutcome::VerifiedRestored
                }
                Ok(GpuManualWriteOutcome::SuppressedNotLower { .. }) => {
                    GpuRestoreOutcome::SuppressedThermalDemand
                }
                Ok(GpuManualWriteOutcome::AppliedOutOfBand(_)) => {
                    unreachable!("dispatch_manual_gpu_write returns Err on AppliedOutOfBand")
                }
                Err(e) => {
                    if needs_reconcile {
                        st.pending_gpu_restore = true;
                    }
                    GpuRestoreOutcome::DeferredOrFailed(format!("gpu_limit_w: {e}"))
                }
            }
        } else {
            let gpu_needs_restore = st.managed_gpu
                || st.pending_gpu_restore
                || gpu_was_clamped
                || st.hw.has_uncertain_gpu_write();
            if !gpu_needs_restore {
                return GpuRestoreOutcome::NotOwned;
            }
            // Deduplicate GPU stock restoration to at most 1 attempt per tick (`R5-04`).
            if st.hw.gpu_restore_attempted_this_tick() {
                return if st.pending_gpu_restore {
                    GpuRestoreOutcome::DeferredOrFailed(
                        "gpu_limit_w: stock restoration already attempted this tick (pending)"
                            .into(),
                    )
                } else {
                    GpuRestoreOutcome::NotOwned
                };
            }
            let gpu_snap = st.hw.read_gpu();
            Self::sync_gpu_fault(st);
            let target_w = st
                .defaults
                .gpu_default_w
                .or_else(|| gpu_snap.as_ref().and_then(|g| g.default_w));
            if st.hw.is_gpu_pci_suspended() {
                st.pending_gpu_restore = true;
                st.managed_gpu = true;
                return GpuRestoreOutcome::DeferredOrFailed(
                    "gpu_limit_w: GPU is suspended (RTD3, stock restoration pending)".into(),
                );
            }
            if st.hw.is_gpu_stalled() {
                st.pending_gpu_restore = true;
                st.managed_gpu = true;
                return GpuRestoreOutcome::DeferredOrFailed(
                    "gpu_limit_w: NVML worker stalled (stock restoration pending)".into(),
                );
            }
            let Some(gw) = target_w else {
                st.pending_gpu_restore = true;
                st.managed_gpu = true;
                return GpuRestoreOutcome::DeferredOrFailed(
                    "gpu_limit_w: GPU stock default power limit unavailable (restoration pending)"
                        .into(),
                );
            };
            // Always route through `restore_gpu_power_limit_w_guarded(gw, effective_guard_cap(st))`
            // (even during `TransientBackoff` or fixed constraints) so fresh `management_limit_w`
            // verification against `gw ± 1W` runs first, conflicting constraints fail closed without
            // permanent lockout, AND cool-to-hot spikes on the authoritative pre-dispatch read
            // suppress upward stock writes while Thermal Guard is armed (`R5-02`, `R5-03`, `R5-04`,
            // `R8-04`, `R18-01`). Watchdog auto-release, disarm, shutdown, and `--restore-defaults`
            // have `effective_guard_cap(st) == None` and still restore stock unconditionally!
            match st
                .hw
                .restore_gpu_power_limit_w_guarded(gw, effective_guard_cap(st))
            {
                Ok(GpuStockRestoreOutcome::Restored(_)) => {
                    st.pending_gpu_restore = false;
                    st.managed_gpu = false;
                    st.gpu_below_floor_active = false;
                    st.faults.remove("gpu_clamp");
                    clear_pending_gpu_clamp(st);
                    GpuRestoreOutcome::VerifiedRestored
                }
                Ok(GpuStockRestoreOutcome::SuppressedThermalDemand) => {
                    st.gpu_thermal_demand_active = true;
                    st.pending_gpu_restore = true;
                    st.managed_gpu = true;
                    GpuRestoreOutcome::SuppressedThermalDemand
                }
                Err(e) => {
                    st.pending_gpu_restore = true;
                    st.managed_gpu = true;
                    GpuRestoreOutcome::DeferredOrFailed(format!("gpu_limit_w: {e}"))
                }
            }
        }
    }

    /// Attempt EVERY independent live power/profile/GPU restoration operation, aggregating all
    /// individual failures instead of discarding them (`R2-04`).
    pub(super) fn collect_guard_released_power_errors(
        st: &mut Inner,
        restore_profile: bool,
        restore_tcc: bool,
        gpu_was_clamped: bool,
    ) -> Vec<String> {
        let mut errs: Vec<String> = Vec::new();

        // Restore MSR and MMIO RAPL domains independently so turning the guard off NEVER
        // raises MMIO above its stock boot limit (e.g. 195W MSR + 165W MMIO on x17 R2).
        if let Some(w) = st.cfg.data.power.cpu_pl1_w {
            let (allow_msr, allow_mmio, base_errs) =
                Self::ensure_verified_rapl_baseline(st, true, false, false);
            for be in base_errs {
                errs.push(format!("cpu_pl1: {be}"));
            }
            if (allow_msr || allow_mmio)
                && let Err(e) = st.hw.set_cpu_pl_watts_domains(0, w, allow_msr, allow_mmio)
            {
                errs.push(format!("cpu_pl1: {e}"));
            }
        } else {
            if let Some(w) = st.defaults.cpu_pl1_w
                && let Err(e) =
                    st.hw
                        .restore_cpu_pl_domain_stock(false, 0, w, st.defaults.rapl_msr_enabled)
            {
                errs.push(format!("cpu_pl1_msr: {e}"));
            }
            if let Some(w) = st.defaults.cpu_mmio_pl1_w
                && let Err(e) =
                    st.hw
                        .restore_cpu_pl_domain_stock(true, 0, w, st.defaults.rapl_mmio_enabled)
            {
                errs.push(format!("cpu_pl1_mmio: {e}"));
            }
        }
        if let Some(w) = st.cfg.data.power.cpu_pl2_w {
            let (allow_msr, allow_mmio, base_errs) =
                Self::ensure_verified_rapl_baseline(st, false, true, false);
            for be in base_errs {
                errs.push(format!("cpu_pl2: {be}"));
            }
            if (allow_msr || allow_mmio)
                && let Err(e) = st.hw.set_cpu_pl_watts_domains(1, w, allow_msr, allow_mmio)
            {
                errs.push(format!("cpu_pl2: {e}"));
            }
        } else {
            if let Some(w) = st.defaults.cpu_pl2_w
                && let Err(e) =
                    st.hw
                        .restore_cpu_pl_domain_stock(false, 1, w, st.defaults.rapl_msr_enabled)
            {
                errs.push(format!("cpu_pl2_msr: {e}"));
            }
            if let Some(w) = st.defaults.cpu_mmio_pl2_w
                && let Err(e) =
                    st.hw
                        .restore_cpu_pl_domain_stock(true, 1, w, st.defaults.rapl_mmio_enabled)
            {
                errs.push(format!("cpu_pl2_mmio: {e}"));
            }
        }
        if st.defaults.cpu_pl1_window_msr_us.is_some()
            || st.defaults.cpu_pl1_window_mmio_us.is_some()
        {
            if let Some(win) = st.defaults.cpu_pl1_window_msr_us
                && let Err(e) = st.hw.set_cpu_pl1_window_msr_us(win)
            {
                errs.push(format!("cpu_pl1_window_msr: {e}"));
            }
            if let Some(win) = st.defaults.cpu_pl1_window_mmio_us
                && let Err(e) = st.hw.set_cpu_pl1_window_mmio_us(win)
            {
                errs.push(format!("cpu_pl1_window_mmio: {e}"));
            }
        } else if let Some(win) = st.defaults.cpu_pl1_window_us
            && let Err(e) = st.hw.set_cpu_pl1_window_us(win)
        {
            errs.push(format!("cpu_pl1_window: {e}"));
        }
        // Restore per-domain RAPL enabled flags when no user CPU power override is active (`R11-07`, `R12-08`).
        if st.cfg.data.power.cpu_pl1_w.is_none() && st.cfg.data.power.cpu_pl2_w.is_none() {
            let mut en_ok = true;
            if let Some(en) = st.defaults.rapl_msr_enabled
                && let Err(e) = st.hw.set_rapl_msr_enabled(en)
            {
                en_ok = false;
                errs.push(format!("rapl_msr_enabled: {e}"));
            }
            if let Some(en) = st.defaults.rapl_mmio_enabled
                && let Err(e) = st.hw.set_rapl_mmio_enabled(en)
            {
                en_ok = false;
                errs.push(format!("rapl_mmio_enabled: {e}"));
            }
            if en_ok {
                st.hw.clear_rapl_touched();
            }
        }
        if st.defaults.max_perf_pct.is_some() || st.hw.has_max_perf_pct() {
            let restore_max_p = st
                .defaults
                .max_perf_pct
                .unwrap_or(100)
                .max(MIN_SAFE_MAX_PERF_PCT);
            if let Err(e) = st.hw.set_max_perf_pct(restore_max_p) {
                errs.push(format!("max_perf_pct: {e}"));
            }
        }
        let target_gov = st
            .cfg
            .data
            .power
            .cpu_governor
            .clone()
            .or_else(|| st.defaults.cpu_governor.clone());
        let target_epp = st
            .cfg
            .data
            .power
            .cpu_epp
            .clone()
            .or_else(|| st.defaults.cpu_epp.clone());
        // Order governor vs EPP safely for `intel_pstate`: switching AWAY from `performance`
        // requires writing `governor` first; switching TO `performance` requires writing any
        // non-`performance` EPP before `governor`.
        if target_gov.as_deref() == Some("performance") {
            if let Some(ref epp) = target_epp
                && (epp == "performance" || st.hw.get_governor().as_deref() != Some("performance"))
                && let Err(e) = st.hw.set_epp(epp)
            {
                errs.push(format!("cpu_epp: {e}"));
            }
            if let Some(ref gov) = target_gov
                && let Err(e) = st.hw.set_governor(gov)
            {
                errs.push(format!("cpu_governor: {e}"));
            }
        } else {
            if let Some(ref gov) = target_gov
                && let Err(e) = st.hw.set_governor(gov)
            {
                errs.push(format!("cpu_governor: {e}"));
            }
            if let Some(ref epp) = target_epp
                && let Err(e) = st.hw.set_epp(epp)
            {
                errs.push(format!("cpu_epp: {e}"));
            }
        }
        if let Some(t) = st
            .cfg
            .data
            .power
            .turbo_enabled
            .or(st.defaults.turbo_enabled)
            && let Err(e) = st.hw.set_turbo_enabled(t)
        {
            errs.push(format!("turbo_enabled: {e}"));
        }
        if let Some(hwp) = st
            .cfg
            .data
            .power
            .hwp_dynamic_boost
            .or(st.defaults.hwp_dynamic_boost)
            && let Err(e) = st.hw.set_hwp_dynamic_boost(hwp)
        {
            errs.push(format!("hwp_dynamic_boost: {e}"));
        }
        if restore_tcc && let Some(tcc) = st.defaults.tcc_offset_c {
            let needs_restore = st.hw.get_tcc_offset_c() != Some(tcc);
            if st.hw.probe_tcc_writable() || (st.managed_tcc && needs_restore) {
                if let Err(e) = st.hw.set_tcc_offset_c(tcc) {
                    errs.push(format!("tcc_offset_c: {e}"));
                } else {
                    st.managed_tcc = false;
                }
            }
        }
        // Restore boot platform_profile BEFORE GPU/NVML when guard fan floor is inactive;
        // otherwise the `guard_fan_floor > 0 -> 0` edge restores it (`F-4-1`).
        if restore_profile && let Err(e) = restore_profile_if_unpinned(st, false) {
            errs.push(e);
        }
        if let GpuRestoreOutcome::DeferredOrFailed(e) =
            Self::try_restore_gpu_after_override(st, gpu_was_clamped)
        {
            errs.push(e);
        }
        errs
    }

    pub(super) fn restore_guard_released_power(
        st: &mut Inner,
        gpu_was_clamped: bool,
    ) -> Result<(), String> {
        let restore_tcc = st.managed_tcc && st.cfg.data.power.tcc_offset_c.is_none();
        let errs =
            Self::collect_guard_released_power_errors(st, true, restore_tcc, gpu_was_clamped);
        let cpu_failed = errs.iter().any(|e| !e.starts_with("gpu_limit_w:"));
        st.pending_cpu_restore = cpu_failed;
        if errs.is_empty() {
            st.faults.remove("restore");
            Ok(())
        } else {
            let msg = format!("incomplete hardware restoration: {}", errs.join("; "));
            st.faults.insert("restore".into(), msg.clone());
            Err(msg)
        }
    }
}
