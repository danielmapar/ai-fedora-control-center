use crate::config::ConfigStore;
use crate::engine::ControlEngine;
use crate::hardware::SysfsRoots;
use crate::lights::{
    HidRoots, LightsController, build_chassis_packet, build_kbd_feature_packet, scale_rgb,
    speed_to_tempo,
};
use crate::protocol::{
    FanMode, LightCommand, LightMode, LightZone, OptimizeAction, Request, Snapshot,
    normalize_color, pct_to_raw, raw_to_pct,
};
use crate::rpm_controller::RpmController;
use crate::server::SocketServer;
use crate::sys_opt::{OPT_DIRTY_BG_BYTES, OPT_DIRTY_BYTES, ProcRoots};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFixture {
    root: PathBuf,
    sysfs: SysfsRoots,
    config_path: PathBuf,
    socket_path: PathBuf,
}

impl TempFixture {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "ai-control-hw-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let hwmon = root.join("hwmon");
        let aw = hwmon.join("hwmon4");
        let coretemp = hwmon.join("hwmon10");
        let smm = hwmon.join("hwmon5");
        let nvme = hwmon.join("hwmon2");
        fs::create_dir_all(&aw).unwrap();
        fs::create_dir_all(&coretemp).unwrap();
        fs::create_dir_all(&smm).unwrap();
        fs::create_dir_all(&nvme).unwrap();

        write(&aw.join("name"), "alienware_wmi");
        for (i, label, rpm, max_rpm, boost) in [
            (1, "CPU Fan", 2800, 4200, 0),
            (2, "GPU Fan", 2600, 4100, 0),
            (3, "CPU Fan", 3200, 3000, 0),
            (4, "GPU Fan", 2900, 3000, 0),
        ] {
            write(&aw.join(format!("fan{i}_label")), label);
            write(&aw.join(format!("fan{i}_input")), &rpm.to_string());
            write(&aw.join(format!("fan{i}_min")), "0");
            write(&aw.join(format!("fan{i}_max")), &max_rpm.to_string());
            write(&aw.join(format!("fan{i}_boost")), &boost.to_string());
        }
        write(&aw.join("temp1_label"), "CPU");
        write(&aw.join("temp1_input"), "62000");
        write(&aw.join("temp2_label"), "GPU");
        write(&aw.join("temp2_input"), "43000");

        write(&coretemp.join("name"), "coretemp");
        write(&coretemp.join("temp1_input"), "65000");
        write(&coretemp.join("temp1_crit"), "100000");

        write(&smm.join("name"), "dell_smm");
        write(&smm.join("temp3_label"), "SODIMM");
        write(&smm.join("temp3_input"), "37000");
        write(&smm.join("temp6_label"), "Ambient");
        write(&smm.join("temp6_input"), "41000");

        write(&nvme.join("name"), "nvme");
        write(&nvme.join("temp1_input"), "36000");

        let acpi = root.join("acpi");
        fs::create_dir_all(&acpi).unwrap();
        let platform_profile = acpi.join("platform_profile");
        let platform_profile_choices = acpi.join("platform_profile_choices");
        write(&platform_profile, "balanced-performance");
        write(
            &platform_profile_choices,
            "low-power quiet balanced balanced-performance performance custom",
        );

        let powercap = root.join("powercap");
        let rapl_msr = powercap.join("intel-rapl:0");
        let rapl_mmio = powercap.join("intel-rapl-mmio:0");
        fs::create_dir_all(&rapl_msr).unwrap();
        fs::create_dir_all(&rapl_mmio).unwrap();
        write(&rapl_msr.join("name"), "package-0");
        write(&rapl_msr.join("enabled"), "1");
        write(&rapl_msr.join("constraint_0_power_limit_uw"), "45000000");
        write(&rapl_msr.join("constraint_1_power_limit_uw"), "65000000");
        write(&rapl_msr.join("constraint_0_time_window_us"), "28000000");
        write(&rapl_msr.join("constraint_0_max_power_uw"), "45000000");
        write(&rapl_msr.join("energy_uj"), "1000000000");
        write(&rapl_msr.join("max_energy_range_uj"), "262143328850");

        write(&rapl_mmio.join("name"), "package-0");
        write(&rapl_mmio.join("enabled"), "1");
        write(&rapl_mmio.join("constraint_0_power_limit_uw"), "165000000");
        write(&rapl_mmio.join("constraint_1_power_limit_uw"), "165000000");

        let pci = root.join("pci");
        let pt = pci.join("0000:00:04.0");
        fs::create_dir_all(pt.join("power_limits")).unwrap();
        write(&pt.join("tcc_offset_degree_celsius"), "5");
        write(&pt.join("power_limits/power_limit_0_max_uw"), "195000000");
        write(&pt.join("power_limits/power_limit_1_max_uw"), "195000000");

        let cpu = root.join("cpu");
        for n in 0..4 {
            let cf = cpu.join(format!("cpu{n}/cpufreq"));
            fs::create_dir_all(&cf).unwrap();
            write(&cf.join("scaling_governor"), "powersave");
            write(
                &cf.join("scaling_available_governors"),
                "performance powersave",
            );
            write(&cf.join("energy_performance_preference"), "power");
            write(
                &cf.join("energy_performance_available_preferences"),
                "default performance balance_performance balance_power power",
            );
        }
        let pstate = cpu.join("intel_pstate");
        fs::create_dir_all(&pstate).unwrap();
        write(&pstate.join("no_turbo"), "0");
        write(&pstate.join("hwp_dynamic_boost"), "0");
        write(&pstate.join("max_perf_pct"), "100");
        write(&pstate.join("min_perf_pct"), "8");

        let ps = root.join("power_supply");
        let ac = ps.join("ACAD");
        fs::create_dir_all(&ac).unwrap();
        write(&ac.join("type"), "Mains");
        write(&ac.join("online"), "1");

        let dmi = root.join("dmi");
        fs::create_dir_all(&dmi).unwrap();
        write(&dmi.join("product_name"), "Alienware x17 R2");

