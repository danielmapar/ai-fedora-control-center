//! Comprehensive unit, integration, security, safety, and IPC latency tests proving
//! every Round 2 hardening & performance fix (`AC-SEC-2/3/4/6/9`, `AC-SPD-1/2/3`, `AC-UI-4`,
//! `F-4-1`, `F-4-2`, `F-4-3`, and 20-zone AW-ELC lighting + clean `LightsWorker` drop).

use super::{TempFixture, write};
use crate::config::ConfigStore;
use crate::engine::ControlEngine;
use crate::hardware::{
    GpuBackend, GpuBackendFactory, Hardware, NvmlWorkerConfig, PendingGpuOpKind,
};
use crate::lights::{CHASSIS_LED_IDS, LightsWorker, build_chassis_color_packets};
use crate::nvml::{NvmlSnapshot, PowerSetOutcome};
use crate::protocol::{FanMode, OptimizeAction, Request};
use crate::server::{
    MAX_CLIENTS, MAX_SUBSCRIBERS, SocketServer, is_peer_authorized, resolve_group_gid,
};
use crate::sys_opt::run_command_with_timeout;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn wake_and_stop(eng: &ControlEngine, server: &SocketServer) {
    eng.stop();
    let byte: u8 = 1;
    // SAFETY: valid non-blocking wake pipe fd owned by `server`.
    unsafe {
        let _ = libc::write(
            server.wake_fd(),
            &byte as *const u8 as *const libc::c_void,
            1,
        );
    }
}

// ---------------------------------------------------------------------------
// 1. AC-SEC-2: Socket TOCTOU, dangling symlink, SO_PEERCRED, getgrnam_r, config 0600
// ---------------------------------------------------------------------------

#[test]
fn socket_bind_mode_0660_dangling_symlink_peercred_and_config_0600() {
    let fx = TempFixture::new("sec2_socket_and_cfg");
    fs::create_dir_all(fx.socket_path.parent().unwrap()).unwrap();

    // Plant a dangling symlink at socket_path pointing to a nonexistent external path.
    let outside = fx.root.join("outside_never_created");
    symlink(&outside, &fx.socket_path).unwrap();
    assert!(
        fs::symlink_metadata(&fx.socket_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Bind must safely unlink the dangling symlink without following it or creating `outside`.
    let server = SocketServer::bind(&fx.socket_path, None).unwrap();
    assert!(
        !outside.exists(),
        "dangling symlink target must never be created"
    );
    let meta = fs::symlink_metadata(&fx.socket_path).unwrap();
    assert!(!meta.file_type().is_symlink());
    let mode = meta.permissions().mode() & 0o777;
    assert_eq!(mode, 0o660, "socket must be mode 0660, got {:o}", mode);
    assert_eq!(mode & 0o007, 0, "socket must never be world-accessible");
    drop(server);

    // Thread-safe getgrnam_r checks.
    assert_eq!(resolve_group_gid("root").unwrap(), 0);
    assert!(resolve_group_gid("nonexistent_ai_ctrl_group_xyz").is_err());

    // SO_PEERCRED authorization matrix.
    // Root server requiring wheel (gid 10):
    assert!(is_peer_authorized(0, 0, &[], 0, Some(10))); // root peer allowed
    assert!(is_peer_authorized(1000, 10, &[], 0, Some(10))); // primary gid matches
    assert!(is_peer_authorized(1000, 1000, &[4, 10, 99], 0, Some(10))); // supp gid matches
    assert!(!is_peer_authorized(1000, 1000, &[4, 99], 0, Some(10))); // unauthorized user denied
    assert!(!is_peer_authorized(1000, 1000, &[], 0, None)); // root server w/o group denies non-root
    // Non-root server (e.g. unit test / dev run) allows same euid:
    assert!(is_peer_authorized(1000, 1000, &[], 1000, Some(10)));
    assert!(!is_peer_authorized(1001, 1001, &[], 1000, Some(10)));

    // ConfigStore saves with strict mode 0600 and zero leftover temp files.
    let mut store = ConfigStore::load(&fx.config_path);
    store.data.speed_optimized = true;
    store.save().unwrap();
    let cfg_mode = fs::metadata(&fx.config_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(cfg_mode, 0o600, "config.json must be mode 0600");
    let has_tmp = fs::read_dir(fx.config_path.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
    assert!(!has_tmp);
}

// ---------------------------------------------------------------------------
// 2. AC-SEC-2: Boot-default persistence failure, corrupt preservation, TCC restore, aggregated errors
// ---------------------------------------------------------------------------

#[test]
fn boot_defaults_write_failure_and_corrupt_file_block_overrides_and_preserve_evidence() {
    // Part A: Unwritable boot_defaults directory prevents hardware overrides!
    {
        let fx = TempFixture::new("boot_defaults_ro_dir");
        let ro_dir = fx.root.join("ro_run");
        fs::create_dir_all(&ro_dir).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let mut sysfs = fx.sysfs.clone();
        sysfs.boot_defaults_path = ro_dir.join("boot-defaults.json");

        // Pre-seed a saved config with overrides that MUST NOT be applied while restricted.
        fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
        fs::write(
            &fx.config_path,
            r#"{"fans":{"1":{"mode":"max","boost_raw":255,"target_rpm":5000}},"speed_optimized":true}"#,
        )
        .unwrap();

        let eng = ControlEngine::new(sysfs, &fx.config_path, false);
        let (_, snap) = eng.current_snapshot();
        assert!(
            snap.read_only,
            "must enter restricted recovery state on persist failure"
        );
        assert!(snap.faults.contains_key("boot_defaults"));
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");

        let denied = eng.handle_request(Request::UncapMaxWatts);
        assert!(!denied.ok);
        assert!(
            denied
                .error
                .as_deref()
                .unwrap_or("")
                .contains("boot defaults")
        );
        // Hardware must remain untouched!
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "45000000"
        );

        let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755));
    }

    // Part B: Corrupt same-boot `boot-defaults.json` MUST be preserved untouched (never overwritten
    // with clamped hardware!) and MUST force restricted recovery state + error on `--restore-defaults`.
    {
        let fx = TempFixture::new("boot_defaults_corrupt");
        fs::create_dir_all(fx.sysfs.boot_defaults_path.parent().unwrap()).unwrap();
        let corrupt_payload = "{corrupt-same-boot-evidence!!!";
        fs::write(&fx.sysfs.boot_defaults_path, corrupt_payload).unwrap();
        fx.write_rel("cpu/intel_pstate/max_perf_pct", "45");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng.current_snapshot();
        assert!(snap.read_only);
        assert!(snap.faults.contains_key("boot_defaults"));
        assert_eq!(
            fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap(),
            corrupt_payload,
            "corrupt boot-defaults.json must be preserved intact, never overwritten"
        );
        let denied = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        });
        assert!(!denied.ok);

        // Standalone `--restore-defaults` must also report an error on corrupt boot defaults.
        let restore_res = Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false);
        assert!(restore_res.is_err());
        assert_eq!(
            fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap(),
            corrupt_payload
        );
    }
}

#[test]
fn tcc_offset_8_restores_on_crash_recovery_and_partial_failure_still_restores_rest() {
    let fx = TempFixture::new("tcc8_and_aggregated_restore");
    fx.write_rel("pci/0000:00:04.0/tcc_offset_degree_celsius", "8");

    {
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let uncap = eng.handle_request(Request::UncapMaxWatts);
        assert!(uncap.ok, "uncap failed: {:?}", uncap.error);
        assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "0");

        let opt = eng.handle_request(Request::Optimize {
            action: crate::protocol::OptimizeAction::Apply,
        });
        assert!(opt.ok);
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "10");
    }

    // 1. Standalone `--restore-defaults` restores synthetic TCC offset 8 AND speed defaults!
    assert!(Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false).unwrap());
    assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "8");
    assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000"
    );

    // 2. Inject a single failure (read-only MSR PL1) while clamping multiple independent controls.
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "30000000",
    );
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
        "30000000",
    );
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "45");
    fx.write_rel("cpu/intel_pstate/no_turbo", "1");
    fx.write_rel("pci/0000:00:04.0/tcc_offset_degree_celsius", "0");
    fx.write_rel("hwmon/hwmon4/fan1_boost", "255");
    fx.write_rel("proc/sys/vm/swappiness", "10");

    let msr_pl1 = fx
        .root
        .join("powercap/intel-rapl:0/constraint_0_power_limit_uw");
    fs::set_permissions(&msr_pl1, fs::Permissions::from_mode(0o444)).unwrap();

    let res = Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false);
    let _ = fs::set_permissions(&msr_pl1, fs::Permissions::from_mode(0o644));

    // Must return Err reporting the failed MSR PL1 restore...
    let err = res.expect_err("partial restore failure must return Err");
    assert!(err.contains("cpu_pl1_msr"), "unexpected error: {err}");
    // ...AND every remaining independent restoration operation MUST STILL HAVE SUCCEEDED!
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000"
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "8");
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
    assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
}

// ---------------------------------------------------------------------------
// 3. AC-SEC-3 + F-4-1 + F-4-2 + F-4-3: Hung NVML watchdog survival, lazy reopen/backfill, profile restore
// ---------------------------------------------------------------------------

struct HangingGpuBackend {
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl GpuBackend for HangingGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let (lock, cv) = &*self.gate;
        let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*released {
            let (next, _) = cv
                .wait_timeout(released, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
            released = next;
        }
        NvmlSnapshot {
            name: Some("Mock Hanging RTX".into()),
            temp_c: Some(50.0),
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
            management_limit_w: Some(150),
            ..Default::default()
        }
    }

    fn set_power_limit_w(&self, _watts: u32) -> PowerSetOutcome {
        PowerSetOutcome::NotSupported
    }
}

#[test]
fn hung_nvml_worker_cannot_delay_cpu_watchdog_or_spawn_extra_workers() {
    let fx = TempFixture::new("hung_nvml_watchdog");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_factory = Arc::clone(&gate);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(HangingGpuBackend {
            gate: Arc::clone(&gate_factory),
        }))
    });
    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(100),
        sample_expiry: Duration::from_millis(30),
        open_retry_interval: Duration::from_millis(50),
        ..NvmlWorkerConfig::default()
    };

    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);
    eng.set_watchdog_timeout_for_test(Duration::from_secs(120));

    let hot = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(hot.ok);
    assert!(hot.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");

    // Subsequent ticks while NVML is wedged MUST return immediately (< 25ms) without piling up workers.
    let t0 = Instant::now();
    for _ in 0..5 {
        let s = eng.tick(false);
        assert!(
            s.faults.contains_key("gpu"),
            "stale/wedged GPU telemetry must be identified in faults"
        );
        assert_eq!(s.power.gpu_limit_state.as_deref(), Some("stale"));
    }
    assert!(
        t0.elapsed() < Duration::from_millis(150),
        "ticks stalled behind hung NVML: {:?}",
        t0.elapsed()
    );

    // Advance controlled clock past 120s watchdog deadline -> CPU MUST auto-release & restore stock!
    eng.advance_test_clock(Duration::from_secs(125));
    let released = eng.tick(false);
    assert_eq!(released.power.max_temp_c, None);
    assert!(!released.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");

    let (_, _, _, worker_spawns) = eng.telemetry_counters_for_test();
    assert_eq!(
        worker_spawns, 1,
        "must spawn at most 1 NVML worker thread, got {worker_spawns}"
    );

    // Release mock backend so background worker exits cleanly on drop.
    let (lock, cv) = &*gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
}

struct MockGpuBackend {
    limit_w: Arc<AtomicU32>,
    default_w: u32,
    max_w: u32,
    temp_c: f32,
    outcome: PowerSetOutcome,
}

impl GpuBackend for MockGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c),
            watts_live: Some(42.0),
            util_pct: Some(25),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if self.outcome == PowerSetOutcome::Ok {
            self.limit_w.store(watts, Ordering::SeqCst);
        }
        self.outcome
    }
}

#[test]
fn lazy_nvml_reopen_backfills_boot_default_gpu_w_and_hides_ec_placeholder_temp() {
    let fx = TempFixture::new("lazy_nvml_f4_2_f4_3");
    // Simulate EC reporting bogus 2.0°C placeholder while dGPU is RTD3-suspended!
    fx.write_rel("hwmon/hwmon4/temp2_input", "2000");
    let gpu_pci = fx.root.join("pci/0000:01:00.0");
    fs::create_dir_all(gpu_pci.join("power")).unwrap();
    write(&gpu_pci.join("vendor"), "0x10de\n");
    write(&gpu_pci.join("class"), "0x030000\n");
    write(&gpu_pci.join("power/runtime_status"), "suspended\n");

    let open_calls = Arc::new(AtomicUsize::new(0));
    let open_calls_f = Arc::clone(&open_calls);
    let limit = Arc::new(AtomicU32::new(150));
    let limit_f = Arc::clone(&limit);
    let factory: GpuBackendFactory = Arc::new(move || {
        open_calls_f.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(MockGpuBackend {
            limit_w: Arc::clone(&limit_f),
            default_w: 150,
            max_w: 175,
            temp_c: 47.0,
            outcome: PowerSetOutcome::Ok,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let eng = ControlEngine::new_with_gpu(
        sysfs,
        &fx.config_path,
        false,
        factory,
        NvmlWorkerConfig::default(),
    );

    // While dGPU is suspended: 0 NVML opens, gpu_temp_c MUST be None (NOT 2.0°C EC placeholder!),
    // and boot-defaults.json has gpu_default_w: null.
    let (_, snap_sleep) = eng.current_snapshot();
    assert_eq!(open_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        snap_sleep.gpu_temp_c, None,
        "F-4-3: must not report EC placeholder 2.0°C while dGPU is asleep"
    );
    let bd_before: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap()).unwrap();
    assert!(bd_before["hardware"]["gpu_default_w"].is_null());

    // Wake dGPU + attach subscriber so telemetry polls GPU -> lazy reopen + backfill!
    write(&gpu_pci.join("power/runtime_status"), "active\n");
    let _permit = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();
    let snap_awake = eng.tick(false);
    assert_eq!(open_calls.load(Ordering::SeqCst), 1);
    assert_eq!(snap_awake.gpu_temp_c, Some(47.0));
    assert_eq!(snap_awake.power.gpu_default_w, Some(150));

    let bd_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap()).unwrap();
    assert_eq!(
        bd_after["hardware"]["gpu_default_w"],
        serde_json::json!(150)
    );
}

#[test]
fn gradual_cooldown_and_precool_restore_boot_profile_f4_1() {
    let fx = TempFixture::new("f4_1_profile_restore");
    // Unpinned boot profile = "performance" with G-Mode disabled (Alienware x17 R2 path)
    fx.write_rel("acpi/platform_profile", "performance");
    fx.write_rel("hwmon/hwmon10/temp1_input", "55000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert_eq!(fx.read("acpi/platform_profile"), "performance");

    // 1. Gradual cool-down: Tier 1 (66°C) -> Tier 0 w/ floor=80 (61°C) -> floor=0 (58°C)
    fx.write_rel("hwmon/hwmon10/temp1_input", "66000");
    let s1 = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(70),
    });
    assert!(s1.ok);
    assert!(s1.power.thermal_guard_active);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");

    // Drop to 61°C (cap - 9): CPU tier drops 1->0, fan floor stays 80 -> stays balanced-performance
    fx.write_rel("hwmon/hwmon10/temp1_input", "61000");
    let s2 = eng.tick(false);
    assert!(s2.power.thermal_guard_active);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");

    // Drop to 58°C (cap - 12): fan floor drops 80->0 -> MUST restore boot "performance" profile!
    fx.write_rel("hwmon/hwmon10/temp1_input", "58000");
    let s3 = eng.tick(false);
    assert!(!s3.power.thermal_guard_active);
    assert_eq!(
        fx.read("acpi/platform_profile"),
        "performance",
        "F-4-1: gradual cool-down must restore boot profile when guard_fan_floor hits 0"
    );

    // 2. Pre-cool-only episode (never reaches CPU tier 1): 63°C (cap - 7) -> 58°C (cap - 12)
    // Wait briefly or reset profile window by testing on a fresh fixture to avoid 5s bg rate-limit!
    let fx2 = TempFixture::new("f4_1_precool_only");
    fx2.write_rel("acpi/platform_profile", "performance");
    fx2.write_rel("hwmon/hwmon10/temp1_input", "63000");
    let eng2 = ControlEngine::new(fx2.sysfs.clone(), &fx2.config_path, false);
    assert!(
        eng2.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        })
        .ok
    );
    assert_eq!(fx2.read("acpi/platform_profile"), "balanced-performance");
    fx2.write_rel("hwmon/hwmon10/temp1_input", "58000");
    let cooled = eng2.tick(false);
    assert!(!cooled.power.thermal_guard_active);
    assert_eq!(
        fx2.read("acpi/platform_profile"),
        "performance",
        "F-4-1: pre-cool-only episode must restore boot profile on floor >0 -> 0"
    );
}

// ---------------------------------------------------------------------------
// 4. AC-SEC-4: Boot grace covers anti_spike_cap on MSR+MMIO; unified reset helper
// ---------------------------------------------------------------------------

#[test]
fn boot_grace_prevents_anti_spike_msr_and_mmio_reductions_and_reset_clears_all_counters() {
    let fx = TempFixture::new("sec4_boot_grace_anti_spike");
    fx.write_rel("hwmon/hwmon10/temp1_input", "76000");

    // Boot 1 saves manual PL1=120W, PL2=140W (above 55W/75W anti-spike) + 65°C guard.
    {
        let eng1 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        assert!(
            eng1.handle_request(Request::SetPowerField {
                field: "cpu_pl1_w".into(),
                value: serde_json::json!(120),
            })
            .ok
        );
        assert!(
            eng1.handle_request(Request::SetPowerField {
                field: "cpu_pl2_w".into(),
                value: serde_json::json!(140),
            })
            .ok
        );
        assert!(
            eng1.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
    }

    // Reset hardware to 120W/140W on BOTH MSR and MMIO and restart daemon at 15s uptime (< 90s).
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "120000000",
    );
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_1_power_limit_uw",
        "140000000",
    );
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
        "120000000",
    );
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw",
        "140000000",
    );
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "100");
    fx.write_rel("cpu/intel_pstate/no_turbo", "0");
    fx.write_rel("proc/uptime", "15.00 30.00\n");

    let eng2 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, snap_early) = eng2.current_snapshot();
    assert!(!snap_early.power.thermal_guard_active);
    // ZERO guard-derived reductions on MSR OR MMIO during boot grace!
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "120000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_1_power_limit_uw"),
        "140000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "120000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw"),
        "140000000"
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");

    // Once uptime passes 90s (95s), guard engages with all safe floors intact.
    fx.write_rel("proc/uptime", "95.00 190.00\n");
    let snap_after = eng2.tick(false);
    assert!(snap_after.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "30000000"
    );

    // Unified reset helper clears gpu_tier2_since & sensor-miss counters on Uncap & ResetStock!
    eng2.set_guard_internal_counters_for_test(true, 2, 2);
    assert!(eng2.handle_request(Request::UncapMaxWatts).ok);
    assert_eq!(
        eng2.guard_internal_counters_for_test(),
        (false, false, 0, 0)
    );

    eng2.set_guard_internal_counters_for_test(true, 2, 2);
    assert!(eng2.handle_request(Request::ResetPowerStock).ok);
    assert_eq!(
        eng2.guard_internal_counters_for_test(),
        (false, false, 0, 0)
    );
}

// ---------------------------------------------------------------------------
// 5. AC-SEC-6 / AC-SEC-9 / AC-SPD-1: Atomic MAX_SUBSCRIBERS, framing, non-blocking reject, 1000-req IPC
// ---------------------------------------------------------------------------

#[test]
fn atomic_max_subscribers_cap_and_permit_reclamation() {
    let fx = TempFixture::new("atomic_max_subs");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    let total = MAX_SUBSCRIBERS + 8;
    let barrier = Arc::new(Barrier::new(total));
    let mut handles = Vec::with_capacity(total);
    for _ in 0..total {
        let sock = fx.socket_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut s = UnixStream::connect(&sock).unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            b.wait();
            s.write_all(b"{\"cmd\":\"subscribe\",\"interval_ms\":500}\n")
                .unwrap();
            s.flush().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let accepted = line.contains("\"timestamp_ms\"");
            (accepted, line, s)
        }));
    }

    let mut accepted_streams = Vec::new();
    let mut rejected = 0usize;
    for h in handles {
        let (ok, line, s) = h.join().unwrap();
        if ok {
            accepted_streams.push(s);
        } else {
            assert!(
                line.contains("too many active telemetry subscribers"),
                "unexpected rejection: {line}"
            );
            rejected += 1;
        }
    }
    assert_eq!(accepted_streams.len(), MAX_SUBSCRIBERS);
    assert_eq!(rejected, 8);
    assert_eq!(eng.subscriber_count(), MAX_SUBSCRIBERS);

    // Drop all subscribers -> permits must be reclaimed cleanly.
    drop(accepted_streams);
    let t0 = Instant::now();
    while eng.subscriber_count() > 0 && t0.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(eng.subscriber_count(), 0);

    // New subscriber succeeds after reclamation.
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"subscribe\",\"interval_ms\":500}\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("\"timestamp_ms\""));
    }

    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

#[test]
fn strict_newline_framing_empty_line_limit_and_monotonic_deadline() {
    let fx = TempFixture::new("strict_framing");
    let mut srv = SocketServer::bind(&fx.socket_path, None).unwrap();
    srv.set_frame_deadline_for_test(Duration::from_millis(120));
    let server = Arc::new(srv);
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // 1. EOF-truncated JSON without newline MUST be rejected, never executed!
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"ping\"}").unwrap();
        s.flush().unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(
            line.contains("\"ok\":false") && line.contains("missing newline"),
            "expected truncated-frame rejection, got: {line}"
        );
    }

    // 2. 5 consecutive empty lines MUST disconnect with explicit error.
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"\n\n\n\n\n").unwrap();
        s.flush().unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(
            line.contains("too many consecutive empty lines"),
            "expected empty-line disconnect, got: {line}"
        );
    }

    // 3. Monotonic frame deadline defeats slow trickle writes (1 byte every 35ms > 120ms deadline).
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let t0 = Instant::now();
        for b in b"{\"cmd\":\"ping\"" {
            let _ = s.write_all(&[*b]);
            let _ = s.flush();
            thread::sleep(Duration::from_millis(35));
            if t0.elapsed() > Duration::from_millis(220) {
                break;
            }
        }
        let mut r = BufReader::new(s);
        let mut line = String::new();
        let _ = r.read_line(&mut line);
        assert!(
            line.contains("deadline exceeded"),
            "expected monotonic deadline error, got: {line}"
        );
    }

    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

#[test]
fn stalled_max_clients_rejection_never_blocks_accept_loop() {
    let fx = TempFixture::new("max_clients_nonblocking");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // Open MAX_CLIENTS silent sockets (held in idle_conns without blocking workers!).
    let mut held = Vec::with_capacity(MAX_CLIENTS);
    for _ in 0..MAX_CLIENTS {
        held.push(UnixStream::connect(&fx.socket_path).unwrap());
    }
    // Give accept loop a moment to accept all 64.
    thread::sleep(Duration::from_millis(40));

    // 65th connection must be rejected non-blockingly (< 5ms accept loop turnaround).
    let t0 = Instant::now();
    let s65 = UnixStream::connect(&fx.socket_path).unwrap();
    let _ = s65.set_read_timeout(Some(Duration::from_secs(1)));
    let mut r = BufReader::new(s65);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let elapsed = t0.elapsed();
    assert!(
        line.contains("too many concurrent clients"),
        "expected max clients error, got: {line}"
    );
    assert!(
        elapsed < Duration::from_millis(25),
        "non-blocking rejection took too long: {elapsed:?}"
    );

    drop(held);
    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

#[test]
fn ipc_1000_requests_fast_p99_and_zero_thread_growth() {
    let fx = TempFixture::new("ipc_1000_bench");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // Warm up worker pool and measure baseline thread count.
    let mut s = UnixStream::connect(&fx.socket_path).unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::with_capacity(8192);
    for _ in 0..20 {
        line.clear();
        s.write_all(b"{\"cmd\":\"get_state\"}\n").unwrap();
        s.flush().unwrap();
        r.read_line(&mut line).unwrap();
    }
    let threads_before = server.spawned_threads_for_test();
    assert_eq!(threads_before, 9, "fixed 8 workers + 1 SubscriberHub");

    // 1,000 alternating GetState + Ping requests on persistent socket.
    let mut rtt_us = Vec::with_capacity(1000);
    for i in 0..1000 {
        line.clear();
        let req = if i % 2 == 0 {
            b"{\"cmd\":\"get_state\"}\n".as_slice()
        } else {
            b"{\"cmd\":\"ping\"}\n".as_slice()
        };
        let t0 = Instant::now();
        s.write_all(req).unwrap();
        s.flush().unwrap();
        let n = r.read_line(&mut line).unwrap();
        rtt_us.push(t0.elapsed().as_micros());
        assert!(n > 10);
    }
    rtt_us.sort_unstable();
    let p50 = rtt_us[500];
    let p95 = rtt_us[950];
    let p99 = rtt_us[990];
    eprintln!("[ipc-1000-bench] p50={p50}µs p95={p95}µs p99={p99}µs");

    // Also fire 64 concurrent short-lived connections to prove zero thread-count growth!
    let mut clients = Vec::new();
    for _ in 0..4 {
        let sock = fx.socket_path.clone();
        clients.push(thread::spawn(move || {
            for _ in 0..16 {
                let mut c = UnixStream::connect(&sock).unwrap();
                c.write_all(b"{\"cmd\":\"ping\"}\n").unwrap();
                c.flush().unwrap();
                let mut br = BufReader::new(c);
                let mut buf = String::new();
                br.read_line(&mut buf).unwrap();
                assert!(buf.contains("\"pong\":true"));
            }
        }));
    }
    for c in clients {
        c.join().unwrap();
    }

    let threads_after = server.spawned_threads_for_test();
    assert!(
        p99 < 250,
        "1000-req IPC p99 latency {p99}µs exceeded 250µs target (p50={p50}µs, p95={p95}µs)"
    );
    assert_eq!(
        threads_after, threads_before,
        "server must spawn zero additional threads across 1,064 requests / 65 connections"
    );

    drop(r);
    drop(s);
    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

#[test]
fn subprocess_timeout_kills_hung_command() {
    let t0 = Instant::now();
    let res = run_command_with_timeout("/usr/bin/sleep", &["5"], Duration::from_millis(80));
    let elapsed = t0.elapsed();
    assert!(res.is_err());
    assert!(res.unwrap_err().contains("timed out"));
    assert!(elapsed < Duration::from_millis(800));
}

// ---------------------------------------------------------------------------
// 6. AC-SPD-2 / AC-SPD-3 / AC-UI-4 / Lights 20-zone + Drop join
// ---------------------------------------------------------------------------

#[test]
fn zero_redundant_sys_cache_and_power_telemetry_reads() {
    let fx = TempFixture::new("zero_redundancy");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let (sweeps_0, sys_0, load_0, _) = eng.telemetry_counters_for_test();
    assert_eq!(
        sweeps_0, 1,
        "initial snapshot should run exactly 1 power sweep"
    );
    assert_eq!(
        sys_0, 1,
        "initial tick must call sys_cache.read() exactly once"
    );
    assert_eq!(
        load_0, 1,
        "initial idle baseline must use lightweight loadavg read"
    );

    for _ in 0..10 {
        let _ = eng.tick(false);
    }
    let (sweeps_10, sys_10, load_10, _) = eng.telemetry_counters_for_test();
    assert_eq!(
        sweeps_10 - sweeps_0,
        0,
        "10 unchanged ticks within 5s TTL must perform 0 additional power_telemetry sweeps"
    );
    assert_eq!(
        sys_10 - sys_0,
        10,
        "10 published ticks must perform exactly 10 sys_cache.read() calls (0 extra from idle baseline)"
    );
    assert_eq!(load_10 - load_0, 10);

    // Any power write immediately invalidates the power_telemetry cache!
    let updated = eng.handle_request(Request::SetPowerField {
        field: "cpu_pl1_w".into(),
        value: serde_json::json!(100),
    });
    assert!(updated.ok);
    assert_eq!(updated.power.cpu_pl1_w, Some(100));
    let (sweeps_after_write, _, _, _) = eng.telemetry_counters_for_test();
    assert_eq!(sweeps_after_write, sweeps_10 + 1);
}

#[test]
fn monotonic_snapshot_publication_rejects_stale_tick_and_serializes_mutation_once() {
    let fx = TempFixture::new("monotonic_publish");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // Synchronization barrier: hold an older background tick (is_mutation == false) right before
    // publish while a newer mutation (SetFan Max) finishes publishing first!
    let tick_paused = Arc::new(Barrier::new(2));
    let release_tick = Arc::new(Barrier::new(2));
    let hook_armed = Arc::new(AtomicBool::new(true));

    let tp = Arc::clone(&tick_paused);
    let rt = Arc::clone(&release_tick);
    let armed = Arc::clone(&hook_armed);
    eng.set_before_publish_hook(Some(Arc::new(move |_gen, is_mutation| {
        if !is_mutation && armed.swap(false, Ordering::SeqCst) {
            tp.wait();
            rt.wait();
        }
    })));

    let eng_bg = Arc::clone(&eng);
    let t_old_tick = thread::spawn(move || eng_bg.tick(false));

    // Wait until old tick has built its snapshot (gen N) and paused before publish.
    tick_paused.wait();

    // Perform newer mutation (gen N+1) and verify single serialization!
    let ser_before = eng.serialization_count();
    let mut_frame = eng.handle_request_frame(Request::SetFan {
        fan: 1,
        mode: FanMode::Max,
        boost_raw: None,
        boost_pct: None,
        target_rpm: None,
    });
    assert_eq!(
        eng.serialization_count() - ser_before,
        1,
        "mutation must serialize exactly once"
    );
    assert_eq!(mut_frame.snap.fans[0].mode, FanMode::Max);
    let newer_gen = mut_frame.generation;

    // Release older tick -> its stale publish MUST be rejected without regressing published state!
    release_tick.wait();
    let _ = t_old_tick.join().unwrap();
    eng.set_before_publish_hook(None);

    let current = eng.published_frame();
    assert_eq!(current.generation, newer_gen);
    assert_eq!(
        current.snap.fans[0].mode,
        FanMode::Max,
        "stale tick must NEVER regress newer mutation"
    );
}

#[test]
fn honest_cpu_gpu_uncapped_telemetry_across_writable_locked_and_sleeping_gpu() {
    // 1. Writable awake GPU: Uncap confirms both CPU and GPU.
    {
        let fx = TempFixture::new("ui4_writable_gpu");
        let limit = Arc::new(AtomicU32::new(125));
        let limit_f = Arc::clone(&limit);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(MockGpuBackend {
                limit_w: Arc::clone(&limit_f),
                default_w: 150,
                max_w: 175,
                temp_c: 55.0,
                outcome: PowerSetOutcome::Ok,
            }))
        });
        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let eng = ControlEngine::new_with_gpu(
            sysfs,
            &fx.config_path,
            false,
            factory,
            NvmlWorkerConfig::default(),
        );
        let _sub = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();
        let before = eng.tick(false);
        assert!(!before.power.cpu_uncapped);
        assert!(!before.power.gpu_uncapped);
        assert_eq!(
            before.power.gpu_limit_state.as_deref(),
            Some("confirmed_limited")
        );

        let after = eng.handle_request(Request::UncapMaxWatts);
        assert!(after.ok);
        assert!(after.power.cpu_uncapped);
        assert!(after.power.gpu_uncapped);
        assert!(after.power.uncapped);
        assert_eq!(
            after.power.gpu_limit_state.as_deref(),
            Some("confirmed_max")
        );
        assert!(
            after
                .last_action_note
                .unwrap_or_default()
                .contains("175W GPU")
        );
    }

    // 2. Firmware-locked GPU: CPU uncapped, GPU honestly reported as locked!
    {
        let fx = TempFixture::new("ui4_locked_gpu");
        let limit = Arc::new(AtomicU32::new(125));
        let limit_f = Arc::clone(&limit);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(MockGpuBackend {
                limit_w: Arc::clone(&limit_f),
                default_w: 125,
                max_w: 175,
                temp_c: 55.0,
                outcome: PowerSetOutcome::NotSupported,
            }))
        });
        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let eng = ControlEngine::new_with_gpu(
            sysfs,
            &fx.config_path,
            false,
            factory,
            NvmlWorkerConfig::default(),
        );
        let after = eng.handle_request(Request::UncapMaxWatts);
        assert!(after.ok);
        assert!(after.power.cpu_uncapped);
        assert!(!after.power.gpu_uncapped);
        assert_eq!(after.power.gpu_limit_state.as_deref(), Some("locked"));
        assert!(
            after
                .last_action_note
                .unwrap_or_default()
                .contains("GPU firmware-locked")
        );
    }

    // 3. Sleeping GPU (RTD3): CPU uncapped, GPU honestly reported as suspended!
    {
        let fx = TempFixture::new("ui4_sleeping_gpu");
        let gpu_pci = fx.root.join("pci/0000:01:00.0");
        fs::create_dir_all(gpu_pci.join("power")).unwrap();
        write(&gpu_pci.join("vendor"), "0x10de\n");
        write(&gpu_pci.join("class"), "0x030000\n");
        write(&gpu_pci.join("power/runtime_status"), "suspended\n");
        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let eng = ControlEngine::new(sysfs, &fx.config_path, false);
        let after = eng.handle_request(Request::UncapMaxWatts);
        assert!(after.ok);
        assert!(after.power.cpu_uncapped);
        assert!(!after.power.gpu_uncapped);
        assert_eq!(after.power.gpu_limit_state.as_deref(), Some("suspended"));
        assert!(
            after
                .last_action_note
                .unwrap_or_default()
                .contains("GPU asleep")
        );
    }
}

