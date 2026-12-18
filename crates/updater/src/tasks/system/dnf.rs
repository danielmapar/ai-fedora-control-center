use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult};
use crate::paths::{DNF5_BIN, RPM_BIN, SUDO_BIN};
use crate::sys::kernel_release;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

fn extract_dnf_upgrade_packages(raw: &serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(arr) = raw.as_array() {
        return arr.iter().filter(|x| x.is_object()).cloned().collect();
    }
    if let Some(obj) = raw.as_object() {
        let mut out = Vec::new();
        for v in obj.values() {
            if let Some(arr) = v.as_array() {
                out.extend(arr.iter().filter(|x| x.is_object()).cloned());
            }
        }
        return out;
    }
    Vec::new()
}

fn extract_json_slice(raw: &str) -> Option<&str> {
    let idx = raw.find(['[', '{'])?;
    Some(raw[idx..].trim())
}

fn dir_has_fresh_file_ext(dir: &Path, ext: &str, max_age_secs: u64) -> bool {
    let now = std::time::SystemTime::now();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if fs::symlink_metadata(&p)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                stack.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some(ext)
                && let Ok(meta) = e.metadata()
                && let Ok(mt) = meta.modified()
                && let Ok(age) = now.duration_since(mt)
                && age.as_secs() < max_age_secs
            {
                return true;
            }
        }
    }
    false
}

// Some Fedora installs restrict DNF's package state to root. Never classify
// that as a pending reboot or a clean scan, or prompt from a scheduled run.
fn private_dnf_state() -> bool {
    fs::File::open("/usr/lib/sysimage/libdnf5/packages.toml")
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

fn needs_admin(id: &str, name: &str) -> TaskResult {
    TaskResult::new(id, "system", name, Status::Skipped)
        .with_sudo(true)
        .with_note("DNF package data requires administrator access. Use Update All to approve.")
}

pub fn task_dnf_upgrade(ctx: &RunContext) -> TaskResult {
    let running_k = kernel_release();
    let before_k = ctx.newest_installed_kernel();
    let private = private_dnf_state();
    if private && (ctx.dry_run || !ctx.sudo.is_available()) {
        return needs_admin("dnf", "Fedora DNF5 packages");
    }

    let persistent_cache = ctx.hp.cache.join("ai-control").join("dnf5-cache");
    let has_fresh_persistent =
        persistent_cache.is_dir() && dir_has_fresh_file_ext(&persistent_cache, "solv", 1800);

    let chk = if private {
        ctx.run(
            &[
                SUDO_BIN,
                "-n",
                DNF5_BIN,
                "check-upgrade",
                "--refresh",
                "-y",
                "--json",
            ],
            300.0,
        )
    } else if ctx.dry_run {
        if has_fresh_persistent {
            let opt = format!("--setopt=cachedir={}", persistent_cache.display());
            ctx.run(
                &[
                    DNF5_BIN,
                    "check-upgrade",
                    "--cacheonly",
                    "-y",
                    "--json",
                    &opt,
                ],
                60.0,
            )
        } else if ctx.args.stream {
            let _ = crate::sys::ensure_private_dir(&persistent_cache);
            let opt = format!("--setopt=cachedir={}", persistent_cache.display());
            ctx.run(
                &[
                    DNF5_BIN,
                    "check-upgrade",
                    "--refresh",
                    "-y",
                    "--json",
                    "--setopt=max_parallel_downloads=10",
                    &opt,
                ],
                300.0,
            )
        } else {
            match tempfile::Builder::new().prefix("upd-dnf-dryrun-").tempdir() {
                Ok(td) => {
                    let opt = format!("--setopt=cachedir={}", td.path().display());
                    ctx.run(
                        &[
                            DNF5_BIN,
                            "check-upgrade",
                            "--refresh",
                            "-y",
                            "--json",
                            "--setopt=max_parallel_downloads=10",
                            &opt,
                        ],
                        300.0,
                    )
                }
                Err(e) => {
                    return TaskResult::new(
                        "dnf",
                        "system",
                        "Fedora DNF5 packages",
                        Status::Failed,
                    )
                    .with_before_after(&before_k, &before_k)
                    .with_sudo(true)
                    .with_error(format!("tempdir failed: {e}"));
                }
            }
        }
    } else {
        ctx.run(
            &[DNF5_BIN, "check-upgrade", "--refresh", "-y", "--json"],
            300.0,
        )
    };

    let mut pkgs = Vec::new();
    if chk.code == 100 {
        let parsed = extract_json_slice(&chk.stdout)
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
        match parsed {
            Some(val) => pkgs = extract_dnf_upgrade_packages(&val),
            None => {
                return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Failed)
                    .with_before_after(&before_k, &before_k)
                    .with_sudo(true)
                    .with_error(format!(
                        "dnf5 check-upgrade returned rc=100 with unparseable JSON: {}",
                        snip(&chk.stdout, 180)
                    ));
            }
        }
    } else if chk.code != 0 {
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Failed)
            .with_before_after(&before_k, &before_k)
            .with_sudo(true)
            .with_error(format!(
                "dnf5 check-upgrade failed (rc={}): {}",
                chk.code,
                snip(&chk.stderr, 200)
            ));
    }

    if chk.code == 0 || pkgs.is_empty() {
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::UpToDate)
            .with_before_after(&before_k, &before_k)
            .with_sudo(true)
            .with_note("0 RPM upgrades available across all enabled repos");
    }

    let count = pkgs.len();
    if ctx.dry_run {
        let sample: Vec<String> = pkgs
            .iter()
            .take(6)
            .filter_map(|p| p.get("name").and_then(|v| v.as_str()).map(String::from))
            .collect();
        let note = if sample.is_empty() {
            format!("Would upgrade {count} RPM(s)")
        } else {
            format!("Would upgrade {count} RPM(s): {}", sample.join(", "))
        };
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Available)
            .with_before_after(&before_k, format!("{count} pkg(s) upgradable"))
            .with_sudo(true)
            .with_item_count(count)
            .with_note(note);
    }

    if !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo dnf5 upgrade --refresh -y");
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Skipped)
            .with_before_after(&before_k, format!("{count} pending"))
            .with_sudo(true)
            .with_note("Skipped (no sudo available)");
    }

    let up = ctx.run(&[SUDO_BIN, DNF5_BIN, "upgrade", "--refresh", "-y"], 900.0);
    let after_k = ctx.newest_installed_kernel();
    if up.code != 0 {
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Failed)
            .with_before_after(&before_k, &after_k)
            .with_sudo(true)
            .with_error(format!(
                "dnf5 upgrade failed (rc={}): {}",
                up.code,
                snip(&up.stderr, 240)
            ));
    }
    if after_k != running_k {
        ctx.add_reboot_reason(format!(
            "Newer kernel installed ({after_k}; running {running_k})"
        ));
    }
    TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Updated)
        .with_before_after(&before_k, &after_k)
        .with_sudo(true)
        .with_note(format!("Upgraded {count} RPM package(s)"))
}

