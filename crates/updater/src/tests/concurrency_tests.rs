use crate::model::{CleanupTier, CliArgs, DiskSnapshot, PodmanTierBreakdown, Status, TaskResult};
use crate::paths::HostPaths;
use crate::report::{StreamEmitter, build_report, resolve_snapshot_path};
use crate::sys::{CancelToken, HttpClient, run_bounded_pool, run_cmd, run_cmd_cancelable};
use crate::tasks::cleanup::podman::{
    PodmanInventoryKind, normalize_podman_hex_id, parse_podman_created_epoch,
    parse_podman_json_inventory, parse_podman_quiet_hex_ids, parse_podman_quiet_volume_names,
    select_podman_targets, task_cleanup_podman, validate_container_reinspect_json,
    validate_image_reinspect_json, validate_volume_reinspect_json,
};
use crate::tasks::cleanup::{
    KERNEL_RETENTION_DESC, build_cleanup_tier_plan, format_aggressive_cli_confirmation,
};
use crate::tasks::code::git::aggregate_git_repo_results;
use crate::tasks::{build_task_registry, select_tasks};
use crate::tests::{make_test_ctx, make_test_ctx_with_workers};
use clap::Parser;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[test]
fn test_bounded_worker_pool_strictly_honors_limits() {
    // AC-SPD-1: Limits 1, 2, 4 must NEVER be exceeded!
    for limit in [1usize, 2, 4] {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let items: Vec<usize> = (0..12).collect();
        let a = Arc::clone(&active);
        let p = Arc::clone(&peak);
        let results = run_bounded_pool(items, limit, None, move |&x| {
            let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
            p.fetch_max(cur, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(12));
            a.fetch_sub(1, Ordering::SeqCst);
            x * 2
        });
        assert_eq!(results.len(), 12);
        assert_eq!(results[5], 10);
        let max_seen = peak.load(Ordering::SeqCst);
        assert!(
            max_seen <= limit,
            "Bounded pool exceeded limit {limit}: peak active = {max_seen}"
        );
    }
}

#[test]
fn test_stream_emitter_coalescing_for_small_and_large_runs() {
    // AC-SPD-2: 2-task run emits exact 3 frames (verify/rust-cli-test.sh contract);
    // 25 fast tasks coalesce intermediate frames (<= 5 total) while guaranteeing Frame 0 & final frame!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, true);
    let snap = DiskSnapshot::default();

    // Small 2-task run -> exact 3 frames (pending: 2 -> 1 -> 0)
    let small_order = vec!["akmods", "needs-restarting"];
    let emitter2 = StreamEmitter::new(true, small_order.clone(), Duration::from_millis(120));
    let mut buf2: Vec<u8> = Vec::new();
    emitter2.emit_frame_zero_with(&mut buf2, None, |ord, pend| {
        build_report(
            &ctx.args,
            &ctx,
            "F",
            "h",
            "k",
            &snap,
            &snap,
            ord,
            pend,
            &small_order,
        )
    });
    for id in &small_order {
        let tr = TaskResult::new(id, "system", id, Status::UpToDate);
        emitter2.record_and_maybe_emit_with(tr, &mut buf2, None, |ord, pend| {
            build_report(
                &ctx.args,
                &ctx,
                "F",
                "h",
                "k",
                &snap,
                &snap,
                ord,
                pend,
                &small_order,
            )
        });
    }
    emitter2.emit_final_with(&mut buf2, None, |ord, pend| {
        build_report(
            &ctx.args,
            &ctx,
            "F",
            "h",
            "k",
            &snap,
            &snap,
            ord,
            pend,
            &small_order,
        )
    });
    let frames2: Vec<serde_json::Value> = String::from_utf8(buf2)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(frames2.len(), 3);
    assert_eq!(frames2[0]["pending"].as_array().unwrap().len(), 2);
    assert_eq!(frames2[1]["pending"].as_array().unwrap().len(), 1);
    assert_eq!(frames2[2]["pending"].as_array().unwrap().len(), 0);
    assert_eq!(frames2[2]["results"].as_array().unwrap().len(), 2);

    // 25 fast tasks -> coalesced (<= 5 frames) with complete Frame 0 and final frame
    let big_order: Vec<&'static str> = vec![
        "t01", "t02", "t03", "t04", "t05", "t06", "t07", "t08", "t09", "t10", "t11", "t12", "t13",
        "t14", "t15", "t16", "t17", "t18", "t19", "t20", "t21", "t22", "t23", "t24", "t25",
    ];
    let emitter25 = StreamEmitter::new(true, big_order.clone(), Duration::from_millis(120));
    let mut buf25: Vec<u8> = Vec::new();
    emitter25.emit_frame_zero_with(&mut buf25, None, |ord, pend| {
        build_report(
            &ctx.args, &ctx, "F", "h", "k", &snap, &snap, ord, pend, &big_order,
        )
    });
    for id in &big_order {
        let tr = TaskResult::new(id, "system", id, Status::UpToDate);
        emitter25.record_and_maybe_emit_with(tr, &mut buf25, None, |ord, pend| {
            build_report(
                &ctx.args, &ctx, "F", "h", "k", &snap, &snap, ord, pend, &big_order,
            )
        });
    }
    emitter25.emit_final_with(&mut buf25, None, |ord, pend| {
        build_report(
            &ctx.args, &ctx, "F", "h", "k", &snap, &snap, ord, pend, &big_order,
        )
    });
    let frames25: Vec<serde_json::Value> = String::from_utf8(buf25)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        frames25.len() >= 2 && frames25.len() <= 5,
        "Expected coalesced frames (2..=5), got {}",
        frames25.len()
    );
    assert_eq!(frames25[0]["pending"].as_array().unwrap().len(), 25);
    let last = frames25.last().unwrap();
    assert_eq!(last["pending"].as_array().unwrap().len(), 0);
    assert_eq!(last["results"].as_array().unwrap().len(), 25);
}

#[test]
fn test_cooperative_cancellation_terminates_grandchild_process_group() {
    // AC-SPD-2: Triggering CancelToken terminates & reaps entire child process group (grandchild PID gone!)
    let td = TempDir::new().unwrap();
    let pid_file = td.path().join("grandchild.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());

    let cancel = CancelToken::new();
    let cancel_bg = Arc::clone(&cancel);
    let pid_file_bg = pid_file.clone();
    let killer = thread::spawn(move || {
        // Wait until grandchild PID file is written
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(s) = fs::read_to_string(&pid_file_bg)
                && !s.trim().is_empty()
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        cancel_bg.trigger();
    });

    let t0 = Instant::now();
    let res = run_cmd_cancelable(
        &["/usr/bin/sh", "-c", &script],
        20.0,
        None,
        None,
        None,
        None,
        1.0,
        Some(&cancel),
    );
    let _ = killer.join();
    assert_eq!(res.code, 130);
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "Cancellation took too long: {:?}",
        t0.elapsed()
    );
    assert_eq!(cancel.active_pgid_count(), 0);

    let gc_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert!(!gc_pid.is_empty());
    // Wait briefly for kernel /proc cleanup after SIGKILL
    let proc_path = Path::new("/proc").join(&gc_pid);
    for _ in 0..20 {
        if !proc_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_path.exists(),
        "Orphan grandchild PID {gc_pid} survived CancelToken cancellation!"
    );
}

#[test]
fn test_process_group_timeout_kills_and_verifies_grandchild_gone() {
    let td = TempDir::new().unwrap();
    let pid_file = td.path().join("timeout-gc.pid");
    let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
    let t0 = Instant::now();
    let res = run_cmd(
        &["/usr/bin/sh", "-c", &script],
        1.2,
        None,
        None,
        None,
        None,
        1.0,
    );
    assert_eq!(res.code, 124);
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "run_cmd hung on grandchild holding pipe: {:?}",
        t0.elapsed()
    );
    let gc_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert!(!gc_pid.is_empty());
    let proc_path = Path::new("/proc").join(&gc_pid);
    for _ in 0..20 {
        if !proc_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !proc_path.exists(),
        "Orphan grandchild PID {gc_pid} survived timeout kill!"
    );
}

#[test]
fn test_default_update_uses_cleanup_none_and_subset_snapshot_isolated() {
    // AC-UI-1: Plain live `update` defaults to CleanupTier::None and runs ZERO cleanup tasks!
    let reg = build_task_registry();
    let plain_live = CliArgs::parse_from(["ai-control-updater"]);
    assert_eq!(plain_live.effective_cleanup(), CleanupTier::None);
    let sel_plain = select_tasks(&reg, &plain_live).unwrap();
    assert!(
        sel_plain.iter().all(|s| !s.is_cleanup),
        "Plain update must not select any cleanup tasks by default!"
    );

    // Read-only --check defaults to Deep so storage audit populates all 3 tiers
    let check_args = CliArgs::parse_from(["ai-control-updater", "--check"]);
    assert_eq!(check_args.effective_cleanup(), CleanupTier::Deep);

    // --cleanup-only without --cleanup defaults to Safe
    let co_args = CliArgs::parse_from(["ai-control-updater", "--cleanup-only"]);
    assert_eq!(co_args.effective_cleanup(), CleanupTier::Safe);

    // Explicit --cleanup safe selects Safe cleanup tasks
    let explicit_safe = CliArgs::parse_from(["ai-control-updater", "--cleanup", "safe"]);
    assert_eq!(explicit_safe.effective_cleanup(), CleanupTier::Safe);
    assert!(
        select_tasks(&reg, &explicit_safe)
            .unwrap()
            .iter()
            .any(|s| s.is_cleanup)
    );

    // AC-UI-3: Subset `--only` run MUST NOT overwrite full dashboard `updater-snapshot.json`!
    let td = TempDir::new().unwrap();
    let hp = HostPaths::for_home(Some(td.path().to_path_buf()));

    // R2-09: Non-dashboard runs (`--cleanup none`, plain `Update All`, `--cleanup safe`,
    // `--only`, `--skip`, `--cleanup-only`, `--no-cleanup`) MUST set `is_subset_run == true`
    // and resolve to `updater-subset-snapshot.json` so they NEVER overwrite `updater-snapshot.json`!
    assert!(plain_live.is_subset_run());
    let plain_snap = resolve_snapshot_path(&plain_live, &hp, false, false).unwrap();
    assert_eq!(
        plain_snap.file_name().unwrap().to_str().unwrap(),
        "updater-subset-snapshot.json"
    );

    let cleanup_none_live = CliArgs::parse_from(["ai-control-updater", "--cleanup", "none"]);
    assert!(cleanup_none_live.is_subset_run());
    assert_eq!(
        resolve_snapshot_path(&cleanup_none_live, &hp, false, false)
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap(),
        "updater-subset-snapshot.json"
    );

    let cleanup_none_stream = CliArgs::parse_from([
        "ai-control-updater",
        "--check",
        "--stream",
        "--cleanup",
        "none",
    ]);
    assert!(cleanup_none_stream.is_subset_run());
    assert_eq!(
        resolve_snapshot_path(&cleanup_none_stream, &hp, true, false)
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap(),
        "updater-subset-snapshot.json"
    );

    let reduced_safe_stream = CliArgs::parse_from([
        "ai-control-updater",
        "--check",
        "--stream",
        "--cleanup",
        "safe",
    ]);
    assert!(reduced_safe_stream.is_subset_run());
    assert_eq!(
        resolve_snapshot_path(&reduced_safe_stream, &hp, true, false)
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap(),
        "updater-subset-snapshot.json"
    );

    let subset_stream = CliArgs::parse_from([
        "ai-control-updater",
        "--check",
        "--stream",
        "--only",
        "akmods",
    ]);
    assert!(subset_stream.is_subset_run());
    let sub_snap = resolve_snapshot_path(&subset_stream, &hp, true, false).unwrap();
    assert_eq!(
        sub_snap.file_name().unwrap().to_str().unwrap(),
        "updater-subset-snapshot.json"
    );

    let full_stream = CliArgs::parse_from(["ai-control-updater", "--check", "--stream"]);
    assert!(!full_stream.is_subset_run());
    let full_snap = resolve_snapshot_path(&full_stream, &hp, true, false).unwrap();
    assert_eq!(
        full_snap.file_name().unwrap().to_str().unwrap(),
        "updater-snapshot.json"
    );

    // Plain --dry-run writes ZERO snapshot; cancelled run writes ZERO snapshot; --snapshot-file none writes ZERO
    assert!(resolve_snapshot_path(&check_args, &hp, false, false).is_none());
    assert!(resolve_snapshot_path(&full_stream, &hp, true, true).is_none());
    let snap_none =
        CliArgs::parse_from(["ai-control-updater", "--stream", "--snapshot-file", "none"]);
    assert!(resolve_snapshot_path(&snap_none, &hp, true, false).is_none());
}

