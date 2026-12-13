#!/usr/bin/env python3
"""Generate deterministic AI Control Center updater scenarios matching crates/updater/src/model.rs."""
import json
import sys
import time
from pathlib import Path

GIB = 1024 * 1024 * 1024


def make_task(
    tid,
    layer,
    name,
    status="UP_TO_DATE",
    before="-",
    after="-",
    est=0,
    reclaimed=0,
    notes=None,
    error=None,
    item_count=None,
    skipped_count=None,
    failed_count=None,
):
    obj = {
        "id": tid,
        "layer": layer,
        "name": name,
        "status": status,
        "before": before,
        "after": after,
        "duration_s": 0.12,
        "requires_sudo": layer in ("system", "drivers", "apps-rpm"),
        "reclaimed_bytes": reclaimed,
        "estimated_reclaim_bytes": est,
        "notes": notes or [],
        "error": error,
    }
    if item_count is not None:
        obj["item_count"] = item_count
    if skipped_count is not None:
        obj["skipped_count"] = skipped_count
    if failed_count is not None:
        obj["failed_count"] = failed_count
    return obj


def make_disk(used_gib=680, total_gib=1860, boot_used_mib=380, boot_total_mib=973):
    return {
        "root_avail_bytes": int((total_gib - used_gib) * GIB),
        "root_used_bytes": int(used_gib * GIB),
        "boot_avail_bytes": int((boot_total_mib - boot_used_mib) * 1024 * 1024),
        "btrfs_used_bytes": int(used_gib * GIB),
        "btrfs_allocated_bytes": int((used_gib + 40) * GIB),
        "btrfs_unallocated_bytes": int((total_gib - used_gib - 40) * GIB),
        "btrfs_total_bytes": int(total_gib * GIB),
        "root_total_bytes": int(total_gib * GIB),
        "boot_used_bytes": int(boot_used_mib * 1024 * 1024),
        "boot_total_bytes": int(boot_total_mib * 1024 * 1024),
    }


