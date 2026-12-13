//! 100% pure-Rust direct `/dev/hidraw*` AlienFX RGB driver for Alienware x17 R2.
//!
//! Supports BOTH hardware controllers directly with zero Python or subprocess forks:
//!   1. **Darfon per-key RGB keyboard** (`VID 0x0D62`, AlienFX API_V5, 64-byte HID FEATURE
//!      reports on report ID `0xCC`) — static color, 6 hardware firmware animations
//!      (`breathing`, `wave`, `pulse`, `mixpulse`, `nightrider`, `laser`), hardware dimming
//!      (`0..100%`), and instant Stealth Off.
//!   2. **Alienware AW-ELC chassis controller** (`VID 0x187C`, `PID 0x0550`, AlienFX API_V4,
//!      34-byte HID OUTPUT reports) — Tron ring / lid logo LEDs + per-power-state power button.
//!
//! Re-verifies sysfs VID/PID/report_descriptor identity before every HID write so USB hotplug
//! renumbering can never address the wrong `/dev/hidraw*` node, and runs HID writes on an
//! isolated latest-wins background worker so HID sleeps never block the 350ms thermal loop.

use crate::protocol::{LightsConfig, LightsTelemetry, parse_rgb};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const KBD_VID_HEX: &str = "0D62";
const KBD_REPORT_ID: u8 = 0xCC;
const KBD_REPORT_LEN: usize = 64;
const MAX_KBD_LIGHT_ID: usize = 160;

const CHASSIS_VID_HEX: &str = "187C";
const CHASSIS_PID_HEX: &str = "0550";
const CHASSIS_REPORT_LEN: usize = 34;
const POWER_STATES: [u8; 3] = [0x5C, 0x5D, 0x5F]; // AC awake, charging, battery awake
/// All 20 Alienware x17 R2 AW-ELC chassis/Tron/logo LED zones (`0..=19`), excluding `POWER_BUTTON_ID = 2`.
pub const CHASSIS_LED_IDS: &[u8] = &[
    0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
];
const CHASSIS_LEDS_PER_PACKET: usize = 10;
const POWER_BUTTON_ID: u8 = 2;

const TEMPO_CEILING: f64 = 64.0;

// Linux HIDRAW ioctl numbers: _IOWR('H', 0x06, len) and _IOWR('H', 0x07, len)
const fn hid_ioc(nr: u32, len: usize) -> libc::Ioctl {
    ((3u32 << 30) | ((len as u32) << 16) | ((b'H' as u32) << 8) | nr) as libc::Ioctl
}
const HIDIOCSFEATURE_64: libc::Ioctl = hid_ioc(0x06, KBD_REPORT_LEN);
const HIDIOCGFEATURE_64: libc::Ioctl = hid_ioc(0x07, KBD_REPORT_LEN);

#[derive(Debug, Clone)]
pub struct HidRoots {
    pub sys_hidraw: PathBuf,
    pub dev_root: PathBuf,
}

