#![forbid(unsafe_code)]

mod cleaner;
mod ctx;
mod model;
mod paths;
mod report;
mod sys;
mod tasks;
#[cfg(test)]
mod tests;
mod vercmp;

use crate::cleaner::SafeCleaner;
use crate::ctx::{InheritedPath, RunContext};
use crate::model::{
    CleanupTier, CliArgs, DiskSnapshot, EXIT_CANCELLED, EXIT_FATAL, EXIT_LOCKED, EXIT_OK,
    EXIT_PARTIAL, EXIT_UPDATES_AVAILABLE, SCRIPT_VERSION, Status, TaskResult,
};
use crate::paths::{
    HostPaths, build_canonical_env, build_protected_paths, expand_tilde, parse_os_release,
};
use crate::report::{
    STREAM_COALESCE_INTERVAL, StreamEmitter, build_report, collect_cancellation_recovery_lines,
    emit_cancellation_recovery, render_summary, resolve_snapshot_path,
};
use crate::sys::{
    BtrfsProbe, CancelToken, ConcurrencyBudget, Console, HttpClient, InstanceLock, SudoSession,
    hostname_string, install_cancel_watcher, is_root, kernel_release, run_bounded_pool,
    snapshot_disk_instant, snapshot_disk_with, stdin_is_tty, stdout_is_tty, sync_filesystems,
    write_private_atomic, write_private_file_in_user_dir,
};
use crate::tasks::{TaskSpec, build_task_registry, execute_task, select_tasks};
use chrono::Local;
use clap::Parser;
use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