        // Mock /proc and /sys/block for speed metrics, boot safety & optimizer
        let proc_root = root.join("proc");
        fs::create_dir_all(proc_root.join("pressure")).unwrap();
        fs::create_dir_all(proc_root.join("sys/vm")).unwrap();
        fs::create_dir_all(proc_root.join("sys/kernel/random")).unwrap();
        write(
            &proc_root.join("sys/kernel/random/boot_id"),
            "00000000-0000-4000-8000-000000000001\n",
        );
        write(
            &proc_root.join("cmdline"),
            "BOOT_IMAGE=/vmlinuz root=UUID=test quiet rhgb\n",
        );
        write(&proc_root.join("uptime"), "3600.00 7200.00\n");
        write(
            &proc_root.join("meminfo"),
            "MemTotal:       65487448 kB\nMemFree:         2814140 kB\nMemAvailable:   53723484 kB\nCached:         49473532 kB\nSwapTotal:       8388604 kB\nSwapFree:        8385788 kB\n",
        );
        write(&proc_root.join("loadavg"), "1.42 1.88 2.05 2/1200 9999\n");
        write(
            &proc_root.join("pressure/cpu"),
            "some avg10=1.25 avg60=0.80 avg300=0.50 total=100\n",
        );
        write(
            &proc_root.join("pressure/memory"),
            "some avg10=0.10 avg60=0.05 avg300=0.02 total=10\n",
        );
        write(
            &proc_root.join("pressure/io"),
            "some avg10=0.45 avg60=0.20 avg300=0.10 total=50\n",
        );
        write(&proc_root.join("sys/vm/swappiness"), "60");
        write(&proc_root.join("sys/vm/vfs_cache_pressure"), "100");
        write(&proc_root.join("sys/vm/dirty_background_bytes"), "0");
        write(&proc_root.join("sys/vm/dirty_bytes"), "0");
        write(&proc_root.join("sys/vm/dirty_background_ratio"), "10");
        write(&proc_root.join("sys/vm/dirty_ratio"), "40");
        write(&proc_root.join("sys/vm/watermark_boost_factor"), "15000");
        write(&proc_root.join("sys/vm/compaction_proactiveness"), "20");
        write(&proc_root.join("sys/vm/page-cluster"), "3");
        write(&proc_root.join("sys/vm/drop_caches"), "0");

        let thp_enabled = root.join("thp_enabled");
        write(&thp_enabled, "[always] madvise never");

        let sys_block = root.join("sys_block");
        fs::create_dir_all(sys_block.join("zram0")).unwrap();
        fs::create_dir_all(sys_block.join("nvme0n1/queue")).unwrap();
        fs::create_dir_all(sys_block.join("nvme1n1/queue")).unwrap();
        write(&sys_block.join("zram0/disksize"), "8589934592");
        write(
            &sys_block.join("zram0/mm_stat"),
            "2097152 524288 1048576 0 1048576 0 0 0 0",
        );
        write(
            &sys_block.join("nvme0n1/queue/scheduler"),
            "[mq-deadline] none",
        );
        write(
            &sys_block.join("nvme1n1/queue/scheduler"),
            "[none] mq-deadline",
        );

        let tuned_active = root.join("tuned_active");
        write(&tuned_active, "throughput-performance");

        // Mock /sys/class/hidraw for AlienFX Keyboard (APIv5) & AW-ELC Chassis (APIv4)
        let sys_hidraw = root.join("hidraw");
        let dev_root = root.join("dev");
        fs::create_dir_all(sys_hidraw.join("hidraw0/device")).unwrap();
        fs::create_dir_all(sys_hidraw.join("hidraw2/device")).unwrap();
        fs::create_dir_all(&dev_root).unwrap();
        write(
            &sys_hidraw.join("hidraw0/device/uevent"),
            "HID_ID=0003:00000D62:0000CABC\nHID_NAME=DELL Technologies Keyboard\n",
        );
        fs::write(
            sys_hidraw.join("hidraw0/device/report_descriptor"),
            [0x06u8, 0x00, 0xFF, 0x09, 0xCC, 0xA1, 0x01, 0x85, 0xCC, 0xC0],
        )
        .unwrap();
        write(
            &sys_hidraw.join("hidraw2/device/uevent"),
            "HID_ID=0003:0000187C:00000550\nHID_NAME=Alienware AW-ELC\n",
        );

        let sysfs = SysfsRoots {
            hwmon,
            platform_profile,
            platform_profile_choices,
            powercap,
            cpu_base: cpu,
            power_supply: ps,
            dmi_id: dmi,
            pci_devices: pci,
            awcc_socket: root.join("run/awcc.sock"),
            legacy_fan_socket: root.join("run/legacy_fan.sock"),
            gmode_param: root.join("mod/force_gmode"),
            gmode_modprobe_conf: root.join("etc/modprobe.d/alienware-wmi-gmode.conf"),
            boot_defaults_path: root.join("run/boot-defaults.json"),
            safe_mode_file: root.join("etc/ai-control-safe"),
            proc_roots: ProcRoots {
                proc_root,
                sys_block,
                thp_enabled,
                tuned_active,
                fstrim_bin: None,
            },
            hid_roots: HidRoots {
                sys_hidraw,
                dev_root,
            },
            enable_nvml: false,
        };

