//! Crash-safe boot-default capture, verified atomic persistence, and CPU-first recovery.
//!
//! Security & recovery invariants (`AC-SEC-2`):
//! - Boot defaults are written via `O_CREAT | O_EXCL | O_NOFOLLOW` mode `0o600` temp file,
//!   `fsync(2)`, atomic `rename(2)`, and verified by re-reading before allowing overrides.
//! - Corrupt or unreadable same-boot `boot-defaults.json` is NEVER overwritten with potentially
//!   clamped live values; it is preserved intact and forces restricted recovery state.
//! - Restoration attempts EVERY independent subsystem (CPU RAPL/P-State/turbo/governor/EPP/TCC,
//!   platform profile, fans, speed defaults, and finally GPU if awake) and aggregates all errors.

use super::gpu::{
    GpuBackendFactory, GpuWriteState, NvmlWorker, NvmlWorkerConfig, default_nvml_factory,
};
use super::sysfs::{read_file_no_follow, write_private_atomic};
use super::{Hardware, SysfsRoots};
use crate::protocol::MIN_SAFE_MAX_PERF_PCT;
use crate::sys_opt::{SpeedDefaults, capture_speed_defaults, read_boot_id, reset_speed_defaults};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HardwareDefaults {
    pub profile: Option<String>,
    pub cpu_pl1_w: Option<u32>,
    pub cpu_pl2_w: Option<u32>,
    pub cpu_mmio_pl1_w: Option<u32>,
    pub cpu_mmio_pl2_w: Option<u32>,
    pub cpu_governor: Option<String>,
    pub cpu_epp: Option<String>,
    pub turbo_enabled: Option<bool>,
    pub hwp_dynamic_boost: Option<bool>,
    pub max_perf_pct: Option<u8>,
    pub min_perf_pct: Option<u8>,
    pub cpu_pl1_window_us: Option<u64>,
    #[serde(default)]
    pub cpu_pl1_window_msr_us: Option<u64>,
    #[serde(default)]
    pub cpu_pl1_window_mmio_us: Option<u64>,
    #[serde(default)]
    pub rapl_msr_enabled: Option<bool>,
    #[serde(default)]
    pub rapl_mmio_enabled: Option<bool>,
    pub tcc_offset_c: Option<u8>,
    pub gpu_default_w: Option<u32>,
}

/// Direction / semantics of an unresolved non-stock GPU write persisted in `PendingGpuDispatch`
/// so startup, shutdown, ticks, and standalone `ExecStopPost` distinguish untouched external GPU
/// limits from confirmed daemon modifications for BOTH thermal clamps and manual overrides (`R15-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingGpuOpKind {
    /// Thermal Guard lower-only clamp: `cur_w >= pre_dispatch_w` confirms untouched;
    /// `cur_w < pre_dispatch_w` confirms modification.
    #[default]
    LowerOnly,
    /// Manual/explicit non-stock override: `cur_w == pre_dispatch_w` confirms untouched;
    /// `cur_w != pre_dispatch_w` confirms modification.
    ExactSet,
}

/// Boot-scoped record of an unresolved GPU power-limit dispatch persisted to `boot-defaults.json`
/// BEFORE touching NVML so graceful shutdown, daemon restart, and standalone `ExecStopPost`
/// `--restore-defaults` can distinguish an untouched external GPU limit (e.g. 85W) from a
/// confirmed daemon-induced modification (`R13-01`, `R15-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGpuDispatch {
    pub pre_dispatch_w: u32,
    pub prev_managed: bool,
    pub prev_pending_restore: bool,
    pub prev_obligation: bool,
    pub target_w: u32,
    pub tier: u8,
    #[serde(default)]
    pub op_kind: PendingGpuOpKind,
}

