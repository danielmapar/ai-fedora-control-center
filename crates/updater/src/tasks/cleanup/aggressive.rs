use crate::cleaner::apparent_size_bytes;
use crate::ctx::{RunContext, snip};
use crate::model::{DOWNLOADS_INSTALLER_EXTS, Status, TaskResult, fmt_bytes, parse_version_tuple};
use crate::paths::{DNF5_BIN, RPM_BIN, SUDO_BIN};
use crate::sys::kernel_release;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

const GIB: u64 = 1024 * 1024 * 1024;

/// Pure kernel-pruning selection rule:
/// - Keep at least the 2 newest installed kernels (+ rescue).
/// - Never prune if the running kernel is NOT one of the 2 newest (protects running kernel!).
/// - Never include the running kernel in the returned prune list.
pub fn select_prunable_kernels(installed_kernels: &[String], running_kernel: &str) -> Vec<String> {
    let mut kernels: Vec<String> = installed_kernels
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    kernels.sort_by_key(|k| parse_version_tuple(k));
    if kernels.len() <= 2 {
        return Vec::new();
    }
    if !kernels[kernels.len() - 2..]
        .iter()
        .any(|k| k == running_kernel)
    {
        return Vec::new();
    }
    kernels[..kernels.len() - 2]
        .iter()
        .filter(|k| k.as_str() != running_kernel)
        .cloned()
        .collect()
}

/// R16-10 / R17-12: Strictly verify follow-up `rpm -q <nevra>` confirmed-absence diagnostics.
/// Returns `true` ONLY when output is non-truncated, exit status is `1`, `stderr` is literally
/// empty (`""`), and `stdout` is literally `package <nevra> is not installed` (with at most one
/// single trailing `\n` — zero extra blank lines or whitespace!).
pub(crate) fn is_confirmed_rpm_absent(
    nevra: &str,
    code: i32,
    stdout: &str,
    stderr: &str,
    truncated: bool,
) -> bool {
    if truncated || code != 1 || !stderr.is_empty() {
        return false;
    }
    let expected = format!("package {nevra} is not installed");
    stdout == expected || stdout == format!("{expected}\n")
}

pub fn task_cleanup_aggressive(ctx: &RunContext) -> TaskResult {
    task_cleanup_aggressive_with_rpm(ctx, RPM_BIN)
}