        let config_path = root.join("state/config.json");
        let socket_path = root.join("run/daemon.sock");
        Self {
            root,
            sysfs,
            config_path,
            socket_path,
        }
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel))
            .unwrap()
            .trim()
            .to_string()
    }

    fn write_rel(&self, rel: &str, val: &str) {
        write(&self.root.join(rel), val);
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write(path: &Path, val: &str) {
    fs::write(path, val).unwrap();
}

#[test]
fn pct_raw_and_color_helpers() {
    assert_eq!(pct_to_raw(0), 0);
    assert_eq!(pct_to_raw(100), 255);
    assert_eq!(raw_to_pct(0), 0);
    assert_eq!(raw_to_pct(255), 100);
    assert_eq!(normalize_color("cyan").unwrap(), "00d4ff");
    assert_eq!(normalize_color("#FF2A44").unwrap(), "ff2a44");
    assert!(normalize_color("not-a-color").is_err());
    assert_eq!(speed_to_tempo(100), 1);
    assert_eq!(speed_to_tempo(0), 64);
    assert_eq!(scale_rgb((200, 100, 50), 50), (100, 50, 25));
}

#[test]
fn alienfx_hid_discovery_and_wire_packets() {
    let fx = TempFixture::new("alienfx_hid");
    let ctrl = LightsController::new(fx.sysfs.hid_roots.clone(), true);
    let tele = ctrl.telemetry(&Default::default());
    assert!(tele.available);
    assert!(tele.keyboard_present);
    assert!(tele.chassis_present);
    assert!(tele.keyboard_device.unwrap().ends_with("hidraw0"));
    assert!(tele.chassis_device.unwrap().ends_with("hidraw2"));

    let kpkt = build_kbd_feature_packet(&[0x83, 0x38, 0x9C, 0xFF]);
    assert_eq!(kpkt.len(), 64);
    assert_eq!(kpkt[0], 0xCC);
    assert_eq!(&kpkt[1..5], &[0x83, 0x38, 0x9C, 0xFF]);

    let cpkt = build_chassis_packet(&[0x03, 0x21, 0x00, 0x03, 0x00, 0xFF], &[(4, &[4])]);
    assert_eq!(cpkt.len(), 34);
    assert_eq!(cpkt[1], 0x03);
    assert_eq!(cpkt[4], 4);
}

#[test]
fn alienfx_light_commands_update_state_and_stealth() {
    let fx = TempFixture::new("alienfx_cmds");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, true);

    let s1 = eng.handle_request(Request::Light {
        action: LightCommand::SetColor {
            color: "violet".into(),
        },
    });
    assert!(s1.ok, "unexpected error: {:?}", s1.error);
    assert_eq!(s1.lights.color1, "8e5cf6");
    assert!(s1.lights.managed);
    assert!(!s1.lights.stealth_off);

    let s2 = eng.handle_request(Request::Light {
        action: LightCommand::SetMode {
            mode: LightMode::Wave,
            color1: Some("cyan".into()),
            color2: None,
        },
    });
    assert!(s2.ok);
    assert_eq!(s2.lights.mode, LightMode::Wave);
    assert_eq!(s2.lights.color1, "00d4ff");

    let s3 = eng.handle_request(Request::Light {
        action: LightCommand::SetZone {
            zone: LightZone::Chassis,
            on: true,
        },
    });
    assert!(s3.lights.chassis_on);

    let s4 = eng.handle_request(Request::Light {
        action: LightCommand::StealthOff,
    });
    assert!(s4.ok);
    assert!(s4.lights.stealth_off);
    assert!(!s4.lights.keyboard_on && !s4.lights.chassis_on && !s4.lights.power_btn_on);
}

#[test]
fn independent_four_fan_control_has_zero_cross_coupling() {
    let fx = TempFixture::new("indep_fans");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    eng.handle_request(Request::SetFan {
        fan: 1,
        mode: FanMode::Boost,
        boost_raw: Some(80),
        boost_pct: None,
        target_rpm: None,
    });
    eng.handle_request(Request::SetFan {
        fan: 2,
        mode: FanMode::Auto,
        boost_raw: None,
        boost_pct: None,
        target_rpm: None,
    });
    eng.handle_request(Request::SetFan {
        fan: 3,
        mode: FanMode::Max,
        boost_raw: None,
        boost_pct: None,
        target_rpm: None,
    });
    let snap = eng.handle_request(Request::SetFan {
        fan: 4,
        mode: FanMode::Boost,
        boost_raw: None,
        boost_pct: Some(50),
        target_rpm: None,
    });

    assert!(snap.ok);
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "80");
    assert_eq!(fx.read("hwmon/hwmon4/fan2_boost"), "0");
    assert_eq!(fx.read("hwmon/hwmon4/fan3_boost"), "255");
    assert_eq!(fx.read("hwmon/hwmon4/fan4_boost"), "128");
}

#[test]
fn rpm_closed_loop_converges_and_detects_limits() {
    let mut ctrl = RpmController::default();
    let mut boost: u8 = 0;
    let target = 5200u32;
    for _ in 0..12 {
        let rpm = 1200 + (boost as u32) * 25;
        boost = ctrl.step(3, target, rpm, boost, 7600).next_boost;
    }
    let final_rpm = 1200 + (boost as u32) * 25;
    assert!(final_rpm.abs_diff(target) <= 120);

    let mut boost_hi = 240u8;
    let mut at_max = false;
    for _ in 0..5 {
        let rpm = 1200 + (boost_hi as u32) * 25;
        let step = ctrl.step(3, 9000, rpm, boost_hi, 7600);
        boost_hi = step.next_boost;
        at_max = step.at_physical_max;
    }
    assert_eq!(boost_hi, 255);
    assert!(at_max);
}

#[test]
fn uncap_max_watts_writes_msr_and_mmio_rapl_and_tuning() {
    let fx = TempFixture::new("uncap_watts");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let snap = eng.handle_request(Request::UncapMaxWatts);
    assert!(snap.ok, "unexpected error: {:?}", snap.error);
    assert!(snap.power.uncapped);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "195000000"
    );
    assert_eq!(fx.read("acpi/platform_profile"), "performance");
    assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "0");

    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(stock.ok);
    assert!(!stock.power.uncapped);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced");
    assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "5");
}

#[test]
fn optimize_apply_and_reset_tune_vm_thp_and_nvme() {
    let fx = TempFixture::new("speed_opt");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let (_, before) = eng.current_snapshot();
    assert!(!before.sys_metrics.speed_optimized);
    assert_eq!(before.sys_metrics.mem_total_mib, 65487448 / 1024);
    assert_eq!(before.sys_metrics.zram_ratio, 4.0);
    assert_eq!(before.sys_metrics.thp_mode.as_deref(), Some("always"));

    let opt = eng.handle_request(Request::Optimize {
        action: OptimizeAction::Apply,
    });
    assert!(opt.ok, "optimize apply failed: {:?}", opt.error);
    assert_eq!(fx.read("proc/sys/vm/swappiness"), "10");
    assert_eq!(fx.read("proc/sys/vm/vfs_cache_pressure"), "50");
    assert_eq!(
        fx.read("proc/sys/vm/dirty_background_bytes"),
        OPT_DIRTY_BG_BYTES.to_string()
    );
    assert_eq!(
        fx.read("proc/sys/vm/dirty_bytes"),
        OPT_DIRTY_BYTES.to_string()
    );
    assert_eq!(fx.read("proc/sys/vm/watermark_boost_factor"), "0");
    assert_eq!(fx.read("proc/sys/vm/compaction_proactiveness"), "0");
    assert_eq!(fx.read("proc/sys/vm/page-cluster"), "0");
    assert_eq!(fx.read("thp_enabled"), "madvise");
    assert_eq!(fx.read("sys_block/nvme0n1/queue/scheduler"), "none");
    assert!(opt.sys_metrics.speed_optimized);
    assert!(opt.sys_metrics.last_optimize_ts_ms.is_some());

    let rst = eng.handle_request(Request::Optimize {
        action: OptimizeAction::Reset,
    });
    assert!(rst.ok);
    assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
    assert_eq!(fx.read("proc/sys/vm/vfs_cache_pressure"), "100");
    assert_eq!(fx.read("proc/sys/vm/page-cluster"), "3");
    assert_eq!(fx.read("thp_enabled"), "always");
    assert_eq!(fx.read("sys_block/nvme0n1/queue/scheduler"), "mq-deadline");
    assert!(!rst.sys_metrics.speed_optimized);
}

