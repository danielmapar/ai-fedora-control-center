//! Hot-path telemetry & Unix socket IPC microbenchmark for `ai-control-hw bench`.

use crate::client::{MAX_RESPONSE_BYTES, read_bounded_line, write_stdout_line};
use ai_control_hardware::hardware::{Hardware, SysfsRoots};
use ai_control_hardware::sys_opt::SysMetricsCache;
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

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

pub fn run_bench(socket: &Path, iterations: usize, breakdown: bool, json: bool, pretty: bool) {
    let iters = iterations.clamp(10, 5000);
    let mut hw = Hardware::new(SysfsRoots::default(), true);
    let mut sys_cache = SysMetricsCache::new(hw.proc_roots().clone());

    for _ in 0..5 {
        hw.begin_tick();
        let g = hw.read_gpu();
        let _ = hw.read_fans();
        let _ = hw.read_temps(g.as_ref());
        let _ = hw.power_telemetry(g.as_ref(), false);
        let _ = sys_cache.read(None, None);
    }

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

    let mut ipc_get_us: Vec<u128> = Vec::new();
    let mut ipc_ping_us: Vec<u128> = Vec::new();
    let mut ipc_errors: usize = 0;
    if let Ok(mut stream) = UnixStream::connect(socket) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        if let Ok(clone) = stream.try_clone() {
            let mut reader = BufReader::new(clone);
            let ipc_iters = iters.min(500);

            for _ in 0..ipc_iters {
                let t0 = Instant::now();
                if stream.write_all(b"{\"cmd\":\"get_state\"}\n").is_err()
                    || stream.flush().is_err()
                {
                    ipc_errors += 1;
                    break;
                }
                match read_bounded_line(&mut reader, MAX_RESPONSE_BYTES) {
                    Ok(Some(line)) if line.len() > 2 && line.trim_start().starts_with('{') => {
                        ipc_get_us.push(t0.elapsed().as_micros());
                    }
                    _ => {
                        ipc_errors += 1;
                        break;
                    }
                }
            }

            for _ in 0..ipc_iters {
                let t0 = Instant::now();
                if stream.write_all(b"{\"cmd\":\"ping\"}\n").is_err() || stream.flush().is_err() {
                    ipc_errors += 1;
                    break;
                }
                match read_bounded_line(&mut reader, MAX_RESPONSE_BYTES) {
                    Ok(Some(line)) if line.contains("\"pong\":true") => {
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