#[test]
fn lights_20_zone_packets_and_clean_worker_drop() {
    assert_eq!(CHASSIS_LED_IDS.len(), 19);
    assert!(!CHASSIS_LED_IDS.contains(&2)); // POWER_BUTTON_ID excluded
    for id in 0u8..=19 {
        if id != 2 {
            assert!(CHASSIS_LED_IDS.contains(&id), "missing AW-ELC zone {id}");
        }
    }

    let pkts = build_chassis_color_packets((0x00, 0xD4, 0xFF));
    assert_eq!(pkts.len(), 2, "must emit exactly two 0x27 packets");
    let mut covered = Vec::new();
    for pkt in &pkts {
        assert_eq!(pkt[1], 0x03);
        assert_eq!(pkt[2], 0x27);
        assert_eq!(&pkt[3..6], &[0x00, 0xD4, 0xFF]);
        let count = pkt[7] as usize;
        covered.extend_from_slice(&pkt[8..8 + count]);
    }
    assert_eq!(covered.as_slice(), CHASSIS_LED_IDS);

    // Spawn a real background LightsWorker thread (dry_run = false) and verify Drop joins cleanly.
    let fx = TempFixture::new("lights_drop");
    let t0 = Instant::now();
    {
        let worker = LightsWorker::spawn(fx.sysfs.hid_roots.clone(), false, |_, _| {});
        drop(worker);
    }
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "LightsWorker::drop must stop and join cleanly"
    );
}

// ---------------------------------------------------------------------------
// 7. Round-2 Committee Fixes: AC-R2-1, AC-R2-3, R2-03, R2-04, R2-15
// ---------------------------------------------------------------------------

#[test]
fn systemd_unit_uses_protect_system_full_and_preserves_safety_invariants() {
    let unit_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../systemd/ai-controld.service");
    let raw = fs::read_to_string(&unit_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", unit_path.display()));
    let lines: Vec<&str> = raw.lines().map(str::trim).collect();

    assert!(
        lines.contains(&"ProtectSystem=full"),
        "AC-R2-1: unit must use ProtectSystem=full so fstrim -a works"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("ProtectSystem=strict")),
        "AC-R2-1: ProtectSystem=strict mounts / and /var/log/journal read-only"
    );
    for required in [
        "RuntimeDirectory=ai-control",
        "RuntimeDirectoryMode=0750",
        "RuntimeDirectoryPreserve=yes",
        "ExecStopPost=-/usr/local/bin/ai-controld --restore-defaults",
        "TimeoutStopSec=5",
        "NoNewPrivileges=yes",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "ProtectKernelLogs=yes",
        "ProtectKernelModules=yes",
        "ProtectClock=yes",
        "ProtectHostname=yes",
        "RestrictNamespaces=yes",
        "RestrictSUIDSGID=yes",
        "MemoryDenyWriteExecute=yes",
        "RestrictAddressFamilies=AF_UNIX",
        "LockPersonality=yes",
        "RestrictRealtime=yes",
        "SystemCallArchitectures=native",
    ] {
        assert!(
            lines.contains(&required),
            "missing mandatory systemd directive: {required}"
        );
    }
}

#[test]
fn socket_bind_recovers_from_stale_s0_staging_dir() {
    use std::os::unix::net::UnixListener;
    let fx = TempFixture::new("ac_r2_3_stale_staging");
    let parent = fx.socket_path.parent().unwrap();
    fs::create_dir_all(parent).unwrap();

    // 1. Recognized stale staging dirs: legacy `.s0` with an owned Unix socket `s` AND an empty
    //    `.ai-control-stage-<pid>-<seq>` dir left by SIGKILL under RuntimeDirectoryPreserve=yes.
    let stale_s0 = parent.join(".s0");
    fs::create_dir_all(&stale_s0).unwrap();
    let stale_sock_listener = UnixListener::bind(stale_s0.join("s")).unwrap();
    drop(stale_sock_listener);
    let stale_stage = parent.join(".ai-control-stage-999998-0");
    fs::create_dir_all(&stale_stage).unwrap();

    // 2. Unrelated directories & regular files MUST NEVER be deleted (`R3-01`), even if named
    //    `.state/s` or `.ai-control-stage-999999-0/s` (regular file, not an owned Unix socket)!
    let state_dir = parent.join(".state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(state_dir.join("s"), b"preserve-state-file").unwrap();
    let stage_with_reg_file = parent.join(".ai-control-stage-999999-0");
    fs::create_dir_all(&stage_with_reg_file).unwrap();
    fs::write(stage_with_reg_file.join("s"), b"preserve-regular-file").unwrap();
    let unrelated_dir = parent.join(".other_dir");
    fs::create_dir_all(&unrelated_dir).unwrap();
    let non_staging_s = parent.join(".s_keep_me");
    fs::create_dir_all(&non_staging_s).unwrap();
    fs::write(non_staging_s.join("custom.txt"), b"keep").unwrap();

    let server = SocketServer::bind(&fx.socket_path, None)
        .expect("AC-R2-3: bind must succeed even when stale .s0 exists");
    let mode = fs::symlink_metadata(&fx.socket_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o660);
    assert!(
        !stale_s0.exists(),
        "stale .s0 dir containing only an owned Unix socket should be cleaned up"
    );
    assert!(
        !stale_stage.exists(),
        "empty stale .ai-control-stage-* dir should be cleaned up"
    );
    assert_eq!(
        fs::read_to_string(state_dir.join("s")).unwrap(),
        "preserve-state-file",
        "R3-01: .state/s regular file must NEVER be deleted"
    );
    assert_eq!(
        fs::read_to_string(stage_with_reg_file.join("s")).unwrap(),
        "preserve-regular-file",
        "R3-01: .ai-control-stage-*/s regular file (non-socket) must NEVER be deleted"
    );
    assert!(unrelated_dir.exists(), "unrelated dir must be untouched");
    assert!(
        non_staging_s.join("custom.txt").exists(),
        "directory with unexpected files must never be removed"
    );
    drop(server);

    // 3. Even legacy `.s0` MUST survive untouched if its child `s` is a regular file (not a socket)!
    let fx2 = TempFixture::new("r3_01_legacy_s0_regfile");
    let parent2 = fx2.socket_path.parent().unwrap();
    fs::create_dir_all(parent2.join(".s0")).unwrap();
    fs::write(parent2.join(".s0/s"), b"regular-not-socket").unwrap();
    let server2 = SocketServer::bind(&fx2.socket_path, None).unwrap();
    assert_eq!(
        fs::read_to_string(parent2.join(".s0/s")).unwrap(),
        "regular-not-socket",
        "R3-01: legacy .s0/s regular file must NEVER be deleted"
    );
    drop(server2);
}

struct CountingGpuBackend {
    limit_w: Arc<AtomicU32>,
    write_calls: Arc<AtomicUsize>,
    default_w: u32,
    max_w: u32,
    temp_c: f32,
}

impl GpuBackend for CountingGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c),
            watts_live: Some(65.0),
            util_pct: Some(50),
            clock_mhz: Some(1600),
            management_limit_w: Some(self.limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn lazy_gpu_default_persistence_failure_blocks_gpu_overrides_and_retries_on_recovery() {
    let fx = TempFixture::new("r2_03_lazy_gpu_persist");
    let gpu_pci = fx.root.join("pci/0000:01:00.0");
    fs::create_dir_all(gpu_pci.join("power")).unwrap();
    write(&gpu_pci.join("vendor"), "0x10de\n");
    write(&gpu_pci.join("class"), "0x030000\n");
    write(&gpu_pci.join("power/runtime_status"), "suspended\n");

    let limit_w = Arc::new(AtomicU32::new(150));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let limit_f = Arc::clone(&limit_w);
    let writes_f = Arc::clone(&write_calls);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(CountingGpuBackend {
            limit_w: Arc::clone(&limit_f),
            write_calls: Arc::clone(&writes_f),
            default_w: 150,
            max_w: 175,
            temp_c: 78.0,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. Suspended at startup: boot-defaults.json persisted cleanly with gpu_default_w = null.
    let (_, init_snap) = eng.current_snapshot();
    assert!(!init_snap.read_only);
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);
    let bd0: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap()).unwrap();
    assert!(bd0["hardware"]["gpu_default_w"].is_null());

    // 2. Inject persistence failure on wake (make run dir read-only 0o555) BEFORE waking GPU!
    let run_dir = fx.sysfs.boot_defaults_path.parent().unwrap();
    fs::set_permissions(run_dir, fs::Permissions::from_mode(0o555)).unwrap();
    write(&gpu_pci.join("power/runtime_status"), "active\n");
    let _sub = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();

    // Tick wakes GPU and attempts backfill -> MUST fail closed & surface boot_defaults fault.
    let wake_snap = eng.tick(false);
    assert!(
        wake_snap.faults.contains_key("boot_defaults"),
        "failed GPU backfill must raise boot_defaults fault"
    );
    assert_eq!(
        wake_snap.power.gpu_limit_state.as_deref(),
        Some("unverified_default")
    );
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    // Manual GPU override MUST be refused with ZERO GPU power writes!
    let manual = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(!manual.ok, "manual GPU override must fail while unverified");
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);

    // UncapMaxWatts MUST NOT write GPU power limit while unverified!
    let uncap = eng.handle_request(Request::UncapMaxWatts);
    assert!(!uncap.ok, "uncap must report unverified GPU default");
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);

    // Thermal Guard with hot 78°C GPU MUST NOT write GPU power limit while unverified (fans still cool)!
    let guarded = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(guarded.ok);
    assert_eq!(
        write_calls.load(Ordering::SeqCst),
        0,
        "Thermal Guard must not clamp GPU while boot default is unverified on disk"
    );
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");

    // On-disk boot-defaults.json still has null gpu_default_w.
    let bd1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap()).unwrap();
    assert!(bd1["hardware"]["gpu_default_w"].is_null());

    // 3. Restore directory writability -> next tick MUST retry backfill, persist & verify 150W,
    //    AND immediately allow Thermal Guard to clamp the hot 78°C GPU down to 80W!
    fs::set_permissions(run_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let recovered = eng.tick(false);
    assert!(
        !recovered.faults.contains_key("boot_defaults"),
        "successful retry backfill must clear boot_defaults fault: {:?}",
        recovered.faults
    );
    let bd2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&fx.sysfs.boot_defaults_path).unwrap()).unwrap();
    assert_eq!(bd2["hardware"]["gpu_default_w"], serde_json::json!(150));
    assert_eq!(
        limit_w.load(Ordering::SeqCst),
        80,
        "Thermal Guard should clamp hot GPU once boot default is verified on disk"
    );
    assert!(write_calls.load(Ordering::SeqCst) >= 1);

    // Disarming Thermal Guard restores GPU back to the verified 150W baseline immediately.
    let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(disarmed.ok, "disarm failed: {:?}", disarmed.error);
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);
    drop(_sub);
    drop(eng);

    // 4. Same-boot restart loads verified `gpu_default_w = 150` from disk -> manual GPU override
    //    succeeds, and standalone `--restore-defaults` recovers GPU back to 150W!
    let eng2 = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );
    let set_gpu = eng2.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(
        set_gpu.ok,
        "GPU override after verified backfill failed: {:?}",
        set_gpu.error
    );
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);
    drop(eng2);

    // Standalone `--restore-defaults` recovers GPU to persisted 150W baseline!
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(
            sysfs.clone(),
            false,
            factory,
            worker_cfg,
        )
        .unwrap()
    );
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);

    // Also verify `update_boot_default_gpu_w` refuses a mismatched boot_id instead of silent Ok(()).
    fx.write_rel(
        "proc/sys/kernel/random/boot_id",
        "99999999-9999-4999-8999-999999999999\n",
    );
    let hw_mismatch = Hardware::new(sysfs, false);
    assert!(
        hw_mismatch.update_boot_default_gpu_w(150).is_err(),
        "mismatched boot_id must fail closed on GPU backfill"
    );
}

#[test]
fn live_stock_and_guard_release_aggregate_errors_and_surface_restore_fault() {
    // Part A: `cmd_reset_power_stock` with read-only `no_turbo` -> returns Err, retains
    // `faults["restore"]`, AND still restores every remaining independent hardware control!
    {
        let fx = TempFixture::new("r2_04_stock_partial");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        let uncap = eng.handle_request(Request::UncapMaxWatts);
        assert!(uncap.ok, "uncap failed: {:?}", uncap.error);
        assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "0");
        assert_eq!(fx.read("acpi/platform_profile"), "performance");

        // Clamp no_turbo=1 & make it read-only so restoring turbo=enabled (0) fails!
        fx.write_rel("cpu/intel_pstate/no_turbo", "1");
        fx.write_rel("cpu/intel_pstate/max_perf_pct", "55");
        let no_turbo_path = fx.root.join("cpu/intel_pstate/no_turbo");
        fs::set_permissions(&no_turbo_path, fs::Permissions::from_mode(0o444)).unwrap();

        let stock = eng.handle_request(Request::ResetPowerStock);
        let _ = fs::set_permissions(&no_turbo_path, fs::Permissions::from_mode(0o644));

        assert!(
            !stock.ok,
            "R2-04: incomplete ResetPowerStock MUST NOT report full success"
        );
        assert!(
            stock
                .error
                .as_deref()
                .unwrap_or("")
                .contains("turbo_enabled"),
            "expected turbo_enabled in error, got: {:?}",
            stock.error
        );
        assert!(
            stock
                .faults
                .get("restore")
                .map(String::as_str)
                .unwrap_or("")
                .contains("turbo_enabled"),
            "expected faults[\"restore\"] to identify turbo_enabled, got: {:?}",
            stock.faults
        );
        // Every remaining independent control MUST still have restored!
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "45000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000"
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "5");
        assert_eq!(fx.read("acpi/platform_profile"), "balanced");

        // Once writable again, ResetPowerStock succeeds cleanly and clears `faults["restore"]`.
        let recovered = eng.handle_request(Request::ResetPowerStock);
        assert!(
            recovered.ok,
            "retry stock restore failed: {:?}",
            recovered.error
        );
        assert!(!recovered.faults.contains_key("restore"));
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    }

    // Part B: Live Thermal Guard release with read-only `no_turbo` -> surfaces `faults["restore"]`
    // and returns Err on disarm while still restoring RAPL, P-State, and fans!
    {
        let fx = TempFixture::new("r2_04_guard_release_partial");
        fx.write_rel("hwmon/hwmon10/temp1_input", "78000");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "1");
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");

        let no_turbo_path = fx.root.join("cpu/intel_pstate/no_turbo");
        fs::set_permissions(&no_turbo_path, fs::Permissions::from_mode(0o444)).unwrap();

        let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
        let _ = fs::set_permissions(&no_turbo_path, fs::Permissions::from_mode(0o644));

        assert!(
            !disarmed.ok,
            "disarm with failed restore must not report ok"
        );
        assert!(
            disarmed
                .faults
                .get("restore")
                .map(String::as_str)
                .unwrap_or("")
                .contains("turbo_enabled"),
            "expected faults[\"restore\"] naming turbo_enabled, got: {:?}",
            disarmed.faults
        );
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "45000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000"
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
    }

    // Part C: Partial RAPL write (MSR writable, MMIO read-only) must report failure honestly!
    {
        let fx = TempFixture::new("r2_10_partial_rapl");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let mmio_pl1 = fx
            .root
            .join("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw");
        fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o444)).unwrap();

        let uncap = eng.handle_request(Request::UncapMaxWatts);
        let _ = fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o644));

        assert!(!uncap.ok, "partial RAPL write must return Err");
        assert!(
            uncap.error.as_deref().unwrap_or("").contains("MMIO"),
            "expected MMIO write failure in error, got: {:?}",
            uncap.error
        );
        assert!(
            !uncap.power.cpu_uncapped,
            "cpu_uncapped must be false when MMIO remained 165W < 195W"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "195000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000"
        );
    }
}

#[test]
fn subscriber_hub_zero_spin_in_restricted_mode_and_reclaims_invalid_input() {
    let fx = TempFixture::new("r2_15_sub_hub_zero_spin");
    // Enter restricted safe mode so no background snapshots publish while subscribed.
    fs::create_dir_all(fx.sysfs.safe_mode_file.parent().unwrap()).unwrap();
    write(&fx.sysfs.safe_mode_file, "1\n");

    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, init) = eng.current_snapshot();
    assert!(init.read_only, "fixture must be in restricted safe mode");

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // Subscribe with minimum 250ms interval and consume the initial snapshot frame.
    let mut sub = UnixStream::connect(&fx.socket_path).unwrap();
    let _ = sub.set_read_timeout(Some(Duration::from_secs(2)));
    sub.write_all(b"{\"cmd\":\"subscribe\",\"interval_ms\":250}\n")
        .unwrap();
    sub.flush().unwrap();
    let mut reader = BufReader::new(sub.try_clone().unwrap());
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    assert!(first_line.contains("\"read_only\":true"));
    assert_eq!(eng.subscriber_count(), 1);

    // Wait past `next_due` (400ms > 250ms) with zero new frames published -> MUST NOT spin!
    thread::sleep(Duration::from_millis(20));
    let w0 = server.hub_wakeups_for_test();
    thread::sleep(Duration::from_millis(400));
    let w1 = server.hub_wakeups_for_test();
    let wakeups = w1.saturating_sub(w0);
    eprintln!("[sub-hub-restricted] wakeups_over_400ms={wakeups}");
    assert!(
        wakeups <= 2,
        "R2-15: unchanged restricted-mode subscription must not busy-poll (got {wakeups} wakeups over 400ms)"
    );

    // Send unexpected client input on the unidirectional stream -> MUST promptly close & reclaim permit!
    sub.write_all(b"{\"cmd\":\"ping\"}\n").unwrap();
    sub.flush().unwrap();

    let mut err_line = String::new();
    let _ = reader.read_line(&mut err_line);
    assert!(
        err_line.is_empty() || err_line.contains("unexpected input"),
        "expected stream close or unexpected-input error, got: {err_line}"
    );
    let t0 = Instant::now();
    while eng.subscriber_count() > 0 && t0.elapsed() < Duration::from_millis(200) {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        eng.subscriber_count(),
        0,
        "R2-15: subscriber permit must be reclaimed promptly after invalid input"
    );
    let w2 = server.hub_wakeups_for_test();
    assert!(
        w2.saturating_sub(w1) <= 3,
        "unexpected input must close immediately without POLLIN spin (wakeups={})",
        w2.saturating_sub(w1)
    );

    drop(reader);
    drop(sub);
    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

#[test]
fn ipc_short_connection_latency_and_zero_thread_growth() {
    let fx = TempFixture::new("r2_15_short_conn_bench");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // Warm up with 10 fresh connections.
    for _ in 0..10 {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"get_state\"}\n").unwrap();
        s.flush().unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("\"timestamp_ms\""));
    }
    let threads_before = server.spawned_threads_for_test();
    assert_eq!(threads_before, 9, "fixed 8 workers + 1 SubscriberHub");

    // Measure 500 fresh short-lived connections (matching extension's connect-per-command model).
    let mut rtt_us = Vec::with_capacity(500);
    let mut line = String::with_capacity(8192);
    for _ in 0..500 {
        line.clear();
        let t0 = Instant::now();
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"get_state\"}\n").unwrap();
        s.flush().unwrap();
        let mut r = BufReader::new(s);
        let n = r.read_line(&mut line).unwrap();
        rtt_us.push(t0.elapsed().as_micros());
        assert!(n > 50);
    }
    rtt_us.sort_unstable();
    let p50 = rtt_us[250];
    let p95 = rtt_us[475];
    let p99 = rtt_us[495];
    eprintln!("[ipc-short-conn-500-bench] p50={p50}µs p95={p95}µs p99={p99}µs");

    let threads_after = server.spawned_threads_for_test();
    assert_eq!(
        threads_after, threads_before,
        "server must spawn zero additional threads across 510 short connections"
    );
    assert!(
        p99 < 2500,
        "500 fresh-connect GetState p99 latency {p99}µs exceeded 2500µs budget (p50={p50}µs, p95={p95}µs)"
    );

    wake_and_stop(&eng, &server);
    srv_thread.join().unwrap();
}

// ---------------------------------------------------------------------------
// 8. Round-3 Committee Fixes: R2-03 guard release, R2-04 pending GPU restore, R2-10 stale cache
// ---------------------------------------------------------------------------

#[test]
fn guard_release_refuses_saved_gpu_override_while_boot_default_persistence_fails() {
    let fx = TempFixture::new("r2_03_guard_release_unverified");
    let gpu_pci = fx.root.join("pci/0000:01:00.0");
    fs::create_dir_all(gpu_pci.join("power")).unwrap();
    write(&gpu_pci.join("vendor"), "0x10de\n");
    write(&gpu_pci.join("class"), "0x030000\n");
    write(&gpu_pci.join("power/runtime_status"), "suspended\n");
    // Hot CPU so arming Thermal Guard engages CPU clamping (`was_active == true`).
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    // Pre-seed a saved non-stock `gpu_limit_w` (120W) in config.json from an earlier run.
    fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
    fs::write(&fx.config_path, r#"{"power":{"gpu_limit_w":120}}"#).unwrap();

    let limit_w = Arc::new(AtomicU32::new(150));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let limit_f = Arc::clone(&limit_w);
    let writes_f = Arc::clone(&write_calls);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(CountingGpuBackend {
            limit_w: Arc::clone(&limit_f),
            write_calls: Arc::clone(&writes_f),
            default_w: 150,
            max_w: 175,
            temp_c: 55.0,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    // Block boot-defaults.json persistence BEFORE waking GPU, then wake GPU.
    let run_dir = fx.sysfs.boot_defaults_path.parent().unwrap();
    fs::set_permissions(run_dir, fs::Permissions::from_mode(0o555)).unwrap();
    write(&gpu_pci.join("power/runtime_status"), "active\n");

    // Arm Thermal Guard (CPU clamps to 45% P-State so guard is genuinely active).
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    // Disarm Thermal Guard WHILE persistence is STILL failing -> guard release MUST NOT reapply
    // the saved non-stock `gpu_limit_w: 120`!
    let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    let _ = fs::set_permissions(run_dir, fs::Permissions::from_mode(0o755));

    assert!(disarmed.ok, "CPU guard release should succeed cleanly");
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert!(disarmed.faults.contains_key("boot_defaults"));
    assert_eq!(
        write_calls.load(Ordering::SeqCst),
        0,
        "R2-03: guard release must perform ZERO GPU writes while boot default persistence fails"
    );
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);
}

struct StallableMockGpuBackend {
    limit_w: Arc<AtomicU32>,
    default_w: u32,
    max_w: u32,
    stalled: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl StallableMockGpuBackend {
    fn wait_if_stalled(&self) {
        if !self.stalled.load(Ordering::SeqCst) {
            return;
        }
        let (lock, cv) = &*self.gate;
        let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.stalled.load(Ordering::SeqCst) && !*released {
            let (next, _) = cv
                .wait_timeout(released, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
            released = next;
        }
    }
}

impl GpuBackend for StallableMockGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        self.wait_if_stalled();
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(54.0),
            watts_live: Some(45.0),
            util_pct: Some(30),
            clock_mhz: Some(1550),
            management_limit_w: Some(self.limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.wait_if_stalled();
        self.limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn restore_stock_preserves_pending_gpu_restore_when_stalled_and_recovers_automatically() {
    let fx = TempFixture::new("r2_04_pending_gpu_restore");
    let limit_w = Arc::new(AtomicU32::new(150));
    let stalled = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));

    let limit_f = Arc::clone(&limit_w);
    let stalled_f = Arc::clone(&stalled);
    let gate_f = Arc::clone(&gate);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(StallableMockGpuBackend {
            limit_w: Arc::clone(&limit_f),
            default_w: 150,
            max_w: 175,
            stalled: Arc::clone(&stalled_f),
            gate: Arc::clone(&gate_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(10),
        sample_expiry: Duration::from_secs(5),
        open_retry_interval: Duration::from_millis(50),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Apply BOTH CPU and GPU overrides so both are actively managed.
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl1_w".into(),
            value: serde_json::json!(120),
        })
        .ok
    );
    let set_gpu = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(set_gpu.ok, "set gpu failed: {:?}", set_gpu.error);
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "120000000"
    );

    // 2. Stall NVML (past cache_ttl) and invoke ResetPowerStock!
    thread::sleep(Duration::from_millis(20));
    stalled.store(true, Ordering::SeqCst);
    let stock = eng.handle_request(Request::ResetPowerStock);

    // MUST report incomplete restoration (NOT silent success!), surface `faults["restore"]`,
    // AND still complete independent CPU + profile restoration!
    assert!(
        !stock.ok,
        "R2-04: ResetPowerStock must not silently succeed when managed GPU is stalled"
    );
    assert!(
        stock.error.as_deref().unwrap_or("").contains("gpu_limit_w"),
        "expected gpu_limit_w error, got: {:?}",
        stock.error
    );
    assert!(
        stock
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w"),
        "expected faults[\"restore\"] naming gpu_limit_w, got: {:?}",
        stock.faults
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000",
        "independent CPU PL1 restoration must still complete while GPU is stalled"
    );
    assert_eq!(fx.read("acpi/platform_profile"), "balanced");
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);

    // 3. Unstall NVML -> background/next tick MUST automatically retry pending GPU restore,
    //    restore GPU back to 150W stock, and clear `faults["restore"]`!
    stalled.store(false, Ordering::SeqCst);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(25));

    let recovered = eng.tick(false);
    assert_eq!(
        limit_w.load(Ordering::SeqCst),
        150,
        "R2-04: pending GPU restoration must execute automatically once GPU recovers"
    );
    assert!(
        !recovered.faults.contains_key("restore"),
        "successful pending GPU recovery must clear faults[\"restore\"]: {:?}",
        recovered.faults
    );
    assert!(!recovered.faults.contains_key("gpu"));
}

#[test]
fn warm_cached_gpu_stall_forces_gpu_uncapped_false() {
    let fx = TempFixture::new("r2_10_warm_cache_stall");
    let limit_w = Arc::new(AtomicU32::new(150));
    let stalled = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));

    let limit_f = Arc::clone(&limit_w);
    let stalled_f = Arc::clone(&stalled);
    let gate_f = Arc::clone(&gate);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(StallableMockGpuBackend {
            limit_w: Arc::clone(&limit_f),
            default_w: 150,
            max_w: 175,
            stalled: Arc::clone(&stalled_f),
            gate: Arc::clone(&gate_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(15),
        sample_expiry: Duration::from_secs(10),
        open_retry_interval: Duration::from_millis(50),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);
    let _sub = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();

    // 1. Uncap both CPU and GPU so NVML worker caches a warm `175W / 175W` confirmed sample.
    let uncap = eng.handle_request(Request::UncapMaxWatts);
    assert!(uncap.ok, "uncap failed: {:?}", uncap.error);
    assert!(uncap.power.cpu_uncapped);
    assert!(uncap.power.gpu_uncapped);
    assert!(uncap.power.uncapped);
    assert_eq!(
        uncap.power.gpu_limit_state.as_deref(),
        Some("confirmed_max")
    );
    assert_eq!(uncap.power.gpu_limit_w, Some(175));

    // 2. Let cache_ttl expire (25ms < 10s sample_expiry), then stall NVML!
    //    `NvmlWorker` returns the warm cached `Some(175W)` sample alongside `stalled = true`.
    thread::sleep(Duration::from_millis(25));
    stalled.store(true, Ordering::SeqCst);
    let stalled_snap = eng.tick(false);

    assert_eq!(
        stalled_snap.power.gpu_limit_state.as_deref(),
        Some("stale"),
        "stalled NVML must publish gpu_limit_state == stale"
    );
    assert!(
        !stalled_snap.power.gpu_uncapped,
        "R2-10: stale GPU telemetry MUST force gpu_uncapped == false even with warm cached 175W"
    );
    assert!(
        !stalled_snap.power.uncapped,
        "R2-10: combined uncapped must be false when GPU telemetry is stale"
    );
    assert!(stalled_snap.power.cpu_uncapped);
    assert!(stalled_snap.faults.contains_key("gpu"));

    // Release mock stall so NVML worker exits cleanly on drop.
    stalled.store(false, Ordering::SeqCst);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
}

// ---------------------------------------------------------------------------
// 9. Round-5 Committee Fixes: R4-02, R4-03, R4-04, R4-10
// ---------------------------------------------------------------------------

struct MissingReadbackGpuBackend {
    limit_w: Arc<AtomicU32>,
    hide_live_limit: Arc<AtomicBool>,
    default_w: u32,
    max_w: u32,
}

impl GpuBackend for MissingReadbackGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let live_limit = if self.hide_live_limit.load(Ordering::SeqCst) {
            None
        } else {
            Some(self.limit_w.load(Ordering::SeqCst))
        };
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(52.0),
            watts_live: Some(40.0),
            util_pct: Some(20),
            clock_mhz: Some(1500),
            management_limit_w: live_limit,
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if !self.hide_live_limit.load(Ordering::SeqCst) {
            self.limit_w.store(watts, Ordering::SeqCst);
        }
        PowerSetOutcome::Ok
    }
}

#[test]
fn r4_02_missing_live_gpu_limit_never_substitutes_default_and_blocks_restore_clear() {
    // Part A: Pure NVML resolver keeps missing live power-limit queries `None` and never
    // substitutes `enforced_limit_w` or `default_w` for `management_limit_w`.
    assert_eq!(
        crate::nvml::resolve_live_power_limits_w(None, None),
        (None, None)
    );
    assert_eq!(
        crate::nvml::resolve_live_power_limits_w(Some(120_000), Some(150_000)),
        (Some(120), Some(150))
    );
    assert_eq!(
        crate::nvml::resolve_live_power_limits_w(None, Some(150_000)),
        (None, Some(150))
    );

    // Part B: End-to-end Restore Stock refuses no-write/unconfirmed clear when live limit is None.
    let fx = TempFixture::new("r4_02_missing_live_limit");
    let limit_w = Arc::new(AtomicU32::new(150));
    let hide_live = Arc::new(AtomicBool::new(false));
    let limit_f = Arc::clone(&limit_w);
    let hide_f = Arc::clone(&hide_live);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(MissingReadbackGpuBackend {
            limit_w: Arc::clone(&limit_f),
            hide_live_limit: Arc::clone(&hide_f),
            default_w: 150,
            max_w: 175,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        write_fail_backoff: Duration::from_millis(40),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // Clamp GPU to 120W.
    let set_gpu = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(set_gpu.ok, "set gpu failed: {:?}", set_gpu.error);
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);

    // Now simulate live NVML management power-limit query failing while default_w=150 stays cached.
    thread::sleep(Duration::from_millis(15));
    hide_live.store(true, Ordering::SeqCst);

    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(
        !stock.ok,
        "R4-02: Restore Stock MUST NOT report success when live GPU power-limit readback is None"
    );
    assert_eq!(stock.power.gpu_limit_w, None);
    assert_eq!(stock.power.gpu_limit_state.as_deref(), Some("unavailable"));
    assert!(
        stock
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w"),
        "expected faults[\"restore\"] naming gpu_limit_w, got: {:?}",
        stock.faults
    );
    // Hardware was still clamped at 120W; pending restore MUST remain active!
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);

    // Once live NVML queries recover & transient backoff expires, next tick writes 150W,
    // verifies fresh live management readback == 150W, and ONLY THEN clears faults!
    hide_live.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(50));
    let recovered = eng.tick(false);
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);
    assert_eq!(recovered.power.gpu_limit_w, Some(150));
    assert!(
        !recovered.faults.contains_key("restore"),
        "fresh confirmed stock readback must clear faults[\"restore\"]: {:?}",
        recovered.faults
    );
}

struct FlakyIgnoredGpuBackend {
    limit_w: Arc<AtomicU32>,
    ignore_writes: Arc<AtomicBool>,
    write_calls: Arc<AtomicUsize>,
    default_w: u32,
    max_w: u32,
}

impl GpuBackend for FlakyIgnoredGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(50.0),
            watts_live: Some(38.0),
            util_pct: Some(15),
            clock_mhz: Some(1450),
            management_limit_w: Some(self.limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        if !self.ignore_writes.load(Ordering::SeqCst) {
            self.limit_w.store(watts, Ordering::SeqCst);
        }
        PowerSetOutcome::Ok
    }
}