fn run_main(args: CliArgs) -> i32 {
    let registry = build_task_registry();
    if args.list {
        println!(
            "{:<20} {:<18} {:<6} {:<6} Name",
            "ID", "Layer", "Phase", "Sudo"
        );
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

    let eff_cleanup = args.effective_cleanup();
    let selected_ids: HashSet<&str> = selected.iter().map(|s| s.id).collect();
    if selected_ids.contains("clean-aggressive") && eff_cleanup != CleanupTier::Aggressive {
        eprintln!(
            "[ERROR] Task 'clean-aggressive' requires --cleanup aggressive (plus --confirm-aggressive non-interactively)."
        );
        return EXIT_FATAL;
    }
    let needs_aggressive_gate = (eff_cleanup == CleanupTier::Aggressive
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
            "{}",
            crate::tasks::cleanup::format_aggressive_cli_confirmation()
        );
        let _ = io::stderr().flush();
        let mut resp = String::new();
        if io::stdin().read_line(&mut resp).is_err() || resp.trim() != "AGGRESSIVE" {
            eprintln!("Aborted Tier 3 aggressive cleanup.");
            return EXIT_FATAL;
        }
    }

    let hp = HostPaths::for_home(None);
    let raw_inherited_path = InheritedPath::capture_from_process_env();
    let env_map = build_canonical_env(&hp);
    let os_rel = parse_os_release();
    let os_name = os_rel
        .get("PRETTY_NAME")
        .cloned()
        .unwrap_or_else(|| "Fedora Linux".to_string());
    let host = hostname_string();
    let kernel = kernel_release();

    // Log file resolution: zero disk writes by default in --dry-run
    let log_path_is_user_selected =
        !args.log_file.is_empty() && !args.log_file.eq_ignore_ascii_case("none");
    let log_path: Option<PathBuf> = if args.log_file.eq_ignore_ascii_case("none") {
        None
    } else if !args.log_file.is_empty() {
        Some(expand_tilde(&args.log_file))
    } else if args.dry_run {
        None
    } else {
        let ts = Local::now().format("%Y%m%d-%H%M%S");
        Some(
            hp.local_state
                .join("update-py")
                .join("runs")
                .join(format!("{ts}.log")),
        )
    };

    let stream_mode = args.stream;
    let json_quiet = args.json_stdout || stream_mode;
    let use_color = !args.no_color && env::var_os("NO_COLOR").is_none() && stdout_is_tty();
    let console = match Console::new_with_log_policy(
        use_color,
        args.quiet,
        args.verbose,
        json_quiet,
        log_path,
        !log_path_is_user_selected,
    ) {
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
            console.err(&format!(
                "Could not acquire lock {}: {e}",
                lock.path.display()
            ));
            return EXIT_FATAL;
        }
    }

    if selected.is_empty() {
        console.warn("No tasks matched the provided filters.");
        return EXIT_OK;
    }

    let cancel = CancelToken::new();
    let _cancel_guard = install_cancel_watcher(Arc::clone(&cancel), stream_mode);
    let budget = ConcurrencyBudget::new(args.workers.max(1));

    let sudo = Arc::new(SudoSession::new(!args.no_sudo && !args.dry_run));
    let priv_names: Vec<&str> = selected
        .iter()
        .filter(|s| s.requires_sudo)
        .map(|s| s.id)
        .collect();
    if !priv_names.is_empty() && !args.dry_run && !args.no_sudo {
        sudo.acquire(&console, &priv_names);
    }

    // Ultra-fast (~15 us) instant statvfs disk snapshot so Frame 0 emits in < 1ms.
    // Exact Btrfs usage is populated via a single shared `BtrfsProbe` (zero duplicate btrfs calls).
    let disk_instant = snapshot_disk_instant();
    let disk_before_shared = Arc::new(Mutex::new(disk_instant.clone()));
    let btrfs_probe = Arc::new(BtrfsProbe::new());

    let cleaner = SafeCleaner::new(
        build_protected_paths(&hp),
        env_map.clone(),
        Arc::clone(&console),
        args.dry_run,
        Arc::clone(&cancel),
    );
    let xdg_cache_root = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| hp.home.join(".cache"));
    let http_cache_path = xdg_cache_root.join("ai-control").join("http-cache.json");
    let allow_cache_write = stream_mode || !args.dry_run;
    let http = HttpClient::new_configured(args.dry_run, Some(http_cache_path), allow_cache_write)
        .with_concurrency(Arc::clone(&budget), Arc::clone(&cancel));
    let ctx = Arc::new(RunContext::new(
        args.clone(),
        hp.clone(),
        os_rel,
        env_map.clone(),
        raw_inherited_path,
        Arc::clone(&console),
        Arc::clone(&sudo),
        cleaner,
        http,
        Arc::clone(&cancel),
        Arc::clone(&budget),
        Arc::clone(&btrfs_probe),
    ));

    let mode_str = if args.dry_run {
        "CHECK / DRY-RUN".to_string()
    } else {
        format!("UPDATE + CLEANUP ({})", eff_cleanup.as_str())
    };
    console.info(&console.bold(&format!(
        "==> ai-control-updater v{SCRIPT_VERSION} [{mode_str}] ({} tasks)",
        selected.len()
    )));

    let selected_order: Vec<&'static str> = selected.iter().map(|s| s.id).collect();
    let emitter = StreamEmitter::new(
        stream_mode,
        selected_order.clone(),
        STREAM_COALESCE_INTERVAL,
    );

    let make_report =
        |ordered: &[TaskResult], pending: Vec<String>, final_disk: Option<&DiskSnapshot>| {
            let cur_before = disk_before_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            build_report(
                &args,
                &ctx,
                &os_name,
                &host,
                &kernel,
                &cur_before,
                final_disk.unwrap_or(&cur_before),
                ordered,
                pending,
                &selected_order,
            )
        };

    // Immediate Frame 0 so the GNOME Shell widget renders NVMe gauges & pending chips in < 1ms.
    emitter.emit_frame_zero(Some(&cancel), |ordered, pending| {
        make_report(ordered, pending, None)
    });

    let results: Vec<TaskResult> = if args.dry_run {
        // Bounded concurrent read-only check mode honoring `--workers` + cooperative cancellation.
        let max_workers = args.workers.max(1);
        thread::scope(|s| {
            let db_shared = &disk_before_shared;
            let env_ref = &env_map;
            let probe_ref = &btrfs_probe;
            let snap_base = disk_instant.clone();
            let cancel_btrfs = &cancel;
            let budget_btrfs = &budget;
            s.spawn(move || {
                if !cancel_btrfs.is_cancelled() {
                    let full = probe_ref.get_or_probe(
                        snap_base,
                        env_ref,
                        Some(cancel_btrfs),
                        Some(budget_btrfs),
                    );
                    *db_shared.lock().unwrap_or_else(|e| e.into_inner()) = full;
                }
            });

            run_bounded_pool(selected.clone(), max_workers, Some(&cancel), |&spec| {
                let res = execute_task(&ctx, spec);
                emitter.record_and_maybe_emit(res, Some(&cancel), |ordered, pending| {
                    make_report(ordered, pending, None)
                });
            });
        });
        emitter.ordered_results()
    } else {
        // Populate full Btrfs usage once before live mutations
        {
            let full = btrfs_probe.get_or_probe(
                disk_instant.clone(),
                &env_map,
                Some(&cancel),
                Some(&budget),
            );
            *disk_before_shared.lock().unwrap_or_else(|e| e.into_inner()) = full;
        }
        let mut out = Vec::with_capacity(selected.len());
        let run_one = |spec: TaskSpec| -> TaskResult {
            let res = execute_task(&ctx, spec);
            emitter.record_and_maybe_emit(res, Some(&cancel), |ordered, pending| {
                make_report(ordered, pending, None)
            })
        };

        // Phase 1: Privileged system/drivers (strictly serial)
        for &spec in selected.iter().filter(|s| s.phase == 1) {
            if cancel.is_cancelled() {
                break;
            }
            out.push(run_one(spec));
        }

        // Phase 2: User-space (Rust chain serialized, rest strictly bounded to `--workers`)
        if !cancel.is_cancelled() {
            let p2: Vec<TaskSpec> = selected.iter().copied().filter(|s| s.phase == 2).collect();
            let is_rust = |id: &str| matches!(id, "rustup" | "cargo-deny" | "kani" | "verus");
            let rust_chain: Vec<TaskSpec> = p2.iter().copied().filter(|s| is_rust(s.id)).collect();
            let other_p2: Vec<TaskSpec> = p2.iter().copied().filter(|s| !is_rust(s.id)).collect();

            if args.workers <= 1 {
                for spec in p2 {
                    if cancel.is_cancelled() {
                        break;
                    }
                    out.push(run_one(spec));
                }
            } else {
                let p2_map: Mutex<HashMap<String, TaskResult>> = Mutex::new(HashMap::new());
                let total_budget = args.workers.clamp(2, 16);
                let other_workers = if rust_chain.is_empty() {
                    total_budget
                } else {
                    (total_budget - 1).max(1)
                };
                thread::scope(|s| {
                    if !rust_chain.is_empty() {
                        let map_ref = &p2_map;
                        let chain = &rust_chain;
                        let run_ref = &run_one;
                        let cancel_ref = &cancel;
                        s.spawn(move || {
                            for &spec in chain {
                                if cancel_ref.is_cancelled() {
                                    break;
                                }
                                let r = run_ref(spec);
                                map_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(r.id.clone(), r);
                            }
                        });
                    }
                    let other_results =
                        run_bounded_pool(other_p2, other_workers, Some(&cancel), |&spec| {
                            run_one(spec)
                        });
                    let mut guard = p2_map.lock().unwrap_or_else(|e| e.into_inner());
                    for r in other_results {
                        guard.insert(r.id.clone(), r);
                    }
                });
                let guard = p2_map.lock().unwrap_or_else(|e| e.into_inner());
                for spec in &p2 {
                    if let Some(r) = guard.get(spec.id) {
                        out.push(r.clone());
                    }
                }
            }
        }

        // Phase 3: Git repos & post-pull sync hooks (serial)
        for &spec in selected.iter().filter(|s| s.phase == 3) {
            if cancel.is_cancelled() {
                break;
            }
            out.push(run_one(spec));
        }

        // Phase 4: NVMe cleanup engine (serial for accurate byte accounting)
        for &spec in selected.iter().filter(|s| s.phase == 4) {
            if cancel.is_cancelled() {
                break;
            }
            out.push(run_one(spec));
        }
        out
    };

    if cancel.is_cancelled() {
        return finalize_cancelled_run(
            &cancel,
            &emitter,
            &console,
            &results,
            &ctx.action_notices(),
            &mut io::stderr().lock(),
            &mut io::stdout().lock(),
            |ordered, pending| make_report(ordered, pending, None),
        );
    }

    ctx.http.flush_cache();

    let disk_before = disk_before_shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let disk_after = if args.dry_run {
        disk_before.clone()
    } else {
        // R18-11: Skip redundant global `sync()` when every task was a no-op!
        if should_sync_after_run(args.dry_run, &results) {
            sync_filesystems();
        }
        snapshot_disk_with(&env_map, Some(&cancel), Some(&budget))
    };

    // Emit final authoritative NDJSON frame (with completed Btrfs/post-sync disk accounting)
    emitter.emit_final(Some(&cancel), |ordered, pending| {
        make_report(ordered, pending, Some(&disk_after))
    });

    if cancel.is_cancelled() {
        return finalize_cancelled_run(
            &cancel,
            &emitter,
            &console,
            &results,
            &ctx.action_notices(),
            &mut io::stderr().lock(),
            &mut io::stdout().lock(),
            |ordered, pending| make_report(ordered, pending, Some(&disk_after)),
        );
    }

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
        &selected_order,
    );

    let explicit_snapshot =
        !args.snapshot_file.is_empty() && !args.snapshot_file.eq_ignore_ascii_case("none");
    if let Some(ref sp) = resolve_snapshot_path(&args, &hp, stream_mode, false)
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        let payload = format!("{pretty}\n");
        let write_res = if explicit_snapshot {
            write_private_file_in_user_dir(sp, payload.as_bytes())
        } else {
            write_private_atomic(sp, payload.as_bytes())
        };
        if let Err(e) = write_res
            && explicit_snapshot
        {
            eprintln!("[ERROR] Failed to write snapshot {}: {e}", sp.display());
            return EXIT_FATAL;
        }
    }

    if !args.json_report.is_empty()
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        let rp = expand_tilde(&args.json_report);
        if let Err(e) = write_private_file_in_user_dir(&rp, format!("{pretty}\n").as_bytes()) {
            eprintln!("[ERROR] Failed to write JSON report {}: {e}", rp.display());
            return EXIT_FATAL;
        }
    }

    if args.json_stdout
        && !stream_mode
        && let Ok(pretty) = serde_json::to_string_pretty(&report)
    {
        let mut out = io::stdout().lock();
        if let Err(e) = writeln!(out, "{pretty}")
            && e.kind() == io::ErrorKind::BrokenPipe
        {
            return EXIT_OK;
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

/// Finalize a cancelled run (R19-05 / R20-03):
/// - ALWAYS persists secret-redacted cancellation/quarantine recovery guidance to the configured
///   log file — INCLUDING when cancellation was triggered by `BrokenPipe`!
/// - On `BrokenPipe`, keeps stdout/stderr completely quiet and returns `EXIT_OK`.
/// - On signal cancellation, emits a final cancelled `--stream` frame and writes recovery lines
///   to `stderr_writer` before returning `EXIT_CANCELLED`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_cancelled_run<WStd, WStream, F>(
    cancel: &CancelToken,
    emitter: &StreamEmitter,
    console: &Console,
    results: &[TaskResult],
    notices: &[String],
    stderr_writer: &mut WStd,
    stream_writer: &mut WStream,
    build_report: F,
) -> i32
where
    WStd: Write,
    WStream: Write,
    F: FnOnce(&[TaskResult], Vec<String>) -> crate::model::Report,
{
    let recovery_lines = collect_cancellation_recovery_lines(results, notices);
    for line in &recovery_lines {
        console.log_only(&format!("cancelled — recovery: {line}"));
    }
    if cancel.is_broken_pipe() {
        return EXIT_OK;
    }
    emitter.emit_cancelled_with(stream_writer, cancel, build_report);
    let _ = emit_cancellation_recovery(stderr_writer, results, notices);
    EXIT_CANCELLED
}

/// Decide whether a final global `sync()` is warranted after a run (R18-11):
/// skip expensive whole-system `sync()` in dry-run OR when every task was a no-op
/// (`UpToDate` / `Skipped` / `Deferred` / `Failed` with zero reclaimed bytes)!
pub(crate) fn should_sync_after_run(dry_run: bool, results: &[TaskResult]) -> bool {
    !dry_run
        && results
            .iter()
            .any(|r| matches!(r.status, Status::Updated | Status::Cleaned) || r.reclaimed_bytes > 0)
}

fn main() {
    let args = CliArgs::parse();
    let code = run_main(args);
    std::process::exit(code);
}
