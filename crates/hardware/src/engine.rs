//! Unified control engine for `ai-controld`:
//! independent fans, uncapped thermal power, AlienFX RGB lights, and kernel speed optimizer.

use crate::config::ConfigStore;
use crate::hardware::{Hardware, HardwareDefaults, SysfsRoots};
use crate::lights::{LightsController, LightsWorker};
use crate::protocol::{
    BOOT_GRACE_SECS, DaemonConfig, FanConfig, FanMode, FanTelemetry, GUARD_WATCHDOG_SECS,
    IDLE_CAP_MARGIN_C, LightCommand, LightZone, MAX_TEMP_CAP_C, MIN_SAFE_CPU_PL1_W,
    MIN_SAFE_CPU_PL2_W, MIN_SAFE_GPU_LIMIT_W, MIN_SAFE_MAX_PERF_PCT, MIN_SAFE_PL1_WINDOW_US,
    MIN_TEMP_CAP_C, OptimizeAction, Request, Snapshot, VERSION, normalize_color, pct_to_raw,
    raw_to_pct,
};
use crate::rpm_controller::RpmController;
use crate::sys_opt::{
    SpeedDefaults, SysMetricsCache, apply_optimize_speed, drop_page_cache, read_boot_id,
    read_cmdline, read_sys_metrics, read_uptime_secs, reset_speed_defaults, trim_nvme,
    vacuum_journal,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDLE_SNAPSHOT_TTL: Duration = Duration::from_secs(10);
const RPM_STEP_MIN_INTERVAL: Duration = Duration::from_millis(280);
const MAINT_ACTION_COOLDOWN: Duration = Duration::from_secs(10);
const SENSOR_LOSS_MAX_TICKS: u8 = 3;

/// Pre-serialized immutable telemetry frame served lock-free to `GetState` and `Subscribe`.
#[derive(Clone)]
pub struct PublishedFrame {
    pub ver: u64,
    pub mutation_seq: u64,
    pub snap: Arc<Snapshot>,
    pub json_line: Arc<Vec<u8>>,
    pub built_at: Instant,
}

struct Inner {
    hw: Hardware,
    sys_cache: SysMetricsCache,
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
    boot_id: String,
    safe_mode_reason: Option<String>,
    user_armed_temp_cap: bool,
    tier3_since: Option<Instant>,
    gpu_tier2_since: Option<Instant>,
    cpu_sensor_miss_ticks: u8,
    gpu_sensor_miss_ticks: u8,
    last_effective_max_perf_pct: Option<u8>,
    watchdog_timeout: Duration,
    observed_idle_cpu_c: Option<f32>,
    last_maint_at: Option<Instant>,
    fan_stall_ticks: BTreeMap<u8, u8>,
    last_trim_result: Option<String>,
    last_optimize_ts_ms: Option<u64>,
    last_action_note: Option<String>,
    last_action_domain: Option<String>,
    last_action_ok: bool,
    faults: BTreeMap<String, String>,
}

pub struct ControlEngine {
    inner: Mutex<Inner>,
    lights: LightsWorker,
    published: RwLock<PublishedFrame>,
    sub_cv: (Mutex<u64>, Condvar),
    loop_cv: (Mutex<u64>, Condvar),
    stop: AtomicBool,
    subscribers: AtomicUsize,
    trim_running: AtomicBool,
    maint_running: AtomicBool,
}

fn serialize_frame_line(snap: &Snapshot) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4096);
    if serde_json::to_writer(&mut buf, snap).is_err() {
        buf.clear();
        buf.extend_from_slice(b"{}");
    }
    buf.push(b'\n');
    buf
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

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
        mut roots: SysfsRoots,
        config_path: impl Into<std::path::PathBuf>,
        dry_run: bool,
    ) -> Arc<Self> {
        let config_path = config_path.into();
        let safe_mode_reason = detect_safe_mode(&roots);
        if safe_mode_reason.is_some() {
            // Safe mode must be completely inert: never initialize NVML or wake the dGPU.
            roots.enable_nvml = false;
        }
        let mut hw = Hardware::new(roots.clone(), dry_run);
        let (defaults, speed_defaults, is_fresh_boot, boot_id) = if safe_mode_reason.is_some() {
            let bid = read_boot_id(&roots.proc_roots);
            if let Some((hw_def, spd_def)) = hw.load_existing_boot_defaults() {
                // If an earlier daemon run in this same boot left clamps on, restore stock defaults!
                hw.restore_hardware_defaults(&hw_def);
                (hw_def, spd_def, false, bid)
            } else {
                (HardwareDefaults::default(), SpeedDefaults::default(), true, bid)
            }
        } else {
            hw.load_or_capture_boot_defaults()
        };
        let mut initial_faults = BTreeMap::new();
        let mut startup_note: Option<String> = None;

        let mut cfg = if let Some(ref reason) = safe_mode_reason {
            let msg = format!(
                "Safe mode active ({reason}); skipped saved config — hardware left at stock defaults"
            );
            eprintln!("[ai-controld] warning: {msg}");
            initial_faults.insert("safe_mode".to_string(), msg.clone());
            startup_note = Some(msg);
            ConfigStore::new_safe_default(&config_path)
        } else {
            ConfigStore::load(&config_path)
        };

        if let Some(e) = cfg.active_error() {
            initial_faults.insert("config".to_string(), e.to_string());
        }

        // Sanitize loaded config BEFORE any hardware write:
        // 1. Purge any legacy/hand-edited max_temp_c outside [60..=95]°C.
        // 2. Disarm persisted max_temp_c across reboots (session-scoped per boot_id) so a
        //    reboot ALWAYS starts cleanly without an active thermal clamp.
        // 3. Clamp manual PL1/PL2/GPU limits up to non-starving safety floors.
        if safe_mode_reason.is_none() {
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
        }

        if safe_mode_reason.is_none() {
            let _ = hw.probe_gpu_writable();
            let _ = hw.probe_tcc_writable();
        }
        let sys_cache = SysMetricsCache::new(hw.proc_roots().clone());

        let placeholder_snap = Snapshot {
            ok: true,
            timestamp_ms: now_epoch_ms(),
            daemon_connected: true,
            read_only: safe_mode_reason.is_some(),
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
            persist_error: cfg.active_error().map(str::to_string),
            faults: initial_faults.clone(),
            error: None,
        };
        let placeholder_json = serialize_frame_line(&placeholder_snap);

        let hid_roots = roots.hid_roots;
        let is_safe = safe_mode_reason.is_some();
        let engine = Arc::new_cyclic(|weak_eng: &std::sync::Weak<Self>| {
            let weak_cb = weak_eng.clone();
            let lights = LightsWorker::spawn(hid_roots, dry_run || is_safe, move |res, _meta| {
                if let Some(eng) = weak_cb.upgrade() {
                    let snap = {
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
                    eng.publish_snapshot(snap, true);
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
                    boot_id,
                    safe_mode_reason,
                    user_armed_temp_cap: false,
                    tier3_since: None,
                    gpu_tier2_since: None,
                    cpu_sensor_miss_ticks: 0,
                    gpu_sensor_miss_ticks: 0,
                    last_effective_max_perf_pct: None,
                    watchdog_timeout: Duration::from_secs(GUARD_WATCHDOG_SECS),
                    observed_idle_cpu_c: None,
                    last_maint_at: None,
                    fan_stall_ticks: BTreeMap::new(),
                    last_trim_result: None,
                    last_optimize_ts_ms: None,
                    last_action_note: startup_note,
                    last_action_domain: None,
                    last_action_ok: true,
                    faults: initial_faults,
                }),
                lights,
                published: RwLock::new(PublishedFrame {
                    ver: 0,
                    mutation_seq: 0,
                    snap: Arc::new(placeholder_snap),
                    json_line: Arc::new(placeholder_json),
                    built_at: Instant::now(),
                }),
                sub_cv: (Mutex::new(0), Condvar::new()),
                loop_cv: (Mutex::new(0), Condvar::new()),
                stop: AtomicBool::new(false),
                subscribers: AtomicUsize::new(0),
                trim_running: AtomicBool::new(false),
                maint_running: AtomicBool::new(false),
            }
        });

        engine.tick(true);
        engine
    }

    /// Restore boot-captured stock power & fan defaults on clean daemon shutdown (`SIGTERM`/`SIGINT`)
    /// so stopping or upgrading `ai-controld` NEVER leaves thermal clamps stranded on hardware.
    pub fn restore_on_shutdown(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.safe_mode_reason.is_some() {
            return;
        }
        let clamped_or_boosted = g.cpu_guard_tier > 0
            || g.gpu_guard_tier > 0
            || g.guard_baseline_pl_applied
            || g.guard_fan_floor > 0
            || g.gmode_engaged;
        if clamped_or_boosted {
            g.cpu_guard_tier = 0;
            g.gpu_guard_tier = 0;
            g.guard_fan_floor = 0;
            g.guard_gmode = false;
            g.guard_baseline_pl_applied = false;
            g.tier3_since = None;
            g.gpu_tier2_since = None;
            let defaults = g.defaults.clone();
            g.hw.restore_hardware_defaults(&defaults);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_watchdog_timeout_for_test(&self, timeout: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.watchdog_timeout = timeout;
    }

    fn wake_control_loop(&self) {
        let (lock, cv) = &self.loop_cv;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    fn publish_snapshot(&self, snap: Snapshot, is_mutation: bool) -> PublishedFrame {
        let json_line = Arc::new(serialize_frame_line(&snap));
        let snap_arc = Arc::new(snap);
        let frame = {
            let mut w = self.published.write().unwrap_or_else(|e| e.into_inner());
            let next_ver = w.ver.wrapping_add(1);
            let next_mut = if is_mutation {
                w.mutation_seq.wrapping_add(1)
            } else {
                w.mutation_seq
            };
            let next = PublishedFrame {
                ver: next_ver,
                mutation_seq: next_mut,
                snap: snap_arc,
                json_line,
                built_at: Instant::now(),
            };
            *w = next.clone();
            next
        };
        let (lock, cv) = &self.sub_cv;
        let mut sv = lock.lock().unwrap_or_else(|e| e.into_inner());
        *sv = frame.ver;
        cv.notify_all();
        frame
    }

    fn published_age(&self) -> Duration {
        self.published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .built_at
            .elapsed()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.lights.stop();
        self.wake_control_loop();
        let (lock, cv) = &self.sub_cv;
        let mut sv = lock.lock().unwrap_or_else(|e| e.into_inner());
        *sv = sv.wrapping_add(1);
        cv.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn add_subscriber(&self) -> usize {
        let n = self.subscribers.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            // Wake control loop once when first viewer attaches so telemetry starts promptly.
            self.wake_control_loop();
        }
        n
    }

    pub fn remove_subscriber(&self) {
        self.subscribers.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::SeqCst)
    }

    /// Lock-free O(1) read of the latest pre-serialized telemetry frame.
    /// Zero `Inner` lock, zero sysfs/NVML reads, zero JSON re-serialization.
    pub fn published_frame(&self) -> PublishedFrame {
        self.published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn run_loop(&self) {
        while !self.is_stopped() {
            let (is_safe, interval) = {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if g.safe_mode_reason.is_some() {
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
            // Safe mode is completely inert in the background (zero WMI/NVML polling).
            if is_safe {
                continue;
            }
            self.tick_background();
        }
    }

    /// Wait for the next published telemetry frame while strictly honoring the subscriber's
    /// requested `min_interval` (pushing early ONLY when a user mutation changes state).
    pub fn wait_for_published(
        &self,
        last_ver: u64,
        last_mutation_seq: u64,
        min_interval: Duration,
    ) -> PublishedFrame {
        let deadline = Instant::now() + min_interval;
        let (lock, cv) = &self.sub_cv;
        let mut sv = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stop.load(Ordering::SeqCst) {
                drop(sv);
                return self.published_frame();
            }
            let cur = self.published_frame();
            if cur.mutation_seq != last_mutation_seq {
                drop(sv);
                return cur;
            }
            let now = Instant::now();
            if now >= deadline && cur.ver != last_ver {
                drop(sv);
                return cur;
            }
            let wait_for = if now < deadline {
                deadline.saturating_duration_since(now)
            } else {
                // Deadline already reached; wait up to `min_interval` for next fresh frame
                min_interval
            };
            let observed = *sv;
            let (next_sv, timeout_res) = cv
                .wait_timeout_while(sv, wait_for, |v| {
                    !self.stop.load(Ordering::SeqCst) && *v == observed
                })
                .unwrap_or_else(|e| e.into_inner());
            sv = next_sv;
            if timeout_res.timed_out() && Instant::now() >= deadline {
                drop(sv);
                return self.published_frame();
            }
        }
    }

    pub fn current_snapshot(&self) -> (u64, Snapshot) {
        let frame = self.published_frame();
        (frame.ver, (*frame.snap).clone())
    }

    fn sample_idle_cpu_baseline(st: &mut Inner) {
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();
        let Some(t) = cpu_temp_c else {
            return;
        };
        if !(15.0..=85.0).contains(&t) {
            return;
        }
        let cpu_watts = st.hw.sample_cpu_watts();
        let sys = st
            .sys_cache
            .read(st.last_trim_result.clone(), st.last_optimize_ts_ms);
        let low_watts = cpu_watts.is_some_and(|w| w <= 18.0);
        let low_load = sys.load_avg_1m.is_some_and(|l| l <= 1.0) && t <= 65.0;
        if low_watts || low_load {
            st.observed_idle_cpu_c = Some(match st.observed_idle_cpu_c {
                Some(prev) => prev * 0.8 + t * 0.2,
                None => t,
            });
        }
    }

    /// Background control-loop tick: always runs Thermal Guard / Power / Fans (unless safe mode),
    /// skips NVML when idle (no subscribers and no Thermal Guard) so the dGPU stays asleep,
    /// and skips rebuilding the JSON snapshot when idle and fresh (< 10s).
    fn tick_background(&self) {
        let has_subs = self.subscriber_count() > 0;
        let need_snapshot = has_subs || self.published_age() >= IDLE_SNAPSHOT_TTL;
        let maybe_snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            Self::sample_idle_cpu_baseline(&mut g);
            let poll_gpu = has_subs || g.cfg.data.power.max_temp_c.is_some();
            if g.safe_mode_reason.is_none() {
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
        if let Some(snap) = maybe_snap {
            self.publish_snapshot(snap, false);
        }
    }

    pub fn tick(&self, force: bool) -> Snapshot {
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            Self::sample_idle_cpu_baseline(&mut g);
            let poll_gpu = g.safe_mode_reason.is_none()
                && (self.subscriber_count() > 0 || g.cfg.data.power.max_temp_c.is_some());
            if g.safe_mode_reason.is_none() {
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
        self.publish_snapshot(snap.clone(), force);
        snap
    }

    pub fn handle_request(self: &Arc<Self>, req: Request) -> Snapshot {
        if matches!(req, Request::Ping | Request::GetState | Request::Subscribe { .. }) {
            return (*self.published_frame().snap).clone();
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

        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.hw.begin_tick();
            if let Some(ref reason) = g.safe_mode_reason {
                let msg = format!(
                    "safe mode active ({reason}); remove {} or reboot without ai_control.safe=1 to enable hardware writes",
                    g.hw.safe_mode_file().display()
                );
                g.last_action_domain = Some(domain.to_string());
                g.last_action_ok = false;
                return self.build_snapshot_locked(&mut g, Some(msg));
            }
            let err: Option<String> = match req {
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
            self.build_snapshot_locked(&mut g, err)
        };

        self.publish_snapshot(snap.clone(), true);
        self.wake_control_loop();
        snap
    }

    fn save_cfg(st: &mut Inner) {
        let _ = st.cfg.save();
        if let Some(e) = st.cfg.active_error() {
            st.faults.insert("config".into(), e.to_string());
        } else {
            st.faults.remove("config");
        }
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
        if let Err(e) = thread::Builder::new().name("ac-trim".into()).spawn(move || {
            let outcome = match trim_nvme(false) {
                Ok(msg) => (msg.clone(), format!("NVMe TRIM complete: {msg}"), true),
                Err(e) => (
                    format!("skipped ({e})"),
                    format!("NVMe TRIM skipped: {e}"),
                    false,
                ),
            };
            eng.trim_running.store(false, Ordering::SeqCst);
            let snap = {
                let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.last_trim_result = Some(outcome.0);
                g.last_optimize_ts_ms = Some(now_epoch_ms());
                g.last_action_note = Some(outcome.1);
                g.last_action_domain = Some("optimize".into());
                g.last_action_ok = outcome.2;
                eng.build_snapshot_locked(&mut g, None)
            };
            eng.publish_snapshot(snap, true);
        }) {
            self.trim_running.store(false, Ordering::SeqCst);
            return format!("failed to start background TRIM ({e})");
        }
        "running in background (non-blocking)".to_string()
    }

    fn spawn_background_maint(
        self: &Arc<Self>,
        proc_roots: crate::sys_opt::ProcRoots,
        run_vacuum_and_trim: bool,
    ) -> Result<String, String> {
        if self
            .maint_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok("maintenance already running in background".to_string());
        }
        let eng = Arc::clone(self);
        if let Err(e) = thread::Builder::new().name("ac-maint".into()).spawn(move || {
            let mut parts = Vec::new();
            let mut errs = Vec::new();
            if run_vacuum_and_trim {
                parts.push("VM+NVMe tuned".to_string());
            }
            match drop_page_cache(&proc_roots, false) {
                Ok(n) => parts.push(n),
                Err(e) => errs.push(e),
            }
            let mut trim_res: Option<String> = None;
            if run_vacuum_and_trim {
                match vacuum_journal(false) {
                    Ok(j) => parts.push(j),
                    Err(e) => errs.push(e),
                }
                match trim_nvme(false) {
                    Ok(t) => {
                        trim_res = Some(t.clone());
                        parts.push(format!("TRIM: {t}"));
                    }
                    Err(e) => {
                        trim_res = Some(format!("skipped ({e})"));
                    }
                }
            }
            eng.maint_running.store(false, Ordering::SeqCst);
            let snap = {
                let mut g = eng.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.sys_cache.invalidate_slow();
                if let Some(tr) = trim_res {
                    g.last_trim_result = Some(tr);
                }
                g.last_optimize_ts_ms = Some(now_epoch_ms());
                let prefix = if run_vacuum_and_trim {
                    "Quick Boost: "
                } else {
                    ""
                };
                if !parts.is_empty() {
                    g.last_action_note = Some(format!("{prefix}{}", parts.join(" · ")));
                }
                g.last_action_domain = Some("optimize".into());
                let err = if errs.is_empty() {
                    g.faults.remove("optimize");
                    g.last_action_ok = true;
                    None
                } else {
                    let msg = errs.join("; ");
                    g.faults.insert("optimize".into(), msg.clone());
                    g.last_action_ok = false;
                    Some(msg)
                };
                eng.build_snapshot_locked(&mut g, err)
            };
            eng.publish_snapshot(snap, true);
        }) {
            self.maint_running.store(false, Ordering::SeqCst);
            return Err(format!("failed to start maintenance worker: {e}"));
        }
        Ok(if run_vacuum_and_trim {
            "Quick Boost: VM+NVMe tuned · dropping caches, vacuuming journal & trimming SSD in background".into()
        } else {
            "Dropping clean caches in background (non-blocking)".into()
        })
    }

    fn cmd_optimize(self: &Arc<Self>, st: &mut Inner, action: OptimizeAction) -> Result<(), String> {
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
                let res = self.spawn_background_trim(dry_run);
                st.last_trim_result = Some(res.clone());
                st.last_optimize_ts_ms = Some(now_epoch_ms());
                st.last_action_note = Some(format!("NVMe TRIM: {res}"));
                Ok(())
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
                    let note = self.spawn_background_maint(proc_roots, false)?;
                    st.last_optimize_ts_ms = Some(now_epoch_ms());
                    st.last_action_note = Some(note);
                    Ok(())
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
                    if let Ok(j_note) = vacuum_journal(true) {
                        parts.push(j_note);
                    }
                    let t_note = self.spawn_background_trim(true);
                    st.last_trim_result = Some(t_note.clone());
                    parts.push(format!("TRIM: {t_note}"));
                    st.last_optimize_ts_ms = Some(now_epoch_ms());
                    st.last_action_note = Some(format!("Quick Boost: {}", parts.join(" · ")));
                    Ok(())
                } else {
                    let note = self.spawn_background_maint(proc_roots, true)?;
                    st.last_trim_result = Some("running in background (non-blocking)".into());
                    st.last_optimize_ts_ms = Some(now_epoch_ms());
                    st.last_action_note = Some(note);
                    Ok(())
                }
            }
        }
    }

    fn cmd_light(&self, st: &mut Inner, action: LightCommand) -> Result<(), String> {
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

        Self::save_cfg(st);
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

    fn cmd_set_temp_cap(st: &mut Inner, max_temp_c: Option<u8>) -> Result<(), String> {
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
            st.tier3_since = None;
            st.gpu_tier2_since = None;
            st.cpu_sensor_miss_ticks = 0;
            st.gpu_sensor_miss_ticks = 0;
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
                "Thermal Guard armed <= {c}°C (safe floors: >= {MIN_SAFE_CPU_PL1_W}W PL1 · >= {MIN_SAFE_MAX_PERF_PCT}% P-State)"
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
        Ok(())
    }

    fn cmd_set_profile(st: &mut Inner, profile: Option<String>) -> Result<(), String> {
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
                    let hi = st.hw.cpu_pl_max_w().max(1);
                    let lo = MIN_SAFE_CPU_PL1_W.min(hi);
                    let w = parse_u32(&value, field)?.clamp(lo, hi);
                    st.hw.set_cpu_pl_watts(0, w)?;
                    st.cfg.data.power.cpu_pl1_w = Some(w);
                    st.managed_pl1 = true;
                }
            }
            "cpu_pl2_w" => {
                if is_clear {
                    st.cfg.data.power.cpu_pl2_w = None;
                } else {
                    let hi = st.hw.cpu_pl_max_w().max(1);
                    let lo = MIN_SAFE_CPU_PL2_W.min(hi);
                    let w = parse_u32(&value, field)?.clamp(lo, hi);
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
                    let applied = st.hw.set_gpu_power_limit_w(w)?;
                    st.cfg.data.power.gpu_limit_w = Some(applied);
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
                    || value == serde_json::Value::Bool(false)
                    || value
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none"))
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
        Ok(())
    }

    fn cmd_uncap_max_watts(st: &mut Inner) -> Result<(), String> {
        // Explicitly unleashing max watts clears any active low-temp ceiling guard and restores P-states.
        st.cfg.data.power.max_temp_c = None;
        st.cfg.data.power.max_temp_boot_id = None;
        st.user_armed_temp_cap = false;
        st.tier3_since = None;
        st.faults.remove("thermal_guard");
        st.cpu_guard_tier = 0;
        st.gpu_guard_tier = 0;
        st.guard_fan_floor = 0;
        st.guard_gmode = false;
        st.guard_baseline_pl_applied = false;
        st.thermal_guard_note = None;
        let _ = st.hw.set_max_perf_pct(100);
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
        if st.hw.get_tcc_offset_c().is_some() && st.hw.probe_tcc_writable() {
            if let Err(e) = st.hw.set_tcc_offset_c(0) {
                errors.push(e);
            } else {
                st.cfg.data.power.tcc_offset_c = Some(0);
                st.managed_tcc = true;
            }
        }
        if st.hw.probe_gpu_writable()
            && let Some(gpu_max) = st.hw.read_gpu().and_then(|g| g.max_w)
            && let Ok(applied) = st.hw.set_gpu_power_limit_w(gpu_max)
        {
            st.cfg.data.power.gpu_limit_w = Some(applied);
            st.managed_gpu = true;
        }

        Self::save_cfg(st);
        Self::apply_fans(st, true);
        let tcc_note = if st.hw.probe_tcc_writable() {
            " · 100°C TCC"
        } else {
            ""
        };
        st.last_action_note = Some(format!(
            "Uncapped to {max_w}W CPU (MSR+MMIO) · Performance{tcc_note}"
        ));

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn cmd_reset_power_stock(st: &mut Inner) -> Result<(), String> {
        // Preserve the user's Max Temp Guard ceiling when resetting manual power overrides to stock!
        let saved_temp_cap = st.cfg.data.power.max_temp_c;
        let saved_boot_id = st.cfg.data.power.max_temp_boot_id.clone();
        st.cfg.data.power = Default::default();
        st.cfg.data.power.max_temp_c = saved_temp_cap;
        st.cfg.data.power.max_temp_boot_id = saved_boot_id;
        if saved_temp_cap.is_none() {
            st.cpu_guard_tier = 0;
            st.gpu_guard_tier = 0;
            st.guard_fan_floor = 0;
            st.guard_gmode = false;
            st.guard_baseline_pl_applied = false;
            st.tier3_since = None;
            st.thermal_guard_note = None;
        }
        Self::restore_guard_released_power(st);
        if st.hw.get_profile_choices().iter().any(|c| c == "balanced") {
            let _ = st.hw.set_profile("balanced");
        } else if let Some(ref p) = st.defaults.profile {
            let _ = st.hw.set_profile(p);
        }
        Self::save_cfg(st);
        if saved_temp_cap.is_some() {
            Self::apply_thermal_guard(st, true);
        }
        Self::apply_power(st, true);
        Self::apply_fans(st, true);
        st.last_action_note = Some(if let Some(cap) = saved_temp_cap {
            format!("Restored stock power defaults (Max Temp Guard <= {cap}°C preserved)")
        } else {
            "Restored stock balanced power defaults".into()
        });
        Ok(())
    }

    fn auto_release_guard(st: &mut Inner, msg: String) {
        eprintln!("[ai-controld] warning: {msg}");
        st.cfg.data.power.max_temp_c = None;
        st.cfg.data.power.max_temp_boot_id = None;
        st.user_armed_temp_cap = false;
        st.cpu_guard_tier = 0;
        st.gpu_guard_tier = 0;
        st.guard_fan_floor = 0;
        st.guard_gmode = false;
        st.guard_baseline_pl_applied = false;
        st.tier3_since = None;
        st.gpu_tier2_since = None;
        st.cpu_sensor_miss_ticks = 0;
        st.gpu_sensor_miss_ticks = 0;
        st.last_effective_max_perf_pct = None;
        Self::restore_guard_released_power(st);
        Self::save_cfg(st);
        st.faults.insert("thermal_guard".into(), msg.clone());
        st.thermal_guard_note = Some(msg.clone());
        st.last_action_note = Some(msg);
    }

    /// Boot-safe closed-loop software Thermal Guard enforcing `max_temp_c` (`60..=95°C`) even when
    /// Dell BIOS locks Intel TCC. Uses proactive fan overdrive first, then layers non-starving
    /// P-State (`>= 45%`), RAPL (`PL1 >= 30W`, `PL2 >= 45W`, `window >= 2s`), `no_turbo`,
    /// `balance_power` EPP, and NVML GPU (`>= 80W`) limits with hysteresis, a 90s boot grace
    /// period, sensor-loss fail-safe, and a 120s CPU+GPU auto-release watchdog. NEVER lowers `min_perf_pct`.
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
            st.tier3_since = None;
            st.gpu_tier2_since = None;
            st.cpu_sensor_miss_ticks = 0;
            st.gpu_sensor_miss_ticks = 0;
            st.last_effective_max_perf_pct = None;
            if !st.faults.contains_key("thermal_guard") {
                st.thermal_guard_note = None;
            }
            if was_active {
                Self::restore_guard_released_power(st);
            }
            return;
        };

        // Defensive belt-and-suspenders guard: refuse to ever clamp an out-of-range cap.
        if !(MIN_TEMP_CAP_C..=MAX_TEMP_CAP_C).contains(&cap_u8) {
            Self::auto_release_guard(
                st,
                format!(
                    "Cleared unsafe Thermal Guard cap ({cap_u8}°C; minimum allowed is {MIN_TEMP_CAP_C}°C)"
                ),
            );
            return;
        }

        // Boot grace period: never engage thermal clamping during the first 90s of system uptime
        // unless the user explicitly armed a cap in this session.
        if !st.user_armed_temp_cap
            && let Some(up) = read_uptime_secs(st.hw.proc_roots())
            && up < (BOOT_GRACE_SECS as f64)
        {
            let rem = ((BOOT_GRACE_SECS as f64) - up).ceil().max(1.0) as u64;
            st.cpu_guard_tier = 0;
            st.gpu_guard_tier = 0;
            st.guard_fan_floor = 0;
            st.guard_gmode = false;
            st.tier3_since = None;
            st.gpu_tier2_since = None;
            st.thermal_guard_note = Some(format!(
                "Boot grace ({rem}s left) — <= {cap_u8}°C deferred until boot settles"
            ));
            return;
        }

        let cap = cap_u8 as f32;
        let (cpu_temp_c, _) = st.hw.cpu_temp_and_crit();

        // Fail-safe CPU watchdog check BEFORE any NVML call so a missing CPU sensor or
        // stalled GPU driver can NEVER bypass the auto-release watchdog!
        if cpu_temp_c.is_none() {
            if st.cpu_guard_tier > 0 || st.guard_baseline_pl_applied {
                st.cpu_sensor_miss_ticks = st.cpu_sensor_miss_ticks.saturating_add(1);
                let watchdog_expired = st
                    .tier3_since
                    .is_some_and(|s| s.elapsed() >= st.watchdog_timeout);
                if st.cpu_sensor_miss_ticks >= SENSOR_LOSS_MAX_TICKS || watchdog_expired {
                    Self::auto_release_guard(
                        st,
                        format!(
                            "Auto-released <= {cap_u8}°C Thermal Guard: CPU temperature sensor read failed"
                        ),
                    );
                    return;
                }
            }
        } else {
            st.cpu_sensor_miss_ticks = 0;
        }

        let gpu_snap = st.hw.read_gpu();
        if st.defaults.gpu_default_w.is_none()
            && let Some(dw) = gpu_snap.as_ref().and_then(|g| g.default_w)
        {
            st.defaults.gpu_default_w = Some(dw);
            st.hw.update_boot_default_gpu_w(dw);
        }
        let gpu_temp_c = gpu_snap.as_ref().and_then(|g| g.temp_c);
        let hot = match (cpu_temp_c, gpu_temp_c) {
            (Some(c), Some(g)) => Some(c.max(g)),
            (c, g) => c.or(g),
        };

        // 1. Continuous proactive fan floor (fans cool first without starving CPU!)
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

        // 2. Non-starving CPU P-State / Governor / Turbo / RAPL clamping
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

            // Auto-release watchdog: if heavy clamping (tier >= 3) stays stuck continuously
            // for >= watchdog_timeout (default 120s), disarm and restore stock power so the
            // machine can NEVER get stuck permanently throttled.
            if next_tier >= 3 {
                let now = Instant::now();
                let started = *st.tier3_since.get_or_insert(now);
                if now.duration_since(started) >= st.watchdog_timeout {
                    let secs = st.watchdog_timeout.as_secs().max(1);
                    Self::auto_release_guard(
                        st,
                        format!(
                            "Auto-released <= {cap_u8}°C Thermal Guard after {secs}s of sustained heavy clamping to keep system responsive"
                        ),
                    );
                    return;
                }
            } else {
                st.tier3_since = None;
            }

            st.cpu_guard_tier = next_tier;

            let user_pl1 = st.cfg.data.power.cpu_pl1_w.unwrap_or(st.hw.cpu_pl_max_w());
            let user_pl2 = st.cfg.data.power.cpu_pl2_w.unwrap_or(st.hw.cpu_pl_max_w());
            let gov_choices = st.hw.governor_choices();
            let epp_choices = st.hw.epp_choices();
            let has_powersave = gov_choices.iter().any(|g| g == "powersave");

            match next_tier {
                4 => {
                    // Highest safe tier: >= 30W PL1 / 45W PL2 / 45% P-State (NEVER starves CPU)
                    let pl1_cap = user_pl1.min(MIN_SAFE_CPU_PL1_W).max(MIN_SAFE_CPU_PL1_W);
                    let pl2_cap = user_pl2.min(MIN_SAFE_CPU_PL2_W).max(MIN_SAFE_CPU_PL2_W);
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    st.last_effective_max_perf_pct =
                        st.hw.set_max_perf_pct(MIN_SAFE_MAX_PERF_PCT).ok();
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(MIN_SAFE_PL1_WINDOW_US);
                    let _ = st.hw.set_cpu_pl_watts(0, pl1_cap);
                    let _ = st.hw.set_cpu_pl_watts(1, pl2_cap);
                    if epp_choices.iter().any(|e| e == "balance_power") {
                        let _ = st.hw.set_epp("balance_power");
                    }
                    st.guard_fan_floor = 255;
                    st.guard_gmode = st.hw.gmode_ready();
                    st.guard_baseline_pl_applied = true;
                }
                3 => {
                    let pl1_cap = user_pl1.min(35).max(MIN_SAFE_CPU_PL1_W);
                    let pl2_cap = user_pl2.min(50).max(MIN_SAFE_CPU_PL2_W);
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    st.last_effective_max_perf_pct = st.hw.set_max_perf_pct(55).ok();
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(MIN_SAFE_PL1_WINDOW_US);
                    let _ = st.hw.set_cpu_pl_watts(0, pl1_cap);
                    let _ = st.hw.set_cpu_pl_watts(1, pl2_cap);
                    if epp_choices.iter().any(|e| e == "balance_power") {
                        let _ = st.hw.set_epp("balance_power");
                    }
                    st.guard_fan_floor = 255;
                    st.guard_gmode = st.hw.gmode_ready();
                    st.guard_baseline_pl_applied = true;
                }
                2 => {
                    let pl1_cap = user_pl1.min(42).max(MIN_SAFE_CPU_PL1_W);
                    let pl2_cap = user_pl2.min(60).max(MIN_SAFE_CPU_PL2_W);
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    st.last_effective_max_perf_pct = st.hw.set_max_perf_pct(70).ok();
                    let _ = st.hw.set_turbo_enabled(false);
                    let _ = st.hw.set_hwp_dynamic_boost(false);
                    let _ = st.hw.set_cpu_pl1_window_us(MIN_SAFE_PL1_WINDOW_US);
                    let _ = st.hw.set_cpu_pl_watts(0, pl1_cap);
                    let _ = st.hw.set_cpu_pl_watts(1, pl2_cap);
                    if epp_choices.iter().any(|e| e == "balance_power") {
                        let _ = st.hw.set_epp("balance_power");
                    }
                    st.guard_baseline_pl_applied = true;
                }
                1 => {
                    let pl1_cap = user_pl1.min(50).max(MIN_SAFE_CPU_PL1_W);
                    let pl2_cap = user_pl2.min(70).max(MIN_SAFE_CPU_PL2_W);
                    if has_powersave {
                        let _ = st.hw.set_governor("powersave");
                    }
                    st.last_effective_max_perf_pct = st.hw.set_max_perf_pct(85).ok();
                    if prev_cpu_tier >= 2 {
                        let want_turbo = st
                            .cfg
                            .data
                            .power
                            .turbo_enabled
                            .or(st.defaults.turbo_enabled)
                            .unwrap_or(true);
                        let _ = st.hw.set_turbo_enabled(want_turbo);
                    }
                    let _ = st.hw.set_cpu_pl1_window_us(MIN_SAFE_PL1_WINDOW_US);
                    let _ = st.hw.set_cpu_pl_watts(0, pl1_cap);
                    let _ = st.hw.set_cpu_pl_watts(1, pl2_cap);
                    if epp_choices.iter().any(|e| e == "balance_power") {
                        let _ = st.hw.set_epp("balance_power");
                    }
                    st.guard_baseline_pl_applied = true;
                }
                _ => {
                    st.last_effective_max_perf_pct = None;
                    if prev_cpu_tier > 0 {
                        Self::restore_guard_released_power(st);
                    }
                    // Gentle anti-spike shield for <=75°C caps: prevents sudden 165W bursts
                    // while keeping full 100% P-State and turbo responsiveness at idle/normal load.
                    if cap_u8 <= 75 {
                        let (msr1, msr2) = st.hw.get_cpu_pl_msr();
                        let (mmio1, mmio2) = st.hw.get_cpu_pl_mmio();
                        let cap_pl1 = user_pl1.min(55).max(MIN_SAFE_CPU_PL1_W);
                        let cap_pl2 = user_pl2.min(75).max(MIN_SAFE_CPU_PL2_W);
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

        // 3. GPU Power thermal clamping (NVML, safe floor >= 80W, with sensor-loss & watchdog)
        let prev_gpu_tier = st.gpu_guard_tier;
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
            } else {
                prev_gpu_tier
            };

            if next_gpu > 0 && st.hw.probe_gpu_writable() {
                if next_gpu == 2 {
                    let now = Instant::now();
                    let started = *st.gpu_tier2_since.get_or_insert(now);
                    if now.duration_since(started) >= st.watchdog_timeout {
                        let secs = st.watchdog_timeout.as_secs().max(1);
                        Self::auto_release_guard(
                            st,
                            format!(
                                "Auto-released <= {cap_u8}°C Thermal Guard after {secs}s of sustained GPU clamping"
                            ),
                        );
                        return;
                    }
                    st.guard_fan_floor = 255;
                    st.guard_gmode = st.hw.gmode_ready();
                } else {
                    st.gpu_tier2_since = None;
                }
                let target_w = if next_gpu == 2 {
                    MIN_SAFE_GPU_LIMIT_W
                } else {
                    95
                };
                let user_gpu = st.cfg.data.power.gpu_limit_w.unwrap_or(target_w);
                let clamp_w = user_gpu.min(target_w).max(MIN_SAFE_GPU_LIMIT_W);
                let cur = gpu_snap.as_ref().and_then(|g| g.limit_w);
                if force || cur.is_none_or(|w| w > clamp_w + 2) {
                    if st.hw.set_gpu_power_limit_w(clamp_w).is_ok() {
                        st.gpu_guard_tier = next_gpu;
                    } else if !st.hw.probe_gpu_writable() {
                        st.gpu_guard_tier = 0;
                        st.gpu_tier2_since = None;
                    }
                } else {
                    st.gpu_guard_tier = next_gpu;
                }
            } else {
                st.gpu_tier2_since = None;
                st.gpu_guard_tier = 0;
                if prev_gpu_tier > 0 && st.hw.probe_gpu_writable() {
                    let target_w = st
                        .cfg
                        .data
                        .power
                        .gpu_limit_w
                        .or(st.defaults.gpu_default_w)
                        .or_else(|| gpu_snap.as_ref().and_then(|g| g.default_w));
                    if let Some(w) = target_w {
                        let _ = st.hw.restore_gpu_power_limit_w(w);
                    }
                }
            }
        } else if prev_gpu_tier > 0 {
            st.gpu_sensor_miss_ticks = st.gpu_sensor_miss_ticks.saturating_add(1);
            if st.gpu_sensor_miss_ticks >= SENSOR_LOSS_MAX_TICKS {
                st.gpu_guard_tier = 0;
                st.gpu_tier2_since = None;
                st.gpu_sensor_miss_ticks = 0;
                if st.hw.probe_gpu_writable() {
                    let target_w = st
                        .cfg
                        .data
                        .power
                        .gpu_limit_w
                        .or(st.defaults.gpu_default_w)
                        .or_else(|| st.hw.read_gpu().and_then(|g| g.default_w));
                    if let Some(w) = target_w {
                        let _ = st.hw.restore_gpu_power_limit_w(w);
                    }
                }
            }
        }

        // 4. Truthful telemetry status note (reflects actual read-back P-State if OS pins min_perf_pct)
        let pstate_label = |requested: u8| -> String {
            match st.last_effective_max_perf_pct {
                Some(actual) if actual > requested => format!("P-State pinned {actual}% by OS"),
                Some(actual) => format!("{actual}% P-State"),
                None => format!("{requested}% P-State"),
            }
        };
        st.thermal_guard_note = Some(if st.cpu_guard_tier >= 4 {
            format!(
                "Safe clamp <= {cap_u8}°C ({MIN_SAFE_CPU_PL1_W}W · {} · Turbo OFF · Max Fans)",
                pstate_label(MIN_SAFE_MAX_PERF_PCT)
            )
        } else if st.cpu_guard_tier == 3 {
            format!(
                "Hard clamp <= {cap_u8}°C (35W · {} · Turbo OFF · Max Fans)",
                pstate_label(55)
            )
        } else if st.cpu_guard_tier == 2 {
            format!(
                "Holding <= {cap_u8}°C (42W · {} · Turbo OFF)",
                pstate_label(70)
            )
        } else if st.cpu_guard_tier == 1 {
            format!(
                "Cooling <= {cap_u8}°C (50W · {} · Fans ramped)",
                pstate_label(85)
            )
        } else if st.gpu_guard_tier > 0 {
            format!("GPU clamped <= {cap_u8}°C (>= {MIN_SAFE_GPU_LIMIT_W}W)")
        } else if st.guard_fan_floor > 0 {
            format!(
                "Pre-cooling <= {cap_u8}°C (fan floor {}%)",
                raw_to_pct(st.guard_fan_floor)
            )
        } else {
            format!("Armed <= {cap_u8}°C (boot-safe · >= {MIN_SAFE_CPU_PL1_W}W floor)")
        });
    }

    fn restore_guard_released_power(st: &mut Inner) {
        // Restore MSR and MMIO RAPL domains independently so turning the guard off NEVER
        // raises MMIO above its stock boot limit (e.g. 195W MSR + 165W MMIO on x17 R2).
        if let Some(w) = st.cfg.data.power.cpu_pl1_w {
            let _ = st.hw.set_cpu_pl_watts(0, w);
        } else {
            if let Some(w) = st.defaults.cpu_pl1_w {
                let _ = st.hw.set_cpu_pl_msr_watts(0, w);
            }
            if let Some(w) = st.defaults.cpu_mmio_pl1_w {
                let _ = st.hw.set_cpu_pl_mmio_watts(0, w);
            }
        }
        if let Some(w) = st.cfg.data.power.cpu_pl2_w {
            let _ = st.hw.set_cpu_pl_watts(1, w);
        } else {
            if let Some(w) = st.defaults.cpu_pl2_w {
                let _ = st.hw.set_cpu_pl_msr_watts(1, w);
            }
            if let Some(w) = st.defaults.cpu_mmio_pl2_w {
                let _ = st.hw.set_cpu_pl_mmio_watts(1, w);
            }
        }
        if let Some(win) = st.defaults.cpu_pl1_window_us {
            let _ = st.hw.set_cpu_pl1_window_us(win);
        }
        let restore_max_p = st
            .defaults
            .max_perf_pct
            .unwrap_or(100)
            .max(MIN_SAFE_MAX_PERF_PCT);
        let _ = st.hw.set_max_perf_pct(restore_max_p);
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
        if st.gpu_guard_tier == 0 && st.hw.probe_gpu_writable() {
            let target_w = st
                .cfg
                .data
                .power
                .gpu_limit_w
                .or(st.defaults.gpu_default_w)
                .or_else(|| st.hw.read_gpu().and_then(|g| g.default_w));
            if let Some(gw) = target_w {
                let _ = st.hw.restore_gpu_power_limit_w(gw);
            }
        }
        // Restore boot platform_profile only when guard fan floor is also inactive (avoids
        // switching to `performance` and straight back while pre-cooling fans are active).
        let any_manual = st
            .cfg
            .data
            .fans
            .values()
            .any(|f| matches!(f.mode, FanMode::Boost | FanMode::Rpm | FanMode::Max));
        if !any_manual
            && st.guard_fan_floor == 0
            && st.cfg.data.power.profile.is_none()
            && let Some(ref prof) = st.defaults.profile.clone()
        {
            let _ = st.hw.set_profile_bg(prof);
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
                if force {
                    let _ = st.hw.set_profile(prof);
                } else {
                    let _ = st.hw.set_profile_bg(prof);
                }
            }
            st.gmode_engaged = false;
        } else if (any_manual || st.guard_fan_floor > 0)
            && st.hw.get_profile().as_deref() == Some("performance")
        {
            if let Some(prof) = fallback_manual_prof {
                if force {
                    let _ = st.hw.set_profile(prof);
                } else {
                    let _ = st.hw.set_profile_bg(prof);
                }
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

            if force || fan.boost_raw != effective_raw {
                if let Err(e) = st.hw.set_fan_boost(fan.index, effective_raw) {
                    fan_errs.push(e);
                }
            }

            // Detect stalled / dead / disconnected fans (0 RPM while warm, boosted, or sibling spinning fast)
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
        if stalled_msgs.is_empty() {
            st.faults.remove("fan_stall");
        } else {
            st.faults.insert("fan_stall".into(), stalled_msgs.join("; "));
        }

        if peaks_dirty {
            Self::save_cfg(st);
        }
    }

    fn apply_power(st: &mut Inner, force: bool) {
        let p = st.cfg.data.power.clone();
        let cpu_clamped = st.cpu_guard_tier > 0;
        let gpu_clamped = st.gpu_guard_tier > 0;
        let anti_spike_cap = p.max_temp_c.is_some_and(|c| c <= 75);

        // Avoid ACPI `platform_profile` ping-pong with `apply_fans`:
        // - Without G-Mode (`force_gmode=1`), any manual fan boost or guard ramp requires non-`performance`.
        // - Even with G-Mode armed, partial manual fans (not All MAX) require non-`performance`.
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
                    let _ = st.hw.set_cpu_pl_msr_watts(0, eff);
                }
                if let Some(d) = st.defaults.cpu_mmio_pl1_w {
                    let eff = if anti_spike_cap { d.min(55) } else { d };
                    let _ = st.hw.set_cpu_pl_mmio_watts(0, eff);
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
                    let _ = st.hw.set_cpu_pl_msr_watts(1, eff);
                }
                if let Some(d) = st.defaults.cpu_mmio_pl2_w {
                    let eff = if anti_spike_cap { d.min(75) } else { d };
                    let _ = st.hw.set_cpu_pl_mmio_watts(1, eff);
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
                if st.hw.probe_gpu_writable() {
                    let cur = st.hw.read_gpu().and_then(|g| g.limit_w);
                    if force || cur.is_some_and(|w| w.abs_diff(gw) > 2) {
                        let _ = st.hw.set_gpu_power_limit_w(gw);
                    }
                    st.managed_gpu = true;
                }
            } else if st.managed_gpu {
                if st.hw.probe_gpu_writable() {
                    let target_w = st
                        .defaults
                        .gpu_default_w
                        .or_else(|| st.hw.read_gpu().and_then(|g| g.default_w));
                    if let Some(d) = target_w {
                        let _ = st.hw.restore_gpu_power_limit_w(d);
                    }
                }
                st.managed_gpu = false;
            }
        }
    }

    fn build_snapshot_locked(&self, st: &mut Inner, error: Option<String>) -> Snapshot {
        self.build_snapshot_locked_opts(st, error, st.safe_mode_reason.is_none())
    }

    fn build_snapshot_locked_opts(
        &self,
        st: &mut Inner,
        error: Option<String>,
        poll_gpu: bool,
    ) -> Snapshot {
        let gpu_snap = if poll_gpu { st.hw.read_gpu() } else { None };
        if st.defaults.gpu_default_w.is_none()
            && let Some(dw) = gpu_snap.as_ref().and_then(|g| g.default_w)
        {
            st.defaults.gpu_default_w = Some(dw);
            st.hw.update_boot_default_gpu_w(dw);
        }
        let (cpu_temp_c, cpu_crit_c) = st.hw.cpu_temp_and_crit();
        let temps = st.hw.read_temps(gpu_snap.as_ref());
        let mut power = st.hw.power_telemetry(gpu_snap.as_ref(), false);
        power.max_temp_c = st.cfg.data.power.max_temp_c;
        power.thermal_guard_active =
            st.cpu_guard_tier > 0 || st.gpu_guard_tier > 0 || st.guard_fan_floor > 0;
        power.thermal_guard_note = st.thermal_guard_note.clone();
        power.gmode_active = st.gmode_engaged && power.profile.as_deref() == Some("performance");
        let sys_metrics = st
            .sys_cache
            .read(st.last_trim_result.clone(), st.last_optimize_ts_ms);
        let lights = self.lights.telemetry(&st.cfg.data.lights);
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
                let sane_ceiling = f.hw_max_rpm.saturating_mul(3).clamp(6000, 10000);
                let learned = st
                    .cfg
                    .data
                    .learned_max_rpm
                    .get(&f.index)
                    .copied()
                    .unwrap_or(0)
                    .min(sane_ceiling);
                let observed_max_rpm = f.hw_max_rpm.max(learned).max(f.rpm.min(sane_ceiling));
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
            read_only: st.safe_mode_reason.is_some(),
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
            last_action_domain: st.last_action_domain.clone(),
            last_action_ok: st.last_action_ok,
            persist_error: st.cfg.active_error().map(str::to_string),
            faults: st.faults.clone(),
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
            last_action_domain: None,
            last_action_ok: true,
            persist_error: None,
            faults: BTreeMap::new(),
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
