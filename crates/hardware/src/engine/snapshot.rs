//! Monotonic snapshot construction, single-serialization publication (`AC-SPD-3`),
//! subscriber notification, and local read-only snapshot generation.

use super::{ControlEngine, Inner, now_epoch_ms};
use crate::hardware::{Hardware, SysfsRoots};
use crate::lights::LightsController;
use crate::nvml::NvmlSnapshot;
use crate::protocol::{DaemonConfig, FanMode, FanTelemetry, Snapshot, TempReading, VERSION};
use crate::sys_opt::read_sys_metrics;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Pre-serialized immutable telemetry frame served via low-contention `RwLock` read
/// to `GetState`, `Subscribe`, and mutation responses with a single JSON serialization.
#[derive(Clone)]
pub struct PublishedFrame {
    pub generation: u64,
    pub ver: u64,
    pub mutation_seq: u64,
    pub snap: Arc<Snapshot>,
    pub json_line: Arc<Vec<u8>>,
    pub built_at: Instant,
}

pub(super) fn serialize_frame_line(snap: &Snapshot) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4096);
    if serde_json::to_writer(&mut buf, snap).is_err() {
        buf.clear();
        buf.extend_from_slice(b"{}");
    }
    buf.push(b'\n');
    buf
}

/// Resolve top-level `gpu_temp_c` cleanly (`F-4-3`):
/// - Prefer live NVML temperature whenever the dGPU is awake.
/// - Never surface the Alienware EC placeholder (`2.0°C`) while the dGPU is RTD3-suspended
///   or when the EC reading is implausibly low (`<= 5.0°C`).
fn resolve_gpu_temp_c(
    gpu_snap: Option<&NvmlSnapshot>,
    temps: &[TempReading],
    gpu_suspended: bool,
) -> Option<f32> {
    if let Some(t) = gpu_snap.and_then(|g| g.temp_c) {
        return Some(t);
    }
    if gpu_suspended {
        return None;
    }
    temps
        .iter()
        .find(|t| t.label.starts_with("GPU") && t.temp_c > 5.0)
        .map(|t| t.temp_c)
}

impl ControlEngine {
    pub(super) fn publish_snapshot(
        &self,
        generation: u64,
        snap: Snapshot,
        is_mutation: bool,
    ) -> PublishedFrame {
        #[cfg(test)]
        {
            let hook = self
                .before_publish_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = hook {
                cb(generation, is_mutation);
            }
            self.serialization_count.fetch_add(1, Ordering::SeqCst);
        }

        let json_line = Arc::new(serialize_frame_line(&snap));
        let snap_arc = Arc::new(snap);
        let built_at = Instant::now();

        let (frame, published_new) = {
            let mut w = self.published.write().unwrap_or_else(|e| e.into_inner());
            // Reject stale out-of-order publications so concurrent background ticks can NEVER
            // regress subscribers or `GetState` past a newer mutation (`AC-SPD-3`).
            if generation <= w.generation && w.generation > 0 {
                (
                    PublishedFrame {
                        generation,
                        ver: w.ver,
                        mutation_seq: w.mutation_seq,
                        snap: snap_arc,
                        json_line,
                        built_at,
                    },
                    false,
                )
            } else {
                let next_ver = w.ver.wrapping_add(1);
                let next_mut = if is_mutation {
                    w.mutation_seq.wrapping_add(1)
                } else {
                    w.mutation_seq
                };
                let next = PublishedFrame {
                    generation,
                    ver: next_ver,
                    mutation_seq: next_mut,
                    snap: snap_arc,
                    json_line,
                    built_at,
                };
                *w = next.clone();
                (next, true)
            }
        };

        if published_new {
            let (lock, cv) = &self.sub_cv;
            let mut sv = lock.lock().unwrap_or_else(|e| e.into_inner());
            *sv = frame.ver;
            cv.notify_all();
            self.notify_publish_wake_fd();
        }
        frame
    }

    pub(super) fn published_age(&self) -> Duration {
        self.published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .built_at
            .elapsed()
    }

    /// Low-contention `RwLock` O(1) read of the latest pre-serialized telemetry frame.
    /// Zero `Inner` lock, zero sysfs/NVML reads, zero JSON re-serialization.
    pub fn published_frame(&self) -> PublishedFrame {
        self.published
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

    pub(super) fn build_snapshot_locked(
        &self,
        st: &mut Inner,
        error: Option<String>,
    ) -> (u64, Snapshot) {
        self.build_snapshot_locked_opts(st, error, !st.is_restricted())
    }

    pub(super) fn build_snapshot_locked_opts(
        &self,
        st: &mut Inner,
        error: Option<String>,
        poll_gpu: bool,
    ) -> (u64, Snapshot) {
        st.state_generation = st.state_generation.wrapping_add(1);
        let generation = st.state_generation;

        let gpu_snap = if poll_gpu { st.hw.read_gpu() } else { None };
        if poll_gpu {
            Self::sync_gpu_fault(st);
            let _ = Self::backfill_gpu_default_w(st, gpu_snap.as_ref());
        }
        let (cpu_temp_c, cpu_crit_c) = st.hw.cpu_temp_and_crit();
        let temps = st.hw.read_temps(gpu_snap.as_ref());
        let mut power = st.hw.power_telemetry(gpu_snap.as_ref(), false);
        if !st.hw.is_gpu_pci_suspended()
            && st.defaults.gpu_default_w.is_none()
            && st.faults.contains_key("boot_defaults")
            && gpu_snap.is_some()
        {
            power.gpu_limit_writable = false;
            power.gpu_limit_state = Some("unverified_default".into());
            power.gpu_uncapped = false;
            power.uncapped = false;
        }
        power.max_temp_c = st.cfg.data.power.max_temp_c;
        power.thermal_guard_active = st.cpu_guard_tier > 0
            || st.gpu_guard_tier > 0
            || st.gpu_below_floor_active
            || st.guard_fan_floor > 0;
        power.thermal_guard_note = st.thermal_guard_note.clone();
        // Export the exact commanded `guard_fan_floor` percentage without fabricating 100% when
        // physical GPU tier 2 is retained during cool-down (`R14-07`).
        power.guard_fan_floor_pct = crate::protocol::raw_to_pct(st.guard_fan_floor);
        power.guard_fans_applied = st.guard_fans_applied;
        power.gmode_active = st.gmode_engaged && power.profile.as_deref() == Some("performance");
        let sys_metrics = st
            .sys_cache
            .read(st.last_trim_result.clone(), st.last_optimize_ts_ms);
        let lights = self.lights.telemetry(&st.cfg.data.lights);
        let gpu_temp_c =
            resolve_gpu_temp_c(gpu_snap.as_ref(), &temps, st.hw.is_gpu_pci_suspended());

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

        let snap = Snapshot {
            ok: error.is_none(),
            timestamp_ms: now_epoch_ms(),
            daemon_connected: true,
            read_only: st.is_restricted(),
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
            maint_running: self.maint_running.load(Ordering::SeqCst)
                || self.trim_running.load(Ordering::SeqCst),
            persist_error: st.cfg.active_error().map(str::to_string),
            faults: st.faults.clone(),
            error,
        };
        (generation, snap)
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
        let gpu_temp_c = resolve_gpu_temp_c(gpu_snap.as_ref(), &temps, hw.is_gpu_pci_suspended());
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
            maint_running: false,
            persist_error: None,
            faults: BTreeMap::new(),
            error: Some(
                "ai-controld is not running (read-only view). Install & start with: sudo ./install.sh --daemon"
                    .to_string(),
            ),
        }
    }
}
