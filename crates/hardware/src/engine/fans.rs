//! Independent per-fan commands, G-Mode / WMAX coordination, closed-loop RPM control,
//! peak RPM learning, and stalled-fan fault detection.

use super::thermal_guard::refresh_thermal_guard_note;
use super::{ControlEngine, Inner, RPM_STEP_MIN_INTERVAL};
use crate::protocol::{FanConfig, FanMode, pct_to_raw, raw_to_pct};
use std::time::Instant;

impl ControlEngine {
    pub(super) fn cmd_set_fan(
        st: &mut Inner,
        fan: u8,
        mode: FanMode,
        boost_raw: Option<u8>,
        boost_pct: Option<u8>,
        target_rpm: Option<u32>,
    ) -> Result<(), String> {
        let valid = st.hw.fan_indices();
        if !valid.contains(&fan) {
            return Err(format!("fan {fan} not found (available: {valid:?})"));
        }
        let mut entry = st.cfg.data.fan_cfg(fan);
        entry.mode = mode;
        if let Some(raw) = boost_raw {
            entry.boost_raw = raw;
        } else if let Some(pct) = boost_pct {
            entry.boost_raw = pct_to_raw(pct);
        }
        if let Some(rpm) = target_rpm {
            entry.target_rpm = rpm.min(12_000);
        }
        if mode != FanMode::Rpm {
            st.rpm.reset_fan(fan);
        }
        let note = match mode {
            FanMode::Auto => format!("Fan {fan} -> Auto (EC controlled)"),
            FanMode::Max => format!("Fan {fan} -> MAX (255/255)"),
            FanMode::Boost => format!(
                "Fan {fan} -> Boost {}% ({}/255)",
                raw_to_pct(entry.boost_raw),
                entry.boost_raw
            ),
            FanMode::Rpm => format!("Fan {fan} -> Target {} RPM", entry.target_rpm),
        };
        st.cfg.data.fans.insert(fan, entry);

        // If user switches to an individual Boost/RPM/Max channel while `performance` is pinned,
        // release `performance` to `balanced-performance` so Dell EC honors per-fan `fanN_boost`.
        let all_max = !valid.is_empty()
            && valid
                .iter()
                .all(|i| st.cfg.data.fan_cfg(*i).mode == FanMode::Max);
        if mode != FanMode::Auto
            && !all_max
            && st.cfg.data.power.profile.as_deref() == Some("performance")
            && st
                .hw
                .get_profile_choices()
                .iter()
                .any(|c| c == "balanced-performance")
        {
            st.cfg.data.power.profile = Some("balanced-performance".into());
        }

        Self::save_cfg(st);
        Self::apply_thermal_guard(st, false);
        Self::apply_fans(st, true);
        st.last_action_note = Some(note);
        Ok(())
    }

    pub(super) fn cmd_set_all_fans(
        st: &mut Inner,
        mode: FanMode,
        boost_raw: Option<u8>,
        boost_pct: Option<u8>,
        target_rpm: Option<u32>,
    ) -> Result<(), String> {
        let indices = st.hw.fan_indices();
        if indices.is_empty() {
            return Err("no controllable fans discovered".into());
        }
        let mut applied_raw = 0u8;
        let mut applied_rpm = 0u32;
        for fan in indices {
            let mut entry = st.cfg.data.fan_cfg(fan);
            entry.mode = mode;
            if let Some(raw) = boost_raw {
                entry.boost_raw = raw;
            } else if let Some(pct) = boost_pct {
                entry.boost_raw = pct_to_raw(pct);
            }
            if let Some(rpm) = target_rpm {
                entry.target_rpm = rpm.min(12_000);
            }
            applied_raw = entry.boost_raw;
            applied_rpm = entry.target_rpm;
            if mode != FanMode::Rpm {
                st.rpm.reset_fan(fan);
            }
            st.cfg.data.fans.insert(fan, entry);
        }
        if (matches!(mode, FanMode::Boost | FanMode::Rpm)
            || (mode == FanMode::Auto && st.hw.gmode_ready())
            || (mode == FanMode::Max && !st.hw.gmode_ready()))
            && st.cfg.data.power.profile.as_deref() == Some("performance")
            && st
                .hw
                .get_profile_choices()
                .iter()
                .any(|c| c == "balanced-performance")
        {
            st.cfg.data.power.profile = Some("balanced-performance".into());
        }
        Self::save_cfg(st);
        Self::apply_thermal_guard(st, false);
        Self::apply_fans(st, true);
        st.last_action_note = Some(match mode {
            FanMode::Auto => "All fans -> Auto (EC controlled)".into(),
            FanMode::Max => {
                if st.hw.gmode_ready() {
                    "All fans -> MAX · G-Mode ENGAGED (true jet overdrive)".into()
                } else {
                    "All fans -> MAX (255/255 full overdrive)".into()
                }
            }
            FanMode::Boost => format!(
                "All fans -> Boost {}% ({applied_raw}/255)",
                raw_to_pct(applied_raw)
            ),
            FanMode::Rpm => format!("All fans -> Target {applied_rpm} RPM"),
        });
        Ok(())
    }