#[test]
fn detects_conflicts_and_persists_learned_peaks() {
    let fx = TempFixture::new("conflict_peaks");
    fs::create_dir_all(fx.root.join("run")).unwrap();
    fs::write(&fx.sysfs.awcc_socket, "").unwrap();
    fx.write_rel("hwmon/hwmon4/fan3_input", "7600");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, snap) = eng.current_snapshot();
    assert_eq!(snap.conflicts.len(), 1);
    assert_eq!(snap.fans[2].observed_max_rpm, 7600);
    assert_eq!(
        ConfigStore::load(&fx.config_path)
            .data
            .learned_max_rpm
            .get(&3)
            .copied(),
        Some(7600)
    );
}

#[test]
fn unix_socket_ipc_and_fast_shutdown() {
    let fx = TempFixture::new("socket_ipc");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"optimize\",\"action\":\"apply\"}\n")
            .unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let snap: Snapshot = serde_json::from_str(&line).unwrap();
        assert!(snap.ok);
        assert!(snap.sys_metrics.speed_optimized);
    }

    let t0 = Instant::now();
    eng.stop();
    let byte: u8 = 1;
    // SAFETY: valid non-blocking wake fd owned by `server`.
    unsafe {
        let _ = libc::write(
            server.wake_fd(),
            &byte as *const u8 as *const libc::c_void,
            1,
        );
    }
    srv_thread.join().unwrap();
    assert!(t0.elapsed() < Duration::from_millis(250));
}

#[test]
fn thermal_guard_enforces_70c_ceiling_and_releases_cleanly() {
    let fx = TempFixture::new("thermal_guard");
    fs::create_dir_all(fx.root.join("etc/modprobe.d")).unwrap();
    write(
        &fx.sysfs.gmode_modprobe_conf,
        "options alienware_wmi force_gmode=1\n",
    );
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // Push CPU temp above 70°C and lock Thermal Guard at 70°C
    fx.write_rel("hwmon/hwmon10/temp1_input", "71500");
    let hot = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(70),
    });
    assert!(hot.ok, "unexpected error: {:?}", hot.error);
    assert_eq!(hot.power.max_temp_c, Some(70));
    assert!(hot.power.thermal_guard_active);
    assert!(hot.power.gmode_ready);
    assert!(hot.power.gmode_active);
    assert_eq!(fx.read("acpi/platform_profile"), "performance");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "1");
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "55");
    // Thermal Guard must NEVER touch min_perf_pct
    assert_eq!(fx.read("cpu/intel_pstate/min_perf_pct"), "8");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "35000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw"),
        "50000000"
    );
    for i in 1..=4 {
        assert_eq!(fx.read(&format!("hwmon/hwmon4/fan{i}_boost")), "255");
    }

    // Cool down well below hysteresis threshold (<= 62°C) -> guard releases cleanly
    fx.write_rel("hwmon/hwmon10/temp1_input", "56000");
    let cool = eng.tick(false);
    assert!(!cool.power.thermal_guard_active);
    assert!(!cool.power.gmode_active);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    for i in 1..=4 {
        assert_eq!(fx.read(&format!("hwmon/hwmon4/fan{i}_boost")), "0");
    }

    // Disabling Thermal Guard clears max_temp_c
    let off = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(off.ok);
    assert_eq!(off.power.max_temp_c, None);
}

#[test]
fn gmode_engages_on_all_max_and_releases_for_individual_fan_control() {
    let fx = TempFixture::new("gmode_fans");
    fs::create_dir_all(fx.root.join("etc/modprobe.d")).unwrap();
    write(
        &fx.sysfs.gmode_modprobe_conf,
        "options alienware_wmi force_gmode=1\n",
    );
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    let max_snap = eng.handle_request(Request::SetAllFans {
        mode: FanMode::Max,
        boost_raw: None,
        boost_pct: None,
        target_rpm: None,
    });
    assert!(max_snap.ok);
    assert!(max_snap.power.gmode_ready);
    assert!(max_snap.power.gmode_active);
    assert_eq!(fx.read("acpi/platform_profile"), "performance");
    for i in 1..=4 {
        assert_eq!(fx.read(&format!("hwmon/hwmon4/fan{i}_boost")), "255");
    }

    // Switching Fan 1 to individual Boost must exit G-Mode (`performance`) so Dell EC honors fanN_boost
    let ind_snap = eng.handle_request(Request::SetFan {
        fan: 1,
        mode: FanMode::Boost,
        boost_raw: None,
        boost_pct: Some(60),
        target_rpm: None,
    });
    assert!(ind_snap.ok);
    assert!(!ind_snap.power.gmode_active);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "153");

    let auto_snap = eng.handle_request(Request::SetAllFans {
        mode: FanMode::Auto,
        boost_raw: None,
        boost_pct: None,
        target_rpm: None,
    });
    assert!(auto_snap.ok);
    assert!(!auto_snap.power.gmode_active);
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");
    for i in 1..=4 {
        assert_eq!(fx.read(&format!("hwmon/hwmon4/fan{i}_boost")), "0");
    }
}