#[test]
fn r4_03_transient_ignored_gpu_write_revalidates_after_backoff_without_restart() {
    let fx = TempFixture::new("r4_03_transient_revalidation");
    let limit_w = Arc::new(AtomicU32::new(150));
    let ignore_writes = Arc::new(AtomicBool::new(false));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let limit_f = Arc::clone(&limit_w);
    let ignore_f = Arc::clone(&ignore_writes);
    let calls_f = Arc::clone(&write_calls);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(FlakyIgnoredGpuBackend {
            limit_w: Arc::clone(&limit_f),
            ignore_writes: Arc::clone(&ignore_f),
            write_calls: Arc::clone(&calls_f),
            default_w: 150,
            max_w: 175,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        write_fail_backoff: Duration::from_millis(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Clamp GPU to 120W while writable.
    let clamped = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(clamped.ok, "clamp failed: {:?}", clamped.error);
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);

    // 2. Inject a transient ignored write during Restore Stock -> enters bounded backoff!
    ignore_writes.store(true, Ordering::SeqCst);
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(
        !stock.ok,
        "ignored write during Restore Stock must fail and retain pending restore"
    );
    assert!(
        stock
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w")
    );
    assert_eq!(limit_w.load(Ordering::SeqCst), 120);

    // 3. Immediate ticks within the 60ms backoff window MUST NOT thrash hardware writes!
    let calls_after_fail = write_calls.load(Ordering::SeqCst);
    for _ in 0..3 {
        let s = eng.tick(false);
        assert!(s.faults.contains_key("restore"));
    }
    assert_eq!(
        write_calls.load(Ordering::SeqCst),
        calls_after_fail,
        "R4-03: bounded backoff must suppress immediate retry thrashing"
    );

    // 4. GPU becomes writable again & backoff elapses -> SAME engine revalidates automatically
    //    WITHOUT daemon restart and finishes pending stock restoration!
    ignore_writes.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(75));
    let recovered = eng.tick(false);
    assert!(
        write_calls.load(Ordering::SeqCst) > calls_after_fail,
        "R4-03: engine must revalidate after transient backoff expires without restart"
    );
    assert_eq!(
        limit_w.load(Ordering::SeqCst),
        150,
        "R4-03: pending GPU restoration must complete after revalidation"
    );
    assert!(
        !recovered.faults.contains_key("restore"),
        "completed revalidated restoration must clear faults[\"restore\"]: {:?}",
        recovered.faults
    );
}

struct DelayedWriteGpuBackend {
    limit_w: Arc<AtomicU32>,
    delay_write: Arc<AtomicBool>,
    write_entered: Arc<(Mutex<bool>, Condvar)>,
    write_release: Arc<(Mutex<bool>, Condvar)>,
    write_finished: Arc<(Mutex<bool>, Condvar)>,
    default_w: u32,
    max_w: u32,
    temp_c: f32,
}

impl GpuBackend for DelayedWriteGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c),
            watts_live: Some(70.0),
            util_pct: Some(80),
            clock_mhz: Some(1650),
            management_limit_w: Some(self.limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if self.delay_write.swap(false, Ordering::SeqCst) {
            {
                let (lock, cv) = &*self.write_entered;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cv.notify_all();
            }
            {
                let (lock, cv) = &*self.write_release;
                let mut rel = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*rel {
                    let (next, _) = cv
                        .wait_timeout(rel, Duration::from_secs(5))
                        .unwrap_or_else(|e| e.into_inner());
                    rel = next;
                }
            }
            // Apply the late hardware write AFTER caller timed out & disarmed the guard!
            self.limit_w.store(watts, Ordering::SeqCst);
            {
                let (lock, cv) = &*self.write_finished;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                cv.notify_all();
            }
            return PowerSetOutcome::Ok;
        }
        self.limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r4_04_delayed_gpu_clamp_and_disarm_reconciles_late_write_back_to_stock() {
    let fx = TempFixture::new("r4_04_delayed_write_reconcile");
    // Keep CPU cool (50°C) so ONLY the hot 78°C GPU triggers Thermal Guard clamping!
    fx.write_rel("hwmon/hwmon10/temp1_input", "50000");

    let limit_w = Arc::new(AtomicU32::new(150));
    let delay_write = Arc::new(AtomicBool::new(true));
    let write_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let write_release = Arc::new((Mutex::new(false), Condvar::new()));
    let write_finished = Arc::new((Mutex::new(false), Condvar::new()));

    let limit_f = Arc::clone(&limit_w);
    let delay_f = Arc::clone(&delay_write);
    let entered_f = Arc::clone(&write_entered);
    let release_f = Arc::clone(&write_release);
    let finished_f = Arc::clone(&write_finished);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(DelayedWriteGpuBackend {
            limit_w: Arc::clone(&limit_f),
            delay_write: Arc::clone(&delay_f),
            write_entered: Arc::clone(&entered_f),
            write_release: Arc::clone(&release_f),
            write_finished: Arc::clone(&finished_f),
            default_w: 150,
            max_w: 175,
            temp_c: 78.0,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(10),
        sample_expiry: Duration::from_secs(5),
        open_retry_interval: Duration::from_millis(50),
        write_fail_backoff: Duration::from_millis(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm Thermal Guard -> dispatches 80W GPU clamp, worker stalls beyond 25ms write_timeout!
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    {
        let (lock, cv) = &*write_entered;
        let mut entered = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !*entered && Instant::now() < deadline {
            let (next, _) = cv.wait_timeout(entered, Duration::from_millis(20)).unwrap();
            entered = next;
        }
        assert!(*entered, "worker should have entered delayed GPU write");
    }
    assert_eq!(limit_w.load(Ordering::SeqCst), 150);

    // 2. Disarm Thermal Guard WHILE the timed-out write is still in-flight!
    //    Restoration obligation MUST NOT be dropped despite the earlier caller timeout!
    let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(
        !disarmed.ok,
        "R4-04: disarming while uncertain GPU write is in-flight must retain restore obligation"
    );
    assert!(
        disarmed
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w"),
        "expected faults[\"restore\"] naming gpu_limit_w, got: {:?}",
        disarmed.faults
    );

    // 3. Release the delayed worker write -> late 80W clamp lands AFTER guard was disarmed!
    {
        let (lock, cv) = &*write_release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    {
        let (lock, cv) = &*write_finished;
        let mut done = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !*done && Instant::now() < deadline {
            let (next, _) = cv.wait_timeout(done, Duration::from_millis(20)).unwrap();
            done = next;
        }
        assert!(*done, "delayed worker write should have completed");
    }
    // Wait for worker post-write snapshot AND bounded timeout backoff (60ms) to elapse so
    // reconciliation writes 150W back cleanly (`R4-04`, `R6-04`).
    thread::sleep(Duration::from_millis(75));
    assert_eq!(
        limit_w.load(Ordering::SeqCst),
        80,
        "late 80W write must have actually landed on mock hardware before reconciliation"
    );

    // 4. Next tick reconciles the late 80W completion back to stock 150W and clears faults!
    let reconciled = eng.tick(false);
    assert_eq!(
        limit_w.load(Ordering::SeqCst),
        150,
        "R4-04: late GPU clamp must be reconciled back to boot default 150W"
    );
    assert!(
        !reconciled.faults.contains_key("restore"),
        "reconciled GPU must clear faults[\"restore\"]: {:?}",
        reconciled.faults
    );
    assert!(!reconciled.faults.contains_key("gpu"));
}

#[test]
fn r4_10_missing_and_malformed_proc_uptime_fail_safe_into_boot_grace() {
    // Helper running one scenario: boot 1 persists 65°C cap + 120W/140W limits, then mutates
    // `/proc/uptime` (removed or malformed) and restarts in the same boot with hot 76°C CPU.
    let verify_case = |name: &str, uptime_content: Option<&str>| {
        let fx = TempFixture::new(name);
        fx.write_rel("hwmon/hwmon10/temp1_input", "76000");

        {
            let eng1 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
            assert!(
                eng1.handle_request(Request::SetPowerField {
                    field: "cpu_pl1_w".into(),
                    value: serde_json::json!(120),
                })
                .ok
            );
            assert!(
                eng1.handle_request(Request::SetPowerField {
                    field: "cpu_pl2_w".into(),
                    value: serde_json::json!(140),
                })
                .ok
            );
            assert!(
                eng1.handle_request(Request::SetTempCap {
                    max_temp_c: Some(65),
                })
                .ok
            );
        }

        // Restore unclamped hardware baseline and corrupt or remove `/proc/uptime`.
        fx.write_rel(
            "powercap/intel-rapl:0/constraint_0_power_limit_uw",
            "120000000",
        );
        fx.write_rel(
            "powercap/intel-rapl:0/constraint_1_power_limit_uw",
            "140000000",
        );
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
            "120000000",
        );
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw",
            "140000000",
        );
        fx.write_rel("cpu/intel_pstate/max_perf_pct", "100");
        fx.write_rel("cpu/intel_pstate/no_turbo", "0");

        let uptime_path = fx.root.join("proc/uptime");
        match uptime_content {
            None => fs::remove_file(&uptime_path).unwrap(),
            Some(bad) => write(&uptime_path, bad),
        }

        // Same-boot restart MUST fail safe into 90s boot grace (ZERO clamping or anti-spike)!
        let eng2 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, early) = eng2.current_snapshot();
        assert_eq!(early.power.max_temp_c, Some(65));
        assert!(
            !early.power.thermal_guard_active,
            "{name}: persisted guard must defer when /proc/uptime is missing/malformed"
        );
        assert!(
            early
                .power
                .thermal_guard_note
                .as_deref()
                .unwrap_or("")
                .contains("Boot grace"),
            "{name}: expected Boot grace note, got: {:?}",
            early.power.thermal_guard_note
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "120000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "120000000"
        );

        // Once monotonic daemon elapsed time passes 90s, guard engages safely!
        eng2.advance_test_clock(Duration::from_secs(95));
        let after = eng2.tick(false);
        assert!(
            after.power.thermal_guard_active,
            "{name}: guard should activate once 90s monotonic fallback elapses"
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "30000000"
        );
    };

    verify_case("r4_10_missing_uptime", None);
    verify_case("r4_10_malformed_text_uptime", Some("not-a-number 0.0\n"));
    verify_case("r4_10_nan_uptime", Some("NaN 10.0\n"));
    verify_case("r4_10_neg_uptime", Some("-5.0 10.0\n"));
    verify_case("r4_10_inf_uptime", Some("inf 10.0\n"));
}

// ---------------------------------------------------------------------------
// 10. Round-6 Committee Fixes: R5-02, R5-03, R5-04, R5-06
// ---------------------------------------------------------------------------

struct EnforcedMaskAndDriftGpuBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    enforced_limit_w: Arc<AtomicU32>,
    /// 0 = normal apply, 1 = ignore write (stay at current), 2 = partial drift to 143W
    write_mode: Arc<AtomicU32>,
    write_calls: Arc<AtomicUsize>,
    default_w: u32,
    max_w: u32,
}

impl GpuBackend for EnforcedMaskAndDriftGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(50.0),
            watts_live: Some(40.0),
            util_pct: Some(25),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: Some(self.enforced_limit_w.load(Ordering::SeqCst)),
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        match self.write_mode.load(Ordering::SeqCst) {
            0 => self.mgmt_limit_w.store(watts, Ordering::SeqCst),
            1 => {}
            2 => self.mgmt_limit_w.store(143, Ordering::SeqCst),
            _ => {}
        }
        PowerSetOutcome::Ok
    }
}

#[test]
fn r5_02_management_vs_enforced_limit_and_tight_1w_restore_confirmation() {
    let fx = TempFixture::new("r5_02_mgmt_vs_enforced_and_1w_tol");
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let enforced_w = Arc::new(AtomicU32::new(150));
    let write_mode = Arc::new(AtomicU32::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));

    let mgmt_f = Arc::clone(&mgmt_w);
    let enf_f = Arc::clone(&enforced_w);
    let mode_f = Arc::clone(&write_mode);
    let calls_f = Arc::clone(&write_calls);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(EnforcedMaskAndDriftGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            enforced_limit_w: Arc::clone(&enf_f),
            write_mode: Arc::clone(&mode_f),
            write_calls: Arc::clone(&calls_f),
            default_w: 150,
            max_w: 175,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        write_fail_backoff: Duration::from_millis(45),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Clamp configured management limit to 120W while external `enforced_limit_w` stays 150W!
    let clamped = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(clamped.ok, "clamp failed: {:?}", clamped.error);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 120);
    assert_eq!(enforced_w.load(Ordering::SeqCst), 150);

    // 2. Ignore writes while `enforced_limit_w == 150` and `management_limit_w == 120`:
    //    Restore Stock MUST NOT let `enforced_limit_w == 150` mask the 120W management override!
    write_mode.store(1, Ordering::SeqCst);
    let calls_before = write_calls.load(Ordering::SeqCst);
    let stock1 = eng.handle_request(Request::ResetPowerStock);
    assert!(
        !stock1.ok,
        "R5-02: enforced_limit_w=150 MUST NOT mask management_limit_w=120 during Restore Stock"
    );
    assert!(
        write_calls.load(Ordering::SeqCst) > calls_before,
        "R5-02: Restore Stock must not take no-write shortcut when management_limit_w is 120W"
    );
    assert!(stock1.faults.contains_key("restore"));

    // 3. After backoff, simulate partial drift to 143W (7W shy of 150W — previously passed 8W tol!):
    //    MUST NOT confirm restoration or clear `pending_gpu_restore` / `faults["restore"]`!
    write_mode.store(2, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(55));
    let drifted = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 143);
    assert!(
        drifted
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w"),
        "R5-02: 143W readback for 150W target must NOT clear restore fault: {:?}",
        drifted.faults
    );

    // 4. Allow full convergence to 150W -> after backoff, fresh `management_limit_w == 150`
    //    confirms restoration and clears `faults["restore"]`!
    write_mode.store(0, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(55));
    let confirmed = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert!(
        !confirmed.faults.contains_key("restore"),
        "exact 150W management_limit_w readback must clear faults[\"restore\"]: {:?}",
        confirmed.faults
    );
}

struct RangeCustomGpuBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    write_calls: Arc<AtomicUsize>,
    min_w: u32,
    default_w: u32,
    max_w: u32,
    temp_c: f32,
}

impl GpuBackend for RangeCustomGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("Mock Adjustable Laptop GPU".into()),
            temp_c: Some(self.temp_c),
            watts_live: Some(35.0),
            util_pct: Some(20),
            clock_mhz: Some(1400),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_w),
            min_w: Some(self.min_w),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r5_03_stock_restore_exact_sub_80w_default_and_protective_override_declines_sub_floor_gpu() {
    // Part A: Adjustable GPU with min=40W, default=60W, max=100W.
    // Protective override writes 90W; Restore Stock & `--restore-defaults` MUST write exact 60W (NOT 80W)!
    {
        let fx = TempFixture::new("r5_03_stock_60w_default");
        let mgmt_w = Arc::new(AtomicU32::new(60));
        let writes = Arc::new(AtomicUsize::new(0));
        let mgmt_f = Arc::clone(&mgmt_w);
        let writes_f = Arc::clone(&writes);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(RangeCustomGpuBackend {
                mgmt_limit_w: Arc::clone(&mgmt_f),
                write_calls: Arc::clone(&writes_f),
                min_w: 40,
                default_w: 60,
                max_w: 100,
                temp_c: 55.0,
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(10),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            factory.clone(),
            worker_cfg,
        );

        let over = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(90),
        });
        assert!(over.ok, "90W override failed: {:?}", over.error);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 90);

        let stock = eng.handle_request(Request::ResetPowerStock);
        assert!(stock.ok, "stock restore failed: {:?}", stock.error);
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            60,
            "R5-03: stock restoration must write exact 60W factory default (NEVER clamp up to 80W)"
        );

        // Standalone `--restore-defaults --force-gpu` must ALSO restore exact 60W!
        mgmt_w.store(90, Ordering::SeqCst);
        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu_opts(
                sysfs, false, factory, worker_cfg, true,
            )
            .unwrap()
        );
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            60,
            "R5-03: standalone --restore-defaults must restore exact 60W factory default"
        );
    }

    // Part B: Adjustable GPU with min=25W, default=45W, max=50W (< MIN_SAFE_GPU_LIMIT_W = 80W).
    // Protective overrides MUST be declined with Err and ZERO hardware writes!
    {
        let fx = TempFixture::new("r5_03_decline_50w_max_gpu");
        let mgmt_w = Arc::new(AtomicU32::new(45));
        let writes = Arc::new(AtomicUsize::new(0));
        let mgmt_f = Arc::clone(&mgmt_w);
        let writes_f = Arc::clone(&writes);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(RangeCustomGpuBackend {
                mgmt_limit_w: Arc::clone(&mgmt_f),
                write_calls: Arc::clone(&writes_f),
                min_w: 25,
                default_w: 45,
                max_w: 50,
                temp_c: 78.0,
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let eng = ControlEngine::new_with_gpu(
            sysfs,
            &fx.config_path,
            false,
            factory,
            NvmlWorkerConfig::default(),
        );

        let manual = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(50),
        });
        assert!(
            !manual.ok,
            "R5-03: protective override on 50W-max GPU below safety floor must return Err"
        );
        assert!(
            manual
                .error
                .as_deref()
                .unwrap_or("")
                .contains("safety floor"),
            "expected safety floor refusal, got: {:?}",
            manual.error
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "R5-03: must perform ZERO GPU writes on sub-floor GPU"
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 45);

        // Thermal Guard with hot 78°C GPU MUST also decline GPU power override (0 GPU writes)
        // while still ramping fans to max!
        let guarded = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(guarded.ok);
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 45);
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");
    }
}

struct ReadbackLossDedupBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    hide_readback: Arc<AtomicBool>,
    write_calls: Arc<AtomicUsize>,
    default_w: u32,
    max_w: u32,
}

impl GpuBackend for ReadbackLossDedupBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let mgmt = if self.hide_readback.load(Ordering::SeqCst) {
            None
        } else {
            Some(self.mgmt_limit_w.load(Ordering::SeqCst))
        };
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(52.0),
            watts_live: Some(40.0),
            util_pct: Some(20),
            clock_mhz: Some(1500),
            management_limit_w: mgmt,
            enforced_limit_w: Some(150),
            default_w: Some(self.default_w),
            min_w: Some(80),
            max_w: Some(self.max_w),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        // Hardware actually applies the target, even though post-write readback is hidden!
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r5_04_missing_post_write_readback_deduplicates_per_tick_backs_off_and_reconciles_readonly() {
    let fx = TempFixture::new("r5_04_dedup_backoff_readonly_reconcile");
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let hide_rb = Arc::new(AtomicBool::new(false));
    let writes = Arc::new(AtomicUsize::new(0));

    let mgmt_f = Arc::clone(&mgmt_w);
    let hide_f = Arc::clone(&hide_rb);
    let writes_f = Arc::clone(&writes);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ReadbackLossDedupBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            hide_readback: Arc::clone(&hide_f),
            write_calls: Arc::clone(&writes_f),
            default_w: 150,
            max_w: 175,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        // Long backoff proves read-only reconciliation clears WITHOUT waiting for backoff!
        write_fail_backoff: Duration::from_secs(30),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Clamp GPU to 120W (write #1).
    let clamped = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(clamped.ok);
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    // 2. Hide post-write management readback and invoke ResetPowerStock:
    //    MUST execute AT MOST 1 restoration write in this tick (write #2, NOT #3!),
    //    enter bounded write backoff, and keep `faults["restore"]` active!
    hide_rb.store(true, Ordering::SeqCst);
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(!stock.ok);
    assert!(stock.faults.contains_key("restore"));
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "R5-04: ResetPowerStock + apply_power must perform at most 1 GPU write in the same tick"
    );

    // 3. Consecutive ticks while readback remains missing and inside 30s backoff MUST perform
    //    ZERO additional GPU writes!
    for _ in 0..4 {
        let s = eng.tick(false);
        assert!(s.faults.contains_key("restore"));
    }
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "R5-04: missing post-write readback must back off writes across consecutive ticks"
    );

    // 4. Live management readback recovers showing stock 150W (STILL inside the 30s write backoff):
    //    read-only fresh reconciliation clears `pending_gpu_restore` & `faults["restore"]` with
    //    ZERO additional hardware writes!
    hide_rb.store(false, Ordering::SeqCst);
    let reconciled = eng.tick(false);
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "R5-04: read-only reconciliation must clear pending restore with ZERO extra writes"
    );
    assert_eq!(reconciled.power.gpu_limit_w, Some(150));
    assert!(
        !reconciled.faults.contains_key("restore"),
        "read-only stock reconciliation must clear faults[\"restore\"]: {:?}",
        reconciled.faults
    );
}

#[test]
fn r5_06_unavailable_management_limit_reports_not_writable_and_uncap_skips_gpu_writes() {
    let fx = TempFixture::new("r5_06_unavailable_gpu_align");
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let hide_rb = Arc::new(AtomicBool::new(true));
    let writes = Arc::new(AtomicUsize::new(0));

    let mgmt_f = Arc::clone(&mgmt_w);
    let hide_f = Arc::clone(&hide_rb);
    let writes_f = Arc::clone(&writes);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ReadbackLossDedupBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            hide_readback: Arc::clone(&hide_f),
            write_calls: Arc::clone(&writes_f),
            default_w: 150,
            max_w: 175,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let eng = ControlEngine::new_with_gpu(
        sysfs,
        &fx.config_path,
        false,
        factory,
        NvmlWorkerConfig::default(),
    );
    let _sub = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();

    // 1. Live `management_limit_w` is None (`enforced_limit_w` is Some(150)):
    //    telemetry MUST report `gpu_limit_state == "unavailable"` AND `gpu_limit_writable == false`!
    let before = eng.tick(false);
    assert_eq!(before.power.gpu_limit_w, None);
    assert_eq!(before.power.gpu_limit_state.as_deref(), Some("unavailable"));
    assert!(
        !before.power.gpu_limit_writable,
        "R5-06: unavailable management_limit_w must report gpu_limit_writable == false"
    );
    assert!(!before.power.gpu_uncapped);

    // 2. UncapMaxWatts MUST skip GPU writes cleanly (0 writes) while still uncapping CPU!
    let uncap = eng.handle_request(Request::UncapMaxWatts);
    assert!(
        uncap.ok,
        "CPU uncap should succeed cleanly: {:?}",
        uncap.error
    );
    assert!(uncap.power.cpu_uncapped);
    assert!(!uncap.power.gpu_uncapped);
    assert!(!uncap.power.gpu_limit_writable);
    assert_eq!(uncap.power.gpu_limit_state.as_deref(), Some("unavailable"));
    assert_eq!(
        writes.load(Ordering::SeqCst),
        0,
        "R5-06: cmd_uncap_max_watts must execute ZERO GPU writes when management_limit_w is unavailable"
    );
    assert!(
        uncap
            .last_action_note
            .as_deref()
            .unwrap_or("")
            .contains("GPU limit unavailable")
    );

    // 3. Explicit manual GPU override MUST also decline with 0 writes while unavailable!
    let manual = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(!manual.ok);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// 11. Round-7 Committee Fixes: R6-02, R6-03, R6-04
// ---------------------------------------------------------------------------

#[test]
fn r6_02_thermal_guard_never_raises_60w_gpu_to_80w_while_overheating() {
    let fx = TempFixture::new("r6_02_no_raise_on_hot_gpu");
    // Keep CPU cool (50°C) so ONLY the overheating 78°C GPU drives Thermal Guard!
    fx.write_rel("hwmon/hwmon10/temp1_input", "50000");

    let mgmt_w = Arc::new(AtomicU32::new(60));
    let writes = Arc::new(AtomicUsize::new(0));
    let mgmt_f = Arc::clone(&mgmt_w);
    let writes_f = Arc::clone(&writes);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(RangeCustomGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            write_calls: Arc::clone(&writes_f),
            min_w: 40,
            default_w: 60,
            max_w: 100,
            temp_c: 78.0,
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let eng = ControlEngine::new_with_gpu(
        sysfs,
        &fx.config_path,
        false,
        factory,
        NvmlWorkerConfig::default(),
    );

    // Arm 65°C guard (`apply_thermal_guard(st, true)` with `force == true`!):
    // MUST NEVER write 80W (`MIN_SAFE_GPU_LIMIT_W`), MUST keep GPU at 60W with 0 GPU writes,
    // MUST ramp fan cooling protection to max (255), and MUST NOT falsely claim GPU clamped!
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok, "arm guard failed: {:?}", armed.error);
    assert_eq!(
        writes.load(Ordering::SeqCst),
        0,
        "R6-02: Thermal Guard MUST perform 0 GPU writes instead of raising 60W -> 80W"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 60);
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");
    assert!(
        !armed
            .power
            .thermal_guard_note
            .as_deref()
            .unwrap_or("")
            .contains("GPU clamped"),
        "R6-02: must not falsely report GPU clamped when no lowering occurred: {:?}",
        armed.power.thermal_guard_note
    );

    // Subsequent tick must ALSO keep 0 GPU writes and not arm GPU watchdog!
    let next = eng.tick(false);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 60);
    let (_, gpu_tier2_armed, _, _) = eng.guard_internal_counters_for_test();
    assert!(
        !gpu_tier2_armed,
        "R6-02: GPU tier-2 watchdog must not arm when GPU was never clamped"
    );
    assert!(
        !next
            .power
            .thermal_guard_note
            .as_deref()
            .unwrap_or("")
            .contains("GPU clamped")
    );
}

struct MissingConstraints200wGpuBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    expose_constraints: Arc<AtomicBool>,
    allow_200w_write: Arc<AtomicBool>,
    write_calls: Arc<AtomicUsize>,
}

impl GpuBackend for MissingConstraints200wGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let (min_w, max_w) = if self.expose_constraints.load(Ordering::SeqCst) {
            (Some(100), Some(220))
        } else {
            (None, None)
        };
        NvmlSnapshot {
            name: Some("NVIDIA Workstation 200W GPU".into()),
            temp_c: Some(50.0),
            watts_live: Some(45.0),
            util_pct: Some(20),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(200),
            min_w,
            max_w,
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        if self.allow_200w_write.load(Ordering::SeqCst) || watts < 200 {
            self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        }
        PowerSetOutcome::Ok
    }
}

#[test]
fn r6_03_missing_nvml_constraints_never_substitute_175w_and_restore_exact_200w_stock() {
    let fx = TempFixture::new("r6_03_no_synthetic_175w");
    let mgmt_w = Arc::new(AtomicU32::new(200));
    let expose_constraints = Arc::new(AtomicBool::new(true));
    let allow_200w = Arc::new(AtomicBool::new(false));
    let writes = Arc::new(AtomicUsize::new(0));

    let mgmt_f = Arc::clone(&mgmt_w);
    let exp_f = Arc::clone(&expose_constraints);
    let allow_f = Arc::clone(&allow_200w);
    let writes_f = Arc::clone(&writes);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(MissingConstraints200wGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            expose_constraints: Arc::clone(&exp_f),
            allow_200w_write: Arc::clone(&allow_f),
            write_calls: Arc::clone(&writes_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(10),
        write_fail_backoff: Duration::from_millis(45),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. With verified constraints, apply a 175W override (verified boot default on disk is 200W!).
    let clamped = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(175),
    });
    assert!(
        clamped.ok,
        "initial 175W override failed: {:?}",
        clamped.error
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 175);

    // 2. Now simulate NVML power-limit constraints failing (`min_w = None, max_w = None`)!
    expose_constraints.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(15));

    // Telemetry must report `gpu_limit_writable == false` and new overrides MUST be refused (0 writes)!
    let tele = eng.tick(false);
    assert!(!tele.power.gpu_limit_writable);
    assert_eq!(tele.power.gpu_limit_state.as_deref(), Some("unavailable"));
    let calls_before_refusal = writes.load(Ordering::SeqCst);
    let refused = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(
        !refused.ok,
        "R6-03: new GPU override must be refused when NVML constraints are missing"
    );
    assert_eq!(
        writes.load(Ordering::SeqCst),
        calls_before_refusal,
        "R6-03: refused override without constraints must execute 0 GPU writes"
    );

    // 3. Restore Stock while `management_limit_w == 175W` and constraints are missing:
    //    MUST NOT clamp 200W -> synthetic 175W or falsely clear restore at 175W!
    //    With `allow_200w == false`, hardware remains at 175W so Restore Stock MUST fail and
    //    retain `faults["restore"]`!
    let stock_fail = eng.handle_request(Request::ResetPowerStock);
    assert!(
        !stock_fail.ok,
        "R6-03: Restore Stock MUST NOT clear at 175W when verified boot default is 200W"
    );
    assert!(
        stock_fail
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("")
            .contains("gpu_limit_w")
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 175);

    // 4. Allow 200W writes to take effect -> after backoff, tick restores EXACT 200W (with
    //    constraints STILL `None`!) and clears `faults["restore"]`!
    allow_200w.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(55));
    let restored = eng.tick(false);
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        200,
        "R6-03: stock restoration must target exact 200W boot default even without constraints"
    );
    assert!(
        !restored.faults.contains_key("restore"),
        "confirmed 200W readback must clear faults[\"restore\"]: {:?}",
        restored.faults
    );

    // 5. Standalone `--restore-defaults --force-gpu` with missing constraints MUST ALSO restore exact 200W!
    mgmt_w.store(175, Ordering::SeqCst);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu_opts(
            sysfs, false, factory, worker_cfg, true,
        )
        .unwrap()
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 200);
}

struct PostWriteStallRestoreBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    stall_post_write_snap: Arc<AtomicBool>,
    apply_on_timed_out_write: Arc<AtomicBool>,
    stall_gate: Arc<(Mutex<bool>, Condvar)>,
    write_calls: Arc<AtomicUsize>,
    in_post_write: Arc<AtomicBool>,
}

impl GpuBackend for PostWriteStallRestoreBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        if self.in_post_write.swap(false, Ordering::SeqCst)
            && self.stall_post_write_snap.load(Ordering::SeqCst)
        {
            let (lock, cv) = &*self.stall_gate;
            let mut rel = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*rel {
                let (next, _) = cv
                    .wait_timeout(rel, Duration::from_secs(5))
                    .unwrap_or_else(|e| e.into_inner());
                rel = next;
            }
        }
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(50.0),
            watts_live: Some(40.0),
            util_pct: Some(20),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        if self.stall_post_write_snap.load(Ordering::SeqCst) {
            if self.apply_on_timed_out_write.load(Ordering::SeqCst) {
                self.mgmt_limit_w.store(watts, Ordering::SeqCst);
            }
            self.in_post_write.store(true, Ordering::SeqCst);
            return PowerSetOutcome::Ok;
        }
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r6_04_timed_out_stock_restore_enters_backoff_and_reconciles_readonly() {
    let fx = TempFixture::new("r6_04_timeout_backoff_readonly");
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let stall_post = Arc::new(AtomicBool::new(false));
    let apply_on_to = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let writes = Arc::new(AtomicUsize::new(0));
    let in_post = Arc::new(AtomicBool::new(false));

    let mgmt_f = Arc::clone(&mgmt_w);
    let stall_f = Arc::clone(&stall_post);
    let apply_f = Arc::clone(&apply_on_to);
    let gate_f = Arc::clone(&gate);
    let writes_f = Arc::clone(&writes);
    let post_f = Arc::clone(&in_post);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(PostWriteStallRestoreBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            stall_post_write_snap: Arc::clone(&stall_f),
            apply_on_timed_out_write: Arc::clone(&apply_f),
            stall_gate: Arc::clone(&gate_f),
            write_calls: Arc::clone(&writes_f),
            in_post_write: Arc::clone(&post_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(10),
        sample_expiry: Duration::from_secs(5),
        open_retry_interval: Duration::from_millis(50),
        // Long backoff verifies 0 repeated writes on consecutive ticks AND immediate read-only clear!
        write_fail_backoff: Duration::from_secs(30),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Clamp GPU to 120W (write #1).
    let clamped = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(120),
    });
    assert!(clamped.ok);
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    // 2. Stall post-write snapshot during ResetPowerStock -> caller times out in 25ms (write #2),
    //    sets `uncertain_write = true`, AND enters `TransientBackoff` (30s)!
    stall_post.store(true, Ordering::SeqCst);
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(!stock.ok);
    assert!(stock.faults.contains_key("restore"));
    assert_eq!(writes.load(Ordering::SeqCst), 2);

    // 3. Unblock worker (leaving hardware still at 120W initially) -> worker is no longer wedged,
    //    yet consecutive ticks MUST perform ZERO repeated blocking writes during 30s backoff!
    stall_post.store(false, Ordering::SeqCst);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(20));

    for _ in 0..4 {
        let s = eng.tick(false);
        assert!(
            s.faults.contains_key("restore"),
            "restore fault must persist while hardware is still 120W"
        );
    }
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "R6-04: timed-out stock restore MUST enter TransientBackoff and execute 0 extra writes"
    );

    // 4. Live `management_limit_w` now reports stock 150W (STILL within the 30s write backoff!):
    //    fresh read-only reconciliation MUST clear `pending_gpu_restore`, `managed_gpu`,
    //    `uncertain_write`, `TransientBackoff`, and `faults["restore"]` with 0 extra writes!
    mgmt_w.store(150, Ordering::SeqCst);
    let reconciled = eng.tick(false);
    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "R6-04: read-only reconciliation must clear pending restore with 0 extra writes"
    );
    assert_eq!(reconciled.power.gpu_limit_w, Some(150));
    assert!(
        !reconciled.faults.contains_key("restore"),
        "read-only stock reconciliation must clear faults[\"restore\"]: {:?}",
        reconciled.faults
    );
    assert!(!reconciled.faults.contains_key("gpu"));
}

struct ThermalDemandGpuBackend {
    temp_c: Arc<AtomicU32>,
    mgmt_limit_w: Arc<AtomicU32>,
    expose_mgmt_limit: Arc<AtomicBool>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for ThermalDemandGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let mgmt = self
            .expose_mgmt_limit
            .load(Ordering::SeqCst)
            .then(|| self.mgmt_limit_w.load(Ordering::SeqCst));
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c.load(Ordering::SeqCst) as f32),
            watts_live: Some(75.0),
            util_pct: Some(85),
            clock_mhz: Some(1500),
            management_limit_w: mgmt,
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r7_01_gpu_cooldown_and_probe_failure_preserve_active_clamp_without_upward_restore() {
    let fx = TempFixture::new("r7_01_gpu_thermal_demand");
    // Cool CPU so only GPU drives Thermal Guard tiers.
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(63));
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let expose_mgmt = Arc::new(AtomicBool::new(true));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let expose_f = Arc::clone(&expose_mgmt);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ThermalDemandGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            expose_mgmt_limit: Arc::clone(&expose_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(80),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Warm GPU (63°C under 65°C cap -> tier 1): lowers 150W -> 95W!
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok, "arming 65°C guard failed: {:?}", armed.error);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 95);
    assert_eq!(*history.lock().unwrap(), vec![95]);
    assert_eq!(eng.gpu_guard_state_for_test(), (1, true, true, false));

    // 2. GPU crosses ceiling (70°C -> tier 2 requesting 80W) INSIDE 80ms write cooldown:
    //    cooldown blocks 80W write; MUST preserve tier 1 + thermal demand + watchdog and execute
    //    ZERO upward writes (NEVER restoring 150W while overheated)!
    temp_c.store(70, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let during_cooldown = eng.tick(false);
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        95,
        "R7-01: GPU must remain clamped at 95W during write cooldown (NEVER restored to 150W)"
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec![95],
        "R7-01: cooldown skip must trigger 0 upward writes"
    );
    assert_eq!(eng.gpu_guard_state_for_test(), (1, true, true, false));
    assert!(
        eng.guard_internal_counters_for_test().1,
        "R7-01: tier-2 GPU watchdog must arm and stay active across cooldown skips"
    );
    assert!(during_cooldown.power.thermal_guard_active);

    // 3. Explicit upward `SetPowerField("gpu_limit_w", 150)` and clear while overheated MUST ALSO
    //    suppress upward writes while `gpu_thermal_demand_active == true`!
    let set_up = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(150),
    });
    assert!(set_up.ok);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 95);
    assert_eq!(*history.lock().unwrap(), vec![95]);
    let clear_gpu = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::Value::Null,
    });
    assert!(clear_gpu.ok);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 95);
    assert_eq!(*history.lock().unwrap(), vec![95]);

    // 4. Once cooldown expires, tier 2 lowers 95W -> 80W cleanly!
    thread::sleep(Duration::from_millis(85));
    let tier2 = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert_eq!(*history.lock().unwrap(), vec![95, 80]);
    assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    assert!(tier2.power.thermal_guard_active);

    // 5. Failed writability probe (`management_limit_w = None`) while still overheated (70°C):
    //    MUST preserve tier 2, thermal demand, and watchdog with ZERO upward writes!
    expose_mgmt.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let _probe_fail = eng.tick(false);
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        80,
        "R7-01: failed writability probe while overheated must NOT restore stock power"
    );
    assert_eq!(*history.lock().unwrap(), vec![95, 80]);
    assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    assert!(
        eng.guard_internal_counters_for_test().1,
        "R7-01: failed writability probe must NOT reset the 120s GPU watchdog"
    );

    // 6. Probe recovers + GPU cools safely below cap - 7°C (55°C <= 58°C):
    //    thermal demand clears and GPU restores cleanly to 150W!
    expose_mgmt.store(true, Ordering::SeqCst);
    temp_c.store(55, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let cooled = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![95, 80, 150]);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    assert!(!cooled.faults.contains_key("restore"));
}

struct ConflictingCeilingGpuBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    min_limit_w: Arc<AtomicU32>,
    max_limit_w: Arc<AtomicU32>,
    default_limit_w: u32,
    write_calls: Arc<AtomicUsize>,
}

impl GpuBackend for ConflictingCeilingGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA Workstation GPU".into()),
            temp_c: Some(48.0),
            watts_live: Some(40.0),
            util_pct: Some(15),
            clock_mhz: Some(1400),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(self.default_limit_w),
            min_w: Some(self.min_limit_w.load(Ordering::SeqCst)),
            max_w: Some(self.max_limit_w.load(Ordering::SeqCst)),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r7_04_conflicting_constraints_preserve_200w_restore_and_sub_floor_gpu_reports_not_writable() {
    // Part A: Recorded 200W factory default with subsequently conflicting 175W constraint ceiling
    // and 175W live reading MUST NOT clear `managed_gpu` / `pending_gpu_restore` at 175W!
    {
        let fx = TempFixture::new("r7_04_conflicting_ceiling");
        let mgmt_w = Arc::new(AtomicU32::new(200));
        let min_w = Arc::new(AtomicU32::new(80));
        let max_w = Arc::new(AtomicU32::new(220));
        let writes = Arc::new(AtomicUsize::new(0));

        let mgmt_f = Arc::clone(&mgmt_w);
        let min_f = Arc::clone(&min_w);
        let max_f = Arc::clone(&max_w);
        let writes_f = Arc::clone(&writes);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ConflictingCeilingGpuBackend {
                mgmt_limit_w: Arc::clone(&mgmt_f),
                min_limit_w: Arc::clone(&min_f),
                max_limit_w: Arc::clone(&max_f),
                default_limit_w: 200,
                write_calls: Arc::clone(&writes_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Apply 175W override while 200W boot default is verified on disk.
        let ov = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(175),
        });
        assert!(ov.ok, "175W override failed: {:?}", ov.error);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 175);
        assert_eq!(writes.load(Ordering::SeqCst), 1);

        // Shrink reported hardware ceiling to conflicting 175W while live limit is 175W!
        max_w.store(175, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));

        let stock = eng.handle_request(Request::ResetPowerStock);
        assert!(
            !stock.ok,
            "R7-04: Restore Stock MUST NOT falsely succeed at 175W when verified default is 200W"
        );
        let rf = stock
            .faults
            .get("restore")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            rf.contains("gpu_limit_w") && rf.contains("conflict"),
            "R7-04: faults[\"restore\"] must surface conflicting constraints: {rf:?}"
        );
        let (_, _, managed_gpu, pending_restore) = eng.gpu_guard_state_for_test();
        assert!(
            managed_gpu && pending_restore,
            "R7-04: managed_gpu and pending_gpu_restore MUST remain true at conflicting 175W ceiling"
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            1,
            "conflicting constraints must not issue a clamped 175W write"
        );

        // Constraints recover to 80..=220W -> next tick writes exact 200W and clears restore state!
        max_w.store(220, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));
        let recovered = eng.tick(false);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 200);
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        assert!(
            !recovered.faults.contains_key("restore"),
            "confirmed 200W readback must clear faults[\"restore\"]: {:?}",
            recovered.faults
        );
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    }

    // Part B: 25–50W GPU (`max_w < MIN_SAFE_GPU_LIMIT_W = 80W`) MUST consistently report
    // `probe_gpu_writable() == false` and `power_telemetry().gpu_limit_writable == false`!
    {
        let fx = TempFixture::new("r7_04_sub_floor_not_writable");
        let mgmt_w = Arc::new(AtomicU32::new(45));
        let min_w = Arc::new(AtomicU32::new(25));
        let max_w = Arc::new(AtomicU32::new(50));
        let writes = Arc::new(AtomicUsize::new(0));

        let mgmt_f = Arc::clone(&mgmt_w);
        let min_f = Arc::clone(&min_w);
        let max_f = Arc::clone(&max_w);
        let writes_f = Arc::clone(&writes);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ConflictingCeilingGpuBackend {
                mgmt_limit_w: Arc::clone(&mgmt_f),
                min_limit_w: Arc::clone(&min_f),
                max_limit_w: Arc::clone(&max_f),
                default_limit_w: 45,
                write_calls: Arc::clone(&writes_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            ..NvmlWorkerConfig::default()
        };

        let mut hw = Hardware::new_with_gpu(sysfs.clone(), false, factory.clone(), worker_cfg);
        let gpu_snap = hw.read_gpu();
        assert!(gpu_snap.is_some());
        assert!(
            !hw.probe_gpu_writable(),
            "R7-04: probe_gpu_writable() must return false for a 25–50W GPU below 80W floor"
        );
        assert!(
            !hw.power_telemetry(gpu_snap.as_ref(), false)
                .gpu_limit_writable,
            "R7-04: power_telemetry(check_gpu_write=false).gpu_limit_writable must be false"
        );
        assert!(
            !hw.power_telemetry(gpu_snap.as_ref(), true)
                .gpu_limit_writable,
            "R7-04: power_telemetry(check_gpu_write=true).gpu_limit_writable must be false"
        );

        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);
        let _sub = eng.try_acquire_subscriber(MAX_SUBSCRIBERS).unwrap();
        let snap = eng.tick(false);
        assert!(!snap.power.gpu_limit_writable);
        assert_eq!(snap.power.gpu_limit_state.as_deref(), Some("locked"));
        let denied = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(50),
        });
        assert!(!denied.ok);
        assert_eq!(writes.load(Ordering::SeqCst), 0);
    }
}

struct DelayedInitialClampGpuBackend {
    temp_c: Arc<AtomicU32>,
    mgmt_limit_w: Arc<AtomicU32>,
    block_first_write: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for DelayedInitialClampGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c.load(Ordering::SeqCst) as f32),
            watts_live: Some(75.0),
            util_pct: Some(90),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if self.block_first_write.swap(false, Ordering::SeqCst) {
            let (lock, cv) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let (next, _) = cv
                    .wait_timeout(released, Duration::from_secs(5))
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
            }
        }
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r8_01_delayed_initial_gpu_clamp_reconciles_while_armed_and_fires_120s_watchdog() {
    let fx = TempFixture::new("r8_01_delayed_initial_clamp_watchdog");
    // Cool CPU so only GPU drives Thermal Guard tiers & watchdog.
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let block_first = Arc::new(AtomicBool::new(true));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let block_f = Arc::clone(&block_first);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(DelayedInitialClampGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            block_first_write: Arc::clone(&block_f),
            gate: Arc::clone(&gate_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(10),
        sample_expiry: Duration::from_secs(5),
        open_retry_interval: Duration::from_millis(50),
        // Long backoff verifies reconciliation succeeds IMMEDIATELY on fresh readback!
        write_fail_backoff: Duration::from_secs(30),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C Thermal Guard while GPU is 78°C / 150W -> dispatches initial 80W clamp which
    //    times out at 25ms (`gpu_guard_tier == 0`, `pending_gpu_clamp_tier == 2`, original `t0`).
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok, "arming guard failed: {:?}", armed.error);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, true, true, false));
    let (pending_tier, pending_target, pending_since, tier2_since_before) =
        eng.pending_gpu_clamp_for_test();
    assert_eq!(pending_tier, 2);
    assert_eq!(pending_target, Some(80));
    assert!(
        pending_since.is_some(),
        "R8-01: original dispatch timestamp must be recorded on uncertain initial clamp"
    );
    assert!(tier2_since_before.is_none());

    // 2. Let the delayed worker write land (`150W -> 80W`) while GPU stays overheated at 78°C!
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    for _ in 0..40 {
        if mgmt_w.load(Ordering::SeqCst) == 80 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    // Allow worker to finish post-write snapshot and clear `in_flight`.
    thread::sleep(Duration::from_millis(20));

    // 3. Advance clock by 20s (still inside 30s TransientBackoff!) and tick:
    //    recovered telemetry reads 80W -> MUST immediately promote `gpu_guard_tier = 2`,
    //    mark `pending_gpu_restore = true`, and preserve ORIGINAL dispatch `pending_since` on
    //    `gpu_tier2_since`!
    eng.advance_test_clock(Duration::from_secs(20));
    let reconciled = eng.tick(false);
    assert_eq!(reconciled.power.max_temp_c, Some(65));
    assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, true));
    let (p_tier_after, p_target_after, p_since_after, tier2_since_after) =
        eng.pending_gpu_clamp_for_test();
    assert_eq!(p_tier_after, 0);
    assert_eq!(p_target_after, None);
    assert_eq!(p_since_after, None);
    assert_eq!(
        tier2_since_after, pending_since,
        "R8-01: reconciled tier-2 watchdog MUST inherit original dispatch timestamp (not recovery time)"
    );
    assert_eq!(*history.lock().unwrap(), vec![80]);

    // 4. Advance clock by 100s (total 120s since ORIGINAL dispatch `t0`, only 100s since recovery):
    //    120s GPU watchdog MUST fire on schedule and restore GPU back to 150W stock!
    eng.advance_test_clock(Duration::from_secs(100));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R8-01: 120s GPU watchdog must auto-release on schedule from original dispatch timestamp"
    );
    assert!(
        released
            .faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("")
            .contains("Auto-released"),
        "expected watchdog auto-release notice, got: {:?}",
        released.faults
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
}

#[test]
fn r8_01_between_tick_gpu_overheat_blocks_upward_manual_write_and_preserves_immediate_clamp() {
    // Sub-case A: Between-tick spike -> `UncapMaxWatts` is refused without burning 5s cooldown,
    // `gpu_thermal_demand_active` latches true, and immediate guard tick clamps straight to 80W!
    {
        let fx = TempFixture::new("r8_01_between_tick_uncap");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(48));
        let mgmt_w = Arc::new(AtomicU32::new(120));
        let expose_mgmt = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let expose_f = Arc::clone(&expose_mgmt);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ThermalDemandGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                expose_mgmt_limit: Arc::clone(&expose_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        // Use the REAL 5-second write cooldown + 1s cache TTL to prove fresh check bypasses cache
        // AND does not burn the 5s cooldown!
        let worker_cfg = NvmlWorkerConfig::default();
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Arm 65°C guard while GPU is cool (48°C): `gpu_guard_tier == 0`, demand == false, 0 writes.
        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
        assert!(history.lock().unwrap().is_empty());

        // GPU spikes to 78°C BETWEEN ticks (cache still holds 48°C, demand still false!).
        temp_c.store(78, Ordering::SeqCst);

        // Manual `UncapMaxWatts` MUST refuse (0 GPU writes, guard preserved, demand latched)!
        let uncap = eng.handle_request(Request::UncapMaxWatts);
        assert!(
            !uncap.ok,
            "R8-01: UncapMaxWatts must be refused when live GPU temp is overheated under active guard"
        );
        assert_eq!(uncap.power.max_temp_c, Some(65));
        assert!(
            history.lock().unwrap().is_empty(),
            "R8-01: refused Uncap must execute 0 GPU writes and not burn 5s cooldown"
        );
        assert!(eng.gpu_guard_state_for_test().1);

        // Immediate guard tick (NO waiting 5s!) clamps straight to 80W!
        let clamped = eng.tick(false);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        assert_eq!(*history.lock().unwrap(), vec![80]);
        assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
        assert!(clamped.power.thermal_guard_active);
    }

    // Sub-case B: Between-tick spike -> manual `SetPowerField("gpu_limit_w", 150)` suppresses
    // the upward 150W write without burning 5s cooldown, latches demand, and clamps to 80W!
    {
        let fx = TempFixture::new("r8_01_between_tick_set_field");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(48));
        let mgmt_w = Arc::new(AtomicU32::new(120));
        let expose_mgmt = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let expose_f = Arc::clone(&expose_mgmt);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ThermalDemandGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                expose_mgmt_limit: Arc::clone(&expose_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        // Full 5s write cooldown + 1s cache TTL!
        let worker_cfg = NvmlWorkerConfig::default();
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));

        // GPU spikes to 78°C BETWEEN ticks!
        temp_c.store(78, Ordering::SeqCst);

        // Manual `SetPowerField("gpu_limit_w", 150)` MUST NOT write 150W or burn the 5s cooldown;
        // it latches demand and lets Thermal Guard immediately clamp 120W -> 80W!
        let _set_up = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(150),
        });
        assert_eq!(
            *history.lock().unwrap(),
            vec![80],
            "R8-01: SetPowerField(150) during between-tick overheat must NEVER write 150W and must immediately clamp to 80W"
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    }

    // Sub-case C: Between-tick spike -> `ResetPowerStock` (with guard preserved) suppresses upward
    // 150W stock restore without burning 5s cooldown and immediately clamps 110W -> 80W!
    {
        let fx = TempFixture::new("r8_01_between_tick_reset_stock");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(48));
        let mgmt_w = Arc::new(AtomicU32::new(150));
        let expose_mgmt = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let expose_f = Arc::clone(&expose_mgmt);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ThermalDemandGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                expose_mgmt_limit: Arc::clone(&expose_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            write_cooldown: Duration::from_millis(60),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Set 110W override while cool (`managed_gpu = true`), arm 65°C guard, let cooldown expire.
        assert!(
            eng.handle_request(Request::SetPowerField {
                field: "gpu_limit_w".into(),
                value: serde_json::json!(110),
            })
            .ok
        );
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        thread::sleep(Duration::from_millis(75));
        assert_eq!(*history.lock().unwrap(), vec![110]);
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, true, false));

        // GPU spikes to 78°C BETWEEN ticks!
        temp_c.store(78, Ordering::SeqCst);

        // `ResetPowerStock` preserves 65°C guard -> MUST NOT restore 150W upward or burn cooldown,
        // and immediate guard evaluation clamps 110W -> 80W!
        let _stock = eng.handle_request(Request::ResetPowerStock);
        assert_eq!(
            *history.lock().unwrap(),
            vec![110, 80],
            "R8-01: ResetPowerStock during between-tick overheat must NEVER restore 150W and must clamp to 80W"
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    }
}

#[test]
fn r8_04_fixed_conflicting_constraints_do_not_report_restore_success_and_refresh_recovers() {
    let fx = TempFixture::new("r8_04_fixed_175_vs_200_stock");
    let mgmt_w = Arc::new(AtomicU32::new(200));
    let min_w = Arc::new(AtomicU32::new(80));
    let max_w = Arc::new(AtomicU32::new(200));
    let writes = Arc::new(AtomicUsize::new(0));

    let mgmt_f = Arc::clone(&mgmt_w);
    let min_f = Arc::clone(&min_w);
    let max_f = Arc::clone(&max_w);
    let writes_f = Arc::clone(&writes);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ConflictingCeilingGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            min_limit_w: Arc::clone(&min_f),
            max_limit_w: Arc::clone(&max_f),
            default_limit_w: 200,
            write_calls: Arc::clone(&writes_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. Apply 175W override while verified 200W boot default is persisted on disk.
    let ov = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(175),
    });
    assert!(ov.ok, "175W override failed: {:?}", ov.error);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 175);
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    // 2. Collapse NVML constraints to FIXED `175..=175W` (`lo == hi == 175`, conflicting with
    //    verified 200W stock!). Also probe telemetry to verify `probe_gpu_writable()` does NOT
    //    permanently poison `PermanentUnsupported`!
    min_w.store(175, Ordering::SeqCst);
    max_w.store(175, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let _tele = eng.tick(false);

    // 3. Daemon `ResetPowerStock` MUST fail (never suppress as PermanentUnsupported), retain
    //    `pending_gpu_restore = true`, `managed_gpu = true`, and surface `faults["restore"]`!
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(
        !stock.ok,
        "R8-04: daemon Restore Stock MUST NOT report success under fixed 175-175W vs 200W stock"
    );
    let rf = stock
        .faults
        .get("restore")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        rf.contains("gpu_limit_w") && rf.contains("conflict"),
        "R8-04: faults[\"restore\"] must report conflicting constraints: {rf:?}"
    );
    let (_, _, managed_gpu, pending_restore) = eng.gpu_guard_state_for_test();
    assert!(managed_gpu && pending_restore);

    // 4. Standalone `--restore-defaults` (`restore_boot_defaults_from_disk_with_gpu`) AND
    //    `restore_hardware_defaults` MUST ALSO fail (NEVER suppress fixed 175-175W as success)!
    let cli_restore = Hardware::restore_boot_defaults_from_disk_with_gpu(
        sysfs.clone(),
        false,
        factory.clone(),
        worker_cfg,
    );
    assert!(
        cli_restore.is_err(),
        "R8-04: --restore-defaults MUST return Err (exit 1) when 175-175W conflicts with 200W stock"
    );
    let mut direct_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory.clone(), worker_cfg);
    let mut direct_defaults = crate::hardware::HardwareDefaults {
        gpu_default_w: Some(200),
        ..Default::default()
    };
    assert!(
        direct_hw
            .restore_hardware_defaults(&direct_defaults)
            .is_err(),
        "R8-04: restore_hardware_defaults MUST return Err on unverified 175W vs 200W stock"
    );

    // Also verify fixed `175..=175W` matching `175W` default STILL rejects mismatched live `80W`!
    mgmt_w.store(80, Ordering::SeqCst);
    direct_defaults.gpu_default_w = Some(175);
    assert!(
        direct_hw
            .restore_hardware_defaults(&direct_defaults)
            .is_err(),
        "R8-04: fixed 175-175W with 175W stock must still fail when live management_limit_w is 80W"
    );
    // And confirms success ONLY when live `management_limit_w` actually reads 175W ± 1W!
    mgmt_w.store(175, Ordering::SeqCst);
    assert!(
        direct_hw
            .restore_hardware_defaults(&direct_defaults)
            .is_ok(),
        "R8-04: fixed 175-175W with live management_limit_w == 175W verifies restored stock"
    );

    // 5. Dynamically refresh constraints back to `80..=200W` -> daemon recovers automatically on
    //    next tick, writes 200W, verifies fresh 200W readback, and clears `faults["restore"]`!
    min_w.store(80, Ordering::SeqCst);
    max_w.store(200, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let recovered = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 200);
    assert!(
        !recovered.faults.contains_key("restore"),
        "R8-04: dynamic constraint refresh to 80-200W must restore 200W and clear faults[\"restore\"]: {:?}",
        recovered.faults
    );
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));

    // And standalone `--restore-defaults --force-gpu` also succeeds once constraints refresh to 80..=200W!
    mgmt_w.store(175, Ordering::SeqCst);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu_opts(
            sysfs, false, factory, worker_cfg, true,
        )
        .unwrap()
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 200);
}

#[test]
fn r8_04_nvml_client_refreshes_constraints_dynamically_without_stale_cache() {
    use std::ffi::{c_uint, c_void};

    static MOCK_MIN_MW: AtomicU32 = AtomicU32::new(175_000);
    static MOCK_MAX_MW: AtomicU32 = AtomicU32::new(175_000);
    static MOCK_CONSTRAINTS_RC: AtomicU32 = AtomicU32::new(0);
    static MOCK_MGMT_MW: AtomicU32 = AtomicU32::new(175_000);

    extern "C" fn mock_get_constraints(
        _dev: *mut c_void,
        min_mw: *mut c_uint,
        max_mw: *mut c_uint,
    ) -> c_uint {
        let rc = MOCK_CONSTRAINTS_RC.load(Ordering::SeqCst);
        if rc == 0 {
            // SAFETY: Valid pointers passed by `NvmlClient::refresh_constraints`.
            unsafe {
                *min_mw = MOCK_MIN_MW.load(Ordering::SeqCst);
                *max_mw = MOCK_MAX_MW.load(Ordering::SeqCst);
            }
        }
        rc
    }

    extern "C" fn mock_get_power_limit(_dev: *mut c_void, mw: *mut c_uint) -> c_uint {
        // SAFETY: Valid pointer passed by `NvmlClient::snapshot`.
        unsafe {
            *mw = MOCK_MGMT_MW.load(Ordering::SeqCst);
        }
        0
    }

    MOCK_MIN_MW.store(175_000, Ordering::SeqCst);
    MOCK_MAX_MW.store(175_000, Ordering::SeqCst);
    MOCK_CONSTRAINTS_RC.store(0, Ordering::SeqCst);
    MOCK_MGMT_MW.store(175_000, Ordering::SeqCst);

    let client = crate::nvml::NvmlClient::new_mock_for_test(
        Some("Mock NVML GPU".into()),
        Some(200),
        Some(mock_get_power_limit),
        Some(mock_get_constraints),
        None,
    );

    // 1. Initially observes fixed 175..=175W.
    let s1 = client.snapshot();
    assert_eq!((s1.min_w, s1.max_w), (Some(175), Some(175)));
    assert_eq!(s1.management_limit_w, Some(175));
    assert_eq!(s1.default_w, Some(200));

    // 2. When NVML returns an error code, returns `(None, None)` instead of stale 175..=175W!
    MOCK_CONSTRAINTS_RC.store(3, Ordering::SeqCst);
    let s2 = client.snapshot();
    assert_eq!((s2.min_w, s2.max_w), (None, None));
    assert_eq!(client.refresh_constraints(), (None, None));

    // 3. When NVML recovers with expanded 80..=200W constraints, `snapshot()` and
    //    `refresh_constraints()` immediately observe the new bounds WITHOUT reopening NVML!
    MOCK_MIN_MW.store(80_000, Ordering::SeqCst);
    MOCK_MAX_MW.store(200_000, Ordering::SeqCst);
    MOCK_CONSTRAINTS_RC.store(0, Ordering::SeqCst);
    let s3 = client.snapshot();
    assert_eq!((s3.min_w, s3.max_w), (Some(80), Some(200)));
    assert_eq!(client.refresh_constraints(), (Some(80), Some(200)));

    // 4. Invalid bounds (`min == 0` or `max < min`) fail closed to `(None, None)`.
    assert_eq!(
        crate::nvml::parse_power_constraints_w(Some((0, 200_000))),
        (None, None)
    );
    assert_eq!(
        crate::nvml::parse_power_constraints_w(Some((200_000, 150_000))),
        (None, None)
    );
}

struct ShiftingFloorDelayedGpuBackend {
    temp_c: Arc<AtomicU32>,
    mgmt_limit_w: Arc<AtomicU32>,
    min_limit_w: Arc<AtomicU32>,
    shift_min_to_90_on_second_snap: Arc<AtomicBool>,
    snap_count: Arc<AtomicUsize>,
    block_first_write: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for ShiftingFloorDelayedGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let idx = self.snap_count.fetch_add(1, Ordering::SeqCst);
        if self.shift_min_to_90_on_second_snap.load(Ordering::SeqCst) && idx >= 1 {
            self.min_limit_w.store(90, Ordering::SeqCst);
        }
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c.load(Ordering::SeqCst) as f32),
            watts_live: Some(75.0),
            util_pct: Some(90),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(self.min_limit_w.load(Ordering::SeqCst)),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if self.block_first_write.swap(false, Ordering::SeqCst) {
            let (lock, cv) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let (next, _) = cv
                    .wait_timeout(released, Duration::from_secs(5))
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
            }
        }
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r9_01_extended_stall_across_sensor_loss_and_90w_normalized_target_reconcile_watchdog() {
    // Part A: Extended 3+ tick worker stall triggers GPU sensor-loss branch while stalled, yet
    // MUST preserve `pending_gpu_clamp_*` and release at `original_dispatch + 120s` once unblocked!
    {
        let fx = TempFixture::new("r9_01_extended_stall_sensor_loss");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(78));
        let mgmt_w = Arc::new(AtomicU32::new(150));
        let block_first = Arc::new(AtomicBool::new(true));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let block_f = Arc::clone(&block_first);
        let gate_f = Arc::clone(&gate);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(DelayedInitialClampGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                block_first_write: Arc::clone(&block_f),
                gate: Arc::clone(&gate_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            read_timeout: Duration::from_millis(20),
            write_timeout: Duration::from_millis(20),
            cache_ttl: Duration::from_millis(5),
            sample_expiry: Duration::from_millis(10),
            open_retry_interval: Duration::from_millis(50),
            write_fail_backoff: Duration::from_secs(30),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        let (p_tier, p_target, p_since, _) = eng.pending_gpu_clamp_for_test();
        assert_eq!((p_tier, p_target), (2, Some(80)));
        assert!(p_since.is_some());

        // Stay stalled across 4 full ticks (>= SENSOR_LOSS_MAX_TICKS = 3)!
        for _ in 0..4 {
            let _ = eng.tick(false);
        }
        let (p_tier_mid, p_target_mid, p_since_mid, _) = eng.pending_gpu_clamp_for_test();
        assert_eq!(
            (p_tier_mid, p_target_mid, p_since_mid),
            (2, Some(80), p_since),
            "R9-01: pending_gpu_clamp_* MUST survive 3+ stalled sensor-loss ticks"
        );

        // Unblock worker so delayed 80W write lands while GPU stays 78°C.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        for _ in 0..40 {
            if mgmt_w.load(Ordering::SeqCst) == 80 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        thread::sleep(Duration::from_millis(20));

        // Advance 20s and tick -> reconciles immediately with ORIGINAL `p_since`!
        eng.advance_test_clock(Duration::from_secs(20));
        let rec = eng.tick(false);
        assert_eq!(rec.power.max_temp_c, Some(65));
        assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, true));
        assert_eq!(eng.pending_gpu_clamp_for_test().3, p_since);
        assert!(!rec.faults.contains_key("restore"));

        // Advance 100s (total 120s from original dispatch `p_since`) -> watchdog fires on schedule!
        eng.advance_test_clock(Duration::from_secs(100));
        let released = eng.tick(false);
        assert_eq!(released.power.max_temp_c, None);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
        assert_eq!(*history.lock().unwrap(), vec![80, 150]);
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    }

    // Part B: Hardware-normalized 90W target under `90–175W` bounds (even when cached read saw
    // 80W so engine requested 80W and hardware normalized dispatch to 90W!) MUST reconcile at 90W
    // and fire the 120s watchdog at `original_dispatch + 120s`!
    {
        let fx = TempFixture::new("r9_01_90w_normalized_target");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(78));
        let mgmt_w = Arc::new(AtomicU32::new(150));
        let min_w = Arc::new(AtomicU32::new(80));
        let shift_min = Arc::new(AtomicBool::new(true));
        let snap_count = Arc::new(AtomicUsize::new(0));
        let block_first = Arc::new(AtomicBool::new(true));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let min_f = Arc::clone(&min_w);
        let shift_f = Arc::clone(&shift_min);
        let snaps_f = Arc::clone(&snap_count);
        let block_f = Arc::clone(&block_first);
        let gate_f = Arc::clone(&gate);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ShiftingFloorDelayedGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                min_limit_w: Arc::clone(&min_f),
                shift_min_to_90_on_second_snap: Arc::clone(&shift_f),
                snap_count: Arc::clone(&snaps_f),
                block_first_write: Arc::clone(&block_f),
                gate: Arc::clone(&gate_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            read_timeout: Duration::from_millis(25),
            write_timeout: Duration::from_millis(25),
            cache_ttl: Duration::from_secs(1),
            sample_expiry: Duration::from_secs(5),
            open_retry_interval: Duration::from_millis(50),
            write_fail_backoff: Duration::from_secs(30),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Engine requests 80W; fresh dispatch inside Hardware sees `min_w == 90W` and dispatches
        // normalized 90W, then times out!
        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        let (p_tier, p_target, p_since, _) = eng.pending_gpu_clamp_for_test();
        assert_eq!(p_tier, 2);
        assert_eq!(
            p_target,
            Some(90),
            "R9-01: pending_gpu_clamp_target_w must record hardware-normalized 90W dispatch target"
        );
        assert!(p_since.is_some());

        // Release worker so 90W lands while GPU stays 78°C.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        for _ in 0..40 {
            if mgmt_w.load(Ordering::SeqCst) == 90 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 90);
        thread::sleep(Duration::from_millis(20));

        // Advance 20s and tick -> reconciles 90W against normalized target 90W with original `p_since`!
        eng.advance_test_clock(Duration::from_secs(20));
        let rec = eng.tick(false);
        assert_eq!(rec.power.max_temp_c, Some(65));
        assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, true));
        assert_eq!(eng.pending_gpu_clamp_for_test(), (0, None, None, p_since));
        assert_eq!(*history.lock().unwrap(), vec![90]);

        // Advance 100s -> 120s watchdog fires on schedule and restores 150W stock!
        eng.advance_test_clock(Duration::from_secs(100));
        let released = eng.tick(false);
        assert_eq!(released.power.max_temp_c, None);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
        assert_eq!(*history.lock().unwrap(), vec![90, 150]);
        assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    }
}

#[test]
fn r9_02_external_81w_limit_unchanged_never_claimed_or_raised_to_stock() {
    let fx = TempFixture::new("r9_02_external_81w_unchanged");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    // Stock default is 150W, but an external controller already lowered live limit to 81W!
    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(81));
    let expose_mgmt = Arc::new(AtomicBool::new(true));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let expose_f = Arc::clone(&expose_mgmt);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ThermalDemandGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            expose_mgmt_limit: Arc::clone(&expose_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. Arm 65°C guard (`force == true`) while GPU is 78°C -> guard requests 80W, hardware
    //    short-circuits as `GpuClampOutcome::Unchanged(81)` (0 hardware writes)!
    //    MUST NOT claim `managed_gpu = true`, `gpu_guard_tier > 0`, or arm `gpu_tier2_since`!
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    assert!(
        history.lock().unwrap().is_empty(),
        "R9-02: unchanged 81W external limit must trigger 0 hardware writes"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 81);
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (0, true, false, false),
        "R9-02: MUST NOT claim gpu_guard_tier or managed_gpu on unchanged external 81W limit"
    );
    assert!(
        !eng.guard_internal_counters_for_test().1,
        "R9-02: MUST NOT arm GPU tier-2 watchdog on unchanged external limit"
    );
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");

    // 2. GPU cools to 50°C -> MUST NOT raise external 81W limit to 150W!
    temp_c.store(50, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let _cooled = eng.tick(false);
    assert!(history.lock().unwrap().is_empty());
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 81);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));

    // 3. Disarm Thermal Guard, run clean shutdown, AND run standalone `ExecStopPost`
    //    `--restore-defaults` with the SAME backend & persisted defaults -> STILL 0 GPU writes,
    //    external 81W intact (`R9-02`, `R10-01`)!
    assert!(
        eng.handle_request(Request::SetTempCap { max_temp_c: None })
            .ok
    );
    eng.restore_on_shutdown();
    drop(eng);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert!(
        history.lock().unwrap().is_empty(),
        "R9-02/R10-01: disarm, shutdown, and ExecStopPost --restore-defaults must NEVER raise an untouched external 81W GPU limit"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 81);
}

#[test]
fn r9_07_suspended_gpu_standalone_restore_preserves_zero_wake_and_reports_deferred() {
    let fx = TempFixture::new("r9_07_suspended_restore_deferred");

    // Create a mock NVIDIA PCI device initially active so `boot-defaults.json` records `150W`.
    let gpu_pci = fx.root.join("pci/0000:01:00.0");
    fs::create_dir_all(gpu_pci.join("power")).unwrap();
    write(&gpu_pci.join("vendor"), "0x10de\n");
    write(&gpu_pci.join("class"), "0x030000\n");
    write(&gpu_pci.join("power/runtime_status"), "active\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let min_w = Arc::new(AtomicU32::new(80));
    let max_w = Arc::new(AtomicU32::new(175));
    let writes = Arc::new(AtomicUsize::new(0));
    let mgmt_f = Arc::clone(&mgmt_w);
    let min_f = Arc::clone(&min_w);
    let max_f = Arc::clone(&max_w);
    let writes_f = Arc::clone(&writes);
    let active_factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ConflictingCeilingGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            min_limit_w: Arc::clone(&min_f),
            max_limit_w: Arc::clone(&max_f),
            default_limit_w: 150,
            write_calls: Arc::clone(&writes_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };

    // Boot engine while GPU is active -> persists `gpu_default_w: Some(150)` in boot-defaults.json.
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        active_factory,
        worker_cfg,
    );
    // Perturb CPU PL1 AND override GPU to 120W so a real boot-scoped GPU restoration obligation
    // exists on disk (`R10-01`), then drop without restoring (simulating crash/SIGKILL)!
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl1_w".into(),
            value: serde_json::json!(90),
        })
        .ok
    );
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(120),
        })
        .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "90000000"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 120);
    drop(eng);

    // Put dGPU into RTD3 suspended state and verify standalone `--restore-defaults` wakes NOTHING
    // (`open_calls == 0`) AND returns explicit deferred `Err(...)` (non-zero exit)!
    write(&gpu_pci.join("power/runtime_status"), "suspended\n");
    let open_calls = Arc::new(AtomicUsize::new(0));
    let open_f = Arc::clone(&open_calls);
    let counting_factory: GpuBackendFactory = Arc::new(move || {
        open_f.fetch_add(1, Ordering::SeqCst);
        None
    });

    let res = Hardware::restore_boot_defaults_from_disk_with_gpu(
        sysfs,
        false,
        counting_factory,
        worker_cfg,
    );
    assert_eq!(
        open_calls.load(Ordering::SeqCst),
        0,
        "R9-07: standalone --restore-defaults MUST NOT wake a suspended dGPU"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000",
        "CPU boot defaults must still be restored even when GPU restoration is deferred"
    );
    let err = res.expect_err(
        "R9-07: standalone --restore-defaults must return Err (non-zero exit) when persisted GPU default is deferred by RTD3 suspend",
    );
    assert!(
        err.contains("gpu_limit_w: deferred") && err.contains("RTD3"),
        "unexpected deferred restore error: {err}"
    );
}

