use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DEFAULT_SOCKET_PATH: &str = "/run/ai-control/daemon.sock";
pub const DEFAULT_CONFIG_PATH: &str = "/var/lib/ai-control/config.json";
pub const DEFAULT_SAFE_MODE_FILE: &str = "/etc/ai-control-safe";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Hard boot-safety and responsiveness invariants for Thermal Guard & power setters.
/// Prevents CPU/GPU starvation (e.g., 6W / 12% P-State lockups) under any config or sensor state.
pub const MIN_TEMP_CAP_C: u8 = 60;
pub const MAX_TEMP_CAP_C: u8 = 95;
pub const IDLE_CAP_MARGIN_C: f32 = 5.0;
pub const MIN_SAFE_CPU_PL1_W: u32 = 30;
pub const MIN_SAFE_CPU_PL2_W: u32 = 45;
pub const MIN_SAFE_MAX_PERF_PCT: u8 = 45;
pub const MIN_SAFE_GPU_LIMIT_W: u32 = 80;
pub const MIN_SAFE_PL1_WINDOW_US: u64 = 2_000_000;
pub const BOOT_GRACE_SECS: u64 = 90;
pub const GUARD_WATCHDOG_SECS: u64 = 120;

/// Control mode for a single independent fan channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FanMode {
    /// Release this fan to firmware/EC (`fanN_boost = 0`).
    #[default]
    Auto,
    /// Direct manual boost (`fanN_boost = boost_raw`, 0..=255).
    Boost,
    /// Closed-loop Rust RPM controller targeting `target_rpm`.
    Rpm,
    /// Full physical overdrive (`fanN_boost = 255`).
    Max,
}

impl FanMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "firmware" | "ec" => Some(Self::Auto),
            "boost" | "manual" | "pct" | "raw" => Some(Self::Boost),
            "rpm" | "target" => Some(Self::Rpm),
            "max" | "full" | "overdrive" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Boost => "boost",
            Self::Rpm => "rpm",
            Self::Max => "max",
        }
    }
}

/// Strictly allowlisted passwordless kernel/storage optimization actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OptimizeAction {
    /// Apply low-latency VM sysctls + NVMe `none` scheduler + THP `madvise`.
    Apply,
    /// Restore boot-captured VM sysctls, THP mode, and NVMe scheduler defaults.
    Reset,
    /// Run fixed-argv `fstrim -av` on all mounted filesystems.
    Trim,
    /// Flush dirty pages (`sync()`) and drop clean Linux page/dentry/inode caches.
    DropCaches,
    /// One-click Quick Boost: reversible performance maintenance only (`apply` + `drop-caches` + `fstrim -av`; never runs irreversible `journalctl --vacuum`).
    Boost,
}

impl OptimizeAction {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "apply" | "speed" | "tune" => Some(Self::Apply),
            "reset" | "default" | "defaults" | "restore" => Some(Self::Reset),
            "trim" | "fstrim" => Some(Self::Trim),
            "drop-caches" | "drop_caches" | "drop-cache" => Some(Self::DropCaches),
            "boost" | "quick-boost" | "quick_boost" => Some(Self::Boost),
            _ => None,
        }
    }
}

/// AlienFX hardware lighting effect modes (verified on Alienware x17 R2 Darfon APIv5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LightMode {
    #[default]
    Static,
    Breathing,
    Wave,
    Pulse,
    Mixpulse,
    Nightrider,
    Laser,
}

