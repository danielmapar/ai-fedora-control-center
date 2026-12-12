//! `ai-control-hw`: ultra-fast pure Rust CLI, streamer, and microbenchmark client for `ai-controld`.

use ai_control_hardware::engine::ControlEngine;
use ai_control_hardware::hardware::{Hardware, SysfsRoots};
use ai_control_hardware::lights::LightsController;
use ai_control_hardware::protocol::{
    DEFAULT_SOCKET_PATH, FanMode, LightCommand, LightMode, LightZone, MAX_TEMP_CAP_C,
    MIN_TEMP_CAP_C, OptimizeAction, Request, SimpleReply, Snapshot, VERSION,
};
use ai_control_hardware::sys_opt::SysMetricsCache;
use clap::{Parser, Subcommand};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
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
    /// Measure real hot-path telemetry & IPC latency (microseconds P50/P95/P99 + daemon RSS).
    Bench {
        #[arg(long, default_value_t = 200)]
        iterations: usize,
        /// Show per-sensor-family latency breakdown (coretemp/RAPL, fans, NVML, slow SMM/DDV).
        #[arg(long)]
        breakdown: bool,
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
    /// Enforce a boot-safe maximum temperature ceiling in °C (60..95, or "off") with non-starving power floors.
    TempCap { value: String },
    /// Set a power/thermal knob (`cpu_pl1_w`, `cpu_pl2_w`, `gpu_limit_w`, `cpu_governor`, `cpu_epp`, `turbo_enabled`, `hwp_dynamic_boost`, `tcc_offset_c`, `max_temp_c`).
    Power { field: String, value: String },
    /// One-click UNCAP MAX WATTS (195W CPU MSR+MMIO, 175W GPU, Perf, 100°C TCC).
    Uncap,
    /// Release all power overrides back to stock/balanced defaults (preserving Max Temp Guard).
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

fn write_stdout_line(s: &str) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if let Err(e) = writeln!(out, "{s}") {
        if e.kind() == ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
    }
}

fn cache_snapshot(snap: &Snapshot) {
    if !snap.ok {
        return;
    }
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
        } => Duration::from_secs(15),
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

fn read_vmrss_kib(status_path: &Path) -> Option<u64> {
    let s = fs::read_to_string(status_path).ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn find_daemon_rss_kib() -> Option<(u32, u64)> {
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = fs::read_to_string(comm_path)
            && comm.trim() == "ai-controld"
            && let Some(rss) = read_vmrss_kib(&entry.path().join("status"))
        {
            return Some((pid, rss));
        }
    }
    None
}