#[test]
fn thermal_guard_rejects_unsafe_low_caps_and_enforces_safe_floors() {
    let fx = TempFixture::new("thermal_guard_safe_floors");
    fx.write_rel("acpi/platform_profile", "performance");
    fx.write_rel("cpu/cpu0/cpufreq/scaling_governor", "performance");
    fx.write_rel("hwmon/hwmon10/temp1_input", "75000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    // Unsafe sub-60°C caps (35, 40, 45, 55) MUST be rejected loudly!
    for bad in [35u8, 40, 45, 55, 96] {
        let res = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(bad),
        });
        assert!(!res.ok, "cap {bad}°C must be rejected");
        assert!(res.error.as_deref().unwrap_or("").contains("unsafe"));
        assert_eq!(res.power.max_temp_c, None);
    }

    // Via SetPowerField("max_temp_c") must also reject sub-60°C
    let bad_field = eng.handle_request(Request::SetPowerField {
        field: "max_temp_c".into(),
        value: serde_json::json!(40),
    });
    assert!(!bad_field.ok);
    assert_eq!(bad_field.power.max_temp_c, None);

    // Arming 60°C while CPU is 75°C triggers Tier 4 — MUST stay above safe non-starving floors!
    let snap = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(60),
    });
    assert!(snap.ok, "unexpected error: {:?}", snap.error);
    assert_eq!(snap.power.max_temp_c, Some(60));
    assert!(snap.power.thermal_guard_active);
    // Must switch off `performance` to `balanced-performance` so Dell x17 R2 EC honors fan_boost=255
    assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");
    assert_eq!(fx.read("cpu/cpu0/cpufreq/scaling_governor"), "powersave");
    assert_eq!(
        fx.read("cpu/cpu0/cpufreq/energy_performance_preference"),
        "balance_power"
    );
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "1");
    // Hard floors: PL1 >= 30W, PL2 >= 45W, max_perf >= 45%, window >= 2s, min_perf UNTOUCHED (8)!
    assert_eq!(fx.read("cpu/intel_pstate/min_perf_pct"), "8");
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "30000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_1_power_limit_uw"),
        "45000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_time_window_us"),
        "2000000"
    );
    for i in 1..=4 {
        assert_eq!(fx.read(&format!("hwmon/hwmon4/fan{i}_boost")), "255");
    }

    // Disabling Thermal Guard restores MSR (45W/65W) and MMIO (165W/165W) independently!
    let off = eng.handle_request(Request::SetTempCap { max_temp_c: None });
    assert!(off.ok);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/min_perf_pct"), "8");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_time_window_us"),
        "28000000"
    );
}

#[test]
fn thermal_guard_rejects_cap_below_observed_idle_plus_margin() {
    let fx = TempFixture::new("idle_margin");
    // Simulate a warm machine idling at 58°C (low 1m loadavg)
    fx.write_rel("proc/loadavg", "0.25 0.30 0.35 1/800 1234\n");
    fx.write_rel("hwmon/hwmon10/temp1_input", "58000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    // 58°C idle + 5°C safety margin = 63°C minimum -> 60°C must be rejected!
    let bad = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(60),
    });
    assert!(!bad.ok);
    assert!(
        bad.error
            .as_deref()
            .unwrap_or("")
            .contains("observed idle CPU temperature")
    );
    assert_eq!(bad.power.max_temp_c, None);

    // 65°C is >= 63°C -> succeeds cleanly
    let ok = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(ok.ok, "unexpected error: {:?}", ok.error);
    assert_eq!(ok.power.max_temp_c, Some(65));
}

#[test]
fn startup_purges_unsafe_legacy_config_and_disarms_across_reboot() {
    let fx = TempFixture::new("boot_safety_config");
    fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
    // 1. Legacy v1.2.0 config with killer 35°C Ice Guard & 6W PL1
    fs::write(
        &fx.config_path,
        r#"{"power":{"max_temp_c":35,"cpu_pl1_w":6,"cpu_pl2_w":8}}"#,
    )
    .unwrap();
    fx.write_rel("hwmon/hwmon10/temp1_input", "52000");

    {
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng.current_snapshot();
        // MUST purge 35°C immediately, never clamp, and lift PL1/PL2 to safe floors
        assert_eq!(snap.power.max_temp_c, None);
        assert!(!snap.power.thermal_guard_active);
        assert!(snap.faults.contains_key("thermal_guard"));
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "30000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_1_power_limit_uw"),
            "45000000"
        );

        // Now user explicitly arms 70°C during Boot 1
        let armed = eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(70),
        });
        assert!(armed.ok);
        assert_eq!(armed.power.max_temp_c, Some(70));
    }

    // 2. Same-boot daemon restart preserves 70°C
    {
        let eng_same = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng_same.current_snapshot();
        assert_eq!(snap.power.max_temp_c, Some(70));
    }

    // 3. Simulate a REBOOT (new kernel boot_id + tmpfs /run cleared)
    let _ = fs::remove_file(&fx.sysfs.boot_defaults_path);
    fx.write_rel(
        "proc/sys/kernel/random/boot_id",
        "22222222-3333-4444-5555-666666666666\n",
    );
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");
    {
        let eng_reboot = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng_reboot.current_snapshot();
        // Reboot MUST disarm Thermal Guard automatically so boot can NEVER be bricked!
        assert_eq!(snap.power.max_temp_c, None);
        assert!(!snap.power.thermal_guard_active);
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    }
}