#[test]
fn r9_11_failed_cpu_guard_actuators_report_fault_and_never_overstate_applied_limits() {
    let fx = TempFixture::new("r9_11_cpu_actuator_failures");
    // Cool idle first so 70°C cap passes idle-margin validation, then heat CPU to 85°C (tier 4).
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // Heat CPU to 85°C and make P-State, Turbo, and RAPL PL1/PL2 read-only (0o444) so writes fail!
    fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
    let ro_paths = [
        fx.root.join("cpu/intel_pstate/max_perf_pct"),
        fx.root.join("cpu/intel_pstate/no_turbo"),
        fx.root
            .join("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        fx.root
            .join("powercap/intel-rapl:0/constraint_1_power_limit_uw"),
        fx.root
            .join("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        fx.root
            .join("powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw"),
    ];
    for p in &ro_paths {
        fs::set_permissions(p, fs::Permissions::from_mode(0o444)).unwrap();
    }

    let failed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(70),
    });

    // Restore permissions right away so fixture Drop always succeeds even if an assertion fails.
    for p in &ro_paths {
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o644));
    }

    assert!(failed.ok);
    let fault = failed
        .faults
        .get("thermal_guard")
        .map(String::as_str)
        .unwrap_or("");
    assert!(
        fault.contains("max_perf_pct")
            && fault.contains("turbo_enabled")
            && fault.contains("cpu_pl1")
            && fault.contains("cpu_pl2"),
        "R9-11: faults[\"thermal_guard\"] must aggregate all failed CPU guard actuators: {fault:?}"
    );
    let note = failed.power.thermal_guard_note.as_deref().unwrap_or("");
    assert!(
        note.contains("write failed"),
        "R9-11: thermal_guard_note must annotate failed actuator writes: {note:?}"
    );
    assert!(
        !note.contains("30W") && !note.contains("45% P-State") && !note.contains("Turbo OFF"),
        "R9-11: thermal_guard_note MUST NOT overstate unapplied PL1/P-State/Turbo protection: {note:?}"
    );

    // Once actuators become writable again, next tick applies them cleanly, clears fault, and
    // truthfully reports 30W / 45% P-State / Turbo OFF!
    let recovered = eng.tick(false);
    assert!(
        !recovered.faults.contains_key("thermal_guard"),
        "recovered actuators must clear faults[\"thermal_guard\"]: {:?}",
        recovered.faults
    );
    let rec_note = recovered.power.thermal_guard_note.as_deref().unwrap_or("");
    assert!(
        rec_note.contains("30W")
            && rec_note.contains("45% P-State")
            && rec_note.contains("Turbo OFF")
            && !rec_note.contains("write failed"),
        "recovered thermal_guard_note should truthfully report applied limits: {rec_note:?}"
    );
}

struct ConfigurableDelayedGpuBackend {
    temp_c: Arc<AtomicU32>,
    mgmt_limit_w: Arc<AtomicU32>,
    /// If `Some(w)`, delayed write lands at `w` instead of requested watts (e.g. `82W` for `80W`
    /// target, or unchanged `120W` to simulate negative reconciliation).
    delayed_land_w: Arc<AtomicU32>,
    use_custom_land: Arc<AtomicBool>,
    return_none_snap: Arc<AtomicBool>,
    block_first_write: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for ConfigurableDelayedGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        if self.return_none_snap.load(Ordering::SeqCst) {
            return NvmlSnapshot {
                name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
                temp_c: None,
                watts_live: None,
                util_pct: None,
                clock_mhz: None,
                management_limit_w: None,
                enforced_limit_w: None,
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
            };
        }
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c.load(Ordering::SeqCst) as f32),
            watts_live: Some(75.0),
            util_pct: Some(90),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        if self.block_first_write.swap(false, Ordering::SeqCst) {
            let (lock, cv) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let (next, _) = cv
                    .wait_timeout(released, Duration::from_secs(5))
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
            }
            self.write_history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(watts);
            if self.use_custom_land.load(Ordering::SeqCst) {
                self.mgmt_limit_w
                    .store(self.delayed_land_w.load(Ordering::SeqCst), Ordering::SeqCst);
            } else {
                self.mgmt_limit_w.store(watts, Ordering::SeqCst);
            }
            return PowerSetOutcome::Ok;
        }
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r10_01_exec_stop_post_leaves_untouched_81w_alone_and_negative_reconciliation_clears_ownership() {
    // Part A: Explicit admin `--force-gpu` restores external 81W to 150W ONLY when forced, while
    // default `ExecStopPost --restore-defaults` leaves untouched external 81W completely alone!
    {
        let fx = TempFixture::new("r10_01_exec_stop_post_81w");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(78));
        let mgmt_w = Arc::new(AtomicU32::new(81));
        let expose_mgmt = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let expose_f = Arc::clone(&expose_mgmt);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ThermalDemandGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                expose_mgmt_limit: Arc::clone(&expose_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            factory.clone(),
            worker_cfg,
        );
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        eng.restore_on_shutdown();
        drop(eng);

        // Default `ExecStopPost --restore-defaults` (`force_gpu = false`) leaves external 81W alone!
        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu(
                sysfs.clone(),
                false,
                factory.clone(),
                worker_cfg,
            )
            .unwrap()
        );
        assert!(history.lock().unwrap().is_empty());
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 81);

        // Explicit admin `--restore-defaults --force-gpu` restores 150W when explicitly requested!
        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu_opts(
                sysfs, false, factory, worker_cfg, true,
            )
            .unwrap()
        );
        assert_eq!(*history.lock().unwrap(), vec![150]);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    }

    // Part B: Negative reconciliation after a timed-out clamp that did NOT modify hardware
    // (`cur_w` remained at external `120W`) MUST restore `managed_gpu = false` and clear the
    // persisted `gpu_restore_obligation`, so neither disarm nor `ExecStopPost` raises 120W -> 150W!
    {
        let fx = TempFixture::new("r10_01_negative_reconciliation_clears_ownership");
        fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

        let temp_c = Arc::new(AtomicU32::new(78));
        // External limit is 120W (stock is 150W); delayed write leaves hardware untouched at 120W!
        let mgmt_w = Arc::new(AtomicU32::new(120));
        let delayed_land = Arc::new(AtomicU32::new(120));
        let use_custom = Arc::new(AtomicBool::new(true));
        let none_snap = Arc::new(AtomicBool::new(false));
        let block_first = Arc::new(AtomicBool::new(true));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let temp_f = Arc::clone(&temp_c);
        let mgmt_f = Arc::clone(&mgmt_w);
        let land_f = Arc::clone(&delayed_land);
        let custom_f = Arc::clone(&use_custom);
        let none_f = Arc::clone(&none_snap);
        let block_f = Arc::clone(&block_first);
        let gate_f = Arc::clone(&gate);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(ConfigurableDelayedGpuBackend {
                temp_c: Arc::clone(&temp_f),
                mgmt_limit_w: Arc::clone(&mgmt_f),
                delayed_land_w: Arc::clone(&land_f),
                use_custom_land: Arc::clone(&custom_f),
                return_none_snap: Arc::clone(&none_f),
                block_first_write: Arc::clone(&block_f),
                gate: Arc::clone(&gate_f),
                write_history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            read_timeout: Duration::from_millis(25),
            write_timeout: Duration::from_millis(25),
            cache_ttl: Duration::from_millis(5),
            sample_expiry: Duration::from_secs(5),
            open_retry_interval: Duration::from_millis(50),
            write_fail_backoff: Duration::from_secs(30),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            factory.clone(),
            worker_cfg,
        );

        // 1. Arm guard -> dispatches 80W clamp which times out (temporarily setting `managed_gpu = true`
        //    and persisting `gpu_restore_obligation = true` before dispatch!).
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(eng.gpu_guard_state_for_test(), (0, true, true, false));
        let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory.clone(), worker_cfg);
        assert!(
            check_hw.load_gpu_restore_obligation(),
            "obligation must be persisted before uncertain GPU write dispatch"
        );

        // 2. Unblock worker WITHOUT modifying hardware (stays at 120W), cool GPU to 50°C, and tick:
        //    negative reconciliation confirms `cur_w (120) >= pre_dispatch_w (120)` -> MUST restore
        //    `managed_gpu = false` and clear `gpu_restore_obligation = false`!
        temp_c.store(50, Ordering::SeqCst);
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        thread::sleep(Duration::from_millis(30));

        let _reconciled = eng.tick(false);
        assert_eq!(
            eng.gpu_guard_state_for_test(),
            (0, false, false, false),
            "R10-01: negative reconciliation must restore prev_managed = false"
        );
        assert!(
            !check_hw.load_gpu_restore_obligation(),
            "R10-01: negative reconciliation confirming untouched hardware must clear gpu_restore_obligation"
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 120);

        // 3. Disarm, shutdown, and ExecStopPost --restore-defaults MUST NOT raise 120W -> 150W!
        assert!(
            eng.handle_request(Request::SetTempCap { max_temp_c: None })
                .ok
        );
        eng.restore_on_shutdown();
        drop(eng);
        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
                .unwrap()
        );
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            120,
            "R10-01: external 120W limit must NEVER be raised to 150W after negative reconciliation"
        );
        assert_eq!(*history.lock().unwrap(), vec![80]);
    }
}

#[test]
fn r10_02_delayed_150_to_82w_reconciles_against_80w_target_and_fires_watchdog() {
    let fx = TempFixture::new("r10_02_delayed_82w_reconcile");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(150));
    // Delayed clamp lands at 82W against 80W target (within 8W protective tolerance)!
    let delayed_land = Arc::new(AtomicU32::new(82));
    let use_custom = Arc::new(AtomicBool::new(true));
    let none_snap = Arc::new(AtomicBool::new(false));
    let block_first = Arc::new(AtomicBool::new(true));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let land_f = Arc::clone(&delayed_land);
    let custom_f = Arc::clone(&use_custom);
    let none_f = Arc::clone(&none_snap);
    let block_f = Arc::clone(&block_first);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ConfigurableDelayedGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            delayed_land_w: Arc::clone(&land_f),
            use_custom_land: Arc::clone(&custom_f),
            return_none_snap: Arc::clone(&none_f),
            block_first_write: Arc::clone(&block_f),
            gate: Arc::clone(&gate_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(5),
        sample_expiry: Duration::from_secs(5),
        open_retry_interval: Duration::from_millis(50),
        write_fail_backoff: Duration::from_secs(30),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    let (p_tier, p_target, p_since, _) = eng.pending_gpu_clamp_for_test();
    assert_eq!((p_tier, p_target), (2, Some(80)));
    assert!(p_since.is_some());

    // Release delayed write landing at 82W while GPU remains 78°C.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    for _ in 0..40 {
        if mgmt_w.load(Ordering::SeqCst) == 82 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 82);
    thread::sleep(Duration::from_millis(20));

    // Advance 20s and tick -> unified `is_confirmed_gpu_reduction(150, 80, 82)` promotes tier 2,
    // preserves original `p_since`, and holds 82W without redundant writes!
    eng.advance_test_clock(Duration::from_secs(20));
    let rec = eng.tick(false);
    assert_eq!(rec.power.max_temp_c, Some(65));
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (2, true, true, true),
        "R10-02: delayed 150W -> 82W reduction against 80W target MUST reconcile as tier 2"
    );
    assert_eq!(eng.pending_gpu_clamp_for_test(), (0, None, None, p_since));
    assert_eq!(*history.lock().unwrap(), vec![80]);

    // Advance 100s (total 120s from original dispatch `p_since`) -> watchdog auto-releases to 150W!
    eng.advance_test_clock(Duration::from_secs(100));
    let released = eng.tick(false);
    assert_eq!(released.power.max_temp_c, None);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
}

#[test]
fn r10_02_confirmed_clamp_sensor_loss_with_deferred_restore_preserves_watchdog() {
    let fx = TempFixture::new("r10_02_confirmed_clamp_sensor_loss");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(150));
    let delayed_land = Arc::new(AtomicU32::new(80));
    let use_custom = Arc::new(AtomicBool::new(false));
    let none_snap = Arc::new(AtomicBool::new(false));
    let block_first = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let land_f = Arc::clone(&delayed_land);
    let custom_f = Arc::clone(&use_custom);
    let none_f = Arc::clone(&none_snap);
    let block_f = Arc::clone(&block_first);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ConfigurableDelayedGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            delayed_land_w: Arc::clone(&land_f),
            use_custom_land: Arc::clone(&custom_f),
            return_none_snap: Arc::clone(&none_f),
            block_first_write: Arc::clone(&block_f),
            gate: Arc::clone(&gate_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Synchronously confirm 150W -> 80W tier-2 clamp at `t0`.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(t0.is_some());

    // 2. Drop GPU telemetry (`temp_c = None`, `management_limit_w = None`) across 4 ticks
    //    (>= SENSOR_LOSS_MAX_TICKS = 3): stock restore fails because live `management_limit_w`
    //    cannot be verified -> MUST PRESERVE `gpu_guard_tier == 2` and `gpu_tier2_since == t0`!
    none_snap.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    for _ in 0..4 {
        let _ = eng.tick(false);
        thread::sleep(Duration::from_millis(8));
    }
    let (tier_during_loss, demand_during_loss, managed_during_loss, pending_restore) =
        eng.gpu_guard_state_for_test();
    assert_eq!(
        (
            tier_during_loss,
            demand_during_loss,
            managed_during_loss,
            pending_restore
        ),
        (2, true, true, true),
        "R10-02: failed/deferred restore during sensor loss MUST preserve confirmed gpu_guard_tier == 2"
    );
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R10-02: failed/deferred restore during sensor loss MUST preserve gpu_tier2_since"
    );

    // 3. Telemetry returns hot (78°C, still 80W) at `t0 + 20s` -> tier 2 & `t0` remain intact!
    none_snap.store(false, Ordering::SeqCst);
    eng.advance_test_clock(Duration::from_secs(20));
    thread::sleep(Duration::from_millis(12));
    let returned = eng.tick(false);
    assert_eq!(returned.power.max_temp_c, Some(65));
    assert_eq!(eng.gpu_guard_state_for_test().0, 2);
    assert_eq!(eng.pending_gpu_clamp_for_test().3, t0);

    // 4. Advance 100s (total 120s from `t0`) -> 120s GPU watchdog auto-releases and restores 150W!
    eng.advance_test_clock(Duration::from_secs(100));
    let released = eng.tick(false);
    assert_eq!(released.power.max_temp_c, None);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
}

#[test]
fn r10_07_rapl_enable_readback_pstate_readback_pl1_window_label_and_honest_fan_status() {
    // Sub-case A: RAPL `enabled` = "0" + read-only -> enable failure MUST propagate (no `let _ =`)!
    {
        let fx = TempFixture::new("r10_07_rapl_enable_fail");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        let msr_en = fx.root.join("powercap/intel-rapl:0/enabled");
        let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
        write(&msr_en, "0\n");
        write(&mmio_en, "0\n");
        fs::set_permissions(&msr_en, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&mmio_en, fs::Permissions::from_mode(0o444)).unwrap();

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        let snap = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        });

        let _ = fs::set_permissions(&msr_en, fs::Permissions::from_mode(0o644));
        let _ = fs::set_permissions(&mmio_en, fs::Permissions::from_mode(0o644));

        let fault = snap
            .faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            fault.contains("cpu_pl1") && fault.contains("cpu_pl2"),
            "R10-07: RAPL enabled=0 write failure must propagate to faults[\"thermal_guard\"]: {fault:?}"
        );
        let note = snap.power.thermal_guard_note.as_deref().unwrap_or("");
        assert!(
            !note.contains("30W") && note.contains("PL1") && note.contains("write failed"),
            "R10-07: note must not claim 30W when RAPL domain enable fails: {note:?}"
        );
    }

    // Sub-case B: `max_perf_pct` write-only (0o200, readback fails) + `constraint_0_time_window_us`
    // read-only (0o444) + `fan*_boost` read-only (0o444):
    // - P-State readback failure MUST return Err (never substitute 45% as confirmed!)
    // - PL1-Window failure MUST appear in `thermal_guard_note` failed actuator labels
    // - Fan write failure MUST prevent claiming `"Max Fans"` and annotate `"Fans"` write failed!
    {
        let fx = TempFixture::new("r10_07_pstate_pl1win_fans");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");
        let pl1_win = fx
            .root
            .join("powercap/intel-rapl:0/constraint_0_time_window_us");
        let fan_boosts = [
            fx.root.join("hwmon/hwmon4/fan1_boost"),
            fx.root.join("hwmon/hwmon4/fan2_boost"),
            fx.root.join("hwmon/hwmon4/fan3_boost"),
            fx.root.join("hwmon/hwmon4/fan4_boost"),
        ];
        // 0o200 = write-only: writing succeeds, post-write readback fails!
        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o200)).unwrap();
        fs::set_permissions(&pl1_win, fs::Permissions::from_mode(0o444)).unwrap();
        for f in &fan_boosts {
            fs::set_permissions(f, fs::Permissions::from_mode(0o444)).unwrap();
        }

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        let snap = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        });

        let _ = fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644));
        let _ = fs::set_permissions(&pl1_win, fs::Permissions::from_mode(0o644));
        for f in &fan_boosts {
            let _ = fs::set_permissions(f, fs::Permissions::from_mode(0o644));
        }

        let fault = snap
            .faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            fault.contains("max_perf_pct") && fault.contains("pl1_window"),
            "R10-07: faults[\"thermal_guard\"] must report P-State readback and PL1-window failures: {fault:?}"
        );
        assert!(
            snap.faults.contains_key("fans"),
            "R10-07: failed fan boost writes must surface in faults[\"fans\"]"
        );
        let note = snap.power.thermal_guard_note.as_deref().unwrap_or("");
        assert!(
            !note.contains("45% P-State") && !note.contains("Max Fans"),
            "R10-07: note MUST NOT claim unconfirmed P-State or failed Max Fans: {note:?}"
        );
        assert!(
            note.contains("P-State")
                && note.contains("PL1-Window")
                && note.contains("Fans")
                && note.contains("write failed"),
            "R10-07: note must explicitly list P-State, PL1-Window, and Fans write failed: {note:?}"
        );

        // Once permissions recover, next tick confirms all actuators and truthfully reports Max Fans!
        let recovered = eng.tick(false);
        assert!(!recovered.faults.contains_key("thermal_guard"));
        assert!(!recovered.faults.contains_key("fans"));
        let rec_note = recovered.power.thermal_guard_note.as_deref().unwrap_or("");
        assert!(
            rec_note.contains("30W")
                && rec_note.contains("45% P-State")
                && rec_note.contains("Turbo OFF")
                && rec_note.contains("Max Fans")
                && !rec_note.contains("write failed"),
            "R10-07: recovered note must truthfully report confirmed applied limits + Max Fans: {rec_note:?}"
        );
    }
}

struct AckUnchanged85wGpuBackend {
    temp_c: Arc<AtomicU32>,
    mgmt_limit_w: Arc<AtomicU32>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for AckUnchanged85wGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(self.temp_c.load(Ordering::SeqCst) as f32),
            watts_live: Some(75.0),
            util_pct: Some(85),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        // Simulate firmware acknowledging an 80W request (`Ok`) while keeping live limit at 85W
        // (within `GPU_PROTECTIVE_CONFIRM_TOLERANCE_W = 8W`, so `clamp_gpu_power_limit_w` returns
        // `Ok(GpuClampOutcome::Unchanged(85))`)! Stock/upward writes still take effect so any
        // wrongful ExecStopPost raise to 150W would be caught immediately!
        if watts > 85 {
            self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        }
        PowerSetOutcome::Ok
    }
}

#[test]
fn r11_01_acknowledged_unchanged_85w_clears_disk_obligation_through_exec_stop_post() {
    let fx = TempFixture::new("r11_01_ack_unchanged_85w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(85));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(AckUnchanged85wGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. Arm 65°C guard while GPU is 78°C and external limit is 85W (`85 - 80 > 2`, so NVML write
    //    is dispatched after persisting `gpu_restore_obligation = true`, then returns
    //    `Ok(GpuClampOutcome::Unchanged(85))`!).
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(*history.lock().unwrap(), vec![80]);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (0, true, false, false),
        "R11-01: acknowledged unchanged 85W must not claim gpu_guard_tier or managed_gpu"
    );
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory.clone(), worker_cfg);
    assert!(
        !check_hw.load_gpu_restore_obligation(),
        "R11-01: acknowledged unchanged 85W MUST roll back persisted gpu_restore_obligation to false"
    );

    // 2. Disarm, clean shutdown, AND ExecStopPost `--restore-defaults` MUST leave external 85W untouched!
    assert!(
        eng.handle_request(Request::SetTempCap { max_temp_c: None })
            .ok
    );
    eng.restore_on_shutdown();
    drop(eng);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        85,
        "R11-01: ExecStopPost --restore-defaults MUST NOT raise untouched external 85W limit to 150W"
    );
    assert_eq!(*history.lock().unwrap(), vec![80]);
}

#[test]
fn r11_01_delayed_negative_reconciliation_across_sensor_loss_restores_pre_dispatch_obligation() {
    let fx = TempFixture::new("r11_01_delayed_neg_reconcile_sensor_loss");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let temp_c = Arc::new(AtomicU32::new(78));
    let mgmt_w = Arc::new(AtomicU32::new(150));
    // Delayed write leaves hardware untouched at 150W!
    let delayed_land = Arc::new(AtomicU32::new(150));
    let use_custom = Arc::new(AtomicBool::new(true));
    let none_snap = Arc::new(AtomicBool::new(false));
    let block_first = Arc::new(AtomicBool::new(true));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let temp_f = Arc::clone(&temp_c);
    let mgmt_f = Arc::clone(&mgmt_w);
    let land_f = Arc::clone(&delayed_land);
    let custom_f = Arc::clone(&use_custom);
    let none_f = Arc::clone(&none_snap);
    let block_f = Arc::clone(&block_first);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ConfigurableDelayedGpuBackend {
            temp_c: Arc::clone(&temp_f),
            mgmt_limit_w: Arc::clone(&mgmt_f),
            delayed_land_w: Arc::clone(&land_f),
            use_custom_land: Arc::clone(&custom_f),
            return_none_snap: Arc::clone(&none_f),
            block_first_write: Arc::clone(&block_f),
            gate: Arc::clone(&gate_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(20),
        write_timeout: Duration::from_millis(20),
        cache_ttl: Duration::from_millis(5),
        sample_expiry: Duration::from_millis(10),
        open_retry_interval: Duration::from_millis(50),
        write_fail_backoff: Duration::from_secs(30),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        factory.clone(),
        worker_cfg,
    );

    // 1. Arm guard -> dispatches 80W clamp which stalls past timeout, persisting obligation=true.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory.clone(), worker_cfg);
    assert!(check_hw.load_gpu_restore_obligation());

    // 2. Stay stalled past 3 sensor-loss ticks so `pending_gpu_restore` flips to `true` while stalled!
    for _ in 0..4 {
        let _ = eng.tick(false);
    }
    assert!(
        eng.gpu_guard_state_for_test().3,
        "sensor loss while stalled should have marked pending_gpu_restore = true"
    );

    // 3. Unblock worker leaving hardware untouched at 150W, cool GPU to 50°C, and tick:
    //    negative reconciliation MUST roll back ALL pre-dispatch state (`managed_gpu = false`,
    //    `pending_gpu_restore = false`, AND persisted `gpu_restore_obligation = false`)!
    temp_c.store(50, Ordering::SeqCst);
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(30));

    let rec = eng.tick(false);
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (0, false, false, false),
        "R11-01: negative reconciliation across sensor-loss MUST restore managed_gpu=false & pending_gpu_restore=false"
    );
    assert!(
        !check_hw.load_gpu_restore_obligation(),
        "R11-01: negative reconciliation across sensor-loss MUST clear disk gpu_restore_obligation"
    );
    assert!(
        !rec.faults.contains_key("restore"),
        "stale GPU stall restore fault should clear on negative reconciliation: {:?}",
        rec.faults
    );
}

struct CoolSampleHotRecheckGpuBackend {
    mgmt_limit_w: Arc<AtomicU32>,
    /// When `true`, the NEXT `snapshot()` returns cool `50°C` once and then flips back to `78°C`
    /// so the fresh recheck inside `try_restore_gpu_after_override` sees `78°C`!
    inject_one_cool_sample: Arc<AtomicBool>,
    write_history: Arc<Mutex<Vec<u32>>>,
}

impl GpuBackend for CoolSampleHotRecheckGpuBackend {
    fn snapshot(&self) -> NvmlSnapshot {
        let temp = if self.inject_one_cool_sample.swap(false, Ordering::SeqCst) {
            50.0
        } else {
            78.0
        };
        NvmlSnapshot {
            name: Some("NVIDIA RTX 3080 Ti Laptop".into()),
            temp_c: Some(temp),
            watts_live: Some(75.0),
            util_pct: Some(90),
            clock_mhz: Some(1500),
            management_limit_w: Some(self.mgmt_limit_w.load(Ordering::SeqCst)),
            enforced_limit_w: None,
            default_w: Some(150),
            min_w: Some(80),
            max_w: Some(175),
        }
    }

    fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
        self.write_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(watts);
        self.mgmt_limit_w.store(watts, Ordering::SeqCst);
        PowerSetOutcome::Ok
    }
}

#[test]
fn r11_02_cool_sample_hot_recheck_during_cooldown_preserves_gpu_watchdog() {
    let fx = TempFixture::new("r11_02_cool_sample_hot_recheck");
    fx.write_rel("hwmon/hwmon10/temp1_input", "42000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "42000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let inject_cool = Arc::new(AtomicBool::new(false));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let cool_f = Arc::clone(&inject_cool);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(CoolSampleHotRecheckGpuBackend {
            mgmt_limit_w: Arc::clone(&mgmt_f),
            inject_one_cool_sample: Arc::clone(&cool_f),
            write_history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C guard while GPU is 78°C -> synchronously confirms 150W -> 80W tier-2 clamp at `t0`.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert_eq!(eng.gpu_guard_state_for_test(), (2, true, true, false));
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(t0.is_some());

    // 2. At `t0 + 100s` (approaching 120s watchdog), inject ONE cool 50°C ordinary sample whose
    //    fresh recheck inside `try_restore_gpu_after_override` sees 78°C (`SuppressedThermalDemand`)!
    eng.advance_test_clock(Duration::from_secs(100));
    inject_cool.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let mid = eng.tick(false);
    assert_eq!(mid.power.max_temp_c, Some(65));
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert_eq!(*history.lock().unwrap(), vec![80]);
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (2, true, true, false),
        "R11-02: SuppressedThermalDemand during ordinary cool-down MUST preserve confirmed tier 2"
    );
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R11-02: SuppressedThermalDemand during ordinary cool-down MUST preserve original gpu_tier2_since"
    );

    // 3. Advance 20s more (total 120s from ORIGINAL `t0`) -> watchdog auto-releases and restores 150W!
    eng.advance_test_clock(Duration::from_secs(20));
    thread::sleep(Duration::from_millis(12));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R11-02: 120s GPU watchdog must auto-release on schedule at original t0 + 120s"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
}

#[test]
fn r11_07_dual_domain_pl1_window_error_not_suppressed_and_rapl_enable_restored() {
    // Part A: Dual-domain MSR-ok + MMIO-error PL1-window MUST NOT be suppressed!
    {
        let fx = TempFixture::new("r11_07_dual_pl1_window_error");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let mmio_win = fx
            .root
            .join("powercap/intel-rapl-mmio:0/constraint_0_time_window_us");
        write(&mmio_win, "28000000");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        // Leave MSR window writable (succeeds!), make ONLY MMIO window read-only (fails!).
        fs::set_permissions(&mmio_win, fs::Permissions::from_mode(0o444)).unwrap();
        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        let snap = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        });
        let _ = fs::set_permissions(&mmio_win, fs::Permissions::from_mode(0o644));

        let fault = snap
            .faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            fault.contains("pl1_window") && fault.contains("MMIO"),
            "R11-07: MMIO PL1-window failure must NOT be suppressed when MSR succeeds: {fault:?}"
        );
        let note = snap.power.thermal_guard_note.as_deref().unwrap_or("");
        assert!(
            note.contains("PL1-Window") && note.contains("write failed"),
            "R11-07: thermal_guard_note must surface PL1-Window write failed: {note:?}"
        );
    }

    // Part B: Per-domain RAPL enabled flag (`enabled=0` on MMIO at boot) AND per-domain PL1 time
    // windows (`28_000_000` MSR vs `16_000_000` MMIO) are captured at boot and restored cleanly
    // across BOTH `ResetPowerStock` AND standalone `--restore-defaults`!
    {
        let fx = TempFixture::new("r11_07_per_domain_rapl_enable_and_window_restore");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let mmio_win = fx
            .root
            .join("powercap/intel-rapl-mmio:0/constraint_0_time_window_us");
        write(&mmio_win, "16000000");
        // Originally disabled MMIO RAPL domain at boot (`enabled = 0`), enabled MSR (`enabled = 1`).
        fx.write_rel("powercap/intel-rapl-mmio:0/enabled", "0");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        // Apply CPU override + Thermal Guard clamp: enables MMIO (`enabled = 1`) and lowers both
        // windows to `MIN_SAFE_PL1_WINDOW_US` (`2_000_000`).
        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(70),
            })
            .ok
        );
        assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_time_window_us"),
            "2000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_time_window_us"),
            "2000000"
        );

        // Disarm guard -> restores MMIO `enabled = 0`, MSR `enabled = 1`, and distinct windows!
        assert!(
            eng.handle_request(Request::SetTempCap { max_temp_c: None })
                .ok
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/enabled"),
            "0",
            "R11-07: originally disabled MMIO RAPL domain must be restored back to enabled=0"
        );
        assert_eq!(fx.read("powercap/intel-rapl:0/enabled"), "1");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_time_window_us"),
            "28000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_time_window_us"),
            "16000000"
        );

        // Re-enable & alter windows, then verify standalone `--restore-defaults` restores them too!
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(70),
            })
            .ok
        );
        assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");
        drop(eng);

        assert!(Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false).unwrap());
        assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "0");
        assert_eq!(fx.read("powercap/intel-rapl:0/enabled"), "1");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_time_window_us"),
            "28000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_time_window_us"),
            "16000000"
        );
    }
}

#[test]
fn r12_01_delayed_unchanged_85w_followed_by_disarm_leaves_external_85w_alone() {
    struct GatedUnchanged85wGpu {
        mgmt_w: Arc<AtomicU32>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for GatedUnchanged85wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                // Delayed write completes WITHOUT modifying external 85W limit!
                return PowerSetOutcome::Ok;
            }
            // Any stock/upward write would mutate hardware if erroneously issued!
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r12_01_delayed_unchanged_85w_disarm");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(85));
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(GatedUnchanged85wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            gate: Arc::clone(&gate_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(5),
        write_fail_backoff: Duration::from_secs(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm 65°C guard while external GPU is 85W (stock 150W) -> clamp(80) stalls past 25ms.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }
    assert_eq!(eng.pending_gpu_clamp_for_test().0, 2);
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
    assert!(
        check_hw.load_gpu_restore_obligation(),
        "obligation must be persisted before uncertain dispatch"
    );

    // 2. Disarm guard WHILE delayed clamp is STILL stalled -> pending record MUST survive!
    let disarm = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(
        !disarm.ok,
        "disarm must report pending stall while unresolved"
    );
    assert_eq!(
        eng.pending_gpu_clamp_for_test().0,
        2,
        "R12-01: reset_guard_runtime_state() MUST preserve unresolved pending_gpu_clamp across disarm"
    );

    // 3. Unblock worker (hardware confirmed UNTOUCHED at 85W) and run next tick while disarmed.
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(35));
    let after = eng.tick(false);
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        85,
        "R12-01: delayed untouched 85W + disarm MUST NEVER raise external 85W to 150W"
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec![80],
        "R12-01: zero stock restoration writes allowed after delayed untouched reconciliation"
    );
    assert_eq!(eng.pending_gpu_clamp_for_test().0, 0);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    assert!(
        !after.faults.contains_key("restore"),
        "R12-01: GPU-only restore fault must clear after untouched rollback: {:?}",
        after.faults
    );
    assert!(
        !check_hw.load_gpu_restore_obligation(),
        "R12-01: persisted gpu_restore_obligation must roll back to false"
    );

    // 4. Clean shutdown + ExecStopPost standalone restore MUST ALSO leave external 85W untouched!
    eng.restore_on_shutdown();
    drop(eng);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
    assert_eq!(*history.lock().unwrap(), vec![80]);
}