#[test]
fn test_truthful_git_repo_aggregation_and_cleanup_tier_plan() {
    // AC-UI-2: Skipped repos must NEVER fold into UpToDate; behind repos populate item_count & RepoCounts!
    let with_skip = vec![
        (
            "repo-a".to_string(),
            Status::UpToDate,
            "main @ abc".to_string(),
            false,
        ),
        (
            "repo-b".to_string(),
            Status::Skipped,
            "untrusted transport".to_string(),
            true,
        ),
    ];
    let (tr_skip, counts_skip) = aggregate_git_repo_results(2, &with_skip, true);
    assert_eq!(tr_skip.status, Status::Skipped);
    assert_eq!(tr_skip.skipped_count, Some(1));
    assert_eq!(counts_skip.skipped, 1);

    let with_behind = vec![
        (
            "repo-a".to_string(),
            Status::Available,
            "main: 1 -> 2".to_string(),
            true,
        ),
        (
            "repo-b".to_string(),
            Status::Available,
            "dev: 3 -> 4".to_string(),
            true,
        ),
        (
            "repo-c".to_string(),
            Status::UpToDate,
            "main @ 5".to_string(),
            false,
        ),
    ];
    let (tr_beh, counts_beh) = aggregate_git_repo_results(3, &with_behind, true);
    assert_eq!(tr_beh.status, Status::Available);
    assert_eq!(tr_beh.item_count, Some(2));
    assert_eq!(counts_beh.behind, 2);

    // R2-12: 1 updated + 3 skipped -> partial completion with explicit skipped_count & repos_skipped!
    let mixed_live = vec![
        (
            "repo-1".to_string(),
            Status::Updated,
            "main: a -> b (+1)".to_string(),
            true,
        ),
        (
            "repo-2".to_string(),
            Status::Skipped,
            "dirty (2 file(s))".to_string(),
            true,
        ),
        (
            "repo-3".to_string(),
            Status::Skipped,
            "off default branch".to_string(),
            true,
        ),
        (
            "repo-4".to_string(),
            Status::Skipped,
            "untrusted local git config".to_string(),
            true,
        ),
    ];
    let (tr_mix, counts_mix) = aggregate_git_repo_results(4, &mixed_live, false);
    assert_eq!(tr_mix.status, Status::Updated);
    assert_eq!(tr_mix.item_count, Some(1));
    assert_eq!(tr_mix.skipped_count, Some(3));
    assert_eq!(tr_mix.after, "1 updated, 3 skipped");
    assert!(
        tr_mix
            .notes
            .first()
            .is_some_and(|n| n.contains("Partial completion")),
        "Expected explicit partial completion note: {:?}",
        tr_mix.notes
    );
    assert_eq!(counts_mix.updated, 1);
    assert_eq!(counts_mix.skipped, 3);

    // R2-11 + R2-12: Tier-specific Podman estimates differ across Safe, Deep, and Aggressive!
    let hex_anon = "f".repeat(64);
    let vols = vec![serde_json::json!({"Name": hex_anon, "Anonymous": true, "MountCount": 0})];
    let dangling_vols: HashSet<String> = [hex_anon].into_iter().collect();
    let dang_imgs = vec!["d00000000001".to_string()];
    let all_imgs = vec![
        serde_json::json!({"Id": "d00000000001", "Dangling": true, "Size": 100u64, "Created": 100i64}),
        serde_json::json!({"Id": "c00000000002", "Names": ["localhost/ci-local/test:1"], "Size": 250u64, "Created": 999_999_999i64}),
        serde_json::json!({"Id": "f00000000003", "Names": ["docker.io/library/alpine:3.20"], "Size": 500u64, "Created": 999_999_999i64}),
    ];
    let p_safe =
        select_podman_targets(&[], &vols, &dangling_vols, &dang_imgs, &all_imgs, 1, 500).unwrap();
    let p_deep =
        select_podman_targets(&[], &vols, &dangling_vols, &dang_imgs, &all_imgs, 2, 500).unwrap();
    let p_aggr =
        select_podman_targets(&[], &vols, &dangling_vols, &dang_imgs, &all_imgs, 3, 500).unwrap();
    assert_eq!(p_safe.est_bytes, 100);
    assert_eq!(p_deep.est_bytes, 350);
    assert_eq!(p_aggr.est_bytes, 850);
    assert_eq!(p_safe.unknown_size_items, 1);

    // Zero-byte available anonymous volume still reports item_count=1 & unknown_size_items=1!
    let p_vol_only = select_podman_targets(&[], &vols, &dangling_vols, &[], &[], 1, 500).unwrap();
    assert_eq!(p_vol_only.est_bytes, 0);
    assert_eq!(p_vol_only.item_count, 1);
    assert_eq!(p_vol_only.unknown_size_items, 1);

    let breakdown = PodmanTierBreakdown {
        safe_est_bytes: p_safe.est_bytes,
        safe_items: p_safe.item_count,
        safe_unknown_size_items: p_safe.unknown_size_items,
        deep_est_bytes: p_deep.est_bytes,
        deep_items: p_deep.item_count,
        deep_unknown_size_items: p_deep.unknown_size_items,
        aggressive_est_bytes: p_aggr.est_bytes,
        aggressive_items: p_aggr.item_count,
        aggressive_unknown_size_items: p_aggr.unknown_size_items,
    };
    let results = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::Available)
            .with_estimated(100),
        TaskResult::new("clean-podman", "cleanup-deep", "Pod", Status::Available)
            .with_estimated(350),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::Available)
            .with_estimated(300),
        TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Cache",
            Status::Available,
        )
        .with_estimated(400),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::Available)
            .with_estimated(500),
        TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggr",
            Status::Available,
        )
        .with_estimated(600),
    ];
    let plan = build_cleanup_tier_plan(&results, Some(&breakdown));
    assert_eq!(plan["safe"].estimated_reclaim_bytes, 900);
    assert_eq!(plan["deep"].estimated_reclaim_bytes, 1650);
    assert_eq!(plan["aggressive"].estimated_reclaim_bytes, 2750);
    assert_eq!(plan["safe"].unknown_size_items, 1);
    assert_eq!(plan["safe"].task_ids.len(), 4);
    assert_eq!(plan["deep"].task_ids.len(), 5);
    assert_eq!(plan["aggressive"].task_ids.len(), 6);
    assert!(
        plan["aggressive"]
            .destructive_categories
            .iter()
            .any(|s| s.contains("ALL unused tagged Podman images")),
        "Aggressive plan must disclose ALL unused tagged Podman images: {:?}",
        plan["aggressive"].destructive_categories
    );
    // R10-06: Verify exact scope alignment with GNOME UI & zero misleading `>30d` on Podman images!
    assert!(
        plan["safe"]
            .scope_items
            .iter()
            .any(|s| s.contains("Aged /var/tmp scratch (>7d) & merged temp worktrees")),
        "Safe scope_items must disclose /var/tmp scratch & merged temp worktrees: {:?}",
        plan["safe"].scope_items
    );
    assert!(
        plan["aggressive"]
            .scope_items
            .iter()
            .any(|s| s.contains("All unused Podman images (any age")),
        "Aggressive scope_items must disclose all unused Podman images (any age): {:?}",
        plan["aggressive"].scope_items
    );
    assert!(
        !plan["aggressive"]
            .scope_items
            .iter()
            .any(|s| s.contains("Podman") && s.contains(">30")),
        "Aggressive scope_items must NEVER claim >30d on Podman images: {:?}",
        plan["aggressive"].scope_items
    );
    assert!(
        plan["safe"]
            .destructive_categories
            .iter()
            .any(|s| s.contains("anonymous Podman volumes")),
        "Safe plan must disclose anonymous Podman volumes: {:?}",
        plan["safe"].destructive_categories
    );
    // R2-11 / R15-13: All 3 tiers disclose aged system core dumps (>=7d / >= 7 days). Because
    // `breakdown` includes 1 anonymous Podman volume with unknown size, mixed known+unknown tiers
    // MUST report `unknown_size_count == 1` and `estimate_complete == false`!
    for tier_name in ["safe", "deep", "aggressive"] {
        let tp = &plan[tier_name];
        assert_eq!(tp.unknown_size_count, 1);
        assert!(
            !tp.estimate_complete,
            "Mixed known bytes + unknown-size volume tier {tier_name} must report estimate_complete=false"
        );
        assert!(
            tp.unscanned_categories.is_empty(),
            "Full scan tier {tier_name} must have empty unscanned_categories: {:?}",
            tp.unscanned_categories
        );
        assert!(
            tp.scope_items
                .iter()
                .any(|s| s.to_ascii_lowercase().contains("core dumps")),
            "Tier {tier_name} scope_items must disclose aged system core dumps: {:?}",
            tp.scope_items
        );
        assert!(
            tp.destructive_categories
                .iter()
                .any(|s| s.to_ascii_lowercase().contains("core dumps")),
            "Tier {tier_name} destructive_categories must disclose aged system core dumps: {:?}",
            tp.destructive_categories
        );
    }

    // With 0 unknown-size items and all 6 tasks scanned, ALL 3 tiers report `estimate_complete == true`!
    let measured_breakdown = PodmanTierBreakdown {
        safe_est_bytes: 100,
        safe_items: 1,
        safe_unknown_size_items: 0,
        deep_est_bytes: 350,
        deep_items: 2,
        deep_unknown_size_items: 0,
        aggressive_est_bytes: 850,
        aggressive_items: 3,
        aggressive_unknown_size_items: 0,
    };
    let full_measured_plan = build_cleanup_tier_plan(&results, Some(&measured_breakdown));
    for tier_name in ["safe", "deep", "aggressive"] {
        assert_eq!(full_measured_plan[tier_name].unknown_size_count, 0);
        assert!(
            full_measured_plan[tier_name].estimate_complete,
            "Fully measured tier {tier_name} with 0 unknown items must report estimate_complete=true"
        );
    }

    // R2-11: Deep-only scan (WITHOUT `clean-aggressive`) MUST mark Aggressive `estimate_complete = false`
    // and explicitly list unscanned Aggressive categories!
    let deep_only_results: Vec<TaskResult> = results
        .into_iter()
        .filter(|r| r.id != "clean-aggressive")
        .collect();
    let deep_plan = build_cleanup_tier_plan(&deep_only_results, Some(&measured_breakdown));
    assert!(deep_plan["safe"].estimate_complete);
    assert!(deep_plan["safe"].unscanned_categories.is_empty());
    assert!(deep_plan["deep"].estimate_complete);
    assert!(deep_plan["deep"].unscanned_categories.is_empty());
    assert!(
        !deep_plan["aggressive"].estimate_complete,
        "Aggressive plan from Deep-only scan MUST set estimate_complete=false!"
    );
    let unscanned = &deep_plan["aggressive"].unscanned_categories;
    assert!(
        unscanned
            .iter()
            .any(|s| s.contains("Downloads installers (>30d)")),
        "Missing Downloads installers in unscanned_categories: {unscanned:?}"
    );
    assert!(
        unscanned.iter().any(|s| s.contains("Superseded kernels")),
        "Missing Superseded kernels in unscanned_categories: {unscanned:?}"
    );
    assert!(
        unscanned.iter().any(|s| s.contains("Migration scratch")),
        "Missing Migration scratch in unscanned_categories: {unscanned:?}"
    );
}

#[test]
fn test_r2_13_global_concurrency_budget_bounds_nested_podman_git_btrfs_and_http() {
    // R2-13: Instrument a complete mocked updater run with workers = 1, 2, 4, 16 including
    // nested 5-way Podman io_join, nested Git pool, Btrfs probe, and concurrent HTTP requests!
    for limit in [1usize, 2, 4, 16] {
        let td = TempDir::new().unwrap();
        let home = fs::canonicalize(td.path()).unwrap();
        let ctx = make_test_ctx_with_workers(&home, CleanupTier::Deep, true, limit);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let http = HttpClient::new_with_test_loopback_origin(origin.clone())
            .with_concurrency(Arc::clone(&ctx.budget), Arc::clone(&ctx.cancel));
        let stop_srv = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop_srv);
        let srv = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while stop_bg.load(Ordering::Relaxed) == 0 {
                if let Ok((mut s, _)) = listener.accept() {
                    thread::spawn(move || {
                        let mut b = [0u8; 512];
                        let _ = s.read(&mut b);
                        thread::sleep(Duration::from_millis(20));
                        let _ = s.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        );
                    });
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });

        let work_items: Vec<usize> = (0..6).collect();
        thread::scope(|s| {
            let ctx_b = &ctx;
            s.spawn(move || {
                let _ = ctx_b.run(&["/usr/bin/sleep", "0.02"], 5.0);
            });

            run_bounded_pool(work_items, limit, Some(&ctx.cancel), |&id| match id % 3 {
                0 => {
                    let _ = ctx.io_join(
                        || {
                            ctx.io_join(
                                || ctx.run(&["/usr/bin/sleep", "0.02"], 5.0),
                                || ctx.run(&["/usr/bin/sleep", "0.02"], 5.0),
                            )
                        },
                        || {
                            ctx.io_join(
                                || ctx.run(&["/usr/bin/sleep", "0.02"], 5.0),
                                || {
                                    ctx.io_join(
                                        || ctx.run(&["/usr/bin/sleep", "0.02"], 5.0),
                                        || ctx.run(&["/usr/bin/sleep", "0.02"], 5.0),
                                    )
                                },
                            )
                        },
                    );
                }
                1 => {
                    let repos: Vec<usize> = (0..4).collect();
                    let _ = run_bounded_pool(repos, limit, Some(&ctx.cancel), |_| {
                        ctx.run(&["/usr/bin/sleep", "0.02"], 5.0)
                    });
                }
                _ => {
                    let url = format!("{origin}/ping");
                    let _ =
                        ctx.io_join(|| http.get_bytes(&url, 5, 1), || http.get_bytes(&url, 5, 1));
                }
            });
        });

        stop_srv.store(1, Ordering::Relaxed);
        let _ = srv.join();

        let peak = ctx.budget.peak_concurrent();
        assert!(
            peak <= limit,
            "Global concurrency budget exceeded for --workers {limit}: peak={peak}"
        );
        if limit >= 2 {
            assert!(
                peak >= 2,
                "Expected real concurrency for --workers {limit}, got peak={peak}"
            );
        }
    }
}

#[test]
fn test_btrfs_probe_single_flight_and_cooperative_cancellation() {
    use crate::sys::{BtrfsProbe, snapshot_disk_instant};
    use std::collections::HashMap;
    let probe = Arc::new(BtrfsProbe::new());
    let base = snapshot_disk_instant();
    let empty_env: HashMap<String, String> = HashMap::new();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = Arc::clone(&probe);
        let b = base.clone();
        let e = empty_env.clone();
        handles.push(thread::spawn(move || p.get_or_probe(b, &e, None, None)));
    }
    let snaps: Vec<DiskSnapshot> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(snaps.len(), 4);
    for s in &snaps[1..] {
        assert_eq!(s.root_total_bytes, snaps[0].root_total_bytes);
        assert_eq!(s.btrfs_used_bytes, snaps[0].btrfs_used_bytes);
    }

    // R2-14: Pre-cancelled BtrfsProbe returns immediately without spawning btrfs!
    let cancel = CancelToken::new();
    cancel.trigger();
    let probe2 = BtrfsProbe::new();
    let t0 = Instant::now();
    let snap = probe2.get_or_probe(base, &empty_env, Some(&cancel), None);
    assert!(snap.btrfs_used_bytes.is_none());
    assert!(t0.elapsed() < Duration::from_millis(100));
}

#[test]
fn test_r2_13_http_permit_held_through_response_body_consumption() {
    // R2-13: Delayed-response-body local HTTP server independently measures true simultaneous
    // active body-read connections at worker limits 1, 2, 4, and 16.
    // The server writes HTTP 200 headers immediately, then sleeps 35 ms BEFORE finishing the body:
    // if `BudgetPermit` were dropped when headers arrived, multiple threads would overlap inside
    // body reads and violate `server_peak <= limit` (especially at `--workers 1`)!
    const BODY_LEN: usize = 4096;
    for limit in [1usize, 2, 4, 16] {
        let td = TempDir::new().unwrap();
        let home = fs::canonicalize(td.path()).unwrap();
        let ctx = make_test_ctx_with_workers(&home, CleanupTier::Deep, true, limit);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let http = HttpClient::new_with_test_loopback_origin(origin.clone())
            .with_concurrency(Arc::clone(&ctx.budget), Arc::clone(&ctx.cancel));

        let stop_srv = Arc::new(AtomicUsize::new(0));
        let active_body = Arc::new(AtomicUsize::new(0));
        let server_peak = Arc::new(AtomicUsize::new(0));
        let total_served = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop_srv);
        let active_bg = Arc::clone(&active_body);
        let peak_bg = Arc::clone(&server_peak);
        let served_bg = Arc::clone(&total_served);
        let srv = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut handlers = Vec::new();
            while stop_bg.load(Ordering::Relaxed) == 0 {
                if let Ok((mut s, _)) = listener.accept() {
                    let active = Arc::clone(&active_bg);
                    let peak = Arc::clone(&peak_bg);
                    let served = Arc::clone(&served_bg);
                    handlers.push(thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let mut req = [0u8; 512];
                        let _ = s.read(&mut req);
                        // Send headers + first 16 bytes immediately so `ureq::call()` returns BEFORE body finishes!
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {BODY_LEN}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(&[b'A'; 16]);
                        let _ = s.flush();

                        // Independent server-side active body-stream measurement!
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(cur, Ordering::SeqCst);
                        served.fetch_add(1, Ordering::SeqCst);

                        thread::sleep(Duration::from_millis(35));
                        let _ = s.write_all(&[b'B'; 2040]);
                        let _ = s.flush();
                        thread::sleep(Duration::from_millis(10));
                        // Decrement immediately before sending the final body chunk so the client
                        // cannot receive EOF, drop its BudgetPermit, and start the next request
                        // before this handler thread executes fetch_sub (loopback scheduler race).
                        // Active count still spans the full 45 ms mid-body window.
                        active.fetch_sub(1, Ordering::SeqCst);
                        let _ = s.write_all(&[b'C'; 2040]);
                        let _ = s.flush();
                    }));
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        // Fire more simultaneous callers than `limit` (at least 6, or 10 for limit=16) across BOTH
        // `get_bytes` AND `get_text_cached` (distinct URLs to avoid cache coalescing), plus nested
        // `ctx.io_join` mirroring Node + npm global metadata checks!
        let caller_count: usize = if limit >= 16 { 12 } else { 6 };
        thread::scope(|s| {
            for idx in 0..caller_count {
                let http_ref = &http;
                let ctx_ref = &ctx;
                let origin_ref = &origin;
                s.spawn(move || {
                    if idx % 3 == 0 {
                        // Mirror nested `ctx.io_join` of Node index + npm registry calls
                        let u1 = format!("{origin_ref}/node-{idx}");
                        let u2 = format!("{origin_ref}/npm-{idx}");
                        let (r1, r2) = ctx_ref.io_join(
                            || http_ref.get_text_cached(&u1, 10, 60),
                            || http_ref.get_bytes(&u2, 10, 1),
                        );
                        assert_eq!(r1.unwrap().len(), BODY_LEN);
                        assert_eq!(r2.unwrap().len(), BODY_LEN);
                    } else if idx % 3 == 1 {
                        let u = format!("{origin_ref}/cached-{idx}");
                        let txt = http_ref.get_text_cached(&u, 10, 60).unwrap();
                        assert_eq!(txt.len(), BODY_LEN);
                    } else {
                        let u = format!("{origin_ref}/bytes-{idx}");
                        let bytes = http_ref.get_bytes(&u, 10, 1).unwrap();
                        assert_eq!(bytes.len(), BODY_LEN);
                    }
                });
            }
        });

        stop_srv.store(1, Ordering::Relaxed);
        let _ = srv.join();

        let expected_reqs = caller_count + caller_count.div_ceil(3);
        let served = total_served.load(Ordering::SeqCst);
        let observed_server_peak = server_peak.load(Ordering::SeqCst);
        let observed_budget_peak = ctx.budget.peak_concurrent();
        assert_eq!(
            served, expected_reqs,
            "All delayed-body HTTP requests should complete for --workers {limit}"
        );
        assert!(
            observed_server_peak <= limit,
            "Independent server body-read peak exceeded --workers {limit}: server_peak={observed_server_peak}"
        );
        assert!(
            observed_budget_peak <= limit,
            "Budget peak exceeded --workers {limit}: budget_peak={observed_budget_peak}"
        );
        if limit == 1 {
            assert_eq!(
                observed_server_peak, 1,
                "Expected strictly serial body consumption at --workers 1, got server_peak={observed_server_peak}"
            );
        } else {
            assert!(
                observed_server_peak >= 2,
                "Expected real parallel body reads at --workers {limit}, got server_peak={observed_server_peak}"
            );
        }
    }
}