impl PendingGpuDispatch {
    /// True when fresh live `cur_w` confirms this dispatched operation did NOT modify hardware.
    pub fn is_confirmed_untouched(self, cur_w: u32) -> bool {
        match self.op_kind {
            PendingGpuOpKind::LowerOnly => cur_w >= self.pre_dispatch_w,
            PendingGpuOpKind::ExactSet => cur_w == self.pre_dispatch_w,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BootDefaultsBundle {
    boot_id: String,
    hardware: HardwareDefaults,
    speed: SpeedDefaults,
    /// Boot-scoped persistence flag recording whether `ai-controld` has dispatched a potentially
    /// modifying GPU power-limit write during this boot (`R10-01`). `ExecStopPost`
    /// `--restore-defaults` restores `gpu_default_w` ONLY when this flag is `true` (or when
    /// `--force-gpu` is explicitly passed), so untouched external GPU limits are never raised.
    #[serde(default)]
    gpu_restore_obligation: bool,
    /// Persisted unresolved GPU dispatch snapshot reconciled against fresh telemetry on ticks,
    /// startup, graceful shutdown, and standalone `--restore-defaults` (`R13-01`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_gpu_dispatch: Option<PendingGpuDispatch>,
}

impl Hardware {
    pub fn capture_defaults(&self) -> HardwareDefaults {
        let (msr1, msr2) = self.get_cpu_pl_msr();
        let (mmio1, mmio2) = self.get_cpu_pl_mmio();
        let win_msr = self.get_cpu_pl1_window_msr_us();
        let win_mmio = self.get_cpu_pl1_window_mmio_us();
        let gpu = self.read_gpu_live();
        HardwareDefaults {
            profile: self.get_profile_live(),
            cpu_pl1_w: msr1,
            cpu_pl2_w: msr2,
            cpu_mmio_pl1_w: mmio1,
            cpu_mmio_pl2_w: mmio2,
            cpu_governor: self.get_governor(),
            cpu_epp: self.get_epp(),
            turbo_enabled: self.get_turbo_enabled(),
            hwp_dynamic_boost: self.get_hwp_dynamic_boost(),
            max_perf_pct: self.get_max_perf_pct(),
            min_perf_pct: self.get_min_perf_pct(),
            cpu_pl1_window_us: win_msr.or(win_mmio),
            cpu_pl1_window_msr_us: win_msr,
            cpu_pl1_window_mmio_us: win_mmio,
            rapl_msr_enabled: self.get_rapl_msr_enabled(),
            rapl_mmio_enabled: self.get_rapl_mmio_enabled(),
            tcc_offset_c: self.get_tcc_offset_c(),
            gpu_default_w: gpu.and_then(|g| g.default_w),
        }
    }

    /// Persist boot-captured hardware + VM defaults keyed by Linux kernel `boot_id` so
    /// restarting `ai-controld` mid-boot (e.g., while Thermal Guard or Optimize Speed is active)
    /// NEVER captures clamped/tuned values as stock defaults.
    ///
    /// Fails closed on corrupt/unreadable existing files (preserving evidence without overwriting)
    /// and on create/write/fsync/rename/verification errors so hardware overrides are blocked
    /// unless a verified recovery baseline exists on disk.
    pub fn load_or_capture_boot_defaults(
        &self,
    ) -> Result<(HardwareDefaults, SpeedDefaults, bool, String), String> {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;

        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(format!(
                        "existing boot defaults at {} is not a regular file; preserving evidence",
                        path.display()
                    ));
                }
                let raw = read_file_no_follow(path).map_err(|e| {
                    format!(
                        "cannot read existing boot defaults at {}: {e}; preserving evidence",
                        path.display()
                    )
                })?;
                let bundle = serde_json::from_str::<BootDefaultsBundle>(&raw).map_err(|e| {
                    format!(
                        "corrupt boot defaults at {}: {e}; preserving evidence without overwriting",
                        path.display()
                    )
                })?;
                if bundle.boot_id == boot_id {
                    return Ok((bundle.hardware, bundle.speed, false, boot_id));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot stat boot defaults at {}: {e}",
                    path.display()
                ));
            }
        }

        let hardware = self.capture_defaults();
        let speed = capture_speed_defaults(&self.roots.proc_roots);
        let bundle = BootDefaultsBundle {
            boot_id: boot_id.clone(),
            hardware: hardware.clone(),
            speed: speed.clone(),
            gpu_restore_obligation: false,
            pending_gpu_dispatch: None,
        };
        let json = serde_json::to_string_pretty(&bundle)
            .map_err(|e| format!("serialize boot defaults failed: {e}"))?;

        write_private_atomic(path, json.as_bytes())?;

