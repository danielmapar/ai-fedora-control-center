#!/usr/bin/env python3
"""Deterministic mock of `ai-control-hw` for sandboxed headless GNOME Shell 51 E2E tests.

Supports every subcommand of the real pure-Rust `ai-control-hw`:
  status, stream, ping, fan, max-all, auto-all, boost-all,
  profile, power, uncap, stock,
  light <set|mode|brightness|speed|zone|off|on>,
  optimize <apply|reset|trim|drop-caches|boost>
"""

import json
import os
import signal
import sys
import time

signal.signal(signal.SIGPIPE, signal.SIG_DFL)

STATE_FILE = os.environ.get("AC_HW_STATE") or "/tmp/ac-hw-state.json"
LOG_FILE = os.environ.get("AC_HW_LOG") or "/tmp/ac-hw-actions.log"

NAMED_COLORS = {
    "cyan": "00d4ff",
    "mint": "00ff88",
    "violet": "8e5cf6",
    "purple": "8e5cf6",
    "crimson": "ff2a44",
    "red": "ff2a44",
    "amber": "ff9d2e",
    "ember": "ff3300",
    "emerald": "28e070",
    "cobalt": "3b7cf5",
    "blue": "3b7cf5",
    "white": "f0f6ff",
    "off": "000000",
    "black": "000000",
}