#[test]
fn test_r4_07_cleanup_tier_plan_marks_failed_podman_and_incomplete_tasks_unscanned() {
    // R4-07: `estimate_complete` MUST derive strictly from successful scan outcomes
    // (`UpToDate`, `Updated`, `Available`, `Cleaned`) — NEVER `Failed`, `Skipped`, `Deferred`, or missing!
    let stale_breakdown = PodmanTierBreakdown {
        safe_est_bytes: 999,
        safe_items: 2,
        safe_unknown_size_items: 1,
        deep_est_bytes: 1999,
        deep_items: 3,
        deep_unknown_size_items: 1,
        aggressive_est_bytes: 2999,
        aggressive_items: 4,
        aggressive_unknown_size_items: 1,
    };

    // Case 1: Failed `clean-podman` scan -> Safe, Deep, AND Aggressive ALL report
    // `estimate_complete == false`, list Podman `(scan failed)`, and exclude stale Podman totals!
    let failed_podman_results = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::Available)
            .with_estimated(100),
        TaskResult::new("clean-podman", "cleanup-deep", "Pod", Status::Failed)
            .with_error("podman ps failed: permission denied")
            .with_estimated(555),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::UpToDate)
            .with_estimated(300),
        TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Cache",
            Status::Available,
        )
        .with_estimated(400),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::Available)
            .with_estimated(500),
        TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggr",
            Status::Available,
        )
        .with_estimated(600),
    ];
    let plan = build_cleanup_tier_plan(&failed_podman_results, Some(&stale_breakdown));
    assert_eq!(plan["safe"].estimated_reclaim_bytes, 800);
    assert_eq!(plan["deep"].estimated_reclaim_bytes, 1300);
    assert_eq!(plan["aggressive"].estimated_reclaim_bytes, 1900);
    for tier in ["safe", "deep", "aggressive"] {
        assert!(
            !plan[tier].estimate_complete,
            "Failed clean-podman MUST mark {tier} estimate_complete=false!"
        );
        assert!(
            plan[tier]
                .unscanned_categories
                .iter()
                .any(|s| s.contains("Podman") && s.contains("scan failed")),
            "Failed clean-podman MUST appear in {tier}.unscanned_categories: {:?}",
            plan[tier].unscanned_categories
        );
    }

    // Case 2: Deferred `clean-system` -> all 3 tiers incomplete & explicitly note `(deferred)`
    let deferred_sys_results = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::Deferred)
            .with_estimated(250),
        TaskResult::new("clean-podman", "cleanup-deep", "Pod", Status::UpToDate),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::UpToDate),
        TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Cache",
            Status::UpToDate,
        ),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::UpToDate),
        TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggr",
            Status::UpToDate,
        ),
    ];
    let plan_def = build_cleanup_tier_plan(&deferred_sys_results, None);
    for tier in ["safe", "deep", "aggressive"] {
        assert!(!plan_def[tier].estimate_complete);
        assert_eq!(plan_def[tier].estimated_reclaim_bytes, 0);
        assert!(
            plan_def[tier]
                .unscanned_categories
                .iter()
                .any(|s| s.contains("core dumps") && s.contains("deferred")),
            "Deferred clean-system must appear in {tier}.unscanned_categories: {:?}",
            plan_def[tier].unscanned_categories
        );
    }

    // Case 3: Failed `clean-deep` while all 4 safe tasks succeeded -> Safe stays complete,
    // while Deep and Aggressive report incomplete with explicit failure note!
    let failed_deep_results = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::UpToDate),
        TaskResult::new("clean-podman", "cleanup-deep", "Pod", Status::UpToDate),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::UpToDate),
        TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Cache",
            Status::UpToDate,
        ),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::Failed)
            .with_error("deep scan error"),
        TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggr",
            Status::UpToDate,
        ),
    ];
    let plan_fd = build_cleanup_tier_plan(&failed_deep_results, None);
    assert!(plan_fd["safe"].estimate_complete);
    assert!(plan_fd["safe"].unscanned_categories.is_empty());
    assert!(!plan_fd["deep"].estimate_complete);
    assert!(!plan_fd["aggressive"].estimate_complete);
    assert!(
        plan_fd["deep"]
            .unscanned_categories
            .iter()
            .any(|s| s.contains("worktrees") && s.contains("scan failed"))
    );
}

#[test]
fn test_r5_07_malformed_podman_json_inventory_fails_closed_and_marks_plans_incomplete() {
    // R5-07 + R6-06: Strict command-specific JSON inventory schema validation rejects empty/whitespace
    // stdout, malformed JSON, wrong root types, and records missing required fields or having wrong
    // field types (`[{"Id":7}]`, `[{}]`, etc.), halting BEFORE planning or cleanup mutation, while
    // preserving legitimate empty `[]` and `null` inventories!
    use std::os::unix::fs::PermissionsExt;

    for kind in [
        PodmanInventoryKind::Containers,
        PodmanInventoryKind::Volumes,
        PodmanInventoryKind::Images,
    ] {
        assert!(
            parse_podman_json_inventory(kind, "inv", "null\n")
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_podman_json_inventory(kind, "inv", "[]")
                .unwrap()
                .is_empty()
        );
        for blank in ["", "   \n\t"] {
            let err = parse_podman_json_inventory(kind, "inv", blank).unwrap_err();
            assert!(
                err.contains("empty stdout"),
                "Whitespace/empty stdout {blank:?} MUST fail closed, got: {err}"
            );
        }
        for bad in [
            "{not valid json",
            "[{\"Id\":\"c1\"",
            "{\"error\":\"daemon error\"}",
            "[123]",
            "\"ok\"",
            "[{}]",
        ] {
            assert!(
                parse_podman_json_inventory(kind, "inv", bad).is_err(),
                "Malformed/empty-record input {bad:?} for {kind:?} MUST fail closed!"
            );
        }
    }

    // Command-specific required-field & canonical hex ID & nested Mounts checks (R6-06 + R7-03)
    assert_eq!(
        normalize_podman_hex_id("sha256:ABCDEF012345").as_deref(),
        Some("abcdef012345")
    );
    assert!(normalize_podman_hex_id("localhost/prod:latest").is_none());
    assert!(normalize_podman_hex_id("🔥🔥🔥id1234567890").is_none());
    assert!(normalize_podman_hex_id("short123").is_none());

    assert_eq!(
        parse_podman_json_inventory(
            PodmanInventoryKind::Containers,
            "ps",
            "[{\"Id\":\"a1b2c3d4e5f6\",\"State\":\"exited\",\"Names\":[\"a\"],\"Labels\":null,\"Mounts\":[{\"Type\":\"volume\",\"Name\":\"v1\",\"Source\":\"/src\",\"Destination\":\"/dst\",\"RW\":true}]}]"
        )
        .unwrap()
        .len(),
        1
    );
    for bad_case in [
        (PodmanInventoryKind::Images, "[{\"Id\":7}]"),
        (
            PodmanInventoryKind::Images,
            "[{\"Id\":\"localhost/prod:latest\",\"Names\":[\"localhost/ci-local/a:1\"]}]",
        ),
        (
            PodmanInventoryKind::Images,
            "[{\"Id\":\"🔥🔥🔥id1234567890\",\"Dangling\":true}]",
        ),
        (
            PodmanInventoryKind::Containers,
            "[{\"Id\":\"a1b2c3d4e5f6\",\"Names\":[123]}]",
        ),
        (
            PodmanInventoryKind::Containers,
            "[{\"Id\":\"a1b2c3d4e5f6\",\"Mounts\":[{\"Type\":123}]}]",
        ),
        (
            PodmanInventoryKind::Containers,
            "[{\"Id\":\"a1b2c3d4e5f6\",\"Mounts\":[123]}]",
        ),
        (
            PodmanInventoryKind::Volumes,
            "[{\"Name\":\"v1\",\"Anonymous\":\"yes\"}]",
        ),
        (PodmanInventoryKind::Volumes, "[{\"Name\":\"--bad-vol\"}]"),
        (
            PodmanInventoryKind::Images,
            "[{\"Id\":\"a1b2c3d4e5f6\",\"Size\":\"big\"}]",
        ),
    ] {
        assert!(
            parse_podman_json_inventory(bad_case.0, "inv", bad_case.1).is_err(),
            "Invalid schema input MUST fail closed: {bad_case:?}"
        );
    }

    // Quiet line-oriented validators reject warning text / name-like IDs / invalid volume flags
    assert!(parse_podman_quiet_hex_ids("images -q", "WARNING: corrupt\n").is_err());
    assert!(parse_podman_quiet_hex_ids("images -q", "localhost/prod:latest\n").is_err());
    assert!(parse_podman_quiet_volume_names("volume ls -q", "--bad-flag\n").is_err());
    assert_eq!(
        parse_podman_quiet_hex_ids("images -q", "sha256:0123456789ab\n").unwrap(),
        vec!["0123456789ab".to_string()]
    );

    // Direct multibyte UTF-8 ID into `select_podman_targets` MUST NOT panic (no unchecked byte slice!)
    let mb_imgs = vec![serde_json::json!({
        "Id": "🔥🔥🔥id1234567890",
        "Dangling": true,
        "Size": 100u64,
        "Created": 100i64
    })];
    let mb_plan = select_podman_targets(&[], &[], &HashSet::new(), &[], &mb_imgs, 2, 500).unwrap();
    assert_eq!(mb_plan.est_bytes, 0);
    assert!(mb_plan.deep_img_ids.is_empty());

    // End-to-end fake `podman` matrix: invalid syntax, whitespace-only stdout, `[{"Id":7}]`, `[{}]`,
    // name-like image ID, multibyte UTF-8 ID, malformed nested Mounts, malformed quiet `images -q`,
    // and malformed live `container inspect` reinspection — proving ZERO cleanup mutations occur
    // and Safe/Deep/Aggressive plans ALL report `estimate_complete == false`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let mutation_canary = td.path().join("podman-mutated");

    for (case_name, ps_out, vol_out, img_out, dang_img_q, insp_out, err_needle) in [
        (
            "malformed-ps",
            "{not valid json",
            "[]",
            "[]",
            "",
            "",
            "podman ps",
        ),
        ("whitespace-ps", "   ", "[]", "[]", "", "", "empty stdout"),
        (
            "wrong-id-type-img",
            "[]",
            "[]",
            "[{\"Id\":7}]",
            "",
            "",
            "podman images -a",
        ),
        (
            "name-like-img-id",
            "[]",
            "[]",
            "[{\"Id\":\"localhost/prod:latest\",\"Names\":[\"localhost/ci-local/a:1\"]}]",
            "",
            "",
            "canonical hex Id",
        ),
        (
            "multibyte-img-id",
            "[]",
            "[]",
            "[{\"Id\":\"🔥🔥🔥id1234567890\",\"Dangling\":true}]",
            "",
            "",
            "canonical hex Id",
        ),
        (
            "malformed-mounts",
            "[{\"Id\":\"a1b2c3d4e5f6\",\"State\":\"exited\",\"Mounts\":[{\"Type\":123}]}]",
            "[]",
            "[]",
            "",
            "",
            "Mounts[0].Type",
        ),
        (
            "missing-name-vol",
            "[]",
            "[{}]",
            "[]",
            "",
            "",
            "podman volume ls",
        ),
        (
            "wrong-root-img",
            "[]",
            "[]",
            "{\"error\":\"corrupt\"}",
            "",
            "",
            "podman images -a",
        ),
        (
            "malformed-quiet-img",
            "[]",
            "[]",
            "[]",
            "WARNING: corrupt",
            "",
            "malformed quiet ID",
        ),
        (
            "malformed-reinspect",
            "[{\"Id\":\"a1b2c3d4e5f6\",\"State\":\"exited\",\"Names\":[\"ephem-1\"],\"Labels\":{\"ai-control.ephemeral\":\"true\"}}]",
            "[]",
            "[{\"Id\":\"b1b2c3d4e5f6\",\"Dangling\":true,\"Size\":1024}]",
            "b1b2c3d4e5f6",
            "a1b2c3d4e5f6\ttruncated-line",
            "podman container inspect",
        ),
    ] {
        let script = td.path().join(format!("fake-podman-{case_name}.sh"));
        let body = format!(
            "#!/usr/bin/sh\ncase \"$1\" in\n  rm|rmi|image|builder)\n    echo MUTATED > '{}'\n    exit 0\n    ;;\n  container)\n    if [ \"$2\" = \"inspect\" ]; then\n      printf '%s\\n' '{}'\n    fi\n    exit 0\n    ;;\n  ps)\n    printf '%s\\n' '{}'\n    exit 0\n    ;;\n  volume)\n    if [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"rm\" ]; then\n      echo MUTATED > '{}'\n    fi\n    exit 0\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    elif [ -n '{}' ]; then\n      printf '%s\\n' '{}'\n    fi\n    exit 0\n    ;;\nesac\nexit 0\n",
            mutation_canary.display(),
            insp_out,
            ps_out,
            vol_out,
            mutation_canary.display(),
            img_out,
            dang_img_q,
            dang_img_q,
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        // Run in LIVE mode (`dry_run = false`) to prove ZERO mutations occur on bad inventory/reinspect!
        let mut ctx = make_test_ctx(&home, CleanupTier::Deep, false);
        ctx.set_test_podman_bin(script);
        let pod_res = task_cleanup_podman(&ctx);
        assert_eq!(
            pod_res.status,
            Status::Failed,
            "Case {case_name}: invalid Podman output MUST return Status::Failed, never UpToDate: {pod_res:?}"
        );
        assert!(
            pod_res
                .error
                .as_deref()
                .is_some_and(|e| e.contains(err_needle)),
            "Case {case_name}: expected error containing {err_needle:?}, got: {pod_res:?}"
        );
        if case_name != "malformed-reinspect" {
            assert!(
                ctx.podman_tier_breakdown().is_none(),
                "Case {case_name}: invalid Podman scan MUST NOT populate podman_tier_breakdown!"
            );
        }
        assert!(
            !mutation_canary.exists(),
            "Case {case_name}: invalid Podman inventory/reinspect MUST NOT proceed to cleanup mutation!"
        );

        let results = vec![
            TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::UpToDate),
            pod_res,
            TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::UpToDate),
            TaskResult::new(
                "clean-safe-caches",
                "cleanup-safe",
                "Cache",
                Status::UpToDate,
            ),
            TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::UpToDate),
            TaskResult::new(
                "clean-aggressive",
                "cleanup-aggressive",
                "Aggr",
                Status::UpToDate,
            ),
        ];
        let plan = build_cleanup_tier_plan(&results, ctx.podman_tier_breakdown().as_ref());
        for tier in ["safe", "deep", "aggressive"] {
            assert!(
                !plan[tier].estimate_complete,
                "Case {case_name}: invalid Podman scan MUST mark {tier} estimate_complete=false!"
            );
            assert!(
                plan[tier]
                    .unscanned_categories
                    .iter()
                    .any(|s| s.contains("Podman") && s.contains("scan failed")),
                "Case {case_name}: invalid Podman scan MUST list Podman in {tier}.unscanned_categories: {:?}",
                plan[tier].unscanned_categories
            );
        }
    }

    // Legitimate empty `[]` / `null` inventories MUST still succeed cleanly as 0-item UpToDate!
    let fake_podman_empty = td.path().join("fake-podman-valid-empty.sh");
    fs::write(
        &fake_podman_empty,
        "#!/usr/bin/sh\ncase \"$1\" in\n  ps) printf '[]\\n' ;;\n  volume) [ \"$3\" = \"--format\" ] && printf 'null\\n' ;;\n  images) [ \"$3\" = \"--format\" ] && printf '[]\\n' ;;\nesac\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_podman_empty, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_ok = make_test_ctx(&home, CleanupTier::Deep, true);
    ctx_ok.set_test_podman_bin(fake_podman_empty);
    let ok_res = task_cleanup_podman(&ctx_ok);
    assert_eq!(
        ok_res.status,
        Status::UpToDate,
        "Legitimate empty []/null Podman inventories must succeed as UpToDate: {ok_res:?}"
    );
    assert!(ctx_ok.podman_tier_breakdown().is_some());
}

