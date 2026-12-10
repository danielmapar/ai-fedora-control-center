//! `ai-control-hw`: ultra-fast pure Rust CLI, streamer, and microbenchmark client for `ai-controld`.

use ai_control_hardware::engine::ControlEngine;
use ai_control_hardware::hardware::{Hardware, SysfsRoots};
use ai_control_hardware::lights::LightsController;
use ai_control_hardware::protocol::{
    DEFAULT_SOCKET_PATH, FanMode, LightCommand, LightMode, LightZone, OptimizeAction, Request,
    SimpleReply, Snapshot, VERSION,
};
use ai_control_hardware::sys_opt::read_sys_metrics;
use clap::{Parser, Subcommand};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "ai-control-hw",
    version = VERSION,
    about = "Instant CLI, NDJSON streamer & benchmark bridge for AI Control Center hardware"
)]
struct Cli {
    #[arg(long, global = true, env = "AI_CONTROL_SOCK", default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,

    #[arg(long, global = true)]
    json: bool,

    #[arg(long, global = true)]
    pretty: bool,

    #[arg(long, global = true)]
    cache: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print current fans, temperatures, power, AlienFX lights, and kernel responsiveness metrics.
    Status {
        #[arg(long)]
        local: bool,
    },
    /// Stream newline-delimited JSON snapshots while connected.
    Stream {
        #[arg(long, default_value_t = 500)]
        interval_ms: u64,
    },
    /// Check whether `ai-controld` responds.
    Ping,
    /// Measure real hot-path telemetry & IPC latency (microseconds P50/P95/P99 + RSS KiB).
    Bench {
        #[arg(long, default_value_t = 200)]
        iterations: usize,
    },
    /// Control ONE individual fan channel independently.
    Fan {
        index: u8,
        mode: String,
        value: Option<u32>,
        #[arg(long)]
        raw: bool,
    },
    /// Set ALL fans to raw boost 255 (100% physical overdrive).
    MaxAll,
    /// Release ALL fans back to firmware/EC auto (`boost = 0`).
    AutoAll,
    /// Set ALL fans to a uniform boost percentage (0..100).
    BoostAll {
        value: u8,
        #[arg(long)]
        raw: bool,
    },
    /// Set platform thermal profile (or "auto").
    Profile { name: String },
    /// Enforce a hard maximum temperature ceiling in °C (55..95, or "off") via RAPL + Turbo + G-Mode fans.
    TempCap { value: String },
    /// Set a power/thermal knob (`cpu_pl1_w`, `cpu_pl2_w`, `gpu_limit_w`, `cpu_governor`, `cpu_epp`, `turbo_enabled`, `hwp_dynamic_boost`, `tcc_offset_c`, `max_temp_c`).
    Power { field: String, value: String },
    /// One-click UNCAP MAX WATTS (195W CPU MSR+MMIO, 175W GPU, Perf, 100°C TCC).
    Uncap,
    /// Release all power overrides back to stock/balanced defaults.
    Stock,
    /// Passwordless kernel & storage speed optimizations (`apply|reset|trim|drop-caches|boost`).
    Optimize { action: String },
    /// Control AlienFX RGB keyboard & chassis lighting directly over HID.
    Light {
        #[command(subcommand)]
        action: LightSub,
    },
}

#[derive(Subcommand, Debug)]
enum LightSub {
    /// Set RGB hex (`#00d4ff`) or preset (`cyan`, `violet`, `crimson`, `emerald`, `mint`, `amber`, `ember`, `white`).
    #[command(alias = "color")]
    Set { color: String },
    /// Set hardware animation mode (`static|breathing|wave|pulse|mixpulse|nightrider|laser`).
    Mode {
        mode: String,
        color1: Option<String>,
        color2: Option<String>,
    },
    /// Set hardware brightness percentage (0..100).
    Brightness { percent: u8 },
    /// Set firmware animation speed (0..100, higher = faster).
    Speed { percent: u8 },
    /// Enable/disable a zone (`keyboard|chassis|power|all`) (`on|off`).
    Zone { zone: String, state: String },
    /// Stealth mode: turn all RGB zones off immediately.
    Off,
    /// Turn all RGB zones on.
    On,
}

