//! Power, profile, thermal cap, uncap, and stock-reset command handlers plus steady-state
//! `apply_power()` reconciliation.
//!
//! Safety & performance invariants:
//! - `apply_power()` derives `anti_spike_cap` from the single `effective_guard_cap(st)` policy so
//!   boot grace prevents ALL guard-derived MSR/MMIO power reductions (`AC-SEC-4`).
//! - `apply_power()` skips `get_cpu_pl_msr()` / `get_cpu_pl_mmio()` when power limits are
//!   unmanaged and Thermal Guard is disarmed (`AC-SPD-2`).
//! - `cmd_uncap_max_watts()` reports CPU and GPU limit confirmation truthfully (`AC-UI-4`).

use super::thermal_guard::{
    GpuRestoreOutcome, PreDispatchGpuState, effective_guard_cap, live_gpu_guard_clamp_target_w,
    reconcile_pending_gpu_clamp, refresh_live_gpu_thermal_demand, refresh_thermal_guard_note,
    reset_guard_runtime_state,
};
use super::{ControlEngine, Inner};
use crate::hardware::{GpuClampPersistCtx, GpuManualWriteOutcome, PendingGpuOpKind};
use crate::protocol::{
    FanMode, IDLE_CAP_MARGIN_C, MAX_TEMP_CAP_C, MIN_SAFE_CPU_PL1_W, MIN_SAFE_CPU_PL2_W,
    MIN_SAFE_GPU_LIMIT_W, MIN_SAFE_MAX_PERF_PCT, MIN_TEMP_CAP_C,
};

impl ControlEngine {
    pub(super) fn cmd_set_temp_cap(st: &mut Inner, max_temp_c: Option<u8>) -> Result<(), String> {
        if let Some(c) = max_temp_c {
            if !(MIN_TEMP_CAP_C..=MAX_TEMP_CAP_C).contains(&c) {
                return Err(format!(
                    "thermal cap {c}°C is unsafe (allowed range is {MIN_TEMP_CAP_C}..={MAX_TEMP_CAP_C}°C; caps below idle temperature can starve the CPU)"
                ));
            }
            if st.observed_idle_cpu_c.is_none() {
                Self::sample_idle_cpu_baseline(st);
            }
            if let Some(idle_c) = st.observed_idle_cpu_c {
                let min_for_idle = (idle_c + IDLE_CAP_MARGIN_C)
                    .ceil()
                    .clamp(MIN_TEMP_CAP_C as f32, MAX_TEMP_CAP_C as f32)
                    as u8;
                if c < min_for_idle {
                    return Err(format!(
                        "thermal cap {c}°C is below observed idle CPU temperature ({idle_c:.0}°C + {}°C safety margin; choose at least {min_for_idle}°C)",
                        IDLE_CAP_MARGIN_C as u8
                    ));
                }
            }
            st.cfg.data.power.max_temp_c = Some(c);
            st.cfg.data.power.max_temp_boot_id = Some(st.boot_id.clone());
            st.user_armed_temp_cap = true;
            // NEVER reset active CPU/GPU watchdog deadlines or sensor-loss miss counters across
            // armed-to-armed cap updates (`R13-02`); reset only when no corresponding physical
            // intervention is active!
            let cpu_intervention_active = st.cpu_guard_tier > 0
                || st.tier3_since.is_some()
                || st.pending_cpu_restore
                || st.guard_baseline_pl_applied;
            if !cpu_intervention_active {
                st.tier3_since = None;
                st.cpu_sensor_miss_ticks = 0;
            }
            let gpu_intervention_active = st.gpu_guard_tier > 0
                || st.gpu_tier2_since.is_some()
                || st.gpu_thermal_demand_active
                || st.gpu_below_floor_active
                || st.pending_gpu_restore
                || st.pending_gpu_clamp_tier > 0
                || st.pending_gpu_clamp_pre_state.is_some()
                || st.faults.contains_key("gpu_clamp");
            if !gpu_intervention_active {
                st.gpu_tier2_since = None;
                st.gpu_sensor_miss_ticks = 0;
            }
            st.faults.remove("thermal_guard");

            // Release any leftover UncapMaxWatts pins that would fight a cool thermal ceiling.
            if c <= 75 {
                if st.cfg.data.power.cpu_governor.as_deref() == Some("performance") {
                    st.cfg.data.power.cpu_governor = None;
                }
                if st.cfg.data.power.cpu_epp.as_deref() == Some("performance") {
                    st.cfg.data.power.cpu_epp = None;
                }
                if st.cfg.data.power.hwp_dynamic_boost == Some(true) {
                    st.cfg.data.power.hwp_dynamic_boost = None;
                }
                if !st.hw.gmode_ready()
                    && st.cfg.data.power.profile.as_deref() == Some("performance")
                    && st
                        .hw
                        .get_profile_choices()
                        .iter()
                        .any(|ch| ch == "balanced-performance")
                {
                    st.cfg.data.power.profile = Some("balanced-performance".into());
                }
            }
            st.last_action_note = Some(format!(
                "Thermal Guard armed ≤ {c}°C (safe floors: ≥ {MIN_SAFE_CPU_PL1_W}W PL1 · ≥ {MIN_SAFE_MAX_PERF_PCT}% P-State)"
            ));
        } else {
            st.cfg.data.power.max_temp_c = None;
            st.cfg.data.power.max_temp_boot_id = None;
            st.user_armed_temp_cap = false;
            st.tier3_since = None;
            st.gpu_tier2_since = None;
            st.cpu_sensor_miss_ticks = 0;
            st.gpu_sensor_miss_ticks = 0;
            st.faults.remove("thermal_guard");
            st.last_action_note = Some("Thermal Guard disabled".into());
        }
        Self::save_cfg(st);
        Self::apply_thermal_guard(st, true);
        Self::apply_power(st, true);
        Self::apply_fans(st, true);
        if max_temp_c.is_none()
            && let Some(restore_err) = st.faults.get("restore").cloned()
        {
            st.last_action_note = Some(restore_err.clone());
            return Err(restore_err);
        }
        Ok(())
    }