#[test]
fn boot_grace_defers_persisted_guard_during_early_uptime() {
    let fx = TempFixture::new("boot_grace");
    fx.write_rel("hwmon/hwmon10/temp1_input", "76000");

    // Boot 1 arms 65°C while uptime is high
    {
        let eng1 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        assert!(
            eng1.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
    }

    // Reset hardware to stock and simulate daemon restart at early uptime (15s < 90s grace)
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "100");
    fx.write_rel("cpu/intel_pstate/no_turbo", "0");
    fx.write_rel("proc/uptime", "15.00 30.00\n");

    let eng2 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, snap_early) = eng2.current_snapshot();
    assert_eq!(snap_early.power.max_temp_c, Some(65));
    assert!(!snap_early.power.thermal_guard_active);
    assert!(
        snap_early
            .power
            .thermal_guard_note
            .as_deref()
            .unwrap_or("")
            .contains("Boot grace")
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");

    // Once uptime passes 90s, guard engages cleanly with safe floors
    fx.write_rel("proc/uptime", "95.00 190.00\n");
    let snap_after = eng2.tick(false);
    assert!(snap_after.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
}

#[test]
fn watchdog_auto_releases_stuck_heavy_clamp_and_restores_stock() {
    let fx = TempFixture::new("guard_watchdog");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    eng.set_watchdog_timeout_for_test(Duration::from_millis(40));

    let hot = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(hot.ok);
    assert!(hot.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

    // Stay stuck in Tier 4 beyond watchdog_timeout -> MUST auto-release and restore stock!
    thread::sleep(Duration::from_millis(55));
    let released = eng.tick(false);
    assert_eq!(released.power.max_temp_c, None);
    assert!(!released.power.thermal_guard_active);
    assert!(
        released
            .faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("")
            .contains("Auto-released")
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000"
    );
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
    assert_eq!(
        ConfigStore::load(&fx.config_path).data.power.max_temp_c,
        None
    );
}

#[test]
fn safe_mode_escape_hatch_skips_saved_config_via_cmdline_and_file() {
    // 1. Kernel cmdline `ai_control.safe=1`
    {
        let fx = TempFixture::new("safe_cmdline");
        fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
        fs::write(
            &fx.config_path,
            r#"{"fans":{"1":{"mode":"max","boost_raw":255,"target_rpm":5000}},"power":{"cpu_pl1_w":60},"speed_optimized":true}"#,
        )
        .unwrap();
        fx.write_rel(
            "proc/cmdline",
            "BOOT_IMAGE=/vmlinuz root=UUID=test ai_control.safe=1 quiet\n",
        );

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng.current_snapshot();
        assert!(snap.read_only);
        assert!(snap.faults.contains_key("safe_mode"));
        // Saved config MUST NOT have been applied!
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "45000000"
        );
        // Mutations rejected in safe mode
        let denied = eng.handle_request(Request::SetAllFans {
            mode: FanMode::Max,
            boost_raw: None,
            boost_pct: None,
            target_rpm: None,
        });
        assert!(!denied.ok);
        assert!(denied.error.as_deref().unwrap_or("").contains("safe mode"));
    }

    // 2. Sentinel file `/etc/ai-control-safe`
    {
        let fx = TempFixture::new("safe_file");
        fs::create_dir_all(fx.sysfs.safe_mode_file.parent().unwrap()).unwrap();
        write(&fx.sysfs.safe_mode_file, "1\n");
        fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
        fs::write(&fx.config_path, r#"{"speed_optimized":true}"#).unwrap();

        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        let (_, snap) = eng.current_snapshot();
        assert!(snap.read_only);
        assert!(snap.faults.contains_key("safe_mode"));
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
    }
}

#[test]
fn profile_write_rate_limit_prevents_wmax_churn() {
    use crate::hardware::Hardware;
    let fx = TempFixture::new("profile_rate_limit");
    let mut hw = Hardware::new(fx.sysfs.clone(), false);

    // Without force_gmode=1, gmode_ready is false and set_profile_force delegates to rate-limited bg
    assert!(!hw.gmode_ready());
    assert!(hw.set_profile_bg("quiet").is_ok());
    assert_eq!(fx.read("acpi/platform_profile"), "quiet");
    assert!(hw.set_profile_bg("balanced").is_ok());
    assert_eq!(fx.read("acpi/platform_profile"), "balanced");
    // 3rd distinct write within the 5s window MUST be rate-limited for background calls!
    let limited = hw.set_profile_bg("performance");
    assert!(limited.is_err());
    assert!(limited.unwrap_err().contains("rate-limited"));
    assert_eq!(fx.read("acpi/platform_profile"), "balanced");

    // Foreground set_profile is ALSO capped (4 writes per 5s window) so wheel clients cannot DoS WMI!
    assert!(hw.set_profile("performance").is_ok()); // write #3
    assert!(hw.set_profile("quiet").is_ok()); // write #4
    let fg_limited = hw.set_profile("balanced"); // write #5 -> rejected!
    assert!(fg_limited.is_err());
    assert!(fg_limited.unwrap_err().contains("rate-limited"));
}

#[test]
fn shutdown_and_exec_stop_post_restore_clamped_hardware_to_stock() {
    use crate::hardware::Hardware;
    let fx = TempFixture::new("shutdown_restore");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    // 1. Daemon clamps CPU (30W/45W, 45% P-State, turbo off, fans 255)
    {
        let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        assert!(
            eng.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "1");
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "255");

        // Clean shutdown restores exact boot defaults (45W MSR + 165W MMIO + 100% P-State + turbo on + fans 0)!
        eng.restore_on_shutdown();
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
        assert_eq!(
            fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
            "45000000"
        );
        assert_eq!(
            fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
            "165000000"
        );
        assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
    }

    // 2. Simulate SIGKILL while clamped -> standalone `--restore-defaults` (ExecStopPost) restores stock!
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "45");
    fx.write_rel("cpu/intel_pstate/no_turbo", "1");
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "30000000",
    );
    fx.write_rel("hwmon/hwmon4/fan1_boost", "255");
    assert!(Hardware::restore_boot_defaults_from_disk(fx.sysfs.clone(), false).unwrap());
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "45000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000"
    );
    assert_eq!(fx.read("hwmon/hwmon4/fan1_boost"), "0");
}

#[test]
fn sensor_loss_while_clamped_triggers_failsafe_auto_release() {
    let fx = TempFixture::new("sensor_loss_failsafe");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");

    // Break CPU temperature sensor read (empty/unreadable) while clamped
    fx.write_rel("hwmon/hwmon10/temp1_input", "not-a-number");
    for _ in 0..3 {
        let _ = eng.tick(false);
    }
    let (_, snap) = eng.current_snapshot();
    // MUST fail-safe auto-release and restore stock hardware!
    assert_eq!(snap.power.max_temp_c, None);
    assert!(!snap.power.thermal_guard_active);
    assert!(
        snap.faults
            .get("thermal_guard")
            .map(String::as_str)
            .unwrap_or("")
            .contains("sensor read failed")
    );
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "0");
}

#[test]
fn tuned_min_perf_100_skips_noop_pstate_and_reports_truthfully() {
    let fx = TempFixture::new("tuned_min_perf_100");
    // Simulate tuned throughput-performance pinning min_perf_pct = 100
    fx.write_rel("cpu/intel_pstate/min_perf_pct", "100");
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "100");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let snap = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(snap.ok);
    // Must NOT try to write 45 when min_perf_pct=100, and note must report pinned 100% truthfully!
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
    assert!(
        snap.power
            .thermal_guard_note
            .as_deref()
            .unwrap_or("")
            .contains("P-State pinned 100% by OS")
    );
    // RAPL and turbo cut still engage safely
    assert_eq!(fx.read("cpu/intel_pstate/no_turbo"), "1");
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "30000000"
    );
}

#[test]
fn stalled_fan_zero_rpm_raises_daemon_fault_and_caps_bogus_peaks() {
    let fx = TempFixture::new("stalled_fan");
    // Fan 1 reads 0 RPM while CPU is hot and Fan 3 is spinning at 3200 RPM; Fan 2 reports bogus 25000 RPM spike
    fx.write_rel("hwmon/hwmon10/temp1_input", "72000");
    fx.write_rel("hwmon/hwmon4/fan1_input", "0");
    fx.write_rel("hwmon/hwmon4/fan2_input", "25000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    for _ in 0..3 {
        let _ = eng.tick(false);
    }
    let (_, snap) = eng.current_snapshot();
    assert!(
        snap.faults
            .get("fan_stall")
            .map(String::as_str)
            .unwrap_or("")
            .contains("Fan 1")
    );
    // Bogus 25000 RPM spike must NOT be learned into config
    assert_eq!(
        ConfigStore::load(&fx.config_path)
            .data
            .learned_max_rpm
            .get(&2),
        None
    );
}