#[test]
fn test_r8_02_deep_clean_preserves_fresh_tagged_images_and_enforces_exact_reinspect() {
    // R8-02:
    // 1. Deep Clean NEVER invokes `builder prune`, `buildx prune`, or `image prune -af`, and NEVER
    //    deletes fresh non-CI tagged release images!
    // 2. Container reinspection enforces exact 1-to-1 unique coverage (rejecting incomplete `[A]`,
    //    duplicate `[A, A]`, invalid container names, and malformed `Mounts`) with ZERO mutations.
    // 3. Volume reinspection reconfirms BOTH live dangling status AND `Anonymous == true` (plus
    //    exact unique coverage & `MountCount == 0`) with ZERO mutations on mismatch!
    use std::os::unix::fs::PermissionsExt;

    let cid_a = "a1b2c3d4e5f6";
    let cid_b = "b1b2c3d4e5f6";
    let ci_img = "c1b2c3d4e5f6";
    let fresh_img = "f1b2c3d4e5f6";
    let dang_img = "d1b2c3d4e5f6";
    let anon_vol = "a".repeat(64);
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // Unit tests for exact 1-to-1 container reinspection bijection + valid names + valid Mounts
    let row_a = serde_json::json!({
        "Id": cid_a,
        "Name": "/ephem-a",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": []
    });
    let row_b = serde_json::json!({
        "Id": cid_b,
        "Name": "/ephem-b",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": []
    });
    let req_ab = vec![cid_a.to_string(), cid_b.to_string()];
    assert_eq!(
        validate_container_reinspect_json(&serde_json::json!([row_a, row_b]).to_string(), &req_ab)
            .unwrap(),
        req_ab
    );
    assert!(
        validate_container_reinspect_json(&serde_json::json!([row_a]).to_string(), &req_ab)
            .unwrap_err()
            .contains("count mismatch")
    );
    assert!(
        validate_container_reinspect_json(&serde_json::json!([row_a, row_a]).to_string(), &req_ab)
            .unwrap_err()
            .contains("duplicate container ID")
    );
    let bad_name_row = serde_json::json!({
        "Id": cid_a,
        "Name": "--bad name",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": []
    });
    assert!(
        validate_container_reinspect_json(
            &serde_json::json!([bad_name_row]).to_string(),
            &[cid_a.to_string()]
        )
        .unwrap_err()
        .contains("invalid container Name")
    );
    let bad_mount_row = serde_json::json!({
        "Id": cid_a,
        "Name": "/ephem-a",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": [{"Type": 99}]
    });
    assert!(
        validate_container_reinspect_json(
            &serde_json::json!([bad_mount_row]).to_string(),
            &[cid_a.to_string()]
        )
        .unwrap_err()
        .contains("Mounts")
    );

    // Unit tests for exact 1-to-1 image reinspection bijection + live RepoTags/Created check (R8-02/R9-03)
    let age_cutoff = now_s - 7 * 86400;
    let empty_prot: HashSet<String> = HashSet::new();
    let img_row = serde_json::json!({
        "Id": ci_img,
        "RepoTags": ["localhost/ci-local/test:1"],
        "Created": now_s
    });
    assert_eq!(
        validate_image_reinspect_json(
            &serde_json::json!([img_row]).to_string(),
            &[ci_img.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap(),
        vec![ci_img.to_string()]
    );
    assert!(
        validate_image_reinspect_json(
            &serde_json::json!([img_row, img_row]).to_string(),
            &[ci_img.to_string(), fresh_img.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap_err()
        .contains("duplicate image ID")
    );

    // Unit tests for renewed volume dangling + Anonymous == true + uniqueness validation
    let vol_ok = serde_json::json!({"Name": anon_vol, "Anonymous": true, "MountCount": 0});
    let vol_false = serde_json::json!({"Name": anon_vol, "Anonymous": false, "MountCount": 0});
    let vol_missing_anon = serde_json::json!({"Name": anon_vol, "MountCount": 0});
    let vol_mounted = serde_json::json!({"Name": anon_vol, "Anonymous": true, "MountCount": 1});
    assert_eq!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_ok]).to_string(),
            std::slice::from_ref(&anon_vol)
        )
        .unwrap(),
        vec![anon_vol.clone()]
    );
    assert!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_false]).to_string(),
            std::slice::from_ref(&anon_vol)
        )
        .unwrap_err()
        .contains("Anonymous == true")
    );
    assert!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_missing_anon]).to_string(),
            std::slice::from_ref(&anon_vol)
        )
        .unwrap_err()
        .contains("Anonymous == true")
    );
    assert!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_ok, vol_ok]).to_string(),
            std::slice::from_ref(&anon_vol)
        )
        .unwrap_err()
        .contains("duplicate volume Name")
    );
    assert!(
        validate_volume_reinspect_json("[]", std::slice::from_ref(&anon_vol))
            .unwrap_err()
            .contains("missing from live dangling list")
    );
    assert!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_mounted]).to_string(),
            std::slice::from_ref(&anon_vol)
        )
        .unwrap_err()
        .contains("MountCount")
    );

    // End-to-end LIVE Deep Clean recording test: verify ZERO `builder`/`buildx`/`image prune -a`
    // calls and fresh tagged release image `fresh_img` is NEVER touched!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let call_log = td.path().join("podman-deep-calls.log");
    let fake_deep = td.path().join("fake-podman-deep.sh");

    let ps_json = serde_json::json!([{
        "Id": cid_a,
        "Names": ["ephem-a"],
        "State": "exited",
        "ImageID": ci_img,
        "Labels": {"ai-control.ephemeral": "true"}
    }])
    .to_string();
    let vol_json = serde_json::json!([vol_ok]).to_string();
    let imgs_json = serde_json::json!([
        {"Id": dang_img, "Dangling": true, "Size": 100u64, "Created": now_s},
        {"Id": ci_img, "Names": ["localhost/ci-local/test:1"], "Size": 200u64, "Created": now_s},
        {"Id": fresh_img, "Names": ["localhost/myapp:release-2026"], "Size": 500u64, "Created": now_s},
    ])
    .to_string();
    let ci_inspect_json = serde_json::json!([row_a]).to_string();
    let img_inspect_json = serde_json::json!([img_row]).to_string();
    let dang_inspect_json = serde_json::json!([{
        "Id": dang_img,
        "RepoTags": [],
        "Dangling": true,
        "Created": now_s
    }])
    .to_string();

    fs::write(
        &fake_deep,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  ps)\n    printf '%s\\n' '{}'\n    ;;\n  volume)\n    if [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ] && [ \"$5\" = \"--format\" ] && [ \"$6\" = \"json\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ]; then\n      printf '%s\\n' '{}'\n    fi\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    else\n      printf '%s\\n' '{}'\n    fi\n    ;;\n  container)\n    [ \"$2\" = \"inspect\" ] && printf '%s\\n' '{}'\n    ;;\n  image)\n    if [ \"$2\" = \"inspect\" ]; then\n      case \"$*\" in\n        *{dang_img}*) printf '%s\\n' '{}' ;;\n        *) printf '%s\\n' '{}' ;;\n      esac\n    fi\n    ;;\nesac\nexit 0\n",
            call_log.display(),
            ps_json,
            vol_json,
            vol_json,
            anon_vol,
            imgs_json,
            dang_img,
            ci_inspect_json,
            dang_inspect_json,
            img_inspect_json
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_deep, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_deep = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx_deep.set_test_podman_bin(fake_deep);
    let deep_res = task_cleanup_podman(&ctx_deep);
    assert_eq!(
        deep_res.status,
        Status::Cleaned,
        "Valid Deep Clean should succeed cleanly: {deep_res:?}"
    );
    let calls = fs::read_to_string(&call_log).unwrap();
    assert!(
        calls.contains(&format!("rm -- {cid_a}")),
        "Missing rm: {calls}"
    );
    assert!(
        calls.contains(&format!("rmi --no-prune -- {dang_img}")),
        "Missing ID-bound dangling rmi --no-prune (R18-10/R19-03): {calls}"
    );
    assert!(
        calls.contains(&format!("rmi --no-prune -- {ci_img}")),
        "Missing rmi --no-prune (R19-03): {calls}"
    );
    assert!(
        !calls.contains("image prune"),
        "R18-10: Deep Clean MUST NEVER invoke unpinned `image prune`: {calls}"
    );
    assert!(
        calls.contains(&format!("volume rm -- {anon_vol}")),
        "Missing volume rm: {calls}"
    );
    assert!(
        !calls.contains("builder") && !calls.contains("buildx"),
        "Deep Clean MUST NEVER invoke podman builder/buildx prune: {calls}"
    );
    assert!(
        !calls.contains("image prune -a") && !calls.contains("image prune -af"),
        "Deep Clean MUST NEVER invoke broad image prune -a/-af: {calls}"
    );
    assert!(
        !calls.contains(fresh_img),
        "Deep Clean MUST NEVER target fresh non-CI tagged release image {fresh_img}: {calls}"
    );

    // End-to-end LIVE abort tests: incomplete `[A]`, duplicate `[A, A]`, and non-anonymous volume recheck!
    let mut_canary = td.path().join("r8-02-mutated");
    let two_containers_ps = serde_json::json!([
        {"Id": cid_a, "Names": ["ephem-a"], "State": "exited", "Labels": {"ai-control.ephemeral": "true"}},
        {"Id": cid_b, "Names": ["ephem-b"], "State": "exited", "Labels": {"ai-control.ephemeral": "true"}}
    ])
    .to_string();

    for (name, ps_s, vol_ls_s, vol_recheck_s, ci_s, expected_err) in [
        (
            "incomplete-container-inspect",
            two_containers_ps.clone(),
            "[]".to_string(),
            "[]".to_string(),
            serde_json::json!([row_a]).to_string(),
            "count mismatch",
        ),
        (
            "duplicate-container-inspect",
            two_containers_ps,
            "[]".to_string(),
            "[]".to_string(),
            serde_json::json!([row_a, row_a]).to_string(),
            "duplicate container ID",
        ),
        (
            "volume-recheck-anonymous-false",
            "[]".to_string(),
            serde_json::json!([vol_ok]).to_string(),
            serde_json::json!([vol_false]).to_string(),
            "[]".to_string(),
            "Anonymous == true",
        ),
        (
            "volume-recheck-anonymous-missing",
            "[]".to_string(),
            serde_json::json!([vol_ok]).to_string(),
            serde_json::json!([vol_missing_anon]).to_string(),
            "[]".to_string(),
            "Anonymous == true",
        ),
    ] {
        let script = td.path().join(format!("fake-podman-r8-{name}.sh"));
        fs::write(
            &script,
            format!(
                "#!/usr/bin/sh\ncase \"$1\" in\n  rm|rmi|builder|buildx)\n    echo MUTATED > '{}'\n    exit 0\n    ;;\n  image)\n    if [ \"$2\" = \"prune\" ]; then echo MUTATED > '{}'; fi\n    exit 0\n    ;;\n  ps)\n    printf '%s\\n' '{}'\n    ;;\n  volume)\n    if [ \"$2\" = \"rm\" ]; then\n      echo MUTATED > '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ] && [ \"$5\" = \"--format\" ] && [ \"$6\" = \"json\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ]; then\n      printf '%s\\n' '{}'\n    fi\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then printf '[]\\n'; fi\n    ;;\n  container)\n    [ \"$2\" = \"inspect\" ] && printf '%s\\n' '{}'\n    ;;\nesac\nexit 0\n",
                mut_canary.display(),
                mut_canary.display(),
                ps_s,
                mut_canary.display(),
                vol_ls_s,
                vol_recheck_s,
                anon_vol,
                ci_s
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut ctx_bad = make_test_ctx(&home, CleanupTier::Deep, false);
        ctx_bad.set_test_podman_bin(script);
        let res = task_cleanup_podman(&ctx_bad);
        assert_eq!(
            res.status,
            Status::Failed,
            "Case {name}: MUST abort with Status::Failed: {res:?}"
        );
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.contains(expected_err)),
            "Case {name}: expected {expected_err:?} in error, got: {res:?}"
        );
        assert!(
            !mut_canary.exists(),
            "Case {name}: MUST perform ZERO destructive Podman commands before aborting!"
        );
    }
}

