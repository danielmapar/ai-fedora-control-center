//! Minimal, zero-subprocess dynamic loader for `libnvidia-ml.so.1` (NVML).

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;

const NVML_SUCCESS: c_uint = 0;
const NVML_ERROR_NOT_SUPPORTED: c_uint = 3;
const NVML_ERROR_NO_PERMISSION: c_uint = 4;
const NVML_TEMPERATURE_GPU: c_uint = 0;
const NVML_CLOCK_GRAPHICS: c_uint = 0;

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

type NvmlDevice = *mut c_void;

type FnInitV2 = unsafe extern "C" fn() -> c_uint;
type FnShutdown = unsafe extern "C" fn() -> c_uint;
type FnGetHandle = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_uint;
type FnGetName = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_uint;
type FnGetTemp = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_uint;
type FnGetPowerUsage = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_uint;
type FnGetPowerLimit = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_uint;
type FnGetPowerDefault = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_uint;
type FnGetPowerConstraints = unsafe extern "C" fn(NvmlDevice, *mut c_uint, *mut c_uint) -> c_uint;
type FnSetPowerLimit = unsafe extern "C" fn(NvmlDevice, c_uint) -> c_uint;
type FnGetUtil = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> c_uint;
type FnGetClock = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_uint;

#[derive(Debug, Clone, Default)]
pub struct NvmlSnapshot {
    pub name: Option<String>,
    pub temp_c: Option<f32>,
    pub watts_live: Option<f32>,
    pub util_pct: Option<u32>,
    pub clock_mhz: Option<u32>,
    /// Live configured power-management limit (`nvmlDeviceGetPowerManagementLimit`).
    /// Authoritative for confirming overrides, uncap state, and stock restoration (`R5-02`).
    pub management_limit_w: Option<u32>,
    /// Live enforced power limit (`nvmlDeviceGetEnforcedPowerLimit`), which may reflect an
    /// external thermal/firmware limiter. NEVER substituted for `management_limit_w` (`R5-02`).
    pub enforced_limit_w: Option<u32>,
    pub default_w: Option<u32>,
    pub min_w: Option<u32>,
    pub max_w: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSetOutcome {
    Ok,
    NotSupported,
    NoPermission,
    Failed(u32),
}

pub struct NvmlClient {
    handle: *mut c_void,
    device: NvmlDevice,
    name: Option<String>,
    cached_default_w: Option<u32>,
    fn_shutdown: FnShutdown,
    fn_get_temp: Option<FnGetTemp>,
    fn_get_power_usage: Option<FnGetPowerUsage>,
    fn_get_power_limit: Option<FnGetPowerLimit>,
    fn_get_enforced_power_limit: Option<FnGetPowerLimit>,
    fn_get_power_constraints: Option<FnGetPowerConstraints>,
    fn_set_power_limit: Option<FnSetPowerLimit>,
    fn_get_util: Option<FnGetUtil>,
    fn_get_clock: Option<FnGetClock>,
}

// SAFETY: NVML device handles and function pointers are thread-safe per NVIDIA's
// NVML API specification, and our daemon accesses `Hardware` under a Mutex.
unsafe impl Send for NvmlClient {}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, sym: &'static [u8]) -> Option<T> {
    // SAFETY: Caller passes a valid dlopen handle and NUL-terminated ASCII symbol.
    let ptr = unsafe { libc::dlsym(handle, sym.as_ptr() as *const c_char) };
    if ptr.is_null() {
        None
    } else {
        // SAFETY: `T` is a C function pointer matching NVML's ABI for `sym`.
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }
}

/// Convert NVML milliwatts to rounded whole watts.
pub(crate) fn mw_to_watts_rounded(mw: u32) -> u32 {
    mw.saturating_add(500) / 1000
}

/// Validate and convert live NVML milliwatt power-limit constraints `(min_mw, max_mw)` into
/// whole watts. Returns `(Some(min_w), Some(max_w))` ONLY when `min_w > 0 && max_w >= min_w`;
/// never substitutes synthetic bounds (`R6-03`, `R8-04`).
pub(crate) fn parse_power_constraints_w(
    constraints_mw: Option<(u32, u32)>,
) -> (Option<u32>, Option<u32>) {
    match constraints_mw {
        Some((min_mw, max_mw)) => {
            let min_w = mw_to_watts_rounded(min_mw);
            let max_w = mw_to_watts_rounded(max_mw);
            if min_w > 0 && max_w >= min_w {
                (Some(min_w), Some(max_w))
            } else {
                (None, None)
            }
        }
        None => (None, None),
    }
}