#[test]
fn r12_01_delayed_successful_reduction_followed_by_disarm_restores_stock() {
    struct GatedReducingGpu {
        mgmt_w: Arc<AtomicU32>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for GatedReducingGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r12_01_delayed_reduction_disarm");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(GatedReducingGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            gate: Arc::clone(&gate_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(5),
        write_fail_backoff: Duration::from_secs(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory, worker_cfg);

    // 1. Arm 65°C guard -> 150W -> 80W clamp stalls past 25ms.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }
    assert_eq!(eng.pending_gpu_clamp_for_test().0, 2);

    // 2. Disarm guard WHILE stalled -> pending record survives!
    assert!(
        !eng.handle_request(Request::SetTempCap { max_temp_c: None })
            .ok
    );
    assert_eq!(eng.pending_gpu_clamp_for_test().0, 2);

    // 3. Unblock worker -> delayed 80W write lands in hardware, then next disarmed tick
    //    reconciles `80W < 150W` and IMMEDIATELY restores stock `150W`!
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(35));
    let after = eng.tick(false);
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        150,
        "R12-01: delayed reduction followed by disarm MUST restore stock 150W once unblocked"
    );
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert_eq!(eng.pending_gpu_clamp_for_test().0, 0);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    assert!(!after.faults.contains_key("restore"));
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r12_01_below_floor_150_to_79w_readback_retains_ownership_and_obligation() {
    struct BelowFloor79wGpu {
        mgmt_w: Arc<AtomicU32>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for BelowFloor79wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            // Simulate driver rounding 80W request down to 79W (< MIN_SAFE_GPU_LIMIT_W = 80W)!
            let applied = if watts == 80 { 79 } else { watts };
            self.mgmt_w.store(applied, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r12_01_below_floor_79w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));
    let mgmt_f = Arc::clone(&mgmt_w);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(BelowFloor79wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(0),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory, worker_cfg);

    // 1. Arm 65°C guard -> 150W -> 79W hardware modification MUST NOT be misclassified as Unchanged!
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 79);
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (2, true, true, true),
        "R12-01: 150W -> 79W below-floor change MUST retain managed_gpu=true, pending_gpu_restore=true, and guard tier"
    );
    assert!(
        eng.pending_gpu_clamp_for_test().3.is_some(),
        "R12-01: below-floor modification must arm 120s watchdog protection"
    );
    assert!(
        check_hw.load_gpu_restore_obligation(),
        "R12-01: persisted gpu_restore_obligation MUST remain true after 150W -> 79W change"
    );
    assert!(
        armed
            .faults
            .get("gpu_clamp")
            .is_some_and(|m| m.contains("79W") && m.contains("out of safe bounds")),
        "R12-01: out-of-bounds clamp must surface gpu_clamp fault: {:?}",
        armed.faults
    );

    // 2. Disarming guard restores 79W -> 150W cleanly and clears obligation + fault!
    let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(
        disarmed.ok,
        "disarm should restore stock 150W: {:?}",
        disarmed.error
    );
    assert!(!disarmed.faults.contains_key("gpu_clamp"));
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r12_02_continuous_unavailable_gpu_telemetry_fires_watchdog_at_121s_and_retains_restore_obligation()
 {
    struct DropOutGpu {
        mgmt_w: Arc<AtomicU32>,
        unavailable: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for DropOutGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            if self.unavailable.load(Ordering::SeqCst) {
                return NvmlSnapshot {
                    name: Some("Mock RTX 3080 Ti".into()),
                    temp_c: None,
                    watts_live: None,
                    management_limit_w: None,
                    enforced_limit_w: None,
                    default_w: Some(150),
                    min_w: None,
                    max_w: None,
                    ..Default::default()
                };
            }
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if self.unavailable.load(Ordering::SeqCst) {
                return PowerSetOutcome::Failed(15);
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r12_02_continuous_unavailable_watchdog");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let unavailable = Arc::new(AtomicBool::new(false));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let unavail_f = Arc::clone(&unavailable);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(DropOutGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            unavailable: Arc::clone(&unavail_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_fail_backoff: Duration::from_millis(10),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, factory, worker_cfg);

    // 1. Arm 65°C guard -> confirms 150W -> 80W tier-2 clamp at `t0`.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(t0.is_some());

    // 2. GPU telemetry drops out continuously (`temp_c=None`, writes fail) across sensor-loss ticks.
    unavailable.store(true, Ordering::SeqCst);
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(12));
        let s = eng.tick(false);
        assert_eq!(s.power.max_temp_c, Some(65));
    }
    assert_eq!(eng.pending_gpu_clamp_for_test().3, t0);

    // 3. Advance to 121s while telemetry is STILL continuously unavailable -> centralized GPU
    //    watchdog MUST auto-release the guard AND retain pending restore + disk obligation!
    eng.advance_test_clock(Duration::from_secs(121));
    thread::sleep(Duration::from_millis(12));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R12-02: continuous missing GPU telemetry MUST still auto-release at 121s"
    );
    assert!(
        released
            .faults
            .get("thermal_guard")
            .is_some_and(|m| m.contains("sustained GPU clamping")),
        "R12-02: thermal_guard fault must record GPU watchdog auto-release: {:?}",
        released.faults
    );
    assert!(
        released.faults.contains_key("restore"),
        "R12-02: failing restoration during watchdog release must keep restore fault"
    );
    assert_eq!(
        eng.gpu_guard_state_for_test(),
        (0, false, true, true),
        "R12-02: managed_gpu and pending_gpu_restore MUST remain true while restore fails"
    );
    assert!(
        check_hw.load_gpu_restore_obligation(),
        "R12-02: disk gpu_restore_obligation MUST stay true while restore is deferred"
    );

    // 4. GPU recovers -> next tick restores stock 150W and clears all flags cleanly!
    unavailable.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(20));
    let recovered = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(eng.gpu_guard_state_for_test(), (0, false, false, false));
    assert!(!recovered.faults.contains_key("restore"));
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r12_02_failed_tier2_to_tier1_probe_preserves_gpu_tier2_watchdog_timestamp() {
    struct Tier2ToTier1ProbeFailGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        drop_constraints: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for Tier2ToTier1ProbeFailGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            let (min_w, max_w) = if self.drop_constraints.load(Ordering::SeqCst) {
                (None, None)
            } else {
                (Some(80), Some(175))
            };
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w,
                max_w,
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r12_02_failed_tier2_to_tier1_probe");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(780));
    let drop_constraints = Arc::new(AtomicBool::new(false));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let drop_f = Arc::clone(&drop_constraints);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(Tier2ToTier1ProbeFailGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            drop_constraints: Arc::clone(&drop_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C guard at 78°C -> confirms tier-2 80W clamp at `t0`.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(t0.is_some());

    // 2. GPU eases into tier-1 band (61.2°C -> `next_gpu == 1` under 65°C cap) while
    //    `probe_gpu_writable()` fails (`min_w = None, max_w = None`)!
    temp_tenths.store(612, Ordering::SeqCst);
    drop_constraints.store(true, Ordering::SeqCst);
    eng.advance_test_clock(Duration::from_secs(60));
    thread::sleep(Duration::from_millis(12));
    let mid = eng.tick(false);
    assert_eq!(mid.power.max_temp_c, Some(65));
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert_eq!(
        eng.gpu_guard_state_for_test().0,
        2,
        "R12-02: failed probe during tier-2 -> tier-1 transition must retain gpu_guard_tier=2"
    );
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R12-02: failed tier-2 -> tier-1 probe MUST NOT wipe gpu_tier2_since timestamp"
    );

    // 3. Even if constraints recover while GPU stays physically clamped at 80W in tier-1 band,
    //    `gpu_tier2_since` MUST stay alive and fire the watchdog at original `t0 + 121s`!
    drop_constraints.store(false, Ordering::SeqCst);
    eng.advance_test_clock(Duration::from_secs(30));
    thread::sleep(Duration::from_millis(12));
    let mid2 = eng.tick(false);
    assert_eq!(mid2.power.max_temp_c, Some(65));
    assert_eq!(eng.pending_gpu_clamp_for_test().3, t0);

    eng.advance_test_clock(Duration::from_secs(31));
    thread::sleep(Duration::from_millis(12));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R12-02: watchdog must release at original t0 + 121s when stuck at physical 80W clamp"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
}

#[test]
fn r12_07_quick_boost_excludes_irreversible_journal_vacuum() {
    let fx = TempFixture::new("r12_07_quick_boost_reversible_only");
    // Dry-run Quick Boost: verifies sync note contains VM+NVMe, cache drop, and TRIM, NEVER journal vacuum!
    let eng_dry = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, true);
    let snap_dry = eng_dry.handle_request(Request::Optimize {
        action: OptimizeAction::Boost,
    });
    assert!(
        snap_dry.ok,
        "dry-run Quick Boost should succeed: {:?}",
        snap_dry.error
    );
    let note_dry = snap_dry.last_action_note.as_deref().unwrap_or("");
    assert!(
        note_dry.starts_with("Quick Boost:") && note_dry.contains("VM+NVMe tuned"),
        "R12-07: Quick Boost dry-run note must confirm VM+NVMe tuning: {note_dry:?}"
    );
    assert!(
        !note_dry.to_ascii_lowercase().contains("journal")
            && !note_dry.to_ascii_lowercase().contains("vacuum"),
        "R12-07: Quick Boost MUST NEVER mention or run irreversible journal vacuuming: {note_dry:?}"
    );

    // Live non-dry-run Quick Boost: verifies immediate status note also excludes journal vacuuming!
    let fx_live = TempFixture::new("r12_07_quick_boost_live_note");
    let eng_live = ControlEngine::new(fx_live.sysfs.clone(), &fx_live.config_path, false);
    let snap_live = eng_live.handle_request(Request::Optimize {
        action: OptimizeAction::Boost,
    });
    assert!(
        snap_live.ok,
        "live Quick Boost should succeed: {:?}",
        snap_live.error
    );
    let note_live = snap_live.last_action_note.as_deref().unwrap_or("");
    assert!(
        note_live.starts_with("Quick Boost:") && note_live.contains("VM+NVMe tuned"),
        "R12-07: Quick Boost live note must confirm VM+NVMe tuning: {note_live:?}"
    );
    assert!(
        !note_live.to_ascii_lowercase().contains("journal")
            && !note_live.to_ascii_lowercase().contains("vacuum"),
        "R12-07: live Quick Boost MUST NEVER invoke journal vacuuming: {note_live:?}"
    );
}

#[test]
fn r12_08_partial_rapl_write_retains_ownership_manual_clear_restores_enable_and_uncap_aggregates_errors()
 {
    let fx = TempFixture::new("r12_08_rapl_partial_and_uncap");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    let msr_pl1 = fx
        .root
        .join("powercap/intel-rapl:0/constraint_0_power_limit_uw");
    let mmio_pl1 = fx
        .root
        .join("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw");
    let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
    let mmio_win = fx
        .root
        .join("powercap/intel-rapl-mmio:0/constraint_0_time_window_us");
    let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");
    write(&msr_pl1, "195000000");
    write(&mmio_win, "16000000");
    write(&mmio_en, "0");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000"
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "0");

    // Part A1: Partial RAPL write on `SetPowerField("cpu_pl1_w", 90)` — MSR writes 90W, MMIO fails!
    // Ownership MUST be latched so subsequent `apply_power` tick restores MSR back to 195W & MMIO enabled=0!
    fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o444)).unwrap();
    let partial = eng.handle_request(Request::SetPowerField {
        field: "cpu_pl1_w".into(),
        value: serde_json::json!(90),
    });
    assert!(!partial.ok, "partial MMIO failure must return Err");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "90000000",
        "MSR domain was modified to 90W before MMIO failed"
    );
    let _ = eng.tick(false);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R12-08: partial RAPL write MUST retain ownership so MSR restores to boot 195W"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/enabled"),
        "0",
        "R12-08: partial RAPL write cleanup MUST restore originally disabled MMIO enabled=0"
    );

    // Part A2: Anti-spike partial RAPL write under `SetTempCap(Some(70))` at cool 40°C!
    let armed_anti = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(70),
    });
    assert!(armed_anti.ok);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "55000000",
        "MSR domain dropped to 55W anti-spike cap while MMIO failed"
    );
    let disarmed_anti = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(
        disarmed_anti.ok,
        "disarm should cleanly restore MSR + untouched MMIO: {:?}",
        disarmed_anti.error
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R12-08: disarm after partial anti-spike write MUST restore MSR back to 195W"
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "0");
    fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o644)).unwrap();

    // Part B: Clearing final manual PL1/PL2 override MUST restore originally disabled MMIO `enabled=0`!
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl1_w".into(),
            value: serde_json::json!(90),
        })
        .ok
    );
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl2_w".into(),
            value: serde_json::json!(110),
        })
        .ok
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");
    // Clearing PL1 while PL2 is still active keeps MMIO enabled=1:
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl1_w".into(),
            value: serde_json::Value::Null,
        })
        .ok
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");
    // Clearing final PL2 override restores both stock limits AND MMIO `enabled=0`!
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl2_w".into(),
            value: serde_json::Value::Null,
        })
        .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/enabled"),
        "0",
        "R12-08: clearing final manual PL1/PL2 override MUST restore originally disabled MMIO enabled=0"
    );
    let _ = msr_pl1;

    // Part C: `UncapMaxWatts` MUST aggregate `max_perf_pct` and `cpu_pl1_window_*` restoration errors!
    fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        })
        .ok
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_time_window_us"),
        "2000000"
    );
    fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&mmio_win, fs::Permissions::from_mode(0o444)).unwrap();
    let uncap = eng.handle_request(Request::UncapMaxWatts);
    let _ = fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644));
    let _ = fs::set_permissions(&mmio_win, fs::Permissions::from_mode(0o644));
    assert!(
        !uncap.ok,
        "R12-08: UncapMaxWatts must return Err when P-State or PL1-window restore fails"
    );
    let err_msg = uncap.error.as_deref().unwrap_or("");
    assert!(
        err_msg.contains("max_perf_pct") && err_msg.contains("cpu_pl1_window_mmio"),
        "R12-08: UncapMaxWatts must aggregate BOTH max_perf_pct and cpu_pl1_window_mmio errors: {err_msg:?}"
    );
}

// ---------------------------------------------------------------------------
// Round 14 Hardening Regressions (`R13-01`, `R13-02`, `R13-03`, `R13-06`,
// `R13-07`, `R13-11`, `R13-13`)
// ---------------------------------------------------------------------------

#[test]
fn r13_01_shutdown_before_unblock_unchanged_85w_leaves_external_85w_alone_in_exec_stop_post() {
    struct GatedExternal85wGpu {
        mgmt_w: Arc<AtomicU32>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        unavailable: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for GatedExternal85wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            if self.unavailable.load(Ordering::SeqCst) {
                return NvmlSnapshot {
                    name: Some("Mock RTX 3080 Ti".into()),
                    temp_c: None,
                    watts_live: None,
                    management_limit_w: None,
                    enforced_limit_w: None,
                    default_w: Some(150),
                    min_w: None,
                    max_w: None,
                    ..Default::default()
                };
            }
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                // Delayed write leaves external 85W limit untouched!
                return PowerSetOutcome::Ok;
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r13_01_shutdown_before_unblock_unchanged");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(85));
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let unavailable = Arc::new(AtomicBool::new(false));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let gate_f = Arc::clone(&gate);
    let unavail_f = Arc::clone(&unavailable);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(GatedExternal85wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            gate: Arc::clone(&gate_f),
            unavailable: Arc::clone(&unavail_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(5),
        write_fail_backoff: Duration::from_secs(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm 65°C guard -> clamp(80) stalls past timeout; `pending_gpu_dispatch` persisted on disk!
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
    let persisted = check_hw
        .load_pending_gpu_dispatch()
        .expect("R13-01: pending_gpu_dispatch MUST be persisted before NVML clamp");
    assert_eq!(persisted.pre_dispatch_w, 85);
    assert!(!persisted.prev_obligation);

    // 2. Graceful shutdown BEFORE the stalled worker unblocks!
    eng.restore_on_shutdown();
    assert_eq!(
        *history.lock().unwrap(),
        vec![80],
        "R13-01: shutdown while stalled MUST NOT blindly write 150W over external 85W"
    );
    assert!(
        check_hw.load_pending_gpu_dispatch().is_some(),
        "R13-01: shutdown while stalled MUST keep pending_gpu_dispatch persisted for ExecStopPost"
    );
    // Unblock worker thread so `drop(eng)` joins cleanly (hardware stays untouched at 85W).
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    drop(eng);

    // 3. Standalone ExecStopPost while telemetry is unavailable -> MUST DEFER (0 writes, keeps record)!
    unavailable.store(true, Ordering::SeqCst);
    let deferred = Hardware::restore_boot_defaults_from_disk_with_gpu(
        sysfs.clone(),
        false,
        Arc::clone(&factory),
        worker_cfg,
    );
    assert!(
        deferred
            .as_ref()
            .is_err_and(|e| e.contains("deferred") && e.contains("unresolved GPU dispatch")),
        "R13-01: ExecStopPost with unavailable telemetry must defer pending dispatch: {deferred:?}"
    );
    assert!(check_hw.load_pending_gpu_dispatch().is_some());
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
    assert_eq!(*history.lock().unwrap(), vec![80]);

    // 4. Telemetry recovers showing 85W untouched -> ExecStopPost rolls back obligation & leaves 85W!
    unavailable.store(false, Ordering::SeqCst);
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        85,
        "R13-01: ExecStopPost MUST leave untouched external 85W alone after reconciling persisted dispatch"
    );
    assert_eq!(*history.lock().unwrap(), vec![80]);
    assert!(check_hw.load_pending_gpu_dispatch().is_none());
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r13_01_shutdown_before_unblock_reduced_hardware_restores_stock_in_exec_stop_post() {
    struct GatedDelayedReduceGpu {
        mgmt_w: Arc<AtomicU32>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for GatedDelayedReduceGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(78.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r13_01_shutdown_before_unblock_reduced");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(GatedDelayedReduceGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            gate: Arc::clone(&gate_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(25),
        write_timeout: Duration::from_millis(25),
        cache_ttl: Duration::from_millis(5),
        write_fail_backoff: Duration::from_secs(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm 65°C guard -> clamp(80) stalls past timeout; `pending_gpu_dispatch` on disk!
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
    assert!(check_hw.load_pending_gpu_dispatch().is_some());

    // 2. Shutdown BEFORE unblock -> leaves `pending_gpu_dispatch` on disk; then delayed write lands 80W!
    eng.restore_on_shutdown();
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    drop(eng);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert!(check_hw.load_pending_gpu_dispatch().is_some());

    // 3. Standalone ExecStopPost reconciles `80W < 150W`, promotes obligation, and restores 150W!
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        150,
        "R13-01: ExecStopPost MUST restore stock 150W when persisted dispatch landed a reduction"
    );
    assert_eq!(*history.lock().unwrap(), vec![80, 150]);
    assert!(check_hw.load_pending_gpu_dispatch().is_none());
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r13_02_armed_to_armed_cap_reapply_preserves_gpu_and_cpu_watchdogs() {
    // Part A: GPU watchdog & sensor-loss counter survive armed-to-armed SetTempCap(Some(65))!
    {
        struct DropOutGpu {
            mgmt_w: Arc<AtomicU32>,
            unavailable: Arc<AtomicBool>,
        }
        impl GpuBackend for DropOutGpu {
            fn snapshot(&self) -> NvmlSnapshot {
                if self.unavailable.load(Ordering::SeqCst) {
                    return NvmlSnapshot {
                        name: Some("Mock RTX 3080 Ti".into()),
                        default_w: Some(150),
                        ..Default::default()
                    };
                }
                let cur = self.mgmt_w.load(Ordering::SeqCst);
                NvmlSnapshot {
                    name: Some("Mock RTX 3080 Ti".into()),
                    temp_c: Some(78.0),
                    watts_live: Some(cur as f32),
                    management_limit_w: Some(cur),
                    enforced_limit_w: Some(cur),
                    default_w: Some(150),
                    min_w: Some(80),
                    max_w: Some(175),
                    ..Default::default()
                }
            }
            fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
                if self.unavailable.load(Ordering::SeqCst) {
                    return PowerSetOutcome::Failed(15);
                }
                self.mgmt_w.store(watts, Ordering::SeqCst);
                PowerSetOutcome::Ok
            }
        }

        let fx = TempFixture::new("r13_02_gpu_cap_reapply_watchdog");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let unavailable = Arc::new(AtomicBool::new(false));
        let mgmt_f = Arc::clone(&mgmt_w);
        let unavail_f = Arc::clone(&unavailable);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(DropOutGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                unavailable: Arc::clone(&unavail_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        let t0 = eng.pending_gpu_clamp_for_test().3;
        assert!(t0.is_some());

        // Telemetry drops out; advance to t0 + 100s and reapply SetTempCap(Some(65))!
        unavailable.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));
        let _ = eng.tick(false);
        assert_eq!(eng.guard_internal_counters_for_test().3, 1);

        eng.advance_test_clock(Duration::from_secs(100));
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(
            eng.pending_gpu_clamp_for_test().3,
            t0,
            "R13-02: armed-to-armed SetTempCap MUST NOT reset gpu_tier2_since deadline"
        );
        assert!(
            eng.guard_internal_counters_for_test().3 >= 2,
            "R13-02: armed-to-armed SetTempCap MUST NOT clear gpu_sensor_miss_ticks"
        );

        // Advance 21s more (total t0 + 121s) -> MUST still auto-release on original deadline!
        eng.advance_test_clock(Duration::from_secs(21));
        thread::sleep(Duration::from_millis(12));
        let released = eng.tick(false);
        assert_eq!(
            released.power.max_temp_c, None,
            "R13-02: GPU watchdog MUST still expire at original t0 + 121s after cap reapply"
        );
    }

    // Part B: CPU sustained heavy-clamp watchdog survives armed-to-armed SetTempCap(Some(65))!
    {
        let fx = TempFixture::new("r13_02_cpu_cap_reapply_watchdog");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        // CPU spikes to 85°C under 65°C cap -> enters tier-4 heavy CPU clamp at `t0`.
        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        let t0 = eng.cpu_tier3_since_for_test();
        assert!(t0.is_some());

        // At t0 + 100s, reapply SetTempCap(Some(65)) -> deadline MUST NOT reset!
        eng.advance_test_clock(Duration::from_secs(100));
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(
            eng.cpu_tier3_since_for_test(),
            t0,
            "R13-02: armed-to-armed SetTempCap MUST NOT reset CPU tier3_since deadline"
        );

        // Advance 21s more (total t0 + 121s) -> MUST still auto-release on original deadline!
        eng.advance_test_clock(Duration::from_secs(21));
        let released = eng.tick(false);
        assert_eq!(
            released.power.max_temp_c, None,
            "R13-02: CPU watchdog MUST still expire at original t0 + 121s after cap reapply"
        );
    }
}

#[test]
fn r13_03_tier1_below_floor_79w_readback_retains_watchdog_and_releases_at_121s() {
    struct Tier1BelowFloor79wGpu {
        mgmt_w: Arc<AtomicU32>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for Tier1BelowFloor79wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            // 62°C under 65°C cap -> logical tier 1 (`target_w = 95W`)!
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(62.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            let applied = if watts <= 95 { 79 } else { watts };
            self.mgmt_w.store(applied, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r13_03_tier1_below_floor_79w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));
    let mgmt_f = Arc::clone(&mgmt_w);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(Tier1BelowFloor79wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(0),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C guard at 62°C (logical tier 1 -> 95W request, hardware settles at 79W!).
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 79);
    assert_eq!(eng.gpu_guard_state_for_test().0, 1);
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(
        t0.is_some(),
        "R13-03: physical below-floor 79W drop at logical tier 1 must arm watchdog immediately"
    );
    let note = armed.power.thermal_guard_note.as_deref().unwrap_or("");
    assert!(
        !note.contains("≥ 80W") && note.contains("79W"),
        "R13-11: below-floor 79W clamp note must NEVER claim '≥ 80W': {note:?}"
    );

    // 2. Subsequent held-clamp tick at 62°C (logical tier 1, probe_gpu_writable == true!) MUST keep
    //    `gpu_tier2_since == t0` intact!
    eng.advance_test_clock(Duration::from_secs(60));
    thread::sleep(Duration::from_millis(12));
    let mid = eng.tick(false);
    assert_eq!(mid.power.max_temp_c, Some(65));
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R13-03: tier-1 held-clamp tick at physical 79W MUST NOT clear gpu_tier2_since"
    );

    // 3. Advance 61s more (total t0 + 121s) -> watchdog auto-releases and restores stock 150W!
    eng.advance_test_clock(Duration::from_secs(61));
    thread::sleep(Duration::from_millis(12));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R13-03: physical 79W clamp at logical tier 1 MUST auto-release at 121s"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 150);
    assert_eq!(*history.lock().unwrap(), vec![95, 150]);
}

#[test]
fn r13_06_failed_final_manual_pl1_clear_retains_ownership_reports_error_and_retries() {
    let fx = TempFixture::new("r13_06_failed_manual_pl1_clear");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    let msr_pl1 = fx
        .root
        .join("powercap/intel-rapl:0/constraint_0_power_limit_uw");
    let mmio_pl1 = fx
        .root
        .join("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw");
    let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
    write(&msr_pl1, "195000000");
    write(&mmio_en, "0");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // 1. Set manual cpu_pl1_w = 90 -> modifies MSR + MMIO and flips MMIO enabled -> 1.
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "cpu_pl1_w".into(),
            value: serde_json::json!(90),
        })
        .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "90000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "90000000"
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");

    // 2. Make BOTH MMIO PL1 and MMIO enabled read-only -> clear cpu_pl1_w MUST restore MSR,
    //    aggregate BOTH cpu_pl1_mmio and rapl_mmio_enabled errors, return ok=false, and retain ownership!
    fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&mmio_en, fs::Permissions::from_mode(0o444)).unwrap();
    let clear = eng.handle_request(Request::SetPowerField {
        field: "cpu_pl1_w".into(),
        value: serde_json::Value::Null,
    });
    assert!(
        !clear.ok,
        "R13-06: failed manual PL1 clear must return ok=false"
    );
    assert!(
        !clear.last_action_ok,
        "R13-06: failed manual PL1 clear must set last_action_ok=false"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "independent MSR domain must still restore cleanly"
    );
    let err = clear.error.as_deref().unwrap_or("");
    assert!(
        err.contains("cpu_pl1_mmio") && err.contains("rapl_mmio_enabled"),
        "R13-06: clear error must aggregate BOTH watt and enable restoration failures: {err:?}"
    );
    assert!(clear.faults.contains_key("restore"));

    // 3. Restore MMIO write permissions -> next daemon tick MUST retry and complete restoration!
    fs::set_permissions(&mmio_pl1, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&mmio_en, fs::Permissions::from_mode(0o644)).unwrap();
    let recovered = eng.tick(false);
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000",
        "R13-06: retained ownership must retry and restore MMIO PL1 on next tick"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/enabled"),
        "0",
        "R13-06: retained ownership must retry and restore MMIO enabled=0 on next tick"
    );
    assert!(
        !recovered.faults.contains_key("restore"),
        "R13-06: restore fault must clear after successful retry: {:?}",
        recovered.faults
    );
}

#[test]
fn r13_07_warmer_cap_70_to_80_at_tier0_restores_anti_spike_baseline() {
    let fx = TempFixture::new("r13_07_warmer_cap_70_to_80_tier0");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    let msr_pl1 = fx
        .root
        .join("powercap/intel-rapl:0/constraint_0_power_limit_uw");
    let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
    write(&msr_pl1, "195000000");
    write(&mmio_en, "0");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // 1. Arm 70°C at cool 40°C (tier 0) -> applies 55W/75W anti-spike shield.
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        })
        .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "55000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "55000000"
    );
    assert_eq!(fx.read("powercap/intel-rapl-mmio:0/enabled"), "1");

    // 2. Switch to warmer 80°C (above anti-spike 75°C threshold) while STILL at tier 0 -> MUST
    //    restore stock MSR/MMIO watts AND original MMIO enabled=0!
    let warmer = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(80),
    });
    assert!(warmer.ok);
    assert_eq!(warmer.power.max_temp_c, Some(80));
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R13-07: switching 70°C -> 80°C at tier 0 must restore MSR PL1 baseline"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000",
        "R13-07: switching 70°C -> 80°C at tier 0 must restore MMIO PL1 baseline"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/enabled"),
        "0",
        "R13-07: switching 70°C -> 80°C at tier 0 must restore originally disabled MMIO enabled=0"
    );
}

#[test]
fn r13_11_fan_floor_pct_telemetry_exports_47_pct_on_precool() {
    let fx = TempFixture::new("r13_11_fan_floor_pct_47");
    // Start cool so observed idle baseline is 40°C, allowing a 70°C cap.
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // Raise CPU temp to exact pre-cool floor edge: `cap - 8.0 = 62.0°C` -> raw floor 120 -> 47%!
    fx.write_rel("hwmon/hwmon10/temp1_input", "62000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "62000\n");
    let snap = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(70),
    });
    assert!(snap.ok);
    assert_eq!(
        snap.power.guard_fan_floor_pct, 47,
        "R13-11: pre-cool fan floor raw=120 must export guard_fan_floor_pct == 47"
    );
    assert_eq!(
        snap.power.guard_fans_applied,
        Some(true),
        "R13-11: confirmed EC fan boost writes must export guard_fans_applied == Some(true)"
    );
}

#[test]
fn r13_13_failed_trim_reports_last_action_ok_false_and_optimize_fault() {
    let mut fx = TempFixture::new("r13_13_failed_trim_honest_status");
    fx.sysfs.proc_roots.fstrim_bin = Some(std::path::PathBuf::from("/bin/false"));

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let init = eng.handle_request(Request::Optimize {
        action: OptimizeAction::Boost,
    });
    assert!(init.ok, "spawning background Quick Boost should succeed");

    // Wait for background maint worker to finish `/bin/false` TRIM (takes ~2ms).
    let deadline = Instant::now() + Duration::from_secs(2);
    while eng.maint_running_for_test() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !eng.maint_running_for_test(),
        "background maintenance worker should finish promptly"
    );

    let (_, snap) = eng.current_snapshot();
    assert!(
        !snap.last_action_ok,
        "R13-13: failed TRIM in Quick Boost MUST set last_action_ok = false (note={:?})",
        snap.last_action_note
    );
    assert!(
        snap.faults
            .get("optimize")
            .is_some_and(|m| m.contains("TRIM failed")),
        "R13-13: failed TRIM must surface optimize fault: {:?}",
        snap.faults
    );
    let note = snap.last_action_note.as_deref().unwrap_or("");
    assert!(
        note.contains("TRIM failed"),
        "R13-13: last_action_note must report TRIM failure honestly: {note:?}"
    );
}

// ---------------------------------------------------------------------------
// Round 15 Hardening Regressions (`R14-01`, `R14-02`, `R14-03`, `R14-07`, `R14-09`)
// ---------------------------------------------------------------------------

#[test]
fn r14_01_cached_150w_fresh_85w_persists_85w_while_blocked_and_exec_stop_post_preserves_85w() {
    struct StaleCacheFresh85wGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for StaleCacheFresh85wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                // Delayed write completes WITHOUT changing external 85W limit!
                return PowerSetOutcome::Ok;
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r14_01_cached_150w_fresh_85w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(780));
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let gate_f = Arc::clone(&gate);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(StaleCacheFresh85wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            gate: Arc::clone(&gate_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    // Long 5s cache TTL so `read_gpu()` serves cached 150W while fresh read inside setter sees 85W!
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(30),
        write_timeout: Duration::from_millis(30),
        cache_ttl: Duration::from_secs(5),
        write_fail_backoff: Duration::from_secs(60),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );
    // Warm 150W cached snapshot (at 78°C) before external controller lowers live limit to 85W!
    let _ = eng.tick(true);
    mgmt_w.store(85, Ordering::SeqCst);

    // 1. Arm 65°C guard -> `read_gpu()` sees cached 150W, setter queries FRESH 85W, persists
    //    `pre_dispatch_w == 85` BEFORE queueing NVML `set_power_limit(80)`, then blocks!
    let eng_bg = Arc::clone(&eng);
    let arm_thread = thread::spawn(move || {
        eng_bg.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
    });
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }

    // 2. Inspect persisted `BootDefaultsBundle` on disk WHILE worker is STILL BLOCKED!
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
    let persisted = check_hw
        .load_pending_gpu_dispatch()
        .expect("R14-01: pending_gpu_dispatch MUST be persisted before NVML write starts");
    assert_eq!(
        persisted.pre_dispatch_w, 85,
        "R14-01: persisted pre_dispatch_w MUST record authoritative fresh 85W (NEVER stale cached 150W!)"
    );
    assert_eq!(persisted.target_w, 80);
    assert!(!persisted.prev_obligation);

    // Let arm request time out cleanly while worker stays blocked, then shut down before unblock!
    let _ = arm_thread.join().unwrap();
    eng.restore_on_shutdown();
    {
        let (lock, cv) = &*gate;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    drop(eng);

    // 3. Standalone ExecStopPost reconciles live 85W >= persisted 85W -> leaves external 85W untouched!
    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        85,
        "R14-01: ExecStopPost MUST leave untouched external 85W alone"
    );
    assert_eq!(*history.lock().unwrap(), vec![80]);
    assert!(check_hw.load_pending_gpu_dispatch().is_none());
    assert!(!check_hw.load_gpu_restore_obligation());
}

#[test]
fn r14_02_cpu_tier4_to_tier2_failed_lift_fires_watchdog_at_121s() {
    let fx = TempFixture::new("r14_02_cpu_tier4_to_tier2_failed_lift");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // 1. CPU spikes to 85°C under 65°C cap -> tier 4 heavy clamp at `t0`.
    fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    let t0 = eng.cpu_tier3_since_for_test();
    assert!(t0.is_some());
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

    // 2. Make max_perf_pct read-only and drop temp to 61°C (`next_tier == 2` under 65°C cap:
    //    `61.0 <= cap - 3.0` and `>= cap - 6.0`) -> lift to 70% FAILS while tier genuinely drops to 2!
    fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
    fx.write_rel("hwmon/hwmon10/temp1_input", "61000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "61000\n");
    eng.advance_test_clock(Duration::from_secs(30));
    let mid1 = eng.tick(false);
    assert_eq!(mid1.power.max_temp_c, Some(65));
    assert_eq!(
        eng.cpu_guard_tier_for_test(),
        2,
        "R15-01: 61°C under 65°C cap must genuinely reach tier 2 (not stay in tier 3 hysteresis)"
    );
    assert_eq!(
        eng.cpu_tier3_since_for_test(),
        t0,
        "R14-02: failed tier 4 -> tier 2 lift MUST keep original tier3_since"
    );

    // 3. Subsequent tick while still at tier 2 (`prev_cpu_tier == 2`, `next_tier == 2`) at t0 + 121s
    //    MUST evaluate the existing `tier3_since` deadline and auto-release the guard!
    eng.advance_test_clock(Duration::from_secs(91));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R14-02: retained tier3_since at tier 2 MUST auto-release guard at 121s"
    );
    assert!(
        eng.pending_cpu_restore_for_test(),
        "R15-01: failed post-watchdog CPU restore MUST remain pending across disarm"
    );
    fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644)).unwrap();
    let retried = eng.tick(false);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert!(!eng.pending_cpu_restore_for_test());
    assert!(!retried.faults.contains_key("restore"));
}