#[test]
fn test_r9_03_r9_05_r9_06_podman_retag_missing_mountcount_and_rmi_failure() {
    // R9-03: Deep Clean MUST reevaluate live `RepoTags` AND `Created` right before `podman rmi`,
    //        aborting with Status::Failed and 0 mutations on same-ID retagging or missing metadata.
    // R9-05: Missing `MountCount` on anonymous dangling volumes MUST NOT default to 0 (both discovery
    //        and live reinspection require affirmative `MountCount == Some(0)`).
    // R9-06: Non-zero `podman rmi` MUST NOT be masked as `Status::Cleaned` by a succeeding follow-up
    //        `podman image prune -f`; it MUST return `Status::Failed` and never count failed removals.
    use std::os::unix::fs::PermissionsExt;

    let img_id = "a1b2c3d4e5f6";
    let anon_vol = "b".repeat(64);
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let age_cutoff = now_s - 7 * 86400;
    let empty_prot: HashSet<String> = HashSet::new();

    // --- R9-03 unit tests: Created parsing + live RepoTags/Created reevaluation ---
    assert_eq!(
        parse_podman_created_epoch(&serde_json::json!(now_s)),
        Some(now_s)
    );
    assert!(
        parse_podman_created_epoch(&serde_json::json!("2026-12-12T13:57:31.014031634Z")).is_some()
    );
    assert!(parse_podman_created_epoch(&serde_json::json!("2026-12-12T06:57:31-07:00")).is_some());
    assert!(parse_podman_created_epoch(&serde_json::json!(0)).is_none());
    assert!(parse_podman_created_epoch(&serde_json::json!(-5)).is_none());
    assert!(parse_podman_created_epoch(&serde_json::json!("not-a-date")).is_none());
    assert!(parse_podman_created_epoch(&serde_json::json!(null)).is_none());

    // Fresh image retagged to release tag `myapp:v1.0.0` -> REJECTED!
    let retagged_row = serde_json::json!({
        "Id": img_id,
        "RepoTags": ["myapp:v1.0.0"],
        "Created": now_s
    });
    assert!(
        validate_image_reinspect_json(
            &serde_json::json!([retagged_row]).to_string(),
            &[img_id.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap_err()
        .contains("no longer Deep-Clean eligible")
    );

    // Fresh image carrying BOTH a CI tag AND a protected release tag -> REJECTED!
    let mixed_tag_row = serde_json::json!({
        "Id": img_id,
        "RepoTags": ["localhost/ci-local/temp:latest", "myapp:v1.0.0"],
        "Created": now_s
    });
    assert!(
        validate_image_reinspect_json(
            &serde_json::json!([mixed_tag_row]).to_string(),
            &[img_id.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap_err()
        .contains("no longer Deep-Clean eligible")
    );

    // Protected container image -> REJECTED even with CI tag!
    let mut prot = HashSet::new();
    prot.insert(img_id.to_string());
    let ci_row = serde_json::json!({
        "Id": img_id,
        "RepoTags": ["localhost/ci-local/temp:latest"],
        "Created": now_s
    });
    assert!(
        validate_image_reinspect_json(
            &serde_json::json!([ci_row]).to_string(),
            &[img_id.to_string()],
            age_cutoff,
            &prot,
        )
        .unwrap_err()
        .contains("protected by a container")
    );

    // Missing Created / unparseable Created / missing RepoTags / empty RepoTags -> ALL REJECTED!
    for (bad_row, needle) in [
        (
            serde_json::json!({"Id": img_id, "RepoTags": ["localhost/ci-local/temp:latest"]}),
            "Created",
        ),
        (
            serde_json::json!({"Id": img_id, "RepoTags": ["localhost/ci-local/temp:latest"], "Created": "garbage"}),
            "Created",
        ),
        (
            serde_json::json!({"Id": img_id, "Created": now_s}),
            "RepoTags",
        ),
        (
            serde_json::json!({"Id": img_id, "RepoTags": [], "Created": now_s}),
            "RepoTags",
        ),
    ] {
        let err = validate_image_reinspect_json(
            &serde_json::json!([bad_row]).to_string(),
            &[img_id.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap_err();
        assert!(
            err.contains(needle),
            "Expected error containing {needle:?}, got: {err}"
        );
    }

    // Stale aged non-CI image (`Created < age_cutoff`) -> ACCEPTED cleanly!
    let aged_row = serde_json::json!({
        "Id": img_id,
        "RepoTags": ["myapp:v0.1.0"],
        "Created": "2020-01-01T00:00:00Z"
    });
    assert_eq!(
        validate_image_reinspect_json(
            &serde_json::json!([aged_row]).to_string(),
            &[img_id.to_string()],
            age_cutoff,
            &empty_prot,
        )
        .unwrap(),
        vec![img_id.to_string()]
    );

    // --- R9-05 unit tests: omitted MountCount MUST NOT default to 0 ---
    let vol_missing_mc = serde_json::json!({"Name": anon_vol, "Anonymous": true});
    let mut dang_vols = HashSet::new();
    dang_vols.insert(anon_vol.clone());
    let plan_no_mc = select_podman_targets(
        &[],
        std::slice::from_ref(&vol_missing_mc),
        &dang_vols,
        &[],
        &[],
        2,
        age_cutoff,
    )
    .unwrap();
    assert!(
        plan_no_mc.anon_dangling_vols.is_empty(),
        "Volume omitting MountCount MUST NOT be selected by discovery!"
    );
    assert!(
        validate_volume_reinspect_json(
            &serde_json::json!([vol_missing_mc]).to_string(),
            std::slice::from_ref(&anon_vol),
        )
        .unwrap_err()
        .contains("MountCount == 0")
    );

    // --- End-to-end LIVE Deep Clean tests for R9-03 & R9-05: abort with ZERO mutations ---
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let mut_canary = td.path().join("r9-mutated");
    let imgs_ci_json = serde_json::json!([{
        "Id": img_id,
        "Names": ["localhost/ci-local/temp:latest"],
        "Size": 4096u64,
        "Created": now_s
    }])
    .to_string();
    let vol_with_mc_json = serde_json::json!([{
        "Name": anon_vol,
        "Anonymous": true,
        "MountCount": 0
    }])
    .to_string();
    let vol_no_mc_json = serde_json::json!([{
        "Name": anon_vol,
        "Anonymous": true
    }])
    .to_string();

    for (name, imgs_ls, img_insp, vol_ls, vol_recheck, expected_err) in [
        (
            "same-id-retagged-to-release",
            imgs_ci_json.clone(),
            serde_json::json!([{
                "Id": img_id,
                "RepoTags": ["myapp:v1.0.0"],
                "Created": "2099-01-01T00:00:00Z"
            }])
            .to_string(),
            "[]".to_string(),
            "[]".to_string(),
            "no longer Deep-Clean eligible",
        ),
        (
            "image-inspect-missing-created",
            imgs_ci_json.clone(),
            serde_json::json!([{
                "Id": img_id,
                "RepoTags": ["localhost/ci-local/temp:latest"]
            }])
            .to_string(),
            "[]".to_string(),
            "[]".to_string(),
            "Created",
        ),
        (
            "image-inspect-missing-repotags",
            imgs_ci_json.clone(),
            serde_json::json!([{
                "Id": img_id,
                "Created": "2099-01-01T00:00:00Z"
            }])
            .to_string(),
            "[]".to_string(),
            "[]".to_string(),
            "RepoTags",
        ),
        (
            "volume-recheck-omits-mountcount",
            "[]".to_string(),
            "[]".to_string(),
            vol_with_mc_json,
            vol_no_mc_json,
            "MountCount == 0",
        ),
    ] {
        let script = td.path().join(format!("fake-podman-r9-{name}.sh"));
        fs::write(
            &script,
            format!(
                "#!/usr/bin/sh\ncase \"$1\" in\n  rm|rmi|builder|buildx)\n    echo MUTATED > '{}'\n    exit 0\n    ;;\n  ps)\n    printf '[]\\n'\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then printf '%s\\n' '{}'; fi\n    ;;\n  image)\n    if [ \"$2\" = \"inspect\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"prune\" ]; then\n      echo MUTATED > '{}'\n    fi\n    ;;\n  volume)\n    if [ \"$2\" = \"rm\" ]; then\n      echo MUTATED > '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ] && [ \"$5\" = \"--format\" ] && [ \"$6\" = \"json\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"ls\" ] && [ \"$3\" = \"--filter\" ]; then\n      printf '%s\\n' '{}'\n    fi\n    ;;\nesac\nexit 0\n",
                mut_canary.display(),
                imgs_ls,
                img_insp,
                mut_canary.display(),
                mut_canary.display(),
                vol_ls,
                vol_recheck,
                anon_vol,
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut ctx_bad = make_test_ctx(&home, CleanupTier::Deep, false);
        ctx_bad.set_test_podman_bin(script);
        let res = task_cleanup_podman(&ctx_bad);
        assert_eq!(
            res.status,
            Status::Failed,
            "Case {name}: MUST return Status::Failed: {res:?}"
        );
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.contains(expected_err)),
            "Case {name}: expected {expected_err:?} in error, got: {res:?}"
        );
        assert!(
            !mut_canary.exists(),
            "Case {name}: MUST perform ZERO destructive Podman calls!"
        );
    }

    // --- R9-06 end-to-end LIVE test: failed `podman rmi` MUST NOT be masked by `image prune -f` ---
    let rmi_fail_log = td.path().join("r9-06-calls.log");
    let rmi_fail_script = td.path().join("fake-podman-r9-06-rmi-fail.sh");
    let valid_ci_insp = serde_json::json!([{
        "Id": img_id,
        "RepoTags": ["localhost/ci-local/temp:latest"],
        "Created": "2026-12-12T13:57:31Z"
    }])
    .to_string();
    fs::write(
        &rmi_fail_script,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  ps)\n    printf '[]\\n'\n    ;;\n  volume)\n    if [ \"$3\" = \"--format\" ]; then printf '[]\\n'; fi\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then printf '%s\\n' '{}'; fi\n    ;;\n  image)\n    if [ \"$2\" = \"inspect\" ]; then\n      printf '%s\\n' '{}'\n    elif [ \"$2\" = \"prune\" ]; then\n      exit 0\n    fi\n    ;;\n  rmi)\n    printf 'Error: image %s is in use by a container\\n' '{}' >&2\n    exit 1\n    ;;\nesac\nexit 0\n",
            rmi_fail_log.display(),
            imgs_ci_json,
            valid_ci_insp,
            img_id,
        ),
    )
    .unwrap();
    fs::set_permissions(&rmi_fail_script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_fail = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx_fail.set_test_podman_bin(rmi_fail_script);
    let rmi_res = task_cleanup_podman(&ctx_fail);
    assert_eq!(
        rmi_res.status,
        Status::Failed,
        "R9-06: failed `podman rmi` MUST return Status::Failed even when follow-up `image prune -f` exits 0: {rmi_res:?}"
    );
    assert!(
        rmi_res
            .error
            .as_deref()
            .is_some_and(|e| e.contains("podman rmi failed") && e.contains("in use")),
        "R9-06: expected aggregated podman rmi error, got: {rmi_res:?}"
    );
    assert!(
        !rmi_res.notes.iter().any(|n| n.contains("removed")),
        "R9-06: failed rmi MUST NOT falsely claim removed images in notes: {:?}",
        rmi_res.notes
    );
    let logged = fs::read_to_string(&rmi_fail_log).unwrap();
    assert!(logged.contains(&format!("rmi --no-prune -- {img_id}")));
    assert!(
        !logged.contains("image prune"),
        "R18-10: Deep Clean MUST NOT invoke unpinned follow-up `image prune -f`: {logged}"
    );
}

#[test]
fn test_r10_03_podman_rmi_chunk0_reinspect_aborts_after_intervening_mutations() {
    // R10-03: Even chunk 0 MUST re-run live `podman image inspect` + `validate_image_reinspect_json`
    // immediately before `podman rmi` AFTER intervening container removal / dangling-image prune!
    use std::os::unix::fs::PermissionsExt;

    let cid_a = "a1b2c3d4e5f6";
    let dang_img = "d1b2c3d4e5f6";
    let target_img = "c1b2c3d4e5f6";
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let call_log = td.path().join("r10-03-calls.log");
    let insp_counter = td.path().join("r10-03-img-insp-count");
    let script = td.path().join("fake-podman-r10-03.sh");

    let ps_json = serde_json::json!([{
        "Id": cid_a,
        "Names": ["ephem-a"],
        "State": "exited",
        "Labels": {"ai-control.ephemeral": "true"}
    }])
    .to_string();
    let container_insp_json = serde_json::json!([{
        "Id": cid_a,
        "Name": "/ephem-a",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": []
    }])
    .to_string();
    let imgs_ls_json = serde_json::json!([
        {"Id": dang_img, "Dangling": true, "Size": 100u64, "Created": now_s},
        {"Id": target_img, "Names": ["localhost/ci-local/temp:latest"], "Size": 4096u64, "Created": now_s},
    ])
    .to_string();
    let dang_insp_json = serde_json::json!([{
        "Id": dang_img,
        "RepoTags": [],
        "Dangling": true,
        "Created": now_s
    }])
    .to_string();
    let img_insp_preflight = serde_json::json!([{
        "Id": target_img,
        "RepoTags": ["localhost/ci-local/temp:latest"],
        "Created": "2026-12-12T13:57:31Z"
    }])
    .to_string();
    let img_insp_retagged = serde_json::json!([{
        "Id": target_img,
        "RepoTags": ["myapp:v1.0.0"],
        "Created": "2099-01-01T00:00:00Z"
    }])
    .to_string();

    fs::write(
        &script,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  ps)\n    printf '%s\\n' '{}'\n    ;;\n  volume)\n    if [ \"$3\" = \"--format\" ]; then printf '[]\\n'; fi\n    ;;\n  images)\n    if [ \"$3\" = \"--format\" ]; then\n      printf '%s\\n' '{}'\n    else\n      printf '%s\\n' '{}'\n    fi\n    ;;\n  container)\n    [ \"$2\" = \"inspect\" ] && printf '%s\\n' '{}'\n    ;;\n  image)\n    if [ \"$2\" = \"inspect\" ]; then\n      case \"$*\" in\n        *{dang_img}*)\n          printf '%s\\n' '{}'\n          ;;\n        *)\n          if [ ! -f '{}' ]; then\n            echo 1 > '{}'\n            printf '%s\\n' '{}'\n          else\n            echo 2 > '{}'\n            printf '%s\\n' '{}'\n          fi\n          ;;\n      esac\n    fi\n    ;;\nesac\nexit 0\n",
            call_log.display(),
            ps_json,
            imgs_ls_json,
            dang_img,
            container_insp_json,
            dang_insp_json,
            insp_counter.display(),
            insp_counter.display(),
            img_insp_preflight,
            insp_counter.display(),
            img_insp_retagged,
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx.set_test_podman_bin(script);
    let res = task_cleanup_podman(&ctx);
    assert_eq!(
        res.status,
        Status::Failed,
        "R10-03: chunk-0 retagging after intervening mutations MUST fail closed: {res:?}"
    );
    assert!(
        res.error.as_deref().is_some_and(
            |e| e.contains("batch 1 aborted") && e.contains("no longer Deep-Clean eligible")
        ),
        "R10-03: expected batch 1 retag abort error, got: {res:?}"
    );
    let calls = fs::read_to_string(&call_log).unwrap();
    let target_inspect_count = calls
        .lines()
        .filter(|l| l.starts_with("image inspect ") && l.contains(target_img))
        .count();
    assert_eq!(
        target_inspect_count, 2,
        "Expected 2 image inspect calls for {target_img} (Phase 1 preflight + chunk 0 pre-rmi), got {target_inspect_count}:\n{calls}"
    );
    assert!(
        calls.contains(&format!("rm -- {cid_a}")),
        "Expected intervening container rm before chunk-0 inspect:\n{calls}"
    );
    assert!(
        calls.contains(&format!("rmi --no-prune -- {dang_img}")),
        "Expected intervening ID-bound dangling rmi --no-prune before chunk-0 inspect (R18-10/R19-03):\n{calls}"
    );
    assert!(
        !calls.contains("image prune"),
        "R18-10: Deep Clean MUST NOT invoke unpinned `image prune`:\n{calls}"
    );
    assert!(
        !calls.contains(&format!("rmi --no-prune -- {target_img}"))
            && !calls.contains(&format!("rmi -- {target_img}")),
        "R10-03: chunk-0 abort MUST execute ZERO `podman rmi` calls for {target_img}:\n{calls}"
    );
}

#[test]
fn test_r11_06_unified_tier_plan_and_aggressive_cli_confirmation_scope() {
    // R11-06: Both `build_cleanup_tier_plan()` (GUI JSON) AND `format_aggressive_cli_confirmation()`
    // (interactive CLI) derive from ONE cumulative canonical source of truth with consistent kernel
    // retention wording (`keeps 2 newest incl. active + rescue`) and full cumulative disclosure!
    let partial_results = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::UpToDate),
        TaskResult::new("clean-podman", "cleanup-deep", "Pod", Status::UpToDate),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::UpToDate),
        TaskResult::new(
            "clean-safe-caches",
            "cleanup-safe",
            "Cache",
            Status::UpToDate,
        ),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::UpToDate),
    ];
    let plan = build_cleanup_tier_plan(&partial_results, None);

    // Unscanned Aggressive kernel label uses canonical KERNEL_RETENTION_DESC (never stale "keeping active + 1")
    assert!(
        plan["aggressive"]
            .unscanned_categories
            .iter()
            .any(|s| s.contains(KERNEL_RETENTION_DESC)),
        "Unscanned aggressive kernels must use canonical wording {KERNEL_RETENTION_DESC:?}: {:?}",
        plan["aggressive"].unscanned_categories
    );
    assert!(
        !plan["aggressive"]
            .unscanned_categories
            .iter()
            .any(|s| s.contains("keeping active + 1")),
        "Stale 'keeping active + 1' wording must be gone: {:?}",
        plan["aggressive"].unscanned_categories
    );

    // Deep tier cumulatively discloses journal vacuuming, TRIM, home/build scratch & Btrfs balance (R12-09)
    let deep_joined = plan["deep"].scope_items.join("\n");
    for needle in [
        "systemd journal <=500M/14d",
        "aged system core dumps >=7d",
        "TRIM",
        "home/build scratch",
        "Unused CI/aged tagged Podman images",
        "merged",
        "conditional root Btrfs balance",
    ] {
        assert!(
            deep_joined.contains(needle),
            "Deep tier scope_items missing {needle:?}:\n{deep_joined}"
        );
    }

    // BOTH Aggressive tier plan AND interactive CLI confirmation prompt disclose full cumulative scope!
    let aggr_plan_joined = plan["aggressive"].scope_items.join("\n");
    let cli_prompt = format_aggressive_cli_confirmation();
    for (source, text) in [
        (
            "build_cleanup_tier_plan(aggressive)",
            aggr_plan_joined.as_str(),
        ),
        ("format_aggressive_cli_confirmation()", cli_prompt.as_str()),
    ] {
        for needle in [
            "All unused Podman images (any age",
            "podman image prune -af",
            "Downloads installers older than 30 days",
            KERNEL_RETENTION_DESC,
            "systemd journal <=500M/14d",
            "aged system core dumps >=7d",
            "TRIM",
            "home/build scratch",
            "merged Git worktrees",
            "conditional root Btrfs balance",
            "stopped/created ephemeral Podman containers",
            "anonymous volumes",
            "old tool versions",
            "Hidden lab-rust-migration scratch dirs",
        ] {
            assert!(
                text.contains(needle),
                "R11-06: {source} missing required disclosure {needle:?}:\n{text}"
            );
        }
        assert!(
            !text.contains("keep>=2") && !text.contains("keeping active + 1"),
            "R11-06: {source} must not contain stale kernel wording:\n{text}"
        );
    }
    assert!(cli_prompt.ends_with("Type AGGRESSIVE to confirm Tier 3 cleanup: "));
}

#[test]
fn test_r15_13_mixed_known_bytes_and_unknown_size_items_marks_plan_incomplete() {
    // R15-13: A tier plan mixing known reclaimable bytes with ANY unknown-size items (anonymous
    // Podman volumes, unmeasured Podman images, or `Status::Available` tasks with 0 measured bytes)
    // MUST expose `unknown_size_count > 0` AND set `estimate_complete == false`!
    let base_ok = |id: &str, layer: &str, est: u64| {
        TaskResult::new(
            id,
            layer,
            id,
            if est > 0 {
                Status::Available
            } else {
                Status::UpToDate
            },
        )
        .with_estimated(est)
    };

    // Case 1: Known 50 MiB cache + 1 anonymous Podman volume (unknown size) -> incomplete!
    let mib50 = 50 * 1024 * 1024;
    let res_mixed_podman = vec![
        base_ok("clean-system", "cleanup-safe", 1024),
        TaskResult::new("clean-podman", "cleanup-safe", "Podman", Status::Available)
            .with_estimated(0)
            .with_item_count(1)
            .with_unknown_size_items(1),
        base_ok("clean-versions", "cleanup-safe", 0),
        base_ok("clean-safe-caches", "cleanup-safe", mib50),
        base_ok("clean-deep", "cleanup-deep", 0),
        base_ok("clean-aggressive", "cleanup-aggressive", 0),
    ];
    let p1 = build_cleanup_tier_plan(&res_mixed_podman, None);
    assert_eq!(p1["safe"].estimated_reclaim_bytes, mib50 + 1024);
    assert_eq!(p1["safe"].unknown_size_count, 1);
    assert_eq!(p1["safe"].unknown_size_items, 1);
    assert!(
        !p1["safe"].estimate_complete,
        "R15-13 Case 1: Mixed known bytes + unknown-size Podman item must set estimate_complete=false!"
    );

    // Case 2: Eligible Podman image with missing/zero Size field counted as unknown_size_items!
    let dang_imgs = vec!["a1b2c3d4e5f6".to_string()];
    let all_imgs = vec![serde_json::json!({
        "Id": "a1b2c3d4e5f6",
        "Dangling": true,
        "Created": 100i64
    })];
    let empty_vols = std::collections::HashSet::new();
    let pod_plan =
        select_podman_targets(&[], &[], &empty_vols, &dang_imgs, &all_imgs, 1, 500).unwrap();
    assert_eq!(pod_plan.est_bytes, 0);
    assert_eq!(
        pod_plan.unknown_size_items, 1,
        "Eligible image with missing Size must increment unknown_size_items"
    );

    // Case 3: Known 50 MiB cache + `clean-system` Available with 0 measured bytes (journal/fstrim)
    // -> implicit unknown_size_count == 1 AND `estimate_complete == false`!
    let res_avail_zero = vec![
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::Available).with_estimated(0),
        base_ok("clean-podman", "cleanup-safe", 0),
        base_ok("clean-versions", "cleanup-safe", 0),
        base_ok("clean-safe-caches", "cleanup-safe", mib50),
        base_ok("clean-deep", "cleanup-deep", 0),
        base_ok("clean-aggressive", "cleanup-aggressive", 0),
    ];
    let p3 = build_cleanup_tier_plan(&res_avail_zero, None);
    assert_eq!(p3["safe"].estimated_reclaim_bytes, mib50);
    assert_eq!(p3["safe"].unknown_size_count, 1);
    assert!(
        !p3["safe"].estimate_complete,
        "R15-13 Case 3: Available task with 0 measured bytes mixed with known bytes must set estimate_complete=false!"
    );

    // Case 4: Positive control — all tasks measured with 0 unknown-size items -> estimate_complete=true!
    let res_complete = vec![
        base_ok("clean-system", "cleanup-safe", 4096),
        base_ok("clean-podman", "cleanup-safe", 0),
        base_ok("clean-versions", "cleanup-safe", 0),
        base_ok("clean-safe-caches", "cleanup-safe", mib50),
        base_ok("clean-deep", "cleanup-deep", 0),
        base_ok("clean-aggressive", "cleanup-aggressive", 0),
    ];
    let p4 = build_cleanup_tier_plan(&res_complete, None);
    assert_eq!(p4["safe"].unknown_size_count, 0);
    assert!(p4["safe"].estimate_complete);
    assert!(p4["deep"].estimate_complete);
    assert!(p4["aggressive"].estimate_complete);
}

