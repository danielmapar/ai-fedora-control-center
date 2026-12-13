//! Isolated single-thread NVML worker with bounded timeouts, timestamped cache expiry,
//! RTD3 sleeping-GPU zero-wake gating, and lazy reopen on wake (`F-3-1`).

use super::Hardware;
use super::defaults::{PendingGpuDispatch, PendingGpuOpKind};
use super::sysfs::read_trimmed;
use crate::nvml::{NvmlClient, NvmlSnapshot, PowerSetOutcome};
use crate::protocol::MIN_SAFE_GPU_LIMIT_W;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const GPU_CACHE_TTL: Duration = Duration::from_millis(1000);
const GPU_SAMPLE_EXPIRY: Duration = Duration::from_secs(5);
const GPU_WRITE_COOLDOWN: Duration = Duration::from_secs(5);
const GPU_FAIL_BACKOFF: Duration = Duration::from_secs(60);
const NVML_OPEN_RETRY_INTERVAL: Duration = Duration::from_secs(10);
const DEFAULT_NVML_READ_TIMEOUT: Duration = Duration::from_millis(400);
const DEFAULT_NVML_WRITE_TIMEOUT: Duration = Duration::from_millis(1000);
const WORKER_STACK_BYTES: usize = 256 * 1024;
/// Tight whole-watt rounding tolerance (`<= 1W` for mW->W rounding) for confirming GPU stock
/// restoration readbacks (`R5-02`).
const GPU_RESTORE_CONFIRM_TOL_W: u32 = 1;
/// Shared protective override / thermal-clamp confirmation tolerance (`<= 8W`) used identically
/// for BOTH synchronous `clamp_gpu_power_limit_w()` and delayed clamp reconciliation (`R10-02`).
pub const GPU_PROTECTIVE_CONFIRM_TOLERANCE_W: u32 = 8;

/// Unified protective GPU power-reduction confirmation predicate shared by synchronous and delayed
/// clamp reconciliation (`R10-02`): confirms `cur_w` is strictly lower than `pre_dispatch_w`,
/// respects `MIN_SAFE_GPU_LIMIT_W`, and converged within `GPU_PROTECTIVE_CONFIRM_TOLERANCE_W` of
/// the hardware-normalized `target_w`.
pub fn is_confirmed_gpu_reduction(pre_dispatch_w: u32, target_w: u32, cur_w: u32) -> bool {
    cur_w < pre_dispatch_w
        && cur_w >= MIN_SAFE_GPU_LIMIT_W
        && cur_w <= target_w.saturating_add(GPU_PROTECTIVE_CONFIRM_TOLERANCE_W)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuWriteKind {
    /// Non-stock user/thermal-guard override: enforces `MIN_SAFE_GPU_LIMIT_W` (declines GPUs whose
    /// `max_w < MIN_SAFE_GPU_LIMIT_W`) and requires live `management_limit_w` telemetry (`R5-03`, `R5-06`).
    ProtectiveOverride {
        enforce_cooldown: bool,
        require_fresh_readback: bool,
        lower_only: bool,
        /// Active Thermal Guard ceiling (`Some(cap_c)`) re-evaluated against the authoritative
        /// fresh pre-dispatch GPU temperature immediately before persisting/queueing NVML (`R17-01`).
        active_guard_cap_c: Option<u8>,
    },
    /// Factory stock restoration: preserves the exact verified factory `default_w` (never raises a
    /// `< 80W` factory default up to `MIN_SAFE_GPU_LIMIT_W`, never clamps down to a conflicting
    /// hardware ceiling), requires fresh live `management_limit_w` within `<= 1W`, deduplicates
    /// writes per tick, supports read-only reconciliation during bounded write backoff, and when
    /// `active_guard_cap_c` is `Some(cap_c)` (normal runtime while Thermal Guard is armed)
    /// re-evaluates GPU thermal demand on the authoritative fresh pre-dispatch temperature to
    /// suppress upward stock writes on cool-to-hot spikes (`R5-02`, `R5-03`, `R5-04`, `R6-03`,
    /// `R7-04`, `R18-01`).
    RestoreStock { active_guard_cap_c: Option<u8> },
}

/// Abstract GPU telemetry & power-limit backend (implemented by `NvmlClient` and test doubles).
pub trait GpuBackend: Send + 'static {
    fn snapshot(&self) -> NvmlSnapshot;
    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome;
}

impl GpuBackend for NvmlClient {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlClient::snapshot(self)
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        NvmlClient::set_power_limit_w(self, watts)
    }
}

pub type GpuBackendFactory = Arc<dyn Fn() -> Option<Box<dyn GpuBackend>> + Send + Sync>;

pub fn default_nvml_factory() -> GpuBackendFactory {
    Arc::new(|| NvmlClient::open().map(|c| Box::new(c) as Box<dyn GpuBackend>))
}

/// Pre-dispatch ownership metadata passed into non-stock GPU setters so `Hardware` atomically
/// persists `PendingGpuDispatch` using the AUTHORITATIVE FRESH live `cur_w` and hardware-normalized
/// `target_w` immediately BEFORE queueing ANY modifying NVML write (`R14-01`, `R15-03`).
#[derive(Debug, Clone, Copy)]
pub struct GpuClampPersistCtx {
    pub prev_managed: bool,
    pub prev_pending_restore: bool,
    pub prev_obligation: bool,
    pub tier: u8,
    pub persist_pending_record: bool,
    pub op_kind: PendingGpuOpKind,
}

/// Typed outcome of a lower-only GPU thermal clamp attempt (`R9-02`, `R12-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuClampOutcome {
    /// A hardware write was dispatched and confirmed lowered within safe protective bounds
    /// (`actual_w < pre_write_w`, `actual_w >= MIN_SAFE_GPU_LIMIT_W`, within tolerance).
    Applied(u32),
    /// Live `management_limit_w` was genuinely unchanged (0 hardware writes or readback confirmed
    /// `actual_w == pre_write_w`); Thermal Guard MUST NOT claim new ownership of an external limit.
    Unchanged(u32),
    /// A hardware write ACTUALLY MODIFIED `management_limit_w` (`actual_w != pre_write_w`), but
    /// landed outside the safe protective band (e.g. `150W -> 79W < MIN_SAFE_GPU_LIMIT_W`);
    /// daemon MUST retain ownership and persisted stock-restoration obligation (`R12-01`).
    AppliedOutOfBand(u32),
}

/// Typed outcome of a manual/saved non-stock GPU power override (`R16-06`, `R17-01`, `R17-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuManualWriteOutcome {
    /// Hardware converged at `actual_w >= MIN_SAFE_GPU_LIMIT_W` (either via a confirmed write or
    /// a `<= 2W` short-circuit).
    Applied(u32),
    /// Active thermal demand (`lower_only = true`, or dynamically upgraded when the authoritative
    /// fresh pre-dispatch GPU temperature met `>= cap - 4°C`) suppressed the write with 0 NVML
    /// calls and 0 cooldown burn (`R16-06`, `R17-01`).
    SuppressedNotLower {
        target_w: u32,
        cur_w: u32,
        thermal_demand_triggered: bool,
    },
    /// Hardware WAS modified, but NVML post-write readback landed below mandatory
    /// `MIN_SAFE_GPU_LIMIT_W` (`< 80W`). Callers MUST NOT persist `< 80W` to config, MUST retain
    /// ownership + disk restoration obligation, MUST arm watchdog/fault state without issuing
    /// upward hot writes, and MUST surface an error (`R17-02`).
    AppliedOutOfBand(u32),
}

