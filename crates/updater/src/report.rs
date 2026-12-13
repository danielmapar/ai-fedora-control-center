use crate::ctx::RunContext;
use crate::model::{
    CliArgs, DiskSnapshot, Report, SCHEMA_VERSION, SCRIPT_VERSION, TaskResult, fmt_bytes,
    fmt_signed_bytes,
};
use crate::paths::{HostPaths, expand_tilde};
use crate::sys::{CancelToken, Console, redact_secrets, sanitize_task_result};
use crate::tasks::cleanup::build_cleanup_tier_plan;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default NDJSON intermediate frame coalescing interval (~120 ms).
/// Frame 0 and the final frame are always emitted; small runs (<= 3 tasks) emit every frame.
pub const STREAM_COALESCE_INTERVAL: Duration = Duration::from_millis(120);

#[allow(clippy::too_many_arguments)]
pub fn build_report(
    args: &CliArgs,
    ctx: &RunContext,
    os_name: &str,
    host: &str,
    kernel: &str,
    disk_before: &DiskSnapshot,
    disk_after: &DiskSnapshot,
    results: &[TaskResult],
    pending: Vec<String>,
    requested_task_ids: &[&str],
) -> Report {
    let sanitized_results: Vec<TaskResult> = results.iter().map(sanitize_task_result).collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in &sanitized_results {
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
    let repo_counts = ctx.repo_counts();
    let podman_tiers = ctx.podman_tier_breakdown();
    let cleanup_tier_plan = build_cleanup_tier_plan(&sanitized_results, podman_tiers.as_ref());

    Report {
        schema_version: SCHEMA_VERSION,
        script_version: SCRIPT_VERSION.to_string(),
        timestamp_utc: Utc::now().to_rfc3339(),
        generated_at,
        host: redact_secrets(host),
        os_name: redact_secrets(os_name),
        kernel_running: redact_secrets(kernel),
        mode: if args.dry_run {
            "dry-run".to_string()
        } else {
            "live".to_string()
        },
        cleanup_tier: args.effective_cleanup().as_str().to_string(),
        pending,
        reboot_required: ctx.reboot_required.load(Ordering::Relaxed),
        reboot_reasons: ctx
            .reboot_reasons()
            .into_iter()
            .map(|s| redact_secrets(&s))
            .collect(),
        services_to_restart: ctx
            .services_to_restart()
            .into_iter()
            .map(|s| redact_secrets(&s))
            .collect(),
        action_notices: ctx
            .action_notices()
            .into_iter()
            .map(|s| redact_secrets(&s))
            .collect(),
        manual_sudo_commands: ctx
            .sudo
            .manual_commands()
            .into_iter()
            .map(|s| redact_secrets(&s))
            .collect(),
        summary_counts: counts,
        disk_before: disk_before.clone(),
        disk_after: disk_after.clone(),
        net_root_reclaimed_bytes: net_root,
        net_boot_reclaimed_bytes: net_boot,
        is_subset_run: args.is_subset_run(),
        requested_task_ids: requested_task_ids
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        repos_total: repo_counts.total,
        repos_behind: repo_counts.behind,
        repos_skipped: repo_counts.skipped,
        repos_failed: repo_counts.failed,
        cleanup_tier_plan,
        results: sanitized_results,
    }
}

/// Resolve snapshot persistence path while preserving Gate S8 (zero disk writes in plain `--dry-run`)
/// and AC-UI-3 (subset `--only` / `--skip` / `--cleanup-only` runs NEVER overwrite the full dashboard snapshot).
pub fn resolve_snapshot_path(
    args: &CliArgs,
    hp: &HostPaths,
    stream_mode: bool,
    cancelled: bool,
) -> Option<PathBuf> {
    if cancelled {
        return None;
    }
    if args.snapshot_file.eq_ignore_ascii_case("none") {
        return None;
    }
    if !args.snapshot_file.is_empty() {
        return Some(expand_tilde(&args.snapshot_file));
    }
    if stream_mode || !args.dry_run {
        let xdg_cache = env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| hp.home.join(".cache"));
        let filename = if args.is_subset_run() {
            "updater-subset-snapshot.json"
        } else {
            "updater-snapshot.json"
        };
        return Some(xdg_cache.join("ai-control").join(filename));
    }
    None
}

struct StreamState {
    completed: HashMap<String, TaskResult>,
    last_emit: Option<Instant>,
    emitted_final: bool,
}