def default_state():
    return {
        "ok": True,
        "timestamp_ms": int(time.time() * 1000),
        "daemon_connected": True,
        "read_only": False,
        "version": "1.3.0",
        "model": "Alienware x17 R2",
        "fan_control_available": True,
        "cpu_temp_c": 62.0,
        "cpu_crit_c": 100.0,
        "gpu_temp_c": 46.0,
        "temps": [
            {"label": "CPU Package", "temp_c": 62.0, "source": "coretemp", "crit_c": 100.0},
            {"label": "GPU (NVIDIA)", "temp_c": 46.0, "source": "nvml", "crit_c": 96.0},
            {"label": "CPU (EC)", "temp_c": 60.0, "source": "alienware_wmi", "crit_c": None},
            {"label": "SODIMM", "temp_c": 38.0, "source": "dell_smm", "crit_c": None},
            {"label": "Ambient", "temp_c": 40.0, "source": "dell_smm", "crit_c": None},
            {"label": "NVMe 1", "temp_c": 37.0, "source": "nvme", "crit_c": None},
        ],
        "fans": [
            {"index": 1, "label": "CPU Fan 1", "role": "cpu", "rpm": 3400, "min_rpm": 0, "hw_max_rpm": 4200, "observed_max_rpm": 5700, "boost_raw": 128, "boost_pct": 50, "mode": "boost", "target_boost_raw": 128, "target_rpm": 3800, "ec_floor_active": False, "at_physical_max": False},
            {"index": 2, "label": "GPU Fan 2", "role": "gpu", "rpm": 2600, "min_rpm": 0, "hw_max_rpm": 4100, "observed_max_rpm": 5400, "boost_raw": 0, "boost_pct": 0, "mode": "auto", "target_boost_raw": 0, "target_rpm": 3200, "ec_floor_active": False, "at_physical_max": False},
            {"index": 3, "label": "CPU Fan 3", "role": "cpu", "rpm": 5400, "min_rpm": 0, "hw_max_rpm": 3000, "observed_max_rpm": 7600, "boost_raw": 168, "boost_pct": 66, "mode": "rpm", "target_boost_raw": 168, "target_rpm": 5400, "ec_floor_active": False, "at_physical_max": False},
            {"index": 4, "label": "GPU Fan 4", "role": "gpu", "rpm": 7400, "min_rpm": 0, "hw_max_rpm": 3000, "observed_max_rpm": 7400, "boost_raw": 255, "boost_pct": 100, "mode": "max", "target_boost_raw": 255, "target_rpm": 6400, "ec_floor_active": False, "at_physical_max": False},
        ],
        "power": {
            "ac_online": True,
            "profile": "balanced-performance",
            "profile_choices": ["low-power", "quiet", "balanced", "balanced-performance", "performance", "custom"],
            "cpu_watts_live": 44.8,
            "cpu_pl1_w": 65,
            "cpu_pl2_w": 115,
            "cpu_mmio_pl1_w": 165,
            "cpu_mmio_pl2_w": 165,
            "cpu_pl_max_w": 195,
            "cpu_governor": "powersave",
            "cpu_governor_choices": ["performance", "powersave"],
            "cpu_epp": "balance_performance",
            "cpu_epp_choices": ["default", "performance", "balance_performance", "balance_power", "power"],
            "turbo_enabled": True,
            "hwp_dynamic_boost": False,
            "tcc_offset_c": 0,
            "tcc_ceiling_c": 100,
            "tcc_writable": False,
            "gpu_name": "NVIDIA GeForce RTX 3080 Ti Laptop GPU",
            "gpu_temp_c": 46.0,
            "gpu_watts_live": 22.4,
            "gpu_util_pct": 14,
            "gpu_clock_mhz": 1140,
            "gpu_limit_w": 125,
            "gpu_default_w": 125,
            "gpu_min_w": 1,
            "gpu_max_w": 175,
            "gpu_limit_writable": True,
            "uncapped": False,
            "max_temp_c": 70,
            "thermal_guard_active": False,
            "thermal_guard_note": "Armed ≤ 70°C (cool)",
            "guard_fan_floor_pct": 0,
            "guard_fans_applied": None,
            "gmode_ready": True,
            "gmode_active": False,
        },
        "lights": {
            "available": True,
            "keyboard_present": True,
            "chassis_present": True,
            "keyboard_device": "/dev/hidraw2",
            "chassis_device": "/dev/hidraw0",
            "mode": "static",
            "color1": "00d4ff",
            "color2": "8e5cf6",
            "brightness": 85,
            "speed": 50,
            "keyboard_on": True,
            "chassis_on": True,
            "power_btn_on": False,
            "stealth_off": False,
            "managed": True,
            "modes": ["static", "breathing", "wave", "pulse", "mixpulse", "nightrider", "laser"],
        },
        "sys_metrics": {
            "mem_total_mib": 63952,
            "mem_used_mib": 18420,
            "mem_avail_mib": 45532,
            "mem_cached_mib": 24800,
            "swap_total_mib": 8192,
            "swap_used_mib": 12,
            "zram_disksize_mib": 8192,
            "zram_orig_mib": 34.0,
            "zram_compr_mib": 9.8,
            "psi_cpu_some_avg10": 0.42,
            "psi_mem_some_avg10": 0.0,
            "psi_io_some_avg10": 0.08,
            "load_avg_1m": 1.14,
            "load_avg_5m": 1.28,
            "load_avg_15m": 1.42,
            "swappiness": 60,
            "vfs_cache_pressure": 100,
            "dirty_background_mib": None,
            "dirty_mib": None,
            "compaction_proactiveness": 20,
            "nvme_schedulers": [
                {"device": "nvme0n1", "scheduler": "none"},
            ],
            "tuned_profile": "throughput-performance",
            "speed_optimized": False,
        },
        "config": {
            "fans": {},
            "learned_max_rpm": {"1": 5700, "2": 5400, "3": 7600, "4": 7400},
            "power": {"profile": "balanced-performance", "max_temp_c": 70},
            "lights": {"mode": "static", "color1": "00d4ff", "color2": "8e5cf6", "brightness": 85, "speed": 50, "keyboard_on": True, "chassis_on": True, "power_btn_on": False, "managed": True},
            "speed_optimized": False,
        },
        "conflicts": [],
    }


def load_state():
    if not os.path.exists(STATE_FILE):
        st = default_state()
        save_state(st)
        return st
    with open(STATE_FILE) as f:
        return json.load(f)


