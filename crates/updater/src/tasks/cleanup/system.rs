use crate::cleaner::{apparent_size_bytes_strict, newest_mtime_age_days_strict};
use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult, fmt_bytes};
use crate::paths::{
    DNF5_BIN, FLATPAK_BIN, FSTRIM_BIN, JOURNALCTL_BIN, SUDO_BIN, SYSTEMCTL_BIN, system_bin_exists,
};
use crate::sys::CmdOutput;
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

/// Strict `systemctl is-active` classification (R17-05):
/// ONLY positively established inactive unit states (`rc == 3` with `"inactive"|"dead"|"failed"`,
/// or `rc == 4` with `"inactive"|"unknown"`, non-truncated, empty stderr) may authorize
/// `/var/cache/dnf5daemon-server` cleanup! Query failures (`130` cancelled, `124` timeout, `127`
/// spawn failure, truncation, stderr diagnostics, or unexpected stdout) NEVER authorize cleanup!
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SystemdUnitActivity {
    Active,
    Inactive,
    QueryFailed(String),
}

pub(crate) fn classify_systemctl_is_active(out: &CmdOutput) -> SystemdUnitActivity {
    if out.code == 130 {
        return SystemdUnitActivity::QueryFailed("systemctl is-active cancelled".to_string());
    }
    if out.truncated {
        return SystemdUnitActivity::QueryFailed(
            "systemctl is-active output truncated".to_string(),
        );
    }
    if out.code == 124 {
        return SystemdUnitActivity::QueryFailed("systemctl is-active timed out".to_string());
    }
    if out.code == 127 {
        return SystemdUnitActivity::QueryFailed(format!(
            "systemctl spawn failed: {}",
            snip(&out.stderr, 120)
        ));
    }
    if !out.stderr.is_empty() {
        return SystemdUnitActivity::QueryFailed(format!(
            "systemctl is-active emitted stderr (rc={}): {}",
            out.code,
            snip(&out.stderr, 120)
        ));
    }
    let lines: Vec<&str> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 1 {
        return SystemdUnitActivity::QueryFailed(format!(
            "systemctl is-active returned ambiguous output (rc={}): {:?}",
            out.code,
            snip(&out.stdout, 80)
        ));
    }
    let state = lines[0];
    match out.code {
        0 if matches!(
            state,
            "active" | "activating" | "reloading" | "deactivating"
        ) =>
        {
            SystemdUnitActivity::Active
        }
        3 if matches!(state, "inactive" | "dead" | "failed") => SystemdUnitActivity::Inactive,
        4 if matches!(state, "inactive" | "unknown") => SystemdUnitActivity::Inactive,
        _ => SystemdUnitActivity::QueryFailed(format!(
            "systemctl is-active unexpected status (rc={}, state={state:?})",
            out.code
        )),
    }
}

/// Strict non-symlink directory listing distinguishing `ErrorKind::NotFound` (`Ok(None)`) from
/// permission/I/O errors (`Err(...)`) (R16-11).
fn read_dir_strict(dir: &Path, label: &str) -> Result<Option<Vec<PathBuf>>, String> {
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot stat {label} ({}): {e}", dir.display())),
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {label} ({}): {e}", dir.display())),
    };
    let mut out = Vec::new();
    for entry_res in rd {
        let e = entry_res
            .map_err(|err| format!("cannot read entry in {label} ({}): {err}", dir.display()))?;
        out.push(e.path());
    }
    Ok(Some(out))
}

fn measure_aged_dir_strict(dir: &Path, label: &str, min_age_days: f64) -> (u64, Vec<String>) {
    let mut issues = Vec::new();
    let entries = match read_dir_strict(dir, label) {
        Ok(Some(v)) => v,
        Ok(None) => return (0, issues),
        Err(e) => {
            issues.push(e);
            return (0, issues);
        }
    };
    let mut total = 0u64;
    for child in entries {
        match newest_mtime_age_days_strict(&child) {
            Ok(Some(age)) if age >= min_age_days => match apparent_size_bytes_strict(&child) {
                Ok(sz) => total = total.saturating_add(sz),
                Err(e) => issues.push(format!("{label}: {e}")),
            },
            Ok(_) => {}
            Err(e) => issues.push(format!("{label}: {e}")),
        }
    }
    (total, issues)
}