/// Thread-safe, strictly-ordered, coalescing NDJSON frame emitter for `--stream` mode.
pub struct StreamEmitter {
    enabled: bool,
    selected_order: Vec<&'static str>,
    coalesce_interval: Duration,
    state: Mutex<StreamState>,
}

impl StreamEmitter {
    pub fn new(
        enabled: bool,
        selected_order: Vec<&'static str>,
        coalesce_interval: Duration,
    ) -> Self {
        Self {
            enabled,
            selected_order,
            coalesce_interval,
            state: Mutex::new(StreamState {
                completed: HashMap::new(),
                last_emit: None,
                emitted_final: false,
            }),
        }
    }

    pub fn ordered_results(&self) -> Vec<TaskResult> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.selected_order
            .iter()
            .filter_map(|id| g.completed.get(*id).cloned())
            .collect()
    }

    fn snapshot_ordered_and_pending(&self, g: &StreamState) -> (Vec<TaskResult>, Vec<String>) {
        let ordered: Vec<TaskResult> = self
            .selected_order
            .iter()
            .filter_map(|id| g.completed.get(*id).cloned())
            .collect();
        let pending: Vec<String> = self
            .selected_order
            .iter()
            .filter(|id| !g.completed.contains_key(**id))
            .map(|id| (*id).to_string())
            .collect();
        (ordered, pending)
    }

    fn write_json_line<W: Write>(writer: &mut W, report: &Report, cancel: Option<&CancelToken>) {
        if let Ok(line) = serde_json::to_string(report) {
            if let Err(e) = writeln!(writer, "{line}") {
                if e.kind() == io::ErrorKind::BrokenPipe
                    && let Some(c) = cancel
                {
                    c.trigger_broken_pipe();
                }
                return;
            }
            if let Err(e) = writer.flush()
                && e.kind() == io::ErrorKind::BrokenPipe
                && let Some(c) = cancel
            {
                c.trigger_broken_pipe();
            }
        }
    }

    /// Immediately emit Frame 0 (all selected tasks pending) so the UI renders in < 1 ms.
    pub fn emit_frame_zero_with<W, F>(&self, writer: &mut W, cancel: Option<&CancelToken>, build: F)
    where
        W: Write,
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        if !self.enabled {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (ordered, pending) = self.snapshot_ordered_and_pending(&g);
        let report = build(&ordered, pending);
        Self::write_json_line(writer, &report, cancel);
        g.last_emit = Some(Instant::now());
    }

    /// Record a completed task result and emit a coalesced intermediate NDJSON frame if due.
    /// Final completion frame (`pending.is_empty()`) is deferred to `emit_final_with` so it
    /// always carries the finalized `disk_before`/`disk_after` Btrfs figures.
    pub fn record_and_maybe_emit_with<W, F>(
        &self,
        res: TaskResult,
        writer: &mut W,
        cancel: Option<&CancelToken>,
        build: F,
    ) -> TaskResult
    where
        W: Write,
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        let sanitized = sanitize_task_result(&res);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.completed.insert(sanitized.id.clone(), sanitized.clone());
        if !self.enabled || cancel.is_some_and(|c| c.is_cancelled()) {
            return sanitized;
        }
        let is_complete = g.completed.len() >= self.selected_order.len();
        if is_complete {
            // Defer final frame to `emit_final_with` to include finalized disk accounting
            // and avoid duplicate final frames.
            return sanitized;
        }
        let small_run = self.selected_order.len() <= 3;
        let due = small_run
            || g.last_emit
                .is_none_or(|t| t.elapsed() >= self.coalesce_interval);
        if due {
            let (ordered, pending) = self.snapshot_ordered_and_pending(&g);
            let report = build(&ordered, pending);
            Self::write_json_line(writer, &report, cancel);
            g.last_emit = Some(Instant::now());
        }
        sanitized
    }

    /// Guarantee that the final complete frame (`pending: []`) is emitted exactly once.
    pub fn emit_final_with<W, F>(&self, writer: &mut W, cancel: Option<&CancelToken>, build: F)
    where
        W: Write,
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        if !self.enabled || cancel.is_some_and(|c| c.is_cancelled()) {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.emitted_final {
            return;
        }
        let (ordered, _) = self.snapshot_ordered_and_pending(&g);
        let report = build(&ordered, Vec::new());
        Self::write_json_line(writer, &report, cancel);
        g.last_emit = Some(Instant::now());
        g.emitted_final = true;
    }

    pub fn emit_frame_zero<F>(&self, cancel: Option<&CancelToken>, build: F)
    where
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        let mut out = io::stdout().lock();
        self.emit_frame_zero_with(&mut out, cancel, build);
    }

    pub fn record_and_maybe_emit<F>(
        &self,
        res: TaskResult,
        cancel: Option<&CancelToken>,
        build: F,
    ) -> TaskResult
    where
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        let mut out = io::stdout().lock();
        self.record_and_maybe_emit_with(res, &mut out, cancel, build)
    }

    /// Emit a final cancellation NDJSON frame when cancelled by signal (NOT `BrokenPipe`!) so
    /// `--stream` consumers receive sanitized task errors and quarantine recovery guidance (R19-05).
    pub fn emit_cancelled_with<W, F>(&self, writer: &mut W, cancel: &CancelToken, build: F)
    where
        W: Write,
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        if !self.enabled || cancel.is_broken_pipe() {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.emitted_final {
            return;
        }
        let (ordered, pending) = self.snapshot_ordered_and_pending(&g);
        let report = build(&ordered, pending);
        Self::write_json_line(writer, &report, Some(cancel));
        g.last_emit = Some(Instant::now());
        g.emitted_final = true;
    }

    pub fn emit_final<F>(&self, cancel: Option<&CancelToken>, build: F)
    where
        F: FnOnce(&[TaskResult], Vec<String>) -> Report,
    {
        let mut out = io::stdout().lock();
        self.emit_final_with(&mut out, cancel, build);
    }
}