pub(crate) fn task_cleanup_aggressive_with_rpm(ctx: &RunContext, rpm_bin: &str) -> TaskResult {
    let tier = ctx.args.effective_cleanup();
    if tier.rank() < 3 {
        return TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggressive reclamation (opt-in)",
            Status::Skipped,
        )
        .with_note(format!("Skipped (--cleanup {})", tier.as_str()));
    }

    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut scan_issues = Vec::new();
    let mut reclaimed = 0u64;
    let mut lrm_cnt = 0usize;
    let mut dl_cnt = 0usize;
    let mut prunable_kernel_count = 0usize;
    let scratch_age = ctx.args.scratch_age;

    // 1. lab-rust-migration HIDDEN scratch dirs ONLY (trusted base root = hp.lab_rust_migration)
    // R11-03 / R15-12: Bounded aged/no-Git inventory-verified deletion; distinguish NotFound from
    // permission/I/O errors!
    let lrm = &ctx.hp.lab_rust_migration;
    let lrm_is_dir = match fs::symlink_metadata(lrm) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            let msg = format!("cannot stat {}: {e}", lrm.display());
            if ctx.dry_run {
                scan_issues.push(msg);
            } else {
                errors.push(msg);
            }
            false
        }
    };
    if lrm_is_dir {
        let mut lrm_sz = 0u64;
        let mut deferred_lrm_sz = 0u64;
        for hidden_name in [
            ".tmp",
            ".preflight",
            ".review_snaps",
            ".stage_a",
            ".reviews",
        ] {
            if ctx.is_cancelled() {
                errors.push("clean-aggressive cancelled".to_string());
                break;
            }
            let cand = lrm.join(hidden_name);
            let cand_is_dir = match fs::symlink_metadata(&cand) {
                Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    let msg = format!("cannot stat {hidden_name}: {e}");
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    false
                }
            };
            if !cand_is_dir {
                continue;
            }
            match ctx.cleaner.safe_delete_aged_no_git(
                &cand,
                std::slice::from_ref(lrm),
                scratch_age,
                false,
            ) {
                Ok((true, sz, _)) => {
                    lrm_sz = lrm_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                    lrm_cnt = lrm_cnt.saturating_add(1);
                }
                Ok((false, _, _)) => {
                    let sz_def = apparent_size_bytes(&cand);
                    if sz_def >= GIB {
                        deferred_lrm_sz = deferred_lrm_sz.saturating_add(sz_def);
                    }
                }
                Err(e) if e.is_actionable() => {
                    if !ctx.dry_run {
                        errors.push(format!("{hidden_name}: {}", e.message));
                    } else {
                        scan_issues.push(format!("{hidden_name}: {}", e.message));
                        notes.push(format!("Skipped {hidden_name}: {e}"));
                    }
                }
                Err(e) => notes.push(format!("Skipped {hidden_name}: {e}")),
            }
        }
        if lrm_sz > 0 {
            notes.push(format!(
                "lab-rust-migration hidden scratch (evidence preserved): {}",
                fmt_bytes(lrm_sz)
            ));
        }
        if deferred_lrm_sz >= GIB {
            notes.push(format!(
                "Deferred recent lab-rust-migration scratch (<{scratch_age:.0}d): {} (override with --scratch-age)",
                fmt_bytes(deferred_lrm_sz)
            ));
        }
    }

    // 2. Old kernel pruning (keep >= 2 regular kernels + rescue; never remove running kernel)
    // R14-10: Distinguish failed/timed-out/truncated `rpm` queries from empty kernel inventories!
    let mut kernels_prunable = false;
    let mut kernels_pruned = false;
    let mut kernel_incomplete_reason: Option<String> = None;
    let k_p = ctx.run(
        &[
            rpm_bin,
            "-q",
            "kernel-core",
            "--qf",
            "%{VERSION}-%{RELEASE}.%{ARCH}\n",
        ],
        15.0,
    );
    if k_p.code != 0 || k_p.truncated {
        let reason = if k_p.truncated {
            "rpm kernel-core inventory truncated".to_string()
        } else if k_p.code == 124 {
            "rpm kernel-core query timed out".to_string()
        } else {
            format!(
                "rpm kernel-core query failed (rc={}): {}",
                k_p.code,
                snip(&k_p.stderr, 120)
            )
        };
        if ctx.dry_run {
            notes.push(format!("Old kernel inventory incomplete: {reason}"));
            kernel_incomplete_reason = Some(reason);
        } else {
            errors.push(reason);
        }
    } else {
        let mut kernels: Vec<String> = k_p
            .stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        kernels.sort_by_key(|k| parse_version_tuple(k));
        let running_k = kernel_release();
        let old_evrs = select_prunable_kernels(&kernels, &running_k);
        if !old_evrs.is_empty() {
            let mut explicit_pkgs: Vec<String> = Vec::new();
            let mut rpm_env = ctx.env.clone();
            rpm_env.insert("LC_ALL".to_string(), "C".to_string());
            rpm_env.insert("LANG".to_string(), "C".to_string());
            let mut sub_query_errored = false;
            'evr_loop: for evr in &old_evrs {
                for prefix in [
                    "kernel",
                    "kernel-core",
                    "kernel-modules",
                    "kernel-modules-core",
                    "kernel-modules-extra",
                    "kernel-devel",
                ] {
                    let nevra = format!("{prefix}-{evr}");
                    // R15-11 / R16-10: Run `rpm -q <nevra>` WITHOUT `--quiet` (under LC_ALL=C) so
                    // confirmed package absence (`rc == 1`, empty stderr, exact single stdout line
                    // `package <nevra> is not installed`, `!truncated`) is strictly distinguished
                    // from rpmdb errors, mixed diagnostics, mismatched package names, or timeouts!
                    let q = ctx.run_with_env(&[rpm_bin, "-q", &nevra], &rpm_env, None, 10.0);
                    if q.truncated {
                        let reason = format!("rpm query output truncated for {nevra}");
                        if ctx.dry_run {
                            notes.push(format!("Old kernel inventory incomplete: {reason}"));
                            kernel_incomplete_reason = Some(reason);
                        } else {
                            errors.push(reason);
                        }
                        sub_query_errored = true;
                        break 'evr_loop;
                    }
                    if q.code == 0 && q.stderr.is_empty() {
                        explicit_pkgs.push(nevra);
                    } else if is_confirmed_rpm_absent(
                        &nevra,
                        q.code,
                        &q.stdout,
                        &q.stderr,
                        q.truncated,
                    ) {
                        // Confirmed companion package not installed
                    } else {
                        let detail = if !q.stderr.trim().is_empty() {
                            snip(&q.stderr, 120)
                        } else {
                            snip(&q.stdout, 120)
                        };
                        let reason =
                            format!("rpm query for {nevra} failed (rc={}): {detail}", q.code);
                        if ctx.dry_run {
                            notes.push(format!("Old kernel inventory incomplete: {reason}"));
                            kernel_incomplete_reason = Some(reason);
                        } else {
                            errors.push(reason);
                        }
                        sub_query_errored = true;
                        break 'evr_loop;
                    }
                }
            }
            if !sub_query_errored && !explicit_pkgs.is_empty() {
                kernels_prunable = true;
                prunable_kernel_count = old_evrs.len();
                if ctx.dry_run {
                    notes.push(format!(
                        "[dry-run] Would prune {} old kernel(s) ({} RPMs) keeping {:?}",
                        old_evrs.len(),
                        explicit_pkgs.len(),
                        &kernels[kernels.len().saturating_sub(2)..]
                    ));
                } else if ctx.sudo.is_available() && !ctx.is_cancelled() {
                    let mut argv = vec![SUDO_BIN, DNF5_BIN, "remove", "-y", "--"];
                    argv.extend(explicit_pkgs.iter().map(String::as_str));
                    let rm_k = ctx.run(&argv, 300.0);
                    if rm_k.code != 0 {
                        errors.push(format!(
                            "dnf5 old kernel removal failed: {}",
                            snip(&rm_k.stderr, 140)
                        ));
                    } else {
                        kernels_pruned = true;
                        notes.push(format!(
                            "Pruned {} old kernel(s) ({})",
                            old_evrs.len(),
                            crate::tasks::cleanup::KERNEL_RETENTION_DESC
                        ));
                    }
                } else {
                    kernel_incomplete_reason = Some("old kernel pruning requires sudo".to_string());
                    ctx.sudo.add_manual_command(format!(
                        "sudo dnf5 remove -y -- {}",
                        explicit_pkgs.join(" ")
                    ));
                    notes.push("Old kernel pruning skipped (no sudo)".to_string());
                }
            }
        }
    }

    // 3. Installer-only Downloads pruning (>30d, strictly {.rpm, .deb, .AppImage, .iso})
    // R11-05 / R15-12: Strict descriptor-relative `S_ISREG` + `(dev, ino)` + `>=30d` verification,
    // and distinguish `ErrorKind::NotFound` from permission/I/O errors!
    let dl = &ctx.hp.downloads;
    let dl_is_dir = match fs::symlink_metadata(dl) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            let msg = format!("cannot stat Downloads ({}): {e}", dl.display());
            if ctx.dry_run {
                scan_issues.push(msg);
            } else {
                errors.push(msg);
            }
            false
        }
    };
    if dl_is_dir {
        let mut dl_sz = 0u64;
        let mut items: Vec<PathBuf> = Vec::new();
        match fs::read_dir(dl) {
            Ok(rd) => {
                for entry_res in rd {
                    match entry_res {
                        Ok(e) => items.push(e.path()),
                        Err(e) => {
                            let msg = format!("cannot read Downloads entry: {e}");
                            if ctx.dry_run {
                                scan_issues.push(msg);
                            } else {
                                errors.push(msg);
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let msg = format!("cannot read Downloads ({}): {e}", dl.display());
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
            }
        }
        items.sort();
        for item in items {
            if ctx.is_cancelled() {
                errors.push("clean-aggressive cancelled".to_string());
                break;
            }
            let st = match fs::symlink_metadata(&item) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    let msg = format!("cannot stat Downloads entry {}: {e}", item.display());
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                    continue;
                }
            };
            if !st.is_file() {
                continue;
            }
            let ext = item
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !DOWNLOADS_INSTALLER_EXTS.contains(&ext.as_str()) {
                continue;
            }
            match ctx.cleaner.safe_delete_aged_regular_file(
                &item,
                std::slice::from_ref(dl),
                30.0,
                Some((st.dev(), st.ino())),
            ) {
                Ok((true, sz, _)) => {
                    dl_sz = dl_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                    dl_cnt += 1;
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    let msg = format!("Downloads ({}): {}", item.display(), e.message);
                    if ctx.dry_run {
                        scan_issues.push(msg);
                    } else {
                        errors.push(msg);
                    }
                }
                Err(_) => {}
            }
        }
        if dl_cnt > 0 {
            notes.push(format!(
                "Downloads installers (>30d, {dl_cnt} files): {}",
                fmt_bytes(dl_sz)
            ));
        }
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-aggressive",
            "cleanup-aggressive",
            "Aggressive reclamation (opt-in)",
            Status::Failed,
        )
        .with_sudo(true)
        .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
        .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
        .with_failed_count(errors.len())
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let combined_defer: Option<String> = match (kernel_incomplete_reason, scan_issues.is_empty()) {
        (Some(k), true) => Some(k),
        (Some(k), false) => Some(format!("{k}; {}", scan_issues.join("; "))),
        (None, false) => Some(format!("incomplete scan: {}", scan_issues.join("; "))),
        (None, true) => None,
    };
    let has_work = if ctx.dry_run {
        reclaimed > 0 || kernels_prunable
    } else {
        reclaimed > 0 || kernels_pruned
    };
    let status = if !has_work && combined_defer.is_some() {
        Status::Deferred
    } else if has_work {
        if ctx.dry_run {
            Status::Available
        } else {
            Status::Cleaned
        }
    } else {
        Status::UpToDate
    };
    let mut tr = TaskResult::new(
        "clean-aggressive",
        "cleanup-aggressive",
        "Aggressive reclamation (opt-in)",
        status,
    )
    .with_sudo(true)
    .with_reclaimed(if ctx.dry_run { 0 } else { reclaimed })
    .with_estimated(if ctx.dry_run { reclaimed } else { 0 })
    .with_notes(if !notes.is_empty() {
        notes
    } else {
        vec!["No aggressive targets eligible".to_string()]
    });
    let total_items = lrm_cnt
        .saturating_add(dl_cnt)
        .saturating_add(prunable_kernel_count);
    if total_items > 0 {
        tr = tr.with_item_count(total_items);
    }
    // R16-12: Explicitly report unmeasured prunable kernels in `unknown_size_items` even when
    // Downloads installers or migration scratch have measured reclaimable bytes > 0, so the
    // Aggressive tier plan NEVER hides unmeasured kernels behind Downloads bytes!
    if ctx.dry_run && prunable_kernel_count > 0 {
        tr = tr.with_unknown_size_items(prunable_kernel_count);
    }
    if let Some(reason) = combined_defer {
        tr = tr.with_skipped_count(1).with_defer_reason(reason);
    }
    tr
}