#[test]
fn r14_02_cpu_tier4_to_tier0_failed_release_retains_watchdog_and_fires_at_121s() {
    // Part A: Failed tier-4 -> tier-0 release keeps `pending_cpu_restore` + `tier3_since` and
    // auto-releases at t0 + 121s!
    {
        let fx = TempFixture::new("r14_02_cpu_tier4_to_tier0_failed_release");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        let t0 = eng.cpu_tier3_since_for_test();
        assert!(t0.is_some());

        // Make max_perf_pct read-only and cool CPU all the way to 45°C (`next_tier == 0`)!
        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
        fx.write_rel("hwmon/hwmon10/temp1_input", "45000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "45000\n");
        eng.advance_test_clock(Duration::from_secs(30));
        let mid1 = eng.tick(false);
        assert_eq!(mid1.power.max_temp_c, Some(65));
        assert_eq!(
            eng.cpu_tier3_since_for_test(),
            t0,
            "R14-02: failed tier 4 -> tier 0 release MUST retain tier3_since"
        );

        // Next tick at tier 0 (`prev_cpu_tier == 0`, `next_tier == 0`) retries and STILL retains `t0`!
        eng.advance_test_clock(Duration::from_secs(30));
        let mid2 = eng.tick(false);
        assert_eq!(mid2.power.max_temp_c, Some(65));
        assert_eq!(eng.cpu_tier3_since_for_test(), t0);

        // Advance to t0 + 121s -> watchdog auto-releases, but `max_perf_pct` is STILL read-only
        // so `pending_cpu_restore` MUST survive disarm and retry on subsequent inactive ticks (`R15-01`)!
        eng.advance_test_clock(Duration::from_secs(61));
        let released = eng.tick(false);
        assert_eq!(
            released.power.max_temp_c, None,
            "R14-02: failed tier-0 release MUST auto-release guard at 121s"
        );
        assert!(
            eng.pending_cpu_restore_for_test(),
            "R15-01: pending_cpu_restore MUST survive watchdog disarm while P-State write still fails"
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

        // Restore write permission AFTER disarm -> inactive tick MUST restore physical max_perf_pct!
        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644)).unwrap();
        let recovered = eng.tick(false);
        assert_eq!(
            fx.read("cpu/intel_pstate/max_perf_pct"),
            "100",
            "R15-01: inactive tick after disarm MUST restore physical max_perf_pct to stock"
        );
        assert!(!eng.pending_cpu_restore_for_test());
        assert!(!recovered.faults.contains_key("restore"));
    }

    // Part B: If permissions recover before 120s, `pending_cpu_restore` retries and clears `tier3_since`!
    {
        let fx = TempFixture::new("r14_02_cpu_tier4_to_tier0_retry_recovers");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        let t0 = eng.cpu_tier3_since_for_test();
        assert!(t0.is_some());

        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
        fx.write_rel("hwmon/hwmon10/temp1_input", "45000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "45000\n");
        eng.advance_test_clock(Duration::from_secs(30));
        let _ = eng.tick(false);
        assert_eq!(eng.cpu_tier3_since_for_test(), t0);

        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644)).unwrap();
        eng.advance_test_clock(Duration::from_secs(10));
        let recovered = eng.tick(false);
        assert_eq!(recovered.power.max_temp_c, Some(65));
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(
            eng.cpu_tier3_since_for_test(),
            None,
            "R14-02: once pending_cpu_restore succeeds, tier3_since must clear cleanly"
        );
    }
}

#[test]
fn r14_03_saved_80w_override_rejects_79w_convergence_retains_watchdog_and_clears_fault_on_real_80w()
{
    struct Sticky79wGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        stick_at_79: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for Sticky79wGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            let applied = if self.stick_at_79.load(Ordering::SeqCst) && watts <= 95 {
                79
            } else {
                watts
            };
            self.mgmt_w.store(applied, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r14_03_saved_80w_rejects_79w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(780));
    let stick_at_79 = Arc::new(AtomicBool::new(true));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let stick_f = Arc::clone(&stick_at_79);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(Sticky79wGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            stick_at_79: Arc::clone(&stick_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(0),
        write_fail_backoff: Duration::from_millis(15),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C guard at 78°C -> drops 150W -> 79W (`AppliedOutOfBand(79)`, arms watchdog `t0`,
    //    sets `faults["gpu_clamp"]`).
    let armed = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(armed.ok);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 79);
    assert!(armed.faults.contains_key("gpu_clamp"));
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(t0.is_some());

    // 2. User saves non-stock override `gpu_limit_w = 80` while hot.
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(80),
        })
        .ok
    );

    // 3. GPU cools to 50°C (`next_gpu == 0`) while driver STILL holds 79W -> `reapply_gpu_override_limit_w(80)`
    //    MUST NOT short-circuit or accept 79W as converged! It must attempt the write, reject 79W,
    //    retain `pending_gpu_restore`, `gpu_tier2_since == t0`, and `faults["gpu_clamp"]`!
    temp_tenths.store(500, Ordering::SeqCst);
    eng.advance_test_clock(Duration::from_secs(30));
    thread::sleep(Duration::from_millis(12));
    let stuck = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 79);
    assert!(
        history.lock().unwrap().len() >= 2,
        "R14-03: 79W MUST NOT short-circuit as 'already at 80W' — write must be attempted: {:?}",
        *history.lock().unwrap()
    );
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R14-03: rejected 79W convergence MUST preserve original gpu_tier2_since"
    );
    assert!(
        stuck.faults.contains_key("gpu_clamp") && stuck.faults.contains_key("restore"),
        "R14-03: rejected 79W convergence must keep gpu_clamp and restore faults: {:?}",
        stuck.faults
    );
    assert!(
        eng.gpu_guard_state_for_test().3,
        "pending_gpu_restore must stay true"
    );

    // 4. Driver recovers so 80W actually sticks -> after short backoff elapses, tick confirms real
    //    80W and clears `gpu_clamp`, `restore`, `pending_gpu_restore`, and `gpu_tier2_since`!
    stick_at_79.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(25));
    let recovered = eng.tick(false);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
    assert!(
        !recovered.faults.contains_key("gpu_clamp") && !recovered.faults.contains_key("restore"),
        "R14-03: verified >= 80W saved-override restoration must clear gpu_clamp and restore faults: {:?}",
        recovered.faults
    );
    assert_eq!(eng.pending_gpu_clamp_for_test().3, None);
    assert!(!eng.gpu_guard_state_for_test().3);
}

#[test]
fn r14_07_gpu_tier2_to_tier1_cooldown_exports_actual_82_pct_not_100() {
    struct CooldownGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
    }

    impl GpuBackend for CooldownGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(80),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r14_07_actual_82_pct_fan_floor");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(780));
    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(CooldownGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. Arm 65°C guard at 78°C -> tier-2 GPU clamp (80W), fans 255 (100%).
    let hot = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(hot.ok);
    assert_eq!(hot.power.guard_fan_floor_pct, 100);
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);

    // 2. GPU cools to 61.0°C (`cap - 4°C`): `guard_fan_floor` drops to raw 210 (`82%`) while
    //    physical 80W retains `gpu_guard_tier == 2`! Telemetry MUST export actual `82%`, NOT `100%`!
    temp_tenths.store(610, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let cooled = eng.tick(false);
    assert_eq!(eng.gpu_guard_state_for_test().0, 2);
    assert_eq!(
        fx.read("hwmon/hwmon4/fan1_boost"),
        "210",
        "EC fan floor should be commanded to raw 210"
    );
    assert_eq!(
        cooled.power.guard_fan_floor_pct, 82,
        "R14-07: guard_fan_floor_pct MUST export actual commanded 82% (raw 210), NEVER fabricate 100%"
    );
}

#[test]
fn r14_09_maint_worker_launch_failure_and_delayed_trim_failure_set_last_action_ok_false() {
    // Part A1: Background TRIM worker launch failure returns typed Err and sets last_action_ok=false!
    {
        let fx = TempFixture::new("r14_09_trim_spawn_failure");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        eng.set_fail_maint_spawn_for_test(true);

        let snap = eng.handle_request(Request::Optimize {
            action: OptimizeAction::Trim,
        });
        assert!(
            !snap.ok,
            "R14-09: TRIM worker launch failure must return ok=false"
        );
        assert!(
            !snap.last_action_ok,
            "R14-09: TRIM worker launch failure MUST set last_action_ok=false"
        );
        assert!(
            snap.faults
                .get("optimize")
                .is_some_and(|m| m.contains("failed to start background TRIM")),
            "R14-09: TRIM launch failure must surface optimize fault: {:?}",
            snap.faults
        );
    }

    // Part A2: Quick Boost worker launch failure returns typed Err and sets last_action_ok=false!
    {
        let fx = TempFixture::new("r14_09_boost_spawn_failure");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        eng.set_fail_maint_spawn_for_test(true);

        let snap = eng.handle_request(Request::Optimize {
            action: OptimizeAction::Boost,
        });
        assert!(
            !snap.ok,
            "R14-09: Boost worker launch failure must return ok=false"
        );
        assert!(
            !snap.last_action_ok,
            "R14-09: Boost worker launch failure MUST set last_action_ok=false"
        );
        assert!(
            snap.faults
                .get("optimize")
                .is_some_and(|m| m.contains("failed to start maintenance worker")),
            "R14-09: Boost launch failure must surface optimize fault: {:?}",
            snap.faults
        );
    }

    // Part B: Standalone async TRIM failure broadcasts an updated snapshot with last_action_ok=false!
    {
        let mut fx = TempFixture::new("r14_09_async_trim_failure_broadcast");
        fx.sysfs.proc_roots.fstrim_bin = Some(std::path::PathBuf::from("/bin/false"));
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        let init = eng.handle_request(Request::Optimize {
            action: OptimizeAction::Trim,
        });
        assert!(
            init.ok,
            "launching standalone background TRIM should succeed"
        );
        let (ver_after_launch, _) = eng.current_snapshot();

        let deadline = Instant::now() + Duration::from_secs(2);
        while eng.trim_running_for_test() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!eng.trim_running_for_test());

        let (ver_final, final_snap) = eng.current_snapshot();
        assert!(
            ver_final > ver_after_launch,
            "R14-09: async TRIM completion must publish a newer broadcasted snapshot version"
        );
        assert!(
            !final_snap.last_action_ok,
            "R14-09: delayed standalone TRIM failure must set last_action_ok=false"
        );
        assert!(
            final_snap
                .faults
                .get("optimize")
                .is_some_and(|m| m.contains("TRIM failed")),
            "R14-09: delayed standalone TRIM failure must surface optimize fault: {:?}",
            final_snap.faults
        );
    }
}

// ---------------------------------------------------------------------------
// Round 16 Hardening Regressions (`R15-01`, `R15-02`, `R15-03`, `R15-06`, `R15-07`, `R15-10`)
// ---------------------------------------------------------------------------

#[test]
fn r15_01_post_watchdog_disarm_cpu_restore_retries_on_inactive_ticks_until_verified() {
    // Part A: Watchdog auto-release while P-State write fails keeps `pending_cpu_restore = true`
    // across inactive ticks and restores stock once writable again.
    {
        let fx = TempFixture::new("r15_01_watchdog_post_disarm_retry");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
        eng.advance_test_clock(Duration::from_secs(121));
        let disarmed = eng.tick(false);
        assert_eq!(disarmed.power.max_temp_c, None);
        assert!(eng.pending_cpu_restore_for_test());
        assert!(
            disarmed
                .faults
                .get("restore")
                .is_some_and(|m| m.contains("max_perf_pct"))
        );

        // Another inactive tick while still read-only keeps pending obligation & restore fault.
        let still_failing = eng.tick(false);
        assert!(eng.pending_cpu_restore_for_test());
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
        assert!(still_failing.faults.contains_key("restore"));

        // Write access returns -> next inactive tick physically restores stock and clears fault.
        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644)).unwrap();
        let restored = eng.tick(false);
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert!(!eng.pending_cpu_restore_for_test());
        assert!(
            !restored.faults.contains_key("restore"),
            "R15-01: restore fault must clear after verified post-disarm CPU restoration: {:?}",
            restored.faults
        );
    }

    // Part B: Sensor-loss fail-safe disarm while P-State write fails also keeps `pending_cpu_restore`
    // and retries on subsequent inactive ticks until verified.
    {
        let fx = TempFixture::new("r15_01_sensor_loss_post_disarm_retry");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        let max_perf = fx.root.join("cpu/intel_pstate/max_perf_pct");
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o444)).unwrap();
        // Make CPU temp sensor unreadable for 3 ticks -> sensor-loss auto-releases guard.
        fx.write_rel("hwmon/hwmon10/temp1_input", "invalid\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "invalid\n");
        let _ = eng.tick(false);
        let _ = eng.tick(false);
        let disarmed = eng.tick(false);
        assert_eq!(disarmed.power.max_temp_c, None);
        assert!(
            eng.pending_cpu_restore_for_test(),
            "R15-01: sensor-loss disarm MUST preserve pending_cpu_restore when P-State write fails"
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

        fs::set_permissions(&max_perf, fs::Permissions::from_mode(0o644)).unwrap();
        let restored = eng.tick(false);
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert!(!eng.pending_cpu_restore_for_test());
        assert!(!restored.faults.contains_key("restore"));
    }
}

#[test]
fn r15_02_unavailable_initial_rapl_pl1_backfills_before_clamp_and_restores_across_disarm_and_exec_stop_post()
 {
    let fx = TempFixture::new("r15_02_rapl_baseline_backfill");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    // Initial boot capture sees MSR PL1 = 0 (unavailable) -> `cpu_pl1_w: None` on disk!
    fx.write_rel("powercap/intel-rapl:0/constraint_0_power_limit_uw", "0\n");
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
        "165000000\n",
    );

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let check_hw = Hardware::new(fx.sysfs.clone(), false);
    let (init_hw, _) = check_hw
        .load_existing_boot_defaults()
        .expect("boot-defaults.json should exist");
    assert_eq!(
        init_hw.cpu_pl1_w, None,
        "initial 0 uW MSR PL1 must persist as None"
    );

    // 1. MSR PL1 becomes readable/writable at 195W, but `boot-defaults.json` parent dir is read-only
    //    so atomic backfill persistence fails -> BOTH manual override AND Thermal Guard MUST decline
    //    modifying MSR PL1!
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "195000000\n",
    );
    let boot_dir = fx.sysfs.boot_defaults_path.parent().unwrap().to_path_buf();
    fs::set_permissions(&boot_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let manual_denied = eng.handle_request(Request::SetPowerField {
        field: "cpu_pl1_w".into(),
        value: serde_json::json!(65),
    });
    assert!(
        !manual_denied.ok,
        "R15-02: manual cpu_pl1_w override MUST be declined when RAPL baseline cannot be persisted"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "MSR PL1 must remain untouched when baseline persistence fails"
    );
    assert!(manual_denied.faults.contains_key("boot_defaults"));

    // Thermal Guard at 85°C under 65°C cap must ALSO decline modifying MSR PL1 while persistence fails!
    fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
    let guard_denied = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R15-02: Thermal Guard MUST decline modifying MSR PL1 without persisted baseline"
    );
    assert!(guard_denied.faults.contains_key("boot_defaults"));

    // 2. Restore `boot-defaults.json` directory permissions -> next tick backfills 195W atomically
    //    to disk BEFORE clamping MSR PL1 to 30W!
    fs::set_permissions(&boot_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let clamped = eng.tick(false);
    assert!(!clamped.faults.contains_key("boot_defaults"));
    let (backfilled_hw, _) = check_hw
        .load_existing_boot_defaults()
        .expect("backfilled boot-defaults.json must be readable");
    assert_eq!(
        backfilled_hw.cpu_pl1_w,
        Some(195),
        "R15-02: 195W MSR PL1 baseline must be atomically persisted before clamp"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "30000000",
        "MSR PL1 should clamp cleanly to 30W after verified baseline backfill"
    );

    // 3. Disarming Thermal Guard restores MSR PL1 back to backfilled 195W!
    assert!(
        eng.handle_request(Request::SetTempCap { max_temp_c: None })
            .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R15-02: disarming Thermal Guard must restore backfilled 195W MSR PL1"
    );

    // 4. Re-clamp to 30W and verify standalone ExecStopPost (`restore_boot_defaults_from_disk`)
    //    ALSO restores 195W from the backfilled `boot-defaults.json`!
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "30000000"
    );
    drop(eng);
    assert!(Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false).unwrap());
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000",
        "R15-02: standalone ExecStopPost must restore backfilled 195W MSR PL1"
    );
}

#[test]
fn r15_03_manual_blocked_80w_write_against_external_85w_persists_pre_dispatch_and_exec_stop_post_preserves_85w()
 {
    struct GatedManualGpu {
        mgmt_w: Arc<AtomicU32>,
        apply_write: Arc<AtomicBool>,
        gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for GatedManualGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(48.0),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts == 80 {
                let (lock, cv) = &*self.gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                if self.apply_write.load(Ordering::SeqCst) {
                    self.mgmt_w.store(watts, Ordering::SeqCst);
                }
                return PowerSetOutcome::Ok;
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    // Part A: Delayed manual 80W write against external 85W leaves hardware untouched at 85W ->
    // ExecStopPost reconciles `ExactSet` (`85 == 85`) and preserves 85W!
    {
        let fx = TempFixture::new("r15_03_manual_blocked_untouched_85w");
        let mgmt_w = Arc::new(AtomicU32::new(85));
        let apply_write = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let apply_f = Arc::clone(&apply_write);
        let gate_f = Arc::clone(&gate);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(GatedManualGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                apply_write: Arc::clone(&apply_f),
                gate: Arc::clone(&gate_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            read_timeout: Duration::from_millis(30),
            write_timeout: Duration::from_millis(30),
            cache_ttl: Duration::from_millis(5),
            write_fail_backoff: Duration::from_secs(60),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        let eng_bg = Arc::clone(&eng);
        let req_thread = thread::spawn(move || {
            eng_bg.handle_request(Request::SetPowerField {
                field: "gpu_limit_w".into(),
                value: serde_json::json!(80),
            })
        });
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        // Inspect persisted `BootDefaultsBundle` on disk WHILE worker is still blocked!
        let check_hw =
            Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
        let persisted = check_hw.load_pending_gpu_dispatch().expect(
            "R15-03: manual GPU write MUST persist PendingGpuDispatch before queueing NVML",
        );
        assert_eq!(persisted.op_kind, PendingGpuOpKind::ExactSet);
        assert_eq!(persisted.pre_dispatch_w, 85);
        assert_eq!(persisted.target_w, 80);
        assert!(!persisted.prev_obligation);
        assert!(check_hw.load_gpu_restore_obligation());

        let _ = req_thread.join().unwrap();
        eng.restore_on_shutdown();
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        drop(eng);

        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
                .unwrap()
        );
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            85,
            "R15-03: ExecStopPost MUST leave untouched external 85W alone after manual stall"
        );
        assert_eq!(*history.lock().unwrap(), vec![80]);
        assert!(check_hw.load_pending_gpu_dispatch().is_none());
        assert!(!check_hw.load_gpu_restore_obligation());
    }

    // Part B (positive control): Delayed manual 80W write ACTUALLY changes hardware 85W -> 80W ->
    // ExecStopPost reconciles `ExactSet` (`80 != 85`) and restores stock 150W!
    {
        let fx = TempFixture::new("r15_03_manual_blocked_applied_80w");
        let mgmt_w = Arc::new(AtomicU32::new(85));
        let apply_write = Arc::new(AtomicBool::new(true));
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let apply_f = Arc::clone(&apply_write);
        let gate_f = Arc::clone(&gate);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(GatedManualGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                apply_write: Arc::clone(&apply_f),
                gate: Arc::clone(&gate_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            read_timeout: Duration::from_millis(30),
            write_timeout: Duration::from_millis(30),
            cache_ttl: Duration::from_millis(5),
            write_fail_backoff: Duration::from_secs(60),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        let eng_bg = Arc::clone(&eng);
        let req_thread = thread::spawn(move || {
            eng_bg.handle_request(Request::SetPowerField {
                field: "gpu_limit_w".into(),
                value: serde_json::json!(80),
            })
        });
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }
        let _ = req_thread.join().unwrap();
        eng.restore_on_shutdown();
        {
            let (lock, cv) = &*gate;
            let mut g = lock.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        drop(eng);

        assert!(
            Hardware::restore_boot_defaults_from_disk_with_gpu(
                sysfs.clone(),
                false,
                Arc::clone(&factory),
                worker_cfg,
            )
            .unwrap()
        );
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            150,
            "R15-03: positive control — confirmed manual change 85W -> 80W MUST restore stock 150W"
        );
        assert_eq!(*history.lock().unwrap(), vec![80, 150]);
        let check_hw = Hardware::new_with_gpu(sysfs, false, factory, worker_cfg);
        assert!(check_hw.load_pending_gpu_dispatch().is_none());
        assert!(!check_hw.load_gpu_restore_obligation());
    }
}

#[test]
fn r15_06_manual_80w_rejects_stale_cached_80w_when_live_79w_and_held_drift_sets_gpu_clamp_fault() {
    struct DriftingGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        reject_to_79: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for DriftingGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            let applied = if self.reject_to_79.load(Ordering::SeqCst) {
                79
            } else {
                watts
            };
            self.mgmt_w.store(applied, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    // Part A: 5s cache populated at 80W, live drifts to 79W -> manual `gpu_limit_w = 80` MUST read
    // FRESH live 79W, NEVER short-circuit on cached 80W, attempt write, and reject 79W readback!
    {
        let fx = TempFixture::new("r15_06_manual_80w_fresh_readback");
        let mgmt_w = Arc::new(AtomicU32::new(80));
        let temp_tenths = Arc::new(AtomicU32::new(450));
        let reject_to_79 = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let rej_f = Arc::clone(&reject_to_79);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(DriftingGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                reject_to_79: Arc::clone(&rej_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_secs(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Warm 5s cache at 80W, then silently drift live hardware to 79W!
        let _ = eng.tick(true);
        mgmt_w.store(79, Ordering::SeqCst);

        let resp = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(80),
        });
        assert!(
            !resp.ok,
            "R15-06: manual 80W MUST NOT short-circuit on stale cached 80W when live is 79W"
        );
        assert_eq!(
            *history.lock().unwrap(),
            vec![80],
            "R15-06: fresh readback of 79W must trigger an actual 80W write attempt"
        );
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("below safety floor")),
            "expected below-safety-floor error, got: {:?}",
            resp.error
        );
    }

    // Part B: Owned Thermal Guard clamp settled at 80W later drifts to 79W on a held hot tick ->
    // MUST set BOTH `gpu_below_floor_active` AND `faults["gpu_clamp"]`, keep watchdog, and issue
    // 0 upward writes while hot!
    {
        let fx = TempFixture::new("r15_06_held_drift_sets_gpu_clamp_fault");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let temp_tenths = Arc::new(AtomicU32::new(780));
        let reject_to_79 = Arc::new(AtomicBool::new(false));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let rej_f = Arc::clone(&reject_to_79);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(DriftingGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                reject_to_79: Arc::clone(&rej_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

        // Arm 65°C guard at 78°C -> clean 150W -> 80W clamp (no `gpu_clamp` fault yet).
        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        });
        assert!(armed.ok);
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        assert!(!armed.faults.contains_key("gpu_clamp"));
        let t0 = eng.pending_gpu_clamp_for_test().3;
        assert!(t0.is_some());
        let writes_before = history.lock().unwrap().len();

        // Hardware silently drifts from 80W to 79W on next held hot tick!
        mgmt_w.store(79, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));
        let drifted = eng.tick(false);
        assert!(
            drifted.faults.contains_key("gpu_clamp"),
            "R15-06: held clamp drifting below 80W MUST always surface faults[\"gpu_clamp\"]: {:?}",
            drifted.faults
        );
        assert!(
            drifted
                .power
                .thermal_guard_note
                .as_deref()
                .is_some_and(|n| n.contains("GPU clamp fault") || n.contains("below safe floor")),
            "R15-06: thermal_guard_note should surface GPU below-floor fault: {:?}",
            drifted.power.thermal_guard_note
        );
        assert_eq!(
            eng.pending_gpu_clamp_for_test().3,
            t0,
            "R15-06: watchdog timestamp must stay armed across below-floor drift"
        );
        assert_eq!(
            history.lock().unwrap().len(),
            writes_before,
            "R15-06: must NOT issue upward GPU power writes while GPU remains hot"
        );
    }
}

#[test]
fn r15_07_sub_floor_28w_rapl_readback_rejected_and_status_reports_measured_watts() {
    let fx = TempFixture::new("r15_07_rapl_floor_and_measured_watts");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "195000000\n",
    );
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // 1. Sub-floor 28W readback on 30W PL1 request MUST be rejected (NOT accepted by ±2W tolerance!)
    //    and `thermal_guard_note` MUST NOT claim "30W"!
    fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
    eng.set_rapl_readback_overrides_for_test(Some(28_000_000), None, None);
    let rejected_28w = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(
        rejected_28w
            .faults
            .get("thermal_guard")
            .is_some_and(|m| m.contains("below mandatory safety floor")),
        "R15-07: 28W readback for 30W request MUST be rejected as below safety floor: {:?}",
        rejected_28w.faults
    );
    assert!(
        rejected_28w
            .power
            .thermal_guard_note
            .as_deref()
            .is_some_and(|n| !n.contains("30W") && n.contains("PL1")),
        "R15-07: note must NOT falsely claim 30W when readback was 28W: {:?}",
        rejected_28w.power.thermal_guard_note
    );

    // Even 29.6W (`29_600_000 uW`) must be rejected (microwatt floor check prevents rounding up)!
    eng.set_rapl_readback_overrides_for_test(Some(29_600_000), None, None);
    let rejected_29_6w = eng.tick(false);
    assert!(
        rejected_29_6w
            .faults
            .get("thermal_guard")
            .is_some_and(|m| m.contains("below mandatory safety floor")),
        "R15-07: 29.6W microwatt readback MUST be rejected: {:?}",
        rejected_29_6w.faults
    );

    // Sub-floor 43W readback on 45W PL2 request MUST also be rejected!
    eng.set_rapl_readback_overrides_for_test(None, Some(43_000_000), None);
    let rejected_pl2 = eng.tick(false);
    assert!(
        rejected_pl2
            .faults
            .get("thermal_guard")
            .is_some_and(|m| m.contains("cpu_pl2") && m.contains("below mandatory safety floor")),
        "R15-07: 43W PL2 readback for 45W request MUST be rejected as below safety floor: {:?}",
        rejected_pl2.faults
    );

    // 2. Quantized 31W PL1 + 46W PL2 + true Intel 2.0s window quantum (`1_998_848 us`) succeed
    //    cleanly with ZERO faults, and `thermal_guard_note` MUST report actual measured `31W`
    //    (NOT nominal `30W`)!
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_time_window_us",
        "28000000\n",
    );
    eng.set_rapl_readback_overrides_for_test(Some(31_000_000), Some(46_000_000), Some(1_998_848));
    let measured_31w = eng.tick(false);
    assert!(
        !measured_31w.faults.contains_key("thermal_guard"),
        "R15-07: quantized 31W/46W + true Intel 2.0s quantum 1_998_848 us must succeed cleanly: {:?}",
        measured_31w.faults
    );
    assert!(
        measured_31w
            .power
            .thermal_guard_note
            .as_deref()
            .is_some_and(|n| n.contains("31W") && !n.contains("30W")),
        "R15-07: thermal_guard_note MUST report measured 31W instead of nominal 30W: {:?}",
        measured_31w.power.thermal_guard_note
    );

    // 3. Sub-floor window `1_900_000 us` (within old 5% tol, but below documented 2_000 us Intel
    //    quantization bound!) MUST be rejected!
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_time_window_us",
        "28000000\n",
    );
    eng.set_rapl_readback_overrides_for_test(None, None, Some(1_900_000));
    let bad_win = eng.tick(false);
    assert!(
        bad_win
            .faults
            .get("thermal_guard")
            .is_some_and(|m| m.contains("below mandatory window floor")),
        "R15-07: 1_900_000 us window readback MUST be rejected as below mandatory floor: {:?}",
        bad_win.faults
    );
    eng.set_rapl_readback_overrides_for_test(None, None, None);
}

#[test]
fn r15_10_snapshot_maint_running_tracks_background_maintenance_and_clears_on_completion() {
    let mut fx = TempFixture::new("r15_10_snapshot_maint_running");
    let slow_trim = fx.root.join("fake-fstrim.sh");
    fs::write(
        &slow_trim,
        "#!/bin/sh\nsleep 0.12\necho '/: 1 MiB trimmed'\n",
    )
    .unwrap();
    fs::set_permissions(&slow_trim, fs::Permissions::from_mode(0o755)).unwrap();
    fx.sysfs.proc_roots.fstrim_bin = Some(slow_trim);

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert!(
        !eng.current_snapshot().1.maint_running,
        "maint_running must start false"
    );

    // 1. Background TRIM sets `maint_running = true` immediately and clears it atomically INSIDE
    //    the locked completion update (`R15-10`, `R16-09`) so no concurrent snapshot EVER pairs
    //    the start note with `maint_running == false`!
    let init_trim = eng.handle_request(Request::Optimize {
        action: OptimizeAction::Trim,
    });
    assert!(init_trim.ok);
    assert!(
        init_trim.maint_running,
        "R15-10: snapshot must export maint_running=true while background TRIM is active"
    );
    let (ver_trim_start, _) = eng.current_snapshot();
    let stop_poll = Arc::new(AtomicBool::new(false));
    let inconsistent_trim = Arc::new(AtomicBool::new(false));
    let eng_poll = Arc::clone(&eng);
    let stop_f = Arc::clone(&stop_poll);
    let inc_f = Arc::clone(&inconsistent_trim);
    let poller = thread::spawn(move || {
        while !stop_f.load(Ordering::SeqCst) {
            let s = eng_poll.tick(false);
            let note = s.last_action_note.as_deref().unwrap_or("");
            if note.contains("running in background") && !s.maint_running {
                inc_f.store(true, Ordering::SeqCst);
            }
            if note.contains("NVMe TRIM complete") && s.maint_running {
                inc_f.store(true, Ordering::SeqCst);
            }
            let (_, pub_s) = eng_poll.current_snapshot();
            let pnote = pub_s.last_action_note.as_deref().unwrap_or("");
            if pnote.contains("running in background") && !pub_s.maint_running {
                inc_f.store(true, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(1));
        }
    });

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut final_trim = None;
    while Instant::now() < deadline {
        let (v, s) = eng.current_snapshot();
        if v > ver_trim_start && !s.maint_running {
            final_trim = Some((v, s));
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    stop_poll.store(true, Ordering::SeqCst);
    poller.join().unwrap();

    assert!(
        !inconsistent_trim.load(Ordering::SeqCst),
        "R16-09: NO snapshot may pair TRIM start note with maint_running=false or completion note with maint_running=true"
    );
    let (ver_trim_end, end_trim) = final_trim
        .expect("R16-09: completion broadcast snapshot must publish with maint_running=false");
    assert!(ver_trim_end > ver_trim_start);
    assert!(!end_trim.maint_running);
    assert!(
        end_trim
            .last_action_note
            .as_deref()
            .is_some_and(|n| n.contains("NVMe TRIM complete")),
        "R16-09: published completion snapshot must already carry completion note: {:?}",
        end_trim.last_action_note
    );

    // 2. Quick Boost sets `maint_running = true` and clears it atomically INSIDE the locked
    //    completion update (`R15-10`, `R16-09`).
    let mut fx2 = TempFixture::new("r15_10_snapshot_boost_running");
    let slow_trim2 = fx2.root.join("fake-fstrim2.sh");
    fs::write(
        &slow_trim2,
        "#!/bin/sh\nsleep 0.12\necho '/: 2 MiB trimmed'\n",
    )
    .unwrap();
    fs::set_permissions(&slow_trim2, fs::Permissions::from_mode(0o755)).unwrap();
    fx2.sysfs.proc_roots.fstrim_bin = Some(slow_trim2);

    let eng2 = ControlEngine::new(fx2.sysfs.clone(), &fx2.config_path, false);
    let init_boost = eng2.handle_request(Request::Optimize {
        action: OptimizeAction::Boost,
    });
    assert!(init_boost.ok);
    assert!(
        init_boost.maint_running,
        "R15-10: snapshot must export maint_running=true while Quick Boost is active"
    );
    let (ver_boost_start, _) = eng2.current_snapshot();
    let stop_poll2 = Arc::new(AtomicBool::new(false));
    let inconsistent_boost = Arc::new(AtomicBool::new(false));
    let eng2_poll = Arc::clone(&eng2);
    let stop2_f = Arc::clone(&stop_poll2);
    let inc2_f = Arc::clone(&inconsistent_boost);
    let poller2 = thread::spawn(move || {
        while !stop2_f.load(Ordering::SeqCst) {
            let s = eng2_poll.tick(false);
            let note = s.last_action_note.as_deref().unwrap_or("");
            if note.contains("dropping caches & trimming SSD in background") && !s.maint_running {
                inc2_f.store(true, Ordering::SeqCst);
            }
            if note.contains("TRIM: /: 2 MiB trimmed") && s.maint_running {
                inc2_f.store(true, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(1));
        }
    });

    let deadline2 = Instant::now() + Duration::from_secs(3);
    let mut final_boost = None;
    while Instant::now() < deadline2 {
        let (v, s) = eng2.current_snapshot();
        if v > ver_boost_start && !s.maint_running {
            final_boost = Some((v, s));
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    stop_poll2.store(true, Ordering::SeqCst);
    poller2.join().unwrap();

    assert!(
        !inconsistent_boost.load(Ordering::SeqCst),
        "R16-09: NO snapshot may pair Quick Boost start note with maint_running=false or completion note with maint_running=true"
    );
    let (ver_boost_end, end_boost) = final_boost.expect(
        "R16-09: Quick Boost completion broadcast snapshot must publish with maint_running=false",
    );
    assert!(ver_boost_end > ver_boost_start);
    assert!(!end_boost.maint_running);
    assert!(
        end_boost
            .last_action_note
            .as_deref()
            .is_some_and(|n| n.contains("TRIM:")),
        "R16-09: published Quick Boost completion snapshot must carry completion note: {:?}",
        end_boost.last_action_note
    );
}

// ---------------------------------------------------------------------------
// Round 17 Hardening Regressions (`R16-01`, `R16-02`, `R16-03`, `R16-06`)
// ---------------------------------------------------------------------------

#[test]
fn r16_01_missing_rapl_enable_baseline_preserves_disabled_domain_across_disarm_and_exec_stop_post()
{
    // Part A: Ordinary Thermal Guard disarm when `rapl_mmio_enabled` was missing (`None`) at boot
    // capture and MMIO later exposes `enabled=0` -> stock recovery MUST NEVER flip `enabled` 0 -> 1!
    {
        let fx = TempFixture::new("r16_01_missing_enable_disarm");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");
        fx.write_rel(
            "powercap/intel-rapl:0/constraint_0_power_limit_uw",
            "195000000\n",
        );
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
            "165000000\n",
        );
        // Remove MMIO `enabled` file BEFORE boot capture so `rapl_mmio_enabled` is persisted as `None`
        // while `cpu_mmio_pl1_w` (`165W`) and `cpu_mmio_pl2_w` (`165W`) ARE captured!
        let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
        let _ = fs::remove_file(&mmio_en);

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let check_hw = Hardware::new(fx.sysfs.clone(), false);
        let (init_hw, _) = check_hw.load_existing_boot_defaults().unwrap();
        assert_eq!(init_hw.cpu_mmio_pl1_w, Some(165));
        assert_eq!(init_hw.rapl_mmio_enabled, None);

        // Heat CPU to 85°C and arm 65°C Thermal Guard -> `cpu_guard_tier == 4` (`was_active == true`)
        // clamps MSR (which has verified baseline), while MMIO `enabled` later exposes `enabled=0`
        // BEFORE disarm!
        fx.write_rel("hwmon/hwmon10/temp1_input", "85000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "85000\n");
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(eng.cpu_guard_tier_for_test(), 4);
        // Simulate MMIO exposing `enabled=0` with an altered watt constraint (`55W`) right before
        // disarm -> ordinary guard release MUST restore `165W` WITHOUT flipping `enabled` 0 -> 1!
        fx.write_rel("powercap/intel-rapl-mmio:0/enabled", "0\n");
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
            "55000000\n",
        );

        let disarmed = eng.handle_request(Request::SetTempCap { max_temp_c: None });
        assert!(disarmed.ok, "disarm should succeed: {:?}", disarmed.error);
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/enabled"),
            "0",
            "R16-01: ordinary disarm MUST NEVER enable a RAPL domain whose original enabled flag is None"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000",
            "R16-01: stock watt constraint should still be restored cleanly without enabling domain"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "195000000",
            "MSR PL1 should also restore cleanly to 195W"
        );
    }

    // Part B: Standalone `ExecStopPost` (`restore_boot_defaults_from_disk`) with `rapl_mmio_enabled == None`
    // and live `enabled=0` -> MUST keep `enabled=0` (both when watts match stock AND when watts differ)!
    {
        let fx = TempFixture::new("r16_01_missing_enable_exec_stop_post");
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
            "165000000\n",
        );
        let mmio_en = fx.root.join("powercap/intel-rapl-mmio:0/enabled");
        let _ = fs::remove_file(&mmio_en);

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        drop(eng);

        // Domain later exposes `enabled=0` (both matching stock watts and altered watts):
        fx.write_rel("powercap/intel-rapl-mmio:0/enabled", "0\n");
        fx.write_rel(
            "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
            "55000000\n",
        );
        assert!(Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false).unwrap());
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/enabled"),
            "0",
            "R16-01: standalone ExecStopPost MUST NEVER flip enabled 0 -> 1 when original enabled is None"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000"
        );
    }
}

#[test]
fn r16_02_unresolved_lower_only_dispatch_blocks_manual_125w_until_reconciled_then_persists_exact_set()
 {
    struct TwoPhaseGatedGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        gate1: Arc<(Mutex<(bool, bool)>, Condvar)>,
        gate2: Arc<(Mutex<(bool, bool)>, Condvar)>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for TwoPhaseGatedGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            if watts <= 80 {
                let (lock, cv) = &*self.gate1;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                // Delayed lower-only write leaves external 85W untouched!
                return PowerSetOutcome::Ok;
            }
            if watts == 125 {
                let (lock, cv) = &*self.gate2;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
                // Delayed manual 125W write ACTUALLY modifies hardware 85W -> 125W!
                self.mgmt_w.store(125, Ordering::SeqCst);
                return PowerSetOutcome::Ok;
            }
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r16_02_serialize_unresolved_gpu_dispatch");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(85));
    let temp_tenths = Arc::new(AtomicU32::new(780));
    let gate1 = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let gate2 = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let g1_f = Arc::clone(&gate1);
    let g2_f = Arc::clone(&gate2);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(TwoPhaseGatedGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            gate1: Arc::clone(&g1_f),
            gate2: Arc::clone(&g2_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        read_timeout: Duration::from_millis(30),
        write_timeout: Duration::from_millis(30),
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(0),
        write_fail_backoff: Duration::from_millis(20),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm 65°C guard at 78°C -> dispatches LowerOnly `85W -> 80W` and stalls mid-write!
    let eng_bg = Arc::clone(&eng);
    let arm_thread = thread::spawn(move || {
        eng_bg.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
    });
    {
        let (lock, cv) = &*gate1;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }
    let _ = arm_thread.join().unwrap();

    // Disarm guard while first dispatch is STILL unresolved on disk!
    temp_tenths.store(480, Ordering::SeqCst);
    let _ = eng.handle_request(Request::SetTempCap { max_temp_c: None });

    // 2. While the earlier LowerOnly `85 -> 80` dispatch is STILL unresolved/stalled, manual
    //    `SetPowerField("gpu_limit_w", 125)` MUST be rejected immediately with 0 NVML writes!
    let deferred = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(125),
    });
    assert!(
        !deferred.ok,
        "R16-02: manual 125W MUST be deferred while earlier LowerOnly dispatch is unresolved"
    );
    assert!(
        deferred
            .error
            .as_deref()
            .is_some_and(|e| e.contains("deferred until prior pending GPU operation reconciles")),
        "unexpected deferral error: {:?}",
        deferred.error
    );
    assert_eq!(
        *history.lock().unwrap(),
        vec![80],
        "R16-02: MUST NOT issue a second NVML write (125W) on top of unresolved 80W dispatch"
    );

    // 3. Unblock the first worker (leaving 85W untouched) and let short backoff elapse; now manual
    //    `125W` reconciles the first dispatch cleanly FIRST, then persists its OWN fresh `ExactSet`
    //    `85W -> 125W` PendingGpuDispatch BEFORE queueing NVML `125W`!
    {
        let (lock, cv) = &*gate1;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    thread::sleep(Duration::from_millis(35));

    let eng_bg2 = Arc::clone(&eng);
    let manual_thread = thread::spawn(move || {
        eng_bg2.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(125),
        })
    });
    {
        let (lock, cv) = &*gate2;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }

    // Inspect persisted `BootDefaultsBundle` on disk WHILE 125W is blocked: MUST be fresh `ExactSet`!
    let check_hw = Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
    let persisted = check_hw.load_pending_gpu_dispatch().expect(
        "R16-02: second manual write MUST persist its own fresh ExactSet PendingGpuDispatch",
    );
    assert_eq!(persisted.op_kind, PendingGpuOpKind::ExactSet);
    assert_eq!(persisted.pre_dispatch_w, 85);
    assert_eq!(persisted.target_w, 125);
    assert!(!persisted.prev_obligation);

    // Simulate crash/shutdown while 125W is in flight, unblock (lands at 125W), then ExecStopPost
    // MUST classify `ExactSet` (`125 != 85`) as modified and restore stock `150W`!
    let _ = manual_thread.join().unwrap();
    eng.restore_on_shutdown();
    {
        let (lock, cv) = &*gate2;
        let mut g = lock.lock().unwrap();
        g.1 = true;
        cv.notify_all();
    }
    drop(eng);

    assert!(
        Hardware::restore_boot_defaults_from_disk_with_gpu(sysfs, false, factory, worker_cfg)
            .unwrap()
    );
    assert_eq!(
        mgmt_w.load(Ordering::SeqCst),
        150,
        "R16-02: ExecStopPost MUST reconcile ExactSet (125 != 85) and restore stock 150W"
    );
    assert_eq!(*history.lock().unwrap(), vec![80, 125, 150]);
}