fn pct_idx(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_bench(socket: &Path, iterations: usize, breakdown: bool, json: bool, pretty: bool) {
    let iters = iterations.clamp(10, 5000);
    let mut hw = Hardware::new(SysfsRoots::default(), true);
    let mut sys_cache = SysMetricsCache::new(hw.proc_roots().clone());

    // Warmup tiered caches
    for _ in 0..5 {
        hw.begin_tick();
        let g = hw.read_gpu();
        let _ = hw.read_fans();
        let _ = hw.read_temps(g.as_ref());
        let _ = hw.power_telemetry(g.as_ref(), false);
        let _ = sys_cache.read(None, None);
    }

    // 1. Daemon hot-path tick (tiered fast sensors + cached slow + pread sys_metrics)
    let mut snap_us = Vec::with_capacity(iters);
    let mut sys_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        hw.begin_tick();
        let g = hw.read_gpu();
        let _ = hw.read_fans();
        let _ = hw.read_temps(g.as_ref());
        let _ = hw.power_telemetry(g.as_ref(), false);
        let t1 = Instant::now();
        let _ = sys_cache.read(None, None);
        let t2 = Instant::now();
        snap_us.push(t2.duration_since(t0).as_micros());
        sys_us.push(t2.duration_since(t1).as_micros());
    }
    snap_us.sort_unstable();
    sys_us.sort_unstable();

    // 2. Optional per-sensor-family breakdown
    let mut fast_core_us = Vec::new();
    let mut fans_us = Vec::new();
    let mut nvml_us = Vec::new();
    let mut slow_temps_us = Vec::new();
    if breakdown {
        let sub_iters = iters.min(100);
        for _ in 0..sub_iters {
            let t0 = Instant::now();
            let _ = hw.cpu_temp_and_crit_live();
            let _ = hw.sample_cpu_watts();
            fast_core_us.push(t0.elapsed().as_micros());

            let t1 = Instant::now();
            let _ = hw.read_fans_live();
            fans_us.push(t1.elapsed().as_micros());

            let t2 = Instant::now();
            let _ = hw.read_gpu_live();
            nvml_us.push(t2.elapsed().as_micros());
        }
        for _ in 0..iters.min(20) {
            let t3 = Instant::now();
            let _ = hw.read_slow_temps_live();
            slow_temps_us.push(t3.elapsed().as_micros());
        }
        fast_core_us.sort_unstable();
        fans_us.sort_unstable();
        nvml_us.sort_unstable();
        slow_temps_us.sort_unstable();
    }

    // 3. Live Unix socket IPC RTT (verifying non-empty valid JSON replies!)
    let mut ipc_get_us: Vec<u128> = Vec::new();
    let mut ipc_ping_us: Vec<u128> = Vec::new();
    let mut ipc_errors: usize = 0;
    if let Ok(mut stream) = UnixStream::connect(socket) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        if let Ok(clone) = stream.try_clone() {
            let mut reader = BufReader::new(clone);
            let mut line = String::with_capacity(8192);
            let ipc_iters = iters.min(500);

            for _ in 0..ipc_iters {
                line.clear();
                let t0 = Instant::now();
                if stream.write_all(b"{\"cmd\":\"get_state\"}\n").is_err()
                    || stream.flush().is_err()
                {
                    ipc_errors += 1;
                    break;
                }
                match reader.read_line(&mut line) {
                    Ok(n) if n > 2 && line.trim_start().starts_with('{') => {
                        ipc_get_us.push(t0.elapsed().as_micros());
                    }
                    _ => {
                        ipc_errors += 1;
                        break;
                    }
                }
            }

            for _ in 0..ipc_iters {
                line.clear();
                let t0 = Instant::now();
                if stream.write_all(b"{\"cmd\":\"ping\"}\n").is_err() || stream.flush().is_err() {
                    ipc_errors += 1;
                    break;
                }
                match reader.read_line(&mut line) {
                    Ok(n) if n > 2 && line.contains("\"pong\":true") => {
                        ipc_ping_us.push(t0.elapsed().as_micros());
                    }
                    _ => {
                        ipc_errors += 1;
                        break;
                    }
                }
            }
        }
        ipc_get_us.sort_unstable();
        ipc_ping_us.sort_unstable();
    }

    let self_rss_kib = read_vmrss_kib(Path::new("/proc/self/status")).unwrap_or(0);
    let daemon_info = find_daemon_rss_kib();

    let stats_json = |v: &[u128]| -> serde_json::Value {
        if v.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!({
                "samples": v.len(),
                "p50": pct_idx(v, 0.50),
                "p95": pct_idx(v, 0.95),
                "p99": pct_idx(v, 0.99),
            })
        }
    };

    let mut result = serde_json::json!({
        "iterations": iters,
        "cli_rss_kib": self_rss_kib,
        "daemon_pid": daemon_info.map(|(p, _)| p),
        "daemon_rss_kib": daemon_info.map(|(_, r)| r),
        "full_snapshot_us": stats_json(&snap_us),
        "sys_metrics_us": stats_json(&sys_us),
        "daemon_ipc_rtt_us": stats_json(&ipc_get_us),
        "daemon_ping_rtt_us": stats_json(&ipc_ping_us),
        "ipc_errors": ipc_errors,
    });
    if breakdown {
        result["breakdown_us"] = serde_json::json!({
            "coretemp_rapl": stats_json(&fast_core_us),
            "alienware_fans": stats_json(&fans_us),
            "nvml_gpu": stats_json(&nvml_us),
            "slow_board_sensors": stats_json(&slow_temps_us),
        });
    }

    if pretty {
        write_stdout_line(&serde_json::to_string_pretty(&result).unwrap());
    } else if json {
        write_stdout_line(&serde_json::to_string(&result).unwrap());
    } else {
        println!("AI Control Hardware Microbenchmark ({iters} iterations)");
        println!(
            "  Tiered hw+NVML+proc tick   : P50 {:>6} µs   P95 {:>6} µs   P99 {:>6} µs",
            pct_idx(&snap_us, 0.50),
            pct_idx(&snap_us, 0.95),
            pct_idx(&snap_us, 0.99)
        );
        println!(
            "  Kernel sys_metrics (pread) : P50 {:>6} µs   P95 {:>6} µs   P99 {:>6} µs",
            pct_idx(&sys_us, 0.50),
            pct_idx(&sys_us, 0.95),
            pct_idx(&sys_us, 0.99)
        );
        if breakdown {
            println!(
                "    ├─ coretemp + RAPL       : P50 {:>6} µs   P95 {:>6} µs",
                pct_idx(&fast_core_us, 0.50),
                pct_idx(&fast_core_us, 0.95)
            );
            println!(
                "    ├─ alienware_wmi fans    : P50 {:>6} µs   P95 {:>6} µs",
                pct_idx(&fans_us, 0.50),
                pct_idx(&fans_us, 0.95)
            );
            println!(
                "    ├─ NVML GPU live         : P50 {:>6} µs   P95 {:>6} µs",
                pct_idx(&nvml_us, 0.50),
                pct_idx(&nvml_us, 0.95)
            );
            println!(
                "    └─ slow SMM/DDV/NVMe(5s) : P50 {:>6} µs   P95 {:>6} µs",
                pct_idx(&slow_temps_us, 0.50),
                pct_idx(&slow_temps_us, 0.95)
            );
        }
        if !ipc_get_us.is_empty() {
            println!(
                "  Daemon IPC get_state RTT   : P50 {:>6} µs   P95 {:>6} µs   P99 {:>6} µs  ({} ok)",
                pct_idx(&ipc_get_us, 0.50),
                pct_idx(&ipc_get_us, 0.95),
                pct_idx(&ipc_get_us, 0.99),
                ipc_get_us.len()
            );
        }
        if !ipc_ping_us.is_empty() {
            println!(
                "  Daemon IPC ping RTT        : P50 {:>6} µs   P95 {:>6} µs   P99 {:>6} µs",
                pct_idx(&ipc_ping_us, 0.50),
                pct_idx(&ipc_ping_us, 0.95),
                pct_idx(&ipc_ping_us, 0.99)
            );
        }
        if ipc_errors > 0 {
            println!("  IPC Errors                 : {ipc_errors}");
        }
        if let Some((pid, rss)) = daemon_info {
            println!(
                "  Daemon ai-controld VmRSS   : {} KiB ({:.2} MiB, pid {})",
                rss,
                rss as f64 / 1024.0,
                pid
            );
        }
        println!(
            "  CLI Process VmRSS          : {} KiB ({:.2} MiB)",
            self_rss_kib,
            self_rss_kib as f64 / 1024.0
        );
    }
}