/// Typed outcome of guarded factory-stock GPU power restoration (`R18-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuStockRestoreOutcome {
    /// Fresh live `management_limit_w` confirmed restored to factory stock (`±1W`).
    Restored(u32),
    /// Authoritative fresh pre-dispatch temperature met active Thermal Guard demand
    /// (`>= cap - 4°C`) on an upward stock restoration: suppressed with 0 NVML calls and 0
    /// cooldown burn (`R18-01`).
    SuppressedThermalDemand,
}

#[derive(Debug, Clone, Copy)]
struct GpuWriteResult {
    actual_w: u32,
    wrote_hw: bool,
    pre_write_w: Option<u32>,
    suppressed_not_lower: Option<(u32, u32)>,
    thermal_demand_triggered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuWriteState {
    /// Not yet confirmed writable or permanently unsupported.
    Unknown,
    /// Confirmed writable via read-back verified write.
    Writable,
    /// Permanently unsupported by hardware/driver (`NVML_ERROR_NOT_SUPPORTED` or
    /// `enable_nvml == false`).
    PermanentUnsupported,
    /// Transient write failure (ignored write, contention, permission, or driver error); blocks
    /// immediate thrashing until `retry_after`, then automatically revalidates (`R4-03`).
    TransientBackoff { retry_after: Instant },
}

#[derive(Debug, Clone, Copy)]
pub struct NvmlWorkerConfig {
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub cache_ttl: Duration,
    pub sample_expiry: Duration,
    pub open_retry_interval: Duration,
    pub write_fail_backoff: Duration,
    pub write_cooldown: Duration,
}

impl Default for NvmlWorkerConfig {
    fn default() -> Self {
        Self {
            read_timeout: DEFAULT_NVML_READ_TIMEOUT,
            write_timeout: DEFAULT_NVML_WRITE_TIMEOUT,
            cache_ttl: GPU_CACHE_TTL,
            sample_expiry: GPU_SAMPLE_EXPIRY,
            open_retry_interval: NVML_OPEN_RETRY_INTERVAL,
            write_fail_backoff: GPU_FAIL_BACKOFF,
            write_cooldown: GPU_WRITE_COOLDOWN,
        }
    }
}

enum GpuRequest {
    Snapshot { id: u64 },
    SetPowerLimit { id: u64, watts: u32 },
}

enum GpuResponse {
    Snapshot {
        id: u64,
        at: Instant,
        snap: Option<NvmlSnapshot>,
    },
    SetPowerLimit {
        id: u64,
        outcome: Result<(PowerSetOutcome, Option<NvmlSnapshot>), String>,
    },
}

struct WorkerState {
    pending: Option<GpuRequest>,
    in_flight: bool,
    stopped: bool,
    stalled: bool,
    /// True once a hardware `SetPowerLimit` has been dispatched until either synchronously
    /// confirmed/rejected without hardware mutation OR reconciled via fresh readback (`R4-04`).
    uncertain_write: bool,
    last_snap: Option<(Instant, NvmlSnapshot)>,
    last_response: Option<GpuResponse>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Debug, Clone)]
pub(crate) struct GpuReadOutcome {
    pub snap: Option<NvmlSnapshot>,
    pub stalled: bool,
    pub stale: bool,
}

/// Dedicated single-thread NVML isolation worker.
///
/// Guarantees that a blocked/stalled NVIDIA driver call NEVER holds `ControlEngine`'s `Inner`
/// lock, NEVER spawns unbounded worker threads, and NEVER delays CPU Thermal Guard watchdogs,
/// fan safety, or CPU crash recovery.
pub(crate) struct NvmlWorker {
    factory: GpuBackendFactory,
    cfg: NvmlWorkerConfig,
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    next_id: AtomicU64,
    spawn_count: Arc<AtomicUsize>,
}

