//! `ai-control-hw`: ultra-fast pure Rust CLI, streamer, and microbenchmark client for `ai-controld`.

mod bench;
mod client;
mod render;

use crate::bench::run_bench;
use crate::client::{cache_snapshot, ping_daemon, send_request, stream_loop, write_stdout_line};
use crate::render::print_snapshot;
use ai_control_hardware::engine::ControlEngine;
use ai_control_hardware::hardware::SysfsRoots;
use ai_control_hardware::protocol::{
    DEFAULT_SOCKET_PATH, FanMode, LightCommand, LightMode, LightZone, MAX_TEMP_CAP_C,
    MIN_TEMP_CAP_C, OptimizeAction, Request, VERSION,
};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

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
    /// One-click UNCAP MAX WATTS (CPU MSR+MMIO max, GPU max if writable, Perf, 100°C TCC).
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

fn main() {
    let mut cli = Cli::parse();
    let cmd = cli
        .command
        .take()
        .unwrap_or(Command::Status { local: false });

    match cmd {
        Command::Ping => match ping_daemon(&cli.socket) {
            Ok(()) => {
                if cli.json || cli.pretty {
                    write_stdout_line("{\"ok\":true,\"pong\":true}");
                } else {
                    write_stdout_line("pong");
                }
            }
            Err(e) => {
                eprintln!("{e}");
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
            } else if let Ok(c) = low
                .trim_end_matches('c')
                .trim_end_matches('°')
                .parse::<u8>()
            {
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
                        eprintln!(
                            "unknown zone '{zone}' (expected: keyboard, chassis, power, all)"
                        );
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