def base_tasks():
    return [
        make_task("dnf", "system", "Fedora DNF5 packages", "UP_TO_DATE", "7.3.8-300", "7.3.8-300"),
        make_task("akmods", "drivers", "NVIDIA akmod kernel module", "UP_TO_DATE", "580.119", "580.119"),
        make_task("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", "UP_TO_DATE", "1.14.11", "1.14.11"),
        make_task("claude-desktop", "apps-rpm", "Claude Desktop (repackaged RPM)", "UP_TO_DATE", "1.1.381", "1.1.381"),
        make_task("fwupd", "drivers", "LVFS hardware firmware", "UP_TO_DATE", "0 pending", "0 pending"),
        make_task("flatpak-system", "flatpak", "Flatpak (system)", "UP_TO_DATE", "24 refs", "24 refs"),
        make_task("flatpak-user", "flatpak", "Flatpak (user)", "UP_TO_DATE", "6 refs", "6 refs"),
        make_task("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", "UP_TO_DATE", "5 checked", "5 checked"),
        make_task("needs-restarting", "system", "Reboot & service restart check", "UP_TO_DATE", "clean", "clean"),
        make_task("rustup", "runtimes", "Rustup & toolchains", "UP_TO_DATE", "1.100.1", "1.100.1"),
        make_task("cargo-deny", "runtimes", "cargo-deny", "UP_TO_DATE", "0.18.2", "0.18.2"),
        make_task("kani", "runtimes", "Kani Rust Verifier", "UP_TO_DATE", "0.66.0", "0.66.0"),
        make_task("verus", "runtimes", "Verus verifier", "UP_TO_DATE", "0.2026.12", "0.2026.12"),
        make_task("nodejs", "runtimes", "Node.js LTS & global npm", "UP_TO_DATE", "24.14.1", "24.14.1"),
        make_task("uv-python", "runtimes", "uv & managed Python", "UP_TO_DATE", "0.7.14", "0.7.14"),
        make_task("aws-cli", "clis", "AWS CLI v2", "UP_TO_DATE", "2.28.4", "2.28.4"),
        make_task("gcloud", "clis", "Google Cloud SDK", "UP_TO_DATE", "522.0.0", "522.0.0"),
        make_task("gh", "clis", "GitHub CLI (gh)", "UP_TO_DATE", "2.74.0", "2.74.0"),
        make_task("android-sdk", "clis", "Android SDK & CLI", "UP_TO_DATE", "37.0.3", "37.0.3"),
        make_task("claude", "ai-tools", "Claude Code CLI", "UP_TO_DATE", "2.1.341", "2.1.341"),
        make_task("codex", "ai-tools", "Codex CLI", "UP_TO_DATE", "0.49.0", "0.49.0"),
        make_task("agy", "ai-tools", "Antigravity CLI (agy)", "UP_TO_DATE", "2.4.1", "2.4.1"),
        make_task("antigravity-ide", "ai-tools", "Antigravity Desktop IDE", "UP_TO_DATE", "2.4.1", "2.4.1"),
        make_task("ai-memory", "ai-tools", "ai-memory", "UP_TO_DATE", "0.14.2", "0.14.2"),
        make_task("rex", "ai-tools", "Rex multiplexer", "UP_TO_DATE", "0.8.1", "0.8.1"),
        make_task("rex-rune", "ai-tools", "Rex Rune", "UP_TO_DATE", "0.8.1", "0.8.1"),
        make_task("signal", "apps-manual", "Signal Desktop (AppImage)", "UP_TO_DATE", "7.58.0", "7.58.0"),
        make_task("postman", "apps-manual", "Postman", "UP_TO_DATE", "11.42.0", "11.42.0"),
        make_task("kitty", "apps-manual", "Kitty terminal", "UP_TO_DATE", "0.42.1", "0.42.1"),
        make_task(
            "git-repos",
            "code",
            "Primary Git repositories",
            "UP_TO_DATE",
            "26 repos",
            "26/26 synced",
            notes=["All 26 Desktop/Workspace & sigtunnel repos synced with origin"],
        ),
        make_task(
            "ai-skills",
            "code",
            "Agent skills sync",
            "UP_TO_DATE",
            "35 skills",
            "3 roots synced",
            notes=["35 skills aligned across ~/.claude, ~/.codex, ~/.gemini"],
        ),
        make_task("ai-tracker", "code", "AI Tracker (CLI + GNOME ext)", "UP_TO_DATE", "v3", "v3"),
        make_task(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            "UP_TO_DATE",
            est=180 * 1024 * 1024,
            notes=["[dry-run] /var/cache/libdnf5: 180 MiB · journal <=500M"],
        ),
        make_task(
            "clean-podman",
            "cleanup-safe",
            "Podman images, containers & volumes",
            "UP_TO_DATE",
            est=0,
            notes=["Podman storage already clean"],
        ),
        make_task(
            "clean-versions",
            "cleanup-safe",
            "Superseded tool versions & staging",
            "UP_TO_DATE",
            est=0,
            notes=["Active + 1 rollback retained"],
        ),
        make_task(
            "clean-safe-caches",
            "cleanup-safe",
            "Trash, /var/tmp & safe user caches",
            "AVAILABLE",
            est=420 * 1024 * 1024,
            notes=["Chrome, Electron & Mesa shader caches: 420 MiB"],
        ),
        make_task(
            "clean-deep",
            "cleanup-deep",
            "Deep dev caches, build dirs & ephemeral worktrees",
            "UP_TO_DATE",
            est=640 * 1024 * 1024,
            notes=["3 merged worktrees & stale target/ artifacts: 640 MiB"],
        ),
    ]


