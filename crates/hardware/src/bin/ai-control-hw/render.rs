//! Human-readable and JSON snapshot formatting for `ai-control-hw`.

use crate::client::write_stdout_line;
use ai_control_hardware::protocol::{FanMode, Snapshot};

pub fn print_snapshot(snap: &Snapshot, json: bool, pretty: bool) {
    if pretty {
        write_stdout_line(&serde_json::to_string_pretty(snap).unwrap_or_else(|_| "{}".into()));
        return;
    }
    if json {
        write_stdout_line(&serde_json::to_string(snap).unwrap_or_else(|_| "{}".into()));
        return;
    }

    let state = if snap.daemon_connected {
        if snap.power.cpu_uncapped && snap.power.gpu_uncapped {
            "LIVE · UNCAPPED (CPU+GPU)"
        } else if snap.power.cpu_uncapped {
            "LIVE · CPU UNCAPPED"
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
    for (k, v) in &snap.faults {
        println!("  ! Fault [{k}]: {v}");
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
            "  Thermal Guard    ≤ {}°C  [{}]  {}",
            cap,
            if p.thermal_guard_active {
                "CLAMPING"
            } else {
                "ARMED"
            },
            p.thermal_guard_note.as_deref().unwrap_or("")
        );
    }
    if p.gpu_name.is_some() || p.gpu_watts_live.is_some() || p.gpu_limit_state.is_some() {
        println!(
            "  GPU              {}  {}  limit {}W (max {}W, state={})",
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
            p.gpu_limit_state.as_deref().unwrap_or("unknown"),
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