fn cache_snapshot(snap: &Snapshot) {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    let Some(cache_dir) = base.map(|b| b.join("ai-control")) else {
        return;
    };
    if fs::create_dir_all(&cache_dir).is_err() {
        return;
    }
    let path = cache_dir.join("hardware-snapshot.json");
    let tmp = cache_dir.join("hardware-snapshot.json.tmp");
    if let Ok(bytes) = serde_json::to_vec(snap)
        && fs::write(&tmp, &bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

fn send_request(socket: &Path, req: &Request) -> Result<Snapshot, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    let timeout = match req {
        Request::Optimize {
            action: OptimizeAction::Trim | OptimizeAction::Boost,
        } => Duration::from_secs(60),
        _ => Duration::from_secs(6),
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));

    let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("socket write failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("socket read failed: {e}"))?;
    if line.trim().is_empty() {
        return Err("empty response from daemon".into());
    }
    serde_json::from_str::<Snapshot>(&line).map_err(|e| format!("invalid daemon response: {e}"))
}

fn self_rss_kib() -> u64 {
    let Ok(s) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn pct_idx(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_bench(socket: &Path, iterations: usize, json: bool, pretty: bool) {
    let iters = iterations.clamp(10, 5000);
    let mut hw = Hardware::new(SysfsRoots::default(), true);
    let proc_roots = hw.proc_roots().clone();

    // Warmup
    for _ in 0..5 {
        let g = hw.read_gpu();
        let _ = hw.read_fans();
        let _ = hw.read_temps(g.as_ref());
        let _ = hw.power_telemetry(g.as_ref(), false);
        let _ = read_sys_metrics(&proc_roots, None, None);
    }

    let mut snap_us = Vec::with_capacity(iters);
    let mut sys_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let g = hw.read_gpu();
        let _ = hw.read_fans();
        let _ = hw.read_temps(g.as_ref());
        let _ = hw.power_telemetry(g.as_ref(), false);
        let t1 = Instant::now();
        let _ = read_sys_metrics(&proc_roots, None, None);
        let t2 = Instant::now();
        snap_us.push(t2.duration_since(t0).as_micros());
        sys_us.push(t2.duration_since(t1).as_micros());
    }
    snap_us.sort_unstable();
    sys_us.sort_unstable();

    // Optional live Unix socket RTT if daemon is running
    let mut ipc_us: Vec<u128> = Vec::new();
    if let Ok(mut stream) = UnixStream::connect(socket) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::with_capacity(4096);
        for _ in 0..iters.min(200) {
            line.clear();
            let t0 = Instant::now();
            if stream.write_all(b"{\"cmd\":\"get_state\"}\n").is_err()
                || stream.flush().is_err()
                || reader.read_line(&mut line).is_err()
            {
                break;
            }
            ipc_us.push(t0.elapsed().as_micros());
        }
        ipc_us.sort_unstable();
    }

    let rss_kib = self_rss_kib();
    let result = serde_json::json!({
        "iterations": iters,
        "rss_kib": rss_kib,
        "full_snapshot_us": {
            "p50": pct_idx(&snap_us, 0.50),
            "p95": pct_idx(&snap_us, 0.95),
            "p99": pct_idx(&snap_us, 0.99),
        },
        "sys_metrics_us": {
            "p50": pct_idx(&sys_us, 0.50),
            "p95": pct_idx(&sys_us, 0.95),
            "p99": pct_idx(&sys_us, 0.99),
        },
        "daemon_ipc_rtt_us": if ipc_us.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!({
                "p50": pct_idx(&ipc_us, 0.50),
                "p95": pct_idx(&ipc_us, 0.95),
                "p99": pct_idx(&ipc_us, 0.99),
            })
        },
    });

    if pretty {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else if json {
        println!("{}", serde_json::to_string(&result).unwrap());
    } else {
        println!("AI Control Hardware Microbenchmark ({iters} iterations)");
        println!(
            "  Full hw+NVML+proc snapshot : P50 {:>5} µs   P95 {:>5} µs   P99 {:>5} µs",
            pct_idx(&snap_us, 0.50),
            pct_idx(&snap_us, 0.95),
            pct_idx(&snap_us, 0.99)
        );
        println!(
            "  Kernel sys_metrics (/proc) : P50 {:>5} µs   P95 {:>5} µs   P99 {:>5} µs",
            pct_idx(&sys_us, 0.50),
            pct_idx(&sys_us, 0.95),
            pct_idx(&sys_us, 0.99)
        );
        if !ipc_us.is_empty() {
            println!(
                "  Daemon Unix-socket RTT     : P50 {:>5} µs   P95 {:>5} µs   P99 {:>5} µs",
                pct_idx(&ipc_us, 0.50),
                pct_idx(&ipc_us, 0.95),
                pct_idx(&ipc_us, 0.99)
            );
        }
        println!("  Process VmRSS              : {} KiB ({:.2} MiB)", rss_kib, rss_kib as f64 / 1024.0);
    }
}

fn print_snapshot(snap: &Snapshot, json: bool, pretty: bool) {
    if pretty {
        println!("{}", serde_json::to_string_pretty(snap).unwrap_or_else(|_| "{}".into()));
        return;
    }
    if json {
        println!("{}", serde_json::to_string(snap).unwrap_or_else(|_| "{}".into()));
        return;
    }

    let state = if snap.daemon_connected {
        if snap.power.uncapped {
            "LIVE · UNCAPPED"
        } else {
            "LIVE"
        }
    } else {
        "READ-ONLY (daemon stopped)"
    };
    println!("AI Control Center HW v{}  [{}]  {}", snap.version, state, snap.model);
    if let Some(ref note) = snap.last_action_note {
        println!("  ✓ {note}");
    }
    if let Some(ref e) = snap.error {
        println!("  ! {e}");
    }
    for c in &snap.conflicts {
        println!("  ! Conflict: {c}");
    }

    println!("\nFans (independent channels)");
    for f in &snap.fans {
        let mode_detail = match f.mode {
            FanMode::Auto => "auto".to_string(),
            FanMode::Max => "MAX (255)".to_string(),
            FanMode::Boost => format!("boost {}% (raw {})", f.boost_pct, f.target_boost_raw),
            FanMode::Rpm => {
                let mut s = format!("target {} RPM", f.target_rpm);
                if f.ec_floor_active {
                    s.push_str(" [EC floor]");
                } else if f.at_physical_max {
                    s.push_str(" [phys max]");
                }
                s
            }
        };
        println!(
            "  [{}] {:<12} {:>5} RPM  (peak {:>4})  boost {:>3}% ({:>3}/255)  mode: {}",
            f.index, f.label, f.rpm, f.observed_max_rpm, f.boost_pct, f.boost_raw, mode_detail
        );
    }

    println!("\nPower & Thermals");
    let p = &snap.power;
    println!(
        "  Profile          {}  |  CPU {}  MSR {}/{}W  MMIO {}/{}W (max {}W)",
        p.profile.as_deref().unwrap_or("–"),
        p.cpu_watts_live
            .map(|w| format!("{w:.1}W"))
            .unwrap_or_else(|| "–".into()),
        p.cpu_pl1_w.map(|w| w.to_string()).unwrap_or_else(|| "–".into()),
        p.cpu_pl2_w.map(|w| w.to_string()).unwrap_or_else(|| "–".into()),
        p.cpu_mmio_pl1_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_mmio_pl2_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_pl_max_w
    );
    println!(
        "  CPU Tuning       gov={}  epp={}  turbo={}  hwp={}  TCC={}°C  G-Mode={}",
        p.cpu_governor.as_deref().unwrap_or("–"),
        p.cpu_epp.as_deref().unwrap_or("–"),
        p.turbo_enabled
            .map(|b| if b { "ON" } else { "OFF" })
            .unwrap_or("–"),
        p.hwp_dynamic_boost
            .map(|b| if b { "ON" } else { "OFF" })
            .unwrap_or("–"),
        p.tcc_ceiling_c
            .map(|c| c.to_string())
            .unwrap_or_else(|| "–".into()),
        if p.gmode_active {
            "ACTIVE"
        } else if p.gmode_ready {
            "ready"
        } else {
            "off (run sudo ./install.sh --daemon)"
        },
    );
    if let Some(cap) = p.max_temp_c {
        println!(
            "  Thermal Guard    <= {}°C  [{}]  {}",
            cap,
            if p.thermal_guard_active { "CLAMPING" } else { "ARMED" },
            p.thermal_guard_note.as_deref().unwrap_or("")
        );
    }
    if p.gpu_name.is_some() || p.gpu_watts_live.is_some() {
        println!(
            "  GPU              {}  {}  limit {}W (max {}W)",
            p.gpu_name.as_deref().unwrap_or("NVIDIA"),
            p.gpu_watts_live
                .map(|w| format!("{w:.1}W"))
                .unwrap_or_else(|| "–".into()),
            p.gpu_limit_w
                .map(|w| w.to_string())
                .unwrap_or_else(|| "–".into()),
            p.gpu_max_w
                .map(|w| w.to_string())
                .unwrap_or_else(|| "–".into()),
        );
    }

    let l = &snap.lights;
    println!("\nAlienFX RGB Lights");
    println!(
        "  Controllers      keyboard={}  chassis={}",
        l.keyboard_device.as_deref().unwrap_or("none"),
        l.chassis_device.as_deref().unwrap_or("none")
    );
    println!(
        "  State            mode={}  color=#{}  brightness={}%  zones=[kbd:{}, chassis:{}, pwr:{}]",
        l.mode.as_str(),
        l.color1,
        l.brightness,
        if l.keyboard_on { "ON" } else { "off" },
        if l.chassis_on { "ON" } else { "off" },
        if l.power_btn_on { "ON" } else { "off" }
    );

    let m = &snap.sys_metrics;
    println!("\nSystem Speed & Memory");
    println!(
        "  RAM              {:.1} / {:.1} GiB used  ({:.1} GiB cached)  |  ZRAM {:.1}/{:.1} MiB ({:.2}x)",
        m.mem_used_mib as f64 / 1024.0,
        m.mem_total_mib as f64 / 1024.0,
        m.mem_cached_mib as f64 / 1024.0,
        m.zram_compr_mib,
        m.zram_orig_mib,
        m.zram_ratio
    );
    println!(
        "  PSI Stalls 10s   CPU {:.2}%  MEM {:.2}%  IO {:.2}%  |  Speed Tuned: {}",
        m.psi_cpu_some_avg10.unwrap_or(0.0),
        m.psi_mem_some_avg10.unwrap_or(0.0),
        m.psi_io_some_avg10.unwrap_or(0.0),
        if m.speed_optimized { "YES" } else { "NO" }
    );
}

fn stream_from_daemon(mut stream: UnixStream, interval_ms: u64, write_cache: bool) -> i32 {
    let req = Request::Subscribe {
        interval_ms: Some(interval_ms),
    };
    let mut payload = match serde_json::to_string(&req) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    payload.push('\n');
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return 1;
    }

    let reader = BufReader::new(stream);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut cached_once = false;
    let mut frame_count: u64 = 0;

    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        if writeln!(out, "{line}").is_err() || out.flush().is_err() {
            break;
        }
        frame_count += 1;
        if write_cache
            && (!cached_once || frame_count.is_multiple_of(4))
            && let Ok(snap) = serde_json::from_str::<Snapshot>(&line)
        {
            cache_snapshot(&snap);
            cached_once = true;
        }
    }
    0
}