impl NvmlWorker {
    pub(crate) fn new(factory: GpuBackendFactory, cfg: NvmlWorkerConfig) -> Self {
        Self {
            factory,
            cfg,
            state: Arc::new((
                Mutex::new(WorkerState {
                    pending: None,
                    in_flight: false,
                    stopped: false,
                    stalled: false,
                    uncertain_write: false,
                    last_snap: None,
                    last_response: None,
                    handle: None,
                }),
                Condvar::new(),
            )),
            next_id: AtomicU64::new(1),
            spawn_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_count(&self) -> usize {
        self.spawn_count.load(Ordering::SeqCst)
    }

    pub(crate) fn invalidate_cache(&self) {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.last_snap = None;
    }

    pub(crate) fn is_stalled(&self) -> bool {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stalled || st.in_flight
    }

    pub(crate) fn has_uncertain_write(&self) -> bool {
        let (lock, _) = &*self.state;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.uncertain_write
    }

    pub(crate) fn set_uncertain_write(&self, val: bool) {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.uncertain_write = val;
    }

    fn ensure_spawned(&self, st: &mut WorkerState) -> bool {
        if st.handle.is_some() {
            return true;
        }
        let state_bg = Arc::clone(&self.state);
        let factory = Arc::clone(&self.factory);
        let retry_interval = self.cfg.open_retry_interval;
        match thread::Builder::new()
            .name("ac-nvml".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let mut backend: Option<Box<dyn GpuBackend>> = None;
                let mut last_open_attempt: Option<Instant> = None;

                let ensure_open =
                    |backend: &mut Option<Box<dyn GpuBackend>>,
                     last_attempt: &mut Option<Instant>| {
                        if backend.is_some() {
                            return;
                        }
                        let now = Instant::now();
                        if last_attempt.is_some_and(|t| now.duration_since(t) < retry_interval) {
                            return;
                        }
                        *last_attempt = Some(now);
                        *backend = (factory)();
                    };

                loop {
                    let req = {
                        let (lock, cv) = &*state_bg;
                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while g.pending.is_none() && !g.stopped {
                            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                        if g.stopped {
                            break;
                        }
                        let req = g.pending.take();
                        if req.is_some() {
                            g.in_flight = true;
                        }
                        req
                    };

                    let Some(req) = req else { continue };
                    let response = match req {
                        GpuRequest::Snapshot { id } => {
                            ensure_open(&mut backend, &mut last_open_attempt);
                            let snap = backend.as_ref().map(|b| b.snapshot());
                            GpuResponse::Snapshot {
                                id,
                                at: Instant::now(),
                                snap,
                            }
                        }
                        GpuRequest::SetPowerLimit { id, watts } => {
                            ensure_open(&mut backend, &mut last_open_attempt);
                            let outcome = if let Some(b) = backend.as_ref() {
                                let res = b.set_power_limit_w(watts);
                                let after = if res == PowerSetOutcome::Ok {
                                    Some(b.snapshot())
                                } else {
                                    None
                                };
                                Ok((res, after))
                            } else {
                                Err("NVIDIA NVML unavailable".into())
                            };
                            GpuResponse::SetPowerLimit { id, outcome }
                        }
                    };

                    let (lock, cv) = &*state_bg;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.in_flight = false;
                    g.stalled = false;
                    match &response {
                        GpuResponse::Snapshot {
                            at, snap: Some(s), ..
                        } => {
                            g.last_snap = Some((*at, s.clone()));
                        }
                        GpuResponse::SetPowerLimit {
                            outcome: Ok((PowerSetOutcome::Ok, Some(s))),
                            ..
                        } => {
                            g.last_snap = Some((Instant::now(), s.clone()));
                        }
                        _ => {}
                    }
                    g.last_response = Some(response);
                    cv.notify_all();
                }
            }) {
            Ok(h) => {
                self.spawn_count.fetch_add(1, Ordering::SeqCst);
                st.handle = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    pub(crate) fn read_snapshot(&self, force_fresh: bool) -> GpuReadOutcome {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();

        if !force_fresh
            && !st.stalled
            && let Some((ts, ref snap)) = st.last_snap
            && now.duration_since(ts) < self.cfg.cache_ttl
        {
            return GpuReadOutcome {
                snap: Some(snap.clone()),
                stalled: false,
                stale: false,
            };
        }

        // If a previous driver call is STILL wedged in-flight, return immediately (0ms wait)
        // with cached sample only until `sample_expiry`, then mark stale = true & snap = None.
        if st.in_flight || st.pending.is_some() {
            st.stalled = true;
            return self.cached_or_stale(&st, now);
        }

        if !self.ensure_spawned(&mut st) {
            return GpuReadOutcome {
                snap: None,
                stalled: false,
                stale: false,
            };
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        st.pending = Some(GpuRequest::Snapshot { id });
        cv.notify_all();

        let deadline = Instant::now() + self.cfg.read_timeout;
        loop {
            if let Some(GpuResponse::Snapshot {
                id: resp_id,
                ref snap,
                ..
            }) = st.last_response
                && resp_id == id
            {
                let out = snap.clone();
                st.last_response = None;
                return GpuReadOutcome {
                    snap: out,
                    stalled: false,
                    stale: false,
                };
            }
            let now = Instant::now();
            if now >= deadline {
                st.stalled = true;
                return self.cached_or_stale(&st, now);
            }
            let wait = deadline.saturating_duration_since(now);
            let (next_st, _) = cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    fn cached_or_stale(&self, st: &WorkerState, now: Instant) -> GpuReadOutcome {
        if let Some((ts, ref snap)) = st.last_snap
            && now.duration_since(ts) < self.cfg.sample_expiry
        {
            GpuReadOutcome {
                snap: Some(snap.clone()),
                stalled: true,
                stale: false,
            }
        } else {
            GpuReadOutcome {
                snap: None,
                stalled: true,
                stale: true,
            }
        }
    }

    pub(crate) fn set_power_limit(
        &self,
        watts: u32,
    ) -> Result<(PowerSetOutcome, Option<NvmlSnapshot>), String> {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

        if st.in_flight || st.pending.is_some() {
            st.stalled = true;
            return Err("NVIDIA NVML worker stalled/busy".into());
        }
        if !self.ensure_spawned(&mut st) {
            return Err("failed to start NVML isolation worker".into());
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // Mark uncertain completion BEFORE dispatching so a caller timeout followed by a late
        // worker/driver write can NEVER drop restoration obligations (`R4-04`).
        st.uncertain_write = true;
        st.pending = Some(GpuRequest::SetPowerLimit { id, watts });
        cv.notify_all();

        let deadline = Instant::now() + self.cfg.write_timeout;
        loop {
            let matched = matches!(
                st.last_response,
                Some(GpuResponse::SetPowerLimit { id: resp_id, .. }) if resp_id == id
            );
            if matched
                && let Some(GpuResponse::SetPowerLimit { outcome, .. }) = st.last_response.take()
            {
                // Keep `uncertain_write = true` if hardware returned Ok without live readback;
                // clear only on definitive rejection or synchronous readback handoff to caller.
                let readback_missing = matches!(
                    &outcome,
                    Ok((PowerSetOutcome::Ok, snap))
                        if snap.as_ref().and_then(|s| s.management_limit_w).is_none()
                );
                if !readback_missing {
                    st.uncertain_write = false;
                }
                return outcome;
            }
            let now = Instant::now();
            if now >= deadline {
                st.stalled = true;
                // Preserve `st.uncertain_write = true` across timeout!
                return Err("NVIDIA NVML power limit write timed out".into());
            }
            let wait = deadline.saturating_duration_since(now);
            let (next_st, _) = cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }
}

impl Drop for NvmlWorker {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        let handle = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            st.pending = None;
            cv.notify_all();

            // Wait briefly for an in-flight non-wedged call to finish so normal drops join cleanly;
            // if a driver call is permanently wedged, detach without blocking shutdown.
            let deadline = Instant::now() + Duration::from_millis(50);
            while st.in_flight {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next_st, _) = cv
                    .wait_timeout(st, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
            }
            if st.in_flight { None } else { st.handle.take() }
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Hardware {
    /// Returns `true` when the NVIDIA PCI device reports `runtime_status == "suspended"` (RTD3).
    pub fn is_gpu_pci_suspended(&self) -> bool {
        let Some(ref p) = self.gpu_pci_runtime_status_path else {
            return false;
        };
        read_trimmed(p).as_deref() == Some("suspended")
    }

    pub fn is_gpu_stalled(&self) -> bool {
        self.gpu_stalled
    }

    pub fn is_gpu_telemetry_stale(&self) -> bool {
        self.gpu_telemetry_stale
    }

    pub fn has_uncertain_gpu_write(&self) -> bool {
        self.nvml_worker.has_uncertain_write()
    }

    pub fn clear_uncertain_gpu_write(&self) {
        self.nvml_worker.set_uncertain_write(false);
    }

    /// Reconcile a delayed/uncertain GPU clamp that fresh read-only telemetry confirmed landed in
    /// hardware: clears uncertain-write state and exits transient write backoff (`R8-01`).
    pub fn confirm_reconciled_gpu_clamp(&mut self) {
        self.nvml_worker.set_uncertain_write(false);
        if matches!(self.gpu_write_state, GpuWriteState::TransientBackoff { .. }) {
            self.gpu_write_state = GpuWriteState::Writable;
        }
    }

    pub fn last_gpu_write_touched_hw(&self) -> bool {
        self.last_gpu_write_touched_hw
    }

    pub fn last_gpu_write_lower_only(&self) -> bool {
        self.last_gpu_write_lower_only
    }

    pub fn last_gpu_write_thermal_demand(&self) -> bool {
        self.last_gpu_write_thermal_demand
    }

    /// Exact hardware-normalized watt target dispatched to NVML on the most recent write attempt
    /// (e.g. `90W` when Thermal Guard requested `80W` under `90–175W` constraints) (`R9-01`).
    pub fn last_dispatched_gpu_target_w(&self) -> Option<u32> {
        self.last_dispatched_gpu_target_w
    }

    /// Fresh pre-write `management_limit_w` observed immediately before the most recent GPU write
    /// dispatch, used to distinguish confirmed reduction vs untouched hardware during delayed
    /// reconciliation (`R10-01`, `R10-02`).
    pub fn last_gpu_pre_write_w(&self) -> Option<u32> {
        self.last_gpu_pre_write_w
    }

    pub fn is_gpu_permanently_unsupported(&self) -> bool {
        self.gpu_write_state == GpuWriteState::PermanentUnsupported
    }

    pub fn gpu_restore_attempted_this_tick(&self) -> bool {
        self.gpu_restore_attempted_this_tick
    }

    #[cfg(test)]
    pub fn nvml_worker_spawn_count(&self) -> usize {
        self.nvml_worker.spawn_count()
    }

    pub fn read_gpu_live(&self) -> Option<NvmlSnapshot> {
        if !self.roots.enable_nvml || self.is_gpu_pci_suspended() {
            return None;
        }
        self.nvml_worker.read_snapshot(true).snap
    }

    /// Bounded cached NVML read via the dedicated `NvmlWorker`, invalidated immediately on GPU
    /// writes. Returns `None` without waking the dGPU if PCI runtime PM reports `suspended`,
    /// and lazily opens NVML once the dGPU wakes up (`F-3-1`).
    pub fn read_gpu(&mut self) -> Option<NvmlSnapshot> {
        if !self.roots.enable_nvml || self.is_gpu_pci_suspended() {
            self.gpu_stalled = false;
            self.gpu_telemetry_stale = false;
            return None;
        }
        let outcome = self.nvml_worker.read_snapshot(false);
        self.gpu_stalled = outcome.stalled;
        self.gpu_telemetry_stale = outcome.stale;
        outcome.snap
    }

    /// Bounded fresh (uncached) NVML read via the dedicated `NvmlWorker`, used to verify live
    /// GPU temperature before potentially upward manual writes and to reconcile delayed/uncertain
    /// clamps (`R8-01`). Respects RTD3 suspended zero-wake gating.
    pub fn read_gpu_fresh(&mut self) -> Option<NvmlSnapshot> {
        if !self.roots.enable_nvml || self.is_gpu_pci_suspended() {
            self.gpu_stalled = false;
            self.gpu_telemetry_stale = false;
            return None;
        }
        let outcome = self.nvml_worker.read_snapshot(true);
        self.gpu_stalled = outcome.stalled;
        self.gpu_telemetry_stale = outcome.stale;
        outcome.snap
    }

    /// Read-only capability probe: NEVER writes to NVML at startup (avoids pinning
    /// NVIDIA Dynamic Boost or waking a sleeping dGPU).
    ///
    /// - Separates permanent hardware unsupported (`PermanentUnsupported`) from bounded transient
    ///   write failures (`TransientBackoff`), automatically revalidating once backoff expires (`R4-03`).
    /// - Aligned with `gpu_limit_state`: returns `false` when live `management_limit_w` telemetry
    ///   is unavailable (`None`) or stalled (`R5-06`) without permanently latching unsupported.
    pub fn probe_gpu_writable(&mut self) -> bool {
        if !self.roots.enable_nvml {
            self.gpu_write_state = GpuWriteState::PermanentUnsupported;
            return false;
        }
        if self.is_gpu_pci_suspended() {
            return false;
        }
        let was_confirmed_writable = match self.gpu_write_state {
            GpuWriteState::Writable => true,
            GpuWriteState::PermanentUnsupported => return false,
            GpuWriteState::TransientBackoff { retry_after } => {
                if Instant::now() < retry_after {
                    return false;
                }
                // Backoff elapsed: reset to `Unknown` so live capability revalidates!
                self.gpu_write_state = GpuWriteState::Unknown;
                false
            }
            GpuWriteState::Unknown => false,
        };
        let outcome = self.nvml_worker.read_snapshot(false);
        self.gpu_stalled = outcome.stalled;
        self.gpu_telemetry_stale = outcome.stale;
        if outcome.stalled {
            return false;
        }
        let Some(snap) = outcome.snap else {
            // Do NOT latch `PermanentUnsupported` merely because NVML hasn't opened or stalled!
            return false;
        };
        if snap.management_limit_w.is_none() {
            // Live management power-limit reading unavailable (`"unavailable"`): decline writes
            // until live telemetry returns (`R5-06`), without poisoning `PermanentUnsupported`.
            return false;
        }
        // Always require verified NVML hardware constraints `(min_w, max_w)` AND
        // `hi >= MIN_SAFE_GPU_LIMIT_W` before permitting protective overrides (`R6-03`, `R7-04`),
        // matching `set_gpu_power_limit_w`'s safety-floor refusal without substituting synthetic
        // bounds or latching `PermanentUnsupported` when constraints are transiently missing.
        let Some((lo, hi)) = snap.min_w.zip(snap.max_w) else {
            return false;
        };
        if lo == 0 || hi < lo {
            return false;
        }
        if hi == lo {
            // Fixed constraint span (`min == max`): decline protective overrides without latching
            // `PermanentUnsupported` so dynamic constraint expansion can still recover (`R8-04`).
            return false;
        }
        if hi < MIN_SAFE_GPU_LIMIT_W {
            return false;
        }
        if was_confirmed_writable {
            return true;
        }
        true
    }

    pub fn gpu_limit_state(
        &self,
        gpu_snap: Option<&NvmlSnapshot>,
        gpu_limit_writable: bool,
        gpu_uncapped: bool,
    ) -> &'static str {
        if self.is_gpu_pci_suspended() {
            return "suspended";
        }
        if self.gpu_telemetry_stale || self.gpu_stalled {
            return "stale";
        }
        if !self.roots.enable_nvml
            || gpu_snap.is_none()
            || gpu_snap.is_some_and(|s| s.management_limit_w.is_none())
        {
            return "unavailable";
        }
        if self.gpu_write_state == GpuWriteState::PermanentUnsupported {
            return "locked";
        }
        if gpu_snap.is_some_and(|s| {
            !s.min_w
                .zip(s.max_w)
                .is_some_and(|(lo, hi)| lo > 0 && hi >= lo)
        }) {
            return "unavailable";
        }
        if matches!(
            self.gpu_write_state,
            GpuWriteState::TransientBackoff { retry_after } if Instant::now() < retry_after
        ) {
            return "unavailable";
        }
        if !gpu_limit_writable {
            return "locked";
        }
        if gpu_uncapped {
            "confirmed_max"
        } else {
            "confirmed_limited"
        }
    }

    /// Apply a non-stock protective/user GPU power limit override: enforces `MIN_SAFE_GPU_LIMIT_W`
    /// (declining GPUs with `max_w < MIN_SAFE_GPU_LIMIT_W`), requires live `management_limit_w`,
    /// and enforces cooldown + bounded transient backoff (`R4-03`, `R5-03`, `R5-06`).
    /// Set a non-stock user/override GPU power limit: enforces the protective `MIN_SAFE_GPU_LIMIT_W`
    /// floor, requires FRESH live `management_limit_w` (never stale 1s cache) (`R15-06`), persists
    /// `PendingGpuDispatch` with that fresh pre-write limit before queueing NVML (`R15-03`), and
    /// enforces cooldown + bounded transient backoff (`R4-03`, `R5-03`, `R5-06`).
    pub fn set_gpu_power_limit_w(&mut self, watts: u32) -> Result<u32, String> {
        let prev_obligation = self.load_gpu_restore_obligation();
        let persist_ctx = GpuClampPersistCtx {
            prev_managed: prev_obligation,
            prev_pending_restore: false,
            prev_obligation,
            tier: 0,
            persist_pending_record: true,
            op_kind: PendingGpuOpKind::ExactSet,
        };
        match self.set_gpu_power_limit_w_with_persist(watts, persist_ctx, false, None)? {
            GpuManualWriteOutcome::Applied(w) => Ok(w),
            GpuManualWriteOutcome::SuppressedNotLower { cur_w, .. } => Ok(cur_w),
            GpuManualWriteOutcome::AppliedOutOfBand(actual_w) => Err(format!(
                "GPU power limit write landed below mandatory safety floor ({actual_w}W < {MIN_SAFE_GPU_LIMIT_W}W)"
            )),
        }
    }

    /// Manual/explicit non-stock GPU power override with explicit pre-dispatch ownership snapshot,
    /// `lower_only` thermal-demand enforcement, and authoritative pre-dispatch guard-cap recheck
    /// (`R15-03`, `R15-06`, `R16-06`, `R17-01`, `R17-02`).
    pub fn set_gpu_power_limit_w_with_persist(
        &mut self,
        watts: u32,
        persist_ctx: GpuClampPersistCtx,
        lower_only: bool,
        active_guard_cap_c: Option<u8>,
    ) -> Result<GpuManualWriteOutcome, String> {
        let res = self.set_gpu_power_limit_w_inner(
            watts,
            GpuWriteKind::ProtectiveOverride {
                enforce_cooldown: true,
                require_fresh_readback: true,
                lower_only,
                active_guard_cap_c,
            },
            Some(persist_ctx),
        )?;
        if let Some((target_w, cur_w)) = res.suppressed_not_lower {
            return Ok(GpuManualWriteOutcome::SuppressedNotLower {
                target_w,
                cur_w,
                thermal_demand_triggered: res.thermal_demand_triggered,
            });
        }
        if res.wrote_hw {
            if res.pre_write_w == Some(res.actual_w) {
                let _ = self.set_pending_gpu_dispatch(None, Some(persist_ctx.prev_obligation));
            } else {
                let _ = self.set_pending_gpu_dispatch(None, Some(true));
            }
        }
        if res.actual_w < MIN_SAFE_GPU_LIMIT_W {
            return Ok(GpuManualWriteOutcome::AppliedOutOfBand(res.actual_w));
        }
        Ok(GpuManualWriteOutcome::Applied(res.actual_w))
    }

    /// Lower-only GPU thermal clamp: reads fresh live `management_limit_w` immediately before
    /// persisting `PendingGpuDispatch` (with that exact fresh `cur_w` and hardware-normalized
    /// `target_w`) and queueing the NVML write (`R14-01`), refuses any write where `cur_w <= target`,
    /// returns `GpuClampOutcome::Unchanged` ONLY when hardware was genuinely unmodified
    /// (`!wrote_hw || actual_w == pre_write_w`), and classifies out-of-band hardware changes
    /// (e.g. `150W -> 79W`) as `AppliedOutOfBand` (`R6-02`, `R7-01`, `R9-02`, `R12-01`).
    pub fn clamp_gpu_power_limit_w(
        &mut self,
        watts: u32,
        persist_ctx: Option<GpuClampPersistCtx>,
    ) -> Result<GpuClampOutcome, String> {
        let res = self.set_gpu_power_limit_w_inner(
            watts,
            GpuWriteKind::ProtectiveOverride {
                enforce_cooldown: true,
                require_fresh_readback: true,
                lower_only: true,
                active_guard_cap_c: None,
            },
            persist_ctx,
        )?;
        if let Some((target_w, cur_w)) = res.suppressed_not_lower {
            return Err(format!(
                "GPU live management power limit ({cur_w}W) is already at or below thermal clamp target ({target_w}W), skipping write"
            ));
        }
        let target_w = self.last_dispatched_gpu_target_w.unwrap_or(watts);
        if !res.wrote_hw || res.pre_write_w == Some(res.actual_w) {
            Ok(GpuClampOutcome::Unchanged(res.actual_w))
        } else if res
            .pre_write_w
            .is_some_and(|before| is_confirmed_gpu_reduction(before, target_w, res.actual_w))
        {
            Ok(GpuClampOutcome::Applied(res.actual_w))
        } else {
            Ok(GpuClampOutcome::AppliedOutOfBand(res.actual_w))
        }
    }

    /// Validate a requested non-stock GPU power override against fresh live `management_limit_w`,
    /// verified NVML constraints, and `MIN_SAFE_GPU_LIMIT_W`, returning `(clamped_target, current)`.
    /// Used to suppress upward `SetPowerField("gpu_limit_w", ...)` writes while GPU thermal demand
    /// is active (`R7-01`).
    pub fn validate_gpu_override_target(&mut self, watts: u32) -> Result<(u32, u32), String> {
        if self.gpu_write_state == GpuWriteState::PermanentUnsupported {
            return Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into());
        }
        if !self.roots.enable_nvml {
            self.gpu_write_state = GpuWriteState::PermanentUnsupported;
            return Err("NVIDIA NVML disabled".into());
        }
        if self.is_gpu_pci_suspended() {
            return Err("GPU is suspended (RTD3)".into());
        }
        let outcome = self.nvml_worker.read_snapshot(true);
        self.gpu_stalled = outcome.stalled;
        self.gpu_telemetry_stale = outcome.stale;
        if outcome.stalled {
            return Err("NVIDIA NVML worker stalled".into());
        }
        let Some(snap) = outcome.snap else {
            return Err("NVIDIA NVML unavailable".into());
        };
        let Some((hw_min, hi)) = snap
            .min_w
            .zip(snap.max_w)
            .filter(|&(lo, hi)| lo > 0 && hi >= lo)
        else {
            return Err(
                "GPU power limit constraints unavailable from NVML, declining GPU power override"
                    .into(),
            );
        };
        if hi == hw_min {
            return Err("GPU power limit is fixed by hardware (min == max)".into());
        }
        if hi < MIN_SAFE_GPU_LIMIT_W {
            return Err(format!(
                "GPU max power limit ({hi}W) is below mandatory safety floor ({MIN_SAFE_GPU_LIMIT_W}W), declining GPU power override"
            ));
        }
        let Some(cur) = snap.management_limit_w else {
            return Err(
                "GPU live management power limit unavailable, declining GPU power override".into(),
            );
        };
        let lo = hw_min.max(MIN_SAFE_GPU_LIMIT_W);
        Ok((watts.clamp(lo, hi), cur))
    }

    /// Reapply a verified non-stock user GPU override after Thermal Guard release: bypasses 5s
    /// cooldown and requires fresh `management_limit_w` readback while still enforcing the
    /// protective `MIN_SAFE_GPU_LIMIT_W` safety floor (`R5-03`).
    pub fn reapply_gpu_override_limit_w(&mut self, watts: u32) -> Result<u32, String> {
        let prev_obligation = self.load_gpu_restore_obligation();
        let persist_ctx = GpuClampPersistCtx {
            prev_managed: prev_obligation,
            prev_pending_restore: false,
            prev_obligation,
            tier: 0,
            persist_pending_record: true,
            op_kind: PendingGpuOpKind::ExactSet,
        };
        match self.reapply_gpu_override_limit_w_with_persist(watts, persist_ctx, None)? {
            GpuManualWriteOutcome::Applied(w) => Ok(w),
            GpuManualWriteOutcome::SuppressedNotLower { cur_w, .. } => Ok(cur_w),
            GpuManualWriteOutcome::AppliedOutOfBand(actual_w) => Err(format!(
                "GPU power limit write landed below mandatory safety floor ({actual_w}W < {MIN_SAFE_GPU_LIMIT_W}W)"
            )),
        }
    }

    /// Reapply a verified non-stock user GPU override with explicit pre-dispatch ownership
    /// snapshot and authoritative pre-dispatch guard-cap recheck (`R5-03`, `R15-03`, `R17-01`, `R17-02`).
    pub fn reapply_gpu_override_limit_w_with_persist(
        &mut self,
        watts: u32,
        persist_ctx: GpuClampPersistCtx,
        active_guard_cap_c: Option<u8>,
    ) -> Result<GpuManualWriteOutcome, String> {
        let res = self.set_gpu_power_limit_w_inner(
            watts,
            GpuWriteKind::ProtectiveOverride {
                enforce_cooldown: false,
                require_fresh_readback: true,
                lower_only: false,
                active_guard_cap_c,
            },
            Some(persist_ctx),
        )?;
        if let Some((target_w, cur_w)) = res.suppressed_not_lower {
            return Ok(GpuManualWriteOutcome::SuppressedNotLower {
                target_w,
                cur_w,
                thermal_demand_triggered: res.thermal_demand_triggered,
            });
        }
        if res.wrote_hw {
            if res.pre_write_w == Some(res.actual_w) {
                let _ = self.set_pending_gpu_dispatch(None, Some(persist_ctx.prev_obligation));
            } else {
                let _ = self.set_pending_gpu_dispatch(None, Some(true));
            }
        }
        if res.actual_w < MIN_SAFE_GPU_LIMIT_W {
            return Ok(GpuManualWriteOutcome::AppliedOutOfBand(res.actual_w));
        }
        Ok(GpuManualWriteOutcome::Applied(res.actual_w))
    }

    /// Restore the GPU's verified factory stock power limit (`Restore Stock`, guard release, or
    /// `--restore-defaults`):
    /// - Preserves the exact verified factory default (never raises a `< 80W` factory default up
    ///   to `MIN_SAFE_GPU_LIMIT_W`, and never silently lowers/raises the confirmation target to
    ///   conflicting hardware constraints) (`R5-03`, `R6-03`, `R7-04`).
    /// - Requires fresh live `management_limit_w` (never `enforced_limit_w` or cached default)
    ///   matching `watts` within `<= 1W` (`R5-02`).
    /// - Performs read-only fresh reconciliation even during bounded write backoff so recovery
    ///   clears immediately with 0 extra writes once live `management_limit_w` reports stock, and
    ///   suppresses duplicate restoration writes within the same tick (`R5-04`).
    pub fn restore_gpu_power_limit_w(&mut self, watts: u32) -> Result<u32, String> {
        match self.restore_gpu_power_limit_w_guarded(watts, None)? {
            GpuStockRestoreOutcome::Restored(w) => Ok(w),
            GpuStockRestoreOutcome::SuppressedThermalDemand => {
                unreachable!("unguarded restore_gpu_power_limit_w never suppresses")
            }
        }
    }

    /// Guarded factory-stock GPU power restoration (`R18-01`): when `active_guard_cap_c` is
    /// `Some(cap_c)` (normal operation while Thermal Guard is armed and NOT releasing on
    /// watchdog/shutdown), re-evaluates GPU temperature on the final authoritative fresh NVML
    /// snapshot and suppresses any upward stock write (`watts > cur_w` or `cur_w` unknown) if
    /// `temp_c >= cap_c - 4°C`, with 0 NVML writes and 0 cooldown burn!
    pub fn restore_gpu_power_limit_w_guarded(
        &mut self,
        watts: u32,
        active_guard_cap_c: Option<u8>,
    ) -> Result<GpuStockRestoreOutcome, String> {
        let res = self.set_gpu_power_limit_w_inner(
            watts,
            GpuWriteKind::RestoreStock { active_guard_cap_c },
            None,
        )?;
        if res.suppressed_not_lower.is_some() {
            Ok(GpuStockRestoreOutcome::SuppressedThermalDemand)
        } else {
            Ok(GpuStockRestoreOutcome::Restored(res.actual_w))
        }
    }

    fn set_gpu_power_limit_w_inner(
        &mut self,
        watts: u32,
        kind: GpuWriteKind,
        persist_ctx: Option<GpuClampPersistCtx>,
    ) -> Result<GpuWriteResult, String> {
        let is_stock_restore = matches!(kind, GpuWriteKind::RestoreStock { .. });
        let enforce_cooldown = matches!(
            kind,
            GpuWriteKind::ProtectiveOverride {
                enforce_cooldown: true,
                ..
            }
        );
        let lower_only = matches!(
            kind,
            GpuWriteKind::ProtectiveOverride {
                lower_only: true,
                ..
            }
        );
        let active_guard_cap_c = match kind {
            GpuWriteKind::RestoreStock { active_guard_cap_c } => active_guard_cap_c,
            GpuWriteKind::ProtectiveOverride {
                active_guard_cap_c, ..
            } => active_guard_cap_c,
        };
        let require_fresh_readback = match kind {
            GpuWriteKind::RestoreStock { .. } => true,
            GpuWriteKind::ProtectiveOverride {
                require_fresh_readback,
                ..
            } => require_fresh_readback,
        };
        let confirm_tol = if is_stock_restore {
            GPU_RESTORE_CONFIRM_TOL_W
        } else {
            GPU_PROTECTIVE_CONFIRM_TOLERANCE_W
        };

        self.last_gpu_write_touched_hw = false;
        self.last_gpu_write_lower_only = lower_only;
        self.last_gpu_write_thermal_demand = false;
        self.last_dispatched_gpu_target_w = None;
        self.last_gpu_pre_write_w = None;
        if !self.roots.enable_nvml {
            self.gpu_write_state = GpuWriteState::PermanentUnsupported;
            return Err("NVIDIA NVML disabled".into());
        }
        if !is_stock_restore && self.gpu_write_state == GpuWriteState::PermanentUnsupported {
            return Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into());
        }
        if self.is_gpu_pci_suspended() {
            return Err("GPU is suspended (RTD3)".into());
        }
        let now = Instant::now();
        let in_backoff = match self.gpu_write_state {
            GpuWriteState::TransientBackoff { retry_after } => {
                if now < retry_after {
                    true
                } else {
                    // Bounded backoff elapsed: allow revalidation without daemon restart (`R4-03`).
                    self.gpu_write_state = GpuWriteState::Unknown;
                    false
                }
            }
            _ => false,
        };
        // Allow stock restoration AND saved-override restoration (`require_fresh_readback &&
        // !enforce_cooldown && !lower_only`) to perform read-only fresh convergence checks during
        // `TransientBackoff` (line below still blocks any extra NVML writes while `in_backoff` is
        // true) (`R5-04`, `R14-03`, `R15-06`).
        let allow_backoff_readonly_probe =
            is_stock_restore || (require_fresh_readback && !enforce_cooldown && !lower_only);
        if !allow_backoff_readonly_probe && in_backoff {
            return Err("GPU power limit write in failure backoff".into());
        }
        if enforce_cooldown
            && self
                .last_gpu_write_at
                .is_some_and(|t| now.duration_since(t) < self.gpu_write_cooldown)
        {
            return Err("GPU power limit write rate-limited".into());
        }

        let outcome = self.nvml_worker.read_snapshot(require_fresh_readback);
        self.gpu_stalled = outcome.stalled;
        self.gpu_telemetry_stale = outcome.stale;
        if outcome.stalled {
            return Err("NVIDIA NVML worker stalled".into());
        }
        let Some(snap) = outcome.snap else {
            return Err("NVIDIA NVML unavailable".into());
        };
        let pre_write_w = snap.management_limit_w;
        self.last_gpu_pre_write_w = pre_write_w;
        let verified_bounds = match (snap.min_w, snap.max_w) {
            (Some(lo), Some(hi)) if lo > 0 && hi >= lo => Some((lo, hi)),
            _ => None,
        };

        let mut effective_lower_only = lower_only;
        let mut thermal_demand_triggered = false;
        let target = if is_stock_restore {
            // 1. Verify fresh live `management_limit_w` against exact factory `watts ± 1W` FIRST
            //    (`R5-02`, `R8-04`): if hardware already confirms stock, clear recovery state!
            if let Some(cur) = snap.management_limit_w
                && cur.abs_diff(watts) <= GPU_RESTORE_CONFIRM_TOL_W
            {
                self.nvml_worker.set_uncertain_write(false);
                if in_backoff {
                    self.gpu_write_state = GpuWriteState::Writable;
                }
                let _ = self.set_pending_gpu_dispatch(None, Some(false));
                return Ok(GpuWriteResult {
                    actual_w: cur,
                    wrote_hw: false,
                    pre_write_w,
                    suppressed_not_lower: None,
                    thermal_demand_triggered: false,
                });
            }
            // 1b. Re-evaluate GPU thermal demand on the AUTHORITATIVE fresh pre-dispatch
            //     temperature when Thermal Guard is armed (`R18-01`): suppress any upward stock
            //     restoration (`watts > cur` or unknown `cur`) if GPU spiked `>= cap - 4°C`
            //     between the initial probe and now — 0 NVML writes and 0 cooldown burn!
            if let Some(cap_u8) = active_guard_cap_c
                && let Some(gpu_temp) = snap.temp_c
                && gpu_temp >= (cap_u8 as f32) - 4.0
                && snap.management_limit_w.is_none_or(|cur| watts > cur)
            {
                self.last_gpu_write_thermal_demand = true;
                return Ok(GpuWriteResult {
                    actual_w: snap.management_limit_w.unwrap_or(watts),
                    wrote_hw: false,
                    pre_write_w,
                    suppressed_not_lower: Some((watts, snap.management_limit_w.unwrap_or(0))),
                    thermal_demand_triggered: true,
                });
            }
            // 2. Check stock-vs-constraint conflict BEFORE `lo == hi` (`R7-04`, `R8-04`):
            //    NEVER silently clamp `200W -> 175W` and NEVER latch `PermanentUnsupported`, so
            //    neither the daemon nor `--restore-defaults` can falsely report success when
            //    `management_limit_w` has not been verified at `watts ± 1W`!
            if let Some((lo, hi)) = verified_bounds {
                if watts < lo || watts > hi {
                    return Err(format!(
                        "GPU power limit constraints ({lo}..={hi}W) conflict with verified factory default ({watts}W), stock restoration pending"
                    ));
                }
                if hi == lo {
                    let cur_desc = snap
                        .management_limit_w
                        .map_or_else(|| "unavailable".to_string(), |w| format!("{w}W"));
                    return Err(format!(
                        "GPU power limit is fixed by hardware ({lo}..={hi}W) while live management_limit_w is {cur_desc} (expected {watts}W), stock restoration pending"
                    ));
                }
            }
            if self.gpu_write_state == GpuWriteState::PermanentUnsupported {
                let cur_desc = snap
                    .management_limit_w
                    .map_or_else(|| "unavailable".to_string(), |w| format!("{w}W"));
                return Err(format!(
                    "GPU power limit is locked by laptop firmware while live management_limit_w is {cur_desc} (expected {watts}W), stock restoration pending"
                ));
            }
            watts
        } else {
            // Protective/user overrides REQUIRE verified NVML constraints `(min_w, max_w)`
            // (`R6-03`), adjustable span (`hi > hw_min`), live `management_limit_w` (`R5-06`),
            // AND `hi >= MIN_SAFE_GPU_LIMIT_W` (`R5-03`). Never invent synthetic bounds!
            let Some((hw_min, hi)) = verified_bounds else {
                return Err(
                    "GPU power limit constraints unavailable from NVML, declining GPU power override"
                        .into(),
                );
            };
            if hi == hw_min {
                return Err("GPU power limit is fixed by hardware (min == max)".into());
            }
            if hi < MIN_SAFE_GPU_LIMIT_W {
                return Err(format!(
                    "GPU max power limit ({hi}W) is below mandatory safety floor ({MIN_SAFE_GPU_LIMIT_W}W), declining GPU power override"
                ));
            }
            let Some(cur) = snap.management_limit_w else {
                return Err(
                    "GPU live management power limit unavailable, declining GPU power override"
                        .into(),
                );
            };
            let lo = hw_min.max(MIN_SAFE_GPU_LIMIT_W);
            let clamped = watts.clamp(lo, hi);
            // Re-evaluate GPU thermal demand against the AUTHORITATIVE fresh pre-dispatch
            // temperature immediately before persisting/queueing NVML (`R17-01`): if GPU crossed
            // `>= cap - 4°C` between the initial cool check and now, dynamically upgrade to
            // `lower_only = true` and suppress any non-lowering or `>= guard_target` write with 0
            // NVML calls and 0 cooldown burn!
            let mut hot_guard_target: Option<u32> = None;
            if let Some(cap_u8) = active_guard_cap_c
                && let Some(gpu_temp) = snap.temp_c
            {
                let cap = cap_u8 as f32;
                if gpu_temp >= cap - 4.0 {
                    effective_lower_only = true;
                    thermal_demand_triggered = true;
                    hot_guard_target = Some(if gpu_temp >= cap {
                        MIN_SAFE_GPU_LIMIT_W
                    } else {
                        95
                    });
                }
            }
            self.last_gpu_write_lower_only = effective_lower_only;
            self.last_gpu_write_thermal_demand = thermal_demand_triggered;
            if effective_lower_only
                && (cur <= clamped || hot_guard_target.is_some_and(|gt| clamped >= gt))
            {
                return Ok(GpuWriteResult {
                    actual_w: cur,
                    wrote_hw: false,
                    pre_write_w,
                    suppressed_not_lower: Some((clamped, cur)),
                    thermal_demand_triggered,
                });
            }
            clamped
        };

        // Only short-circuit when live `management_limit_w` (NEVER `enforced_limit_w` or
        // `default_w`) matches `target` within tight rounding tolerance (`R5-02`) AND for EVERY
        // non-stock write strictly satisfies `cur >= MIN_SAFE_GPU_LIMIT_W` (`R14-03`) — a live 79W
        // reading MUST NEVER converge as "already at 80W"!
        // This also serves as read-only reconciliation during `TransientBackoff` (`R5-04`)!
        let short_circuit_tol = if is_stock_restore {
            GPU_RESTORE_CONFIRM_TOL_W
        } else {
            2
        };
        if let Some(cur) = snap.management_limit_w
            && (is_stock_restore || cur >= MIN_SAFE_GPU_LIMIT_W)
            && cur.abs_diff(target) <= short_circuit_tol
        {
            if require_fresh_readback {
                self.nvml_worker.set_uncertain_write(false);
                if in_backoff {
                    self.gpu_write_state = GpuWriteState::Writable;
                }
            }
            if is_stock_restore {
                let _ = self.set_pending_gpu_dispatch(None, Some(false));
            }
            return Ok(GpuWriteResult {
                actual_w: cur,
                wrote_hw: false,
                pre_write_w,
                suppressed_not_lower: None,
                thermal_demand_triggered,
            });
        }

        // Strict serialization (`R16-02`): NEVER dispatch a new non-stock GPU power write while an
        // earlier unresolved `PendingGpuDispatch` remains persisted on disk!
        if !is_stock_restore && self.load_pending_gpu_dispatch().is_some() {
            return Err(
                "GPU power write deferred until prior pending GPU operation reconciles".into(),
            );
        }

        // Still inside bounded write backoff after read-only reconciliation did not confirm stock:
        // do NOT dispatch another write (`R5-04`).
        if in_backoff {
            return Err("GPU power limit write in failure backoff".into());
        }
        // Deduplicate stock restoration writes to at most 1 per tick (`R5-04`).
        if is_stock_restore && self.gpu_restore_attempted_this_tick {
            return Err("GPU stock restoration already attempted this tick".into());
        }
        if self.dry_run {
            return Ok(GpuWriteResult {
                actual_w: target,
                wrote_hw: true,
                pre_write_w,
                suppressed_not_lower: None,
                thermal_demand_triggered,
            });
        }

        if is_stock_restore {
            self.gpu_restore_attempted_this_tick = true;
        } else if let Some(ctx) = persist_ctx
            && ctx.persist_pending_record
        {
            // Persist `PendingGpuDispatch` using the AUTHORITATIVE FRESH live `pre_write_w` and
            // hardware-normalized `target` immediately BEFORE queueing NVML (`R14-01`, `R17-01`)!
            let fresh_pre_w = pre_write_w.ok_or_else(|| {
                "GPU live management power limit unavailable before persisting pending dispatch"
                    .to_string()
            })?;
            let disk_op_kind = if effective_lower_only {
                PendingGpuOpKind::LowerOnly
            } else {
                ctx.op_kind
            };
            let disk_dispatch = PendingGpuDispatch {
                pre_dispatch_w: fresh_pre_w,
                prev_managed: ctx.prev_managed,
                prev_pending_restore: ctx.prev_pending_restore,
                prev_obligation: ctx.prev_obligation,
                target_w: target,
                tier: ctx.tier,
                op_kind: disk_op_kind,
            };
            self.set_pending_gpu_dispatch(Some(disk_dispatch), Some(true))
                .map_err(|e| format!("failed to persist pending GPU dispatch before write: {e}"))?;
        } else {
            // Persist boot-scoped GPU restoration obligation BEFORE dispatching any potentially
            // modifying non-stock GPU power write so `ExecStopPost --restore-defaults` recovers
            // the GPU after crash/SIGKILL without ever raising untouched external limits (`R10-01`).
            self.set_gpu_restore_obligation(true).map_err(|e| {
                format!("failed to persist GPU restoration obligation before write: {e}")
            })?;
        }
        self.last_gpu_write_at = Some(now);
        self.last_gpu_write_touched_hw = true;
        self.last_dispatched_gpu_target_w = Some(target);
        self.nvml_worker.invalidate_cache();
        let res = match self.nvml_worker.set_power_limit(target) {
            Ok(r) => r,
            Err(e) => {
                self.gpu_stalled = self.nvml_worker.is_stalled();
                // Timed-out / uncertain GPU writes MUST enter bounded `TransientBackoff` so
                // subsequent ticks do not hammer repeated blocking writes while read-only
                // reconciliation (`read_snapshot(true)`) remains active (`R6-04`).
                if self.nvml_worker.has_uncertain_write() || self.gpu_stalled {
                    self.gpu_write_state = GpuWriteState::TransientBackoff {
                        retry_after: Instant::now() + self.gpu_write_fail_backoff,
                    };
                }
                return Err(e);
            }
        };
        match res {
            (PowerSetOutcome::Ok, after_snap) => {
                self.gpu_stalled = false;
                self.gpu_telemetry_stale = false;
                let Some(actual) = after_snap.and_then(|s| s.management_limit_w) else {
                    // Hardware returned Ok but live `management_limit_w` readback failed -> keep
                    // uncertain obligation AND enter bounded write backoff (`R4-02`, `R5-04`).
                    self.nvml_worker.set_uncertain_write(true);
                    self.gpu_write_state = GpuWriteState::TransientBackoff {
                        retry_after: now + self.gpu_write_fail_backoff,
                    };
                    return Err(
                        "GPU power limit live management readback unavailable, cannot confirm write (transient backoff)"
                            .into(),
                    );
                };
                // When a lower-only thermal clamp actually modified hardware BELOW `MIN_SAFE_GPU_LIMIT_W`
                // (e.g. `150W -> 79W` even against a `95W` tier-1 request), surface the actual out-of-band
                // readback immediately so `clamp_gpu_power_limit_w` classifies it as `AppliedOutOfBand`
                // and arms watchdog + fault tracking on tick 0 (`R12-01`, `R13-03`)!
                let lower_only_below_floor_drop = !is_stock_restore
                    && effective_lower_only
                    && pre_write_w.is_some_and(|pw| actual < pw)
                    && actual < MIN_SAFE_GPU_LIMIT_W;
                // Every non-stock confirmation (other than reporting an immediate lower-only
                // below-floor drop as `AppliedOutOfBand`) MUST satisfy `actual >= MIN_SAFE_GPU_LIMIT_W`
                // (`R14-03`) — never accept a 79W readback as converged for an 80W override!
                let below_floor_rejected = !is_stock_restore
                    && !lower_only_below_floor_drop
                    && actual < MIN_SAFE_GPU_LIMIT_W;
                if below_floor_rejected
                    || (actual.abs_diff(target) > confirm_tol && !lower_only_below_floor_drop)
                {
                    // Unconverged/ignored write -> keep uncertain/restore obligation if hardware
                    // changed, or clear `last_gpu_write_touched_hw` when fresh readback confirms
                    // hardware remained completely untouched at `pre_write_w`; enter bounded
                    // transient backoff instead of permanent lockout (`R4-03`, `R5-02`, `R12-01`).
                    self.gpu_write_state = GpuWriteState::TransientBackoff {
                        retry_after: now + self.gpu_write_fail_backoff,
                    };
                    if pre_write_w == Some(actual) {
                        self.last_gpu_write_touched_hw = false;
                        self.nvml_worker.set_uncertain_write(false);
                    }
                    return Err(if below_floor_rejected {
                        format!(
                            "GPU power limit write ({target}W) remained below safety floor ({actual}W < {MIN_SAFE_GPU_LIMIT_W}W, transient backoff)"
                        )
                    } else {
                        format!(
                            "GPU power limit write ({target}W) did not converge (management_limit_w remained {actual}W, transient backoff)"
                        )
                    });
                }
                self.gpu_write_state = GpuWriteState::Writable;
                self.nvml_worker.set_uncertain_write(false);
                if is_stock_restore {
                    let _ = self.set_pending_gpu_dispatch(None, Some(false));
                }
                Ok(GpuWriteResult {
                    actual_w: actual,
                    wrote_hw: true,
                    pre_write_w,
                    suppressed_not_lower: None,
                    thermal_demand_triggered,
                })
            }
            (PowerSetOutcome::NotSupported, _) => {
                self.gpu_write_state = GpuWriteState::PermanentUnsupported;
                self.last_gpu_write_touched_hw = false;
                Err("GPU power limit is locked by laptop firmware / Dynamic Boost".into())
            }
            (PowerSetOutcome::NoPermission, _) => {
                self.gpu_write_state = GpuWriteState::TransientBackoff {
                    retry_after: now + self.gpu_write_fail_backoff,
                };
                self.last_gpu_write_touched_hw = false;
                Err("insufficient permission to set GPU power limit (requires root daemon)".into())
            }
            (PowerSetOutcome::Failed(code), _) => {
                self.gpu_write_state = GpuWriteState::TransientBackoff {
                    retry_after: now + self.gpu_write_fail_backoff,
                };
                self.last_gpu_write_touched_hw = false;
                Err(format!("NVML set power limit failed (code {code})"))
            }
        }
    }
}