/// Extract deduplicated, secret-redacted cancellation recovery lines from recorded task results
/// and context notices so rollback/quarantine/SIGKILL recovery guidance is NEVER silently dropped
/// before exiting with `EXIT_CANCELLED` (R19-05).
pub fn collect_cancellation_recovery_lines(
    results: &[TaskResult],
    notices: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut push_unique = |raw: &str| {
        let cleaned = redact_secrets(raw).trim().to_string();
        if !cleaned.is_empty() && !lines.contains(&cleaned) {
            lines.push(cleaned);
        }
    };
    for r in results {
        if let Some(ref err) = r.error {
            push_unique(&format!("[{}] {err}", r.id));
        }
    }
    for n in notices {
        let lower = n.to_ascii_lowercase();
        if lower.contains("quarantine")
            || lower.contains("rollback")
            || lower.contains("partial cleanup")
            || lower.contains(".ai-control-rm-")
            || lower.contains("sigkill")
            || lower.contains("cancelled")
        {
            push_unique(n);
        }
    }
    lines
}

/// Write sanitized cancellation recovery guidance to `writer` (ignoring `BrokenPipe` cleanly)
/// before returning `EXIT_CANCELLED` (R19-05). Returns the emitted recovery lines.
pub fn emit_cancellation_recovery<W: Write>(
    writer: &mut W,
    results: &[TaskResult],
    notices: &[String],
) -> Vec<String> {
    let lines = collect_cancellation_recovery_lines(results, notices);
    for line in &lines {
        if let Err(e) = writeln!(writer, "ai-control-updater: cancelled — recovery: {line}") {
            if e.kind() == io::ErrorKind::BrokenPipe {
                break;
            }
            break;
        }
    }
    let _ = writer.flush();
    lines
}

pub fn render_summary(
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
        format!("LIVE (cleanup={})", ctx.args.effective_cleanup().as_str())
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
        let r = sanitize_task_result(r);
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
            println!(
                "    Btrfs phys:    currently {} physical used",
                fmt_bytes(bu)
            );
        }
        println!(
            "    /boot (ext4):  currently {} available",
            fmt_bytes(disk_before.boot_avail_bytes)
        );
        println!(
            "    Estimated apparent reclaimable: ~{}",
            fmt_bytes(est_total)
        );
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
        println!(
            "    Reported apparent cleaned:      ~{}",
            fmt_bytes(app_total)
        );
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
            println!(
                "{}",
                console.yellow(&format!("    * Service restart suggested: {s}"))
            );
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
                println!("        {}", redact_secrets(mc));
            }
        }
    }
    if let Some(ref lp) = console.log_path {
        println!(
            "{}",
            console.dim(&format!("\n  Full log saved to: {}", lp.display()))
        );
    }
    println!("{}", console.bold(&rule));
}
