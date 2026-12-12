use crate::ctx::{RunContext, snip};
use crate::model::{
    ANTHROPIC_APT_BASE, ANTHROPIC_APT_GPG_FPR, ANTHROPIC_KEY_URL, EGO_INFO_URL, Status,
    TaskResult, parse_version_tuple, ver_cmp,
};
use crate::sys::{gpg_verify_isolated, io_join, kernel_release, percent_encode_segment, rpm_ver_cmp};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::thread;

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
    let idx = raw.find(|c| c == '[' || c == '{')?;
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
            if p.is_dir() && !p.is_symlink() {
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

pub fn task_dnf_upgrade(ctx: &RunContext) -> TaskResult {
    let running_k = kernel_release();
    let before_k = ctx.newest_installed_kernel();

    let persistent_cache = ctx.hp.cache.join("ai-control").join("dnf5-cache");
    let has_fresh_persistent =
        persistent_cache.is_dir() && dir_has_fresh_file_ext(&persistent_cache, "solv", 1800);

    let chk = if ctx.dry_run {
        if has_fresh_persistent {
            // Fast path (~0.4s, zero disk writes): reuse fresh user dnf5 solv cache
            let opt = format!("--setopt=cachedir={}", persistent_cache.display());
            ctx.run(
                &["dnf5", "check-upgrade", "--cacheonly", "-y", "--json", &opt],
                60.0,
            )
        } else if ctx.args.stream {
            // Stream mode allows cache writes: populate persistent user dnf5 cache so future checks are < 0.5s
            let _ = fs::create_dir_all(&persistent_cache);
            let opt = format!("--setopt=cachedir={}", persistent_cache.display());
            ctx.run(
                &[
                    "dnf5",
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
            // Strict Gate S8 zero-mutation dry-run with cold cache: ephemeral tempdir
            match tempfile::Builder::new().prefix("upd-dnf-dryrun-").tempdir() {
                Ok(td) => {
                    let opt = format!("--setopt=cachedir={}", td.path().display());
                    ctx.run(
                        &[
                            "dnf5",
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
                    return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Failed)
                        .with_before_after(&before_k, &before_k)
                        .with_sudo(true)
                        .with_error(format!("tempdir failed: {e}"));
                }
            }
        }
    } else {
        ctx.run(&["dnf5", "check-upgrade", "--refresh", "-y", "--json"], 300.0)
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
            .with_note(note);
    }

    if !ctx.sudo.is_available() {
        ctx.sudo.add_manual_command("sudo dnf5 upgrade --refresh -y");
        return TaskResult::new("dnf", "system", "Fedora DNF5 packages", Status::Skipped)
            .with_before_after(&before_k, format!("{count} pending"))
            .with_sudo(true)
            .with_note("Skipped (no sudo available)");
    }

    let up = ctx.run(&["sudo", "dnf5", "upgrade", "--refresh", "-y"], 900.0);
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
    let rpms = ctx.run(&["rpm", "-qa", "--qf", "%{INSTALLTIME}\n"], 15.0);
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

    // Fast path (~40ms vs 5.3s): if ZERO RPM packages have been installed since boot,
    // neither core libraries nor services could have been replaced under running processes.
    let skip_dnf5 = any_rpm_installed_since_boot(ctx) == Some(false);
    if !skip_dnf5 {
        // Use `--disablerepo=*` so dnf5 inspects the local rpmdb without failing on empty user cache!
        // Note: `dnf5 needs-restarting` returns exit code 1 when reboot IS required.
        let (nr, nrs) = io_join(
            || ctx.run(&["dnf5", "--disablerepo=*", "needs-restarting", "--json"], 60.0),
            || {
                ctx.run(
                    &["dnf5", "--disablerepo=*", "needs-restarting", "-s", "--json"],
                    60.0,
                )
            },
        );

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
            let entry = data
                .as_array()
                .and_then(|a| a.first())
                .unwrap_or(&data);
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
                notes.push(format!("Core packages require reboot ({})", pkgs.len().max(1)));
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

    let status = if ctx.reboot_required.load(Ordering::Relaxed) {
        Status::Deferred
    } else {
        Status::UpToDate
    };
    if notes.is_empty() {
        notes.push("No reboot required".to_string());
    }
    TaskResult::new(
        "needs-restarting",
        "system",
        "Reboot & service restart check",
        status,
    )
    .with_before_after(&running_k, &newest_k)
    .with_notes(notes)
}

pub fn task_akmods_nvidia(ctx: &RunContext) -> TaskResult {
    let Some(nv_ver) = ctx.akmod_nvidia_version() else {
        return TaskResult::new(
            "akmods",
            "drivers",
            "NVIDIA akmod kernel module",
            Status::Skipped,
        )
        .with_note("akmod-nvidia not installed");
    };
    let newest_k = ctx.newest_installed_kernel();
    let kmod_pkg = format!("kmod-nvidia-{newest_k}");
    let kmod_q = ctx.run(&["rpm", "-q", "--qf", "%{VERSION}", &kmod_pkg], 15.0);
    let has_matching_rpm = kmod_q.code == 0 && kmod_q.stdout.trim() == nv_ver;
    let ko_dir = PathBuf::from(format!("/lib/modules/{newest_k}/extra/nvidia"));
    let has_ko = fs::read_dir(&ko_dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.starts_with("nvidia.ko"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);

    let full = format!("{nv_ver} ({newest_k})");
    if has_matching_rpm && has_ko {
        return TaskResult::new(
            "akmods",
            "drivers",
            "NVIDIA akmod kernel module",
            Status::UpToDate,
        )
        .with_before_after(&full, &full)
        .with_sudo(true)
        .with_note("kmod version matches akmod-nvidia for newest kernel");
    }

    let kmod_cur = if kmod_q.code == 0 {
        kmod_q.stdout.trim().to_string()
    } else {
        "missing".to_string()
    };
    if ctx.dry_run {
        return TaskResult::new(
            "akmods",
            "drivers",
            "NVIDIA akmod kernel module",
            Status::Available,
        )
        .with_before_after(&kmod_cur, &full)
        .with_sudo(true)
        .with_note(format!("Would run: sudo akmods --kernels {newest_k}"));
    }
    if !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command(format!("sudo akmods --kernels {newest_k}"));
        return TaskResult::new(
            "akmods",
            "drivers",
            "NVIDIA akmod kernel module",
            Status::Skipped,
        )
        .with_before_after(&kmod_cur, &full)
        .with_sudo(true)
        .with_note("Skipped (no sudo available)");
    }

    let res = ctx.run(&["sudo", "akmods", "--kernels", &newest_k], 900.0);
    if res.code != 0 {
        return TaskResult::new(
            "akmods",
            "drivers",
            "NVIDIA akmod kernel module",
            Status::Failed,
        )
        .with_before_after(&kmod_cur, &kmod_cur)
        .with_sudo(true)
        .with_error(format!(
            "akmods failed (rc={}): {}",
            res.code,
            snip(&res.stderr, 200)
        ));
    }
    TaskResult::new(
        "akmods",
        "drivers",
        "NVIDIA akmod kernel module",
        Status::Updated,
    )
    .with_before_after(&kmod_cur, &full)
    .with_sudo(true)
    .with_note(format!("Built kmod-nvidia {nv_ver} for {newest_k}"))
}

fn dkms_module_installed(dkms_stdout: &str, kver: &str) -> bool {
    dkms_stdout
        .lines()
        .any(|ln| ln.contains(kver) && ln.contains(": installed"))
}

fn evdi_ko_present_for_kernel(kver: &str) -> bool {
    for sub in ["extra", "updates", "weak-updates"] {
        let dir = PathBuf::from(format!("/lib/modules/{kver}/{sub}"));
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name();
                if let Some(s) = name.to_str()
                    && s.starts_with("evdi.ko")
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn task_displaylink_evdi(ctx: &RunContext) -> TaskResult {
    let inst = ctx.run(&["rpm", "-q", "--qf", "%{VERSION}-%{RELEASE}", "displaylink"], 15.0);
    if inst.code != 0 {
        return TaskResult::new(
            "displaylink",
            "drivers",
            "DisplayLink RPM & EVDI DKMS",
            Status::Skipped,
        )
        .with_note("displaylink RPM not installed");
    }
    let installed_evr = inst.stdout.trim().to_string();
    let fedora_ver: u32 = ctx
        .os_release
        .get("VERSION_ID")
        .and_then(|s| s.parse().ok())
        .unwrap_or(45);
    let newest_k = ctx.newest_installed_kernel();

    // Fast path: check `/lib/modules/<newest_k>/*/evdi.ko*` in pure Rust (< 0.1ms)
    // and only invoke slow `dkms status` if the compiled kernel object isn't already installed!
    let ko_fast_ok = evdi_ko_present_for_kernel(&newest_k);
    let (tag_res, evdi_ok) = if ko_fast_ok {
        (ctx.http.github_latest_tag("displaylink-rpm", "displaylink-rpm"), true)
    } else {
        let (t, d) = io_join(
            || ctx.http.github_latest_tag("displaylink-rpm", "displaylink-rpm"),
            || ctx.run(&["dkms", "status", "-m", "evdi"], 20.0),
        );
        (t, dkms_module_installed(&d.stdout, &newest_k))
    };
    let rel_tag = match tag_res {
        Ok(t) => t,
        Err(e) => {
            return TaskResult::new(
                "displaylink",
                "drivers",
                "DisplayLink RPM & EVDI DKMS",
                Status::Failed,
            )
            .with_before_after(&installed_evr, &installed_evr)
            .with_sudo(true)
            .with_error(e);
        }
    };
    let qtag = percent_encode_segment(&rel_tag);
    let assets_url = format!(
        "https://github.com/displaylink-rpm/displaylink-rpm/releases/expanded_assets/{qtag}"
    );
    let assets_html = match ctx.http.get_text(&assets_url, 20) {
        Ok(h) => h,
        Err(e) => {
            return TaskResult::new(
                "displaylink",
                "drivers",
                "DisplayLink RPM & EVDI DKMS",
                Status::Failed,
            )
            .with_before_after(&installed_evr, &installed_evr)
            .with_sudo(true)
            .with_error(e);
        }
    };

    static DL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(fedora-(\d+)-displaylink-([^"'<>/?\s]+?)\.x86_64\.rpm)"#).unwrap()
    });
    let mut seen = HashSet::new();
    let mut parsed: Vec<(u32, String, String, String)> = Vec::new();
    for cap in DL_RE.captures_iter(&assets_html) {
        let fname = cap[1].to_string();
        if !seen.insert(fname.clone()) {
            continue;
        }
        let fver: u32 = cap[2].parse().unwrap_or(0);
        let evr = cap[3].to_string();
        let dl_url = format!(
            "https://github.com/displaylink-rpm/displaylink-rpm/releases/download/{qtag}/{fname}"
        );
        parsed.push((fver, evr, dl_url, fname));
    }

    let best = parsed
        .iter()
        .filter(|x| x.0 <= fedora_ver)
        .max_by_key(|x| x.0)
        .or_else(|| parsed.iter().max_by_key(|x| x.0))
        .cloned();

    let mut needs_rpm_upgrade = false;
    let mut cand_evr = installed_evr.clone();
    let mut cand_url = String::new();
    let mut cand_fname = String::new();
    if let Some((_, evr, url, fname)) = best {
        cand_evr = evr;
        cand_url = url;
        cand_fname = fname;
        if rpm_ver_cmp(&installed_evr, &cand_evr, &ctx.env).is_gt() {
            needs_rpm_upgrade = true;
        }
    }

    if !needs_rpm_upgrade && evdi_ok {
        return TaskResult::new(
            "displaylink",
            "drivers",
            "DisplayLink RPM & EVDI DKMS",
            Status::UpToDate,
        )
        .with_before_after(&installed_evr, &installed_evr)
        .with_sudo(true)
        .with_note(format!("EVDI DKMS installed for {newest_k} ({rel_tag})"));
    }

    if ctx.dry_run {
        let mut notes = Vec::new();
        if needs_rpm_upgrade {
            notes.push(format!("Would upgrade displaylink RPM {installed_evr} -> {cand_evr}"));
        }
        if !evdi_ok {
            notes.push(format!("Would run: sudo dkms autoinstall -k {newest_k}"));
        }
        return TaskResult::new(
            "displaylink",
            "drivers",
            "DisplayLink RPM & EVDI DKMS",
            Status::Available,
        )
        .with_before_after(&installed_evr, &cand_evr)
        .with_sudo(true)
        .with_notes(notes);
    }

    if !ctx.sudo.is_available() {
        if needs_rpm_upgrade {
            ctx.sudo
                .add_manual_command(format!("# Download & upgrade displaylink {cand_evr}: {cand_url}"));
        }
        if !evdi_ok {
            ctx.sudo
                .add_manual_command(format!("sudo dkms autoinstall -k {newest_k}"));
        }
        return TaskResult::new(
            "displaylink",
            "drivers",
            "DisplayLink RPM & EVDI DKMS",
            Status::Skipped,
        )
        .with_before_after(&installed_evr, &cand_evr)
        .with_sudo(true)
        .with_note("Skipped (no sudo available)");
    }

    let mut notes = Vec::new();
    if needs_rpm_upgrade && !cand_url.is_empty() {
        let sha256 = ctx.http.github_release_asset_sha256(
            "displaylink-rpm",
            "displaylink-rpm",
            &rel_tag,
            &cand_fname,
        );
        let Ok(tmp) = tempfile::Builder::new().prefix("upd-displaylink-").tempdir() else {
            return TaskResult::new("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", Status::Failed)
                .with_before_after(&installed_evr, &installed_evr)
                .with_sudo(true)
                .with_error("tempdir failed");
        };
        let safe_name = Path::new(&cand_fname)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("displaylink.rpm");
        let rpm_path = tmp.path().join(safe_name);
        if let Err(e) = ctx.http.download_verified(
            &cand_url,
            &rpm_path,
            sha256.as_deref(),
            None,
            None,
            None,
            false,
            180,
        ) {
            return TaskResult::new("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", Status::Failed)
                .with_before_after(&installed_evr, &installed_evr)
                .with_sudo(true)
                .with_error(e);
        }
        let rp_s = rpm_path.to_string_lossy().to_string();
        let up = ctx.run(&["sudo", "dnf5", "upgrade", "-y", &rp_s], 600.0);
        if up.code != 0 {
            return TaskResult::new("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", Status::Failed)
                .with_before_after(&installed_evr, &installed_evr)
                .with_sudo(true)
                .with_error(format!("dnf5 upgrade displaylink failed: {}", snip(&up.stderr, 200)));
        }
        notes.push(format!("Upgraded displaylink RPM to {cand_evr}"));
    }

    let dkms_after = ctx.run(&["dkms", "status", "-m", "evdi"], 20.0);
    if !dkms_module_installed(&dkms_after.stdout, &newest_k) {
        let dk = ctx.run(&["sudo", "dkms", "autoinstall", "-k", &newest_k], 600.0);
        if dk.code != 0 {
            return TaskResult::new("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", Status::Failed)
                .with_before_after(&installed_evr, &cand_evr)
                .with_sudo(true)
                .with_error(format!("dkms autoinstall failed: {}", snip(&dk.stderr, 200)));
        }
        notes.push(format!("Built EVDI DKMS for {newest_k}"));
    }
    TaskResult::new("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", Status::Updated)
        .with_before_after(&installed_evr, &cand_evr)
        .with_sudo(true)
        .with_notes(notes)
}

pub fn task_fwupd(ctx: &RunContext) -> TaskResult {
    if ctx.which("fwupdmgr").is_none() {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Skipped)
            .with_note("fwupdmgr not installed");
    }
    if !ctx.dry_run && ctx.sudo.is_available() {
        let r = ctx.run(&["sudo", "fwupdmgr", "refresh", "--force"], 120.0);
        if r.code != 0 && r.code != 2 {
            ctx.console.warn(&format!(
                "fwupdmgr refresh returned {}: {}",
                r.code,
                snip(&r.stderr, 120)
            ));
        }
    }
    let chk = ctx.run(&["fwupdmgr", "get-updates", "--json"], 60.0);
    if chk.code == 2 {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::UpToDate)
            .with_before_after("current", "current")
            .with_sudo(true)
            .with_note("No LVFS firmware updates available");
    }
    if chk.code != 0 {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Failed)
            .with_before_after("unknown", "unknown")
            .with_sudo(true)
            .with_error(format!(
                "fwupdmgr get-updates failed (rc={}): {}",
                chk.code,
                snip(&chk.stderr, 180)
            ));
    }
    let mut updates = Vec::new();
    if chk.code == 0 && !chk.stdout.trim().is_empty()
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&chk.stdout)
        && let Some(devs) = val.get("Devices").and_then(|v| v.as_array())
    {
        for dev in devs {
            if let Some(rels) = dev.get("Releases").and_then(|v| v.as_array())
                && let Some(first) = rels.first()
            {
                let dname = dev.get("Name").and_then(|v| v.as_str()).unwrap_or("device");
                let rver = first.get("Version").and_then(|v| v.as_str()).unwrap_or("?");
                updates.push(format!("{dname} -> {rver}"));
            }
        }
    }
    if updates.is_empty() {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::UpToDate)
            .with_before_after("current", "current")
            .with_sudo(true)
            .with_note("No firmware updates pending");
    }
    if ctx.dry_run {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Available)
            .with_before_after("older", format!("{} update(s)", updates.len()))
            .with_sudo(true)
            .with_notes(updates.into_iter().take(5).collect());
    }
    if !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo fwupdmgr refresh --force && sudo fwupdmgr update -y");
        let mut n = vec!["Skipped (no sudo available)".to_string()];
        n.extend(updates.iter().take(3).cloned());
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Skipped)
            .with_before_after("older", format!("{} pending", updates.len()))
            .with_sudo(true)
            .with_notes(n);
    }
    let up = ctx.run(&["sudo", "fwupdmgr", "update", "-y", "--no-reboot-check"], 600.0);
    if up.code != 0 && up.code != 2 {
        return TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Failed)
            .with_before_after("older", "failed")
            .with_sudo(true)
            .with_error(format!(
                "fwupdmgr update failed (rc={}): {}",
                up.code,
                snip(&up.stderr, 200)
            ));
    }
    ctx.add_reboot_reason("Hardware firmware updated via fwupdmgr");
    TaskResult::new("fwupd", "drivers", "LVFS hardware firmware", Status::Updated)
        .with_before_after("older", "updated")
        .with_sudo(true)
        .with_notes(updates.into_iter().take(5).collect())
}