fn any_rpm_installed_since_boot(ctx: &RunContext) -> Option<bool> {
    let uptime_raw = fs::read_to_string("/proc/uptime").ok()?;
    let uptime_s: f64 = uptime_raw.split_whitespace().next()?.parse().ok()?;
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    let boot_epoch = (now_s - uptime_s).max(0.0) as u64;
    let rpms = ctx.run(&[RPM_BIN, "-qa", "--qf", "%{INSTALLTIME}\n"], 15.0);
    if rpms.code != 0 {
        return None;
    }
    let cutoff = boot_epoch.saturating_sub(5);
    Some(
        rpms.stdout
            .lines()
            .filter_map(|l| l.trim().parse::<u64>().ok())
            .any(|t| t > cutoff),
    )
}

pub fn task_needs_restarting(ctx: &RunContext) -> TaskResult {
    let running_k = kernel_release();
    let newest_k = ctx.newest_installed_kernel();
    let mut notes = Vec::new();
    if newest_k != running_k {
        ctx.add_reboot_reason(format!(
            "Running kernel {running_k}, newest installed {newest_k}"
        ));
        notes.push(format!("Kernel reboot pending: {running_k} -> {newest_k}"));
    }

    let skip_dnf5 = any_rpm_installed_since_boot(ctx) == Some(false);
    if !skip_dnf5 {
        let private = private_dnf_state();
        if private && (ctx.dry_run || !ctx.sudo.is_available()) {
            return needs_admin("needs-restarting", "Reboot & service restart check")
                .with_before_after(&running_k, &newest_k);
        }
        let probe = |services: bool| {
            let mut argv = Vec::new();
            if private {
                argv.extend([SUDO_BIN, "-n"]);
            }
            argv.extend([DNF5_BIN, "--disablerepo=*", "needs-restarting"]);
            if services {
                argv.push("-s");
            }
            argv.push("--json");
            ctx.run(&argv, 60.0)
        };
        let (nr, nrs) = ctx.io_join(|| probe(false), || probe(true));

        if nr.code != 0 && nr.code != 1 {
            return TaskResult::new(
                "needs-restarting",
                "system",
                "Reboot & service restart check",
                Status::Failed,
            )
            .with_before_after(&running_k, &newest_k)
            .with_error(format!(
                "dnf5 needs-restarting failed (rc={}): {}",
                nr.code,
                snip(&nr.stderr, 180)
            ));
        }

        if let Some(js) = extract_json_slice(&nr.stdout)
            && let Ok(data) = serde_json::from_str::<serde_json::Value>(js)
        {
            let entry = data.as_array().and_then(|a| a.first()).unwrap_or(&data);
            if entry.get("reboot_required").and_then(|v| v.as_bool()) == Some(true) || nr.code == 1
            {
                let pkgs: Vec<&str> = entry
                    .get("packages")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
                let list_str = if pkgs.is_empty() {
                    "core libraries".to_string()
                } else {
                    pkgs[..pkgs.len().min(8)].join(", ")
                };
                ctx.add_reboot_reason(format!("dnf5 needs-restarting: {list_str}"));
                notes.push(format!(
                    "Core packages require reboot ({})",
                    pkgs.len().max(1)
                ));
            }
        } else if nr.code == 1 {
            ctx.add_reboot_reason("dnf5 needs-restarting signaled reboot required");
            notes.push("Core packages require reboot".to_string());
        }

        if (nrs.code == 0 || nrs.code == 1)
            && let Some(js) = extract_json_slice(&nrs.stdout)
            && let Ok(serde_json::Value::Array(svcs)) = serde_json::from_str(js)
        {
            for s in svcs {
                if let Some(name) = s.as_str() {
                    ctx.add_service_restart(name);
                } else if let Some(name) = s.get("service").and_then(|v| v.as_str()) {
                    ctx.add_service_restart(name);
                }
            }
        }
    }

    let reboot = ctx.reboot_required.load(Ordering::Relaxed);
    let status = if reboot {
        Status::Deferred
    } else {
        Status::UpToDate
    };
    if notes.is_empty() {
        notes.push("No reboot required".to_string());
    }
    let mut res = TaskResult::new(
        "needs-restarting",
        "system",
        "Reboot & service restart check",
        status,
    )
    .with_before_after(&running_k, &newest_k)
    .with_notes(notes);
    if reboot {
        res = res.with_defer_reason("reboot_required");
    }
    res
}