fn stream_loop(socket: &Path, interval_ms: u64, write_cache: bool) -> i32 {
    if let Ok(stream) = UnixStream::connect(socket) {
        return stream_from_daemon(stream, interval_ms, write_cache);
    }

    // Daemon not running yet: continuously stream local read-only telemetry reusing
    // a single cached Hardware + LightsController instance, and automatically upgrade
    // to live daemon IPC if `ai-controld` comes online while the popover is open.
    let roots = SysfsRoots::default();
    let mut hw = Hardware::new(roots.clone(), true);
    let lights_ctrl = LightsController::new(roots.hid_roots, true);
    let tick = Duration::from_millis(interval_ms.clamp(250, 5000));
    let stdout = std::io::stdout();
    let mut frame_count: u64 = 0;

    loop {
        if frame_count > 0 && frame_count.is_multiple_of(3)
            && let Ok(stream) = UnixStream::connect(socket)
        {
            return stream_from_daemon(stream, interval_ms, write_cache);
        }
        let t0 = Instant::now();
        let snap = ControlEngine::local_readonly_snapshot_with(&mut hw, &lights_ctrl);
        let line = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
        {
            let mut out = stdout.lock();
            if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                return 0;
            }
        }
        if write_cache && (frame_count == 0 || frame_count.is_multiple_of(4)) {
            cache_snapshot(&snap);
        }
        frame_count += 1;
        if let Some(rem) = tick.checked_sub(t0.elapsed()) {
            std::thread::sleep(rem);
        }
    }
}