#[test]
fn test_r16_12_mixed_downloads_and_kernels_and_single_unknown_podman_image_counted_once() {
    // R16-12:
    //  1. A single unknown-size Podman image (dangling OR Deep-eligible tagged) MUST be counted
    //     EXACTLY ONCE in BOTH `unknown_size_items` AND `item_count` (never double-counted!).
    //  2. Mixed measured Downloads (>30d, bytes > 0) + unmeasured prunable kernels MUST populate
    //     `unknown_size_items` for the kernels and mark `aggressive.estimate_complete == false`!
    use crate::tasks::cleanup::aggressive::task_cleanup_aggressive_with_rpm;
    use crate::tests::backdate_2020;
    use std::os::unix::fs::PermissionsExt;

    let empty_vols = std::collections::HashSet::new();

    // 1a. Single unknown-size dangling Podman image -> item_count == 1 AND unknown_size_items == 1!
    let dang_imgs = vec!["a1b2c3d4e5f6".to_string()];
    let all_imgs = vec![serde_json::json!({
        "Id": "a1b2c3d4e5f6",
        "Dangling": true,
        "Created": 100i64
    })];
    let p_dang =
        select_podman_targets(&[], &[], &empty_vols, &dang_imgs, &all_imgs, 1, 500).unwrap();
    assert_eq!(p_dang.unknown_size_items, 1);
    assert_eq!(
        p_dang.item_count, 1,
        "R16-12: Single unknown-size dangling image must have item_count==1 (not 2!): {p_dang:?}"
    );

    // 1b. Single unknown-size Deep-eligible CI image -> item_count == 1 AND unknown_size_items == 1!
    let deep_imgs = vec![serde_json::json!({
        "Id": "112233445566",
        "Names": ["localhost/ci-local/build:1"],
        "Size": 0u64,
        "Created": 100i64
    })];
    let p_deep = select_podman_targets(&[], &[], &empty_vols, &[], &deep_imgs, 2, 500).unwrap();
    assert_eq!(p_deep.unknown_size_items, 1);
    assert_eq!(
        p_deep.item_count, 1,
        "R16-12: Single unknown-size Deep image must have item_count==1 (not 2!): {p_deep:?}"
    );

    // 1c. Mixed Podman inventory: 1 known dangling (4096 B) + 1 unknown deep image ->
    //     item_count == 2, unknown_size_items == 1, est_bytes == 4096!
    let mix_dang = vec!["aaaaaaaaaaaa".to_string()];
    let mix_all = vec![
        serde_json::json!({
            "Id": "aaaaaaaaaaaa",
            "Dangling": true,
            "Size": 4096u64,
            "Created": 100i64
        }),
        serde_json::json!({
            "Id": "bbbbbbbbbbbb",
            "Names": ["localhost/ci-local/build:2"],
            "Size": 0u64,
            "Created": 100i64
        }),
    ];
    let p_mix = select_podman_targets(&[], &[], &empty_vols, &mix_dang, &mix_all, 2, 500).unwrap();
    assert_eq!(p_mix.est_bytes, 4096);
    assert_eq!(p_mix.unknown_size_items, 1);
    assert_eq!(p_mix.item_count, 2);

    // 2. Mixed measured Downloads >30d + 1 unmeasured prunable kernel ->
    //    `clean-aggressive` sets `estimated_reclaim_bytes > 0`, `unknown_size_items == Some(1)`,
    //    and `plans["aggressive"].estimate_complete == false`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.downloads).unwrap();
    let old_rpm = hp.downloads.join("old-app.rpm");
    fs::write(&old_rpm, vec![b'X'; 4096]).unwrap();
    backdate_2020(&[&old_rpm]);

    let running_k = crate::sys::kernel_release();
    let fake_rpm = td.path().join("fake-rpm-clean-ok");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"-q\" ] && [ \"$2\" = \"kernel-core\" ]; then\n\
           echo \"6.0.0-1.fc45.x86_64\"\n\
           echo \"99.0.0-1.fc45.x86_64\"\n\
           echo \"{running_k}\"\n\
           exit 0\n\
         fi\n\
         if [ \"$2\" = \"kernel-core-6.0.0-1.fc45.x86_64\" ]; then\n\
           echo \"kernel-core-6.0.0-1.fc45.x86_64\"\n\
           exit 0\n\
         fi\n\
         echo \"package $2 is not installed\"; exit 1\n"
    );
    fs::write(&fake_rpm, script).unwrap();
    fs::set_permissions(&fake_rpm, fs::Permissions::from_mode(0o755)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Aggressive, true);
    let r_aggr = task_cleanup_aggressive_with_rpm(&dry_ctx, &fake_rpm.to_string_lossy());
    assert_eq!(r_aggr.status, Status::Available, "{r_aggr:?}");
    assert_eq!(r_aggr.estimated_reclaim_bytes, 4096);
    assert_eq!(
        r_aggr.unknown_size_items,
        Some(1),
        "R16-12: Prunable unmeasured kernel MUST set unknown_size_items=Some(1) even when Downloads > 0!"
    );
    assert_eq!(r_aggr.item_count, Some(2));

    let ok_task = |id: &str, layer: &str| TaskResult::new(id, layer, id, Status::UpToDate);
    let plans = build_cleanup_tier_plan(
        &[
            ok_task("clean-system", "cleanup-safe"),
            ok_task("clean-podman", "cleanup-safe"),
            ok_task("clean-versions", "cleanup-safe"),
            ok_task("clean-safe-caches", "cleanup-safe"),
            ok_task("clean-deep", "cleanup-deep"),
            r_aggr,
        ],
        None,
    );
    assert!(plans["safe"].estimate_complete);
    assert!(plans["deep"].estimate_complete);
    let aggr = &plans["aggressive"];
    assert_eq!(aggr.estimated_reclaim_bytes, 4096);
    assert_eq!(aggr.unknown_size_count, 1);
    assert_eq!(aggr.unknown_size_items, 1);
    assert!(
        !aggr.estimate_complete,
        "R16-12: Unmeasured prunable kernel mixed with Downloads bytes MUST keep aggressive.estimate_complete=false!"
    );
}

#[test]
fn test_r17_11_podman_unnamed_non_dangling_image_agrees_between_estimate_and_execution() {
    // R17-11: An unnamed 4096-byte image with `Dangling: false` and an empty dangling inventory
    // MUST produce 0 estimated bytes / 0 items in dry-run AND 0 image prune invocations in live
    // execution — estimate and live execution derive from ONE authoritative candidate set!
    use crate::tasks::cleanup::task_cleanup_podman;
    use std::os::unix::fs::PermissionsExt;

    let empty_vols = std::collections::HashSet::new();
    let unnamed_non_dang = vec![serde_json::json!({
        "Id": "abcdef012345",
        "Dangling": false,
        "Size": 4096u64,
        "Created": 100i64
    })];
    let p_safe =
        select_podman_targets(&[], &[], &empty_vols, &[], &unnamed_non_dang, 1, 500).unwrap();
    assert_eq!(p_safe.est_bytes, 0);
    assert_eq!(p_safe.item_count, 0);
    assert!(p_safe.dang_imgs.is_empty());

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let log_file = td.path().join("podman-calls.log");
    let fake_podman = td.path().join("fake-podman-r17-11");
    let script = format!(
        "#!/bin/sh\n\
         echo \"$*\" >> \"{}\"\n\
         case \"$*\" in\n\
           *\"ps -a\"*) echo '[]' ;;\n\
           *\"volume ls\"*\"--format json\"*) echo '[]' ;;\n\
           *\"volume ls\"*\"dangling=true\"*) printf '' ;;\n\
           *\"images -a --filter dangling=true -q\"*) printf '' ;;\n\
           *\"images -a --format json\"*) echo '[{{\"Id\":\"abcdef012345\",\"Dangling\":false,\"Size\":4096,\"Created\":100}}]' ;;\n\
           *) echo 'unexpected mutation' >&2; exit 99 ;;\n\
         esac\n",
        log_file.display()
    );
    fs::write(&fake_podman, script).unwrap();
    fs::set_permissions(&fake_podman, fs::Permissions::from_mode(0o755)).unwrap();

    let mut dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    dry_ctx.set_test_podman_bin(fake_podman.clone());
    let r_dry = task_cleanup_podman(&dry_ctx);
    assert_eq!(
        r_dry.status,
        Status::UpToDate,
        "R17-11: Dry-run MUST report UpToDate (0 items) for unnamed Dangling=false image: {r_dry:?}"
    );
    assert_eq!(r_dry.estimated_reclaim_bytes, 0);
    assert_eq!(r_dry.item_count, None);

    let mut live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    live_ctx.set_test_podman_bin(fake_podman);
    let r_live = task_cleanup_podman(&live_ctx);
    assert_eq!(
        r_live.status,
        Status::UpToDate,
        "R17-11: Live execution MUST match dry-run (UpToDate, zero mutations): {r_live:?}"
    );
    let log = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !log.contains("image prune") && !log.contains("rmi"),
        "R17-11: Live execution MUST NOT run image prune/rmi for unnamed non-dangling layer: {log}"
    );
}