pub fn task_cleanup_system_caches(ctx: &RunContext) -> TaskResult {
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut scan_issues = Vec::new();
    let mut reclaimed = 0u64;
    let mut user_work_done = false;

    let user_dnf_cache = ctx.hp.cache.join("libdnf5");
    let user_dnf_dir = match fs::symlink_metadata(&user_dnf_cache) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            let msg = format!("cannot stat ~/.cache/libdnf5: {e}");
            if ctx.dry_run {
                scan_issues.push(msg);
            } else {
                errors.push(msg);
            }
            false
        }
    };
    if user_dnf_dir {
        let mut children: Vec<PathBuf> = Vec::new();
        match fs::read_dir(&user_dnf_cache) {
            Ok(rd) => {
                for entry_res in rd {
                    match entry_res {
                        Ok(e) => children.push(e.path()),
                        Err(e) => {
                            let msg = format!("cannot read ~/.cache/libdnf5 entry: {e}");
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
                let msg = format!("cannot read ~/.cache/libdnf5: {e}");
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
            }
        }
        let trusted_cache = std::slice::from_ref(&ctx.hp.cache);
        let ud_sz: u64 = if ctx.dry_run {
            let outcomes: Vec<(u64, Option<String>)> = children
                .par_iter()
                .map(|c| {
                    match ctx
                        .cleaner
                        .safe_delete(c, trusted_cache, false, false, false)
                    {
                        Ok((true, sz, _)) => (sz, None),
                        Ok((false, _, _)) => (0, None),
                        Err(e) if e.is_actionable() => (
                            0,
                            Some(format!("~/.cache/libdnf5 ({}): {}", c.display(), e.message)),
                        ),
                        Err(_) => (0, None),
                    }
                })
                .collect();
            let mut s = 0u64;
            for (sz, issue) in outcomes {
                s = s.saturating_add(sz);
                if let Some(m) = issue {
                    scan_issues.push(m);
                }
            }
            s
        } else {
            let mut s = 0u64;
            for c in children {
                if ctx.is_cancelled() {
                    errors.push("clean-system cancelled".to_string());
                    break;
                }
                match ctx
                    .cleaner
                    .safe_delete(&c, trusted_cache, false, false, false)
                {
                    Ok((true, sz, _)) => {
                        s = s.saturating_add(sz);
                    }
                    Ok((false, _, _)) => {}
                    Err(e) if e.is_actionable() => {
                        errors.push(format!("~/.cache/libdnf5 ({}): {}", c.display(), e.message));
                    }
                    Err(_) => {}
                }
            }
            s
        };
        if ud_sz > 0 {
            reclaimed = reclaimed.saturating_add(ud_sz);
            user_work_done = true;
            notes.push(format!("~/.cache/libdnf5: {}", fmt_bytes(ud_sz)));
        }
    }

    if system_bin_exists(FLATPAK_BIN) {
        if ctx.dry_run {
            notes.push("Would run: flatpak uninstall --user --unused -y".to_string());
        } else {
            let r_fu = ctx.run(
                &[
                    FLATPAK_BIN,
                    "uninstall",
                    "--user",
                    "--unused",
                    "-y",
                    "--noninteractive",
                ],
                180.0,
            );
            if r_fu.code != 0 {
                errors.push(format!(
                    "flatpak uninstall --user --unused failed: {}",
                    snip(&r_fu.stderr, 120)
                ));
            } else {
                if !format!("{}{}", r_fu.stdout, r_fu.stderr)
                    .to_ascii_lowercase()
                    .contains("nothing unused")
                {
                    user_work_done = true;
                }
                notes.push("Pruned unused user Flatpak runtimes".to_string());
            }
        }
    }

    if ctx.dry_run {
        let (((libdnf_sz, libdnf_issues), (d5_sz, d5_issues)), ((cd_sz, cd_issues), j_out)) = ctx
            .io_join(
                || {
                    ctx.io_join(
                        || {
                            let p = Path::new("/var/cache/libdnf5");
                            match apparent_size_bytes_strict(p) {
                                Ok(sz) => (sz, Vec::new()),
                                Err(e) => (0, vec![format!("/var/cache/libdnf5: {e}")]),
                            }
                        },
                        || {
                            let p = Path::new("/var/cache/dnf5daemon-server");
                            match fs::symlink_metadata(p) {
                                Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                                    let q = ctx.run(
                                        &[SYSTEMCTL_BIN, "is-active", "dnf5daemon-server.service"],
                                        10.0,
                                    );
                                    match classify_systemctl_is_active(&q) {
                                        SystemdUnitActivity::Inactive => measure_aged_dir_strict(
                                            p,
                                            "/var/cache/dnf5daemon-server",
                                            7.0,
                                        ),
                                        SystemdUnitActivity::Active => (0, Vec::new()),
                                        SystemdUnitActivity::QueryFailed(reason) => (
                                            0,
                                            vec![format!("/var/cache/dnf5daemon-server: {reason}")],
                                        ),
                                    }
                                }
                                Ok(_) => (0, Vec::new()),
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                    (0, Vec::new())
                                }
                                Err(e) => (
                                    0,
                                    vec![format!("cannot stat /var/cache/dnf5daemon-server: {e}")],
                                ),
                            }
                        },
                    )
                },
                || {
                    ctx.io_join(
                        || {
                            let p = Path::new("/var/lib/systemd/coredump");
                            measure_aged_dir_strict(p, "/var/lib/systemd/coredump", 7.0)
                        },
                        || ctx.run(&[JOURNALCTL_BIN, "--disk-usage"], 15.0),
                    )
                },
            );
        scan_issues.extend(libdnf_issues);
        scan_issues.extend(d5_issues);
        scan_issues.extend(cd_issues);
        if libdnf_sz > 0 {
            reclaimed = reclaimed.saturating_add(libdnf_sz);
            notes.push(format!(
                "[dry-run] /var/cache/libdnf5: {}",
                fmt_bytes(libdnf_sz)
            ));
        }
        if d5_sz > 0 {
            reclaimed = reclaimed.saturating_add(d5_sz);
            notes.push(format!(
                "[dry-run] /var/cache/dnf5daemon-server (>7d): {}",
                fmt_bytes(d5_sz)
            ));
        }
        if cd_sz > 0 {
            reclaimed = reclaimed.saturating_add(cd_sz);
            notes.push(format!(
                "[dry-run] /var/lib/systemd/coredump (>7d): {}",
                fmt_bytes(cd_sz)
            ));
        }
        if j_out.code == 0 {
            notes.push(format!(
                "[dry-run] journal vacuum -> 500M/14d ({})",
                j_out.stdout.trim()
            ));
        }
        notes.push("[dry-run] Would run fstrim -v / and /boot".to_string());
        let mut tr = TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Available,
        )
        .with_sudo(true)
        .with_estimated(reclaimed)
        .with_notes(notes);
        if !scan_issues.is_empty() {
            tr = tr.with_defer_reason(format!("incomplete cache scan: {}", scan_issues.join("; ")));
        }
        return tr;
    }

    let mut priv_work_done = false;
    if ctx.sudo.is_available() && !ctx.is_cancelled() {
        let r1 = ctx.run(&[SUDO_BIN, DNF5_BIN, "clean", "all"], 120.0);
        if r1.code != 0 {
            errors.push(format!("dnf5 clean all failed: {}", snip(&r1.stderr, 120)));
        } else {
            priv_work_done = true;
            notes.push("dnf5 clean all".to_string());
        }

        let d5d = PathBuf::from("/var/cache/dnf5daemon-server");
        let d5d_dir = if ctx.is_cancelled() {
            false
        } else {
            match fs::symlink_metadata(&d5d) {
                Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    errors.push(format!("cannot stat /var/cache/dnf5daemon-server: {e}"));
                    false
                }
            }
        };
        if d5d_dir && !ctx.is_cancelled() {
            // R17-05: Require positively established inactive state from `systemctl is-active`!
            let q = ctx.run(
                &[SYSTEMCTL_BIN, "is-active", "dnf5daemon-server.service"],
                10.0,
            );
            match classify_systemctl_is_active(&q) {
                SystemdUnitActivity::Inactive => {
                    match read_dir_strict(&d5d, "/var/cache/dnf5daemon-server") {
                        Ok(Some(children)) => {
                            let mut d5_reclaimed = 0u64;
                            for child in children {
                                if ctx.is_cancelled() {
                                    errors.push("clean-system cancelled".to_string());
                                    break;
                                }
                                // R17-04: Bind the 7-day cutoff directly to the verified descriptor
                                // AND forward exact `max_mtime_secs` into the privileged helper!
                                match ctx.cleaner.safe_delete_aged_privileged(
                                    &child,
                                    std::slice::from_ref(&d5d),
                                    7.0,
                                ) {
                                    Ok((true, sz, _)) => {
                                        d5_reclaimed = d5_reclaimed.saturating_add(sz);
                                        reclaimed = reclaimed.saturating_add(sz);
                                    }
                                    Ok((false, _, _)) => {}
                                    Err(e) if e.is_actionable() => {
                                        let detail = format!(
                                            "/var/cache/dnf5daemon-server ({}): {}",
                                            child.display(),
                                            e.message
                                        );
                                        if matches!(
                                            e.kind,
                                            crate::cleaner::CleanerErrorKind::RollbackFailed
                                                | crate::cleaner::CleanerErrorKind::Cancelled
                                        ) || e.message.contains("quarantine")
                                            || e.message.contains(".ai-control-rm-")
                                        {
                                            ctx.add_notice(detail.clone());
                                        }
                                        errors.push(detail);
                                        if ctx.is_cancelled() {
                                            break;
                                        }
                                    }
                                    Err(_) => {}
                                }
                            }
                            if d5_reclaimed > 0 {
                                priv_work_done = true;
                                notes.push(format!(
                                    "/var/cache/dnf5daemon-server (>7d): {}",
                                    fmt_bytes(d5_reclaimed)
                                ));
                            }
                        }
                        Ok(None) => {}
                        Err(e) => errors.push(e),
                    }
                }
                SystemdUnitActivity::Active => {}
                SystemdUnitActivity::QueryFailed(reason) => {
                    errors.push(format!("/var/cache/dnf5daemon-server: {reason}"));
                }
            }
        }

        let cd = PathBuf::from("/var/lib/systemd/coredump");
        if !ctx.is_cancelled() {
            match read_dir_strict(&cd, "/var/lib/systemd/coredump") {
                Ok(Some(children)) => {
                    let mut cd_sz = 0u64;
                    for child in children {
                        if ctx.is_cancelled() {
                            errors.push("clean-system cancelled".to_string());
                            break;
                        }
                        // R17-04: Descriptor-bound 7-day cutoff verified inside SafeCleaner AND
                        // re-enforced inside the privileged helper preflight & post-quarantine!
                        match ctx.cleaner.safe_delete_aged_privileged(
                            &child,
                            std::slice::from_ref(&cd),
                            7.0,
                        ) {
                            Ok((true, sz, _)) => {
                                cd_sz = cd_sz.saturating_add(sz);
                                reclaimed = reclaimed.saturating_add(sz);
                            }
                            Ok((false, _, _)) => {}
                            Err(e) if e.is_actionable() => {
                                let detail = format!(
                                    "/var/lib/systemd/coredump ({}): {}",
                                    child.display(),
                                    e.message
                                );
                                if matches!(
                                    e.kind,
                                    crate::cleaner::CleanerErrorKind::RollbackFailed
                                        | crate::cleaner::CleanerErrorKind::Cancelled
                                ) || e.message.contains("quarantine")
                                    || e.message.contains(".ai-control-rm-")
                                {
                                    ctx.add_notice(detail.clone());
                                }
                                errors.push(detail);
                                if ctx.is_cancelled() {
                                    break;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                    if cd_sz > 0 {
                        priv_work_done = true;
                        notes.push(format!("coredumps (>7d): {}", fmt_bytes(cd_sz)));
                    }
                }
                Ok(None) => {}
                Err(e) => errors.push(e),
            }
        }

        if !ctx.is_cancelled() {
            let jv = ctx.run(
                &[
                    SUDO_BIN,
                    JOURNALCTL_BIN,
                    "--vacuum-size=500M",
                    "--vacuum-time=14d",
                ],
                120.0,
            );
            if jv.code != 0 {
                errors.push(format!(
                    "journalctl vacuum failed: {}",
                    snip(&jv.stderr, 120)
                ));
            } else {
                priv_work_done = true;
                notes.push("Vacuumed systemd journal to <=500M / 14d".to_string());
            }
        }

        if !ctx.is_cancelled() && system_bin_exists(FLATPAK_BIN) {
            let r_fs = ctx.run(
                &[
                    SUDO_BIN,
                    FLATPAK_BIN,
                    "uninstall",
                    "--system",
                    "--unused",
                    "-y",
                    "--noninteractive",
                ],
                180.0,
            );
            if r_fs.code != 0 {
                errors.push(format!(
                    "flatpak uninstall --system --unused failed: {}",
                    snip(&r_fs.stderr, 120)
                ));
            } else {
                priv_work_done = true;
                notes.push("Pruned unused system Flatpak runtimes".to_string());
            }
        }

        for mp in ["/", "/boot"] {
            if ctx.is_cancelled() {
                errors.push("clean-system cancelled".to_string());
                break;
            }
            if Path::new(mp).is_dir() {
                let tr = ctx.run(&[SUDO_BIN, FSTRIM_BIN, "-v", mp], 300.0);
                if tr.code != 0 {
                    errors.push(format!("fstrim {mp} failed: {}", snip(&tr.stderr, 120)));
                } else if !tr.stdout.trim().is_empty() {
                    priv_work_done = true;
                    notes.push(format!("fstrim {mp}: {}", tr.stdout.trim()));
                }
            }
        }
    } else if !ctx.sudo.is_available() {
        ctx.sudo.add_manual_command(
            "sudo dnf5 clean all && sudo journalctl --vacuum-size=500M --vacuum-time=14d && sudo flatpak uninstall --system --unused -y && sudo fstrim -v / && sudo fstrim -v /boot",
        );
        notes.push("Privileged system cleanups skipped (no sudo)".to_string());
    }

    if !errors.is_empty() {
        return TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Failed,
        )
        .with_sudo(true)
        .with_reclaimed(reclaimed)
        .with_failed_count(errors.len())
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    if !ctx.sudo.is_available() && !user_work_done {
        return TaskResult::new(
            "clean-system",
            "cleanup-safe",
            "System caches, journal, Flatpak unused & TRIM",
            Status::Skipped,
        )
        .with_sudo(true)
        .with_notes(notes);
    }
    TaskResult::new(
        "clean-system",
        "cleanup-safe",
        "System caches, journal, Flatpak unused & TRIM",
        if priv_work_done || user_work_done {
            Status::Cleaned
        } else {
            Status::UpToDate
        },
    )
    .with_sudo(true)
    .with_reclaimed(reclaimed)
    .with_notes(notes)
}
