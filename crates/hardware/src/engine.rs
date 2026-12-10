//! Unified control engine for `ai-controld`:
//! independent fans, uncapped thermal power, AlienFX RGB lights, and kernel speed optimizer.

use crate::config::ConfigStore;
use crate::hardware::{Hardware, HardwareDefaults, SysfsRoots};
use crate::lights::LightsController;
use crate::protocol::{
    DaemonConfig, FanConfig, FanMode, FanTelemetry, LightCommand, LightZone, OptimizeAction,
    Request, Snapshot, VERSION, normalize_color, pct_to_raw,
};
use crate::rpm_controller::RpmController;
use crate::sys_opt::{
    SpeedDefaults, apply_optimize_speed, capture_speed_defaults, drop_page_cache,
    read_sys_metrics, reset_speed_defaults, trim_nvme, vacuum_journal,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Inner {
    hw: Hardware,
    lights: LightsController,
    cfg: ConfigStore,
    rpm: RpmController,
    defaults: HardwareDefaults,
    speed_defaults: SpeedDefaults,
    managed_pl1: bool,
    managed_pl2: bool,
    managed_gpu: bool,
    managed_gov: bool,
    managed_epp: bool,
    managed_turbo: bool,
    managed_hwp: bool,
    managed_tcc: bool,
    last_trim_result: Option<String>,
    last_optimize_ts_ms: Option<u64>,
    last_action_note: Option<String>,
    last_snapshot: Option<Snapshot>,
    version: u64,
}

pub struct ControlEngine {
    inner: Mutex<Inner>,
    notify: Condvar,
    stop: AtomicBool,
    subscribers: AtomicUsize,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ControlEngine {
    pub fn new(
        roots: SysfsRoots,
        config_path: impl Into<std::path::PathBuf>,
        dry_run: bool,
    ) -> Arc<Self> {
        let mut hw = Hardware::new(roots.clone(), dry_run);
        let lights = LightsController::new(roots.hid_roots, dry_run);
        let defaults = hw.capture_defaults();
        let speed_defaults = capture_speed_defaults(hw.proc_roots());
        let cfg = ConfigStore::load(config_path);
        let _ = hw.probe_gpu_writable();

        let engine = Arc::new(Self {
            inner: Mutex::new(Inner {
                hw,
                lights,
                cfg,
                rpm: RpmController::default(),
                defaults,
                speed_defaults,
                managed_pl1: false,
                managed_pl2: false,
                managed_gpu: false,
                managed_gov: false,
                managed_epp: false,
                managed_turbo: false,
                managed_hwp: false,
                managed_tcc: false,
                last_trim_result: None,
                last_optimize_ts_ms: None,
                last_action_note: None,
                last_snapshot: None,
                version: 0,
            }),
            notify: Condvar::new(),
            stop: AtomicBool::new(false),
            subscribers: AtomicUsize::new(0),
        });

        engine.tick(true);
        engine
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn add_subscriber(&self) -> usize {
        let n = self.subscribers.fetch_add(1, Ordering::SeqCst) + 1;
        self.notify.notify_all();
        n
    }

    pub fn remove_subscriber(&self) {
        self.subscribers.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::SeqCst)
    }

    pub fn run_loop(&self) {
        while !self.is_stopped() {
            let interval = {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let any_rpm = g.cfg.data.fans.values().any(|f| f.mode == FanMode::Rpm);
                if any_rpm || self.subscriber_count() > 0 {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(2000)
                }
            };

            {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let cur_ver = g.version;
                let _ = self.notify.wait_timeout_while(g, interval, |st| {
                    !self.stop.load(Ordering::SeqCst) && st.version == cur_ver
                });
            }

            if self.is_stopped() {
                break;
            }
            self.tick(false);
        }
    }

    pub fn wait_for_update(&self, last_version: u64, timeout: Duration) -> (u64, Snapshot) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .notify
            .wait_timeout_while(g, timeout, |st| {
                !self.stop.load(Ordering::SeqCst) && st.version == last_version
            })
            .unwrap_or_else(|e| e.into_inner());
        g = guard;
        let ver = g.version;
        let snap = g
            .last_snapshot
            .clone()
            .unwrap_or_else(|| Self::build_snapshot(&mut g, None));
        (ver, snap)
    }

    pub fn current_snapshot(&self) -> (u64, Snapshot) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let snap = Self::build_snapshot(&mut g, None);
        g.last_snapshot = Some(snap.clone());
        (g.version, snap)
    }

    pub fn tick(&self, force: bool) -> Snapshot {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::apply_fans(&mut g, force);
        Self::apply_power(&mut g, force);
        if force {
            if g.cfg.data.speed_optimized {
                let _ = apply_optimize_speed(g.hw.proc_roots(), g.hw.is_dry_run());
            }
            if g.cfg.data.lights.managed {
                let lcfg = g.cfg.data.lights.clone();
                let _ = g.lights.apply(&lcfg);
            }
        }
        let snap = Self::build_snapshot(&mut g, None);
        g.last_snapshot = Some(snap.clone());
        g.version = g.version.wrapping_add(1);
        self.notify.notify_all();
        snap
    }

    pub fn handle_request(&self, req: Request) -> Snapshot {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let err: Option<String> = match req {
            Request::Ping | Request::GetState | Request::Subscribe { .. } => None,
            Request::SetFan {
                fan,
                mode,
                boost_raw,
                boost_pct,
                target_rpm,
            } => Self::cmd_set_fan(&mut g, fan, mode, boost_raw, boost_pct, target_rpm).err(),
            Request::SetAllFans {
                mode,
                boost_raw,
                boost_pct,
                target_rpm,
            } => Self::cmd_set_all_fans(&mut g, mode, boost_raw, boost_pct, target_rpm).err(),
            Request::SetProfile { profile } => Self::cmd_set_profile(&mut g, profile).err(),
            Request::SetPowerField { field, value } => {
                Self::cmd_set_power_field(&mut g, &field, value).err()
            }
            Request::UncapMaxWatts => Self::cmd_uncap_max_watts(&mut g).err(),
            Request::ResetPowerStock => Self::cmd_reset_power_stock(&mut g).err(),
            Request::Optimize { action } => Self::cmd_optimize(&mut g, action).err(),
            Request::Light { action } => Self::cmd_light(&mut g, action).err(),
        };

        let snap = Self::build_snapshot(&mut g, err);
        g.last_snapshot = Some(snap.clone());
        g.version = g.version.wrapping_add(1);
        self.notify.notify_all();
        snap
    }

    fn cmd_optimize(st: &mut Inner, action: OptimizeAction) -> Result<(), String> {
        let proc_roots = st.hw.proc_roots().clone();
        let dry_run = st.hw.is_dry_run();
        match action {
            OptimizeAction::Apply => {
                let note = apply_optimize_speed(&proc_roots, dry_run)?;
                st.cfg.data.speed_optimized = true;
                let _ = st.cfg.save();
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(note);
                Ok(())
            }
            OptimizeAction::Reset => {
                let note = reset_speed_defaults(&proc_roots, &st.speed_defaults, dry_run)?;
                st.cfg.data.speed_optimized = false;
                let _ = st.cfg.save();
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(note);
                Ok(())
            }
            OptimizeAction::Trim => {
                let res = trim_nvme(dry_run)?;
                st.last_trim_result = Some(res.clone());
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(format!("NVMe TRIM: {res}"));
                Ok(())
            }
            OptimizeAction::DropCaches => {
                let note = drop_page_cache(&proc_roots, dry_run)?;
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(note);
                Ok(())
            }
            OptimizeAction::Boost => {
                let mut parts = Vec::new();
                apply_optimize_speed(&proc_roots, dry_run)?;
                st.cfg.data.speed_optimized = true;
                let _ = st.cfg.save();
                parts.push("VM+NVMe tuned".to_string());

                if let Ok(cache_note) = drop_page_cache(&proc_roots, dry_run) {
                    parts.push(cache_note);
                }
                if let Ok(j_note) = vacuum_journal(dry_run) {
                    parts.push(j_note);
                }
                match trim_nvme(dry_run) {
                    Ok(t_note) => {
                        st.last_trim_result = Some(t_note.clone());
                        parts.push(format!("TRIM: {t_note}"));
                    }
                    Err(e) => {
                        st.last_trim_result = Some(format!("skipped ({e})"));
                    }
                }
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(format!("Quick Boost: {}", parts.join(" · ")));
                Ok(())
            }
        }
    }

    fn cmd_light(st: &mut Inner, action: LightCommand) -> Result<(), String> {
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
                if next.brightness > 0 && !next.keyboard_on && !next.chassis_on && !next.power_btn_on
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

        let note = st.lights.apply(&next)?;
        st.cfg.data.lights = next;
        let _ = st.cfg.save();
        st.last_action_note = Some(note);
        Ok(())
    }

    fn cmd_set_fan(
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
        st.cfg.data.fans.insert(fan, entry);
        let _ = st.cfg.save();
        Self::apply_fans(st, true);
        Ok(())
    }

    fn cmd_set_all_fans(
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
            if mode != FanMode::Rpm {
                st.rpm.reset_fan(fan);
            }
            st.cfg.data.fans.insert(fan, entry);
        }
        let _ = st.cfg.save();
        Self::apply_fans(st, true);
        Ok(())
    }

    fn cmd_set_profile(st: &mut Inner, profile: Option<String>) -> Result<(), String> {
        match profile {
            None => {
                st.cfg.data.power.profile = None;
                let _ = st.cfg.save();
                Ok(())
            }
            Some(name) if name.is_empty() || name.eq_ignore_ascii_case("auto") => {
                st.cfg.data.power.profile = None;
                let _ = st.cfg.save();
                Ok(())
            }
            Some(name) => {
                st.hw.set_profile(&name)?;
                st.cfg.data.power.profile = Some(name);
                let _ = st.cfg.save();
                Self::apply_fans(st, true);
                Ok(())
            }
        }
    }

    fn cmd_set_power_field(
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
                    let w = parse_u32(&value, field)?.clamp(10, st.hw.cpu_pl_max_w());
                    st.hw.set_cpu_pl_watts(0, w)?;
                    st.cfg.data.power.cpu_pl1_w = Some(w);
                    st.managed_pl1 = true;
                }
            }
            "cpu_pl2_w" => {
                if is_clear {
                    st.cfg.data.power.cpu_pl2_w = None;
                } else {
                    let w = parse_u32(&value, field)?.clamp(10, st.hw.cpu_pl_max_w());
                    st.hw.set_cpu_pl_watts(1, w)?;
                    st.cfg.data.power.cpu_pl2_w = Some(w);
                    st.managed_pl2 = true;
                }
            }
            "gpu_limit_w" => {
                if is_clear {
                    st.cfg.data.power.gpu_limit_w = None;
                } else {
                    let w = parse_u32(&value, field)?;
                    st.hw.set_gpu_power_limit_w(w)?;
                    st.cfg.data.power.gpu_limit_w = Some(w);
                    st.managed_gpu = true;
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
            other => return Err(format!("unknown power field '{other}'")),
        }

        let _ = st.cfg.save();
        Self::apply_power(st, true);
        Ok(())
    }

    fn cmd_uncap_max_watts(st: &mut Inner) -> Result<(), String> {
        let mut errors = Vec::new();
        if st.hw.get_profile_choices().iter().any(|c| c == "performance") {
            match st.hw.set_profile("performance") {
                Ok(()) => st.cfg.data.power.profile = Some("performance".into()),
                Err(e) => errors.push(e),
            }
        }

        let max_w = st.hw.cpu_pl_max_w();
        if let Err(e) = st.hw.set_cpu_pl_watts(0, max_w) {
            errors.push(e);
        } else {
            st.cfg.data.power.cpu_pl1_w = Some(max_w);
            st.managed_pl1 = true;
        }
        if let Err(e) = st.hw.set_cpu_pl_watts(1, max_w) {
            errors.push(e);
        } else {
            st.cfg.data.power.cpu_pl2_w = Some(max_w);
            st.managed_pl2 = true;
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
        if st.hw.get_tcc_offset_c().is_some() {
            if let Err(e) = st.hw.set_tcc_offset_c(0) {
                errors.push(e);
            } else {
                st.cfg.data.power.tcc_offset_c = Some(0);
                st.managed_tcc = true;
            }
        }
        if st.hw.probe_gpu_writable()
            && let Some(gpu_max) = st.hw.read_gpu().and_then(|g| g.max_w)
            && st.hw.set_gpu_power_limit_w(gpu_max).is_ok()
        {
            st.cfg.data.power.gpu_limit_w = Some(gpu_max);
            st.managed_gpu = true;
        }

        let _ = st.cfg.save();
        Self::apply_fans(st, true);
        st.last_action_note = Some(format!(
            "Uncapped to {max_w}W CPU (MSR+MMIO) · Performance · 100°C"
        ));

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn cmd_reset_power_stock(st: &mut Inner) -> Result<(), String> {
        st.cfg.data.power = Default::default();
        if st.hw.get_profile_choices().iter().any(|c| c == "balanced") {
            let _ = st.hw.set_profile("balanced");
        } else if let Some(ref p) = st.defaults.profile {
            let _ = st.hw.set_profile(p);
        }
        let _ = st.cfg.save();
        Self::apply_power(st, true);
        Self::apply_fans(st, true);
        st.last_action_note = Some("Restored stock balanced power defaults".into());
        Ok(())
    }

    fn apply_fans(st: &mut Inner, force: bool) {
        let raw_fans = st.hw.read_fans();
        let mut peaks_dirty = false;

        for fan in raw_fans {
            let prev_peak = st
                .cfg
                .data
                .learned_max_rpm
                .get(&fan.index)
                .copied()
                .unwrap_or(0);
            let observed_max = fan.hw_max_rpm.max(prev_peak).max(fan.rpm);
            if fan.rpm > prev_peak.saturating_add(100) && fan.rpm > fan.hw_max_rpm {
                st.cfg.data.learned_max_rpm.insert(fan.index, fan.rpm);
                peaks_dirty = true;
            }

            let cfg: FanConfig = st.cfg.data.fan_cfg(fan.index);
            let desired_raw: u8 = match cfg.mode {
                FanMode::Auto => 0,
                FanMode::Boost => cfg.boost_raw,
                FanMode::Max => 255,
                FanMode::Rpm => {
                    let res = st.rpm.step(
                        fan.index,
                        cfg.target_rpm,
                        fan.rpm,
                        fan.boost_raw,
                        observed_max,
                    );
                    res.next_boost
                }
            };

            if force || fan.boost_raw != desired_raw {
                let _ = st.hw.set_fan_boost(fan.index, desired_raw);
            }
        }

        if peaks_dirty {
            let _ = st.cfg.save();
        }
    }

    fn apply_power(st: &mut Inner, force: bool) {
        let p = st.cfg.data.power.clone();

        if let Some(ref prof) = p.profile
            && (force || st.hw.get_profile().as_deref() != Some(prof.as_str()))
        {
            let _ = st.hw.set_profile(prof);
        }

        let (msr1, msr2) = st.hw.get_cpu_pl_msr();
        let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();

        if let Some(w) = p.cpu_pl1_w {
            if force || msr1 != Some(w) || (mmio1.is_some() && mmio1 != Some(w)) {
                let _ = st.hw.set_cpu_pl_watts(0, w);
            }
            st.managed_pl1 = true;
        } else if st.managed_pl1 {
            if let Some(d) = st.defaults.cpu_pl1_w {
                let _ = st.hw.set_cpu_pl_watts(0, d);
            }
            st.managed_pl1 = false;
        }

        if let Some(w) = p.cpu_pl2_w {
            if force || msr2 != Some(w) || (mmio2.is_some() && mmio2 != Some(w)) {
                let _ = st.hw.set_cpu_pl_watts(1, w);
            }
            st.managed_pl2 = true;
        } else if st.managed_pl2 {
            if let Some(d) = st.defaults.cpu_pl2_w {
                let _ = st.hw.set_cpu_pl_watts(1, d);
            }
            st.managed_pl2 = false;
        }

        if let Some(ref gov) = p.cpu_governor {
            if force || st.hw.get_governor().as_deref() != Some(gov.as_str()) {
                let _ = st.hw.set_governor(gov);
            }
            st.managed_gov = true;
        } else if st.managed_gov {
            if let Some(ref d) = st.defaults.cpu_governor {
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
            if let Some(ref d) = st.defaults.cpu_epp {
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

        if let Some(tcc) = p.tcc_offset_c {
            if force || st.hw.get_tcc_offset_c() != Some(tcc) {
                let _ = st.hw.set_tcc_offset_c(tcc);
            }
            st.managed_tcc = true;
        } else if st.managed_tcc {
            if let Some(d) = st.defaults.tcc_offset_c {
                let _ = st.hw.set_tcc_offset_c(d);
            }
            st.managed_tcc = false;
        }

        if let Some(gw) = p.gpu_limit_w {
            if st.hw.probe_gpu_writable() {
                let cur = st.hw.read_gpu().and_then(|g| g.limit_w);
                if force || cur != Some(gw) {
                    let _ = st.hw.set_gpu_power_limit_w(gw);
                }
                st.managed_gpu = true;
            }
        } else if st.managed_gpu {
            if let Some(d) = st.defaults.gpu_default_w {
                let _ = st.hw.set_gpu_power_limit_w(d);
            }
            st.managed_gpu = false;
        }
    }

    fn build_snapshot(st: &mut Inner, error: Option<String>) -> Snapshot {
        let gpu_snap = st.hw.read_gpu();
        let (cpu_temp_c, cpu_crit_c) = st.hw.cpu_temp_and_crit();
        let temps = st.hw.read_temps(gpu_snap.as_ref());
        let power = st.hw.power_telemetry(gpu_snap.as_ref(), false);
        let sys_metrics = read_sys_metrics(
            st.hw.proc_roots(),
            st.last_trim_result.clone(),
            st.last_optimize_ts_ms,
        );
        let lights = st.lights.telemetry(&st.cfg.data.lights);
        let gpu_temp_c = gpu_snap.as_ref().and_then(|g| g.temp_c).or_else(|| {
            temps
                .iter()
                .find(|t| t.label.starts_with("GPU"))
                .map(|t| t.temp_c)
        });

        let raw_fans = st.hw.read_fans();
        let fans: Vec<FanTelemetry> = raw_fans
            .into_iter()
            .map(|f| {
                let cfg = st.cfg.data.fan_cfg(f.index);
                let learned = st
                    .cfg
                    .data
                    .learned_max_rpm
                    .get(&f.index)
                    .copied()
                    .unwrap_or(0);
                let observed_max_rpm = f.hw_max_rpm.max(learned).max(f.rpm);
                let rpm_st = st.rpm.state(f.index);
                let target_boost_raw = match cfg.mode {
                    FanMode::Auto => 0,
                    FanMode::Boost => cfg.boost_raw,
                    FanMode::Max => 255,
                    FanMode::Rpm => rpm_st.map(|s| s.commanded_boost).unwrap_or(f.boost_raw),
                };
                FanTelemetry {
                    index: f.index,
                    label: f.label,
                    role: f.role,
                    rpm: f.rpm,
                    min_rpm: f.min_rpm,
                    hw_max_rpm: f.hw_max_rpm,
                    observed_max_rpm,
                    boost_raw: f.boost_raw,
                    boost_pct: f.boost_pct,
                    mode: cfg.mode,
                    target_boost_raw,
                    target_rpm: cfg.target_rpm,
                    ec_floor_active: cfg.mode == FanMode::Rpm
                        && rpm_st.is_some_and(|s| s.ec_floor_active),
                    at_physical_max: cfg.mode == FanMode::Rpm
                        && rpm_st.is_some_and(|s| s.at_physical_max),
                }
            })
            .collect();

        Snapshot {
            ok: error.is_none(),
            timestamp_ms: now_epoch_ms(),
            daemon_connected: true,
            read_only: false,
            version: VERSION.to_string(),
            model: st.hw.model_name().to_string(),
            fan_control_available: st.hw.fan_control_available(),
            cpu_temp_c,
            cpu_crit_c,
            gpu_temp_c,
            temps,
            fans,
            power,
            sys_metrics,
            lights,
            config: st.cfg.data.clone(),
            conflicts: st.hw.detect_conflicts(),
            last_action_note: st.last_action_note.clone(),
            error,
        }
    }

    pub fn local_readonly_snapshot(roots: SysfsRoots) -> Snapshot {
        let mut hw = Hardware::new(roots.clone(), true);
        let lights_ctrl = LightsController::new(roots.hid_roots, true);
        Self::local_readonly_snapshot_with(&mut hw, &lights_ctrl)
    }

    pub fn local_readonly_snapshot_with(
        hw: &mut Hardware,
        lights_ctrl: &LightsController,
    ) -> Snapshot {
        let gpu_snap = hw.read_gpu();
        let (cpu_temp_c, cpu_crit_c) = hw.cpu_temp_and_crit();
        let temps = hw.read_temps(gpu_snap.as_ref());
        let power = hw.power_telemetry(gpu_snap.as_ref(), false);
        let sys_metrics = read_sys_metrics(hw.proc_roots(), None, None);
        let default_cfg = DaemonConfig::default();
        let lights = lights_ctrl.telemetry(&default_cfg.lights);
        let gpu_temp_c = gpu_snap.as_ref().and_then(|g| g.temp_c).or_else(|| {
            temps
                .iter()
                .find(|t| t.label.starts_with("GPU"))
                .map(|t| t.temp_c)
        });
        let fans = hw
            .read_fans()
            .into_iter()
            .map(|f| {
                let mode = if f.boost_raw == 0 {
                    FanMode::Auto
                } else if f.boost_raw == 255 {
                    FanMode::Max
                } else {
                    FanMode::Boost
                };
                FanTelemetry {
                    index: f.index,
                    label: f.label,
                    role: f.role,
                    rpm: f.rpm,
                    min_rpm: f.min_rpm,
                    hw_max_rpm: f.hw_max_rpm,
                    observed_max_rpm: f.hw_max_rpm.max(f.rpm),
                    boost_raw: f.boost_raw,
                    boost_pct: f.boost_pct,
                    mode,
                    target_boost_raw: f.boost_raw,
                    target_rpm: f.rpm,
                    ec_floor_active: false,
                    at_physical_max: false,
                }
            })
            .collect();

        Snapshot {
            ok: true,
            timestamp_ms: now_epoch_ms(),
            daemon_connected: false,
            read_only: true,
            version: VERSION.to_string(),
            model: hw.model_name().to_string(),
            fan_control_available: hw.fan_control_available(),
            cpu_temp_c,
            cpu_crit_c,
            gpu_temp_c,
            temps,
            fans,
            power,
            sys_metrics,
            lights,
            config: default_cfg,
            conflicts: hw.detect_conflicts(),
            last_action_note: None,
            error: Some(
                "ai-controld is not running (read-only view). Install & start with: sudo ./install.sh --daemon"
                    .to_string(),
            ),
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