#[test]
fn test_r18_10_podman_contradictory_inventory_rejected_and_id_bound_dangling_removal() {
    // R18-10:
    //  (A) Contradictory dangling inventory (`Dangling: false` or real repo tags in `images -a`
    //      while simultaneously present in `--filter dangling=true`) MUST fail closed:
    //      - `select_podman_targets` returns `Err(...)`
    //      - dry-run `task_cleanup_podman` returns `Status::Deferred` + `estimate_complete == false`
    //      - live `task_cleanup_podman` returns `Status::Failed` with ZERO mutations and 0 syncs!
    //  (B) Genuine dangling image in Safe Clean is removed ONLY via ID-bound `image inspect` +
    //      `podman rmi -- <id>` (NEVER unpinned `image prune -f`) AND if reinspection reveals a
    //      newly added tag, it aborts BEFORE `podman rmi` with zero mutations!
    use crate::tasks::cleanup::podman::validate_dangling_image_reinspect_json;
    use std::os::unix::fs::PermissionsExt;

    let empty_vols = HashSet::new();
    let empty_prot = HashSet::new();
    let img_id = "abcdef012345";

    // (A1) Pure policy rejection on `Dangling: false` + present in `dang_imgs`
    let contra_all = vec![serde_json::json!({
        "Id": img_id,
        "Dangling": false,
        "Size": 4096u64,
        "Created": 100i64
    })];
    let err_contra = select_podman_targets(
        &[],
        &[],
        &empty_vols,
        &[img_id.to_string()],
        &contra_all,
        1,
        500,
    )
    .unwrap_err();
    assert!(
        err_contra.contains("contradictory dangling image inventory"),
        "Expected contradiction error, got: {err_contra}"
    );

    // (A2) End-to-end dry-run & live failure on contradictory inventory
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let log_a = td.path().join("r18-10-contra.log");
    let fake_contra = td.path().join("fake-podman-r18-10-contra");
    fs::write(
        &fake_contra,
        format!(
            "#!/bin/sh\n\
             echo \"$*\" >> \"{}\"\n\
             case \"$*\" in\n\
               *\"ps -a\"*) echo '[]' ;;\n\
               *\"volume ls\"*\"--format json\"*) echo '[]' ;;\n\
               *\"volume ls\"*\"dangling=true\"*) printf '' ;;\n\
               *\"images -a --filter dangling=true -q\"*) echo '{img_id}' ;;\n\
               *\"images -a --format json\"*) echo '[{{\"Id\":\"{img_id}\",\"Dangling\":false,\"Size\":4096,\"Created\":100}}]' ;;\n\
               *) echo 'unexpected mutation' >&2; exit 99 ;;\n\
             esac\n\
             exit 0\n",
            log_a.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_contra, fs::Permissions::from_mode(0o755)).unwrap();

    let mut dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    dry_ctx.set_test_podman_bin(fake_contra.clone());
    let r_dry = task_cleanup_podman(&dry_ctx);
    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "R18-10: Contradictory inventory in dry-run MUST defer: {r_dry:?}"
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    assert!(!plans["safe"].estimate_complete);

    let mut live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    live_ctx.set_test_podman_bin(fake_contra);
    let r_live = task_cleanup_podman(&live_ctx);
    assert_eq!(
        r_live.status,
        Status::Failed,
        "R18-10: Contradictory inventory in live mode MUST fail: {r_live:?}"
    );
    assert_eq!(live_ctx.sync_call_count(), 0);
    let calls_a = fs::read_to_string(&log_a).unwrap_or_default();
    assert!(!calls_a.contains("rmi") && !calls_a.contains("image prune"));

    // (B1) Dangling reinspection rejects newly tagged image AND accepts truly dangling image
    let now_tagged = serde_json::json!([{
        "Id": img_id,
        "RepoTags": ["myapp:v2.0.0"],
        "Created": 100i64
    }])
    .to_string();
    assert!(
        validate_dangling_image_reinspect_json(&now_tagged, &[img_id.to_string()], &empty_prot)
            .unwrap_err()
            .contains("now carries tag")
    );
    let still_dangling = serde_json::json!([{
        "Id": img_id,
        "RepoTags": [],
        "Dangling": true,
        "Created": 100i64
    }])
    .to_string();
    assert_eq!(
        validate_dangling_image_reinspect_json(&still_dangling, &[img_id.to_string()], &empty_prot)
            .unwrap(),
        vec![img_id.to_string()]
    );

    // (B2) End-to-end Safe Clean: removes verified dangling ID via `rmi -- <id>`, NEVER `image prune -f`!
    let log_b = td.path().join("r18-10-id-bound.log");
    let fake_ok = td.path().join("fake-podman-r18-10-ok");
    fs::write(
        &fake_ok,
        format!(
            "#!/bin/sh\n\
             echo \"$*\" >> \"{}\"\n\
             case \"$*\" in\n\
               *\"ps -a\"*) echo '[]' ;;\n\
               *\"volume ls\"*\"--format json\"*) echo '[]' ;;\n\
               *\"volume ls\"*\"dangling=true\"*) printf '' ;;\n\
               *\"images -a --filter dangling=true -q\"*) echo '{img_id}' ;;\n\
               *\"images -a --format json\"*) echo '[{{\"Id\":\"{img_id}\",\"Dangling\":true,\"Size\":4096,\"Created\":100}}]' ;;\n\
               \"image inspect \"*) echo '{still_dangling}' ;;\n\
               \"rmi --no-prune -- {img_id}\") exit 0 ;;\n\
               *) echo \"unexpected command: $*\" >&2; exit 99 ;;\n\
             esac\n",
            log_b.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_ok, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_ok = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_ok.set_test_podman_bin(fake_ok);
    let r_ok = task_cleanup_podman(&ctx_ok);
    assert_eq!(r_ok.status, Status::Cleaned, "{r_ok:?}");
    let calls_b = fs::read_to_string(&log_b).unwrap();
    assert!(calls_b.contains(&format!("rmi --no-prune -- {img_id}")));
    assert!(!calls_b.contains("image prune"));
    assert_eq!(
        ctx_ok.sync_call_count(),
        1,
        "Mutating Podman cleanup SHOULD sync once before reclaimed statvfs accounting"
    );
}

#[test]
fn test_r18_11_noop_cleanup_skips_redundant_global_sync() {
    // R18-11: No-op cleanups MUST NOT call expensive whole-system `sync()`:
    //  (A) Live Safe & Deep `task_cleanup_podman` with empty inventory returns `Status::UpToDate`
    //      with `ctx.sync_call_count() == 0`!
    //  (B) `should_sync_after_run()` returns `false` on dry-run and on all-no-op live runs
    //      (`UpToDate`, `Skipped`, `Deferred`, 0-byte `Failed`), and `true` when any task mutated
    //      (`Updated`, `Cleaned`, or `reclaimed_bytes > 0`)!
    use crate::should_sync_after_run;
    use std::os::unix::fs::PermissionsExt;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let fake_empty = td.path().join("fake-podman-r18-11-empty");
    fs::write(
        &fake_empty,
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *\"ps -a\"*) echo '[]' ;;\n\
           *\"volume ls\"*\"--format json\"*) echo '[]' ;;\n\
           *\"volume ls\"*\"dangling=true\"*) printf '' ;;\n\
           *\"images -a --filter dangling=true -q\"*) printf '' ;;\n\
           *\"images -a --format json\"*) echo '[]' ;;\n\
           *) echo \"unexpected mutation: $*\" >&2; exit 99 ;;\n\
         esac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_empty, fs::Permissions::from_mode(0o755)).unwrap();

    for tier in [CleanupTier::Safe, CleanupTier::Deep] {
        let mut ctx = make_test_ctx(&home, tier, false);
        ctx.set_test_podman_bin(fake_empty.clone());
        let res = task_cleanup_podman(&ctx);
        assert_eq!(res.status, Status::UpToDate, "{res:?}");
        assert_eq!(
            ctx.sync_call_count(),
            0,
            "R18-11: No-op live {tier:?} Podman cleanup MUST NOT call global sync()!"
        );
    }

    let noop_results = vec![
        TaskResult::new("clean-podman", "cleanup-safe", "Pod", Status::UpToDate),
        TaskResult::new("clean-system", "cleanup-safe", "Sys", Status::Skipped),
        TaskResult::new("clean-versions", "cleanup-safe", "Ver", Status::Deferred),
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::Failed),
    ];
    assert!(
        !should_sync_after_run(false, &noop_results),
        "R18-11: All-no-op live run MUST skip final global sync()"
    );

    let cleaned = vec![TaskResult::new(
        "clean-safe-caches",
        "cleanup-safe",
        "Cache",
        Status::Cleaned,
    )];
    assert!(should_sync_after_run(false, &cleaned));
    assert!(
        !should_sync_after_run(true, &cleaned),
        "Dry-run MUST NEVER call global sync()"
    );

    let partial_reclaim = vec![
        TaskResult::new("clean-deep", "cleanup-deep", "Deep", Status::Failed).with_reclaimed(4096),
    ];
    assert!(
        should_sync_after_run(false, &partial_reclaim),
        "Failed task that reclaimed bytes MUST still trigger post-run sync()"
    );
}

#[test]
fn test_r19_03_r19_10_r19_11_podman_no_prune_duplicate_contradiction_and_batched_phase1_inspect() {
    // R19-03: ID-bound Safe/Deep `podman rmi` MUST pass `--no-prune -- <ids>` so uninspected parent
    //         layers are never implicitly pruned!
    // R19-10: Duplicate image ID records in `images -a` with contradictory metadata MUST fail closed,
    //         empty `Names: []` MUST NOT mask populated `RepoTags`, and `Dangling: true` + real tags
    //         MUST fail closed!
    // R19-11: Phase 1 `podman image inspect` MUST run in batches of <= 50 BEFORE ANY `podman rmi`,
    //         so > 50 images never hit the 4 MiB stdout ceiling and batch-2 failures execute 0 `rmi`!
    use std::os::unix::fs::PermissionsExt;

    let empty_vols = HashSet::new();

    // --- R19-10 (a): Duplicate image ID with contradictory Dangling/tags fails closed ---
    let dup_contra = vec![
        serde_json::json!({
            "Id": "aaaa00000001",
            "Dangling": true,
            "Size": 100u64,
            "Created": 100i64
        }),
        serde_json::json!({
            "Id": "aaaa00000001",
            "Dangling": false,
            "RepoTags": ["myapp:v1.0.0"],
            "Size": 100u64,
            "Created": 100i64
        }),
    ];
    let err_dup =
        select_podman_targets(&[], &[], &empty_vols, &[], &dup_contra, 2, 500).unwrap_err();
    assert!(
        err_dup.contains("contradictory duplicate image records"),
        "R19-10: Expected duplicate contradiction error, got: {err_dup}"
    );

    // --- R19-10 (b): Empty `Names: []` MUST NOT mask populated `RepoTags` ---
    let masked_tags = vec![serde_json::json!({
        "Id": "bbbb00000002",
        "Names": [],
        "RepoTags": ["myapp:v1.0.0"],
        "Size": 2048u64,
        "Created": 999_999_999i64
    })];
    let err_masked_dang = select_podman_targets(
        &[],
        &[],
        &empty_vols,
        &["bbbb00000002".to_string()],
        &masked_tags,
        1,
        500,
    )
    .unwrap_err();
    assert!(
        err_masked_dang.contains("contradictory dangling image inventory"),
        "R19-10: Empty `Names: []` MUST NOT mask `RepoTags` against dangling filter: {err_masked_dang}"
    );
    // And in Deep Clean (without dangling filter), `RepoTags` keeps fresh release image protected!
    let plan_masked =
        select_podman_targets(&[], &[], &empty_vols, &[], &masked_tags, 2, 500).unwrap();
    assert!(plan_masked.deep_img_ids.is_empty());
    assert!(plan_masked.dang_imgs.is_empty());

    // --- R19-10 (c): Single record with `Dangling: true` AND real `RepoTags` fails closed ---
    let self_contra = vec![serde_json::json!({
        "Id": "cccc00000003",
        "Dangling": true,
        "RepoTags": ["myapp:v2.0.0"],
        "Size": 2048u64,
        "Created": 100i64
    })];
    let err_self =
        select_podman_targets(&[], &[], &empty_vols, &[], &self_contra, 1, 500).unwrap_err();
    assert!(
        err_self.contains("Dangling=true") && err_self.contains("live tags"),
        "R19-10: Expected Dangling=true + live tags error, got: {err_self}"
    );

    // --- R19-11 + R19-03: 65 dangling images -> Phase 1 batched into 50 + 15, `--no-prune` on rmi,
    //     and aborting on Phase 1 batch 2 executes ZERO `podman rmi` calls! ---
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ids: Vec<String> = (1..=65).map(|i| format!("aa000000{i:04x}")).collect();
    let parent_id = "ff0000009999";
    let dang_q_file = td.path().join("dang_q.txt");
    fs::write(&dang_q_file, ids.join("\n") + "\n").unwrap();
    let mut all_imgs_json: Vec<serde_json::Value> = ids
        .iter()
        .map(|id| {
            serde_json::json!({
                "Id": id,
                "Dangling": true,
                "Size": 1024u64,
                "Created": 100i64
            })
        })
        .collect();
    // Excluded unnamed intermediate parent layer (`Dangling: false`) that MUST survive!
    all_imgs_json.push(serde_json::json!({
        "Id": parent_id,
        "Dangling": false,
        "Size": 4096u64,
        "Created": 100i64
    }));
    let all_imgs_file = td.path().join("all_imgs.json");
    fs::write(
        &all_imgs_file,
        serde_json::to_string(&all_imgs_json).unwrap(),
    )
    .unwrap();

    let call_log = td.path().join("r19-11-calls.log");
    let fake_podman = td.path().join("fake-podman-r19-11");
    // Script dynamically constructs JSON inspect output matching ONLY the passed IDs AND asserts
    // every `image inspect` batch has <= 50 IDs and every `rmi` passes `--no-prune`!
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         case \"$1\" in\n\
           ps) printf '[]\\n' ;;\n\
           volume)\n\
             if [ \"$3\" = \"--format\" ]; then printf '[]\\n'; fi\n\
             ;;\n\
           images)\n\
             if [ \"$3\" = \"--format\" ]; then cat '{}'; else cat '{}'; fi\n\
             ;;\n\
           image)\n\
             if [ \"$2\" = \"inspect\" ]; then\n\
               shift 5\n\
               if [ \"$#\" -gt 50 ]; then\n\
                 echo \"ERROR: inspect batch exceeded 50 ($#)\" >&2\n\
                 exit 91\n\
               fi\n\
               printf '['\n\
               first=1\n\
               for id in \"$@\"; do\n\
                 [ \"$first\" -eq 0 ] && printf ','\n\
                 first=0\n\
                 printf '{{\"Id\":\"%s\",\"RepoTags\":[],\"Dangling\":true,\"Created\":100}}' \"$id\"\n\
               done\n\
               printf ']\\n'\n\
             fi\n\
             ;;\n\
           rmi)\n\
             if [ \"$2\" != \"--no-prune\" ]; then\n\
               echo \"ERROR: missing --no-prune: $*\" >&2\n\
               exit 92\n\
             fi\n\
             ;;\n\
         esac\n\
         exit 0\n",
        call_log.display(),
        all_imgs_file.display(),
        dang_q_file.display(),
    );
    fs::write(&fake_podman, script).unwrap();
    fs::set_permissions(&fake_podman, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx.set_test_podman_bin(fake_podman);
    let res = task_cleanup_podman(&ctx);
    assert_eq!(
        res.status,
        Status::Cleaned,
        "R19-11 + R19-03: 65 dangling images should cleanly batch inspect (50+15) & rmi --no-prune: {res:?}"
    );
    let calls = fs::read_to_string(&call_log).unwrap();
    let inspect_lines: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("image inspect --format json -- "))
        .collect();
    let rmi_lines: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("rmi --no-prune -- "))
        .collect();
    assert_eq!(
        inspect_lines.len(),
        4,
        "Expected 2 Phase-1 inspect batches + 2 Phase-2 inspect batches, got {}:\n{calls}",
        inspect_lines.len()
    );
    assert_eq!(
        rmi_lines.len(),
        2,
        "Expected 2 batched rmi --no-prune calls"
    );
    // Verify BOTH Phase 1 inspect batches ran BEFORE the first `rmi`!
    let first_rmi_pos = calls.find("rmi --no-prune -- ").unwrap();
    let second_inspect_pos = calls
        .match_indices("image inspect --format json -- ")
        .nth(1)
        .unwrap()
        .0;
    assert!(
        second_inspect_pos < first_rmi_pos,
        "R19-11: ALL Phase 1 inspect batches MUST complete before the first rmi!"
    );
    assert!(
        !calls.contains(parent_id),
        "R19-03: Excluded unnamed parent image {parent_id} MUST NEVER be targeted!"
    );
}

#[test]
fn test_r19_05_cancellation_emits_sanitized_recovery_lines_and_stream_frame() {
    // R19-05: Cancellation MUST surface secret-redacted recovery guidance (quarantine path, partial
    // removal, SIGKILL warning) to stderr AND emit a final cancelled NDJSON frame on signal cancel
    // (while staying silent on BrokenPipe!).
    use crate::report::{
        STREAM_COALESCE_INTERVAL, StreamEmitter, collect_cancellation_recovery_lines,
        emit_cancellation_recovery,
    };

    let mut failed_task = TaskResult::new(
        "clean-system",
        "cleanup-safe",
        "System caches",
        Status::Failed,
    )
    .with_error(
        "FD-relative fallback helper cancelled (SIGKILL required; inspect /var/cache/dnf5daemon-server for .ai-control-rm-999-1; token ghp_0123456789abcdefghijklmnopqrstuvwxyz)",
    );
    failed_task.reclaimed_bytes = 0;

    let notices = vec![
        "regular non-recovery notice".to_string(),
        "Remaining data quarantined at /var/tmp/.ai-control-rm-999-2 (Authorization: Bearer secret-xyz)"
            .to_string(),
    ];

    let lines = collect_cancellation_recovery_lines(std::slice::from_ref(&failed_task), &notices);
    assert_eq!(lines.len(), 2, "Expected 2 recovery lines, got: {lines:?}");
    assert!(
        lines
            .iter()
            .all(|l| !l.contains("ghp_0123456789") && !l.contains("secret-xyz")),
        "R19-05: Recovery lines MUST be secret-redacted: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(".ai-control-rm-999-1") && l.contains("SIGKILL"))
    );
    assert!(lines.iter().any(|l| l.contains(".ai-control-rm-999-2")));

    let mut buf = Vec::new();
    emit_cancellation_recovery(&mut buf, std::slice::from_ref(&failed_task), &notices);
    let stderr_text = String::from_utf8(buf).unwrap();
    assert!(stderr_text.contains("ai-control-updater: cancelled — recovery:"));
    assert!(stderr_text.contains(".ai-control-rm-999-1"));
    assert!(!stderr_text.contains("ghp_0123456789"));

    // StreamEmitter: signal cancel emits final cancelled NDJSON frame; BrokenPipe stays silent!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let emitter_sig = StreamEmitter::new(
        true,
        vec!["clean-system", "clean-podman"],
        STREAM_COALESCE_INTERVAL,
    );
    let cancel_sig = CancelToken::new();
    cancel_sig.trigger();
    let mut dummy_out = Vec::new();
    emitter_sig.record_and_maybe_emit_with(
        failed_task.clone(),
        &mut dummy_out,
        Some(&cancel_sig),
        |ordered, pending| {
            crate::report::build_report(
                &ctx.args,
                &ctx,
                "Fedora",
                "host",
                "6.19",
                &crate::model::DiskSnapshot::default(),
                &crate::model::DiskSnapshot::default(),
                ordered,
                pending,
                &["clean-system", "clean-podman"],
            )
        },
    );
    let mut stream_out = Vec::new();
    emitter_sig.emit_cancelled_with(&mut stream_out, &cancel_sig, |ordered, pending| {
        crate::report::build_report(
            &ctx.args,
            &ctx,
            "Fedora",
            "host",
            "6.19",
            &crate::model::DiskSnapshot::default(),
            &crate::model::DiskSnapshot::default(),
            ordered,
            pending,
            &["clean-system", "clean-podman"],
        )
    });
    let frame_txt = String::from_utf8(stream_out).unwrap();
    assert!(
        frame_txt.contains(".ai-control-rm-999-1") && !frame_txt.contains("ghp_0123456789"),
        "R19-05: Cancelled --stream frame MUST contain redacted recovery error: {frame_txt}"
    );

    let emitter_bp = StreamEmitter::new(true, vec!["clean-system"], STREAM_COALESCE_INTERVAL);
    let cancel_bp = CancelToken::new();
    cancel_bp.trigger_broken_pipe();
    let mut bp_out = Vec::new();
    emitter_bp.emit_cancelled_with(&mut bp_out, &cancel_bp, |ordered, pending| {
        crate::report::build_report(
            &ctx.args,
            &ctx,
            "Fedora",
            "host",
            "6.19",
            &crate::model::DiskSnapshot::default(),
            &crate::model::DiskSnapshot::default(),
            ordered,
            pending,
            &["clean-system"],
        )
    });
    assert!(
        bp_out.is_empty(),
        "R19-05: BrokenPipe cancellation MUST NOT attempt to write another stream frame!"
    );
}