fn parse_deb_packages(text: &str) -> Vec<BTreeMap<String, String>> {
    let mut stanzas = Vec::new();
    let mut cur: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                stanzas.push(cur);
                cur = BTreeMap::new();
                last_key = None;
            }
            continue;
        }
        if (line.starts_with(' ') || line.starts_with('\t'))
            && let Some(ref k) = last_key
            && let Some(v) = cur.get_mut(k)
        {
            v.push('\n');
            v.push_str(line.trim());
        } else if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            cur.insert(key.clone(), v.trim().to_string());
            last_key = Some(key);
        }
    }
    if !cur.is_empty() {
        stanzas.push(cur);
    }
    stanzas
}

fn escape_rpm_spec_path(abs_path: &str) -> Result<String, String> {
    if abs_path.contains('\n') || abs_path.contains('\r') || abs_path.contains('"') {
        return Err(format!("Unsafe character in RPM payload path: {abs_path:?}"));
    }
    Ok(abs_path.replace('%', "%%"))
}

pub fn task_claude_desktop(ctx: &RunContext) -> TaskResult {
    let inst = ctx.run(&["rpm", "-q", "--qf", "%{VERSION}", "claude-desktop"], 15.0);
    if inst.code != 0 {
        return TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Skipped,
        )
        .with_note("claude-desktop not installed");
    }
    let installed_ver = inst.stdout.trim().to_string();
    let fedora_ver: String = ctx
        .os_release
        .get("VERSION_ID")
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "45".to_string());

    let run_inner = || -> Result<TaskResult, String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-claude-desktop-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let rel_path = tmp.path().join("Release");
        let sig_path = tmp.path().join("Release.gpg");

        // Download Release and Release.gpg in parallel
        let (r1, r2) = io_join(
            || {
                ctx.http.download_verified(
                    &format!("{ANTHROPIC_APT_BASE}/dists/stable/Release"),
                    &rel_path,
                    None,
                    None,
                    None,
                    None,
                    false,
                    30,
                )
            },
            || {
                ctx.http.download_verified(
                    &format!("{ANTHROPIC_APT_BASE}/dists/stable/Release.gpg"),
                    &sig_path,
                    None,
                    None,
                    None,
                    None,
                    false,
                    30,
                )
            },
        );
        r1?;
        r2?;

        let cached_kr = ctx.hp.claude_desktop_setup.join("archive-keyring.gpg");
        gpg_verify_isolated(
            &ctx.http,
            &sig_path,
            &rel_path,
            cached_kr.is_file().then_some(cached_kr.as_path()),
            Some(ANTHROPIC_KEY_URL),
            ANTHROPIC_APT_GPG_FPR,
            &ctx.env,
        )?;

        let rel_text = fs::read_to_string(&rel_path).map_err(|e| e.to_string())?;
        let mut pkg_sha256: Option<String> = None;
        let mut in_sha256 = false;
        for line in rel_text.lines() {
            if line.starts_with("SHA256:") {
                in_sha256 = true;
                continue;
            }
            if in_sha256 {
                if !line.starts_with(' ') {
                    break;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 && parts[2] == "main/binary-amd64/Packages" {
                    pkg_sha256 = Some(parts[0].to_string());
                    break;
                }
            }
        }
        let Some(pkg_sha) = pkg_sha256 else {
            return Err("Could not locate SHA256 for Packages in Anthropic Release".to_string());
        };
        let pkgs_path = tmp.path().join("Packages");
        ctx.http.download_verified(
            &format!("{ANTHROPIC_APT_BASE}/dists/stable/main/binary-amd64/Packages"),
            &pkgs_path,
            Some(&pkg_sha),
            None,
            None,
            None,
            true,
            60,
        )?;

        let pkgs_text = fs::read_to_string(&pkgs_path).map_err(|e| e.to_string())?;
        let stanzas: Vec<BTreeMap<String, String>> = parse_deb_packages(&pkgs_text)
            .into_iter()
            .filter(|s| {
                s.get("Package").map(String::as_str) == Some("claude-desktop")
                    && s.get("Architecture").map(String::as_str) == Some("amd64")
            })
            .collect();
        let Some(latest) = stanzas
            .into_iter()
            .max_by_key(|s| parse_version_tuple(s.get("Version").map(String::as_str).unwrap_or("0")))
        else {
            return Err("No amd64 claude-desktop stanza found in Packages".to_string());
        };
        let latest_ver = latest.get("Version").cloned().unwrap_or_default();
        if latest_ver.is_empty()
            || !latest_ver
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'~' | b'-'))
        {
            return Err(format!("Invalid claude-desktop version string: {latest_ver:?}"));
        }
        if !ver_cmp(&installed_ver, &latest_ver).is_lt() {
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::UpToDate,
            )
            .with_before_after(&installed_ver, &installed_ver)
            .with_sudo(true)
            .with_note("Verified against GPG-signed Anthropic APT repo"));
        }

        let filename = latest
            .get("Filename")
            .cloned()
            .ok_or_else(|| "Anthropic Packages stanza missing Filename".to_string())?;
        if ctx.dry_run {
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::Available,
            )
            .with_before_after(&installed_ver, &latest_ver)
            .with_sudo(true)
            .with_note(format!("Would repackage {filename} -> RPM & dnf5 upgrade")));
        }
        if !ctx.sudo.is_available() {
            ctx.sudo.add_manual_command(format!(
                "# Repackage & install claude-desktop {latest_ver}: ai-control update --only claude-desktop"
            ));
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::Skipped,
            )
            .with_before_after(&installed_ver, &latest_ver)
            .with_sudo(true)
            .with_note("Skipped (no sudo available)"));
        }

        for req_bin in ["ar", "rpmbuild", "tar"] {
            if ctx.which(req_bin).is_none() {
                return Err(format!("Required build tool missing: {req_bin}"));
            }
        }
        let deb_sha = latest
            .get("SHA256")
            .ok_or_else(|| "Anthropic Packages stanza missing SHA256 for .deb".to_string())?;
        let exp_size = latest.get("Size").and_then(|s| s.parse::<u64>().ok());
        let deb_name = Path::new(&filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("claude-desktop.deb");
        let deb_path = tmp.path().join(deb_name);
        ctx.http.download_verified(
            &format!("{ANTHROPIC_APT_BASE}/{filename}"),
            &deb_path,
            Some(deb_sha),
            None,
            None,
            exp_size,
            true,
            300,
        )?;

        let ar_dir = tmp.path().join("deb");
        fs::create_dir(&ar_dir).map_err(|e| e.to_string())?;
        let deb_s = deb_path.to_string_lossy().to_string();
        let ar_res = ctx.run_in(&["ar", "x", &deb_s], &ar_dir, 120.0);
        if ar_res.code != 0 {
            return Err(format!("ar x failed: {}", ar_res.stderr.trim()));
        }
        let mut data_tars: Vec<PathBuf> = fs::read_dir(&ar_dir)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("data.tar."))
                    .unwrap_or(false)
            })
            .collect();
        data_tars.sort();
        let Some(data_tar) = data_tars.first() else {
            return Err("No data.tar.* found in claude-desktop .deb".to_string());
        };

        let stage_root = tmp.path().join("stage");
        fs::create_dir(&stage_root).map_err(|e| e.to_string())?;
        let dt_s = data_tar.to_string_lossy().to_string();
        let sr_s = stage_root.to_string_lossy().to_string();
        let tar_res = ctx.run(&["tar", "-xf", &dt_s, "-C", &sr_s], 180.0);
        if tar_res.code != 0 {
            return Err(format!("tar extract failed: {}", tar_res.stderr.trim()));
        }

        let mut file_lines = vec!["%defattr(-,root,root,-)".to_string()];
        collect_rpm_file_lines(&stage_root, &stage_root, &mut file_lines)?;

        let rpm_top = tmp.path().join("rpmbuild");
        for sub in ["BUILD", "RPMS", "SOURCES", "SPECS", "SRPMS"] {
            fs::create_dir_all(rpm_top.join(sub)).map_err(|e| e.to_string())?;
        }
        let spec_path = rpm_top.join("SPECS").join("claude-desktop.spec");
        let escaped_stage = escape_rpm_spec_path(&sr_s)?;
        let spec_content = format!(
            "%define _build_id_links none\n\
             %global debug_package %{{nil}}\n\
             %global __strip /bin/true\n\
             AutoReqProv: no\n\
             Name: claude-desktop\n\
             Version: {latest_ver}\n\
             Release: 1.local.fc{fedora_ver}\n\
             Summary: Claude Desktop (locally repackaged from official Anthropic DEB)\n\
             License: Proprietary\n\
             URL: https://claude.ai\n\n\
             %description\n\
             Desktop application for Claude.ai repackaged from Anthropic's signed APT package.\n\n\
             %install\n\
             cp -a \"{escaped_stage}/.\" \"%{{buildroot}}/\"\n\n\
             %files\n{}\n",
            file_lines.join("\n")
        );
        fs::write(&spec_path, spec_content).map_err(|e| e.to_string())?;

        let topdef = format!("_topdir {}", rpm_top.display());
        let sp_s = spec_path.to_string_lossy().to_string();
        let bld = ctx.run(&["rpmbuild", "--define", &topdef, "-bb", &sp_s], 900.0);
        if bld.code != 0 {
            return Err(format!("rpmbuild failed: {}", snip(&bld.stderr, 240)));
        }
        let rpm_out = fs::read_dir(rpm_top.join("RPMS").join("x86_64"))
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("claude-desktop-") && s.ends_with(".rpm"))
                    .unwrap_or(false)
            })
            .ok_or_else(|| "rpmbuild succeeded but produced no x86_64 RPM".to_string())?;

        let rpm_s = rpm_out.to_string_lossy().to_string();
        let up = ctx.run(&["sudo", "dnf5", "upgrade", "-y", &rpm_s], 600.0);
        if up.code != 0 {
            return Err(format!(
                "dnf5 upgrade claude-desktop failed: {}",
                snip(&up.stderr, 240)
            ));
        }

        Ok(TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Updated,
        )
        .with_before_after(&installed_ver, &latest_ver)
        .with_sudo(true)
        .with_note("Repackaged in ephemeral temp dir & installed cleanly"))
    };

    match run_inner() {
        Ok(res) => res,
        Err(err) => TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Failed,
        )
        .with_before_after(&installed_ver, &installed_ver)
        .with_sudo(true)
        .with_error(err),
    }
}