    pub(super) fn cmd_set_profile(st: &mut Inner, profile: Option<String>) -> Result<(), String> {
        match profile {
            None => {
                st.cfg.data.power.profile = None;
                Self::save_cfg(st);
                Ok(())
            }
            Some(name) if name.is_empty() || name.eq_ignore_ascii_case("auto") => {
                st.cfg.data.power.profile = None;
                Self::save_cfg(st);
                Ok(())
            }
            Some(name) => {
                st.hw.set_profile(&name)?;
                st.cfg.data.power.profile = Some(name);
                Self::save_cfg(st);
                Self::apply_fans(st, true);
                Ok(())
            }
        }
    }

    pub(super) fn cmd_set_power_field(
        st: &mut Inner,
        field: &str,
        value: serde_json::Value,
    ) -> Result<(), String> {
        let is_clear = value.is_null()
            || value
                .as_str()
                .is_some_and(|s| s.is_empty() || s.eq_ignore_ascii_case("auto"));

        match field {
            "profile" => {
                if is_clear {
                    return Self::cmd_set_profile(st, None);
                }
                let s = value
                    .as_str()
                    .ok_or_else(|| "profile must be a string or null".to_string())?;
                return Self::cmd_set_profile(st, Some(s.to_string()));
            }
            "cpu_pl1_w" => {
                if is_clear {
                    st.cfg.data.power.cpu_pl1_w = None;
                } else {
                    let (allow_msr, allow_mmio, base_errs) =
                        Self::ensure_verified_rapl_baseline(st, true, false, false);
                    if !base_errs.is_empty() {
                        return Err(base_errs.join("; "));
                    }
                    let hi = st.hw.cpu_pl_max_w().max(1);
                    let lo = MIN_SAFE_CPU_PL1_W.min(hi);
                    let w = parse_u32(&value, field)?.clamp(lo, hi);
                    if let Err(e) = st.hw.set_cpu_pl_watts_domains(0, w, allow_msr, allow_mmio) {
                        if st.hw.last_rapl_any_touched() {
                            // Partial RAPL write modified at least one domain (e.g. MSR succeeded,
                            // MMIO failed): retain restoration obligation (`R12-08`).
                            st.managed_pl1 = true;
                        }
                        return Err(e);
                    }
                    st.cfg.data.power.cpu_pl1_w = Some(w);
                    st.managed_pl1 = true;
                }
            }
            "cpu_pl2_w" => {
                if is_clear {
                    st.cfg.data.power.cpu_pl2_w = None;
                } else {
                    let (allow_msr, allow_mmio, base_errs) =
                        Self::ensure_verified_rapl_baseline(st, false, true, false);
                    if !base_errs.is_empty() {
                        return Err(base_errs.join("; "));
                    }
                    let hi = st.hw.cpu_pl_max_w().max(1);
                    let lo = MIN_SAFE_CPU_PL2_W.min(hi);
                    let w = parse_u32(&value, field)?.clamp(lo, hi);
                    if let Err(e) = st.hw.set_cpu_pl_watts_domains(1, w, allow_msr, allow_mmio) {
                        if st.hw.last_rapl_any_touched() {
                            st.managed_pl2 = true;
                        }
                        return Err(e);
                    }
                    st.cfg.data.power.cpu_pl2_w = Some(w);
                    st.managed_pl2 = true;
                }
            }
            "gpu_limit_w" => {
                if is_clear {
                    let _ = refresh_live_gpu_thermal_demand(st);
                    st.cfg.data.power.gpu_limit_w = None;
                    if st.managed_gpu
                        || st.pending_gpu_clamp_pre_state.is_some()
                        || st.hw.has_uncertain_gpu_write()
                    {
                        st.pending_gpu_restore = true;
                    }
                } else {
                    let w = parse_u32(&value, field)?;
                    Self::ensure_verified_gpu_default_w(st, None)?;
                    // Check FRESH live GPU temperature against any active Thermal Guard BEFORE
                    // touching NVML or `last_gpu_write_at` (`R7-01`, `R8-01`): suppress upward
                    // writes (or writes above the active guard clamp target) so between-tick
                    // overheating NEVER burns the 5s write cooldown before clamping!
                    if st.gpu_guard_tier > 0
                        || st.gpu_thermal_demand_active
                        || refresh_live_gpu_thermal_demand(st)
                    {
                        let (target, cur) = st.hw.validate_gpu_override_target(w)?;
                        let guard_target = live_gpu_guard_clamp_target_w(st);
                        let suppress_hw_write =
                            target >= cur || guard_target.is_some_and(|gt| target >= gt);
                        if suppress_hw_write {
                            st.cfg.data.power.gpu_limit_w = Some(target);
                        } else {
                            // Carry `lower_only = true` through the complete manual write so if
                            // the authoritative pre-dispatch fresh reading inside the setter drops
                            // to `<= target` (e.g. 150W -> 85W for a 90W request), NVML is NOT
                            // written upward during active thermal demand (`R16-06`).
                            match Self::dispatch_manual_gpu_write(st, target, false, true)? {
                                GpuManualWriteOutcome::Applied(applied) => {
                                    st.cfg.data.power.gpu_limit_w = Some(applied);
                                    st.pending_gpu_restore = false;
                                }
                                GpuManualWriteOutcome::SuppressedNotLower { target_w, .. } => {
                                    st.cfg.data.power.gpu_limit_w = Some(target_w);
                                }
                                GpuManualWriteOutcome::AppliedOutOfBand(_) => {
                                    unreachable!(
                                        "dispatch_manual_gpu_write returns Err on AppliedOutOfBand"
                                    )
                                }
                            }
                        }
                    } else {
                        match Self::dispatch_manual_gpu_write(st, w, false, false)? {
                            GpuManualWriteOutcome::Applied(applied) => {
                                st.cfg.data.power.gpu_limit_w = Some(applied);
                                st.pending_gpu_restore = false;
                            }
                            GpuManualWriteOutcome::SuppressedNotLower { target_w, .. } => {
                                st.cfg.data.power.gpu_limit_w = Some(target_w);
                            }
                            GpuManualWriteOutcome::AppliedOutOfBand(_) => {
                                unreachable!(
                                    "dispatch_manual_gpu_write returns Err on AppliedOutOfBand"
                                )
                            }
                        }
                    }
                }
            }
            "cpu_governor" => {
                if is_clear {
                    st.cfg.data.power.cpu_governor = None;
                } else {
                    let s = value
                        .as_str()
                        .ok_or_else(|| "cpu_governor must be a string".to_string())?;
                    st.hw.set_governor(s)?;
                    st.cfg.data.power.cpu_governor = Some(s.to_string());
                    st.managed_gov = true;
                }
            }
            "cpu_epp" => {
                if is_clear {
                    st.cfg.data.power.cpu_epp = None;
                } else {
                    let s = value
                        .as_str()
                        .ok_or_else(|| "cpu_epp must be a string".to_string())?;
                    st.hw.set_epp(s)?;
                    st.cfg.data.power.cpu_epp = Some(s.to_string());
                    st.managed_epp = true;
                }
            }
            "turbo_enabled" => {
                if is_clear {
                    st.cfg.data.power.turbo_enabled = None;
                } else {
                    let b = parse_bool(&value, field)?;
                    st.hw.set_turbo_enabled(b)?;
                    st.cfg.data.power.turbo_enabled = Some(b);
                    st.managed_turbo = true;
                }
            }
            "hwp_dynamic_boost" => {
                if is_clear {
                    st.cfg.data.power.hwp_dynamic_boost = None;
                } else {
                    let b = parse_bool(&value, field)?;
                    st.hw.set_hwp_dynamic_boost(b)?;
                    st.cfg.data.power.hwp_dynamic_boost = Some(b);
                    st.managed_hwp = true;
                }
            }
            "tcc_offset_c" => {
                if is_clear {
                    st.cfg.data.power.tcc_offset_c = None;
                } else {
                    let v = parse_u32(&value, field)?.min(15) as u8;
                    st.hw.set_tcc_offset_c(v)?;
                    st.cfg.data.power.tcc_offset_c = Some(v);
                    st.managed_tcc = true;
                }
            }
            "max_temp_c" => {
                if is_clear
                    || value == serde_json::Value::Bool(false)
                    || value.as_str().is_some_and(|s| {
                        s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none")
                    })
                {
                    return Self::cmd_set_temp_cap(st, None);
                }
                let raw = parse_u32(&value, field)?;
                if raw < MIN_TEMP_CAP_C as u32 || raw > MAX_TEMP_CAP_C as u32 {
                    return Err(format!(
                        "thermal cap {raw}°C is unsafe (allowed range is {MIN_TEMP_CAP_C}..={MAX_TEMP_CAP_C}°C)"
                    ));
                }
                return Self::cmd_set_temp_cap(st, Some(raw as u8));
            }
            other => return Err(format!("unknown power field '{other}'")),
        }

        Self::save_cfg(st);
        Self::apply_thermal_guard(st, false);
        Self::apply_power(st, true);
        if st.guard_fan_floor > 0 {
            Self::apply_fans(st, false);
        }
        if field == "gpu_limit_w"
            && is_clear
            && st.pending_gpu_restore
            && let Some(restore_err) = st.faults.get("restore").cloned()
        {
            return Err(restore_err);
        }
        if (field == "cpu_pl1_w" || field == "cpu_pl2_w")
            && is_clear
            && ((field == "cpu_pl1_w" && st.managed_pl1)
                || (field == "cpu_pl2_w" && st.managed_pl2)
                || st.pending_rapl_enable_restore)
            && let Some(restore_err) = st.faults.get("restore").cloned()
        {
            return Err(restore_err);
        }
        Ok(())
    }

