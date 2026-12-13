//! Kernel speed optimization, non-blocking SSD TRIM / cache maintenance,
//! and AlienFX RGB lighting command handlers.

use super::{ControlEngine, Inner, MAINT_ACTION_COOLDOWN, now_epoch_ms};
use crate::protocol::{LightCommand, LightZone, OptimizeAction, normalize_color};
use crate::sys_opt::{
    ProcRoots, TrimOutcome, apply_optimize_speed, drop_page_cache, reset_speed_defaults,
    trim_nvme_for_roots,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Instant;

impl ControlEngine {
    pub(super) fn spawn_background_trim(
        self: &Arc<Self>,
        proc_roots: ProcRoots,
        dry_run: bool,
    ) -> Result<String, String> {
        if dry_run {
            return match trim_nvme_for_roots(&proc_roots, true) {
                TrimOutcome::Succeeded(msg) | TrimOutcome::Skipped(msg) => Ok(msg),
                TrimOutcome::Failed(e) => Err(format!("TRIM failed: {e}")),
            };
        }
        if self
            .trim_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok("already running in background".to_string());
        }
        #[cfg(test)]
        if self.fail_maint_spawn.load(Ordering::SeqCst) {
            self.trim_running.store(false, Ordering::SeqCst);
            return Err("failed to start background TRIM: injected spawn failure".into());
        }
        let eng = Arc::clone(self);
        if let Err(e) = thread::Builder::new()
            .name("ac-trim".into())
            .spawn(move || {
                let outcome = match trim_nvme_for_roots(&proc_roots, false) {
                    TrimOutcome::Succeeded(msg) => (
                        msg.clone(),
                        format!("NVMe TRIM complete: {msg}"),
                        true,
                        None,
                    ),
                    TrimOutcome::Skipped(reason) => (
                        format!("skipped ({reason})"),
                        format!("NVMe TRIM skipped: {reason}"),
                        true,
                        None,
                    ),
                    TrimOutcome::Failed(e) => (
                        format!("failed ({e})"),
                        format!("NVMe TRIM failed: {e}"),
                        false,
                        Some(format!("TRIM failed: {e}")),
                    ),
                };
                let (state_gen, snap) = {
                    let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.last_trim_result = Some(outcome.0);
                    g.last_optimize_ts_ms = Some(now_epoch_ms());
                    g.last_action_note = Some(outcome.1);
                    g.last_action_domain = Some("optimize".into());
                    g.last_action_ok = outcome.2;
                    if let Some(ref err_msg) = outcome.3 {
                        g.faults.insert("optimize".into(), err_msg.clone());
                    } else {
                        g.faults.remove("optimize");
                    }
                    // Clear `trim_running` INSIDE the locked completion update immediately before
                    // building the completion snapshot so no intervening reader can pair the start
                    // note with `maint_running: false` (`R16-09`).
                    eng.trim_running.store(false, Ordering::SeqCst);
                    eng.build_snapshot_locked(&mut g, outcome.3)
                };
                eng.publish_snapshot(state_gen, snap, true);
            })
        {
            self.trim_running.store(false, Ordering::SeqCst);
            return Err(format!("failed to start background TRIM: {e}"));
        }
        Ok("running in background (non-blocking)".to_string())
    }

    pub(super) fn spawn_background_maint(
        self: &Arc<Self>,
        proc_roots: ProcRoots,
        run_boost_trim: bool,
    ) -> Result<String, String> {
        if self
            .maint_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok("maintenance already running in background".to_string());
        }
        #[cfg(test)]
        if self.fail_maint_spawn.load(Ordering::SeqCst) {
            self.maint_running.store(false, Ordering::SeqCst);
            return Err("failed to start maintenance worker: injected spawn failure".into());
        }
        let eng = Arc::clone(self);
        if let Err(e) = thread::Builder::new()
            .name("ac-maint".into())
            .spawn(move || {
                // Track succeeded, skipped, and failed maintenance steps independently so a failed
                // TRIM or cache-drop step NEVER reports `last_action_ok = true` (`R13-13`).
                let mut succeeded = Vec::new();
                let mut skipped = Vec::new();
                let mut failed = Vec::new();
                if run_boost_trim {
                    succeeded.push("VM+NVMe tuned".to_string());
                }
                match drop_page_cache(&proc_roots, false) {
                    Ok(n) if n.to_ascii_lowercase().contains("unavailable") => skipped.push(n),
                    Ok(n) => succeeded.push(n),
                    Err(e) => failed.push(format!("cache drop failed: {e}")),
                }
                let mut trim_res: Option<String> = None;
                if run_boost_trim {
                    // Quick Boost performs strictly reversible performance maintenance (`R12-07`):
                    // VM+NVMe tuning, page-cache drop, and SSD TRIM — never irreversible journal vacuuming.
                    match trim_nvme_for_roots(&proc_roots, false) {
                        TrimOutcome::Succeeded(t) => {
                            trim_res = Some(t.clone());
                            succeeded.push(format!("TRIM: {t}"));
                        }
                        TrimOutcome::Skipped(reason) => {
                            trim_res = Some(format!("skipped ({reason})"));
                            skipped.push(format!("TRIM skipped: {reason}"));
                        }
                        TrimOutcome::Failed(e) => {
                            trim_res = Some(format!("failed ({e})"));
                            failed.push(format!("TRIM failed: {e}"));
                        }
                    }
                }
                let (state_gen, snap) = {
                    let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.sys_cache.invalidate_slow();
                    if let Some(tr) = trim_res {
                        g.last_trim_result = Some(tr);
                    }
                    g.last_optimize_ts_ms = Some(now_epoch_ms());
                    let prefix = if run_boost_trim { "Quick Boost: " } else { "" };
                    let mut summary_parts =
                        Vec::with_capacity(succeeded.len() + skipped.len() + failed.len());
                    summary_parts.extend(succeeded);
                    summary_parts.extend(skipped);
                    summary_parts.extend(failed.iter().cloned());
                    if !summary_parts.is_empty() {
                        g.last_action_note = Some(format!("{prefix}{}", summary_parts.join(" · ")));
                    }
                    g.last_action_domain = Some("optimize".into());
                    let err = if failed.is_empty() {
                        g.faults.remove("optimize");
                        g.last_action_ok = true;
                        None
                    } else {
                        let msg = failed.join("; ");
                        g.faults.insert("optimize".into(), msg.clone());
                        g.last_action_ok = false;
                        Some(msg)
                    };
                    // Clear `maint_running` INSIDE the locked completion update immediately before
                    // building the completion snapshot (`R16-09`).
                    eng.maint_running.store(false, Ordering::SeqCst);
                    eng.build_snapshot_locked(&mut g, err)
                };
                eng.publish_snapshot(state_gen, snap, true);
            })
        {
            self.maint_running.store(false, Ordering::SeqCst);
            return Err(format!("failed to start maintenance worker: {e}"));
        }
        Ok(if run_boost_trim {
            "Quick Boost: VM+NVMe tuned · dropping caches & trimming SSD in background".into()
        } else {
            "Dropping clean caches in background (non-blocking)".into()
        })
    }

    pub(super) fn cmd_optimize(
        self: &Arc<Self>,
        st: &mut Inner,
        action: OptimizeAction,
    ) -> Result<(), String> {
        let proc_roots = st.hw.proc_roots().clone();
        let dry_run = st.hw.is_dry_run();
        match action {
            OptimizeAction::Apply => {
                let note = apply_optimize_speed(&proc_roots, dry_run)?;
                st.sys_cache.invalidate_slow();
                st.cfg.data.speed_optimized = true;
                Self::save_cfg(st);
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(note);
                Ok(())
            }
            OptimizeAction::Reset => {
                let note = reset_speed_defaults(&proc_roots, &st.speed_defaults, dry_run)?;
                st.sys_cache.invalidate_slow();
                st.cfg.data.speed_optimized = false;
                Self::save_cfg(st);
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(note);
                Ok(())
            }
            OptimizeAction::Trim => {
                if !dry_run
                    && st
                        .last_maint_at
                        .is_some_and(|t| t.elapsed() < MAINT_ACTION_COOLDOWN)
                {
                    return Err("maintenance action rate-limited (wait 10s between runs)".into());
                }
                st.last_maint_at = Some(Instant::now());
                match self.spawn_background_trim(proc_roots, dry_run) {
                    Ok(res) => {
                        st.faults.remove("optimize");
                        st.last_trim_result = Some(res.clone());
                        st.last_optimize_ts_ms = Some(now_epoch_ms());
                        st.last_action_note = Some(format!("NVMe TRIM: {res}"));
                        Ok(())
                    }
                    Err(e) => {
                        st.faults.insert("optimize".into(), e.clone());
                        st.last_trim_result = Some(format!("failed ({e})"));
                        st.last_optimize_ts_ms = Some(now_epoch_ms());
                        st.last_action_note = Some(format!("NVMe TRIM failed: {e}"));
                        Err(e)
                    }
                }
            }
            OptimizeAction::DropCaches => {
                if !dry_run
                    && st
                        .last_maint_at
                        .is_some_and(|t| t.elapsed() < MAINT_ACTION_COOLDOWN)
                {
                    return Err("maintenance action rate-limited (wait 10s between runs)".into());
                }
                st.last_maint_at = Some(Instant::now());
                if dry_run {
                    let note = drop_page_cache(&proc_roots, true)?;
                    st.last_optimize_ts_ms = Some(now_epoch_ms());
                    st.last_action_note = Some(note);
                    Ok(())
                } else {
                    match self.spawn_background_maint(proc_roots, false) {
                        Ok(note) => {
                            st.last_optimize_ts_ms = Some(now_epoch_ms());
                            st.last_action_note = Some(note);
                            Ok(())
                        }
                        Err(e) => {
                            st.faults.insert("optimize".into(), e.clone());
                            st.last_optimize_ts_ms = Some(now_epoch_ms());
                            st.last_action_note = Some(e.clone());
                            Err(e)
                        }
                    }
                }
            }
            OptimizeAction::Boost => {
                if !dry_run
                    && st
                        .last_maint_at
                        .is_some_and(|t| t.elapsed() < MAINT_ACTION_COOLDOWN)
                {
                    return Err("maintenance action rate-limited (wait 10s between runs)".into());
                }
                st.last_maint_at = Some(Instant::now());
                apply_optimize_speed(&proc_roots, dry_run)?;
                st.sys_cache.invalidate_slow();
                st.cfg.data.speed_optimized = true;
                Self::save_cfg(st);
                if dry_run {
                    let mut parts = vec!["VM+NVMe tuned".to_string()];
                    if let Ok(cache_note) = drop_page_cache(&proc_roots, true) {
                        parts.push(cache_note);
                    }
                    let t_note = self.spawn_background_trim(proc_roots, true)?;
                    st.last_trim_result = Some(t_note.clone());
                    parts.push(format!("TRIM: {t_note}"));
                    st.last_optimize_ts_ms = Some(now_epoch_ms());
                    st.last_action_note = Some(format!("Quick Boost: {}", parts.join(" · ")));
                    Ok(())
                } else {
                    match self.spawn_background_maint(proc_roots, true) {
                        Ok(note) => {
                            st.last_trim_result =
                                Some("running in background (non-blocking)".into());
                            st.last_optimize_ts_ms = Some(now_epoch_ms());
                            st.last_action_note = Some(note);
                            Ok(())
                        }
                        Err(e) => {
                            st.faults.insert("optimize".into(), e.clone());
                            st.last_trim_result = Some(format!("failed ({e})"));
                            st.last_optimize_ts_ms = Some(now_epoch_ms());
                            st.last_action_note = Some(format!("Quick Boost failed: {e}"));
                            Err(e)
                        }
                    }
                }
            }
        }
    }

    pub(super) fn cmd_light(&self, st: &mut Inner, action: LightCommand) -> Result<(), String> {
        let mut next = st.cfg.data.lights.clone();
        next.managed = true;

        match action {
            LightCommand::SetColor { color } => {
                let hex = normalize_color(&color)?;
                next.color1 = hex.clone();
                if hex == "000000" {
                    next.keyboard_on = false;
                    next.chassis_on = false;
                    next.power_btn_on = false;
                } else {
                    if !next.keyboard_on && !next.chassis_on && !next.power_btn_on {
                        next.keyboard_on = true;
                    }
                    if next.brightness == 0 {
                        next.brightness = 80;
                    }
                }
            }
            LightCommand::SetMode {
                mode,
                color1,
                color2,
            } => {
                next.mode = mode;
                if let Some(c) = color1 {
                    next.color1 = normalize_color(&c)?;
                }
                if let Some(c) = color2 {
                    next.color2 = normalize_color(&c)?;
                }
                if !next.keyboard_on && !next.chassis_on && !next.power_btn_on {
                    next.keyboard_on = true;
                }
                if next.brightness == 0 {
                    next.brightness = 80;
                }
            }
            LightCommand::SetBrightness { brightness } => {
                next.brightness = brightness.min(100);
                if next.brightness > 0
                    && !next.keyboard_on
                    && !next.chassis_on
                    && !next.power_btn_on
                {
                    next.keyboard_on = true;
                }
            }
            LightCommand::SetSpeed { speed } => {
                next.speed = speed.min(100);
            }
            LightCommand::SetZone { zone, on } => {
                match zone {
                    LightZone::Keyboard => next.keyboard_on = on,
                    LightZone::Chassis => next.chassis_on = on,
                    LightZone::Power => next.power_btn_on = on,
                    LightZone::All => {
                        next.keyboard_on = on;
                        next.chassis_on = on;
                        next.power_btn_on = on;
                    }
                }
                if on && next.brightness == 0 {
                    next.brightness = 80;
                }
            }
            LightCommand::StealthOff => {
                next.keyboard_on = false;
                next.chassis_on = false;
                next.power_btn_on = false;
            }
            LightCommand::AllOn => {
                next.keyboard_on = true;
                next.chassis_on = true;
                next.power_btn_on = true;
                if next.brightness == 0 {
                    next.brightness = 80;
                }
            }
        }

        let note = self.lights.submit(next.clone())?;
        st.cfg.data.lights = next;
        Self::save_cfg(st);
        st.last_action_note = Some(note);
        Ok(())
    }
}