#[test]
fn test_r20_03_broken_pipe_cancellation_logs_sanitized_recovery_silently() {
    // R20-03: When cancellation was triggered by `BrokenPipe`, `finalize_cancelled_run` MUST keep
    // stdout and stderr completely silent, return `EXIT_OK`, AND STILL persist secret-redacted
    // rollback/quarantine recovery guidance to the configured log file!
    use crate::finalize_cancelled_run;
    use crate::model::EXIT_OK;
    use crate::report::{STREAM_COALESCE_INTERVAL, StreamEmitter};
    use crate::sys::Console;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let log_dir = home.join("private-logs");
    fs::create_dir_all(&log_dir).unwrap();
    let log_path = log_dir.join("updater-broken-pipe.log");
    let console = Console::new(false, true, false, true, Some(log_path.clone())).unwrap();

    let emitter = StreamEmitter::new(true, vec!["clean-system"], STREAM_COALESCE_INTERVAL);
    let cancel = CancelToken::new();
    cancel.trigger_broken_pipe();

    let rb_fail = TaskResult::new(
        "clean-system",
        "cleanup-safe",
        "System caches",
        Status::Failed,
    )
    .with_error(
        "quarantine rollback failed at /var/cache/dnf5daemon-server/.ai-control-rm-777-1 (token ghp_0123456789abcdefghijklmnopqrstuvwxyz)",
    );

    let mut stderr_buf = Vec::new();
    let mut stream_buf = Vec::new();
    let code = finalize_cancelled_run(
        &cancel,
        &emitter,
        &console,
        std::slice::from_ref(&rb_fail),
        &[],
        &mut stderr_buf,
        &mut stream_buf,
        |ordered, pending| {
            crate::report::build_report(
                &ctx.args,
                &ctx,
                "Fedora",
                "host",
                "6.19",
                &crate::model::DiskSnapshot::default(),
                &crate::model::DiskSnapshot::default(),
                ordered,
                pending,
                &["clean-system"],
            )
        },
    );
    assert_eq!(code, EXIT_OK, "BrokenPipe cancellation MUST return EXIT_OK");
    assert!(
        stream_buf.is_empty(),
        "BrokenPipe MUST keep stdout/stream silent"
    );
    assert!(stderr_buf.is_empty(), "BrokenPipe MUST keep stderr silent");

    let log_txt = fs::read_to_string(&log_path).unwrap();
    assert!(
        log_txt.contains(".ai-control-rm-777-1") && log_txt.contains("cancelled — recovery:"),
        "R20-03: BrokenPipe cancellation MUST still write recovery guidance to configured log: {log_txt}"
    );
    assert!(
        !log_txt.contains("ghp_0123456789"),
        "R20-03: Log recovery guidance MUST redact secrets: {log_txt}"
    );
}

#[test]
fn test_r20_06_r20_07_podman_duplicate_timestamp_contradiction_and_global_container_uniqueness() {
    // R20-06: Duplicate image ID records with conflicting `Created` timestamps MUST fail closed
    //         identically in BOTH `[100, 900]` AND `[900, 100]` orderings!
    // R20-07: (a) 51-entry container inventory with duplicate normalized container ID at positions
    //             0 and 50 MUST fail closed before chunking/mutation!
    //         (b) 55-entry unique container inventory where Phase 1 batch 2 `container inspect`
    //             fails MUST abort with Status::Failed and ZERO `podman rm`/`rmi`/`volume rm`!
    use std::os::unix::fs::PermissionsExt;

    let empty_vols = HashSet::new();

    // --- R20-06: Both `[100, 900]` and `[900, 100]` duplicate image Created timestamps fail closed ---
    let rec_old = serde_json::json!({
        "Id": "aaaa00001111",
        "RepoTags": ["myapp:v1.0.0"],
        "Size": 4096u64,
        "Created": 100i64
    });
    let rec_new = serde_json::json!({
        "Id": "aaaa00001111",
        "RepoTags": ["myapp:v1.0.0"],
        "Size": 4096u64,
        "Created": 900i64
    });
    for (order_lbl, pair) in [
        ("old-then-new", vec![rec_old.clone(), rec_new.clone()]),
        ("new-then-old", vec![rec_new, rec_old]),
    ] {
        let err = select_podman_targets(&[], &[], &empty_vols, &[], &pair, 2, 500).unwrap_err();
        assert!(
            err.contains("contradictory duplicate image records") && err.contains("created="),
            "R20-06 ({order_lbl}): Expected timestamp duplicate contradiction, got: {err}"
        );
    }

    // --- R20-07 (a): 51-entry container inventory with duplicate ID at index 0 & index 50 ---
    let mut dup_51_containers: Vec<serde_json::Value> = (1..=50)
        .map(|i| {
            serde_json::json!({
                "Id": format!("cc000000{i:04x}"),
                "Names": [format!("ephem-{i}")],
                "State": "exited",
                "Labels": {"ai-control.ephemeral": "true"}
            })
        })
        .collect();
    // Position 50 duplicates Position 0 with `sha256:` prefix + uppercase hex!
    dup_51_containers.push(serde_json::json!({
        "Id": "sha256:CC0000000001",
        "Names": ["ephem-dup-51"],
        "State": "exited",
        "Labels": {"ai-control.ephemeral": "true"}
    }));
    let err_51 =
        select_podman_targets(&dup_51_containers, &[], &empty_vols, &[], &[], 1, 500).unwrap_err();
    assert!(
        err_51.contains("duplicate container ID"),
        "R20-07 (a): Expected cross-batch duplicate container ID rejection, got: {err_51}"
    );

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ps_dup_file = td.path().join("ps-dup-51.json");
    fs::write(
        &ps_dup_file,
        serde_json::to_string(&dup_51_containers).unwrap(),
    )
    .unwrap();
    let log_dup = td.path().join("r20-07-dup.log");
    let fake_dup = td.path().join("fake-podman-r20-07-dup");
    fs::write(
        &fake_dup,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  ps) cat '{}' ;;\n  volume) [ \"$3\" = \"--format\" ] && printf '[]\\n' ;;\n  images) [ \"$3\" = \"--format\" ] && printf '[]\\n' ;;\n  *) echo 'unexpected mutation/inspect' >&2; exit 99 ;;\nesac\nexit 0\n",
            log_dup.display(),
            ps_dup_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_dup, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_dup = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_dup.set_test_podman_bin(fake_dup);
    let r_dup = task_cleanup_podman(&ctx_dup);
    assert_eq!(r_dup.status, Status::Failed, "{r_dup:?}");
    let dup_calls = fs::read_to_string(&log_dup).unwrap();
    assert!(
        !dup_calls.contains("container inspect") && !dup_calls.contains("rm --"),
        "R20-07 (a): Cross-batch duplicate container ID MUST fail before any inspect/rm: {dup_calls}"
    );

    // --- R20-07 (b): 55 unique containers where Phase 1 batch 2 `container inspect` fails -> 0 rm! ---
    let uniq_55_containers: Vec<serde_json::Value> = (1..=55)
        .map(|i| {
            serde_json::json!({
                "Id": format!("dd000000{i:04x}"),
                "Names": [format!("ephem-{i}")],
                "State": "exited",
                "Labels": {"ai-control.ephemeral": "true"}
            })
        })
        .collect();
    let ps_55_file = td.path().join("ps-uniq-55.json");
    fs::write(
        &ps_55_file,
        serde_json::to_string(&uniq_55_containers).unwrap(),
    )
    .unwrap();
    let log_55 = td.path().join("r20-07-b2fail.log");
    let b_counter = td.path().join("r20-07-batch-count");
    let fake_55 = td.path().join("fake-podman-r20-07-b2fail");
    fs::write(
        &fake_55,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             case \"$1\" in\n\
               ps) cat '{}' ;;\n\
               volume) [ \"$3\" = \"--format\" ] && printf '[]\\n' ;;\n\
               images) [ \"$3\" = \"--format\" ] && printf '[]\\n' ;;\n\
               container)\n\
                 if [ \"$2\" = \"inspect\" ]; then\n\
                   shift 5\n\
                   if [ ! -f '{}' ]; then\n\
                     echo 1 > '{}'\n\
                     printf '['\n\
                     first=1\n\
                     for id in \"$@\"; do\n\
                       [ \"$first\" -eq 0 ] && printf ','\n\
                       first=0\n\
                       printf '{{\"Id\":\"%s\",\"Name\":\"/ephem-%s\",\"State\":{{\"Status\":\"exited\",\"Running\":false,\"Paused\":false,\"Restarting\":false}},\"Config\":{{\"Labels\":{{\"ai-control.ephemeral\":\"true\"}}}},\"Mounts\":[]}}' \"$id\" \"$id\"\n\
                     done\n\
                     printf ']\\n'\n\
                   else\n\
                     echo 'simulated batch 2 inspect failure' >&2\n\
                     exit 1\n\
                   fi\n\
                 fi\n\
                 ;;\n\
               *) echo 'unexpected mutation' >&2; exit 99 ;;\n\
             esac\n\
             exit 0\n",
            log_55.display(),
            ps_55_file.display(),
            b_counter.display(),
            b_counter.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_55, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_55 = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_55.set_test_podman_bin(fake_55);
    let r_55 = task_cleanup_podman(&ctx_55);
    assert_eq!(r_55.status, Status::Failed, "{r_55:?}");
    assert!(
        r_55.error
            .as_deref()
            .is_some_and(|e| e.contains("batch 2 failed")),
        "R20-07 (b): Expected batch 2 inspect failure, got: {r_55:?}"
    );
    let calls_55 = fs::read_to_string(&log_55).unwrap();
    assert!(
        !calls_55.contains("rm --")
            && !calls_55.contains("rmi ")
            && !calls_55.contains("volume rm"),
        "R20-07 (b): Failing Phase 1 batch 2 MUST execute ZERO mutation commands:\n{calls_55}"
    );
}