/// Resolve `(management_limit_w, enforced_limit_w)` independently from live NVML milliwatt
/// queries. NEVER falls back from `management_limit_w` to `enforced_limit_w` or `default_w`
/// (`R4-02`, `R5-02`).
pub(crate) fn resolve_live_power_limits_w(
    management_mw: Option<u32>,
    enforced_mw: Option<u32>,
) -> (Option<u32>, Option<u32>) {
    (
        management_mw.map(mw_to_watts_rounded),
        enforced_mw.map(mw_to_watts_rounded),
    )
}

impl NvmlClient {
    pub fn open() -> Option<Self> {
        let candidates: &[&[u8]] = &[
            b"/usr/lib64/libnvidia-ml.so.1\0",
            b"/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1\0",
            b"libnvidia-ml.so.1\0",
        ];

        let mut handle = ptr::null_mut();
        for lib in candidates {
            // SAFETY: Static NUL-terminated library path passed to dlopen.
            handle = unsafe { libc::dlopen(lib.as_ptr() as *const c_char, libc::RTLD_LAZY) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }

        // SAFETY: `handle` is non-null from `dlopen`; every symbol matches NVIDIA NVML ABI.
        let result = unsafe {
            let fn_init: FnInitV2 = match load_sym(handle, b"nvmlInit_v2\0") {
                Some(f) => f,
                None => {
                    libc::dlclose(handle);
                    return None;
                }
            };
            let fn_shutdown: FnShutdown = match load_sym(handle, b"nvmlShutdown\0") {
                Some(f) => f,
                None => {
                    libc::dlclose(handle);
                    return None;
                }
            };
            let fn_get_handle: FnGetHandle =
                match load_sym(handle, b"nvmlDeviceGetHandleByIndex_v2\0") {
                    Some(f) => f,
                    None => {
                        libc::dlclose(handle);
                        return None;
                    }
                };

            if fn_init() != NVML_SUCCESS {
                libc::dlclose(handle);
                return None;
            }

            let mut device: NvmlDevice = ptr::null_mut();
            if fn_get_handle(0, &mut device) != NVML_SUCCESS || device.is_null() {
                let _ = fn_shutdown();
                libc::dlclose(handle);
                return None;
            }

            let fn_get_name: Option<FnGetName> = load_sym(handle, b"nvmlDeviceGetName\0");
            let name = fn_get_name.and_then(|f| {
                let mut buf = [0u8; 96];
                if f(device, buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint) == NVML_SUCCESS {
                    let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
                    let s = cstr.to_string_lossy().trim().to_string();
                    if s.is_empty() { None } else { Some(s) }
                } else {
                    None
                }
            });

            let fn_get_power_default: Option<FnGetPowerDefault> =
                load_sym(handle, b"nvmlDeviceGetPowerManagementDefaultLimit\0");
            let fn_get_power_constraints: Option<FnGetPowerConstraints> =
                load_sym(handle, b"nvmlDeviceGetPowerManagementLimitConstraints\0");
            let mut cached_default_w = None;
            if let Some(f) = fn_get_power_default {
                let mut mw: c_uint = 0;
                if f(device, &mut mw) == NVML_SUCCESS {
                    cached_default_w = Some(mw_to_watts_rounded(mw));
                }
            }

            Self {
                handle,
                device,
                name,
                cached_default_w,
                fn_shutdown,
                fn_get_temp: load_sym(handle, b"nvmlDeviceGetTemperature\0"),
                fn_get_power_usage: load_sym(handle, b"nvmlDeviceGetPowerUsage\0"),
                fn_get_power_limit: load_sym(handle, b"nvmlDeviceGetPowerManagementLimit\0"),
                fn_get_enforced_power_limit: load_sym(handle, b"nvmlDeviceGetEnforcedPowerLimit\0"),
                fn_get_power_constraints,
                fn_set_power_limit: load_sym(handle, b"nvmlDeviceSetPowerManagementLimit\0"),
                fn_get_util: load_sym(handle, b"nvmlDeviceGetUtilizationRates\0"),
                fn_get_clock: load_sym(handle, b"nvmlDeviceGetClockInfo\0"),
            }
        };

        Some(result)
    }

    /// Dynamically query live NVML power-limit constraints `(min_w, max_w)` via
    /// `nvmlDeviceGetPowerManagementLimitConstraints` so runtime constraint changes (e.g.
    /// firmware envelope expansion during pending stock recovery) are observed immediately
    /// without restarting the daemon (`R8-04`).
    pub fn refresh_constraints(&self) -> (Option<u32>, Option<u32>) {
        let raw = self.fn_get_power_constraints.and_then(|f| {
            let mut min_mw: c_uint = 0;
            let mut max_mw: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointers.
            if unsafe { f(self.device, &mut min_mw, &mut max_mw) } == NVML_SUCCESS {
                Some((min_mw, max_mw))
            } else {
                None
            }
        });
        parse_power_constraints_w(raw)
    }

    #[cfg(test)]
    pub(crate) fn new_mock_for_test(
        name: Option<String>,
        default_w: Option<u32>,
        fn_get_power_limit: Option<FnGetPowerLimit>,
        fn_get_power_constraints: Option<FnGetPowerConstraints>,
        fn_set_power_limit: Option<FnSetPowerLimit>,
    ) -> Self {
        extern "C" fn noop_shutdown() -> c_uint {
            NVML_SUCCESS
        }
        Self {
            handle: ptr::null_mut(),
            device: ptr::null_mut(),
            name,
            cached_default_w: default_w,
            fn_shutdown: noop_shutdown,
            fn_get_temp: None,
            fn_get_power_usage: None,
            fn_get_power_limit,
            fn_get_enforced_power_limit: None,
            fn_get_power_constraints,
            fn_set_power_limit,
            fn_get_util: None,
            fn_get_clock: None,
        }
    }

    pub fn snapshot(&self) -> NvmlSnapshot {
        let mut snap = NvmlSnapshot {
            name: self.name.clone(),
            ..Default::default()
        };

        if let Some(f) = self.fn_get_temp {
            let mut val: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointer.
            if unsafe { f(self.device, NVML_TEMPERATURE_GPU, &mut val) } == NVML_SUCCESS {
                snap.temp_c = Some(val as f32);
            }
        }
        if let Some(f) = self.fn_get_power_usage {
            let mut mw: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointer.
            if unsafe { f(self.device, &mut mw) } == NVML_SUCCESS {
                snap.watts_live = Some((mw as f32) / 1000.0);
            }
        }
        if let Some(f) = self.fn_get_util {
            let mut util = NvmlUtilization::default();
            // SAFETY: Valid NVML device handle and writable struct.
            if unsafe { f(self.device, &mut util) } == NVML_SUCCESS {
                snap.util_pct = Some(util.gpu);
            }
        }
        if let Some(f) = self.fn_get_clock {
            let mut mhz: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointer.
            if unsafe { f(self.device, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS {
                snap.clock_mhz = Some(mhz);
            }
        }
        snap.default_w = self.cached_default_w;
        // Dynamically refresh constraints from NVML on every snapshot (`R8-04`).
        let (min_w, max_w) = self.refresh_constraints();
        snap.min_w = min_w;
        snap.max_w = max_w;
        let mut management_mw: Option<u32> = None;
        if let Some(f) = self.fn_get_power_limit {
            let mut mw: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointer.
            if unsafe { f(self.device, &mut mw) } == NVML_SUCCESS {
                management_mw = Some(mw);
            }
        }
        let mut enforced_mw: Option<u32> = None;
        if let Some(f) = self.fn_get_enforced_power_limit {
            let mut mw: c_uint = 0;
            // SAFETY: Valid NVML device handle and writable output pointer.
            if unsafe { f(self.device, &mut mw) } == NVML_SUCCESS {
                enforced_mw = Some(mw);
            }
        }
        // Keep `management_limit_w` and `enforced_limit_w` strictly separate — NEVER substitute
        // `enforced_limit_w` or `cached_default_w` for a missing `management_limit_w` (`R4-02`, `R5-02`).
        let (mgmt_w, enf_w) = resolve_live_power_limits_w(management_mw, enforced_mw);
        snap.management_limit_w = mgmt_w;
        snap.enforced_limit_w = enf_w;
        snap
    }

    pub fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        let Some(f) = self.fn_set_power_limit else {
            return PowerSetOutcome::NotSupported;
        };
        let mw = watts.saturating_mul(1000);
        // SAFETY: Valid NVML device handle and milliwatt value.
        let rc = unsafe { f(self.device, mw) };
        match rc {
            NVML_SUCCESS => PowerSetOutcome::Ok,
            NVML_ERROR_NOT_SUPPORTED => PowerSetOutcome::NotSupported,
            NVML_ERROR_NO_PERMISSION => PowerSetOutcome::NoPermission,
            other => PowerSetOutcome::Failed(other),
        }
    }
}

impl Drop for NvmlClient {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `fn_shutdown` and `handle` are valid for the lifetime of `NvmlClient`.
            unsafe {
                let _ = (self.fn_shutdown)();
                let _rc: c_int = libc::dlclose(self.handle);
            }
        }
    }
}