def build_cleanup_tier_plan(results, podman_tiers=None):
    by_id = {r["id"]: r for r in results}
    ok_statuses = {"UP_TO_DATE", "UPDATED", "AVAILABLE", "CLEANED", "OK", "CLEAN"}
    podman_ok = "clean-podman" in by_id and by_id["clean-podman"].get("status") in ok_statuses

    def sum_non_podman(ids):
        return sum(
            int(by_id[i].get("estimated_reclaim_bytes", 0))
            for i in ids
            if i != "clean-podman" and i in by_id and by_id[i].get("status") in ok_statuses
        )

    def podman_est(tier_key):
        if not podman_ok:
            return 0
        if podman_tiers and tier_key in podman_tiers:
            return int(podman_tiers[tier_key])
        return int(by_id["clean-podman"].get("estimated_reclaim_bytes", 0))

    safe_ids = ["clean-system", "clean-podman", "clean-versions", "clean-safe-caches"]
    deep_ids = safe_ids + ["clean-deep"]
    aggr_ids = deep_ids + ["clean-aggressive"]
    aggr_scanned = "clean-aggressive" in by_id and by_id["clean-aggressive"].get("status") in ok_statuses
    safe_unscanned = [i for i in safe_ids if i not in by_id or by_id[i].get("status") not in ok_statuses]
    deep_unscanned = [i for i in deep_ids if i not in by_id or by_id[i].get("status") not in ok_statuses]
    # R15-13: Match exact production Rust `build_cleanup_tier_plan()` unscanned category labels
    # and full production `tier_scope_items()` strings so 768p E2E validates full-length production text!
    aggr_unscanned = list(deep_unscanned)
    if not aggr_scanned:
        aggr_unscanned.extend([
            "Downloads installers (>30d)",
            "Superseded kernels (keeps 2 newest incl. active + rescue)",
            "Migration scratch",
        ])
    return {
        "safe": {
            "tier": "safe",
            "task_ids": safe_ids,
            "estimated_reclaim_bytes": sum_non_podman(safe_ids) + podman_est("safe_est_bytes"),
            "unknown_size_items": 0,
            "estimate_complete": len(safe_unscanned) == 0,
            "unscanned_categories": safe_unscanned,
            "scope_items": [
                "Trash (files & info)",
                "Browser, Electron & app caches",
                "Aged /var/tmp scratch (>7d) & merged temp worktrees",
                "System DNF5 caches, systemd journal (<=500M/14d), aged system core dumps (>=7d), unused Flatpaks & TRIM",
                "Stopped/created ephemeral Podman containers, dangling layers & unused anonymous volumes",
                "Superseded Claude, AWS CLI & uv Python versions",
            ],
        },
        "deep": {
            "tier": "deep",
            "task_ids": deep_ids,
            "estimated_reclaim_bytes": sum_non_podman(deep_ids) + podman_est("deep_est_bytes"),
            "unknown_size_items": 0,
            "estimate_complete": len(deep_unscanned) == 0,
            "unscanned_categories": deep_unscanned,
            "scope_items": [
                "Everything in Safe Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp scratch & merged temp worktrees, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions)",
                "Unused CI/aged tagged Podman images & dangling layers",
                "Stale Workspace Rust target/, Cargo/Gradle caches, home/build scratch, verified clean+merged ephemeral Git worktrees & conditional root Btrfs balance",
            ],
        },
        "aggressive": {
            "tier": "aggressive",
            "task_ids": aggr_ids,
            "estimated_reclaim_bytes": sum_non_podman(aggr_ids) + podman_est("aggressive_est_bytes"),
            "unknown_size_items": 0,
            "estimate_complete": aggr_scanned and len(deep_unscanned) == 0,
            "unscanned_categories": aggr_unscanned,
            "scope_items": [
                "Everything in Safe & Deep Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp & home/build scratch, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions, dev builds, merged Git worktrees & conditional root Btrfs balance)",
                "All unused Podman images (any age; podman image prune -af; protected container images kept)",
                "Downloads installers older than 30 days (.rpm, .deb, .AppImage, .iso)",
                "Old Linux kernels (keeps 2 newest incl. active + rescue)",
                "Hidden lab-rust-migration scratch dirs (evidence preserved)",
            ],
        },
    }