#[test]
fn r16_03_tier0_manual_80w_drift_to_79w_retains_watchdog_and_releases_at_121s() {
    struct ManualDriftGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        hide_constraints: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for ManualDriftGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            let hide = self.hide_constraints.load(Ordering::SeqCst);
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: if hide { None } else { Some(75) },
                max_w: if hide { None } else { Some(175) },
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r16_03_tier0_manual_80w_drift_79w");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(450));
    let hide_constraints = Arc::new(AtomicBool::new(false));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let hide_f = Arc::clone(&hide_constraints);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(ManualDriftGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            hide_constraints: Arc::clone(&hide_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(sysfs, &fx.config_path, false, factory, worker_cfg);

    // 1. While cool (45°C), user manually sets `gpu_limit_w = 80` (`managed_gpu = true`,
    //    `gpu_guard_tier == 0`) and arms `65°C` guard (stays tier 0 while cool).
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(80),
        })
        .ok
    );
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(eng.gpu_guard_state_for_test().0, 0);
    assert_eq!(eng.pending_gpu_clamp_for_test().3, None);

    // 2. Hardware silently drifts from 80W -> 79W AND GPU heats up to 78°C (`prev_gpu_tier == 0`,
    //    `next_gpu == 2`, `!can_lower && !already_held_by_guard`)!
    //    `gpu_tier2_since` MUST be armed at `t0` and NOT wiped in the same tick!
    mgmt_w.store(79, Ordering::SeqCst);
    temp_tenths.store(780, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let hot1 = eng.tick(false);
    assert_eq!(hot1.power.max_temp_c, Some(65));
    assert!(hot1.faults.contains_key("gpu_clamp"));
    let t0 = eng.pending_gpu_clamp_for_test().3;
    assert!(
        t0.is_some(),
        "R16-03: tier-0 manual ownership drifting to 79W MUST retain gpu_tier2_since on tick 0"
    );

    // 3. On a later tick (`t0 + 60s`), make `probe_gpu_writable()` fail (constraints unavailable) ->
    //    MUST STILL preserve original `gpu_tier2_since == t0`!
    hide_constraints.store(true, Ordering::SeqCst);
    eng.advance_test_clock(Duration::from_secs(60));
    thread::sleep(Duration::from_millis(12));
    let hot2 = eng.tick(false);
    assert_eq!(hot2.power.max_temp_c, Some(65));
    assert_eq!(
        eng.pending_gpu_clamp_for_test().3,
        t0,
        "R16-03: failed writability probe while tier-0 below-floor persists MUST preserve gpu_tier2_since"
    );

    // 4. Advance to `t0 + 121s` -> centralized watchdog MUST auto-release the guard!
    eng.advance_test_clock(Duration::from_secs(61));
    thread::sleep(Duration::from_millis(12));
    let released = eng.tick(false);
    assert_eq!(
        released.power.max_temp_c, None,
        "R16-03: retained tier-0 below-floor watchdog MUST auto-release guard at 121s"
    );
}

#[test]
fn r16_06_hot_manual_90w_suppressed_when_authoritative_pre_dispatch_drops_to_85w() {
    struct TwoSampleDropGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        drop_on_second_read: Arc<AtomicBool>,
        read_counter: Arc<AtomicUsize>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for TwoSampleDropGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = if self.drop_on_second_read.load(Ordering::SeqCst) {
                let n = self.read_counter.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    // Authoritative pre-dispatch sample inside setter drops from 150W -> 85W!
                    self.mgmt_w.store(85, Ordering::SeqCst);
                    85
                } else {
                    150
                }
            } else {
                self.mgmt_w.load(Ordering::SeqCst)
            };
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r16_06_hot_manual_90w_lower_only");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(150));
    let temp_tenths = Arc::new(AtomicU32::new(450));
    let drop_on_second_read = Arc::new(AtomicBool::new(false));
    let read_counter = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let drop_f = Arc::clone(&drop_on_second_read);
    let cnt_f = Arc::clone(&read_counter);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(TwoSampleDropGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            drop_on_second_read: Arc::clone(&drop_f),
            read_counter: Arc::clone(&cnt_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_millis(0),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm `65°C` guard while cool (45°C, 0 GPU writes yet).
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert!(history.lock().unwrap().is_empty());

    // 2. GPU crosses tier-1 threshold (`62°C >= 65 - 4`, guard_target == 95W) -> enable two-sample
    //    drop:
    //    - `refresh_live_gpu_thermal_demand` & `validate_gpu_override_target` see `150W` -> allows
    //      manual `90W < 95W` to proceed into `dispatch_manual_gpu_write(..., lower_only = true)`.
    //    - Authoritative pre-dispatch fresh read inside setter drops to `85W`!
    //    - Setter MUST suppress the upward `85W -> 90W` write (0 NVML writes, 0 cooldown burned)!
    temp_tenths.store(620, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    // First latch active thermal demand (`62°C` tier 1, keeping `150W` via read-only demand check
    // or directly arming two-sample drop right after thermal demand is active!).
    // Wait: setting `drop_on_second_read` so read #0 (`refresh_live_gpu_thermal_demand` -> 150W)
    // and read #1 (`validate_gpu_override_target` -> 150W) pass, while read #2 (inside setter) sees 85W!
    // Let's keep `gpu_thermal_demand_active = false` until `SetPowerField` runs `refresh_live_gpu_thermal_demand`:
    // `refresh_live_gpu_thermal_demand` is read #0, `validate_gpu_override_target` is read #1,
    // setter pre-dispatch is read #2! Let's adjust read_counter threshold cleanly using `n >= 2` below
    // — or simply pre-set `read_counter` / tick? Wait: above `n >= 1` drops on read #1! Let's use
    // `n >= 2` by initializing `read_counter` to 0 and ticking? No, even cleaner: pre-populate
    // `gpu_thermal_demand_active = true` via `SetPowerField(None)` (clear)!
    assert!(
        eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::Value::Null,
        })
        .ok
    );
    // Notice clearing `gpu_limit_w` called `refresh_live_gpu_thermal_demand(st)` at 62°C ->
    // `gpu_thermal_demand_active == true` with 0 NVML writes (guard hasn't clamped 150W -> 95W yet
    // wait: `cmd_set_power_field` calls `apply_thermal_guard` at the end which clamps 150W -> 95W).
    // Reset `mgmt_w` to 150W and clear history, then activate two-sample drop:
    // Now `gpu_thermal_demand_active == true`, so `SetPowerField(90)` skips `refresh_live_gpu_thermal_demand`:
    //   read #0 = `validate_gpu_override_target(90)` -> sees `150W` (`90 < 150` AND `90 < 95`!)
    //   read #1 = authoritative pre-dispatch inside setter -> sees `85W` (`85 <= 90` -> SUPPRESSED!)
    mgmt_w.store(150, Ordering::SeqCst);
    history.lock().unwrap().clear();
    read_counter.store(0, Ordering::SeqCst);
    drop_on_second_read.store(true, Ordering::SeqCst);

    let resp = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(90),
    });
    assert!(
        resp.ok,
        "suppressed lower-only manual save should succeed cleanly: {:?}",
        resp.error
    );
    assert!(
        read_counter.load(Ordering::SeqCst) >= 2,
        "R16-06: test must exercise BOTH outer validation (150W) AND inner authoritative pre-dispatch sample (85W), got {} reads",
        read_counter.load(Ordering::SeqCst)
    );
    assert_eq!(
        *history.lock().unwrap(),
        Vec::<u32>::new(),
        "R16-06: manual 90W under active thermal demand MUST NOT write upward when authoritative pre-dispatch sample drops to 85W"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
    assert_eq!(
        resp.power.gpu_limit_w,
        Some(85),
        "R16-06: live GPU power limit telemetry must remain 85W (never raised to 90W)"
    );
    let saved_cfg = ConfigStore::load(&fx.config_path);
    assert_eq!(
        saved_cfg.data.power.gpu_limit_w,
        Some(90),
        "R16-06: desired override should still be saved in config for cool-down without hot write"
    );
}

// ---------------------------------------------------------------------------
// Round 18 Hardening Regressions (`R17-01`, `R17-02`)
// ---------------------------------------------------------------------------

#[test]
fn r17_01_cool_to_hot_gpu_transition_at_authoritative_read_suppresses_upward_125w_write() {
    struct CoolToHotTransitionGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        transition_active: Arc<AtomicBool>,
        read_counter: Arc<AtomicUsize>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for CoolToHotTransitionGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = if self.transition_active.load(Ordering::SeqCst) {
                let n = self.read_counter.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Initial fresh read in `refresh_live_gpu_thermal_demand`: cool 60°C (< 65 - 4 = 61°C)
                    60.0
                } else {
                    // Authoritative pre-dispatch fresh read inside setter: hot 62°C (>= 61°C)!
                    self.temp_tenths.store(620, Ordering::SeqCst);
                    62.0
                }
            } else {
                self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0
            };
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    let fx = TempFixture::new("r17_01_cool_to_hot_transition");
    fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
    fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

    let mgmt_w = Arc::new(AtomicU32::new(85));
    let temp_tenths = Arc::new(AtomicU32::new(450));
    let transition_active = Arc::new(AtomicBool::new(false));
    let read_counter = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(Mutex::new(Vec::<u32>::new()));

    let mgmt_f = Arc::clone(&mgmt_w);
    let temp_f = Arc::clone(&temp_tenths);
    let trans_f = Arc::clone(&transition_active);
    let cnt_f = Arc::clone(&read_counter);
    let hist_f = Arc::clone(&history);
    let factory: GpuBackendFactory = Arc::new(move || {
        Some(Box::new(CoolToHotTransitionGpu {
            mgmt_w: Arc::clone(&mgmt_f),
            temp_tenths: Arc::clone(&temp_f),
            transition_active: Arc::clone(&trans_f),
            read_counter: Arc::clone(&cnt_f),
            history: Arc::clone(&hist_f),
        }))
    });

    let mut sysfs = fx.sysfs.clone();
    sysfs.enable_nvml = true;
    // Keep realistic 5-second `write_cooldown` to prove cooldown is NOT burned by suppressed 125W!
    let worker_cfg = NvmlWorkerConfig {
        cache_ttl: Duration::from_millis(5),
        write_cooldown: Duration::from_secs(5),
        ..NvmlWorkerConfig::default()
    };
    let eng = ControlEngine::new_with_gpu(
        sysfs.clone(),
        &fx.config_path,
        false,
        Arc::clone(&factory),
        worker_cfg,
    );

    // 1. Arm 65°C Thermal Guard while cool (45°C, external 85W -> 0 GPU writes).
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert!(history.lock().unwrap().is_empty());

    // 2. Enable two-sample cool (60°C/85W) -> hot (62°C/85W) transition and request manual 125W:
    //    - Read #0 (`refresh_live_gpu_thermal_demand`) sees 60°C/85W (cool -> `lower_only = false`).
    //    - Read #1 (authoritative pre-dispatch inside setter) sees 62°C/85W (`>= 65 - 4`) ->
    //      dynamically upgrades to `lower_only = true` and suppresses 125W with 0 NVML writes!
    read_counter.store(0, Ordering::SeqCst);
    transition_active.store(true, Ordering::SeqCst);
    let resp = eng.handle_request(Request::SetPowerField {
        field: "gpu_limit_w".into(),
        value: serde_json::json!(125),
    });
    transition_active.store(false, Ordering::SeqCst);

    assert!(
        resp.ok,
        "suppressed upward write should save cleanly: {:?}",
        resp.error
    );
    assert!(
        read_counter.load(Ordering::SeqCst) >= 2,
        "R17-01: must exercise BOTH cool initial check (60°C) AND hot authoritative pre-dispatch read (62°C), got {} reads",
        read_counter.load(Ordering::SeqCst)
    );
    assert!(
        history.lock().unwrap().is_empty(),
        "R17-01: cool-to-hot transition at authoritative read MUST suppress upward 125W write: {:?}",
        *history.lock().unwrap()
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
    assert!(
        eng.gpu_guard_state_for_test().1,
        "R17-01: hot authoritative read must latch gpu_thermal_demand_active"
    );
    let check_hw = Hardware::new_with_gpu(sysfs, false, factory, worker_cfg);
    assert!(
        !check_hw.load_gpu_restore_obligation(),
        "R17-01: suppressed write must NOT latch gpu_restore_obligation"
    );

    // 3. Immediately spike GPU to 70°C inside the 5-second `write_cooldown`: because the suppressed
    //    125W attempt did NOT burn cooldown, Thermal Guard clamps 85W -> 80W on the very next tick!
    temp_tenths.store(700, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(12));
    let _ = eng.tick(false);
    assert_eq!(
        *history.lock().unwrap(),
        vec![80],
        "R17-01: unburned cooldown must allow immediate 85W -> 80W thermal clamp at 70°C"
    );
    assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
}

#[test]
fn r17_02_hot_manual_90w_below_floor_79w_readback_retains_valid_config_arms_watchdog_and_reports_fault()
 {
    struct Drop90To79Gpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        drop_90_to_79: Arc<AtomicBool>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for Drop90To79Gpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0;
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            let applied = if self.drop_90_to_79.load(Ordering::SeqCst) && watts == 90 {
                79
            } else {
                watts
            };
            self.mgmt_w.store(applied, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    // Part A: Prior valid `gpu_limit_w = 110` in config -> hot manual `90W` receives defective `79W`
    // readback -> MUST return Err, keep `config.power.gpu_limit_w == Some(110)` (NEVER `Some(79)`!),
    // keep `gpu_restore_obligation == true`, arm watchdog + `faults["gpu_clamp"]`, and do 0 upward
    // hot writes!
    {
        let fx = TempFixture::new("r17_02_hot_manual_90w_retains_prior_110w");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let temp_tenths = Arc::new(AtomicU32::new(450));
        let drop_90_to_79 = Arc::new(AtomicBool::new(false));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let drop_f = Arc::clone(&drop_90_to_79);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(Drop90To79Gpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                drop_90_to_79: Arc::clone(&drop_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            write_cooldown: Duration::from_millis(0),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        // Establish prior valid `gpu_limit_w = 110` while cool, arm 65°C guard, then heat to 62°C
        // (tier 1: guard_target = 95W).
        assert!(
            eng.handle_request(Request::SetPowerField {
                field: "gpu_limit_w".into(),
                value: serde_json::json!(110),
            })
            .ok
        );
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        mgmt_w.store(150, Ordering::SeqCst);
        temp_tenths.store(620, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));
        history.lock().unwrap().clear();
        drop_90_to_79.store(true, Ordering::SeqCst);

        // Hot manual 90W (< 95W tier-1 target and < 150W live) drops hardware to defective 79W!
        let resp = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(90),
        });
        assert!(
            !resp.ok,
            "R17-02: hot manual 90W receiving 79W below-floor readback MUST return Err"
        );
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("below mandatory safety floor")),
            "R17-02: expected below-safety-floor error, got: {:?}",
            resp.error
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 79);
        assert_eq!(
            ConfigStore::load(&fx.config_path).data.power.gpu_limit_w,
            Some(110),
            "R17-02: MUST retain prior valid 110W config and NEVER persist 79W!"
        );
        assert!(
            resp.faults.contains_key("gpu_clamp"),
            "R17-02: faults[\"gpu_clamp\"] must be populated: {:?}",
            resp.faults
        );
        assert!(
            eng.gpu_guard_state_for_test().3,
            "R17-02: pending_gpu_restore must be true"
        );
        let t0 = eng.pending_gpu_clamp_for_test().3;
        assert!(
            t0.is_some(),
            "R17-02: gpu_tier2_since watchdog must be armed"
        );
        let check_hw = Hardware::new_with_gpu(sysfs, false, factory, worker_cfg);
        assert!(
            check_hw.load_gpu_restore_obligation(),
            "R17-02: disk gpu_restore_obligation must stay true"
        );

        // Subsequent hot tick MUST NOT issue any upward NVML write while GPU remains hot!
        thread::sleep(Duration::from_millis(12));
        let hot_tick = eng.tick(false);
        assert_eq!(
            *history.lock().unwrap(),
            vec![90],
            "R17-02: MUST NOT issue upward GPU write while hot after 79W below-floor readback"
        );
        assert!(hot_tick.faults.contains_key("gpu_clamp"));
        assert_eq!(eng.pending_gpu_clamp_for_test().3, t0);

        // Watchdog expires at t0 + 121s -> auto-releases guard cleanly!
        eng.advance_test_clock(Duration::from_secs(121));
        thread::sleep(Duration::from_millis(12));
        let released = eng.tick(false);
        assert_eq!(
            released.power.max_temp_c, None,
            "R17-02: armed below-floor watchdog must auto-release guard at 121s"
        );
    }

    // Part B: No prior `gpu_limit_w` (`None`) -> hot manual `90W` landing at `79W` retains `None`
    // in config (NEVER persists `Some(79)`!), returns `Err`, and retains restore obligation!
    {
        let fx = TempFixture::new("r17_02_hot_manual_90w_retains_none");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let temp_tenths = Arc::new(AtomicU32::new(450));
        let drop_90_to_79 = Arc::new(AtomicBool::new(true));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let drop_f = Arc::clone(&drop_90_to_79);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(Drop90To79Gpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                drop_90_to_79: Arc::clone(&drop_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            write_cooldown: Duration::from_millis(0),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        temp_tenths.store(620, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(12));

        let resp = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::json!(90),
        });
        assert!(!resp.ok);
        assert_eq!(
            ConfigStore::load(&fx.config_path).data.power.gpu_limit_w,
            None,
            "R17-02: MUST retain None in config when no prior override existed (NEVER persist 79W!)"
        );
        assert!(resp.faults.contains_key("gpu_clamp"));
        assert!(eng.pending_gpu_clamp_for_test().3.is_some());
        let check_hw = Hardware::new_with_gpu(sysfs, false, factory, worker_cfg);
        assert!(check_hw.load_gpu_restore_obligation());
    }
}

// ---------------------------------------------------------------------------
// Round 19 Hardening Regression (`R18-01`)
// ---------------------------------------------------------------------------

#[test]
fn r18_01_stock_restore_cool_to_hot_spike_at_authoritative_read_suppresses_upward_write() {
    struct StockRestoreSpikeGpu {
        mgmt_w: Arc<AtomicU32>,
        temp_tenths: Arc<AtomicU32>,
        scripted_temps: Arc<Mutex<Vec<f32>>>,
        read_counter: Arc<AtomicUsize>,
        history: Arc<Mutex<Vec<u32>>>,
    }

    impl GpuBackend for StockRestoreSpikeGpu {
        fn snapshot(&self) -> NvmlSnapshot {
            let cur = self.mgmt_w.load(Ordering::SeqCst);
            let temp = {
                let mut q = self.scripted_temps.lock().unwrap();
                if !q.is_empty() {
                    self.read_counter.fetch_add(1, Ordering::SeqCst);
                    let t = q.remove(0);
                    self.temp_tenths
                        .store((t * 10.0).round() as u32, Ordering::SeqCst);
                    t
                } else {
                    self.temp_tenths.load(Ordering::SeqCst) as f32 / 10.0
                }
            };
            NvmlSnapshot {
                name: Some("Mock RTX 3080 Ti".into()),
                temp_c: Some(temp),
                watts_live: Some(cur as f32),
                management_limit_w: Some(cur),
                enforced_limit_w: Some(cur),
                default_w: Some(150),
                min_w: Some(75),
                max_w: Some(175),
                ..Default::default()
            }
        }

        fn set_power_limit_w(&self, watts: u32) -> PowerSetOutcome {
            self.history.lock().unwrap().push(watts);
            self.mgmt_w.store(watts, Ordering::SeqCst);
            PowerSetOutcome::Ok
        }
    }

    // Part A: Armed 65°C guard cool-down after tier-2 clamp -> initial probe 60°C, final
    // authoritative pre-dispatch stock-restore snapshot 70°C -> MUST suppress 150W upward write
    // with 0 NVML calls, preserve ownership + disk obligation + watchdog `t0`, while watchdog
    // auto-release at t0 + 121s still restores 150W cleanly even at 70°C!
    {
        let fx = TempFixture::new("r18_01_cooldown_stock_restore_spike");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let temp_tenths = Arc::new(AtomicU32::new(780));
        let scripted_temps = Arc::new(Mutex::new(Vec::<f32>::new()));
        let read_counter = Arc::new(AtomicUsize::new(0));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let script_f = Arc::clone(&scripted_temps);
        let cnt_f = Arc::clone(&read_counter);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(StockRestoreSpikeGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                scripted_temps: Arc::clone(&script_f),
                read_counter: Arc::clone(&cnt_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            write_cooldown: Duration::from_secs(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        // 1. Arm 65°C guard at 78°C -> tier-2 clamp `150W -> 80W`, arms watchdog `t0`.
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        let t0 = eng.pending_gpu_clamp_for_test().3;
        assert!(t0.is_some());
        history.lock().unwrap().clear();

        // 2. Script cool-down tick:
        //    - Read #0 (`apply_thermal_guard` `read_gpu`): 55.0°C -> `next_gpu == 0` -> release!
        //    - Read #1 (`try_restore_gpu_after_override` `refresh_live_gpu_thermal_demand`): 60.0°C (cool!)
        //    - Read #2 (`restore_gpu_power_limit_w_guarded` authoritative pre-dispatch): 70.0°C (HOT!)
        thread::sleep(Duration::from_millis(12));
        read_counter.store(0, Ordering::SeqCst);
        *scripted_temps.lock().unwrap() = vec![55.0, 60.0, 70.0];
        let _ = eng.tick(false);

        assert!(
            read_counter.load(Ordering::SeqCst) >= 3,
            "R18-01: must exercise cool tick (55°C), initial restore probe (60°C), and authoritative hot read (70°C), got {}",
            read_counter.load(Ordering::SeqCst)
        );
        assert!(
            history.lock().unwrap().is_empty(),
            "R18-01: cool-to-hot spike at authoritative stock restore read MUST suppress upward 150W write: {:?}",
            *history.lock().unwrap()
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 80);
        let (tier, demand, managed, pending_restore) = eng.gpu_guard_state_for_test();
        assert_eq!(tier, 2, "R18-01: confirmed tier-2 clamp must be preserved");
        assert!(demand, "R18-01: gpu_thermal_demand_active must be latched");
        assert!(managed, "R18-01: managed_gpu ownership must be preserved");
        assert!(
            pending_restore,
            "R18-01: pending_gpu_restore must be preserved"
        );
        assert_eq!(
            eng.pending_gpu_clamp_for_test().3,
            t0,
            "R18-01: original gpu_tier2_since watchdog timestamp must be preserved"
        );
        let check_hw =
            Hardware::new_with_gpu(sysfs.clone(), false, Arc::clone(&factory), worker_cfg);
        assert!(
            check_hw.load_gpu_restore_obligation(),
            "R18-01: disk gpu_restore_obligation must stay true"
        );

        // 3. Watchdog expires at t0 + 121s while GPU is STILL 70°C -> watchdog auto-release
        //    disarms guard (`active_guard_cap_c == None`) and DOES restore stock 150W cleanly!
        eng.advance_test_clock(Duration::from_secs(121));
        thread::sleep(Duration::from_millis(12));
        let released = eng.tick(false);
        assert_eq!(released.power.max_temp_c, None);
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            150,
            "R18-01: watchdog auto-release MUST still restore 150W unconditionally even at 70°C"
        );
        assert_eq!(*history.lock().unwrap(), vec![150]);
    }

    // Part B: Armed 65°C guard with owned 85W limit -> clearing `gpu_limit_w` triggers stock
    // restore where initial probes read 60°C and final authoritative read spikes to 70°C ->
    // suppressed with 0 upward writes, ownership & disk obligation preserved, and shutdown still
    // restores 150W unconditionally at 70°C!
    {
        let fx = TempFixture::new("r18_01_owned_85w_stock_restore_spike");
        fx.write_rel("hwmon/hwmon10/temp1_input", "40000\n");
        fx.write_rel("hwmon/hwmon4/temp1_input", "40000\n");

        let mgmt_w = Arc::new(AtomicU32::new(150));
        let temp_tenths = Arc::new(AtomicU32::new(450));
        let scripted_temps = Arc::new(Mutex::new(Vec::<f32>::new()));
        let read_counter = Arc::new(AtomicUsize::new(0));
        let history = Arc::new(Mutex::new(Vec::<u32>::new()));

        let mgmt_f = Arc::clone(&mgmt_w);
        let temp_f = Arc::clone(&temp_tenths);
        let script_f = Arc::clone(&scripted_temps);
        let cnt_f = Arc::clone(&read_counter);
        let hist_f = Arc::clone(&history);
        let factory: GpuBackendFactory = Arc::new(move || {
            Some(Box::new(StockRestoreSpikeGpu {
                mgmt_w: Arc::clone(&mgmt_f),
                temp_tenths: Arc::clone(&temp_f),
                scripted_temps: Arc::clone(&script_f),
                read_counter: Arc::clone(&cnt_f),
                history: Arc::clone(&hist_f),
            }))
        });

        let mut sysfs = fx.sysfs.clone();
        sysfs.enable_nvml = true;
        let worker_cfg = NvmlWorkerConfig {
            cache_ttl: Duration::from_millis(5),
            write_cooldown: Duration::from_secs(5),
            ..NvmlWorkerConfig::default()
        };
        let eng = ControlEngine::new_with_gpu(
            sysfs.clone(),
            &fx.config_path,
            false,
            Arc::clone(&factory),
            worker_cfg,
        );

        // Establish owned 85W limit while cool, arm 65°C guard.
        assert!(
            eng.handle_request(Request::SetPowerField {
                field: "gpu_limit_w".into(),
                value: serde_json::json!(85),
            })
            .ok
        );
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
        history.lock().unwrap().clear();

        // Clear `gpu_limit_w` while guard stays armed:
        // - Read #0 (`cmd_set_power_field` `refresh_live_gpu_thermal_demand`): 60.0°C (cool!)
        // - Read #1 (`try_restore_gpu_after_override` `refresh_live_gpu_thermal_demand`): 60.0°C (cool!)
        // - Read #2 (`restore_gpu_power_limit_w_guarded` authoritative pre-dispatch): 70.0°C (HOT!)
        read_counter.store(0, Ordering::SeqCst);
        *scripted_temps.lock().unwrap() = vec![60.0, 60.0, 70.0];
        let cleared = eng.handle_request(Request::SetPowerField {
            field: "gpu_limit_w".into(),
            value: serde_json::Value::Null,
        });
        assert!(cleared.ok);
        assert!(
            read_counter.load(Ordering::SeqCst) >= 3,
            "R18-01 Part B: must reach authoritative 70°C pre-dispatch read, got {}",
            read_counter.load(Ordering::SeqCst)
        );
        assert!(
            history.lock().unwrap().is_empty(),
            "R18-01 Part B: authoritative 70°C read MUST suppress upward 85W -> 150W stock restore: {:?}",
            *history.lock().unwrap()
        );
        assert_eq!(mgmt_w.load(Ordering::SeqCst), 85);
        let (_, demand, managed, pending_restore) = eng.gpu_guard_state_for_test();
        assert!(demand);
        assert!(managed);
        assert!(pending_restore);
        let check_hw = Hardware::new_with_gpu(sysfs, false, factory, worker_cfg);
        assert!(check_hw.load_gpu_restore_obligation());

        // Shutdown while GPU is STILL 70°C MUST restore stock 150W unconditionally!
        eng.restore_on_shutdown();
        assert_eq!(
            mgmt_w.load(Ordering::SeqCst),
            150,
            "R18-01 Part B: shutdown MUST still restore stock 150W unconditionally even at 70°C"
        );
        assert_eq!(*history.lock().unwrap(), vec![150]);
    }
}