def save_state(st):
    parent = os.path.dirname(STATE_FILE)
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp = STATE_FILE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(st, f)
    os.replace(tmp, STATE_FILE)


def pct_to_raw(pct):
    return int(round(max(0, min(100, int(pct))) * 255 / 100))


def raw_to_pct(raw):
    return int(round(max(0, min(255, int(raw))) * 100 / 255))


def recalc_fan(fan):
    peak = fan["observed_max_rpm"]
    m = fan["mode"]
    if m == "auto":
        fan["boost_raw"] = 0
        fan["boost_pct"] = 0
        fan["target_boost_raw"] = 0
        fan["rpm"] = int(peak * 0.38)
        fan["ec_floor_active"] = False
        fan["at_physical_max"] = False
    elif m == "max":
        fan["boost_raw"] = 255
        fan["boost_pct"] = 100
        fan["target_boost_raw"] = 255
        fan["rpm"] = peak
        fan["ec_floor_active"] = False
        fan["at_physical_max"] = False
    elif m == "boost":
        raw = fan["target_boost_raw"]
        fan["boost_raw"] = raw
        fan["boost_pct"] = raw_to_pct(raw)
        fan["rpm"] = int(1200 + (peak - 1200) * (raw / 255.0))
        fan["ec_floor_active"] = False
        fan["at_physical_max"] = False
    elif m == "rpm":
        target = fan["target_rpm"]
        if target > peak:
            fan["boost_raw"] = 255
            fan["boost_pct"] = 100
            fan["target_boost_raw"] = 255
            fan["rpm"] = peak
            fan["at_physical_max"] = True
            fan["ec_floor_active"] = False
        elif target < 1600:
            fan["boost_raw"] = 0
            fan["boost_pct"] = 0
            fan["target_boost_raw"] = 0
            fan["rpm"] = 1900
            fan["ec_floor_active"] = True
            fan["at_physical_max"] = False
        else:
            frac = (target - 1200) / max(1, peak - 1200)
            raw = int(round(max(0.0, min(1.0, frac)) * 255))
            fan["boost_raw"] = raw
            fan["boost_pct"] = raw_to_pct(raw)
            fan["target_boost_raw"] = raw
            fan["rpm"] = target
            fan["ec_floor_active"] = False
            fan["at_physical_max"] = False


def recalc_uncapped(st):
    p = st["power"]
    p["uncapped"] = (
        p.get("profile") == "performance"
        and (p.get("cpu_pl1_w") or 0) >= 190
        and p.get("cpu_governor") == "performance"
        and p.get("cpu_epp") == "performance"
        and p.get("turbo_enabled") is True
        and (p.get("tcc_offset_c") or 0) == 0
    )


def log_call(args):
    with open(LOG_FILE, "a") as f:
        f.write("|".join(args) + "\n")


