#![forbid(unsafe_code)]

mod cleaner;
mod ctx;
mod model;
mod paths;
mod sys;
mod tasks;
#[cfg(test)]
mod tests;

use crate::cleaner::SafeCleaner;
use crate::ctx::RunContext;
use crate::model::{
    CleanupTier, CliArgs, DiskSnapshot, EXIT_FATAL, EXIT_LOCKED, EXIT_OK, EXIT_PARTIAL,
    EXIT_UPDATES_AVAILABLE, Report, SCHEMA_VERSION, SCRIPT_VERSION, Status, TaskResult, fmt_bytes,
    fmt_signed_bytes,
};
use crate::paths::{
    HostPaths, build_canonical_env, build_protected_paths, expand_tilde, parse_os_release,
};
use crate::sys::{
    Console, HttpClient, InstanceLock, SudoSession, enrich_btrfs_usage, hostname_string,
    is_root, kernel_release, snapshot_disk, snapshot_disk_instant, stdin_is_tty, stdout_is_tty,
    sync_filesystems, tmp_tag,
};
use crate::tasks::{TaskSpec, build_task_registry, execute_task, select_tasks};
use chrono::{Local, Utc};
use clap::Parser;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn build_report(
    args: &CliArgs,
    ctx: &RunContext,
    os_name: &str,
    host: &str,
    kernel: &str,
    disk_before: &DiskSnapshot,
    disk_after: &DiskSnapshot,
    results: &[TaskResult],
    pending: Vec<String>,
) -> Report {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in results {
        *counts.entry(item.status.as_str().to_string()).or_insert(0) += 1;
    }
    let generated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let net_root = if args.dry_run {
        0
    } else {
        disk_after.root_avail_bytes as i128 - disk_before.root_avail_bytes as i128
    };
    let net_boot = if args.dry_run {
        0
    } else {
        disk_after.boot_avail_bytes as i128 - disk_before.boot_avail_bytes as i128
    };
    Report {
        schema_version: SCHEMA_VERSION,
        script_version: SCRIPT_VERSION.to_string(),
        timestamp_utc: Utc::now().to_rfc3339(),
        generated_at,
        host: host.to_string(),
        os_name: os_name.to_string(),
        kernel_running: kernel.to_string(),
        mode: if args.dry_run {
            "dry-run".to_string()
        } else {
            "live".to_string()
        },
        cleanup_tier: if args.no_cleanup {
            "none".to_string()
        } else {
            args.cleanup.as_str().to_string()
        },
        pending,
        reboot_required: ctx.reboot_required.load(Ordering::Relaxed),
        reboot_reasons: ctx.reboot_reasons(),
        services_to_restart: ctx.services_to_restart(),
        action_notices: ctx.action_notices(),
        manual_sudo_commands: ctx.sudo.manual_commands(),
        summary_counts: counts,
        disk_before: disk_before.clone(),
        disk_after: disk_after.clone(),
        net_root_reclaimed_bytes: net_root,
        net_boot_reclaimed_bytes: net_boot,
        results: results.to_vec(),
    }
}