fn collect_rpm_file_lines(root: &Path, cur: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        let meta = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        let rel = p.strip_prefix(root).map_err(|e| e.to_string())?;
        let abs_str = escape_rpm_spec_path(&format!("/{}", rel.to_string_lossy()))?;
        if meta.file_type().is_symlink() {
            out.push(format!("\"{abs_str}\""));
        } else if meta.is_dir() {
            collect_rpm_file_lines(root, &p, out)?;
        } else {
            let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname == "chrome-sandbox" {
                out.push(format!("%attr(4755,root,root) \"{abs_str}\""));
            } else {
                out.push(format!("\"{abs_str}\""));
            }
        }
    }
    Ok(())
}

fn flatpak_scope_dir(ctx: &RunContext, is_sys: bool) -> PathBuf {
    if is_sys {
        PathBuf::from("/var/lib/flatpak")
    } else {
        ctx.hp.local_share.join("flatpak")
    }
}

fn flatpak_scope_has_refs(base: &Path) -> bool {
    for sub in ["app", "runtime"] {
        if let Ok(mut rd) = fs::read_dir(base.join(sub))
            && rd.next().is_some()
        {
            return true;
        }
    }
    false
}

fn flatpak_summary_is_fresh(base: &Path, max_age_secs: u64) -> bool {
    let now = std::time::SystemTime::now();
    for cand in [base.join("repo/summaries"), base.join("repo/tmp")] {
        if let Ok(rd) = fs::read_dir(&cand) {
            for e in rd.flatten() {
                if let Ok(meta) = e.metadata()
                    && let Ok(mt) = meta.modified()
                    && let Ok(age) = now.duration_since(mt)
                    && age.as_secs() < max_age_secs
                {
                    return true;
                }
            }
        }
    }
    false
}

