//! Intel RAPL (MSR + MMIO), `cpufreq` governor/EPP, `intel_pstate`, and `proc_thermal` TCC controls.
//!
//! Caches slow-changing sysfs power knobs with a 5s TTL and invalidates immediately on any
//! `set_*` write to eliminate redundant per-tick sysfs open/read/close syscalls.

use super::Hardware;
use super::sysfs::{read_fd_u64, read_trimmed, read_u64, write_sysfs_if_changed};
use crate::protocol::{
    MIN_SAFE_CPU_PL1_W, MIN_SAFE_CPU_PL2_W, MIN_SAFE_MAX_PERF_PCT, MIN_SAFE_PL1_WINDOW_US,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POWER_KNOBS_TTL: Duration = Duration::from_secs(5);
/// Documented Intel RAPL time-window hardware quantization bound (`drivers/powercap/intel_rapl_common.c`
/// integer-divides `time_unit = 1_000_000 / 1024 = 976 µs`, so `2^11 * 976 = 1_998_848 µs` for a
/// nominal `2_000_000 µs` request — an exact `1_152 µs` gap). Bounding the floor to `2_000 µs`
/// (`1_998_000 µs`) accepts Intel's true 2.0 s quantum while rejecting genuine sub-floor drops
/// such as `1_900_000 µs` or the next lower RAPL step (`1_749_056 µs`) (`R15-07`).
const RAPL_WINDOW_FLOOR_QUANT_TOL_US: u64 = 2_000;

#[derive(Debug, Clone)]
pub(crate) struct CachedPowerKnobs {
    pub msr1: Option<u32>,
    pub msr2: Option<u32>,
    pub mmio1: Option<u32>,
    pub mmio2: Option<u32>,
    pub governor: Option<String>,
    pub epp: Option<String>,
    pub turbo_enabled: Option<bool>,
    pub hwp_dynamic_boost: Option<bool>,
    pub tcc_offset_c: Option<u8>,
}

impl Hardware {
    pub(crate) fn invalidate_power_knobs(&mut self) {
        self.cached_power_knobs = None;
    }

    #[cfg(test)]
    pub fn power_telemetry_sweep_count(&self) -> u64 {
        self.power_knobs_sweeps
    }

    pub(crate) fn read_power_knobs_cached(&mut self) -> CachedPowerKnobs {
        let now = Instant::now();
        if let Some((ts, ref cached)) = self.cached_power_knobs
            && now.duration_since(ts) < POWER_KNOBS_TTL
        {
            return cached.clone();
        }
        #[cfg(test)]
        {
            self.power_knobs_sweeps = self.power_knobs_sweeps.saturating_add(1);
        }
        let (msr1, msr2) = self.get_cpu_pl_msr();
        let (mmio1, mmio2) = self.get_cpu_pl_mmio();
        let knobs = CachedPowerKnobs {
            msr1,
            msr2,
            mmio1,
            mmio2,
            governor: self.get_governor(),
            epp: self.get_epp(),
            turbo_enabled: self.get_turbo_enabled(),
            hwp_dynamic_boost: self.get_hwp_dynamic_boost(),
            tcc_offset_c: self.get_tcc_offset_c(),
        };
        self.cached_power_knobs = Some((now, knobs.clone()));
        knobs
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

    pub fn rapl_msr_touched(&self) -> bool {
        self.rapl_msr_touched
    }

    pub fn rapl_mmio_touched(&self) -> bool {
        self.rapl_mmio_touched
    }

    pub fn last_rapl_any_touched(&self) -> bool {
        self.last_rapl_any_touched
    }

    pub fn clear_rapl_touched(&mut self) {
        self.rapl_msr_touched = false;
        self.rapl_mmio_touched = false;
        self.last_rapl_any_touched = false;
    }

    pub fn clear_rapl_msr_touched(&mut self) {
        self.rapl_msr_touched = false;
    }

    pub fn clear_rapl_mmio_touched(&mut self) {
        self.rapl_mmio_touched = false;
    }

    pub fn has_rapl_msr(&self) -> bool {
        self.rapl_msr_pkg.is_some()
    }

    pub fn has_rapl_mmio(&self) -> bool {
        self.rapl_mmio_pkg.is_some()
    }

    pub fn has_rapl_msr_enabled_file(&self) -> bool {
        self.rapl_msr_pkg
            .as_ref()
            .is_some_and(|d| d.join("enabled").exists())
    }

    pub fn has_rapl_mmio_enabled_file(&self) -> bool {
        self.rapl_mmio_pkg
            .as_ref()
            .is_some_and(|d| d.join("enabled").exists())
    }

    pub fn has_rapl_msr_window_file(&self) -> bool {
        self.rapl_msr_pkg
            .as_ref()
            .is_some_and(|d| d.join("constraint_0_time_window_us").exists())
    }

    pub fn has_rapl_mmio_window_file(&self) -> bool {
        self.rapl_mmio_pkg
            .as_ref()
            .is_some_and(|d| d.join("constraint_0_time_window_us").exists())
    }

    pub fn has_rapl_msr_constraint(&self, idx: u8) -> bool {
        self.rapl_msr_pkg
            .as_ref()
            .is_some_and(|d| d.join(format!("constraint_{idx}_power_limit_uw")).exists())
    }

    pub fn has_rapl_mmio_constraint(&self, idx: u8) -> bool {
        self.rapl_mmio_pkg
            .as_ref()
            .is_some_and(|d| d.join(format!("constraint_{idx}_power_limit_uw")).exists())
    }

    fn write_rapl_dir(&self, dir: &Path, idx: u8, watts: u32) -> (bool, Result<u32, String>) {
        self.write_rapl_dir_with_enable(dir, idx, watts, true)
    }

    fn write_rapl_dir_with_enable(
        &self,
        dir: &Path,
        idx: u8,
        watts: u32,
        force_enable: bool,
    ) -> (bool, Result<u32, String>) {
        let mut touched = false;
        let enabled = dir.join("enabled");
        if force_enable && enabled.exists() {
            // Propagate RAPL domain enable failures instead of discarding them (`R10-07`).
            match write_sysfs_if_changed(&enabled, "1", self.dry_run) {
                Ok(wrote) => {
                    if wrote {
                        touched = true;
                    }
                }
                Err(e) => return (touched, Err(e)),
            }
            if !self.dry_run && read_u64(&enabled) != Some(1) {
                return (
                    touched,
                    Err(format!("{} did not confirm enabled=1", enabled.display())),
                );
            }
        }
        let target = dir.join(format!("constraint_{idx}_power_limit_uw"));
        if target.exists() {
            let uw_str = ((watts as u64) * 1_000_000).to_string();
            match write_sysfs_if_changed(&target, &uw_str, self.dry_run) {
                Ok(wrote) => {
                    if wrote {
                        touched = true;
                    }
                }
                Err(e) => return (touched, Err(e)),
            }
            if !self.dry_run {
                let safety_floor = if idx == 0 {
                    MIN_SAFE_CPU_PL1_W
                } else {
                    MIN_SAFE_CPU_PL2_W
                };
                // Verify post-write RAPL readback: separate hard safety floor (`>= 30W` PL1 /
                // `>= 45W` PL2, checked in microwatts so even `29.6W` cannot round up past 30W)
                // from `±2W` convergence tolerance, and return actual measured watts (`R10-07`, `R15-07`).
                #[cfg(test)]
                let actual_uw_opt = (if idx == 0 {
                    self.rapl_pl_readback_override_uw.0
                } else {
                    self.rapl_pl_readback_override_uw.1
                })
                .or_else(|| read_u64(&target));
                #[cfg(not(test))]
                let actual_uw_opt = read_u64(&target);
                let Some(actual_uw) = actual_uw_opt else {
                    return (
                        touched,
                        Err(format!("{} readback failed after write", target.display())),
                    );
                };
                let actual_w = ((actual_uw + 500_000) / 1_000_000) as u32;
                if watts >= safety_floor && actual_uw < (safety_floor as u64) * 1_000_000 {
                    return (
                        touched,
                        Err(format!(
                            "{} write ({watts}W) readback {actual_w}W ({actual_uw}uW) is below mandatory safety floor ({safety_floor}W)",
                            target.display()
                        )),
                    );
                }
                if actual_w.abs_diff(watts) > 2 {
                    return (
                        touched,
                        Err(format!(
                            "{} write ({watts}W) did not converge (readback {actual_w}W)",
                            target.display()
                        )),
                    );
                }
                return (touched, Ok(actual_w));
            }
            (touched, Ok(watts))
        } else {
            (touched, Err(format!("{} not found", target.display())))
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

    pub fn set_cpu_pl_msr_watts(&mut self, idx: u8, watts: u32) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let Some(dir) = self.rapl_msr_pkg.clone() else {
            return Err("no Intel RAPL MSR powercap interface found".into());
        };
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let (touched, res) = self.write_rapl_dir(&dir, idx, clamped);
        if touched {
            self.rapl_msr_touched = true;
            self.last_rapl_any_touched = true;
        }
        self.invalidate_power_knobs();
        res.map(|_| ())
    }

    pub fn set_cpu_pl_mmio_watts(&mut self, idx: u8, watts: u32) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let Some(dir) = self.rapl_mmio_pkg.clone() else {
            return Err("no Intel RAPL MMIO powercap interface found".into());
        };
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let (touched, res) = self.write_rapl_dir(&dir, idx, clamped);
        if touched {
            self.rapl_mmio_touched = true;
            self.last_rapl_any_touched = true;
        }
        self.invalidate_power_knobs();
        res.map(|_| ())
    }

    /// Stock-recovery RAPL watt restoration (`R12-08`, `R16-01`):
    /// - NEVER forces `enabled` from `0 -> 1` when the original boot `enabled` baseline is
    ///   unknown (`None`) or boot-disabled (`Some(false)`).
    /// - Skips touching an already-disabled domain whose watts already match `stock_w`.
    /// - When watts differ while `default_enabled` is `None` or `Some(false)`, writes ONLY the
    ///   constraint file without enabling the domain and verifies a previously disabled domain
    ///   stayed `enabled=0`.
    pub fn restore_cpu_pl_domain_stock(
        &mut self,
        is_mmio: bool,
        idx: u8,
        stock_w: u32,
        default_enabled: Option<bool>,
    ) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let Some(dir) = (if is_mmio {
            self.rapl_mmio_pkg.clone()
        } else {
            self.rapl_msr_pkg.clone()
        }) else {
            return Err(if is_mmio {
                "no Intel RAPL MMIO powercap interface found".into()
            } else {
                "no Intel RAPL MSR powercap interface found".into()
            });
        };
        let clamped = self.clamp_cpu_pl_watts(idx, stock_w);
        let enabled_path = dir.join("enabled");
        let has_enabled = enabled_path.exists();
        let live_en = if has_enabled {
            read_u64(&enabled_path).map(|v| v != 0)
        } else {
            None
        };
        let live_w = Self::read_rapl_watts(&Some(dir.clone()), idx);
        let touched_before = if is_mmio {
            self.rapl_mmio_touched
        } else {
            self.rapl_msr_touched
        };

        // Already disabled at stock watts when boot enable state was disabled or unknown ->
        // leave the domain completely untouched (never risk flipping `enabled` 0 -> 1).
        if default_enabled != Some(true)
            && live_en == Some(false)
            && live_w == Some(clamped)
            && (default_enabled.is_none() || !touched_before)
        {
            return Ok(());
        }

        // Only force `enabled=1` during stock recovery when the captured boot baseline explicitly
        // confirmed `Some(true)`! When `None` (unknown) or `Some(false)`, preserve live enable state.
        let force_enable = default_enabled == Some(true);
        let (touched, res) = self.write_rapl_dir_with_enable(&dir, idx, clamped, force_enable);
        if touched {
            if is_mmio {
                self.rapl_mmio_touched = true;
            } else {
                self.rapl_msr_touched = true;
            }
            self.last_rapl_any_touched = true;
        }
        self.invalidate_power_knobs();
        res?;
        if !self.dry_run
            && !force_enable
            && live_en == Some(false)
            && read_u64(&enabled_path) != Some(0)
        {
            return Err(format!(
                "{} unexpectedly changed from enabled=0 while restoring stock without a verified enable baseline",
                enabled_path.display()
            ));
        }
        Ok(())
    }

    pub fn has_max_perf_pct(&self) -> bool {
        self.roots
            .cpu_base
            .join("intel_pstate/max_perf_pct")
            .exists()
    }

    pub fn set_cpu_pl_watts(&mut self, idx: u8, watts: u32) -> Result<u32, String> {
        self.set_cpu_pl_watts_domains(idx, watts, true, true)
    }

    /// Set CPU RAPL power limit on explicitly permitted domains (`allow_msr`, `allow_mmio`),
    /// returning the effective measured watts across written domains (`R15-02`, `R15-07`).
    pub fn set_cpu_pl_watts_domains(
        &mut self,
        idx: u8,
        watts: u32,
        allow_msr: bool,
        allow_mmio: bool,
    ) -> Result<u32, String> {
        self.last_rapl_any_touched = false;
        let clamped = self.clamp_cpu_pl_watts(idx, watts);
        let mut attempted = 0usize;
        let mut measured_w: Option<u32> = None;
        let mut errs: Vec<String> = Vec::new();

        if allow_msr && let Some(dir) = self.rapl_msr_pkg.clone() {
            attempted += 1;
            let (touched, res) = self.write_rapl_dir(&dir, idx, clamped);
            if touched {
                self.rapl_msr_touched = true;
                self.last_rapl_any_touched = true;
            }
            match res {
                Ok(actual) => {
                    measured_w = Some(measured_w.map_or(actual, |prev| prev.min(actual)));
                }
                Err(e) => errs.push(format!("MSR: {e}")),
            }
        }
        if allow_mmio && let Some(dir) = self.rapl_mmio_pkg.clone() {
            attempted += 1;
            let (touched, res) = self.write_rapl_dir(&dir, idx, clamped);
            if touched {
                self.rapl_mmio_touched = true;
                self.last_rapl_any_touched = true;
            }
            match res {
                Ok(actual) => {
                    measured_w = Some(measured_w.map_or(actual, |prev| prev.min(actual)));
                }
                Err(e) => errs.push(format!("MMIO: {e}")),
            }
        }
        self.invalidate_power_knobs();
        if attempted == 0 {
            Err("no Intel RAPL powercap interface found".into())
        } else if errs.is_empty() {
            Ok(measured_w.unwrap_or(clamped))
        } else {
            Err(errs.join("; "))
        }
    }

    pub fn get_governor(&self) -> Option<String> {
        read_trimmed(&self.roots.cpu_base.join("cpu0/cpufreq/scaling_governor"))
    }

    pub fn governor_choices(&self) -> Vec<String> {
        self.cached_gov_choices.clone()
    }

    pub fn set_governor(&mut self, gov: &str) -> Result<(), String> {
        if !self.cached_gov_choices.iter().any(|c| c == gov) {
            return Err(format!("invalid governor '{gov}'"));
        }
        if self.cached_gov_paths.is_empty() {
            return Err("no cpufreq scaling_governor files found".into());
        }
        for p in &self.cached_gov_paths {
            write_sysfs_if_changed(p, gov, self.dry_run)?;
        }
        self.invalidate_power_knobs();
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

    pub fn set_epp(&mut self, epp: &str) -> Result<(), String> {
        if !self.cached_epp_choices.iter().any(|c| c == epp) {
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
        self.invalidate_power_knobs();
        Ok(())
    }

    pub fn get_turbo_enabled(&self) -> Option<bool> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/no_turbo")).map(|v| v == 0)
    }

    pub fn set_turbo_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/no_turbo");
        if !p.exists() {
            return Err("intel_pstate/no_turbo not available".into());
        }
        write_sysfs_if_changed(&p, if enabled { "0" } else { "1" }, self.dry_run)?;
        self.invalidate_power_knobs();
        Ok(())
    }

    pub fn get_rapl_msr_enabled(&self) -> Option<bool> {
        let p = self.rapl_msr_pkg.as_ref()?;
        read_u64(&p.join("enabled")).map(|v| v != 0)
    }

    pub fn get_rapl_mmio_enabled(&self) -> Option<bool> {
        let p = self.rapl_mmio_pkg.as_ref()?;
        read_u64(&p.join("enabled")).map(|v| v != 0)
    }

    fn set_rapl_enabled_dir(&mut self, dir: &Path, enabled: bool) -> Result<(), String> {
        let p = dir.join("enabled");
        if !p.exists() {
            return Err(format!("{} not found", p.display()));
        }
        let val = if enabled { "1" } else { "0" };
        write_sysfs_if_changed(&p, val, self.dry_run)?;
        if !self.dry_run {
            let expected = u64::from(enabled);
            if read_u64(&p) != Some(expected) {
                return Err(format!("{} did not confirm enabled={val}", p.display()));
            }
        }
        self.invalidate_power_knobs();
        Ok(())
    }

    pub fn set_rapl_msr_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let Some(dir) = self.rapl_msr_pkg.clone() else {
            return Err("no Intel RAPL MSR powercap interface found".into());
        };
        self.set_rapl_enabled_dir(&dir, enabled)
    }

    pub fn set_rapl_mmio_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let Some(dir) = self.rapl_mmio_pkg.clone() else {
            return Err("no Intel RAPL MMIO powercap interface found".into());
        };
        self.set_rapl_enabled_dir(&dir, enabled)
    }

    pub fn get_cpu_pl1_window_us(&self) -> Option<u64> {
        self.get_cpu_pl1_window_msr_us()
            .or_else(|| self.get_cpu_pl1_window_mmio_us())
    }

    pub fn get_cpu_pl1_window_msr_us(&self) -> Option<u64> {
        let p = self.rapl_msr_pkg.as_ref()?;
        read_u64(&p.join("constraint_0_time_window_us")).filter(|&v| v > 0)
    }

    pub fn get_cpu_pl1_window_mmio_us(&self) -> Option<u64> {
        let p = self.rapl_mmio_pkg.as_ref()?;
        read_u64(&p.join("constraint_0_time_window_us")).filter(|&v| v > 0)
    }

    pub fn has_cpu_pl1_window_us(&self) -> bool {
        [self.rapl_msr_pkg.as_ref(), self.rapl_mmio_pkg.as_ref()]
            .into_iter()
            .flatten()
            .any(|d| d.join("constraint_0_time_window_us").exists())
    }

    fn write_rapl_window_dir(&self, dir: &Path, us: u64) -> (bool, Result<(), String>) {
        let p = dir.join("constraint_0_time_window_us");
        if !p.exists() {
            return (false, Err(format!("{} not found", p.display())));
        }
        let clamped_u64 = us.clamp(MIN_SAFE_PL1_WINDOW_US, 60_000_000);
        let clamped = clamped_u64.to_string();
        let tol = (clamped_u64 / 20).max(10_000);
        // Hard floor with documented Intel RAPL single-tick quantization tolerance (`1_998_848 µs`
        // for nominal `2_000_000 µs`): rejects genuine sub-floor drops like `1_900_000 µs` (`R15-07`).
        let hard_floor_us = MIN_SAFE_PL1_WINDOW_US.saturating_sub(RAPL_WINDOW_FLOOR_QUANT_TOL_US);
        // Skip hardware write when RAPL's quantized read-back is already within 5% AND meets floor.
        #[cfg(test)]
        let pre_cur = self.rapl_win_readback_override_us.or_else(|| read_u64(&p));
        #[cfg(not(test))]
        let pre_cur = read_u64(&p);
        if let Some(cur) = pre_cur
            && cur >= hard_floor_us
            && cur.abs_diff(clamped_u64) <= tol
        {
            return (false, Ok(()));
        }
        let wrote = match write_sysfs_if_changed(&p, &clamped, self.dry_run) {
            Ok(w) => w,
            Err(e) => return (false, Err(e)),
        };
        if !self.dry_run {
            #[cfg(test)]
            let actual_opt = self.rapl_win_readback_override_us.or_else(|| read_u64(&p));
            #[cfg(not(test))]
            let actual_opt = read_u64(&p);
            let Some(actual) = actual_opt else {
                return (
                    wrote,
                    Err(format!("{} readback failed after write", p.display())),
                );
            };
            if actual < hard_floor_us {
                return (
                    wrote,
                    Err(format!(
                        "{} write ({clamped_u64}us) readback {actual}us is below mandatory window floor ({MIN_SAFE_PL1_WINDOW_US}us)",
                        p.display()
                    )),
                );
            }
            if actual.abs_diff(clamped_u64) > tol {
                return (
                    wrote,
                    Err(format!(
                        "{} write ({clamped_u64}us) did not converge (readback {actual}us)",
                        p.display()
                    )),
                );
            }
        }
        (wrote, Ok(()))
    }

    pub fn set_cpu_pl1_window_msr_us(&mut self, us: u64) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let Some(dir) = self.rapl_msr_pkg.clone() else {
            return Err("no Intel RAPL MSR powercap interface found".into());
        };
        let (touched, res) = self.write_rapl_window_dir(&dir, us);
        if touched {
            self.rapl_msr_touched = true;
            self.last_rapl_any_touched = true;
        }
        res
    }

    pub fn set_cpu_pl1_window_mmio_us(&mut self, us: u64) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let Some(dir) = self.rapl_mmio_pkg.clone() else {
            return Err("no Intel RAPL MMIO powercap interface found".into());
        };
        let (touched, res) = self.write_rapl_window_dir(&dir, us);
        if touched {
            self.rapl_mmio_touched = true;
            self.last_rapl_any_touched = true;
        }
        res
    }

    /// Set `constraint_0_time_window_us` across EVERY applicable RAPL domain (MSR and MMIO),
    /// verifying post-write readback, recording per-domain touches, and aggregating ALL errors —
    /// never suppressing an MMIO failure because MSR succeeded (`R11-07`, `R12-08`).
    pub fn set_cpu_pl1_window_us(&mut self, us: u64) -> Result<(), String> {
        self.set_cpu_pl1_window_us_domains(us, true, true)
    }

    pub fn set_cpu_pl1_window_us_domains(
        &mut self,
        us: u64,
        allow_msr: bool,
        allow_mmio: bool,
    ) -> Result<(), String> {
        self.last_rapl_any_touched = false;
        let mut attempted = 0usize;
        let mut errs: Vec<String> = Vec::new();
        if allow_msr
            && let Some(dir) = self.rapl_msr_pkg.clone()
            && dir.join("constraint_0_time_window_us").exists()
        {
            attempted += 1;
            let (touched, res) = self.write_rapl_window_dir(&dir, us);
            if touched {
                self.rapl_msr_touched = true;
                self.last_rapl_any_touched = true;
            }
            if let Err(e) = res {
                errs.push(format!("MSR: {e}"));
            }
        }
        if allow_mmio
            && let Some(dir) = self.rapl_mmio_pkg.clone()
            && dir.join("constraint_0_time_window_us").exists()
        {
            attempted += 1;
            let (touched, res) = self.write_rapl_window_dir(&dir, us);
            if touched {
                self.rapl_mmio_touched = true;
                self.last_rapl_any_touched = true;
            }
            if let Err(e) = res {
                errs.push(format!("MMIO: {e}"));
            }
        }
        if attempted == 0 {
            Err("constraint_0_time_window_us not available".into())
        } else if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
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
    pub fn set_max_perf_pct(&mut self, pct: u8) -> Result<u8, String> {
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
        if self.dry_run {
            return Ok(target);
        }
        // Fail closed when post-write P-State readback fails OR remains stuck below the intended
        // target (e.g. hardware rejected raising `max_perf_pct` back from 45% to 70%/100%)
        // (`R10-07`, `R14-02`). Readback ABOVE `target` (e.g. OS `min_perf_pct` pinning) is
        // returned honestly so callers can report it.
        let actual = self.get_max_perf_pct().ok_or_else(|| {
            format!("intel_pstate/max_perf_pct readback failed after writing {target}%")
        })?;
        if actual < target {
            return Err(format!(
                "intel_pstate/max_perf_pct remained stuck at {actual}% (below target {target}%)"
            ));
        }
        Ok(actual)
    }

    pub fn get_min_perf_pct(&self) -> Option<u8> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/min_perf_pct"))
            .map(|v| v.clamp(1, 100) as u8)
    }

    pub fn get_hwp_dynamic_boost(&self) -> Option<bool> {
        read_u64(&self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost")).map(|v| v != 0)
    }

    pub fn set_hwp_dynamic_boost(&mut self, enabled: bool) -> Result<(), String> {
        let p = self.roots.cpu_base.join("intel_pstate/hwp_dynamic_boost");
        if !p.exists() {
            return Err("intel_pstate/hwp_dynamic_boost not available".into());
        }
        write_sysfs_if_changed(&p, if enabled { "1" } else { "0" }, self.dry_run)?;
        self.invalidate_power_knobs();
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
            .clone()
            .ok_or_else(|| "proc_thermal TCC interface not found".to_string())?;
        let p = pt.join("tcc_offset_degree_celsius");
        if !p.exists() {
            return Err("tcc_offset_degree_celsius not available".into());
        }
        if !self.probe_tcc_writable() {
            return Err("TCC offset is locked by BIOS firmware".into());
        }
        let clamped = offset.min(15);
        let res = match write_sysfs_if_changed(&p, &clamped.to_string(), self.dry_run) {
            Ok(_) => Ok(()),
            Err(e) => {
                self.tcc_writable = Some(false);
                Err(e)
            }
        };
        self.invalidate_power_knobs();
        res
    }
}