fn render_summary(
    console: &Console,
    results: &[TaskResult],
    ctx: &RunContext,
    disk_before: &DiskSnapshot,
    disk_after: &DiskSnapshot,
) {
    if console.json_mode {
        return;
    }
    println!();
    let rule = "=".repeat(98);
    println!("{}", console.bold(&rule));
    let mode_lbl = if ctx.dry_run {
        "DRY-RUN / CHECK".to_string()
    } else {
        format!("LIVE (cleanup={})", ctx.args.cleanup.as_str())
    };
    println!(
        "{}",
        console.bold(&format!(
            "  WORKSTATION UPDATE & NVME RECLAMATION SUMMARY  [{mode_lbl}]"
        ))
    );
    println!("{}", console.bold(&rule));
    let hdr = format!(
        "  {:<18} {:<42} {:<11} {:<24} {:>6}",
        "Layer", "Component", "Status", "Before -> After", "Time"
    );
    println!("{}", console.bold(&hdr));
    println!("  {}", "-".repeat(94));

    for r in results {
        let mut ba = if r.before == r.after {
            r.before.clone()
        } else {
            format!("{} -> {}", r.before, r.after)
        };
        if r.reclaimed_bytes > 0 {
            ba = format!("reclaimed {}", fmt_bytes(r.reclaimed_bytes));
        } else if r.estimated_reclaim_bytes > 0 {
            ba = format!("~{} est.", fmt_bytes(r.estimated_reclaim_bytes));
        }
        let ba_trim = if ba.chars().count() > 24 {
            let cut: String = ba.chars().take(21).collect();
            format!("{cut}...")
        } else {
            ba
        };
        let name_trim: String = r.name.chars().take(42).collect();
        let badge = console.status_badge(r.status);
        let pad = 11usize.saturating_sub(r.status.as_str().len());
        println!(
            "  {:<18} {:<42} {}{} {:<24} {:>5.1}s",
            r.layer,
            name_trim,
            badge,
            " ".repeat(pad),
            ba_trim,
            r.duration_s
        );
        for note in r.notes.iter().take(4) {
            println!("{}", console.dim(&format!("      - {note}")));
        }
        if let Some(ref err) = r.error {
            println!("{}", console.red(&format!("      ! {err}")));
        }
    }

    let net_root = disk_after.root_avail_bytes as i128 - disk_before.root_avail_bytes as i128;
    let net_boot = disk_after.boot_avail_bytes as i128 - disk_before.boot_avail_bytes as i128;
    let est_total: u64 = results
        .iter()
        .map(|r| r.estimated_reclaim_bytes)
        .fold(0, u64::saturating_add);
    let app_total: u64 = results
        .iter()
        .map(|r| r.reclaimed_bytes)
        .fold(0, u64::saturating_add);

    println!();
    println!("{}", console.bold("  NVMe Storage Accounting:"));
    if ctx.dry_run {
        println!(
            "    / (Btrfs):     currently {} available (dry-run: 0 bytes modified)",
            fmt_bytes(disk_before.root_avail_bytes)
        );
        if let Some(bu) = disk_before.btrfs_used_bytes {
            println!("    Btrfs phys:    currently {} physical used", fmt_bytes(bu));
        }
        println!(
            "    /boot (ext4):  currently {} available",
            fmt_bytes(disk_before.boot_avail_bytes)
        );
        println!("    Estimated apparent reclaimable: ~{}", fmt_bytes(est_total));
    } else {
        println!(
            "    / (Btrfs):     avail {} -> {}  (net delta: {})",
            fmt_bytes(disk_before.root_avail_bytes),
            fmt_bytes(disk_after.root_avail_bytes),
            fmt_signed_bytes(net_root)
        );
        if let (Some(bu), Some(au)) = (disk_before.btrfs_used_bytes, disk_after.btrfs_used_bytes) {
            let b_reclaimed = bu as i128 - au as i128;
            println!(
                "    Btrfs phys:    used  {} -> {}  (freed: {})",
                fmt_bytes(bu),
                fmt_bytes(au),
                fmt_signed_bytes(b_reclaimed)
            );
        }
        println!(
            "    /boot (ext4):  avail {} -> {}  (net delta: {})",
            fmt_bytes(disk_before.boot_avail_bytes),
            fmt_bytes(disk_after.boot_avail_bytes),
            fmt_signed_bytes(net_boot)
        );
        println!("    Reported apparent cleaned:      ~{}", fmt_bytes(app_total));
    }

    let reboot_req = ctx.reboot_required.load(Ordering::Relaxed);
    let svcs = ctx.services_to_restart();
    let notices = ctx.action_notices();
    let manual = ctx.sudo.manual_commands();
    if reboot_req || !svcs.is_empty() || !notices.is_empty() || !manual.is_empty() {
        println!();
        println!(
            "{}",
            console.bold(&console.yellow("  Action Required / Notices:"))
        );
        if reboot_req {
            println!(
                "{}",
                console.red(&format!(
                    "    * REBOOT RECOMMENDED: {}",
                    ctx.reboot_reasons().join("; ")
                ))
            );
        }
        for s in &svcs {
            println!("{}", console.yellow(&format!("    * Service restart suggested: {s}")));
        }
        for n in &notices {
            println!("    * {n}");
        }
        if !manual.is_empty() {
            println!(
                "{}",
                console.cyan("    * Privileged commands skipped (--no-sudo / non-TTY):")
            );
            for mc in &manual {
                println!("        {mc}");
            }
        }
    }
    if let Some(ref lp) = console.log_path {
        println!("{}", console.dim(&format!("\n  Full log saved to: {}", lp.display())));
    }
    println!("{}", console.bold(&rule));
}