def wrap_report(
    results,
    pending=None,
    reboot=False,
    disk=None,
    repos_total=26,
    repos_behind=0,
    repos_skipped=0,
    repos_failed=0,
    podman_tiers=None,
):
    now = time.time()
    counts = {}
    for r in results:
        counts[r["status"]] = counts.get(r["status"], 0) + 1
    d = disk or make_disk()
    pend = list(pending or [])
    req_ids = [r["id"] for r in results] + [p for p in pend if p not in {r["id"] for r in results}]
    rep = {
        "schema_version": 1,
        "script_version": "2.2.0",
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now)),
        "generated_at": now,
        "host": "alienware-x17-r2",
        "os_name": "Fedora Linux 45 (Workstation Edition)",
        "kernel_running": "7.3.8-300.fc45.x86_64",
        "mode": "dry-run",
        "cleanup_tier": "deep",
        "is_subset_run": False,
        "requested_task_ids": req_ids,
        "repos_total": repos_total,
        "repos_behind": repos_behind,
        "repos_skipped": repos_skipped,
        "repos_failed": repos_failed,
        "cleanup_tier_plan": build_cleanup_tier_plan(results, podman_tiers=podman_tiers),
        "pending": pend,
        "reboot_required": reboot,
        "reboot_reasons": ["Kernel 7.3.9-300.fc45 installed; running 7.3.8-300.fc45"] if reboot else [],
        "services_to_restart": [],
        "action_notices": [],
        "manual_sudo_commands": [],
        "summary_counts": counts,
        "disk_before": d,
        "disk_after": d,
        "net_root_reclaimed_bytes": 0,
        "net_boot_reclaimed_bytes": 0,
        "results": results,
    }
    if podman_tiers is not None:
        rep["podman_tier_breakdown"] = dict(podman_tiers)
    return rep