impl LightMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "static" | "solid" => Some(Self::Static),
            "breathing" | "breathe" => Some(Self::Breathing),
            "wave" => Some(Self::Wave),
            "pulse" => Some(Self::Pulse),
            "mixpulse" | "mix-pulse" | "mix" => Some(Self::Mixpulse),
            "nightrider" | "night-rider" | "kitt" => Some(Self::Nightrider),
            "laser" => Some(Self::Laser),
            _ => None,
        }
    }

    pub fn code(self) -> u8 {
        match self {
            Self::Static => 0x00,
            Self::Breathing => 0x02,
            Self::Wave => 0x03,
            Self::Pulse => 0x08,
            Self::Mixpulse => 0x09,
            Self::Nightrider => 0x0A,
            Self::Laser => 0x0B,
        }
    }

    pub fn uses_two_colors(self) -> bool {
        matches!(self, Self::Mixpulse)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Breathing => "breathing",
            Self::Wave => "wave",
            Self::Pulse => "pulse",
            Self::Mixpulse => "mixpulse",
            Self::Nightrider => "nightrider",
            Self::Laser => "laser",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LightZone {
    Keyboard,
    Chassis,
    Power,
    All,
}

impl LightZone {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "keyboard" | "kbd" | "keys" => Some(Self::Keyboard),
            "chassis" | "tron" | "strip" | "logo" => Some(Self::Chassis),
            "power" | "power-btn" | "power_btn" | "button" => Some(Self::Power),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LightCommand {
    SetColor {
        color: String,
    },
    SetMode {
        mode: LightMode,
        #[serde(default)]
        color1: Option<String>,
        #[serde(default)]
        color2: Option<String>,
    },
    SetBrightness {
        brightness: u8,
    },
    SetSpeed {
        speed: u8,
    },
    SetZone {
        zone: LightZone,
        on: bool,
    },
    StealthOff,
    AllOn,
}

/// Persistent AlienFX lighting settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightsConfig {
    /// Only write to HID devices on daemon boot once user has explicitly managed lighting.
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub mode: LightMode,
    #[serde(default = "default_color1")]
    pub color1: String,
    #[serde(default = "default_color2")]
    pub color2: String,
    #[serde(default = "default_brightness")]
    pub brightness: u8,
    #[serde(default = "default_speed")]
    pub speed: u8,
    #[serde(default = "default_true")]
    pub keyboard_on: bool,
    #[serde(default)]
    pub chassis_on: bool,
    #[serde(default)]
    pub power_btn_on: bool,
}

fn default_color1() -> String {
    "00d4ff".to_string()
}
fn default_color2() -> String {
    "8e5cf6".to_string()
}
fn default_brightness() -> u8 {
    80
}
fn default_speed() -> u8 {
    55
}
fn default_true() -> bool {
    true
}

impl Default for LightsConfig {
    fn default() -> Self {
        Self {
            managed: false,
            mode: LightMode::Static,
            color1: default_color1(),
            color2: default_color2(),
            brightness: default_brightness(),
            speed: default_speed(),
            keyboard_on: true,
            chassis_on: false,
            power_btn_on: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LightsTelemetry {
    pub available: bool,
    pub keyboard_present: bool,
    pub chassis_present: bool,
    pub keyboard_device: Option<String>,
    pub chassis_device: Option<String>,
    pub mode: LightMode,
    pub color1: String,
    pub color2: String,
    pub brightness: u8,
    pub speed: u8,
    pub keyboard_on: bool,
    pub chassis_on: bool,
    pub power_btn_on: bool,
    pub stealth_off: bool,
    pub managed: bool,
}

/// Persistent per-fan settings. Keyed independently by 1-based hwmon fan index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanConfig {
    #[serde(default)]
    pub mode: FanMode,
    #[serde(default)]
    pub boost_raw: u8,
    #[serde(default = "default_target_rpm")]
    pub target_rpm: u32,
}

fn default_target_rpm() -> u32 {
    3500
}

impl Default for FanConfig {
    fn default() -> Self {
        Self {
            mode: FanMode::Auto,
            boost_raw: 0,
            target_rpm: default_target_rpm(),
        }
    }
}

/// Persistent power and thermal overrides. `None` = leave to firmware/kernel default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerConfig {
    pub profile: Option<String>,
    pub cpu_pl1_w: Option<u32>,
    pub cpu_pl2_w: Option<u32>,
    pub gpu_limit_w: Option<u32>,
    pub cpu_governor: Option<String>,
    pub cpu_epp: Option<String>,
    pub turbo_enabled: Option<bool>,
    pub hwp_dynamic_boost: Option<bool>,
    pub tcc_offset_c: Option<u8>,
    #[serde(default)]
    pub max_temp_c: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_temp_boot_id: Option<String>,
}

/// Root persistent daemon configuration (`/var/lib/ai-control/config.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default)]
    pub fans: BTreeMap<u8, FanConfig>,
    #[serde(default)]
    pub learned_max_rpm: BTreeMap<u8, u32>,
    #[serde(default)]
    pub power: PowerConfig,
    #[serde(default)]
    pub lights: LightsConfig,
    #[serde(default)]
    pub speed_optimized: bool,
}

impl DaemonConfig {
    pub fn fan_cfg(&self, index: u8) -> FanConfig {
        self.fans.get(&index).cloned().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempReading {
    pub label: String,
    pub temp_c: f32,
    pub source: String,
    pub crit_c: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanTelemetry {
    pub index: u8,
    pub label: String,
    pub role: String,
    pub rpm: u32,
    pub min_rpm: u32,
    pub hw_max_rpm: u32,
    pub observed_max_rpm: u32,
    pub boost_raw: u8,
    pub boost_pct: u8,
    pub mode: FanMode,
    pub target_boost_raw: u8,
    pub target_rpm: u32,
    pub ec_floor_active: bool,
    pub at_physical_max: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PowerTelemetry {
    pub ac_online: Option<bool>,
    pub profile: Option<String>,
    pub profile_choices: Vec<String>,
    pub cpu_watts_live: Option<f32>,
    pub cpu_pl1_w: Option<u32>,
    pub cpu_pl2_w: Option<u32>,
    pub cpu_mmio_pl1_w: Option<u32>,
    pub cpu_mmio_pl2_w: Option<u32>,
    pub cpu_pl_max_w: u32,
    pub cpu_governor: Option<String>,
    pub cpu_governor_choices: Vec<String>,
    pub cpu_epp: Option<String>,
    pub cpu_epp_choices: Vec<String>,
    pub turbo_enabled: Option<bool>,
    pub hwp_dynamic_boost: Option<bool>,
    pub tcc_offset_c: Option<u8>,
    pub tcc_ceiling_c: Option<u8>,
    #[serde(default)]
    pub tcc_writable: bool,
    pub gpu_name: Option<String>,
    pub gpu_temp_c: Option<f32>,
    pub gpu_watts_live: Option<f32>,
    pub gpu_util_pct: Option<u32>,
    pub gpu_clock_mhz: Option<u32>,
    pub gpu_limit_w: Option<u32>,
    pub gpu_default_w: Option<u32>,
    pub gpu_min_w: Option<u32>,
    pub gpu_max_w: Option<u32>,
    pub gpu_limit_writable: bool,
    pub uncapped: bool,
    #[serde(default)]
    pub cpu_uncapped: bool,
    #[serde(default)]
    pub gpu_uncapped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_limit_state: Option<String>,
    #[serde(default)]
    pub max_temp_c: Option<u8>,
    #[serde(default)]
    pub thermal_guard_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_guard_note: Option<String>,
    #[serde(default)]
    pub guard_fan_floor_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_fans_applied: Option<bool>,
    #[serde(default)]
    pub gmode_ready: bool,
    #[serde(default)]
    pub gmode_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeSchedulerInfo {
    pub device: String,
    pub scheduler: String,
}

/// Live kernel responsiveness, memory/ZRAM, PSI stalls, VM sysctls, and NVMe I/O metrics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SysMetrics {
    pub mem_total_mib: u64,
    pub mem_used_mib: u64,
    pub mem_avail_mib: u64,
    pub mem_cached_mib: u64,
    pub swap_total_mib: u64,
    pub swap_used_mib: u64,
    pub zram_disksize_mib: u64,
    pub zram_orig_mib: f32,
    pub zram_compr_mib: f32,
    pub zram_ratio: f32,
    pub psi_cpu_some_avg10: Option<f32>,
    pub psi_mem_some_avg10: Option<f32>,
    pub psi_io_some_avg10: Option<f32>,
    pub load_avg_1m: Option<f32>,
    pub load_avg_5m: Option<f32>,
    pub load_avg_15m: Option<f32>,
    pub swappiness: Option<u32>,
    pub vfs_cache_pressure: Option<u32>,
    pub dirty_background_mib: Option<u64>,
    pub dirty_mib: Option<u64>,
    pub watermark_boost_factor: Option<u32>,
    pub compaction_proactiveness: Option<u32>,
    pub page_cluster: Option<u32>,
    pub thp_mode: Option<String>,
    pub nvme_schedulers: Vec<NvmeSchedulerInfo>,
    pub tuned_profile: Option<String>,
    pub speed_optimized: bool,
    pub last_trim_result: Option<String>,
    pub last_optimize_ts_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub ok: bool,
    pub timestamp_ms: u64,
    pub daemon_connected: bool,
    pub read_only: bool,
    pub version: String,
    pub model: String,
    pub fan_control_available: bool,
    pub cpu_temp_c: Option<f32>,
    pub cpu_crit_c: Option<f32>,
    pub gpu_temp_c: Option<f32>,
    pub temps: Vec<TempReading>,
    pub fans: Vec<FanTelemetry>,
    pub power: PowerTelemetry,
    pub sys_metrics: SysMetrics,
    pub lights: LightsTelemetry,
    pub config: DaemonConfig,
    pub conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_action_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action_domain: Option<String>,
    #[serde(default = "default_true")]
    pub last_action_ok: bool,
    #[serde(default)]
    pub maint_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub faults: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Strictly allowlisted JSON-line commands accepted by `ai-controld`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    GetState,
    Subscribe {
        #[serde(default)]
        interval_ms: Option<u64>,
    },
    SetFan {
        fan: u8,
        mode: FanMode,
        #[serde(default)]
        boost_raw: Option<u8>,
        #[serde(default)]
        boost_pct: Option<u8>,
        #[serde(default)]
        target_rpm: Option<u32>,
    },
    SetAllFans {
        mode: FanMode,
        #[serde(default)]
        boost_raw: Option<u8>,
        #[serde(default)]
        boost_pct: Option<u8>,
        #[serde(default)]
        target_rpm: Option<u32>,
    },
    SetProfile {
        profile: Option<String>,
    },
    SetTempCap {
        max_temp_c: Option<u8>,
    },
    SetPowerField {
        field: String,
        value: serde_json::Value,
    },
    UncapMaxWatts,
    ResetPowerStock,
    Optimize {
        action: OptimizeAction,
    },
    Light {
        #[serde(flatten)]
        action: LightCommand,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimpleReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pong: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn pct_to_raw(pct: u8) -> u8 {
    let clamped = pct.min(100) as u32;
    ((clamped * 255 + 50) / 100) as u8
}

pub fn raw_to_pct(raw: u8) -> u8 {
    ((raw as u32 * 100 + 127) / 255) as u8
}

/// Normalize a hex string (`#00bfff` / `00bfff`) or named preset (`cyan`, `violet`, `crimson`,
/// `emerald`, `amber`, `white`, `mint`, `ember`, `cobalt`, `off`) to lowercase 6-hex-digit RGB.
pub fn normalize_color(input: &str) -> Result<String, String> {
    let trimmed = input.trim().to_ascii_lowercase();
    let named = match trimmed.as_str() {
        "cyan" => Some("00d4ff"),
        "cobalt" | "blue" => Some("3b7cf5"),
        "violet" | "purple" => Some("8e5cf6"),
        "crimson" | "red" => Some("ff2a44"),
        "emerald" | "green" => Some("28e070"),
        "mint" => Some("00ff88"),
        "amber" | "orange" => Some("ff9d2e"),
        "ember" => Some("ff3300"),
        "white" => Some("f0f6ff"),
        "off" | "black" => Some("000000"),
        _ => None,
    };
    if let Some(hex) = named {
        return Ok(hex.to_string());
    }
    let hex = trimmed.strip_prefix('#').unwrap_or(&trimmed);
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(hex.to_string());
    }
    Err(format!(
        "invalid color '{input}' (expected #RRGGBB or preset: cyan, violet, crimson, emerald, mint, amber, ember, white)"
    ))
}

pub fn parse_rgb(hex: &str) -> Result<(u8, u8, u8), String> {
    let norm = normalize_color(hex)?;
    let r = u8::from_str_radix(&norm[0..2], 16).map_err(|e| e.to_string())?;
    let g = u8::from_str_radix(&norm[2..4], 16).map_err(|e| e.to_string())?;
    let b = u8::from_str_radix(&norm[4..6], 16).map_err(|e| e.to_string())?;
    Ok((r, g, b))
}