fn flatpak_scope(ctx: &RunContext, scope: &str) -> TaskResult {
    let is_sys = scope == "system";
    let tid = if is_sys { "flatpak-system" } else { "flatpak-user" };
    let name = if is_sys { "Flatpak (system)" } else { "Flatpak (user)" };
    if ctx.which("flatpak").is_none() {
        return TaskResult::new(tid, "flatpak", name, Status::Skipped)
            .with_note("flatpak not installed");
    }
    let scope_dir = flatpak_scope_dir(ctx, is_sys);
    if !flatpak_scope_has_refs(&scope_dir) {
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_sudo(is_sys)
            .with_note(format!("No {scope} Flatpaks installed"));
    }

    let scope_flag = format!("--{scope}");
    let use_cached = ctx.dry_run && flatpak_summary_is_fresh(&scope_dir, 1800);
    // Run installed list and remote updates concurrently!
    let (lst, upd_chk) = io_join(
        || ctx.run(&["flatpak", "list", &scope_flag, "--columns=application"], 30.0),
        || {
            if use_cached {
                ctx.run(
                    &[
                        "flatpak",
                        "remote-ls",
                        "--updates",
                        "--cached",
                        &scope_flag,
                        "--columns=application,version,branch",
                    ],
                    30.0,
                )
            } else {
                ctx.run(
                    &[
                        "flatpak",
                        "remote-ls",
                        "--updates",
                        &scope_flag,
                        "--columns=application,version,branch",
                    ],
                    120.0,
                )
            }
        },
    );
    if lst.code != 0 {
        return TaskResult::new(tid, "flatpak", name, Status::Failed)
            .with_sudo(is_sys)
            .with_error(format!(
                "flatpak list failed (rc={}): {}",
                lst.code,
                snip(&lst.stderr, 160)
            ));
    }
    if upd_chk.code != 0 {
        return TaskResult::new(tid, "flatpak", name, Status::Failed)
            .with_sudo(is_sys)
            .with_error(format!(
                "flatpak remote-ls --updates failed (rc={}): {}",
                upd_chk.code,
                snip(&upd_chk.stderr, 160)
            ));
    }
    let installed_refs: HashSet<String> = lst
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if installed_refs.is_empty() {
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_sudo(is_sys)
            .with_note(format!("No {scope} Flatpaks installed"));
    }

    let mut nv_ref_needed: Option<String> = None;
    if let Some(ak) = ctx.akmod_nvidia_version() {
        let dashed = ak.replace('.', "-");
        let nv_app = format!("org.freedesktop.Platform.GL.nvidia-{dashed}");
        if !installed_refs.contains(&nv_app) {
            nv_ref_needed = Some(format!("{nv_app}/x86_64/1.4"));
        }
    }
    let pending: Vec<String> = upd_chk
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();

    if pending.is_empty() && nv_ref_needed.is_none() {
        let refs_s = format!("{} refs", installed_refs.len());
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_before_after(&refs_s, &refs_s)
            .with_sudo(is_sys)
            .with_note("0 updates pending");
    }

    if ctx.dry_run {
        let mut notes = Vec::new();
        if !pending.is_empty() {
            notes.push(format!("{} update(s) available", pending.len()));
        }
        if let Some(ref nv) = nv_ref_needed {
            notes.push(format!("Would install matching NVIDIA GL runtime {nv}"));
        }
        return TaskResult::new(tid, "flatpak", name, Status::Available)
            .with_before_after(
                format!("{} refs", installed_refs.len()),
                format!("{} update(s)", pending.len()),
            )
            .with_sudo(is_sys)
            .with_notes(notes);
    }

    if is_sys && !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo flatpak update --system -y --noninteractive");
        let p_s = format!("{} pending", pending.len());
        return TaskResult::new(tid, "flatpak", name, Status::Skipped)
            .with_before_after(&p_s, &p_s)
            .with_sudo(true)
            .with_note("Skipped (no sudo available)");
    }

    let mut notes = Vec::new();
    if let Some(ref nv) = nv_ref_needed {
        let r_nv = if is_sys {
            ctx.run(
                &["sudo", "flatpak", "install", &scope_flag, "-y", "--noninteractive", "flathub", nv],
                600.0,
            )
        } else {
            ctx.run(
                &["flatpak", "install", &scope_flag, "-y", "--noninteractive", "flathub", nv],
                600.0,
            )
        };
        if r_nv.code == 0 {
            notes.push(format!("Installed NVIDIA runtime {nv}"));
        } else {
            notes.push(format!("NVIDIA runtime {nv} not yet on Flathub"));
        }
    }

    if !pending.is_empty() {
        let r_up = if is_sys {
            ctx.run(
                &["sudo", "flatpak", "update", &scope_flag, "-y", "--noninteractive"],
                600.0,
            )
        } else {
            ctx.run(
                &["flatpak", "update", &scope_flag, "-y", "--noninteractive"],
                600.0,
            )
        };
        if r_up.code != 0 {
            return TaskResult::new(tid, "flatpak", name, Status::Failed)
                .with_sudo(is_sys)
                .with_error(format!("flatpak update failed: {}", snip(&r_up.stderr, 200)));
        }
        notes.push(format!("Updated {} ref(s)", pending.len()));
    }
    TaskResult::new(tid, "flatpak", name, Status::Updated)
        .with_before_after(format!("{} pending", pending.len()), "current")
        .with_sudo(is_sys)
        .with_notes(notes)
}