impl Default for HidRoots {
    fn default() -> Self {
        Self {
            sys_hidraw: PathBuf::from("/sys/class/hidraw"),
            dev_root: PathBuf::from("/dev"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LightsController {
    roots: HidRoots,
    keyboard_dev: Option<PathBuf>,
    chassis_dev: Option<PathBuf>,
    dry_run: bool,
}

/// Logarithmic speed (0..100, higher = faster) -> AlienFX firmware tempo period (1..64).
pub fn speed_to_tempo(speed: u8) -> u8 {
    let s = (speed.min(100) as f64) / 100.0;
    TEMPO_CEILING.powf(1.0 - s).round().clamp(1.0, 255.0) as u8
}

/// Scale RGB by brightness percentage (0..100) for controllers without separate hardware dimming.
pub fn scale_rgb(rgb: (u8, u8, u8), brightness: u8) -> (u8, u8, u8) {
    let b = brightness.min(100) as u32;
    (
        ((rgb.0 as u32 * b + 50) / 100) as u8,
        ((rgb.1 as u32 * b + 50) / 100) as u8,
        ((rgb.2 as u32 * b + 50) / 100) as u8,
    )
}

/// Build a 64-byte APIv5 HID feature report for the Darfon keyboard.
pub fn build_kbd_feature_packet(payload: &[u8]) -> [u8; KBD_REPORT_LEN] {
    let mut buf = [0u8; KBD_REPORT_LEN];
    buf[0] = KBD_REPORT_ID;
    let n = payload.len().min(KBD_REPORT_LEN - 1);
    buf[1..1 + n].copy_from_slice(&payload[..n]);
    buf
}

/// Build a 34-byte APIv4 HID output report for the AW-ELC chassis controller.
pub fn build_chassis_packet(payload: &[u8], mods: &[(usize, &[u8])]) -> [u8; CHASSIS_REPORT_LEN] {
    let mut buf = [0u8; CHASSIS_REPORT_LEN];
    let n = payload.len().min(CHASSIS_REPORT_LEN - 1);
    buf[1..1 + n].copy_from_slice(&payload[..n]);
    for &(off, vals) in mods {
        if off < CHASSIS_REPORT_LEN {
            let take = vals.len().min(CHASSIS_REPORT_LEN - off);
            buf[off..off + take].copy_from_slice(&vals[..take]);
        }
    }
    buf
}

/// Build the two `0x03 0x27` AW-ELC color packets covering all 19 chassis LED zones
/// (`0..=19` excluding `POWER_BUTTON_ID = 2`) for emission inside one `0x21` transaction.
pub fn build_chassis_color_packets(rgb: (u8, u8, u8)) -> Vec<[u8; CHASSIS_REPORT_LEN]> {
    let mut packets = Vec::with_capacity(2);
    for chunk in CHASSIS_LED_IDS.chunks(CHASSIS_LEDS_PER_PACKET) {
        let mut set_payload = [0u8; 5 + CHASSIS_LEDS_PER_PACKET];
        set_payload[0] = rgb.0;
        set_payload[1] = rgb.1;
        set_payload[2] = rgb.2;
        set_payload[3] = 0;
        set_payload[4] = chunk.len() as u8;
        set_payload[5..5 + chunk.len()].copy_from_slice(chunk);
        let plen = 5 + chunk.len();
        packets.push(build_chassis_packet(
            &[0x03, 0x27],
            &[(3, &set_payload[..plen])],
        ));
    }
    packets
}

fn is_kbd_hidraw_dir(sys_dir: &Path) -> bool {
    let Ok(uevent_raw) = fs::read_to_string(sys_dir.join("device/uevent")) else {
        return false;
    };
    if !uevent_raw.to_ascii_uppercase().contains(KBD_VID_HEX) {
        return false;
    }
    let Ok(rdesc) = fs::read(sys_dir.join("device/report_descriptor")) else {
        return false;
    };
    let has_usage = rdesc.windows(2).any(|w| w == [0x09, 0xCC]);
    let has_rep = rdesc.windows(2).any(|w| w == [0x85, 0xCC]);
    has_usage && has_rep
}

fn is_chassis_hidraw_dir(sys_dir: &Path) -> bool {
    let Ok(uevent_raw) = fs::read_to_string(sys_dir.join("device/uevent")) else {
        return false;
    };
    let uevent = uevent_raw.to_ascii_uppercase();
    uevent.contains(CHASSIS_VID_HEX) && uevent.contains(CHASSIS_PID_HEX)
}

impl LightsController {
    pub fn new(roots: HidRoots, dry_run: bool) -> Self {
        let mut ctrl = Self {
            roots,
            keyboard_dev: None,
            chassis_dev: None,
            dry_run,
        };
        ctrl.refresh_devices();
        ctrl
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn has_any_device(&self) -> bool {
        self.keyboard_dev.is_some() || self.chassis_dev.is_some()
    }

    pub fn refresh_devices(&mut self) {
        self.keyboard_dev = None;
        self.chassis_dev = None;

        let Ok(entries) = fs::read_dir(&self.roots.sys_hidraw) else {
            return;
        };
        let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        dirs.sort();

        for d in dirs {
            let Some(name) = d.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if self.keyboard_dev.is_none() && is_kbd_hidraw_dir(&d) {
                self.keyboard_dev = Some(self.roots.dev_root.join(name));
            }
            if self.chassis_dev.is_none() && is_chassis_hidraw_dir(&d) {
                self.chassis_dev = Some(self.roots.dev_root.join(name));
            }
        }
    }

    fn verify_device_identity(&self, dev: &Path, is_kbd: bool) -> bool {
        let Some(name) = dev.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let sys_dir = self.roots.sys_hidraw.join(name);
        if is_kbd {
            is_kbd_hidraw_dir(&sys_dir)
        } else {
            is_chassis_hidraw_dir(&sys_dir)
        }
    }

    pub fn telemetry(&self, cfg: &LightsConfig) -> LightsTelemetry {
        let keyboard_present = self.keyboard_dev.is_some();
        let chassis_present = self.chassis_dev.is_some();
        let stealth_off =
            (!cfg.keyboard_on && !cfg.chassis_on && !cfg.power_btn_on) || cfg.brightness == 0;
        LightsTelemetry {
            available: keyboard_present || chassis_present,
            keyboard_present,
            chassis_present,
            keyboard_device: self.keyboard_dev.as_ref().map(|p| p.display().to_string()),
            chassis_device: self.chassis_dev.as_ref().map(|p| p.display().to_string()),
            mode: cfg.mode,
            color1: cfg.color1.clone(),
            color2: cfg.color2.clone(),
            brightness: cfg.brightness,
            speed: cfg.speed,
            keyboard_on: cfg.keyboard_on,
            chassis_on: cfg.chassis_on,
            power_btn_on: cfg.power_btn_on,
            stealth_off,
            managed: cfg.managed,
        }
    }

    pub fn apply(&mut self, cfg: &LightsConfig) -> Result<String, String> {
        let kbd_stale = self
            .keyboard_dev
            .as_ref()
            .is_some_and(|p| !self.verify_device_identity(p, true));
        let ch_stale = self
            .chassis_dev
            .as_ref()
            .is_some_and(|p| !self.verify_device_identity(p, false));
        if kbd_stale || ch_stale || (!self.has_any_device()) {
            self.refresh_devices();
        }
        if !self.has_any_device() {
            return Err("no AlienFX RGB HID controllers found".into());
        }

        let c1 = parse_rgb(&cfg.color1)?;
        let c2 = if cfg.mode.uses_two_colors() {
            parse_rgb(&cfg.color2)?
        } else {
            c1
        };

        if self.dry_run {
            return Ok(format!(
                "Dry-run: RGB {} #{} {}% (kbd={}, chassis={}, power={})",
                cfg.mode.as_str(),
                cfg.color1,
                cfg.brightness,
                cfg.keyboard_on,
                cfg.chassis_on,
                cfg.power_btn_on
            ));
        }

        let mut errs = Vec::new();
        let mut applied = Vec::new();

        if let Some(kbd_path) = self.keyboard_dev.clone() {
            if !self.verify_device_identity(&kbd_path, true) {
                errs.push("keyboard: hidraw identity changed before write".to_string());
            } else {
                match apply_keyboard(&kbd_path, cfg, c1, c2) {
                    Ok(()) => applied.push("keyboard"),
                    Err(e) => errs.push(format!("keyboard: {e}")),
                }
            }
        }

        if let Some(ch_path) = self.chassis_dev.clone() {
            if !self.verify_device_identity(&ch_path, false) {
                errs.push("chassis: hidraw identity changed before write".to_string());
            } else {
                match apply_chassis(&ch_path, cfg, c1) {
                    Ok(()) => applied.push("chassis"),
                    Err(e) => errs.push(format!("chassis: {e}")),
                }
            }
        }

        if !errs.is_empty() {
            if applied.is_empty() {
                return Err(errs.join("; "));
            }
            return Err(format!(
                "partial lighting failure ({} ok; failed: {})",
                applied.join(" + "),
                errs.join("; ")
            ));
        }

        let stealth =
            (!cfg.keyboard_on && !cfg.chassis_on && !cfg.power_btn_on) || cfg.brightness == 0;
        if stealth {
            Ok(format!("Lights Stealth Off ({})", applied.join(" + ")))
        } else {
            Ok(format!(
                "Lights {} #{} {}% ({})",
                cfg.mode.as_str(),
                cfg.color1,
                cfg.brightness,
                applied.join(" + ")
            ))
        }
    }
}

/// Non-blocking latest-wins background HID lighting queue so 115-150ms HID sleeps
/// never hold `ControlEngine`'s main mutex or stall the 350ms Thermal Guard loop.
struct LightsQueueState {
    pending: Option<LightsConfig>,
    stopped: bool,
    last_error: Option<String>,
    snapshot_meta: LightsTelemetry,
}

pub struct LightsWorker {
    queue: Arc<(Mutex<LightsQueueState>, Condvar)>,
    dry_run: bool,
    has_devices: bool,
    handle: Option<thread::JoinHandle<()>>,
}

impl LightsWorker {
    pub fn spawn<F>(roots: HidRoots, dry_run: bool, on_complete: F) -> Self
    where
        F: Fn(Result<String, String>, LightsTelemetry) + Send + 'static,
    {
        let mut ctrl = LightsController::new(roots, dry_run);
        let has_devices = ctrl.has_any_device();
        let initial_meta = ctrl.telemetry(&LightsConfig::default());
        let queue = Arc::new((
            Mutex::new(LightsQueueState {
                pending: None,
                stopped: false,
                last_error: None,
                snapshot_meta: initial_meta,
            }),
            Condvar::new(),
        ));

        let handle = if dry_run {
            None
        } else {
            let q_bg = Arc::clone(&queue);
            thread::Builder::new()
                .name("ac-lights".into())
                .spawn(move || {
                    loop {
                        let next_cfg = {
                            let (lock, cv) = &*q_bg;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            while st.pending.is_none() && !st.stopped {
                                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                            if st.stopped {
                                break;
                            }
                            st.pending.take()
                        };
                        if let Some(cfg) = next_cfg {
                            let res = ctrl.apply(&cfg);
                            let meta = ctrl.telemetry(&cfg);
                            {
                                let (lock, _) = &*q_bg;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.last_error = res.as_ref().err().cloned();
                                st.snapshot_meta = meta.clone();
                            }
                            on_complete(res, meta);
                        }
                    }
                })
                .ok()
        };

        Self {
            queue,
            dry_run,
            has_devices,
            handle,
        }
    }

    pub fn telemetry(&self, cfg: &LightsConfig) -> LightsTelemetry {
        let (lock, _) = &*self.queue;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let stealth_off =
            (!cfg.keyboard_on && !cfg.chassis_on && !cfg.power_btn_on) || cfg.brightness == 0;
        LightsTelemetry {
            available: st.snapshot_meta.available,
            keyboard_present: st.snapshot_meta.keyboard_present,
            chassis_present: st.snapshot_meta.chassis_present,
            keyboard_device: st.snapshot_meta.keyboard_device.clone(),
            chassis_device: st.snapshot_meta.chassis_device.clone(),
            mode: cfg.mode,
            color1: cfg.color1.clone(),
            color2: cfg.color2.clone(),
            brightness: cfg.brightness,
            speed: cfg.speed,
            keyboard_on: cfg.keyboard_on,
            chassis_on: cfg.chassis_on,
            power_btn_on: cfg.power_btn_on,
            stealth_off,
            managed: cfg.managed,
        }
    }

    pub fn submit(&self, cfg: LightsConfig) -> Result<String, String> {
        // Validate RGB eagerly so invalid colors fail synchronously.
        let _ = parse_rgb(&cfg.color1)?;
        if cfg.mode.uses_two_colors() {
            let _ = parse_rgb(&cfg.color2)?;
        }
        if !self.has_devices && self.dry_run {
            return Err("no AlienFX RGB HID controllers found".into());
        }
        if self.dry_run {
            return Ok(format!(
                "Dry-run: RGB {} #{} {}% (kbd={}, chassis={}, power={})",
                cfg.mode.as_str(),
                cfg.color1,
                cfg.brightness,
                cfg.keyboard_on,
                cfg.chassis_on,
                cfg.power_btn_on
            ));
        }

        let summary =
            if (!cfg.keyboard_on && !cfg.chassis_on && !cfg.power_btn_on) || cfg.brightness == 0 {
                "Lights Stealth Off".to_string()
            } else {
                format!(
                    "Lights {} #{} {}%",
                    cfg.mode.as_str(),
                    cfg.color1,
                    cfg.brightness
                )
            };

        let (lock, cv) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = Some(cfg);
        cv.notify_one();
        Ok(summary)
    }

    pub fn stop(&self) {
        let (lock, cv) = &*self.queue;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stopped = true;
        cv.notify_all();
    }
}

impl Drop for LightsWorker {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn kbd_sfeature(fd: libc::c_int, payload: &[u8]) -> Result<(), String> {
    let mut buf = build_kbd_feature_packet(payload);
    // SAFETY: `fd` is an open hidraw file descriptor and `buf` is a 64-byte writable buffer.
    let rc = unsafe { libc::ioctl(fd, HIDIOCSFEATURE_64, buf.as_mut_ptr()) };
    if rc < 0 {
        Err(format!(
            "HIDIOCSFEATURE failed: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

fn kbd_gfeature(fd: libc::c_int) {
    let mut buf = [0u8; KBD_REPORT_LEN];
    buf[0] = KBD_REPORT_ID;
    // SAFETY: `fd` is an open hidraw file descriptor and `buf` is a 64-byte writable buffer.
    unsafe {
        let _ = libc::ioctl(fd, HIDIOCGFEATURE_64, buf.as_mut_ptr());
    }
}

fn kbd_reset(fd: libc::c_int) -> Result<(), String> {
    kbd_sfeature(fd, &[0x94])?;
    let _ = kbd_sfeature(fd, &[0x93]);
    kbd_gfeature(fd);
    thread::sleep(Duration::from_millis(5));
    Ok(())
}

fn kbd_update(fd: libc::c_int) -> Result<(), String> {
    kbd_sfeature(fd, &[0x8B, 0x01, 0xFF])
}

fn kbd_solid(fd: libc::c_int, rgb: (u8, u8, u8)) -> Result<(), String> {
    // Select custom-color theme first so firmware leaves running animation.
    kbd_reset(fd)?;
    kbd_sfeature(fd, &[0x80, 0x01, 0xFE, 0x00, 0x00, 0x01, 0x01, 0x01])?;
    kbd_update(fd)?;
    thread::sleep(Duration::from_millis(20));

    kbd_reset(fd)?;
    let mut chunk = [0u8; 63];
    let mut start = 0usize;
    while start < MAX_KBD_LIGHT_ID {
        let end = (start + 15).min(MAX_KBD_LIGHT_ID);
        chunk[0] = 0x8C;
        chunk[1] = 0x02;
        chunk[2] = 0x00;
        let mut pos = 3;
        for lid in start..end {
            chunk[pos] = ((lid + 1) & 0xFF) as u8;
            chunk[pos + 1] = rgb.0;
            chunk[pos + 2] = rgb.1;
            chunk[pos + 3] = rgb.2;
            pos += 4;
        }
        kbd_sfeature(fd, &chunk[..pos])?;
        start = end;
    }
    kbd_sfeature(fd, &[0x8C, 0x13])?;
    kbd_update(fd)
}

fn kbd_brightness(fd: libc::c_int, pct: u8) -> Result<(), String> {
    let val = ((pct.min(100) as u32 * 255 + 50) / 100) as u8;
    kbd_reset(fd)?;
    kbd_sfeature(fd, &[0x83, 0x38, 0x9C, val])
}

fn apply_keyboard(
    path: &Path,
    cfg: &LightsConfig,
    c1: (u8, u8, u8),
    c2: (u8, u8, u8),
) -> Result<(), String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open {} failed: {e}", path.display()))?;
    let fd = file.as_raw_fd();

    if !cfg.keyboard_on || cfg.brightness == 0 {
        kbd_solid(fd, (0, 0, 0))?;
        kbd_brightness(fd, 0)?;
        return Ok(());
    }

    if cfg.mode.code() == 0x00 {
        kbd_solid(fd, c1)?;
    } else {
        let tempo = speed_to_tempo(cfg.speed);
        kbd_reset(fd)?;
        kbd_sfeature(
            fd,
            &[
                0x80,
                cfg.mode.code(),
                tempo,
                0x00,
                0x00,
                0x01,
                0x01,
                0x01,
                0x01,
                c1.0,
                c1.1,
                c1.2,
                c2.0,
                c2.1,
                c2.2,
            ],
        )?;
        kbd_update(fd)?;
    }
    // Brightness MUST be sent last (it issues a reset).
    kbd_brightness(fd, cfg.brightness)
}

fn chassis_write(
    file: &mut std::fs::File,
    payload: &[u8],
    mods: &[(usize, &[u8])],
) -> Result<(), String> {
    let pkt = build_chassis_packet(payload, mods);
    file.write_all(&pkt)
        .map_err(|e| format!("chassis hidraw write failed: {e}"))?;
    thread::sleep(Duration::from_millis(5));
    Ok(())
}

fn apply_chassis(path: &Path, cfg: &LightsConfig, c1: (u8, u8, u8)) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open {} failed: {e}", path.display()))?;

    let scaled = scale_rgb(c1, cfg.brightness);
    let chassis_rgb = if cfg.chassis_on && cfg.brightness > 0 {
        scaled
    } else {
        (0, 0, 0)
    };

    // Set all 19 chassis/Tron/logo LEDs (`0..=19` excluding `POWER_BUTTON_ID`) via two clean
    // AW-ELC APIv4 `0x03 0x27` packets inside a single `0x21` transaction.
    let color_packets = build_chassis_color_packets(chassis_rgb);
    chassis_write(
        &mut file,
        &[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF],
        &[(4, &[4])],
    )?;
    chassis_write(
        &mut file,
        &[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF],
        &[(4, &[1])],
    )?;
    for pkt in &color_packets {
        file.write_all(pkt)
            .map_err(|e| format!("chassis hidraw write failed: {e}"))?;
        thread::sleep(Duration::from_millis(5));
    }
    chassis_write(&mut file, &[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF], &[])?;

    // Power button across awake power states
    let pwr_rgb = if cfg.power_btn_on && cfg.brightness > 0 {
        scaled
    } else {
        (0, 0, 0)
    };
    chassis_write(&mut file, &[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF], &[])?;
    for cid in POWER_STATES {
        chassis_write(&mut file, &[0x03, 0x22], &[(4, &[4, 0, cid])])?;
        chassis_write(&mut file, &[0x03, 0x22], &[(4, &[1, 0, cid])])?;
        chassis_write(
            &mut file,
            &[0x03, 0x23, 0x01, 0x00, 0x01],
            &[(6, &[POWER_BUTTON_ID])],
        )?;
        chassis_write(
            &mut file,
            &[0x03, 0x24],
            &[(3, &[0, 0, 0xD0, 0, 0xFA, pwr_rgb.0, pwr_rgb.1, pwr_rgb.2])],
        )?;
        chassis_write(&mut file, &[0x03, 0x22], &[(4, &[2, 0, cid])])?;
    }
    chassis_write(
        &mut file,
        &[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF],
        &[(4, &[5])],
    )?;
    Ok(())
}