        // Re-read and verify persisted bundle and `boot_id` before allowing overrides.
        let verified_raw = read_file_no_follow(path).map_err(|e| {
            format!(
                "verify boot defaults readback at {} failed: {e}",
                path.display()
            )
        })?;
        let verified = serde_json::from_str::<BootDefaultsBundle>(&verified_raw).map_err(|e| {
            format!(
                "verify boot defaults parse at {} failed: {e}",
                path.display()
            )
        })?;
        if verified != bundle {
            return Err(format!(
                "verified boot defaults at {} did not match captured baseline",
                path.display()
            ));
        }

        Ok((hardware, speed, true, boot_id))
    }

    /// Backfill `gpu_default_w` in `/run/ai-control/boot-defaults.json` on the first wake of
    /// a dGPU that was RTD3-suspended at daemon startup (`R2-03`).
    ///
    /// Fails closed if `boot-defaults.json` is missing, corrupt, belongs to a different `boot_id`,
    /// or fails atomic write/readback verification. Returns the disk-verified `gpu_default_w`.
    pub fn update_boot_default_gpu_w(&self, default_w: u32) -> Result<u32, String> {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        let raw = read_file_no_follow(path)
            .map_err(|e| format!("read boot defaults {} failed: {e}", path.display()))?;
        let mut bundle = serde_json::from_str::<BootDefaultsBundle>(&raw)
            .map_err(|e| format!("parse boot defaults {} failed: {e}", path.display()))?;
        if bundle.boot_id != boot_id {
            return Err(format!(
                "boot defaults {} belong to a different boot_id; refusing GPU default backfill",
                path.display()
            ));
        }
        if let Some(existing) = bundle.hardware.gpu_default_w {
            return Ok(existing);
        }
        bundle.hardware.gpu_default_w = Some(default_w);
        let json = serde_json::to_string_pretty(&bundle)
            .map_err(|e| format!("serialize boot defaults failed: {e}"))?;
        write_private_atomic(path, json.as_bytes())?;
        let verified_raw = read_file_no_follow(path)
            .map_err(|e| format!("verify updated boot defaults failed: {e}"))?;
        let verified = serde_json::from_str::<BootDefaultsBundle>(&verified_raw)
            .map_err(|e| format!("verify updated boot defaults parse failed: {e}"))?;
        if verified.boot_id != boot_id || verified.hardware.gpu_default_w != Some(default_w) {
            return Err("verified boot defaults gpu_default_w mismatch".into());
        }
        Ok(default_w)
    }

    /// Backfill any missing (`None`) per-domain RAPL baseline fields in `boot-defaults.json`
    /// atomically (`0o600` fsync+rename+readback verified) BEFORE allowing a RAPL domain to be
    /// modified (`R15-02`).
    ///
    /// Never overwrites an already-persisted non-`None` baseline field; fails closed on missing,
    /// corrupt, cross-boot, or unwritable `boot-defaults.json`.
    pub fn backfill_boot_default_rapl(
        &self,
        patch: &HardwareDefaults,
    ) -> Result<HardwareDefaults, String> {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        let raw = read_file_no_follow(path)
            .map_err(|e| format!("read boot defaults {} failed: {e}", path.display()))?;
        let mut bundle = serde_json::from_str::<BootDefaultsBundle>(&raw)
            .map_err(|e| format!("parse boot defaults {} failed: {e}", path.display()))?;
        if bundle.boot_id != boot_id {
            return Err(format!(
                "boot defaults {} belong to a different boot_id; refusing RAPL baseline backfill",
                path.display()
            ));
        }

        let mut changed = false;
        macro_rules! fill_if_none {
            ($field:ident) => {
                if bundle.hardware.$field.is_none() && patch.$field.is_some() {
                    bundle.hardware.$field = patch.$field;
                    changed = true;
                }
            };
        }
        fill_if_none!(cpu_pl1_w);
        fill_if_none!(cpu_pl2_w);
        fill_if_none!(cpu_mmio_pl1_w);
        fill_if_none!(cpu_mmio_pl2_w);
        fill_if_none!(cpu_pl1_window_us);
        fill_if_none!(cpu_pl1_window_msr_us);
        fill_if_none!(cpu_pl1_window_mmio_us);
        fill_if_none!(rapl_msr_enabled);
        fill_if_none!(rapl_mmio_enabled);

        if !changed || self.dry_run {
            return Ok(bundle.hardware);
        }

        let json = serde_json::to_string_pretty(&bundle)
            .map_err(|e| format!("serialize boot defaults failed: {e}"))?;
        write_private_atomic(path, json.as_bytes())?;
        let verified_raw = read_file_no_follow(path)
            .map_err(|e| format!("verify updated RAPL boot defaults failed: {e}"))?;
        let verified = serde_json::from_str::<BootDefaultsBundle>(&verified_raw)
            .map_err(|e| format!("verify updated RAPL boot defaults parse failed: {e}"))?;
        if verified.boot_id != boot_id || verified.hardware != bundle.hardware {
            return Err("verified boot defaults RAPL baseline mismatch".into());
        }
        Ok(verified.hardware)
    }

    /// Persist the boot-scoped `gpu_restore_obligation` flag atomically (`O_CREAT|O_EXCL|O_NOFOLLOW`,
    /// mode `0o600`, fsync, rename, readback-verified) inside `boot-defaults.json` (`R10-01`).
    ///
    /// - Set to `true` BEFORE dispatching any potentially modifying GPU power write so
    ///   `ExecStopPost --restore-defaults` recovers the GPU even after `SIGKILL`.
    /// - Cleared to `false` ONLY after confirmed non-modification or verified stock restoration.
    pub fn set_gpu_restore_obligation(&self, obligated: bool) -> Result<(), String> {
        let clear_dispatch = if !obligated { Some(None) } else { None };
        self.update_gpu_recovery_metadata(Some(obligated), clear_dispatch)
    }

    /// Atomically persist or clear `pending_gpu_dispatch` (and optionally `gpu_restore_obligation`)
    /// inside `boot-defaults.json` with `0o600` fsync+rename+readback verification (`R13-01`).
    pub fn set_pending_gpu_dispatch(
        &self,
        dispatch: Option<PendingGpuDispatch>,
        obligated: Option<bool>,
    ) -> Result<(), String> {
        self.update_gpu_recovery_metadata(obligated, Some(dispatch))
    }

    fn update_gpu_recovery_metadata(
        &self,
        obligated: Option<bool>,
        dispatch: Option<Option<PendingGpuDispatch>>,
    ) -> Result<(), String> {
        if self.dry_run {
            return Ok(());
        }
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        let raw = read_file_no_follow(path)
            .map_err(|e| format!("read boot defaults {} failed: {e}", path.display()))?;
        let mut bundle = serde_json::from_str::<BootDefaultsBundle>(&raw)
            .map_err(|e| format!("parse boot defaults {} failed: {e}", path.display()))?;
        if bundle.boot_id != boot_id {
            return Err(format!(
                "boot defaults {} belong to a different boot_id; refusing GPU recovery metadata update",
                path.display()
            ));
        }
        let target_ob = obligated.unwrap_or(bundle.gpu_restore_obligation);
        let target_dispatch = dispatch.unwrap_or(bundle.pending_gpu_dispatch);
        if bundle.gpu_restore_obligation == target_ob
            && bundle.pending_gpu_dispatch == target_dispatch
        {
            return Ok(());
        }
        bundle.gpu_restore_obligation = target_ob;
        bundle.pending_gpu_dispatch = target_dispatch;
        let json = serde_json::to_string_pretty(&bundle)
            .map_err(|e| format!("serialize boot defaults failed: {e}"))?;
        write_private_atomic(path, json.as_bytes())?;
        let verified_raw = read_file_no_follow(path)
            .map_err(|e| format!("verify GPU recovery metadata failed: {e}"))?;
        let verified = serde_json::from_str::<BootDefaultsBundle>(&verified_raw)
            .map_err(|e| format!("verify GPU recovery metadata parse failed: {e}"))?;
        if verified.boot_id != boot_id
            || verified.gpu_restore_obligation != target_ob
            || verified.pending_gpu_dispatch != target_dispatch
        {
            return Err("verified boot defaults GPU recovery metadata mismatch".into());
        }
        Ok(())
    }

    /// Read the persisted boot-scoped `gpu_restore_obligation` flag for the current `boot_id`.
    pub fn load_gpu_restore_obligation(&self) -> bool {
        self.load_existing_boot_defaults_bundle_checked()
            .ok()
            .flatten()
            .is_some_and(|(_, _, obligated, _)| obligated)
    }

    /// Read any persisted unresolved `pending_gpu_dispatch` record for the current `boot_id` (`R13-01`).
    pub fn load_pending_gpu_dispatch(&self) -> Option<PendingGpuDispatch> {
        self.load_existing_boot_defaults_bundle_checked()
            .ok()
            .flatten()
            .and_then(|(_, _, _, dispatch)| dispatch)
    }

    /// Read existing boot-captured defaults for the current `boot_id` WITHOUT creating or
    /// overwriting the file (used in safe mode and `--restore-defaults` shutdown recovery).
    pub fn load_existing_boot_defaults(&self) -> Option<(HardwareDefaults, SpeedDefaults)> {
        self.load_existing_boot_defaults_checked().ok().flatten()
    }

    /// Strict variant distinguishing "absent or from prior boot" (`Ok(None)`) from
    /// "present but unreadable/corrupt/symlink" (`Err(...)`).
    pub fn load_existing_boot_defaults_checked(
        &self,
    ) -> Result<Option<(HardwareDefaults, SpeedDefaults)>, String> {
        Ok(self
            .load_existing_boot_defaults_bundle_checked()?
            .map(|(hw, spd, _, _)| (hw, spd)))
    }

    #[allow(clippy::type_complexity)]
    fn load_existing_boot_defaults_bundle_checked(
        &self,
    ) -> Result<
        Option<(
            HardwareDefaults,
            SpeedDefaults,
            bool,
            Option<PendingGpuDispatch>,
        )>,
        String,
    > {
        let boot_id = read_boot_id(&self.roots.proc_roots);
        let path = &self.roots.boot_defaults_path;
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(format!(
                        "boot defaults at {} is not a regular file",
                        path.display()
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "cannot stat boot defaults at {}: {e}",
                    path.display()
                ));
            }
        }
        let raw = read_file_no_follow(path)
            .map_err(|e| format!("read boot defaults at {} failed: {e}", path.display()))?;
        let bundle = serde_json::from_str::<BootDefaultsBundle>(&raw)
            .map_err(|e| format!("corrupt boot defaults at {}: {e}", path.display()))?;
        if bundle.boot_id == boot_id {
            Ok(Some((
                bundle.hardware,
                bundle.speed,
                bundle.gpu_restore_obligation,
                bundle.pending_gpu_dispatch,
            )))
        } else {
            Ok(None)
        }
    }

    /// Restore CPU RAPL (MSR + MMIO independently), P-State max, turbo, governor, EPP, TCC offset,
    /// platform profile, EC auto fans, and finally GPU power limit (if writable).
    ///
    /// Attempts EVERY independent restoration operation even if an earlier one fails, keeping
    /// CPU and fan recovery strictly BEFORE GPU/NVML, and returns all aggregated errors.
    pub fn restore_hardware_defaults(&mut self, defaults: &HardwareDefaults) -> Result<(), String> {
        let mut errs: Vec<String> = Vec::new();

        // Ensure `cpu_pl_max_w` is at least as high as boot-captured defaults so a crash restore
        // without `proc_thermal` limits is never truncated to a clamped current reading.
        for w in [
            defaults.cpu_pl1_w,
            defaults.cpu_pl2_w,
            defaults.cpu_mmio_pl1_w,
            defaults.cpu_mmio_pl2_w,
        ]
        .into_iter()
        .flatten()
        {
            if w > self.cpu_pl_max_w {
                self.cpu_pl_max_w = w;
            }
        }

        // 1. CPU RAPL, P-State, Governor, Turbo, HWP, EPP, TCC (ALWAYS BEFORE GPU)
        // Use `restore_cpu_pl_domain_stock` so stock recovery NEVER forces `enabled` 0 -> 1 on a
        // domain whose original boot enable state was unknown (`None`) or disabled (`Some(false)`) (`R16-01`).
        if let Some(w) = defaults.cpu_pl1_w
            && let Err(e) = self.restore_cpu_pl_domain_stock(false, 0, w, defaults.rapl_msr_enabled)
        {
            errs.push(format!("cpu_pl1_msr: {e}"));
        }
        if let Some(w) = defaults.cpu_pl2_w
            && let Err(e) = self.restore_cpu_pl_domain_stock(false, 1, w, defaults.rapl_msr_enabled)
        {
            errs.push(format!("cpu_pl2_msr: {e}"));
        }
        if let Some(w) = defaults.cpu_mmio_pl1_w
            && let Err(e) = self.restore_cpu_pl_domain_stock(true, 0, w, defaults.rapl_mmio_enabled)
        {
            errs.push(format!("cpu_pl1_mmio: {e}"));
        }
        if let Some(w) = defaults.cpu_mmio_pl2_w
            && let Err(e) = self.restore_cpu_pl_domain_stock(true, 1, w, defaults.rapl_mmio_enabled)
        {
            errs.push(format!("cpu_pl2_mmio: {e}"));
        }
        if defaults.cpu_pl1_window_msr_us.is_some() || defaults.cpu_pl1_window_mmio_us.is_some() {
            if let Some(win) = defaults.cpu_pl1_window_msr_us
                && let Err(e) = self.set_cpu_pl1_window_msr_us(win)
            {
                errs.push(format!("cpu_pl1_window_msr: {e}"));
            }
            if let Some(win) = defaults.cpu_pl1_window_mmio_us
                && let Err(e) = self.set_cpu_pl1_window_mmio_us(win)
            {
                errs.push(format!("cpu_pl1_window_mmio: {e}"));
            }
        } else if let Some(win) = defaults.cpu_pl1_window_us
            && let Err(e) = self.set_cpu_pl1_window_us(win)
        {
            errs.push(format!("cpu_pl1_window: {e}"));
        }
        // Restore per-domain RAPL enabled flags AFTER watt/window writes so originally disabled
        // RAPL domains return to `enabled=0` (`R11-07`).
        if let Some(en) = defaults.rapl_msr_enabled
            && let Err(e) = self.set_rapl_msr_enabled(en)
        {
            errs.push(format!("rapl_msr_enabled: {e}"));
        }
        if let Some(en) = defaults.rapl_mmio_enabled
            && let Err(e) = self.set_rapl_mmio_enabled(en)
        {
            errs.push(format!("rapl_mmio_enabled: {e}"));
        }
        let has_max_perf_sysfs = self
            .roots
            .cpu_base
            .join("intel_pstate/max_perf_pct")
            .exists();
        if defaults.max_perf_pct.is_some() || has_max_perf_sysfs {
            let max_p = defaults
                .max_perf_pct
                .unwrap_or(100)
                .max(MIN_SAFE_MAX_PERF_PCT);
            if let Err(e) = self.set_max_perf_pct(max_p) {
                errs.push(format!("max_perf_pct: {e}"));
            }
        }
        if defaults.cpu_governor.as_deref() == Some("performance") {
            if let Some(ref epp) = defaults.cpu_epp
                && (epp == "performance" || self.get_governor().as_deref() != Some("performance"))
                && let Err(e) = self.set_epp(epp)
            {
                errs.push(format!("cpu_epp: {e}"));
            }
            if let Some(ref gov) = defaults.cpu_governor
                && let Err(e) = self.set_governor(gov)
            {
                errs.push(format!("cpu_governor: {e}"));
            }
        } else {
            if let Some(ref gov) = defaults.cpu_governor
                && let Err(e) = self.set_governor(gov)
            {
                errs.push(format!("cpu_governor: {e}"));
            }
            if let Some(ref epp) = defaults.cpu_epp
                && let Err(e) = self.set_epp(epp)
            {
                errs.push(format!("cpu_epp: {e}"));
            }
        }
        if let Some(t) = defaults.turbo_enabled
            && let Err(e) = self.set_turbo_enabled(t)
        {
            errs.push(format!("turbo_enabled: {e}"));
        }
        if let Some(hwp) = defaults.hwp_dynamic_boost
            && let Err(e) = self.set_hwp_dynamic_boost(hwp)
        {
            errs.push(format!("hwp_dynamic_boost: {e}"));
        }
        if let Some(tcc) = defaults.tcc_offset_c {
            let cur_tcc = self.get_tcc_offset_c();
            let needs_restore = cur_tcc != Some(tcc);
            if (self.probe_tcc_writable() || needs_restore)
                && let Err(e) = self.set_tcc_offset_c(tcc)
            {
                errs.push(format!("tcc_offset_c: {e}"));
            }
        }

        // 2. Platform profile & fans (STILL BEFORE GPU/NVML)
        if let Some(ref prof) = defaults.profile
            && let Err(e) = self.set_profile(prof)
        {
            errs.push(format!("platform_profile: {e}"));
        }
        let fan_indices: Vec<u8> = self.fan_meta.iter().map(|f| f.index).collect();
        for idx in fan_indices {
            if let Err(e) = self.set_fan_boost(idx, 0) {
                errs.push(format!("fan{idx}_boost: {e}"));
            }
        }

        // 3. GPU power limit LAST (never blocks CPU/fan recovery). Never suppress unverified
        //    mismatches as success, and report deferred when dGPU is suspended in RTD3 without
        //    waking the sleeping GPU (`R8-04`, `R9-07`).
        if self.roots.enable_nvml
            && let Some(gw) = defaults.gpu_default_w
        {
            if self.is_gpu_pci_suspended() {
                errs.push(format!(
                    "gpu_limit_w: deferred (dGPU suspended in RTD3; {gw}W stock restoration unverified without waking GPU)"
                ));
            } else if let Err(e) = self.restore_gpu_power_limit_w(gw) {
                errs.push(format!("gpu_limit_w: {e}"));
            }
        }

        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    /// Standalone recovery entry point used by `ai-controld --restore-defaults` (`ExecStopPost`).
    pub fn restore_boot_defaults_from_disk(
        roots: SysfsRoots,
        dry_run: bool,
    ) -> Result<bool, String> {
        Self::restore_boot_defaults_from_disk_opts(roots, dry_run, false)
    }

    /// Standalone recovery entry point supporting explicit `--force-gpu` admin recovery (`R10-01`).
    pub fn restore_boot_defaults_from_disk_opts(
        roots: SysfsRoots,
        dry_run: bool,
        force_gpu: bool,
    ) -> Result<bool, String> {
        Self::restore_boot_defaults_from_disk_with_gpu_opts(
            roots,
            dry_run,
            default_nvml_factory(),
            NvmlWorkerConfig::default(),
            force_gpu,
        )
    }

    #[cfg(test)]
    pub(crate) fn restore_boot_defaults_from_disk_with_gpu(
        roots: SysfsRoots,
        dry_run: bool,
        gpu_factory: GpuBackendFactory,
        gpu_cfg: NvmlWorkerConfig,
    ) -> Result<bool, String> {
        Self::restore_boot_defaults_from_disk_with_gpu_opts(
            roots,
            dry_run,
            gpu_factory,
            gpu_cfg,
            false,
        )
    }

    pub(crate) fn restore_boot_defaults_from_disk_with_gpu_opts(
        roots: SysfsRoots,
        dry_run: bool,
        gpu_factory: GpuBackendFactory,
        gpu_cfg: NvmlWorkerConfig,
        force_gpu: bool,
    ) -> Result<bool, String> {
        let orig_enable_nvml = roots.enable_nvml;
        let mut cpu_first_roots = roots;
        cpu_first_roots.enable_nvml = false;

        let mut hw = Self::new_with_gpu(cpu_first_roots, dry_run, gpu_factory.clone(), gpu_cfg);
        let Some((defaults, speed_defaults, mut gpu_restore_obligation, pending_gpu_dispatch)) =
            hw.load_existing_boot_defaults_bundle_checked()?
        else {
            return Ok(false);
        };

        let mut errs: Vec<String> = Vec::new();

        // Always restore CPU RAPL, P-State, turbo, governor, EPP, TCC, profile & fans FIRST so an
        // NVML hang can NEVER block CPU/fan crash recovery before TimeoutStopSec!
        if let Err(e) = hw.restore_hardware_defaults(&defaults) {
            errs.push(e);
        }

        // Restore boot-captured VM sysctls, THP mode, and NVMe scheduler defaults.
        if let Err(e) = reset_speed_defaults(hw.proc_roots(), &speed_defaults, dry_run) {
            errs.push(format!("speed_defaults: {e}"));
        }

        // Finally reconcile any persisted unresolved GPU dispatch (`R13-01`) and restore GPU stock
        // ONLY when confirmed obligated (`gpu_restore_obligation == true`) OR `--force-gpu` was
        // explicitly passed (`R10-01`), so `ExecStopPost` NEVER raises an untouched external GPU
        // limit (e.g. 81W/85W)!
        // - Preserve RTD3 zero-wake gating: NEVER wake a sleeping dGPU, and report explicit
        //   deferred non-zero exit when an obligated/pending GPU cannot be verified (`R9-07`).
        // - When `pending_gpu_dispatch` exists and NVML telemetry is unavailable/stalled, DEFER
        //   without clearing `pending_gpu_dispatch` or blindly writing 150W (`R13-01`).
        let has_gpu_work = force_gpu || gpu_restore_obligation || pending_gpu_dispatch.is_some();
        if orig_enable_nvml && has_gpu_work {
            if hw.is_gpu_pci_suspended() {
                let target_desc = defaults
                    .gpu_default_w
                    .map(|gw| format!("{gw}W stock restoration"))
                    .unwrap_or_else(|| "pending GPU dispatch reconciliation".into());
                errs.push(format!(
                    "gpu_limit_w: deferred (dGPU suspended in RTD3; {target_desc} unverified without waking GPU)"
                ));
            } else {
                hw.roots.enable_nvml = true;
                hw.gpu_write_state = GpuWriteState::Unknown;
                hw.nvml_worker = NvmlWorker::new(gpu_factory, gpu_cfg);

                let mut deferred_pending = false;
                if !force_gpu && let Some(dispatch) = pending_gpu_dispatch {
                    let snap = hw.read_gpu_fresh();
                    let live_w = if hw.is_gpu_stalled() || hw.is_gpu_telemetry_stale() {
                        None
                    } else {
                        snap.as_ref().and_then(|g| g.management_limit_w)
                    };
                    match live_w {
                        None => {
                            // Telemetry stalled/unavailable: keep `pending_gpu_dispatch` persisted
                            // on disk and DEFER rather than raising an external GPU limit!
                            deferred_pending = true;
                            errs.push(
                                "gpu_limit_w: deferred (unresolved GPU dispatch cannot be reconciled while NVML telemetry is unavailable or stalled)"
                                    .into(),
                            );
                        }
                        Some(cur_w) if dispatch.is_confirmed_untouched(cur_w) => {
                            // Confirmed untouched (e.g. external 85W remained 85W): roll back
                            // obligation to `prev_obligation` and clear `pending_gpu_dispatch`!
                            if let Err(e) =
                                hw.set_pending_gpu_dispatch(None, Some(dispatch.prev_obligation))
                            {
                                deferred_pending = true;
                                errs.push(format!(
                                    "gpu_limit_w: failed to roll back untouched pending GPU dispatch: {e}"
                                ));
                            } else {
                                gpu_restore_obligation = dispatch.prev_obligation;
                            }
                        }
                        Some(_) => {
                            // Confirmed modification (`cur_w < pre_dispatch_w` for LowerOnly or
                            // `cur_w != pre_dispatch_w` for ExactSet): promote obligation to true,
                            // clear pending record, and proceed to restore stock!
                            if let Err(e) = hw.set_pending_gpu_dispatch(None, Some(true)) {
                                errs.push(format!(
                                    "gpu_limit_w: failed to clear reconciled pending GPU dispatch: {e}"
                                ));
                            }
                            gpu_restore_obligation = true;
                        }
                    }
                }

                if !deferred_pending
                    && (force_gpu || gpu_restore_obligation)
                    && let Some(gw) = defaults.gpu_default_w
                {
                    match hw.restore_gpu_power_limit_w(gw) {
                        Ok(_) => {
                            let _ = hw.set_pending_gpu_dispatch(None, Some(false));
                        }
                        Err(e) => {
                            errs.push(format!("gpu_limit_w: {e}"));
                        }
                    }
                }
            }
        }

        if errs.is_empty() {
            Ok(true)
        } else {
            Err(errs.join("; "))
        }
    }
}