fn run_main(args: CliArgs) -> i32 {
    let registry = build_task_registry();
    if args.list {
        println!("{:<20} {:<18} {:<6} {:<6} Name", "ID", "Layer", "Phase", "Sudo");
        println!("{}", "-".repeat(82));
        for s in &registry {
            println!(
                "{:<20} {:<18} {:<6} {:<6} {}",
                s.id,
                s.layer,
                s.phase,
                if s.requires_sudo { "yes" } else { "no" },
                s.name
            );
        }
        return EXIT_OK;
    }

    // Gate S4: Refuse root invocation
    if is_root() {
        eprintln!(
            "[ERROR] Do not run ai-control-updater directly as root (sudo ai-control-updater).\n\
                     Run as your regular user; ai-control-updater elevates only specific system commands via sudo."
        );
        return EXIT_FATAL;
    }

    let selected = match select_tasks(&registry, &args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[ERROR] {e}");
            return EXIT_FATAL;
        }
    };

    let selected_ids: HashSet<&str> = selected.iter().map(|s| s.id).collect();
    if selected_ids.contains("clean-aggressive") && args.cleanup != CleanupTier::Aggressive {
        eprintln!(
            "[ERROR] Task 'clean-aggressive' requires --cleanup aggressive (plus --confirm-aggressive non-interactively)."
        );
        return EXIT_FATAL;
    }
    let needs_aggressive_gate = (args.cleanup == CleanupTier::Aggressive
        || selected_ids.contains("clean-aggressive"))
        && !args.dry_run
        && !args.no_cleanup;
    if needs_aggressive_gate && !args.confirm_aggressive {
        if !stdin_is_tty() {
            eprintln!(
                "[ERROR] --cleanup aggressive requires --confirm-aggressive in non-interactive mode."
            );
            return EXIT_FATAL;
        }
        eprint!(
            "Type AGGRESSIVE to confirm Tier 3 cleanup (lab-rust-migration scratch, old kernels keep>=2, >30d Downloads installers): "
        );
        let _ = io::stderr().flush();
        let mut resp = String::new();
        if io::stdin().read_line(&mut resp).is_err() || resp.trim() != "AGGRESSIVE" {
            eprintln!("Aborted Tier 3 aggressive cleanup.");
            return EXIT_FATAL;
        }
    }

    let hp = HostPaths::for_home(None);
    let env_map = build_canonical_env(&hp);
    let os_rel = parse_os_release();
    let os_name = os_rel
        .get("PRETTY_NAME")
        .cloned()
        .unwrap_or_else(|| "Fedora Linux".to_string());
    let host = hostname_string();
    let kernel = kernel_release();

    // Log file resolution: zero disk writes by default in --dry-run
    let log_path: Option<PathBuf> = if args.log_file.eq_ignore_ascii_case("none") {
        None
    } else if !args.log_file.is_empty() {
        Some(expand_tilde(&args.log_file))
    } else if args.dry_run {
        None
    } else {
        let ts = Local::now().format("%Y%m%d-%H%M%S");
        Some(hp.local_state.join("update-py").join("runs").join(format!("{ts}.log")))
    };

    let stream_mode = args.stream;
    let json_quiet = args.json_stdout || stream_mode;
    let use_color = !args.no_color && env::var_os("NO_COLOR").is_none() && stdout_is_tty();
    let console = match Console::new(use_color, args.quiet, args.verbose, json_quiet, log_path) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("[ERROR] Could not open log file: {e}");
            return EXIT_FATAL;
        }
    };

    // Gate S6: Single-instance concurrency lock
    let mut lock = InstanceLock::new(None);
    match lock.acquire() {
        Ok(true) => {}
        Ok(false) => {
            console.err(&format!(
                "Another instance of ai-control-updater is already running (lock: {}).",
                lock.path.display()
            ));
            return EXIT_LOCKED;
        }
        Err(e) => {
            console.err(&format!("Could not acquire lock {}: {e}", lock.path.display()));
            return EXIT_FATAL;
        }
    }

    if selected.is_empty() {
        console.warn("No tasks matched the provided filters.");
        return EXIT_OK;
    }

    let sudo = Arc::new(SudoSession::new(!args.no_sudo && !args.dry_run));
    let priv_names: Vec<&str> = selected
        .iter()
        .filter(|s| s.requires_sudo)
        .map(|s| s.id)
        .collect();
    if !priv_names.is_empty() && !args.dry_run && !args.no_sudo {
        sudo.acquire(&console, &priv_names);
    }

    // Ultra-fast (~15 us) instant statvfs disk snapshot so Frame 0 emits in < 1ms!
    // Exact Btrfs usage & /proc open-FD cache are populated lazily in parallel with tasks.
    let disk_instant = snapshot_disk_instant();
    let disk_before_shared = Arc::new(Mutex::new(disk_instant.clone()));

    let cleaner = SafeCleaner::new(
        build_protected_paths(&hp),
        env_map.clone(),
        Arc::clone(&console),
        args.dry_run,
    );
    let xdg_cache_root = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hp.home.join(".cache"));
    let http_cache_path = xdg_cache_root.join("ai-control").join("http-cache.json");
    let allow_cache_write = stream_mode || !args.dry_run;
    let http = HttpClient::new_configured(args.dry_run, Some(http_cache_path), allow_cache_write);
    let ctx = Arc::new(RunContext::new(
        args.clone(),
        hp.clone(),
        os_rel,
        env_map.clone(),
        Arc::clone(&console),
        Arc::clone(&sudo),
        cleaner,
        http,
        args.dry_run.then(|| disk_instant.clone()),
    ));

    let mode_str = if args.dry_run {
        "CHECK / DRY-RUN".to_string()
    } else {
        format!("UPDATE + CLEANUP ({})", args.cleanup.as_str())
    };
    console.info(&console.bold(&format!(
        "==> ai-control-updater v{SCRIPT_VERSION} [{mode_str}] ({} tasks)",
        selected.len()
    )));

    let selected_order: Vec<&'static str> = selected.iter().map(|s| s.id).collect();
    let completed: Arc<Mutex<HashMap<String, TaskResult>>> = Arc::new(Mutex::new(HashMap::new()));
    let stream_out_lock = Arc::new(Mutex::new(()));

    let emit_frame = |final_disk: Option<&DiskSnapshot>| {
        if !stream_mode {
            return;
        }
        let _g = stream_out_lock.lock();
        let map = completed.lock().unwrap_or_else(|e| e.into_inner());
        let ordered: Vec<TaskResult> = selected_order
            .iter()
            .filter_map(|id| map.get(*id).cloned())
            .collect();
        let pending: Vec<String> = selected_order
            .iter()
            .filter(|id| !map.contains_key(**id))
            .map(|id| (*id).to_string())
            .collect();
        drop(map);
        let cur_disk_before = disk_before_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let report = build_report(
            &args,
            &ctx,
            &os_name,
            &host,
            &kernel,
            &cur_disk_before,
            final_disk.unwrap_or(&cur_disk_before),
            &ordered,
            pending,
        );
        if let Ok(line) = serde_json::to_string(&report) {
            let mut out = io::stdout().lock();
            // Silently ignore BrokenPipe if GNOME popover closes mid-stream
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    };

    let record_and_stream = |res: TaskResult| -> TaskResult {
        {
            let mut map = completed.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(res.id.clone(), res.clone());
        }
        emit_frame(None);
        res
    };

    // Immediate frame 0 so the GNOME Shell widget renders NVMe gauges & pending chips in < 1ms!
    emit_frame(None);

    let results: Vec<TaskResult> = if args.dry_run && args.workers > 1 {
        // ULTRA-FAST CONCURRENT READ-ONLY MODE:
        // Enrich Btrfs usage concurrently with all read-only tasks on lightweight OS threads
        // so blocking I/O & subprocesses NEVER starve Rayon's CPU/FS pool or delay Frame 0!
        thread::scope(|s| {
            let db_shared = &disk_before_shared;
            let env_ref = &env_map;
            let ctx_btrfs = &ctx;
            let snap_base = disk_instant.clone();
            s.spawn(move || {
                let full = enrich_btrfs_usage(snap_base, env_ref);
                ctx_btrfs.set_btrfs_disk_snapshot(full.clone());
                *db_shared.lock().unwrap_or_else(|e| e.into_inner()) = full;
            });
            for &spec in &selected {
                let ctx_ref = &ctx;
                let rec = &record_and_stream;
                s.spawn(move || {
                    let res = execute_task(ctx_ref, spec);
                    let _ = rec(res);
                });
            }
        });
        let map = completed.lock().unwrap_or_else(|e| e.into_inner());
        selected_order
            .iter()
            .filter_map(|id| map.get(*id).cloned())
            .collect()
    } else {
        // Populate full Btrfs usage before live mutations (or single-worker check)
        {
            let full = enrich_btrfs_usage(disk_instant.clone(), &env_map);
            ctx.set_btrfs_disk_snapshot(full.clone());
            *disk_before_shared.lock().unwrap_or_else(|e| e.into_inner()) = full;
        }
        let mut out = Vec::with_capacity(selected.len());
        // Phase 1: Privileged system/drivers (strictly serial)
        for &spec in selected.iter().filter(|s| s.phase == 1) {
            out.push(record_and_stream(execute_task(&ctx, spec)));
        }
        // Phase 2: User-space (Rust chain serialized, rest bounded concurrent on OS threads)
        let p2: Vec<TaskSpec> = selected.iter().copied().filter(|s| s.phase == 2).collect();
        let is_rust = |id: &str| matches!(id, "rustup" | "cargo-deny" | "kani" | "verus");
        let rust_chain: Vec<TaskSpec> = p2.iter().copied().filter(|s| is_rust(s.id)).collect();
        let other_p2: Vec<TaskSpec> = p2.iter().copied().filter(|s| !is_rust(s.id)).collect();

        if args.workers <= 1 {
            for spec in p2 {
                out.push(record_and_stream(execute_task(&ctx, spec)));
            }
        } else {
            let p2_map: Arc<Mutex<HashMap<String, TaskResult>>> = Arc::new(Mutex::new(HashMap::new()));
            let p2_workers = args.workers.clamp(2, 16);
            let queue = Mutex::new(other_p2.into_iter());
            thread::scope(|s| {
                if !rust_chain.is_empty() {
                    let ctx_ref = &ctx;
                    let rec = &record_and_stream;
                    let map_ref = &p2_map;
                    let chain = &rust_chain;
                    s.spawn(move || {
                        for &spec in chain {
                            let r = rec(execute_task(ctx_ref, spec));
                            map_ref.lock().unwrap_or_else(|e| e.into_inner()).insert(r.id.clone(), r);
                        }
                    });
                }
                for _ in 0..p2_workers {
                    let ctx_ref = &ctx;
                    let rec = &record_and_stream;
                    let map_ref = &p2_map;
                    let q_ref = &queue;
                    s.spawn(move || {
                        loop {
                            let next = q_ref.lock().unwrap_or_else(|e| e.into_inner()).next();
                            let Some(spec) = next else { break };
                            let r = rec(execute_task(ctx_ref, spec));
                            map_ref.lock().unwrap_or_else(|e| e.into_inner()).insert(r.id.clone(), r);
                        }
                    });
                }
            });
            let guard = p2_map.lock().unwrap_or_else(|e| e.into_inner());
            for spec in &p2 {
                if let Some(r) = guard.get(spec.id) {
                    out.push(r.clone());
                }
            }
        }
        // Phase 3: Git repos & post-pull sync hooks (serial)
        for &spec in selected.iter().filter(|s| s.phase == 3) {
            out.push(record_and_stream(execute_task(&ctx, spec)));
        }
        // Phase 4: NVMe cleanup engine (serial for accurate byte accounting)
        for &spec in selected.iter().filter(|s| s.phase == 4) {
            out.push(record_and_stream(execute_task(&ctx, spec)));
        }
        out
    };

    ctx.http.flush_cache();

    let disk_before = disk_before_shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let disk_after = if args.dry_run {
        // Dry-run performs zero mutations, so reuse disk_before without a redundant btrfs spawn!
        disk_before.clone()
    } else {
        sync_filesystems();
        snapshot_disk(&env_map)
    };

    render_summary(&console, &results, &ctx, &disk_before, &disk_after);

    let report = build_report(
        &args,
        &ctx,
        &os_name,
        &host,
        &kernel,
        &disk_before,
        &disk_after,
        &results,
        Vec::new(),
    );

    // Persist UI snapshot ONLY in --stream mode, explicit --snapshot-file, or live runs
    // (preserving Gate S8 zero-mutation guarantee for plain --dry-run!).
    let snap_path: Option<PathBuf> = if args.snapshot_file.eq_ignore_ascii_case("none") {
        None
    } else if !args.snapshot_file.is_empty() {
        Some(expand_tilde(&args.snapshot_file))
    } else if stream_mode || !args.dry_run {
        let xdg_cache = env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| hp.home.join(".cache"));
        Some(xdg_cache.join("ai-control").join("updater-snapshot.json"))
    } else {
        None
    };

    if let Some(ref sp) = snap_path
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        if let Some(parent) = sp.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp_p = sp.with_file_name(format!(".upd-snap.{}.tmp", tmp_tag()));
        if fs::write(&tmp_p, format!("{pretty}\n")).is_ok() {
            let _ = fs::rename(&tmp_p, sp);
        }
    }

    if !args.json_report.is_empty()
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        let rp = expand_tilde(&args.json_report);
        if let Some(parent) = rp.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&rp, format!("{pretty}\n"));
    }

    if args.json_stdout && !stream_mode
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        let mut out = io::stdout().lock();
        if let Err(e) = writeln!(out, "{pretty}") {
            if e.kind() == io::ErrorKind::BrokenPipe {
                return EXIT_OK;
            }
        }
    }

    let failed_cnt = report
        .summary_counts
        .get(Status::Failed.as_str())
        .copied()
        .unwrap_or(0);
    if failed_cnt > 0 {
        return EXIT_PARTIAL;
    }
    let avail_cnt = report
        .summary_counts
        .get(Status::Available.as_str())
        .copied()
        .unwrap_or(0);
    if args.dry_run && args.exit_code_on_updates && avail_cnt > 0 {
        return EXIT_UPDATES_AVAILABLE;
    }
    EXIT_OK
}

fn main() {
    let args = CliArgs::parse();
    let code = run_main(args);
    std::process::exit(code);
}