def main():
    args = [a for a in sys.argv[1:] if a not in ("--json", "--pretty", "--cache")]
    # Drop --interval-ms N and --socket P cleanly
    cleaned = []
    i = 0
    while i < len(args):
        if args[i] in ("--interval-ms", "--socket"):
            i += 2
            continue
        cleaned.append(args[i])
        i += 1
    args = cleaned
    log_call(args)

    if not args:
        args = ["status"]

    cmd = args[0]
    if cmd == "ping":
        sys.stdout.write('{"ok":true,"pong":true}\n')
        sys.stdout.flush()
        return

    if cmd == "stream":
        try:
            while True:
                st = load_state()
                st["timestamp_ms"] = int(time.time() * 1000)
                sys.stdout.write(json.dumps(st) + "\n")
                sys.stdout.flush()
                time.sleep(0.35)
        except (BrokenPipeError, KeyboardInterrupt):
            return

    st = load_state()
    st["ok"] = True
    st.pop("error", None)

    if cmd == "status":
        pass
    elif cmd == "fan":
        idx = int(args[1])
        mode = args[2]
        val = int(args[3]) if len(args) > 3 and not args[3].startswith("--") else None
        is_raw = "--raw" in args
        for f in st["fans"]:
            if f["index"] == idx:
                f["mode"] = mode
                if mode == "boost" and val is not None:
                    f["target_boost_raw"] = val if is_raw else pct_to_raw(val)
                elif mode == "rpm" and val is not None:
                    f["target_rpm"] = val
                recalc_fan(f)
                st["last_action_note"] = f"Fan {idx} -> {mode}"
        st["power"]["gmode_active"] = all(f["mode"] == "max" for f in st["fans"])
    elif cmd == "max-all":
        for f in st["fans"]:
            f["mode"] = "max"
            recalc_fan(f)
        st["power"]["profile"] = "performance"
        st["power"]["gmode_active"] = True
        st["last_action_note"] = "All fans -> MAX · G-Mode ENGAGED (true jet overdrive)"
    elif cmd == "auto-all":
        for f in st["fans"]:
            f["mode"] = "auto"
            recalc_fan(f)
        st["power"]["profile"] = "balanced-performance"
        st["power"]["gmode_active"] = False
        st["last_action_note"] = "All fans -> Auto (EC controlled)"
    elif cmd == "temp-cap":
        raw_v = args[1].lower() if len(args) > 1 else "off"
        if raw_v in ("off", "none", "auto", "0"):
            st["power"]["max_temp_c"] = None
            st["config"]["power"]["max_temp_c"] = None
            st["power"]["thermal_guard_active"] = False
            st["power"]["thermal_guard_note"] = None
            st["power"]["guard_fan_floor_pct"] = 0
            st["power"]["guard_fans_applied"] = None
            st["last_action_note"] = "Thermal Guard disabled"
        else:
            req_cap = int(raw_v.rstrip("c°"))
            if req_cap < 60 or req_cap > 95:
                st["ok"] = False
                st["error"] = f"thermal cap {req_cap}°C is unsafe (allowed range is 60..=95°C)"
            else:
                st["power"]["max_temp_c"] = req_cap
                st["config"]["power"]["max_temp_c"] = req_cap
                cur_temp = st.get("cpu_temp_c", 0)
                active = cur_temp >= req_cap - 6
                st["power"]["thermal_guard_active"] = active
                if active:
                    floor_pct = 100 if cur_temp >= req_cap else 47
                    st["power"]["guard_fan_floor_pct"] = floor_pct
                    st["power"]["guard_fans_applied"] = True
                    st["power"]["thermal_guard_note"] = (
                        f"Clamping ≤ {req_cap}°C: Max Fans (≥ 30W floor)"
                        if floor_pct >= 100
                        else f"Proactive cooling ≤ {req_cap}°C: fan floor {floor_pct}% (≥ 30W floor)"
                    )
                else:
                    st["power"]["guard_fan_floor_pct"] = 0
                    st["power"]["guard_fans_applied"] = None
                    st["power"]["thermal_guard_note"] = f"Armed ≤ {req_cap}°C (boot-safe · ≥ 30W floor)"
                st["last_action_note"] = f"Thermal Guard armed ≤ {req_cap}°C"
    elif cmd == "boost-all":
        val = int(args[1])
        raw = val if "--raw" in args else pct_to_raw(val)
        for f in st["fans"]:
            f["mode"] = "boost"
            f["target_boost_raw"] = raw
            recalc_fan(f)
    elif cmd == "profile":
        prof = args[1]
        if prof == "custom":
            st["ok"] = False
            st["error"] = "firmware rejected profile 'custom'"
        else:
            st["power"]["profile"] = prof
            st["config"]["power"]["profile"] = prof
            recalc_uncapped(st)
    elif cmd == "power":
        field, val = args[1], args[2]
        p = st["power"]
        cp = st["config"]["power"]
        if val == "auto":
            cp[field] = None
        elif field in ("cpu_pl1_w", "cpu_pl2_w", "gpu_limit_w"):
            w = int(val)
            cp[field] = w
            p[field] = w
            if field == "cpu_pl1_w":
                p["cpu_mmio_pl1_w"] = w
            elif field == "cpu_pl2_w":
                p["cpu_mmio_pl2_w"] = w
        elif field in ("cpu_governor", "cpu_epp"):
            cp[field] = val
            p[field] = val
        elif field in ("turbo_enabled", "hwp_dynamic_boost"):
            b = val.lower() in ("true", "1", "on")
            cp[field] = b
            p[field] = b
        elif field == "tcc_offset_c":
            off = int(val)
            cp[field] = off
            p["tcc_offset_c"] = off
            p["tcc_ceiling_c"] = 100 - off
        recalc_uncapped(st)
    elif cmd == "uncap":
        p = st["power"]
        cp = st["config"]["power"]
        p["profile"] = cp["profile"] = "performance"
        p["cpu_pl1_w"] = p["cpu_mmio_pl1_w"] = cp["cpu_pl1_w"] = 195
        p["cpu_pl2_w"] = p["cpu_mmio_pl2_w"] = cp["cpu_pl2_w"] = 195
        p["cpu_governor"] = cp["cpu_governor"] = "performance"
        p["cpu_epp"] = cp["cpu_epp"] = "performance"
        p["turbo_enabled"] = cp["turbo_enabled"] = True
        p["hwp_dynamic_boost"] = cp["hwp_dynamic_boost"] = True
        p["tcc_offset_c"] = cp["tcc_offset_c"] = 0
        p["tcc_ceiling_c"] = 100
        if p.get("gpu_limit_writable"):
            p["gpu_limit_w"] = cp["gpu_limit_w"] = p.get("gpu_max_w", 175)
        st["last_action_note"] = "Uncapped to 195W CPU (MSR+MMIO) · Performance · 100°C"
        recalc_uncapped(st)
    elif cmd == "stock":
        p = st["power"]
        keep_cap = p.get("max_temp_c")
        st["config"]["power"] = {"max_temp_c": keep_cap} if keep_cap is not None else {}
        p["profile"] = "balanced"
        p["cpu_pl1_w"] = 65
        p["cpu_pl2_w"] = 115
        p["cpu_mmio_pl1_w"] = 165
        p["cpu_mmio_pl2_w"] = 165
        p["cpu_governor"] = "powersave"
        p["cpu_epp"] = "balance_performance"
        p["turbo_enabled"] = True
        p["hwp_dynamic_boost"] = False
        p["tcc_offset_c"] = 0
        p["tcc_ceiling_c"] = 100
        st["last_action_note"] = "Restored stock balanced power defaults"
        recalc_uncapped(st)
    elif cmd == "light":
        sub = args[1] if len(args) > 1 else ""
        l = st["lights"]
        l["managed"] = True
        if sub in ("set", "color") and len(args) > 2:
            raw_c = args[2].lstrip("#").lower()
            c = NAMED_COLORS.get(raw_c, raw_c)
            l["color1"] = c
            if c == "000000":
                l["keyboard_on"] = l["chassis_on"] = l["power_btn_on"] = False
            else:
                if not (l["keyboard_on"] or l["chassis_on"] or l["power_btn_on"]):
                    l["keyboard_on"] = True
                if l["brightness"] == 0:
                    l["brightness"] = 80
            st["last_action_note"] = f"Lights set #{c.upper()}"
        elif sub == "mode" and len(args) > 2:
            l["mode"] = args[2]
            if len(args) > 3:
                raw_c = args[3].lstrip("#").lower()
                l["color1"] = NAMED_COLORS.get(raw_c, raw_c)
            st["last_action_note"] = f"Lights mode {l['mode']}"
        elif sub == "brightness" and len(args) > 2:
            l["brightness"] = max(0, min(100, int(args[2])))
            st["last_action_note"] = f"Lights brightness {l['brightness']}%"
        elif sub == "speed" and len(args) > 2:
            l["speed"] = max(0, min(100, int(args[2])))
        elif sub == "zone" and len(args) > 3:
            zone, state_str = args[2], args[3].lower()
            on = state_str in ("on", "1", "true", "yes")
            if zone == "keyboard":
                l["keyboard_on"] = on
            elif zone == "chassis":
                l["chassis_on"] = on
            elif zone == "power":
                l["power_btn_on"] = on
            elif zone == "all":
                l["keyboard_on"] = l["chassis_on"] = l["power_btn_on"] = on
        elif sub == "off":
            l["keyboard_on"] = l["chassis_on"] = l["power_btn_on"] = False
            st["last_action_note"] = "Lights off (stealth)"
        elif sub == "on":
            l["keyboard_on"] = l["chassis_on"] = l["power_btn_on"] = True
            if l["brightness"] == 0:
                l["brightness"] = 80
            st["last_action_note"] = "Lights on"
        l["stealth_off"] = (not (l["keyboard_on"] or l["chassis_on"] or l["power_btn_on"])) or l["brightness"] == 0
    elif cmd == "optimize":
        act = args[1] if len(args) > 1 else "apply"
        m = st["sys_metrics"]
        now_ms = int(time.time() * 1000)
        if act == "apply":
            m["swappiness"] = 10
            m["vfs_cache_pressure"] = 50
            m["dirty_background_mib"] = 64
            m["dirty_mib"] = 256
            m["compaction_proactiveness"] = 0
            m["watermark_boost_factor"] = 0
            m["page_cluster"] = 0
            m["thp_mode"] = "madvise"
            m["speed_optimized"] = True
            m["last_optimize_ts_ms"] = now_ms
            for n in m.get("nvme_schedulers", []):
                n["scheduler"] = "none"
            st["last_action_note"] = "Applied low-latency VM tuning (swappiness=10, dirty=64/256 MiB, NVMe=none)"
        elif act == "reset":
            m["swappiness"] = 60
            m["vfs_cache_pressure"] = 100
            m["dirty_background_mib"] = None
            m["dirty_mib"] = None
            m["compaction_proactiveness"] = 20
            m["watermark_boost_factor"] = 15000
            m["page_cluster"] = 3
            m["thp_mode"] = "always"
            m["speed_optimized"] = False
            m["last_optimize_ts_ms"] = now_ms
            st["last_action_note"] = "Restored boot VM & NVMe scheduler defaults"
        elif act == "trim":
            m["last_trim_result"] = "/: 4.2 GiB trimmed · /boot: 112 MiB trimmed"
            m["last_optimize_ts_ms"] = now_ms
            st["last_action_note"] = "NVMe TRIM: /: 4.2 GiB trimmed"
        elif act == "drop-caches":
            m["mem_cached_mib"] = max(512, m.get("mem_cached_mib", 4096) // 4)
            m["last_optimize_ts_ms"] = now_ms
            st["last_action_note"] = "Dropped clean caches (18.4 GiB reclaimed)"
        elif act == "boost":
            m["swappiness"] = 10
            m["vfs_cache_pressure"] = 50
            m["dirty_background_mib"] = 64
            m["dirty_mib"] = 256
            m["compaction_proactiveness"] = 0
            m["thp_mode"] = "madvise"
            m["speed_optimized"] = True
            m["mem_cached_mib"] = max(512, m.get("mem_cached_mib", 4096) // 4)
            m["last_trim_result"] = "/: 4.2 GiB trimmed"
            m["last_optimize_ts_ms"] = now_ms
            st["last_action_note"] = "Quick Boost: VM+NVMe tuned · Caches dropped · TRIM ok"
        st["last_action_domain"] = "optimize"
        st["last_action_ok"] = True

    st["timestamp_ms"] = int(time.time() * 1000)
    save_state(st)
    sys.stdout.write(json.dumps(st) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