pub fn task_flatpak_system(ctx: &RunContext) -> TaskResult {
    flatpak_scope(ctx, "system")
}

pub fn task_flatpak_user(ctx: &RunContext) -> TaskResult {
    flatpak_scope(ctx, "user")
}

pub fn task_gnome_extensions(ctx: &RunContext) -> TaskResult {
    let ext_dir = &ctx.hp.gnome_extensions;
    if !ext_dir.is_dir()
        || ctx.which("gnome-shell").is_none()
        || ctx.which("gnome-extensions").is_none()
    {
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Skipped,
        )
        .with_note("GNOME Shell or user extensions directory not present");
    }
    let gs = ctx.run(&["gnome-shell", "--version"], 10.0);
    static GS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)").unwrap());
    let shell_ver = GS_RE
        .captures(&gs.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "51".to_string());
    let shell_major = shell_ver.split('.').next().unwrap_or("51").to_string();

    let mut local_exts: Vec<(String, i64)> = Vec::new();
    if let Ok(entries) = fs::read_dir(ext_dir) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for entry in dirs {
            let name = entry.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !entry.is_dir()
                || name == "ai-tracker@danielmapar"
                || name == "ai-updater@danielmapar"
                || name == "ai-fan-control@danielmapar"
                || name == "ai-control@danielmapar"
            {
                continue;
            }
            let meta_path = entry.join("metadata.json");
            let Ok(raw) = fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let Some(local_v) = meta.get("version").and_then(|v| v.as_i64()) else {
                continue;
            };
            let uuid = meta
                .get("uuid")
                .and_then(|v| v.as_str())
                .unwrap_or(name)
                .to_string();
            local_exts.push((uuid, local_v));
        }
    }
    let checked = local_exts.len();

    // Query extensions.gnome.org for all installed extensions in parallel on OS threads!
    let upgradable: Vec<(String, i64, i64, String)> = thread::scope(|s| {
        let handles: Vec<_> = local_exts
            .iter()
            .map(|(uuid, local_v)| {
                let sv = &shell_ver;
                let sm = &shell_major;
                s.spawn(move || {
                    let url = format!(
                        "{EGO_INFO_URL}?uuid={}&shell_version={}",
                        percent_encode_segment(uuid),
                        percent_encode_segment(sv)
                    );
                    let info = ctx.http.get_json(&url, 20).ok()?;
                    let remote_v = info.get("version")?.as_i64()?;
                    let dl_url = info.get("download_url")?.as_str()?;
                    if remote_v <= *local_v || !dl_url.starts_with('/') {
                        return None;
                    }
                    let svm = info.get("shell_version_map").and_then(|v| v.as_object());
                    let compat = match svm {
                        Some(m) if !m.is_empty() => m.contains_key(sm) || m.contains_key(sv),
                        _ => true,
                    };
                    compat.then(|| {
                        (
                            uuid.clone(),
                            *local_v,
                            remote_v,
                            format!("https://extensions.gnome.org{dl_url}"),
                        )
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });

    if upgradable.is_empty() {
        let s = format!("{checked} ext(s)");
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::UpToDate,
        )
        .with_before_after(&s, &s)
        .with_note(format!(
            "All {checked} EGO extension(s) match GNOME Shell {shell_ver}"
        ));
    }

    if ctx.dry_run {
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Available,
        )
        .with_before_after(
            format!("{checked} ext(s)"),
            format!("{} update(s)", upgradable.len()),
        )
        .with_notes(
            upgradable
                .iter()
                .map(|(u, a, b, _)| format!("{u}: v{a} -> v{b}"))
                .collect(),
        );
    }

    let Ok(tmp) = tempfile::Builder::new().prefix("upd-ego-").tempdir() else {
        return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
            .with_error("tempdir failed");
    };
    let mut updated_notes = Vec::new();
    for (uuid, old_v, new_v, url) in &upgradable {
        let zpath = tmp.path().join(format!("{uuid}.zip"));
        if let Err(e) = ctx.http.download_verified(url, &zpath, None, None, None, None, false, 60) {
            return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
                .with_error(e);
        }
        let Ok(file) = fs::File::open(&zpath) else {
            return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
                .with_error(format!("open {uuid}.zip failed"));
        };
        let Ok(mut zf) = zip::ZipArchive::new(file) else {
            return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
                .with_error(format!("invalid zip for {uuid}"));
        };
        let mut meta_str = String::new();
        if let Ok(mut entry) = zf.by_name("metadata.json") {
            let _ = std::io::Read::read_to_string(&mut entry, &mut meta_str);
        }
        let zip_uuid = serde_json::from_str::<serde_json::Value>(&meta_str)
            .ok()
            .and_then(|v| v.get("uuid").and_then(|u| u.as_str()).map(String::from));
        if zip_uuid.as_deref() != Some(uuid.as_str()) {
            return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
                .with_error(format!("Extension ZIP UUID mismatch for {uuid}"));
        }
        let zp_s = zpath.to_string_lossy().to_string();
        let ins = ctx.run(&["gnome-extensions", "install", "--force", &zp_s], 60.0);
        if ins.code != 0 {
            return TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Failed)
                .with_error(format!(
                    "gnome-extensions install {uuid} failed: {}",
                    snip(&ins.stderr, 160)
                ));
        }
        updated_notes.push(format!("{uuid}: v{old_v} -> v{new_v}"));
    }
    ctx.add_notice("GNOME Shell extension(s) updated — log out and back in to reload JS modules.");
    TaskResult::new("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", Status::Updated)
        .with_before_after(format!("{} outdated", upgradable.len()), "current")
        .with_notes(updated_notes)
}
