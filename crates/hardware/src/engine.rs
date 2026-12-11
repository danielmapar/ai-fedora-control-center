//! Unified control engine for `ai-controld`:
//! independent fans, uncapped thermal power, AlienFX RGB lights, and kernel speed optimizer.

use crate::config::ConfigStore;
use crate::hardware::{Hardware, HardwareDefaults, SysfsRoots};
use crate::lights::LightsController;
use crate::protocol::{
    DaemonConfig, FanConfig, FanMode, FanTelemetry, LightCommand, LightZone, OptimizeAction,
    Request, Snapshot, VERSION, normalize_color, pct_to_raw, raw_to_pct,
};
use crate::rpm_controller::RpmController;
use crate::sys_opt::{
    SpeedDefaults, apply_optimize_speed, capture_speed_defaults, drop_page_cache,
    read_sys_metrics, reset_speed_defaults, trim_nvme, vacuum_journal,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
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
    gmode_engaged: bool,
    pre_gmode_profile: Option<String>,
    cpu_guard_tier: u8,
    gpu_guard_tier: u8,
    guard_fan_floor: u8,
    guard_gmode: bool,
    guard_baseline_pl_applied: bool,
    thermal_guard_note: Option<String>,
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
    trim_running: AtomicBool,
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
                gmode_engaged: false,
                pre_gmode_profile: None,
                cpu_guard_tier: 0,
                gpu_guard_tier: 0,
                guard_fan_floor: 0,
                guard_gmode: false,
                guard_baseline_pl_applied: false,
                thermal_guard_note: None,
                last_trim_result: None,
                last_optimize_ts_ms: None,
                last_action_note: None,
                last_snapshot: None,
                version: 0,
            }),
            notify: Condvar::new(),
            stop: AtomicBool::new(false),
            subscribers: AtomicUsize::new(0),
            trim_running: AtomicBool::new(false),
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
                let has_temp_cap = g.cfg.data.power.max_temp_c.is_some();
                if any_rpm || has_temp_cap {
                    Duration::from_millis(350)
                } else if self.subscriber_count() > 0 {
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
        Self::apply_thermal_guard(&mut g, force);
        Self::apply_power(&mut g, force);
        Self::apply_fans(&mut g, force);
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

    pub fn handle_request(self: &Arc<Self>, req: Request) -> Snapshot {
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
            Request::SetTempCap { max_temp_c } => {
                Self::cmd_set_temp_cap(&mut g, max_temp_c).err()
            }
            Request::SetPowerField { field, value } => {
                Self::cmd_set_power_field(&mut g, &field, value).err()
            }
            Request::UncapMaxWatts => Self::cmd_uncap_max_watts(&mut g).err(),
            Request::ResetPowerStock => Self::cmd_reset_power_stock(&mut g).err(),
            Request::Optimize { action } => self.cmd_optimize(&mut g, action).err(),
            Request::Light { action } => Self::cmd_light(&mut g, action).err(),
        };

        let snap = Self::build_snapshot(&mut g, err);
        g.last_snapshot = Some(snap.clone());
        g.version = g.version.wrapping_add(1);
        self.notify.notify_all();
        snap
    }

    fn spawn_background_trim(self: &Arc<Self>, dry_run: bool) -> String {
        if dry_run {
            return trim_nvme(true).unwrap_or_else(|e| format!("skipped ({e})"));
        }
        if self
            .trim_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return "already running in background".to_string();
        }
        let eng = Arc::clone(self);
        let _ = thread::Builder::new().name("ac-trim".into()).spawn(move || {
            let outcome = match trim_nvme(false) {
                Ok(msg) => (msg.clone(), format!("NVMe TRIM complete: {msg}")),
                Err(e) => (format!("skipped ({e})"), format!("NVMe TRIM skipped: {e}")),
            };
            eng.trim_running.store(false, Ordering::SeqCst);
            let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.last_trim_result = Some(outcome.0);
            g.last_optimize_ts_ms = Some(now_epoch_ms());
            g.last_action_note = Some(outcome.1);
            let snap = Self::build_snapshot(&mut g, None);
            g.last_snapshot = Some(snap);
            g.version = g.version.wrapping_add(1);
            eng.notify.notify_all();
        });
        "running in background (non-blocking)".to_string()
    }

    fn cmd_optimize(self: &Arc<Self>, st: &mut Inner, action: OptimizeAction) -> Result<(), String> {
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
                let res = self.spawn_background_trim(dry_run);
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
                let t_note = self.spawn_background_trim(dry_run);
                st.last_trim_result = Some(t_note.clone());
                parts.push(format!("TRIM: {t_note}"));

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
            && valid.iter().all(|i| st.cfg.data.fan_cfg(*i).mode == FanMode::Max);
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

        let _ = st.cfg.save();
        Self::apply_thermal_guard(st, false);
        Self::apply_fans(st, true);
        st.last_action_note = Some(note);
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
        let _ = st.cfg.save();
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

    fn cmd_set_temp_cap(st: &mut Inner, max_temp_c: Option<u8>) -> Result<(), String> {
        let clamped = max_temp_c.map(|c| c.clamp(35, 95));
        st.cfg.data.power.max_temp_c = clamped;
        if let Some(c) = clamped {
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
            // Also hint BIOS TCC if within 0..15 offset range (best-effort; BIOS may lock it).
            if (85..=100).contains(&c) {
                let _ = st.hw.set_tcc_offset_c(100 - c);
            }
            st.last_action_note = Some(format!(
                "Thermal Guard locked <= {c}°C (P-State + RAPL + Turbo + Max Fans)"
            ));
        } else {
            st.last_action_note = Some("Thermal Guard disabled".into());
        }
        let _ = st.cfg.save();
        Self::apply_thermal_guard(st, true);
        Self::apply_power(st, true);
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
            "max_temp_c" => {
                if is_clear
                    || value
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none"))
                {
                    return Self::cmd_set_temp_cap(st, None);
                }
                let v = parse_u32(&value, field)?.clamp(35, 95) as u8;
                return Self::cmd_set_temp_cap(st, Some(v));
            }
            other => return Err(format!("unknown power field '{other}'")),
        }

        let _ = st.cfg.save();
        Self::apply_thermal_guard(st, false);
        Self::apply_power(st, true);
        Ok(())
    }

    fn cmd_uncap_max_watts(st: &mut Inner) -> Result<(), String> {
        // Explicitly unleashing max watts clears any active low-temp ceiling guard and restores P-states.
        st.cfg.data.power.max_temp_c = None;
        st.cpu_guard_tier = 0;
        st.gpu_guard_tier = 0;
        st.guard_fan_floor = 0;
        st.guard_gmode = false;
        st.guard_baseline_pl_applied = false;
        st.thermal_guard_note = None;
        let _ = st.hw.set_max_perf_pct(100);
        if let Some(min_p) = st.defaults.min_perf_pct {
            let _ = st.hw.set_min_perf_pct(min_p);
        }
        if let Some(win) = st.defaults.cpu_pl1_window_us {
            let _ = st.hw.set_cpu_pl1_window_us(win);
        }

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
        st.cpu_guard_tier = 0;
        st.gpu_guard_tier = 0;
        st.guard_fan_floor = 0;
        st.guard_gmode = false;
        st.guard_baseline_pl_applied = false;
        st.thermal_guard_note = None;
        Self::restore_guard_released_power(st);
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

    /// Closed-loop software Thermal Guard enforcing `max_temp_c` (40..=95°C) even when Dell BIOS
    /// locks Intel TCC. Layers proactive fan overdrive + `powersave` governor + `intel_pstate`
    /// `max_perf_pct`/`min_perf_pct` frequency clamping + 1s RAPL MSR/MMIO PL1/PL2 clamping +
    /// `no_turbo` + EPP + NVIDIA NVML power clamping with clean hysteresis.
    fn apply_thermal_guard(st: &mut Inner, force: bool) {
        let Some(cap_u8) = st.cfg.data.power.max_temp_c else {
            let was_active = st.cpu_guard_tier > 0
                || st.gpu_guard_tier > 0
                || st.guard_fan_floor > 0
                || st.guard_gmode
                || st.guard_baseline_pl_applied;
            st.cpu_guard_tier = 0;
            st.gpu_guard_tier = 0;
            st.guard_fan_floor = 0;
            st.guard_gmode = false;
            st.guard_baseline_pl_applied = false;
            st.thermal_guard_note = None;
            if was_active {
                Self::restore_guard_released_power(st);
            }
            return;
        };

        let cap = cap_u8 as f32;
        let ice_cool = cap_u8 <= 42;
        let ultra_cool = cap_u8 <= 60;
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();
        let gpu_snap = st.hw.read_gpu();
        let gpu_temp_c = gpu_snap.as_ref().and_then(|g| g.temp_c);
        let hot = match (cpu_temp_c, gpu_temp_c) {
            (Some(c), Some(g)) => Some(c.max(g)),
            (c, g) => c.or(g),
        };

        // 1. Continuous proactive fan floor & overdrive trigger
        if let Some(t) = hot {
            if t >= cap - 2.0 {
                st.guard_fan_floor = 255;
                st.guard_gmode = true;
            } else if t >= cap - 8.0 {
                let frac = ((t - (cap - 8.0)) / 6.0).clamp(0.0, 1.0);
                let floor = if ultra_cool { 160.0 } else { 115.0 };
                st.guard_fan_floor = (floor + frac * (255.0 - floor)).round() as u8;
                st.guard_gmode = st.guard_gmode && t > cap - 5.0;
            } else if st.guard_fan_floor > 0 && t > cap - 11.0 {
                st.guard_fan_floor = if ultra_cool { 110 } else { 75 };
                st.guard_gmode = false;
            } else {
                st.guard_fan_floor = 0;
                st.guard_gmode = false;
            }
        }

        // 2. CPU P-State / Governor / Turbo / RAPL thermal clamping (bypasses locked Dell TCC!)
        let prev_cpu_tier = st.cpu_guard_tier;
        if let Some(cpu) = cpu_temp_c {
            let next_tier = if cpu >= cap + 3.0 {
                4
            } else if cpu >= cap - 1.0 {
                if prev_cpu_tier == 4 && cpu > cap + 0.5 {
                    4
                } else {
                    3
                }
            } else if cpu >= cap - 3.0 {
                if prev_cpu_tier >= 3 && cpu > cap - 3.5 {
                    3
                } else {
                    2
                }
            } else if cpu >= cap - 6.0 {
                if prev_cpu_tier >= 3 && cpu > cap - 3.5 {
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
            st.cpu_guard_tier = next_tier;

            let user_pl1 = st.cfg.data.power.cpu_pl1_w.unwrap_or(st.hw.cpu_pl_max_w());
            let user_pl2 = st.cfg.data.power.cpu_pl2_w.unwrap_or(st.hw.cpu_pl_max_w());
            let gov_choices = st.hw.governor_choices();
            let epp_choices = st.hw.epp_choices();
            let has_powersave = gov_choices.iter().any(|g| g == "powersave");

            match next_tier {
                4 => {
                    // Ultra-freeze ceiling: minimum P-state + 6W–14W + 1s RAPL window
                    let (pl1_cap, pl2_cap, perf_cap) = if ice_cool {
                        (6, 8, 12)
                    } else if ultra_cool {
                        (8, 10, 16)
                    } else {
                        (14, 18, 28)
                    };
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    let _ = st.hw.set_min_perf_pct(8);
                    let _ = st.hw.set_max_perf_pct(perf_cap);
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(1_000_000);
                    let _ = st.hw.set_cpu_pl_watts(0, user_pl1.min(pl1_cap));
                    let _ = st.hw.set_cpu_pl_watts(1, user_pl2.min(pl2_cap));
                    if epp_choices.iter().any(|e| e == "power") {
                        let _ = st.hw.set_epp("power");
                    }
                    st.guard_fan_floor = 255;
                    st.guard_gmode = true;
                    st.guard_baseline_pl_applied = true;
                }
                3 => {
                    let (pl1_cap, pl2_cap, perf_cap) = if ice_cool {
                        (8, 10, 16)
                    } else if ultra_cool {
                        (12, 15, 24)
                    } else {
                        (18, 22, 42)
                    };
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    let _ = st.hw.set_min_perf_pct(8);
                    let _ = st.hw.set_max_perf_pct(perf_cap);
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(1_000_000);
                    let _ = st.hw.set_cpu_pl_watts(0, user_pl1.min(pl1_cap));
                    let _ = st.hw.set_cpu_pl_watts(1, user_pl2.min(pl2_cap));
                    if epp_choices.iter().any(|e| e == "power") {
                        let _ = st.hw.set_epp("power");
                    }
                    st.guard_fan_floor = 255;
                    st.guard_gmode = true;
                    st.guard_baseline_pl_applied = true;
                }
                2 => {
                    let (pl1_cap, pl2_cap, perf_cap) = if ice_cool {
                        (12, 15, 24)
                    } else if ultra_cool {
                        (18, 22, 34)
                    } else {
                        (28, 35, 58)
                    };
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    let _ = st.hw.set_min_perf_pct(8);
                    let _ = st.hw.set_max_perf_pct(perf_cap);
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(1_000_000);
                    let _ = st.hw.set_cpu_pl_watts(0, user_pl1.min(pl1_cap));
                    let _ = st.hw.set_cpu_pl_watts(1, user_pl2.min(pl2_cap));
                    let want_epp = if cap_u8 <= 50 { "power" } else { "balance_power" };
                    if epp_choices.iter().any(|e| e == want_epp) {
                        let _ = st.hw.set_epp(want_epp);
                    } else if epp_choices.iter().any(|e| e == "power") {
                        let _ = st.hw.set_epp("power");
                    }
                    if ultra_cool {
                        st.guard_fan_floor = 255;
                    }
                    st.guard_baseline_pl_applied = true;
                }
                1 => {
                    let (pl1_cap, pl2_cap, perf_cap) = if ice_cool {
                        (16, 20, 34)
                    } else if ultra_cool {
                        (24, 30, 44)
                    } else {
                        (38, 50, 78)
                    };
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    let _ = st.hw.set_min_perf_pct(8);
                    let _ = st.hw.set_max_perf_pct(perf_cap);
                    if ultra_cool {
                        let _ = st.hw.set_turbo_enabled(false);
                    } else if prev_cpu_tier >= 2 {
                        let want_turbo = st
                            .cfg
                            .data
                            .power
                            .turbo_enabled
                            .or(st.defaults.turbo_enabled)
                            .unwrap_or(true);
                        let _ = st.hw.set_turbo_enabled(want_turbo);
                    }
                    let _ = st.hw.set_cpu_pl1_window_us(1_000_000);
                    let _ = st.hw.set_cpu_pl_watts(0, user_pl1.min(pl1_cap));
                    let _ = st.hw.set_cpu_pl_watts(1, user_pl2.min(pl2_cap));
                    if epp_choices.iter().any(|e| e == "balance_power") {
                        let _ = st.hw.set_epp("balance_power");
                    }
                    if ice_cool {
                        st.guard_fan_floor = 255;
                    }
                    st.guard_baseline_pl_applied = true;
                }
                _ => {
                    if ultra_cool {
                        // Steady cool posture for <= 60°C caps (prevents turbo heat spikes even from idle)
                        let (steady_pl1, steady_pl2, steady_perf) = if ice_cool {
                            (20, 25, 42)
                        } else {
                            (30, 40, 55)
                        };
                        if has_powersave && (force || st.hw.get_governor().as_deref() != Some("powersave")) {
                            let _ = st.hw.set_governor("powersave");
                        }
                        if force || st.hw.get_min_perf_pct() != Some(8) {
                            let _ = st.hw.set_min_perf_pct(8);
                        }
                        if force || st.hw.get_max_perf_pct().is_none_or(|p| p > steady_perf) {
                            let _ = st.hw.set_max_perf_pct(steady_perf);
                        }
                        if force || st.hw.get_turbo_enabled() != Some(false) {
                            let _ = st.hw.set_turbo_enabled(false);
                        }
                        let _ = st.hw.set_cpu_pl1_window_us(2_000_000);
                        let cap_pl1 = user_pl1.min(steady_pl1);
                        let cap_pl2 = user_pl2.min(steady_pl2);
                        let (msr1, msr2) = st.hw.get_cpu_pl_msr();
                        let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();
                        if force || msr1.is_some_and(|w| w > cap_pl1) || mmio1.is_some_and(|w| w > cap_pl1) {
                            let _ = st.hw.set_cpu_pl_watts(0, cap_pl1);
                        }
                        if force || msr2.is_some_and(|w| w > cap_pl2) || mmio2.is_some_and(|w| w > cap_pl2) {
                            let _ = st.hw.set_cpu_pl_watts(1, cap_pl2);
                        }
                        if epp_choices.iter().any(|e| e == "balance_power") {
                            let _ = st.hw.set_epp("balance_power");
                        }
                        st.guard_baseline_pl_applied = true;
                    } else {
                        if prev_cpu_tier > 0 {
                            Self::restore_guard_released_power(st);
                        }
                        // Baseline anti-spike shield for <=75°C caps: prevents instant 165W
                        // bursts from overshooting 70°C between control ticks while preserving speed.
                        if cap_u8 <= 75 {
                            let (msr1, msr2) = st.hw.get_cpu_pl_msr();
                            let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();
                            let cap_pl1 = user_pl1.min(55);
                            let cap_pl2 = user_pl2.min(75);
                            if force
                                || msr1.is_some_and(|w| w > cap_pl1)
                                || mmio1.is_some_and(|w| w > cap_pl1)
                            {
                                let _ = st.hw.set_cpu_pl_watts(0, cap_pl1);
                                st.guard_baseline_pl_applied = true;
                            }
                            if force
                                || msr2.is_some_and(|w| w > cap_pl2)
                                || mmio2.is_some_and(|w| w > cap_pl2)
                            {
                                let _ = st.hw.set_cpu_pl_watts(1, cap_pl2);
                                st.guard_baseline_pl_applied = true;
                            }
                        }
                    }
                }
            }
        }

        // 3. GPU Power thermal clamping (NVML)
        let prev_gpu_tier = st.gpu_guard_tier;
        if let Some(gpu) = gpu_temp_c {
            let next_gpu = if gpu >= cap - 1.0 {
                2
            } else if gpu >= cap - 4.0 {
                if prev_gpu_tier == 2 && gpu > cap - 3.5 {
                    2
                } else {
                    1
                }
            } else if gpu <= cap - 7.0 {
                0
            } else {
                prev_gpu_tier
            };
            st.gpu_guard_tier = next_gpu;

            if next_gpu > 0 && st.hw.probe_gpu_writable() {
                let target_w = if next_gpu == 2 {
                    st.guard_fan_floor = 255;
                    st.guard_gmode = true;
                    if ultra_cool { 45 } else { 60 }
                } else if ultra_cool {
                    60
                } else {
                    85
                };
                let user_gpu = st.cfg.data.power.gpu_limit_w.unwrap_or(target_w);
                let clamp_w = user_gpu.min(target_w);
                let cur = gpu_snap.as_ref().and_then(|g| g.limit_w);
                if force || cur.is_none_or(|w| w > clamp_w) {
                    let _ = st.hw.set_gpu_power_limit_w(clamp_w);
                }
            } else if prev_gpu_tier > 0 && next_gpu == 0 && st.hw.probe_gpu_writable() {
                if let Some(w) = st.cfg.data.power.gpu_limit_w.or(st.defaults.gpu_default_w) {
                    let _ = st.hw.set_gpu_power_limit_w(w);
                }
            }
        }

        // 4. Human-readable telemetry status note
        st.thermal_guard_note = Some(if st.cpu_guard_tier >= 4 {
            if ice_cool {
                format!("Ice clamp <= {cap_u8}°C (6W · 12% P-State · Turbo OFF · Max Fans)")
            } else if ultra_cool {
                format!("Ultra-cool <= {cap_u8}°C (8W · 16% P-State · Turbo OFF · Max Fans)")
            } else {
                format!("Ultra-clamp <= {cap_u8}°C (14W · 28% P-State · Turbo OFF · Max Fans)")
            }
        } else if st.cpu_guard_tier == 3 {
            if ice_cool {
                format!("Hard clamp <= {cap_u8}°C (8W · 16% P-State · Turbo OFF · Max Fans)")
            } else if ultra_cool {
                format!("Hard clamp <= {cap_u8}°C (12W · 24% P-State · Turbo OFF · Max Fans)")
            } else {
                format!("Hard clamp <= {cap_u8}°C (18W · 42% P-State · Turbo OFF · Max Fans)")
            }
        } else if st.cpu_guard_tier == 2 {
            if ice_cool {
                format!("Holding <= {cap_u8}°C (12W · 24% P-State · Turbo OFF)")
            } else if ultra_cool {
                format!("Holding <= {cap_u8}°C (18W · 34% P-State · Turbo OFF)")
            } else {
                format!("Holding <= {cap_u8}°C (28W · 58% P-State · Turbo OFF)")
            }
        } else if st.cpu_guard_tier == 1 {
            if ice_cool {
                format!("Cooling <= {cap_u8}°C (16W · 34% P-State · Max Fans)")
            } else if ultra_cool {
                format!("Cooling <= {cap_u8}°C (24W · 44% P-State · Fans ramped)")
            } else {
                format!("Cooling <= {cap_u8}°C (38W · Fans ramped)")
            }
        } else if st.gpu_guard_tier > 0 {
            format!("GPU clamped <= {cap_u8}°C")
        } else if st.guard_fan_floor > 0 {
            format!(
                "Pre-cooling <= {cap_u8}°C (fan floor {}%)",
                raw_to_pct(st.guard_fan_floor)
            )
        } else if ice_cool {
            format!("Armed <= {cap_u8}°C (ice · 42% P-State · Turbo OFF)")
        } else if ultra_cool {
            format!("Armed <= {cap_u8}°C (cool · 55% P-State · Turbo OFF)")
        } else {
            format!("Armed <= {cap_u8}°C (cool)")
        });
    }

    fn restore_guard_released_power(st: &mut Inner) {
        if let Some(w) = st.cfg.data.power.cpu_pl1_w.or(st.defaults.cpu_pl1_w) {
            let _ = st.hw.set_cpu_pl_watts(0, w);
        }
        if let Some(w) = st.cfg.data.power.cpu_pl2_w.or(st.defaults.cpu_pl2_w) {
            let _ = st.hw.set_cpu_pl_watts(1, w);
        }
        if let Some(win) = st.defaults.cpu_pl1_window_us {
            let _ = st.hw.set_cpu_pl1_window_us(win);
        }
        if let Some(max_p) = st.defaults.max_perf_pct {
            let _ = st.hw.set_max_perf_pct(max_p);
        } else {
            let _ = st.hw.set_max_perf_pct(100);
        }
        if let Some(min_p) = st.defaults.min_perf_pct {
            let _ = st.hw.set_min_perf_pct(min_p);
        }
        if let Some(ref gov) = st
            .cfg
            .data
            .power
            .cpu_governor
            .clone()
            .or_else(|| st.defaults.cpu_governor.clone())
        {
            let _ = st.hw.set_governor(gov);
        }
        if let Some(t) = st
            .cfg
            .data
            .power
            .turbo_enabled
            .or(st.defaults.turbo_enabled)
        {
            let _ = st.hw.set_turbo_enabled(t);
        }
        if let Some(hwp) = st
            .cfg
            .data
            .power
            .hwp_dynamic_boost
            .or(st.defaults.hwp_dynamic_boost)
        {
            let _ = st.hw.set_hwp_dynamic_boost(hwp);
        }
        if let Some(ref epp) = st
            .cfg
            .data
            .power
            .cpu_epp
            .clone()
            .or_else(|| st.defaults.cpu_epp.clone())
        {
            let _ = st.hw.set_epp(epp);
        }
        if st.hw.probe_gpu_writable()
            && let Some(gw) = st.cfg.data.power.gpu_limit_w.or(st.defaults.gpu_default_w)
        {
            let _ = st.hw.set_gpu_power_limit_w(gw);
        }
    }

    fn apply_fans(st: &mut Inner, force: bool) {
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
                let _ = st.hw.set_profile(prof);
            }
            st.gmode_engaged = false;
        } else if (any_manual || st.guard_fan_floor > 0)
            && st.hw.get_profile().as_deref() == Some("performance")
        {
            if let Some(prof) = fallback_manual_prof {
                let _ = st.hw.set_profile(prof);
            }
        }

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
            let effective_raw = desired_raw.max(st.guard_fan_floor);

            if force || fan.boost_raw != effective_raw {
                let _ = st.hw.set_fan_boost(fan.index, effective_raw);
            }
        }

        if peaks_dirty {
            let _ = st.cfg.save();
        }
    }

    fn apply_power(st: &mut Inner, force: bool) {
        let p = st.cfg.data.power.clone();
        let cpu_clamped = st.cpu_guard_tier > 0 || p.max_temp_c.is_some_and(|c| c <= 60);
        let gpu_clamped = st.gpu_guard_tier > 0;
        let anti_spike_cap = p.max_temp_c.is_some_and(|c| c <= 75);

        if !st.gmode_engaged
            && let Some(ref prof) = p.profile
            && (force || st.hw.get_profile().as_deref() != Some(prof.as_str()))
        {
            let _ = st.hw.set_profile(prof);
        }

        let (msr1, msr2) = st.hw.get_cpu_pl_msr();
        let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();

        if !cpu_clamped {
            if let Some(w) = p.cpu_pl1_w {
                let eff = if anti_spike_cap { w.min(55) } else { w };
                if force || msr1 != Some(eff) || (mmio1.is_some() && mmio1 != Some(eff)) {
                    let _ = st.hw.set_cpu_pl_watts(0, eff);
                }
                st.managed_pl1 = true;
            } else if st.managed_pl1 {
                if let Some(d) = st.defaults.cpu_pl1_w {
                    let eff = if anti_spike_cap { d.min(55) } else { d };
                    let _ = st.hw.set_cpu_pl_watts(0, eff);
                }
                st.managed_pl1 = false;
            }

            if let Some(w) = p.cpu_pl2_w {
                let eff = if anti_spike_cap { w.min(75) } else { w };
                if force || msr2 != Some(eff) || (mmio2.is_some() && mmio2 != Some(eff)) {
                    let _ = st.hw.set_cpu_pl_watts(1, eff);
                }
                st.managed_pl2 = true;
            } else if st.managed_pl2 {
                if let Some(d) = st.defaults.cpu_pl2_w {
                    let eff = if anti_spike_cap { d.min(75) } else { d };
                    let _ = st.hw.set_cpu_pl_watts(1, eff);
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

        if !gpu_clamped {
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
    }

    fn build_snapshot(st: &mut Inner, error: Option<String>) -> Snapshot {
        let gpu_snap = st.hw.read_gpu();
        let (cpu_temp_c, cpu_crit_c) = st.hw.cpu_temp_and_crit();
        let temps = st.hw.read_temps(gpu_snap.as_ref());
        let mut power = st.hw.power_telemetry(gpu_snap.as_ref(), false);
        power.max_temp_c = st.cfg.data.power.max_temp_c;
        power.thermal_guard_active =
            st.cpu_guard_tier > 0 || st.gpu_guard_tier > 0 || st.guard_fan_floor > 0;
        power.thermal_guard_note = st.thermal_guard_note.clone();
        power.gmode_active = st.gmode_engaged && power.profile.as_deref() == Some("performance");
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