def main():
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)

    # 1. Healthy scenario
    healthy_tasks = base_tasks()
    healthy = wrap_report(healthy_tasks)
    (out / "healthy.json").write_text(json.dumps(healthy) + "\n")

    # 2. Progressive stream scenario (3 frames -> healthy)
    f0 = wrap_report([], pending=[t["id"] for t in healthy_tasks])
    mid_n = len(healthy_tasks) // 2
    f1 = wrap_report(healthy_tasks[:mid_n], pending=[t["id"] for t in healthy_tasks[mid_n:]])
    f2 = wrap_report(healthy_tasks, pending=[])
    (out / "stream.ndjson").write_text(
        "\n".join(json.dumps(x) for x in (f0, f1, f2)) + "\n"
    )

    # 3. Updates available + dirty repo + high NVMe reclaim
    upd_tasks = base_tasks()
    by_id = {t["id"]: t for t in upd_tasks}
    by_id["dnf"].update(status="AVAILABLE", before="7.3.8-300", after="7.3.9-300", notes=["3 packages incl. kernel 7.3.9"])
    by_id["claude"].update(status="AVAILABLE", before="2.1.341", after="2.1.345")
    by_id["git-repos"].update(
        status="AVAILABLE",
        before="26 repos",
        after="2 behind",
        item_count=2,
        notes=[
            "24 synced · 2 behind origin",
            "sigtunnel/infrastructure: 3 commits behind origin/dev",
            "ai-fedora-control-center: clean & synced",
        ],
    )
    by_id["clean-deep"].update(
        status="AVAILABLE",
        estimated_reclaim_bytes=int(18.4 * GIB),
        notes=["14 merged worktrees & stale target/ dirs: 18.4 GiB"],
    )
    by_id["clean-podman"].update(
        status="AVAILABLE",
        estimated_reclaim_bytes=int(6.8 * GIB),
        notes=["19 dangling layers & stale CI images: 6.8 GiB"],
    )
    # R14-12: Production-equivalent distinct per-tier Podman breakdown (Safe 1.2 GiB -> Deep 6.8 GiB -> Aggressive 10.4 GiB)
    upd_podman_tiers = {
        "safe_est_bytes": int(1.2 * GIB),
        "deep_est_bytes": int(6.8 * GIB),
        "aggressive_est_bytes": int(10.4 * GIB),
    }
    updates_rep = wrap_report(
        upd_tasks,
        disk=make_disk(used_gib=1180, total_gib=1860),
        repos_total=26,
        repos_behind=2,
        podman_tiers=upd_podman_tiers,
    )
    (out / "updates-dirty.json").write_text(json.dumps(updates_rep) + "\n")

    # 3b. R2-12: Partial skipped repos (1 updated + 3 skipped)
    partial_tasks = base_tasks()
    p_by_id = {t["id"]: t for t in partial_tasks}
    p_by_id["git-repos"].update(
        status="UPDATED",
        before="4 repos",
        after="1 updated",
        item_count=1,
        skipped_count=3,
        notes=[
            "repo-a: fast-forwarded",
            "repo-b: skipped (dirty tree)",
            "repo-c: skipped (dirty tree)",
            "repo-d: skipped (detached HEAD)",
        ],
    )
    (out / "partial-skipped-repos.json").write_text(
        json.dumps(wrap_report(partial_tasks, repos_total=4, repos_behind=0, repos_skipped=3)) + "\n"
    )

    # 3c. R2-12: Zero-byte AVAILABLE cleanup (anonymous volume, unknown size)
    zero_clean_tasks = base_tasks()
    z_by_id = {t["id"]: t for t in zero_clean_tasks}
    for cid in ("clean-system", "clean-versions", "clean-safe-caches", "clean-deep"):
        z_by_id[cid].update(status="UP_TO_DATE", estimated_reclaim_bytes=0, notes=["No cached files"])
    z_by_id["clean-podman"].update(
        status="AVAILABLE",
        estimated_reclaim_bytes=0,
        notes=["1 unused anonymous volume ready to prune"],
    )
    (out / "zero-byte-cleanup.json").write_text(json.dumps(wrap_report(zero_clean_tasks)) + "\n")

    # 4. Reboot required scenario
    reb_tasks = base_tasks()
    reb_rep = wrap_report(reb_tasks, reboot=True)
    (out / "reboot.json").write_text(json.dumps(reb_rep) + "\n")

    # 5. Failed check scenario
    fail_tasks = base_tasks()
    fail_tasks[0]["status"] = "FAILED"
    fail_tasks[0]["error"] = "dnf5 metadata mirror timeout"
    (out / "failed.json").write_text(json.dumps(wrap_report(fail_tasks)) + "\n")

    # 5b. Skipped check scenario (must say Check incomplete, never All up to date)
    skip_tasks = base_tasks()
    skip_tasks[4]["status"] = "SKIPPED"
    skip_tasks[4]["notes"] = ["Skipped (--no-sudo)"]
    (out / "skipped.json").write_text(json.dumps(wrap_report(skip_tasks)) + "\n")

    # 5c. Deferred running IDE scenario (must say Close app to update, never Reboot)
    def_tasks = base_tasks()
    for t in def_tasks:
        if t["id"] == "antigravity-ide":
            t["status"] = "DEFERRED"
            t["notes"] = ["Antigravity Desktop IDE is running; close app to update"]
    (out / "deferred-ide.json").write_text(json.dumps(wrap_report(def_tasks)) + "\n")

    # 6. Initial Alienware x17 R2 hardware + AlienFX lights + kernel speed state for fake-hw.sh
    hw_state = {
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
            {"label": "CPU (EC)", "temp_c": 59.0, "source": "alienware_wmi", "crit_c": None},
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
            "gpu_watts_live": 24.2,
            "gpu_util_pct": 12,
            "gpu_clock_mhz": 645,
            "gpu_limit_w": 125,
            "gpu_default_w": 125,
            "gpu_min_w": 1,
            "gpu_max_w": 175,
            "gpu_limit_writable": True,
            "uncapped": False,
            "cpu_uncapped": False,
            "gpu_uncapped": False,
            "gpu_limit_state": "confirmed_limited",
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
            "mem_used_mib": 16420,
            "mem_avail_mib": 47532,
            "mem_cached_mib": 28400,
            "swap_total_mib": 8192,
            "swap_used_mib": 4,
            "zram_disksize_mib": 8192,
            "zram_orig_mib": 14.0,
            "zram_compr_mib": 4.2,
            "psi_cpu_some_avg10": 0.42,
            "psi_mem_some_avg10": 0.00,
            "psi_io_some_avg10": 0.14,
            "load_avg_1m": 1.18,
            "load_avg_5m": 1.32,
            "load_avg_15m": 1.44,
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
            "power": {"profile": "balanced-performance", "cpu_pl1_w": 65, "cpu_pl2_w": 115},
            "lights": {"mode": "static", "color1": "00d4ff", "color2": "8e5cf6", "brightness": 85, "speed": 50, "keyboard_on": True, "chassis_on": True, "power_btn_on": False, "managed": True},
            "speed_optimized": False,
        },
        "conflicts": [],
    }
    (out / "hw-state.json").write_text(json.dumps(hw_state) + "\n")


if __name__ == "__main__":
    main()