fn print_snapshot(snap: &Snapshot, json: bool, pretty: bool) {
    if pretty {
        write_stdout_line(&serde_json::to_string_pretty(snap).unwrap_or_else(|_| "{}".into()));
        return;
    }
    if json {
        write_stdout_line(&serde_json::to_string(snap).unwrap_or_else(|_| "{}".into()));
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
    println!(
        "AI Control Center HW v{}  [{}]  {}",
        snap.version, state, snap.model
    );
    if let Some(ref note) = snap.last_action_note {
        println!("  ✓ {note}");
    }
    if let Some(ref e) = snap.error {
        println!("  ! {e}");
    }
    if let Some(ref pe) = snap.persist_error {
        println!("  ! Persist error: {pe}");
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
        p.cpu_pl1_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_pl2_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_mmio_pl1_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_mmio_pl2_w
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".into()),
        p.cpu_pl_max_w
    );
    println!(
        "  CPU Tuning       gov={}  epp={}  turbo={}  hwp={}  TCC={}°C({})  G-Mode={}",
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
        if p.tcc_writable { "rw" } else { "locked" },
        if p.gmode_active {
            "ACTIVE"
        } else if p.gmode_ready {
            "ready"
        } else {
            "standard (WMAX boost)"
        },
    );
    if let Some(cap) = p.max_temp_c {
        println!(
            "  Thermal Guard    <= {}°C  [{}]  {}",
            cap,
            if p.thermal_guard_active {
                "CLAMPING"
            } else {
                "ARMED"
            },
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

    let roots = SysfsRoots::default();
    let mut hw = Hardware::new(roots.clone(), true);
    let lights_ctrl = LightsController::new(roots.hid_roots, true);
    let tick = Duration::from_millis(interval_ms.clamp(250, 5000));
    let stdout = std::io::stdout();
    let mut frame_count: u64 = 0;

    loop {
        if frame_count > 0
            && frame_count.is_multiple_of(3)
            && let Ok(stream) = UnixStream::connect(socket)
        {
            return stream_from_daemon(stream, interval_ms, write_cache);
        }
        let t0 = Instant::now();
        hw.begin_tick();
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
    let cmd = cli
        .command
        .take()
        .unwrap_or(Command::Status { local: false });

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
                        write_stdout_line("{\"ok\":true,\"pong\":true}");
                    } else {
                        write_stdout_line("pong");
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
        Command::Bench {
            iterations,
            breakdown,
        } => run_bench(&cli.socket, iterations, breakdown, cli.json, cli.pretty),
        Command::Status { local } => {
            let snap = if local {
                ControlEngine::local_readonly_snapshot(SysfsRoots::default())
            } else {
                send_request(&cli.socket, &Request::GetState).unwrap_or_else(|_| {
                    ControlEngine::local_readonly_snapshot(SysfsRoots::default())
                })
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
                if !(MIN_TEMP_CAP_C..=MAX_TEMP_CAP_C).contains(&c) {
                    eprintln!(
                        "unsafe temp-cap '{value}' (allowed range is {MIN_TEMP_CAP_C}..={MAX_TEMP_CAP_C}°C or 'off')"
                    );
                    std::process::exit(2);
                }
                Some(c)
            } else {
                eprintln!(
                    "invalid temp-cap '{value}' (expected {MIN_TEMP_CAP_C}..={MAX_TEMP_CAP_C} or 'off')"
                );
                std::process::exit(2);
            };
            run_mutation(&cli, Request::SetTempCap { max_temp_c: cap });
        }
        Command::Power { field, value } => {
            let is_bool_field = matches!(field.as_str(), "turbo_enabled" | "hwp_dynamic_boost");
            let jval = if value.eq_ignore_ascii_case("auto")
                || value.eq_ignore_ascii_case("null")
                || (field == "max_temp_c"
                    && (value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none")))
            {
                serde_json::Value::Null
            } else if is_bool_field
                && (value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on"))
            {
                serde_json::Value::Bool(true)
            } else if is_bool_field
                && (value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("off"))
            {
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
                write_stdout_line(&serde_json::json!({ "ok": false, "error": e }).to_string());
            } else {
                eprintln!("error: {e}");
            }
            std::process::exit(1);
        }
    }
}