#[test]
fn uncap_then_stock_restores_independent_msr_and_mmio_limits() {
    let fx = TempFixture::new("msr_mmio_distinct");
    // Simulate real x17 R2 stock: 195W MSR, 165W MMIO
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "195000000",
    );
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_1_power_limit_uw",
        "195000000",
    );
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw",
        "165000000",
    );
    fx.write_rel(
        "powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw",
        "165000000",
    );

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert!(eng.handle_request(Request::UncapMaxWatts).ok);
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "195000000"
    );

    // Restore Stock MUST return MSR to 195W and MMIO to 165W (NOT 195W)!
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(stock.ok);
    assert_eq!(
        fx.read("powercap/intel-rapl:0/constraint_0_power_limit_uw"),
        "195000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw"),
        "165000000"
    );
    assert_eq!(
        fx.read("powercap/intel-rapl-mmio:0/constraint_1_power_limit_uw"),
        "165000000"
    );
}

#[test]
fn min_perf_pct_50_still_clamps_max_perf_to_50() {
    let fx = TempFixture::new("min_perf_50");
    fx.write_rel("cpu/intel_pstate/min_perf_pct", "50");
    fx.write_rel("cpu/intel_pstate/max_perf_pct", "100");
    fx.write_rel("hwmon/hwmon10/temp1_input", "78000");

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let snap = eng.handle_request(Request::SetTempCap {
        max_temp_c: Some(65),
    });
    assert!(snap.ok);
    // Tier 4 requests 45%, kernel floor min_perf_pct=50 -> MUST clamp 100% -> 50% (NOT skip)!
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "50");
}

#[test]
fn lock_file_is_mode_0600_and_mutation_rate_limit_is_global() {
    use std::os::unix::fs::PermissionsExt;
    let fx = TempFixture::new("lock_mode_and_global_rl");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    let lock_path = PathBuf::from(format!("{}.lock", fx.socket_path.display()));
    let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "lock file must be 0600, got {:o}", mode);

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // Spam 30 mutating requests across 30 separate connections -> MUST hit global rate limit!
    let mut rejected = 0usize;
    for _ in 0..30 {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        s.write_all(b"{\"cmd\":\"set_fan\",\"fan\":1,\"mode\":\"auto\"}\n")
            .unwrap();
        s.flush().unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        if line.contains("rate limit exceeded") {
            rejected += 1;
        }
    }
    assert!(
        rejected >= 3,
        "expected global mutation limiter to reject reconnect spam, got {rejected}"
    );

    eng.stop();
    let byte: u8 = 1;
    // SAFETY: valid non-blocking wake fd owned by `server`.
    unsafe {
        let _ = libc::write(
            server.wake_fd(),
            &byte as *const u8 as *const libc::c_void,
            1,
        );
    }
    srv_thread.join().unwrap();
}

#[test]
fn defaults_persist_across_daemon_restart_same_boot() {
    let fx = TempFixture::new("boot_defaults_persist");
    fs::create_dir_all(fx.root.join("proc/sys/kernel/random")).unwrap();
    fx.write_rel(
        "proc/sys/kernel/random/boot_id",
        "11111111-2222-3333-4444-555555555555",
    );
    fx.write_rel("hwmon/hwmon10/temp1_input", "76000");

    // 1. First daemon instance captures clean boot defaults, then clamps via 65C Guard & Optimize Speed
    {
        let eng1 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        assert!(
            eng1.handle_request(Request::SetTempCap {
                max_temp_c: Some(65),
            })
            .ok
        );
        assert!(
            eng1.handle_request(Request::Optimize {
                action: OptimizeAction::Apply,
            })
            .ok
        );
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "10");
        assert_eq!(fx.read("sys_block/nvme0n1/queue/scheduler"), "none");
    }

    // 2. Second daemon instance restarts within the SAME boot while clamped/tuned
    {
        let eng2 = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
        assert!(
            eng2.handle_request(Request::SetTempCap { max_temp_c: None })
                .ok
        );
        assert!(
            eng2.handle_request(Request::Optimize {
                action: OptimizeAction::Reset,
            })
            .ok
        );
        // Must restore original boot values, NOT the clamped 45% / swappiness=10 values!
        assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "100");
        assert_eq!(fx.read("cpu/intel_pstate/min_perf_pct"), "8");
        assert_eq!(fx.read("proc/sys/vm/swappiness"), "60");
        assert_eq!(fx.read("sys_block/nvme0n1/queue/scheduler"), "mq-deadline");
    }
}

#[test]
fn custom_profile_excluded_and_rejected_on_alienware() {
    let fx = TempFixture::new("custom_profile");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, snap) = eng.current_snapshot();
    assert!(!snap.power.profile_choices.iter().any(|p| p == "custom"));

    let bad = eng.handle_request(Request::SetProfile {
        profile: Some("custom".into()),
    });
    assert!(!bad.ok);
    assert!(bad.error.as_deref().unwrap_or("").contains("unsupported"));
}

#[test]
fn locked_tcc_uncap_succeeds_and_reports_tcc_writable_false() {
    use std::os::unix::fs::PermissionsExt;
    let fx = TempFixture::new("locked_tcc");
    let tcc_path = fx.root.join("pci/0000:00:04.0/tcc_offset_degree_celsius");
    fs::set_permissions(&tcc_path, fs::Permissions::from_mode(0o444)).unwrap();

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, initial) = eng.current_snapshot();
    assert!(!initial.power.tcc_writable);

    let uncap = eng.handle_request(Request::UncapMaxWatts);
    // Restore write bit so TempFixture drop cleanly deletes root
    let _ = fs::set_permissions(&tcc_path, fs::Permissions::from_mode(0o644));
    assert!(
        uncap.ok,
        "UncapMaxWatts should succeed when BIOS locks TCC, got: {:?}",
        uncap.error
    );
    assert!(uncap.power.uncapped);
    assert_eq!(fx.read("pci/0000:00:04.0/tcc_offset_degree_celsius"), "5");
}