    pub(super) fn cmd_uncap_max_watts(st: &mut Inner) -> Result<(), String> {
        // Check FRESH live GPU temperature against any active Thermal Guard BEFORE disarming the
        // guard or touching NVML (`R8-01`): if the GPU is already overheated (even from a
        // between-tick spike), latch `gpu_thermal_demand_active = true` and refuse Uncap without
        // burning the 5s write cooldown so the next guard tick can clamp immediately!
        if refresh_live_gpu_thermal_demand(st) {
            let msg = "GPU is overheated under active Thermal Guard; refusing Uncap without burning cooldown (disarm Thermal Guard explicitly or wait for GPU to cool)".to_string();
            st.last_action_note = Some(msg.clone());
            return Err(msg);
        }
        // Explicitly unleashing max watts clears any active low-temp ceiling guard and restores P-states.
        let _ = reconcile_pending_gpu_clamp(st, st.now(), false);
        st.cfg.data.power.max_temp_c = None;
        st.cfg.data.power.max_temp_boot_id = None;
        st.user_armed_temp_cap = false;
        st.faults.remove("thermal_guard");
        reset_guard_runtime_state(st, true);

        // Aggregate EVERY restoration & uncap error (P-State, PL1 windows, profile, RAPL, GPU) (`R12-08`).
        let mut errors = Vec::new();
        if st.hw.has_max_perf_pct()
            && let Err(e) = st.hw.set_max_perf_pct(100)
        {
            errors.push(format!("max_perf_pct: {e}"));
        }
        if st.defaults.cpu_pl1_window_msr_us.is_some()
            || st.defaults.cpu_pl1_window_mmio_us.is_some()
        {
            if let Some(win) = st.defaults.cpu_pl1_window_msr_us
                && let Err(e) = st.hw.set_cpu_pl1_window_msr_us(win)
            {
                errors.push(format!("cpu_pl1_window_msr: {e}"));
            }
            if let Some(win) = st.defaults.cpu_pl1_window_mmio_us
                && let Err(e) = st.hw.set_cpu_pl1_window_mmio_us(win)
            {
                errors.push(format!("cpu_pl1_window_mmio: {e}"));
            }
        } else if let Some(win) = st.defaults.cpu_pl1_window_us
            && let Err(e) = st.hw.set_cpu_pl1_window_us(win)
        {
            errors.push(format!("cpu_pl1_window: {e}"));
        }

        if st
            .hw
            .get_profile_choices()
            .iter()
            .any(|c| c == "performance")
        {
            match st.hw.set_profile("performance") {
                Ok(()) => st.cfg.data.power.profile = Some("performance".into()),
                Err(e) => errors.push(e),
            }
        }

        let (allow_msr, allow_mmio, rapl_base_errs) =
            Self::ensure_verified_rapl_baseline(st, true, true, false);
        errors.extend(rapl_base_errs);
        let max_w = st.hw.cpu_pl_max_w();
        if allow_msr || allow_mmio {
            if let Err(e) = st
                .hw
                .set_cpu_pl_watts_domains(0, max_w, allow_msr, allow_mmio)
            {
                if st.hw.last_rapl_any_touched() {
                    st.managed_pl1 = true;
                }
                errors.push(e);
            } else {
                st.cfg.data.power.cpu_pl1_w = Some(max_w);
                st.managed_pl1 = true;
            }
            if let Err(e) = st
                .hw
                .set_cpu_pl_watts_domains(1, max_w, allow_msr, allow_mmio)
            {
                if st.hw.last_rapl_any_touched() {
                    st.managed_pl2 = true;
                }
                errors.push(e);
            } else {
                st.cfg.data.power.cpu_pl2_w = Some(max_w);
                st.managed_pl2 = true;
            }
        }

        if st.hw.governor_choices().iter().any(|g| g == "performance") {
            if let Err(e) = st.hw.set_governor("performance") {
                errors.push(e);
            } else {
                st.cfg.data.power.cpu_governor = Some("performance".into());
                st.managed_gov = true;
            }
        }
        if st.hw.epp_choices().iter().any(|e| e == "performance") {
            if let Err(e) = st.hw.set_epp("performance") {
                errors.push(e);
            } else {
                st.cfg.data.power.cpu_epp = Some("performance".into());
                st.managed_epp = true;
            }
        }
        if st.hw.get_turbo_enabled().is_some() {
            if let Err(e) = st.hw.set_turbo_enabled(true) {
                errors.push(e);
            } else {
                st.cfg.data.power.turbo_enabled = Some(true);
                st.managed_turbo = true;
            }
        }
        if st.hw.get_hwp_dynamic_boost().is_some() {
            if let Err(e) = st.hw.set_hwp_dynamic_boost(true) {
                errors.push(e);
            } else {
                st.cfg.data.power.hwp_dynamic_boost = Some(true);
                st.managed_hwp = true;
            }
        }
        if st.hw.get_tcc_offset_c().is_some() && st.hw.probe_tcc_writable() {
            if let Err(e) = st.hw.set_tcc_offset_c(0) {
                errors.push(e);
            } else {
                st.cfg.data.power.tcc_offset_c = Some(0);
                st.managed_tcc = true;
            }
        }

        let gpu_note = if st.hw.is_gpu_pci_suspended() {
            " · GPU asleep (unchanged)".to_string()
        } else {
            let gpu_snap = st.hw.read_gpu();
            Self::sync_gpu_fault(st);
            if st.hw.is_gpu_stalled() {
                " · GPU telemetry stale (unchanged)".to_string()
            } else if gpu_snap
                .as_ref()
                .is_some_and(|g| g.management_limit_w.is_none())
            {
                // Live `management_limit_w` unavailable (`gpu_limit_state == "unavailable"`):
                // skip GPU writes cleanly without failing CPU uncap (`R5-06`).
                " · GPU limit unavailable (unchanged)".to_string()
            } else if st.hw.probe_gpu_writable() {
                if let Err(e) = Self::ensure_verified_gpu_default_w(st, gpu_snap.as_ref()) {
                    errors.push(e);
                    " · GPU default unverified (unchanged)".to_string()
                } else if let Some(gpu_max) = gpu_snap.and_then(|g| g.max_w) {
                    match Self::dispatch_manual_gpu_write(st, gpu_max, false, false) {
                        Ok(GpuManualWriteOutcome::Applied(applied)) => {
                            st.cfg.data.power.gpu_limit_w = Some(applied);
                            st.pending_gpu_restore = false;
                            format!(" · {applied}W GPU")
                        }
                        Ok(GpuManualWriteOutcome::SuppressedNotLower { cur_w, .. }) => {
                            format!(" · {cur_w}W GPU (unchanged)")
                        }
                        Ok(GpuManualWriteOutcome::AppliedOutOfBand(_)) => {
                            unreachable!(
                                "dispatch_manual_gpu_write returns Err on AppliedOutOfBand"
                            )
                        }
                        Err(e) => {
                            if st.hw.has_uncertain_gpu_write() || st.hw.last_gpu_write_touched_hw()
                            {
                                errors.push(format!("gpu_limit_w: {e}"));
                                " · GPU write uncertain".to_string()
                            } else if st.hw.is_gpu_permanently_unsupported() {
                                " · GPU firmware-locked".to_string()
                            } else {
                                errors.push(format!("gpu_limit_w: {e}"));
                                " · GPU write failed".to_string()
                            }
                        }
                    }
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        };

        Self::save_cfg(st);
        Self::apply_fans(st, true);
        let tcc_note = if st.hw.probe_tcc_writable() {
            " · 100°C TCC"
        } else {
            ""
        };
        if errors.is_empty() {
            st.last_action_note = Some(format!(
                "Uncapped to {max_w}W CPU (MSR+MMIO){gpu_note} · Performance{tcc_note}"
            ));
            Ok(())
        } else {
            let msg = errors.join("; ");
            st.last_action_note = Some(format!("Partial uncap (incomplete write): {msg}"));
            Err(msg)
        }
    }

    pub(super) fn cmd_reset_power_stock(st: &mut Inner) -> Result<(), String> {
        // Preserve the user's Max Temp Guard ceiling when resetting manual power overrides to stock!
        let saved_temp_cap = st.cfg.data.power.max_temp_c;
        let saved_boot_id = st.cfg.data.power.max_temp_boot_id.clone();
        let _ = reconcile_pending_gpu_clamp(st, st.now(), effective_guard_cap(st).is_some());
        let gpu_was_clamped = st.gpu_guard_tier > 0
            || st.pending_gpu_clamp_tier > 0
            || st.pending_gpu_clamp_pre_state.is_some()
            || st.hw.has_uncertain_gpu_write();
        if saved_temp_cap.is_some() {
            // Check fresh live GPU temperature BEFORE stock restoration runs so a between-tick
            // overheat never restores GPU power upward or burns the 5s write cooldown (`R8-01`).
            let _ = refresh_live_gpu_thermal_demand(st);
        }
        st.cfg.data.power = Default::default();
        st.cfg.data.power.max_temp_c = saved_temp_cap;
        st.cfg.data.power.max_temp_boot_id = saved_boot_id;
        if saved_temp_cap.is_none() {
            reset_guard_runtime_state(st, true);
        }

        // Attempt EVERY independent restoration step and aggregate all failures (`R2-04`).
        // `managed_gpu` / `pending_gpu_restore` are cleared ONLY when GPU restoration confirms.
        let mut errs = Self::collect_guard_released_power_errors(st, false, true, gpu_was_clamped);
        let pl1_failed = errs
            .iter()
            .any(|e| e.starts_with("cpu_pl1_msr:") || e.starts_with("cpu_pl1_mmio:"));
        let pl2_failed = errs
            .iter()
            .any(|e| e.starts_with("cpu_pl2_msr:") || e.starts_with("cpu_pl2_mmio:"));
        let rapl_en_failed = errs
            .iter()
            .any(|e| e.starts_with("rapl_msr_enabled:") || e.starts_with("rapl_mmio_enabled:"));
        if !pl1_failed {
            st.managed_pl1 = false;
        }
        if !pl2_failed {
            st.managed_pl2 = false;
        }
        st.pending_rapl_enable_restore = rapl_en_failed;
        st.managed_gov = false;
        st.managed_epp = false;
        st.managed_turbo = false;
        st.managed_hwp = false;

        if st.hw.get_profile_choices().iter().any(|c| c == "balanced") {
            if let Err(e) = st.hw.set_profile("balanced") {
                errs.push(format!("platform_profile: {e}"));
            }
        } else if let Some(ref p) = st.defaults.profile.clone()
            && let Err(e) = st.hw.set_profile(p)
        {
            errs.push(format!("platform_profile: {e}"));
        }
        st.pending_cpu_restore = errs.iter().any(|e| !e.starts_with("gpu_limit_w:"));

        Self::save_cfg(st);
        if saved_temp_cap.is_some() {
            Self::apply_thermal_guard(st, true);
        }
        Self::apply_power(st, true);
        Self::apply_fans(st, true);

        if errs.is_empty() {
            st.faults.remove("restore");
            st.last_action_note = Some(if let Some(cap) = saved_temp_cap {
                format!("Restored stock power defaults (Max Temp Guard ≤ {cap}°C preserved)")
            } else {
                "Restored stock balanced power defaults".into()
            });
            Ok(())
        } else {
            let msg = format!("incomplete stock restoration: {}", errs.join("; "));
            st.faults.insert("restore".into(), msg.clone());
            st.last_action_note = Some(msg.clone());
            Err(msg)
        }
    }

    pub(super) fn apply_power(st: &mut Inner, force: bool) {
        let p = st.cfg.data.power.clone();
        let cpu_clamped = st.cpu_guard_tier > 0;
        let gpu_clamped = st.gpu_guard_tier > 0 || st.gpu_thermal_demand_active;
        // Unified guard state: boot grace, safe mode, and invalid caps prevent anti-spike clamps!
        let anti_spike_cap = effective_guard_cap(st).is_some_and(|c| c <= 75);

        let any_manual_fan = st
            .cfg
            .data
            .fans
            .values()
            .any(|f| matches!(f.mode, FanMode::Boost | FanMode::Rpm | FanMode::Max));
        let all_max_fans = !st.cfg.data.fans.is_empty()
            && st.cfg.data.fans.values().all(|f| f.mode == FanMode::Max);
        let defer_perf_for_ec_fans = (any_manual_fan && (!st.hw.gmode_ready() || !all_max_fans))
            || (st.guard_fan_floor > 0 && !st.guard_gmode);

        if !st.gmode_engaged
            && let Some(ref prof) = p.profile
            && !(prof == "performance" && defer_perf_for_ec_fans)
            && (force || st.hw.get_profile().as_deref() != Some(prof.as_str()))
        {
            if force {
                let _ = st.hw.set_profile(prof);
            } else {
                let _ = st.hw.set_profile_bg(prof);
            }
        }

        if !cpu_clamped {
            // Skip MSR+MMIO sysfs reads completely when CPU PL1/PL2 are unmanaged (`AC-SPD-2`).
            let need_pl_read = !force && (p.cpu_pl1_w.is_some() || p.cpu_pl2_w.is_some());
            let (msr1, msr2) = if need_pl_read {
                st.hw.get_cpu_pl_msr()
            } else {
                (None, None)
            };
            let (mmio1, mmio2) = if need_pl_read {
                st.hw.get_cpu_pl_mmio()
            } else {
                (None, None)
            };

            let mut pl_restore_attempted = false;
            let mut rapl_restore_errs: Vec<String> = Vec::new();
            let mut msr_restore_ok = true;
            let mut mmio_restore_ok = true;

            if let Some(w) = p.cpu_pl1_w {
                let eff = if anti_spike_cap { w.min(55) } else { w };
                if force || msr1 != Some(eff) || (mmio1.is_some() && mmio1 != Some(eff)) {
                    let (allow_msr, allow_mmio, _) =
                        Self::ensure_verified_rapl_baseline(st, true, false, false);
                    if allow_msr || allow_mmio {
                        let _ = st
                            .hw
                            .set_cpu_pl_watts_domains(0, eff, allow_msr, allow_mmio);
                        if st.hw.last_rapl_any_touched() {
                            st.managed_pl1 = true;
                            st.pending_rapl_enable_restore = false;
                        }
                    }
                } else {
                    st.managed_pl1 = true;
                    st.pending_rapl_enable_restore = false;
                }
            } else if st.managed_pl1 {
                pl_restore_attempted = true;
                let mut pl1_ok = true;
                if let Some(d) = st.defaults.cpu_pl1_w {
                    let res = if anti_spike_cap {
                        st.hw.set_cpu_pl_msr_watts(0, d.min(55))
                    } else {
                        st.hw
                            .restore_cpu_pl_domain_stock(false, 0, d, st.defaults.rapl_msr_enabled)
                    };
                    if let Err(e) = res {
                        pl1_ok = false;
                        msr_restore_ok = false;
                        rapl_restore_errs.push(format!("cpu_pl1_msr: {e}"));
                    }
                }
                if let Some(d) = st.defaults.cpu_mmio_pl1_w {
                    let res = if anti_spike_cap {
                        st.hw.set_cpu_pl_mmio_watts(0, d.min(55))
                    } else {
                        st.hw
                            .restore_cpu_pl_domain_stock(true, 0, d, st.defaults.rapl_mmio_enabled)
                    };
                    if let Err(e) = res {
                        pl1_ok = false;
                        mmio_restore_ok = false;
                        rapl_restore_errs.push(format!("cpu_pl1_mmio: {e}"));
                    }
                }
                if pl1_ok {
                    st.managed_pl1 = false;
                }
            }

            if let Some(w) = p.cpu_pl2_w {
                let eff = if anti_spike_cap { w.min(75) } else { w };
                if force || msr2 != Some(eff) || (mmio2.is_some() && mmio2 != Some(eff)) {
                    let (allow_msr, allow_mmio, _) =
                        Self::ensure_verified_rapl_baseline(st, false, true, false);
                    if allow_msr || allow_mmio {
                        let _ = st
                            .hw
                            .set_cpu_pl_watts_domains(1, eff, allow_msr, allow_mmio);
                        if st.hw.last_rapl_any_touched() {
                            st.managed_pl2 = true;
                            st.pending_rapl_enable_restore = false;
                        }
                    }
                } else {
                    st.managed_pl2 = true;
                    st.pending_rapl_enable_restore = false;
                }
            } else if st.managed_pl2 {
                pl_restore_attempted = true;
                let mut pl2_ok = true;
                if let Some(d) = st.defaults.cpu_pl2_w {
                    let res = if anti_spike_cap {
                        st.hw.set_cpu_pl_msr_watts(1, d.min(75))
                    } else {
                        st.hw
                            .restore_cpu_pl_domain_stock(false, 1, d, st.defaults.rapl_msr_enabled)
                    };
                    if let Err(e) = res {
                        pl2_ok = false;
                        msr_restore_ok = false;
                        rapl_restore_errs.push(format!("cpu_pl2_msr: {e}"));
                    }
                }
                if let Some(d) = st.defaults.cpu_mmio_pl2_w {
                    let res = if anti_spike_cap {
                        st.hw.set_cpu_pl_mmio_watts(1, d.min(75))
                    } else {
                        st.hw
                            .restore_cpu_pl_domain_stock(true, 1, d, st.defaults.rapl_mmio_enabled)
                    };
                    if let Err(e) = res {
                        pl2_ok = false;
                        mmio_restore_ok = false;
                        rapl_restore_errs.push(format!("cpu_pl2_mmio: {e}"));
                    }
                }
                if pl2_ok {
                    st.managed_pl2 = false;
                }
            }

            // Restore original per-domain RAPL `enabled` flags when clearing the final manual
            // PL1/PL2 override (or retrying a prior failed enable restoration), aggregating BOTH
            // watt and enable errors and retaining domain ownership on failure (`R12-08`, `R13-06`).
            let try_enable_restore = (pl_restore_attempted || st.pending_rapl_enable_restore)
                && p.cpu_pl1_w.is_none()
                && p.cpu_pl2_w.is_none()
                && !anti_spike_cap
                && !st.guard_baseline_pl_applied;
            if try_enable_restore {
                let mut en_failed = false;
                if let Some(en) = st.defaults.rapl_msr_enabled
                    && let Err(e) = st.hw.set_rapl_msr_enabled(en)
                {
                    msr_restore_ok = false;
                    en_failed = true;
                    rapl_restore_errs.push(format!("rapl_msr_enabled: {e}"));
                }
                if let Some(en) = st.defaults.rapl_mmio_enabled
                    && let Err(e) = st.hw.set_rapl_mmio_enabled(en)
                {
                    mmio_restore_ok = false;
                    en_failed = true;
                    rapl_restore_errs.push(format!("rapl_mmio_enabled: {e}"));
                }
                st.pending_rapl_enable_restore = en_failed;
                if msr_restore_ok {
                    st.hw.clear_rapl_msr_touched();
                }
                if mmio_restore_ok {
                    st.hw.clear_rapl_mmio_touched();
                }
            }

            if pl_restore_attempted || try_enable_restore {
                if rapl_restore_errs.is_empty() {
                    if !st.managed_pl1
                        && !st.managed_pl2
                        && !st.pending_rapl_enable_restore
                        && st.faults.get("restore").is_some_and(|m| {
                            !m.contains("gpu_limit_w:")
                                && (m.contains("cpu_pl") || m.contains("rapl_"))
                        })
                    {
                        st.faults.remove("restore");
                    }
                } else {
                    st.faults.insert(
                        "restore".into(),
                        format!(
                            "incomplete hardware restoration: {}",
                            rapl_restore_errs.join("; ")
                        ),
                    );
                }
            }

            if let Some(ref gov) = p.cpu_governor {
                if force || st.hw.get_governor().as_deref() != Some(gov.as_str()) {
                    let _ = st.hw.set_governor(gov);
                }
                st.managed_gov = true;
            } else if st.managed_gov {
                if let Some(ref d) = st.defaults.cpu_governor.clone() {
                    let _ = st.hw.set_governor(d);
                }
                st.managed_gov = false;
            }

            if let Some(ref epp) = p.cpu_epp {
                if force || st.hw.get_epp().as_deref() != Some(epp.as_str()) {
                    let _ = st.hw.set_epp(epp);
                }
                st.managed_epp = true;
            } else if st.managed_epp {
                if let Some(ref d) = st.defaults.cpu_epp.clone() {
                    let _ = st.hw.set_epp(d);
                }
                st.managed_epp = false;
            }

            if let Some(turbo) = p.turbo_enabled {
                if force || st.hw.get_turbo_enabled() != Some(turbo) {
                    let _ = st.hw.set_turbo_enabled(turbo);
                }
                st.managed_turbo = true;
            } else if st.managed_turbo {
                if let Some(d) = st.defaults.turbo_enabled {
                    let _ = st.hw.set_turbo_enabled(d);
                }
                st.managed_turbo = false;
            }

            if let Some(hwp) = p.hwp_dynamic_boost {
                if force || st.hw.get_hwp_dynamic_boost() != Some(hwp) {
                    let _ = st.hw.set_hwp_dynamic_boost(hwp);
                }
                st.managed_hwp = true;
            } else if st.managed_hwp {
                if let Some(d) = st.defaults.hwp_dynamic_boost {
                    let _ = st.hw.set_hwp_dynamic_boost(d);
                }
                st.managed_hwp = false;
            }
        }

        if let Some(tcc) = p.tcc_offset_c {
            if st.hw.probe_tcc_writable() && (force || st.hw.get_tcc_offset_c() != Some(tcc)) {
                let _ = st.hw.set_tcc_offset_c(tcc);
            }
            st.managed_tcc = true;
        } else if st.managed_tcc {
            if st.hw.probe_tcc_writable()
                && let Some(d) = st.defaults.tcc_offset_c
            {
                let _ = st.hw.set_tcc_offset_c(d);
            }
            st.managed_tcc = false;
        }

        if !gpu_clamped {
            if let Some(gw) = p.gpu_limit_w {
                if !refresh_live_gpu_thermal_demand(st) {
                    let gpu_snap = st.hw.read_gpu();
                    Self::sync_gpu_fault(st);
                    let needs_reconcile = st.pending_gpu_restore || st.gpu_below_floor_active;
                    if !st.hw.is_gpu_stalled()
                        && (needs_reconcile || st.hw.probe_gpu_writable())
                        && Self::ensure_verified_gpu_default_w(st, gpu_snap.as_ref()).is_ok()
                    {
                        let cur = gpu_snap.and_then(|g| g.management_limit_w);
                        let needs_write = needs_reconcile
                            || force
                            || cur.is_none_or(|w| w < MIN_SAFE_GPU_LIMIT_W || w.abs_diff(gw) > 2);
                        if needs_write
                            && matches!(
                                Self::dispatch_manual_gpu_write(st, gw, needs_reconcile, false),
                                Ok(GpuManualWriteOutcome::Applied(_))
                            )
                            && st.pending_gpu_restore
                        {
                            st.pending_gpu_restore = false;
                            if st
                                .faults
                                .get("restore")
                                .is_some_and(|m| m.contains("gpu_limit_w:") && !m.contains("; "))
                            {
                                st.faults.remove("restore");
                            }
                        }
                    }
                }
            } else if (st.managed_gpu
                || st.pending_gpu_restore
                || st.pending_gpu_clamp_pre_state.is_some()
                || st.hw.has_uncertain_gpu_write())
                && !st.hw.gpu_restore_attempted_this_tick()
            {
                let was_pending = st.pending_gpu_restore;
                match Self::try_restore_gpu_after_override(st, false) {
                    GpuRestoreOutcome::VerifiedRestored | GpuRestoreOutcome::NotOwned => {
                        if was_pending
                            && st
                                .faults
                                .get("restore")
                                .is_some_and(|m| m.contains("gpu_limit_w:") && !m.contains("; "))
                        {
                            st.faults.remove("restore");
                        }
                    }
                    GpuRestoreOutcome::SuppressedThermalDemand => {}
                    GpuRestoreOutcome::DeferredOrFailed(e) => {
                        st.faults
                            .entry("restore".into())
                            .or_insert_with(|| format!("incomplete hardware restoration: {e}"));
                    }
                }
            }
        }
    }

    /// Dispatch any manual/saved non-stock GPU power override with strict serialization of any
    /// prior unresolved GPU operation (`R16-02`), authoritative fresh-readback `PendingGpuDispatch`
    /// persistence (`R15-03`, `R15-06`), and optional `lower_only` thermal-demand enforcement (`R16-06`).
    pub(super) fn dispatch_manual_gpu_write(
        st: &mut Inner,
        watts: u32,
        reapply: bool,
        lower_only: bool,
    ) -> Result<GpuManualWriteOutcome, String> {
        // 1. Strict serialization (`R16-02`): reconcile any unresolved prior GPU dispatch FIRST
        //    (hydrating from disk if needed) and REFUSE to queue a second NVML write until the
        //    prior operation has cleanly reconciled!
        if st.pending_gpu_clamp_tier == 0
            && st.pending_gpu_clamp_pre_state.is_none()
            && let Some(disk_dispatch) = st.hw.load_pending_gpu_dispatch()
        {
            st.pending_gpu_clamp_tier = disk_dispatch.tier;
            st.pending_gpu_clamp_target_w = Some(disk_dispatch.target_w);
            st.pending_gpu_clamp_pre_state = Some(PreDispatchGpuState {
                prev_managed: disk_dispatch.prev_managed,
                prev_pending_restore: disk_dispatch.prev_pending_restore,
                prev_obligation: disk_dispatch.prev_obligation,
                pre_dispatch_w: disk_dispatch.pre_dispatch_w,
                op_kind: disk_dispatch.op_kind,
            });
            st.pending_gpu_clamp_since = Some(st.now());
        }
        if st.pending_gpu_clamp_tier > 0 || st.pending_gpu_clamp_pre_state.is_some() {
            let _ = reconcile_pending_gpu_clamp(st, st.now(), effective_guard_cap(st).is_some());
        }
        if st.pending_gpu_clamp_tier > 0
            || st.pending_gpu_clamp_pre_state.is_some()
            || st.hw.load_pending_gpu_dispatch().is_some()
        {
            return Err(
                "GPU power write deferred until prior pending GPU operation reconciles".into(),
            );
        }

        // 2. Capture complete pre-dispatch ownership snapshot and persist a fresh authoritative
        //    `PendingGpuDispatch` BEFORE queueing NVML. Pass active Thermal Guard cap so the
        //    setter re-evaluates GPU thermal demand on the authoritative fresh pre-dispatch
        //    temperature (`R17-01`) and rejects below-floor `< 80W` readbacks without persisting
        //    invalid config (`R17-02`).
        let active_guard_cap_c = effective_guard_cap(st);
        let prev_managed = st.managed_gpu;
        let prev_pending_restore = st.pending_gpu_restore;
        let prev_obligation = st.hw.load_gpu_restore_obligation();
        let op_kind = if lower_only {
            PendingGpuOpKind::LowerOnly
        } else {
            PendingGpuOpKind::ExactSet
        };
        let persist_ctx = GpuClampPersistCtx {
            prev_managed,
            prev_pending_restore,
            prev_obligation,
            tier: 0,
            persist_pending_record: true,
            op_kind,
        };
        st.managed_gpu = true;
        let res = if reapply {
            st.hw
                .reapply_gpu_override_limit_w_with_persist(watts, persist_ctx, active_guard_cap_c)
        } else {
            st.hw.set_gpu_power_limit_w_with_persist(
                watts,
                persist_ctx,
                lower_only,
                active_guard_cap_c,
            )
        };
        if st.hw.last_gpu_write_thermal_demand() {
            st.gpu_thermal_demand_active = true;
        }
        match res {
            Ok(GpuManualWriteOutcome::SuppressedNotLower {
                target_w,
                cur_w,
                thermal_demand_triggered,
            }) => {
                // Authoritative fresh pre-dispatch sample was already `<= target_w` (or GPU became
                // hot at the authoritative read) -> 0 NVML writes, 0 cooldown burn, clean rollback!
                st.managed_gpu = prev_managed;
                if thermal_demand_triggered {
                    st.gpu_thermal_demand_active = true;
                }
                Ok(GpuManualWriteOutcome::SuppressedNotLower {
                    target_w,
                    cur_w,
                    thermal_demand_triggered,
                })
            }
            Ok(GpuManualWriteOutcome::AppliedOutOfBand(actual_w)) => {
                // Hardware WAS modified below `MIN_SAFE_GPU_LIMIT_W` (e.g. `150W -> 79W`) during a
                // hot manual write (`R17-02`): keep ownership & disk restoration obligation, arm
                // watchdog + below-floor fault WITHOUT persisting `< 80W` to config or issuing an
                // upward hot write, and surface an explicit error to the IPC caller!
                let now = st.now();
                st.managed_gpu = true;
                st.pending_gpu_restore = true;
                st.gpu_below_floor_active = true;
                st.gpu_tier2_since.get_or_insert(now);
                let msg = format!(
                    "GPU power limit write landed below mandatory safety floor ({actual_w}W < {MIN_SAFE_GPU_LIMIT_W}W); retaining stock restoration obligation without persisting invalid limit"
                );
                st.faults.insert("gpu_clamp".into(), msg.clone());
                refresh_thermal_guard_note(st);
                Err(msg)
            }
            Ok(GpuManualWriteOutcome::Applied(applied)) => {
                let untouched = !st.hw.last_gpu_write_touched_hw()
                    || st.hw.last_gpu_pre_write_w() == Some(applied);
                if untouched {
                    st.managed_gpu = prev_managed;
                }
                if applied >= MIN_SAFE_GPU_LIMIT_W {
                    st.gpu_below_floor_active = false;
                    st.faults.remove("gpu_clamp");
                }
                Ok(GpuManualWriteOutcome::Applied(applied))
            }
            Err(e) => {
                Self::sync_gpu_fault(st);
                if e.contains("failed to persist pending GPU dispatch")
                    || e.contains("failed to persist GPU restoration obligation")
                {
                    st.faults.insert("boot_defaults".into(), e.clone());
                }
                if st.hw.has_uncertain_gpu_write() || st.hw.last_gpu_write_touched_hw() {
                    if st.pending_gpu_clamp_tier == 0 && st.pending_gpu_clamp_pre_state.is_none() {
                        let pre_dispatch_w = st.hw.last_gpu_pre_write_w().unwrap_or(watts);
                        let effective_op_kind = if st.hw.last_gpu_write_lower_only() {
                            PendingGpuOpKind::LowerOnly
                        } else {
                            op_kind
                        };
                        st.pending_gpu_clamp_pre_state = Some(PreDispatchGpuState {
                            prev_managed,
                            prev_pending_restore,
                            prev_obligation,
                            pre_dispatch_w,
                            op_kind: effective_op_kind,
                        });
                    }
                    let target_w = st.hw.last_dispatched_gpu_target_w().unwrap_or(watts);
                    st.pending_gpu_clamp_target_w.get_or_insert(target_w);
                    if st.cfg.data.power.gpu_limit_w.is_none() {
                        st.pending_gpu_restore = true;
                    }
                    if e.contains("below safety floor") {
                        st.gpu_below_floor_active = true;
                        st.pending_gpu_restore = true;
                        st.gpu_tier2_since.get_or_insert(st.now());
                        st.faults.insert("gpu_clamp".into(), e.clone());
                    }
                } else {
                    st.managed_gpu = prev_managed;
                    clear_unowned_gpu_obligation(st, prev_obligation);
                }
                Err(e)
            }
        }
    }
}

fn clear_unowned_gpu_obligation(st: &mut Inner, prev_obligation: bool) {
    if st.pending_gpu_clamp_pre_state.is_none() {
        let target_ob = prev_obligation || st.managed_gpu || st.pending_gpu_restore;
        if let Err(e) = st.hw.set_pending_gpu_dispatch(None, Some(target_ob)) {
            st.faults.insert(
                "boot_defaults".into(),
                format!("failed to clear GPU restoration obligation after failed write: {e}"),
            );
        } else if st
            .faults
            .get("boot_defaults")
            .is_some_and(|m| m.starts_with("failed to clear GPU restoration obligation"))
        {
            st.faults.remove("boot_defaults");
        }
    }
}

fn parse_u32(val: &serde_json::Value, field: &str) -> Result<u32, String> {
    if let Some(n) = val.as_u64() {
        return Ok(n.min(u32::MAX as u64) as u32);
    }
    if let Some(f) = val.as_f64()
        && f >= 0.0
    {
        return Ok(f.round().min(u32::MAX as f64) as u32);
    }
    if let Some(s) = val.as_str()
        && let Ok(n) = s.trim().parse::<u32>()
    {
        return Ok(n);
    }
    Err(format!("{field} must be a positive integer"))
}

fn parse_bool(val: &serde_json::Value, field: &str) -> Result<bool, String> {
    if let Some(b) = val.as_bool() {
        return Ok(b);
    }
    if let Some(n) = val.as_u64() {
        return Ok(n != 0);
    }
    if let Some(s) = val.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => return Ok(true),
            "0" | "false" | "off" | "no" => return Ok(false),
            _ => {}
        }
    }
    Err(format!("{field} must be a boolean"))
}
