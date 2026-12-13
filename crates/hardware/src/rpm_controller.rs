//! Independent per-fan closed-loop RPM controller.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const RPM_DEADBAND: i32 = 120;
pub const MAX_STEP_PER_TICK: i32 = 32;

#[derive(Debug, Clone, Default)]
pub struct RpmChannelState {
    pub initialized: bool,
    pub last_target_rpm: u32,
    pub commanded_boost: u8,
    pub ec_floor_active: bool,
    pub at_physical_max: bool,
    pub last_step_at: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct RpmController {
    channels: BTreeMap<u8, RpmChannelState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpmStepResult {
    pub next_boost: u8,
    pub ec_floor_active: bool,
    pub at_physical_max: bool,
}

impl RpmController {
    pub fn reset_fan(&mut self, fan: u8) {
        self.channels.remove(&fan);
    }

    pub fn state(&self, fan: u8) -> Option<&RpmChannelState> {
        self.channels.get(&fan)
    }

    /// Rate-limited closed-loop step for the live daemon loop so rapid IPC requests
    /// cannot double-step a fan faster than the EC spins up.
    #[allow(clippy::too_many_arguments)]
    pub fn step_rate_limited(
        &mut self,
        fan: u8,
        target_rpm: u32,
        measured_rpm: u32,
        current_boost: u8,
        observed_max_rpm: u32,
        now: Instant,
        min_interval: Duration,
    ) -> RpmStepResult {
        if let Some(st) = self.channels.get(&fan)
            && st.initialized
            && st.last_target_rpm.abs_diff(target_rpm) < 600
            && let Some(prev_t) = st.last_step_at
            && now.duration_since(prev_t) < min_interval
        {
            return RpmStepResult {
                next_boost: st.commanded_boost,
                ec_floor_active: st.ec_floor_active,
                at_physical_max: st.at_physical_max,
            };
        }
        let res = self.step(
            fan,
            target_rpm,
            measured_rpm,
            current_boost,
            observed_max_rpm,
        );
        if let Some(st) = self.channels.get_mut(&fan) {
            st.last_step_at = Some(now);
        }
        res
    }

    pub fn step(
        &mut self,
        fan: u8,
        target_rpm: u32,
        measured_rpm: u32,
        current_boost: u8,
        observed_max_rpm: u32,
    ) -> RpmStepResult {
        let max_rpm = observed_max_rpm.max(measured_rpm).max(3000) as f64;
        let st = self.channels.entry(fan).or_default();

        if !st.initialized || st.last_target_rpm.abs_diff(target_rpm) >= 600 {
            let ff = if target_rpm == 0 {
                0
            } else {
                ((target_rpm as f64 / max_rpm) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            st.initialized = true;
            st.last_target_rpm = target_rpm;
            st.commanded_boost = ff;
            st.ec_floor_active = ff == 0 && measured_rpm > target_rpm.saturating_add(200);
            st.at_physical_max = ff == 255 && target_rpm > measured_rpm.saturating_add(200);
            return RpmStepResult {
                next_boost: ff,
                ec_floor_active: st.ec_floor_active,
                at_physical_max: st.at_physical_max,
            };
        }

        let base_boost = current_boost as i32;
        let err = (target_rpm as i32) - (measured_rpm as i32);

        let next_boost = if target_rpm == 0 {
            0
        } else if err.abs() <= RPM_DEADBAND {
            base_boost.clamp(0, 255) as u8
        } else {
            let rpm_per_raw = (max_rpm / 255.0).max(10.0);
            let raw_delta = (err as f64) / (rpm_per_raw * 1.45);
            let mut step = raw_delta.round() as i32;
            if step == 0 {
                step = if err > 0 { 1 } else { -1 };
            }
            step = step.clamp(-MAX_STEP_PER_TICK, MAX_STEP_PER_TICK);
            (base_boost + step).clamp(0, 255) as u8
        };

        st.last_target_rpm = target_rpm;
        st.commanded_boost = next_boost;
        st.ec_floor_active = next_boost == 0 && measured_rpm > target_rpm.saturating_add(200);
        st.at_physical_max = next_boost == 255 && target_rpm > measured_rpm.saturating_add(200);

        RpmStepResult {
            next_boost,
            ec_floor_active: st.ec_floor_active,
            at_physical_max: st.at_physical_max,
        }
    }
}