#[test]
fn reset_stock_preserves_max_temp_guard() {
    let fx = TempFixture::new("stock_preserves_guard");
    fx.write_rel("hwmon/hwmon10/temp1_input", "75000");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);

    assert!(
        eng.handle_request(Request::SetTempCap {
            max_temp_c: Some(65),
        })
        .ok
    );
    let stock = eng.handle_request(Request::ResetPowerStock);
    assert!(stock.ok);
    assert_eq!(stock.power.max_temp_c, Some(65));
    assert!(stock.power.thermal_guard_active);
    assert_eq!(fx.read("cpu/intel_pstate/max_perf_pct"), "45");
}

#[test]
fn corrupt_config_is_quarantined_and_reported() {
    let fx = TempFixture::new("corrupt_cfg");
    fs::create_dir_all(fx.config_path.parent().unwrap()).unwrap();
    fs::write(&fx.config_path, "{broken json!!!").unwrap();

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let (_, snap) = eng.current_snapshot();
    assert!(snap.persist_error.is_some());
    assert!(snap.faults.contains_key("config"));
    // Verify corrupt file was renamed aside rather than silently destroyed
    let state_dir = fx.config_path.parent().unwrap();
    let quarantined = fs::read_dir(state_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
    assert!(quarantined, "expected quarantined .corrupt.* backup");
}

#[test]
fn acpi_profile_no_ping_pong_with_manual_fans() {
    let fx = TempFixture::new("no_ping_pong");
    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    assert!(
        eng.handle_request(Request::SetProfile {
            profile: Some("performance".into()),
        })
        .ok
    );
    assert!(
        eng.handle_request(Request::SetAllFans {
            mode: FanMode::Max,
            boost_raw: None,
            boost_pct: None,
            target_rpm: None,
        })
        .ok
    );
    // Repeated ticks must stay on balanced-performance without bouncing to performance
    for _ in 0..5 {
        let s = eng.tick(false);
        assert_eq!(s.power.profile.as_deref(), Some("balanced-performance"));
        assert_eq!(fx.read("acpi/platform_profile"), "balanced-performance");
    }
}

#[test]
fn socket_lock_free_get_state_flock_and_line_cap() {
    let fx = TempFixture::new("lockfree_ipc");
    let server = Arc::new(SocketServer::bind(&fx.socket_path, None).unwrap());
    // Second bind on same socket MUST fail due to exclusive flock
    assert!(SocketServer::bind(&fx.socket_path, None).is_err());

    let eng = ControlEngine::new(fx.sysfs.clone(), &fx.config_path, false);
    let srv_run = Arc::clone(&server);
    let eng_run = Arc::clone(&eng);
    let srv_thread = thread::spawn(move || srv_run.run(eng_run).unwrap());

    // 1. 100 lock-free GetState round trips should complete in well under 100 ms total
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut line = String::new();
        let t0 = Instant::now();
        for i in 0..100 {
            line.clear();
            s.write_all(b"{\"cmd\":\"get_state\"}\n").unwrap();
            s.flush().unwrap();
            let n = r.read_line(&mut line).unwrap();
            assert!(n > 50);
            if i == 0 || i == 99 {
                let snap: Snapshot = serde_json::from_str(&line).unwrap();
                assert!(snap.ok);
            }
        }
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "100 get_state RTTs took {:?}",
            t0.elapsed()
        );
    }

    // 2. Oversized line (> 64 KiB) must be rejected cleanly
    {
        let mut s = UnixStream::connect(&fx.socket_path).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let huge = format!("{}\n", "a".repeat(70 * 1024));
        let _ = s.write_all(huge.as_bytes());
        let mut line = String::new();
        let _ = r.read_line(&mut line);
        assert!(line.contains("\"ok\":false"));
    }

    eng.stop();
    let byte: u8 = 1;
    // SAFETY: valid non-blocking wake fd owned by `server`.
    unsafe {
        let _ = libc::write(
            server.wake_fd(),
            &byte as *const u8 as *const libc::c_void,
            1,
        );
    }
    srv_thread.join().unwrap();
}

#[test]
fn suspended_gpu_does_not_permanently_disable_probe_and_cpu_max_never_shrinks() {
    use crate::hardware::Hardware;
    let fx = TempFixture::new("gpu_suspend_and_pl_max");
    let gpu_pci = fx.root.join("pci/0000:01:00.0");
    fs::create_dir_all(gpu_pci.join("power")).unwrap();
    write(&gpu_pci.join("vendor"), "0x10de\n");
    write(&gpu_pci.join("class"), "0x030000\n");
    write(&gpu_pci.join("power/runtime_status"), "suspended\n");

    let mut roots = fx.sysfs.clone();
    roots.enable_nvml = true;
    let mut hw = Hardware::new(roots, true);
    // While suspended: probe returns false without poisoning `gpu_writable = Some(false)`
    assert!(!hw.probe_gpu_writable());
    assert!(hw.read_gpu().is_none());

    // Even if RAPL limits are clamped down to 30W/45W and refresh_devices() runs,
    // `cpu_pl_max_w` MUST NEVER shrink below previously discovered 195W!
    let initial_max = hw.cpu_pl_max_w();
    assert_eq!(initial_max, 195);
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_0_power_limit_uw",
        "30000000",
    );
    fx.write_rel(
        "powercap/intel-rapl:0/constraint_1_power_limit_uw",
        "45000000",
    );
    let _ = fs::remove_dir_all(fx.root.join("pci/0000:00:04.0/power_limits"));
    hw.refresh_devices();
    assert_eq!(hw.cpu_pl_max_w(), 195);
}

#[test]
fn rpm_rate_limiting_prevents_double_stepping() {
    let mut ctrl = RpmController::default();
    let t0 = Instant::now();
    let first = ctrl.step_rate_limited(1, 4000, 2000, 50, 7000, t0, Duration::from_millis(280));
    let second = ctrl.step_rate_limited(
        1,
        4000,
        2000,
        first.next_boost,
        7000,
        t0 + Duration::from_millis(50),
        Duration::from_millis(280),
    );
    assert_eq!(first.next_boost, second.next_boost);
    let third = ctrl.step_rate_limited(
        1,
        4000,
        2000,
        first.next_boost,
        7000,
        t0 + Duration::from_millis(300),
        Duration::from_millis(280),
    );
    assert!(third.next_boost > first.next_boost);
}

#[path = "tests_hardening.rs"]
mod hardening;