fn main() {
    let mut cli = Cli::parse();
    let cmd = cli.command.take().unwrap_or(Command::Status { local: false });

    match cmd {
        Command::Ping => match UnixStream::connect(&cli.socket) {
            Ok(mut s) => {
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = s.write_all(b"{\"cmd\":\"ping\"}\n");
                let _ = s.flush();
                let mut buf = String::new();
                let mut r = BufReader::new(s);
                if r.read_line(&mut buf).is_ok()
                    && let Ok(rep) = serde_json::from_str::<SimpleReply>(&buf)
                    && rep.ok
                {
                    if cli.json || cli.pretty {
                        println!("{{\"ok\":true,\"pong\":true}}");
                    } else {
                        println!("pong");
                    }
                    return;
                }
                eprintln!("daemon did not reply to ping");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("daemon unreachable at {}: {e}", cli.socket.display());
                std::process::exit(1);
            }
        },
        Command::Bench { iterations } => run_bench(&cli.socket, iterations, cli.json, cli.pretty),
        Command::Status { local } => {
            let snap = if local {
                ControlEngine::local_readonly_snapshot(SysfsRoots::default())
            } else {
                send_request(&cli.socket, &Request::GetState)
                    .unwrap_or_else(|_| ControlEngine::local_readonly_snapshot(SysfsRoots::default()))
            };
            if cli.cache {
                cache_snapshot(&snap);
            }
            print_snapshot(&snap, cli.json, cli.pretty);
        }
        Command::Stream { interval_ms } => {
            std::process::exit(stream_loop(&cli.socket, interval_ms, cli.cache));
        }
        Command::Fan {
            index,
            mode,
            value,
            raw,
        } => {
            let Some(m) = FanMode::parse_str(&mode) else {
                eprintln!("unknown fan mode '{mode}' (expected: auto, boost, rpm, max)");
                std::process::exit(2);
            };
            let req = match m {
                FanMode::Auto | FanMode::Max => Request::SetFan {
                    fan: index,
                    mode: m,
                    boost_raw: None,
                    boost_pct: None,
                    target_rpm: None,
                },
                FanMode::Boost => {
                    let v = value.unwrap_or(50);
                    Request::SetFan {
                        fan: index,
                        mode: m,
                        boost_raw: if raw { Some(v.min(255) as u8) } else { None },
                        boost_pct: if raw { None } else { Some(v.min(100) as u8) },
                        target_rpm: None,
                    }
                }
                FanMode::Rpm => Request::SetFan {
                    fan: index,
                    mode: m,
                    boost_raw: None,
                    boost_pct: None,
                    target_rpm: Some(value.unwrap_or(4000)),
                },
            };
            run_mutation(&cli, req);
        }
        Command::MaxAll => run_mutation(
            &cli,
            Request::SetAllFans {
                mode: FanMode::Max,
                boost_raw: None,
                boost_pct: None,
                target_rpm: None,
            },
        ),
        Command::AutoAll => run_mutation(
            &cli,
            Request::SetAllFans {
                mode: FanMode::Auto,
                boost_raw: None,
                boost_pct: None,
                target_rpm: None,
            },
        ),
        Command::BoostAll { value, raw } => run_mutation(
            &cli,
            Request::SetAllFans {
                mode: FanMode::Boost,
                boost_raw: if raw { Some(value) } else { None },
                boost_pct: if raw { None } else { Some(value.min(100)) },
                target_rpm: None,
            },
        ),
        Command::Profile { name } => {
            let p = if name.eq_ignore_ascii_case("auto") {
                None
            } else {
                Some(name)
            };
            run_mutation(&cli, Request::SetProfile { profile: p });
        }
        Command::TempCap { value } => {
            let low = value.trim().to_ascii_lowercase();
            let cap = if matches!(low.as_str(), "off" | "none" | "auto" | "disable" | "0") {
                None
            } else if let Ok(c) = low.trim_end_matches('c').trim_end_matches('°').parse::<u8>() {
                Some(c.clamp(55, 95))
            } else {
                eprintln!("invalid temp-cap '{value}' (expected 55..95 or 'off')");
                std::process::exit(2);
            };
            run_mutation(&cli, Request::SetTempCap { max_temp_c: cap });
        }
        Command::Power { field, value } => {
            let jval = if value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("null") {
                serde_json::Value::Null
            } else if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on") {
                serde_json::Value::Bool(true)
            } else if value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("off") {
                serde_json::Value::Bool(false)
            } else if let Ok(n) = value.parse::<u64>() {
                serde_json::Value::Number(n.into())
            } else {
                serde_json::Value::String(value)
            };
            run_mutation(&cli, Request::SetPowerField { field, value: jval });
        }
        Command::Uncap => run_mutation(&cli, Request::UncapMaxWatts),
        Command::Stock => run_mutation(&cli, Request::ResetPowerStock),
        Command::Optimize { action } => {
            let Some(act) = OptimizeAction::parse_str(&action) else {
                eprintln!(
                    "unknown optimize action '{action}' (expected: apply, reset, trim, drop-caches, boost)"
                );
                std::process::exit(2);
            };
            run_mutation(&cli, Request::Optimize { action: act });
        }
        Command::Light { action } => {
            let cmd = match action {
                LightSub::Set { color } => LightCommand::SetColor { color },
                LightSub::Mode {
                    mode,
                    color1,
                    color2,
                } => {
                    let Some(m) = LightMode::parse_str(&mode) else {
                        eprintln!(
                            "unknown lighting mode '{mode}' (expected: static, breathing, wave, pulse, mixpulse, nightrider, laser)"
                        );
                        std::process::exit(2);
                    };
                    LightCommand::SetMode {
                        mode: m,
                        color1,
                        color2,
                    }
                }
                LightSub::Brightness { percent } => LightCommand::SetBrightness {
                    brightness: percent.min(100),
                },
                LightSub::Speed { percent } => LightCommand::SetSpeed {
                    speed: percent.min(100),
                },
                LightSub::Zone { zone, state } => {
                    let Some(z) = LightZone::parse_str(&zone) else {
                        eprintln!("unknown zone '{zone}' (expected: keyboard, chassis, power, all)");
                        std::process::exit(2);
                    };
                    let on = matches!(
                        state.trim().to_ascii_lowercase().as_str(),
                        "on" | "1" | "true" | "yes"
                    );
                    LightCommand::SetZone { zone: z, on }
                }
                LightSub::Off => LightCommand::StealthOff,
                LightSub::On => LightCommand::AllOn,
            };
            run_mutation(&cli, Request::Light { action: cmd });
        }
    }
}

fn run_mutation(cli: &Cli, req: Request) {
    match send_request(&cli.socket, &req) {
        Ok(snap) => {
            if cli.cache {
                cache_snapshot(&snap);
            }
            print_snapshot(&snap, cli.json, cli.pretty);
            if !snap.ok {
                std::process::exit(1);
            }
        }
        Err(e) => {
            if cli.json || cli.pretty {
                println!("{}", serde_json::json!({ "ok": false, "error": e }));
            } else {
                eprintln!("error: {e}");
            }
            std::process::exit(1);
        }
    }
}