    pub(super) fn apply_fans(st: &mut Inner, force: bool) {
        let raw_fans = st.hw.read_fans();
        let mut peaks_dirty = false;

        let all_max = !raw_fans.is_empty()
            && raw_fans
                .iter()
                .all(|f| st.cfg.data.fan_cfg(f.index).mode == FanMode::Max);
        let any_manual = raw_fans.iter().any(|f| {
            matches!(
                st.cfg.data.fan_cfg(f.index).mode,
                FanMode::Boost | FanMode::Rpm | FanMode::Max
            )
        });
        let gmode_ready = st.hw.gmode_ready();
        let choices = st.hw.get_profile_choices();
        let has_perf = choices.iter().any(|c| c == "performance");
        let fallback_manual_prof = ["balanced-performance", "balanced"]
            .into_iter()
            .find(|c| choices.iter().any(|ch| ch == c));

        // Coordinate Alienware WMAX platform_profile with fan boost:
        // - If true G-Mode (`force_gmode=1` on G-Series) is armed, `performance` engages G-Mode.
        // - Otherwise (e.g. Alienware x17 R2 where `performance` = 0xA4 fixed quiet table that
        //   ignores `fanN_boost`), any manual fan boost/MAX or Thermal Guard fan ramp MUST run
        //   under `balanced-performance` (0xA1) so Dell EC honors `fan1..4_boost = 0..255`!
        let want_gmode = (all_max || st.guard_gmode) && gmode_ready && has_perf;
        if want_gmode {
            if !st.gmode_engaged || st.hw.get_profile().as_deref() != Some("performance") {
                if st.pre_gmode_profile.is_none() {
                    let cur = st
                        .cfg
                        .data
                        .power
                        .profile
                        .clone()
                        .or_else(|| st.hw.get_profile())
                        .filter(|p| p != "performance")
                        .or_else(|| fallback_manual_prof.map(str::to_string));
                    st.pre_gmode_profile = cur;
                }
                if st.hw.set_profile_force("performance").is_ok() {
                    st.gmode_engaged = true;
                }
            }
        } else if st.gmode_engaged {
            let restore = if any_manual && !all_max {
                fallback_manual_prof.map(str::to_string)
            } else {
                st.cfg
                    .data
                    .power
                    .profile
                    .clone()
                    .filter(|p| p != "performance")
                    .or_else(|| st.pre_gmode_profile.take())
                    .or_else(|| fallback_manual_prof.map(str::to_string))
            };
            if let Some(ref prof) = restore {
                if force {
                    let _ = st.hw.set_profile(prof);
                } else {
                    let _ = st.hw.set_profile_bg(prof);
                }
            }
            st.gmode_engaged = false;
        } else if (any_manual || st.guard_fan_floor > 0)
            && st.hw.get_profile().as_deref() == Some("performance")
            && let Some(prof) = fallback_manual_prof
        {
            if force {
                let _ = st.hw.set_profile(prof);
            } else {
                let _ = st.hw.set_profile_bg(prof);
            }
        }

        let now = Instant::now();
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();
        let max_cpu_rpm = raw_fans
            .iter()
            .filter(|f| f.role == "cpu")
            .map(|f| f.rpm)
            .max()
            .unwrap_or(0);
        let max_gpu_rpm = raw_fans
            .iter()
            .filter(|f| f.role == "gpu")
            .map(|f| f.rpm)
            .max()
            .unwrap_or(0);
        let has_fans = !raw_fans.is_empty();
        let mut fan_errs: Vec<String> = Vec::new();
        let mut stalled_msgs: Vec<String> = Vec::new();
        for fan in raw_fans {
            let sane_ceiling = fan.hw_max_rpm.saturating_mul(3).clamp(6000, 10000);
            let prev_peak = st
                .cfg
                .data
                .learned_max_rpm
                .get(&fan.index)
                .copied()
                .unwrap_or(0)
                .min(sane_ceiling);
            let observed_max = fan.hw_max_rpm.max(prev_peak).max(fan.rpm.min(sane_ceiling));
            if fan.rpm_ok
                && fan.rpm <= sane_ceiling
                && fan.rpm > prev_peak.saturating_add(100)
                && fan.rpm > fan.hw_max_rpm
            {
                st.cfg.data.learned_max_rpm.insert(fan.index, fan.rpm);
                peaks_dirty = true;
            }

            let cfg: FanConfig = st.cfg.data.fan_cfg(fan.index);
            let desired_raw: u8 = match cfg.mode {
                FanMode::Auto => 0,
                FanMode::Boost => cfg.boost_raw,
                FanMode::Max => 255,
                FanMode::Rpm => {
                    if !fan.rpm_ok {
                        fan.boost_raw
                    } else {
                        let res = st.rpm.step_rate_limited(
                            fan.index,
                            cfg.target_rpm,
                            fan.rpm,
                            fan.boost_raw,
                            observed_max,
                            now,
                            RPM_STEP_MIN_INTERVAL,
                        );
                        res.next_boost
                    }
                }
            };
            let effective_raw = desired_raw.max(st.guard_fan_floor);

            if (force || fan.boost_raw != effective_raw)
                && let Err(e) = st.hw.set_fan_boost(fan.index, effective_raw)
            {
                fan_errs.push(e);
            }

            // Detect stalled / dead / disconnected fans (0 RPM while warm, boosted, or sibling fast)
            let sibling_fast = if fan.role == "cpu" {
                max_cpu_rpm >= 2000
            } else {
                max_gpu_rpm >= 2000
            };
            let expect_spinning = cpu_temp_c.is_some_and(|t| t >= 65.0)
                || effective_raw >= 128
                || cfg.mode == FanMode::Max
                || sibling_fast;
            if fan.rpm == 0 && expect_spinning {
                let cnt = st.fan_stall_ticks.entry(fan.index).or_insert(0);
                *cnt = cnt.saturating_add(1);
                if *cnt >= 3 || cpu_temp_c.is_some_and(|t| t >= 80.0) {
                    stalled_msgs.push(format!(
                        "{} (Fan {}) reads 0 RPM while system is warm/active — check fan hardware or sensor",
                        fan.label, fan.index
                    ));
                }
            } else {
                st.fan_stall_ticks.remove(&fan.index);
            }
        }
        if fan_errs.is_empty() {
            st.faults.remove("fans");
        } else {
            st.faults.insert("fans".into(), fan_errs.join("; "));
        }
        // Record confirmed fan actuator outcome for Thermal Guard status reporting (`R10-07`).
        if st.guard_fan_floor > 0 {
            st.guard_fans_applied = Some(fan_errs.is_empty() && has_fans);
        } else {
            st.guard_fans_applied = None;
        }
        refresh_thermal_guard_note(st);
        if stalled_msgs.is_empty() {
            st.faults.remove("fan_stall");
        } else {
            st.faults
                .insert("fan_stall".into(), stalled_msgs.join("; "));
        }

        if peaks_dirty {
            Self::save_cfg(st);
        }
    }
}
