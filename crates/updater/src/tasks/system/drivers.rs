use crate::ctx::{RunContext, snip};
use crate::model::{GITHUB_DOWNLOAD_HOSTS, Status, TaskResult};
use crate::paths::{
    AKMODS_BIN, DKMS_BIN, DNF5_BIN, FWUPDMGR_BIN, RPM_BIN, SUDO_BIN, system_bin_exists,
};
use crate::sys::{percent_encode_segment, rpm_ver_cmp};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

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
    let kmod_q = ctx.run(&[RPM_BIN, "-q", "--qf", "%{VERSION}", &kmod_pkg], 15.0);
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

    let res = ctx.run(&[SUDO_BIN, AKMODS_BIN, "--kernels", &newest_k], 900.0);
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

/// Verify downloaded local RPM package identity (name/arch/EVR) and internal digests/signatures
/// before handing it to privileged `dnf5 upgrade`.
pub fn verify_displaylink_rpm(
    ctx: &RunContext,
    rpm_path: &Path,
    expected_evr: &str,
) -> Result<(), String> {
    let rp_s = rpm_path.to_string_lossy().to_string();
    let chk = ctx.run(&[RPM_BIN, "-K", &rp_s], 20.0);
    let combined = format!("{}\n{}", chk.stdout, chk.stderr);
    if chk.code != 0
        || combined.contains("NOT OK")
        || combined.contains("BAD")
        || !combined.contains("digests OK")
    {
        return Err(format!(
            "Refusing DisplayLink RPM: rpm -K integrity/signature check failed (rc={}): {}",
            chk.code,
            snip(&combined, 180)
        ));
    }
    let meta = ctx.run(
        &[
            RPM_BIN,
            "-qp",
            "--nosignature",
            "--qf",
            "%{NAME}\t%{ARCH}\t%{VERSION}-%{RELEASE}",
            &rp_s,
        ],
        20.0,
    );
    if meta.code != 0 {
        return Err(format!(
            "Refusing DisplayLink RPM: rpm -qp metadata query failed (rc={}): {}",
            meta.code,
            snip(&meta.stderr, 160)
        ));
    }
    let parts: Vec<&str> = meta.stdout.trim().split('\t').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Refusing DisplayLink RPM: unexpected metadata format {:?}",
            meta.stdout.trim()
        ));
    }
    if parts[0] != "displaylink" || parts[1] != "x86_64" {
        return Err(format!(
            "Refusing DisplayLink RPM: unexpected package identity name={} arch={}",
            parts[0], parts[1]
        ));
    }
    if !expected_evr.is_empty() && parts[2] != expected_evr {
        return Err(format!(
            "Refusing DisplayLink RPM: EVR mismatch (got {}, expected {expected_evr})",
            parts[2]
        ));
    }
    Ok(())
}

pub fn task_displaylink_evdi(ctx: &RunContext) -> TaskResult {
    let inst = ctx.run(
        &[
            RPM_BIN,
            "-q",
            "--qf",
            "%{VERSION}-%{RELEASE}",
            "displaylink",
        ],
        15.0,
    );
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

    let ko_fast_ok = evdi_ko_present_for_kernel(&newest_k);
    let (tag_res, evdi_ok) = if ko_fast_ok {
        (
            ctx.http
                .github_latest_tag("displaylink-rpm", "displaylink-rpm"),
            true,
        )
    } else {
        let (t, d) = ctx.io_join(
            || {
                ctx.http
                    .github_latest_tag("displaylink-rpm", "displaylink-rpm")
            },
            || ctx.run(&[DKMS_BIN, "status", "-m", "evdi"], 20.0),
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
            notes.push(format!(
                "Would upgrade displaylink RPM {installed_evr} -> {cand_evr}"
            ));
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
            ctx.sudo.add_manual_command(format!(
                "# Download & upgrade displaylink {cand_evr}: {cand_url}"
            ));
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
        let Ok(tmp) = tempfile::Builder::new()
            .prefix("upd-displaylink-")
            .tempdir()
        else {
            return TaskResult::new(
                "displaylink",
                "drivers",
                "DisplayLink RPM & EVDI DKMS",
                Status::Failed,
            )
            .with_before_after(&installed_evr, &installed_evr)
            .with_sudo(true)
            .with_error("tempdir failed");
        };
        let safe_name = Path::new(&cand_fname)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("displaylink.rpm");
        let rpm_path = tmp.path().join(safe_name);
        if let Err(e) = ctx.http.download_verified_with_hosts(
            &cand_url,
            &rpm_path,
            sha256.as_deref(),
            None,
            None,
            None,
            true,
            180,
            Some(GITHUB_DOWNLOAD_HOSTS),
        ) {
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
        if let Err(e) = verify_displaylink_rpm(ctx, &rpm_path, &cand_evr) {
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
        let rp_s = rpm_path.to_string_lossy().to_string();
        let up = ctx.run(&[SUDO_BIN, DNF5_BIN, "upgrade", "-y", &rp_s], 600.0);
        if up.code != 0 {
            return TaskResult::new(
                "displaylink",
                "drivers",
                "DisplayLink RPM & EVDI DKMS",
                Status::Failed,
            )
            .with_before_after(&installed_evr, &installed_evr)
            .with_sudo(true)
            .with_error(format!(
                "dnf5 upgrade displaylink failed: {}",
                snip(&up.stderr, 200)
            ));
        }
        notes.push(format!("Upgraded displaylink RPM to {cand_evr}"));
    }

    let dkms_after = ctx.run(&[DKMS_BIN, "status", "-m", "evdi"], 20.0);
    if !dkms_module_installed(&dkms_after.stdout, &newest_k) {
        let dk = ctx.run(&[SUDO_BIN, DKMS_BIN, "autoinstall", "-k", &newest_k], 600.0);
        if dk.code != 0 {
            return TaskResult::new(
                "displaylink",
                "drivers",
                "DisplayLink RPM & EVDI DKMS",
                Status::Failed,
            )
            .with_before_after(&installed_evr, &cand_evr)
            .with_sudo(true)
            .with_error(format!(
                "dkms autoinstall failed: {}",
                snip(&dk.stderr, 200)
            ));
        }
        notes.push(format!("Built EVDI DKMS for {newest_k}"));
    }
    TaskResult::new(
        "displaylink",
        "drivers",
        "DisplayLink RPM & EVDI DKMS",
        Status::Updated,
    )
    .with_before_after(&installed_evr, &cand_evr)
    .with_sudo(true)
    .with_notes(notes)
}

pub fn task_fwupd(ctx: &RunContext) -> TaskResult {
    if !system_bin_exists(FWUPDMGR_BIN) {
        return TaskResult::new(
            "fwupd",
            "drivers",
            "LVFS hardware firmware",
            Status::Skipped,
        )
        .with_note("fwupdmgr not installed");
    }
    if !ctx.dry_run && ctx.sudo.is_available() {
        let r = ctx.run(&[SUDO_BIN, FWUPDMGR_BIN, "refresh", "--force"], 120.0);
        if r.code != 0 && r.code != 2 {
            ctx.console.warn(&format!(
                "fwupdmgr refresh returned {}: {}",
                r.code,
                snip(&r.stderr, 120)
            ));
        }
    }
    let chk = ctx.run(&[FWUPDMGR_BIN, "get-updates", "--json"], 60.0);
    if chk.code == 2 {
        return TaskResult::new(
            "fwupd",
            "drivers",
            "LVFS hardware firmware",
            Status::UpToDate,
        )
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
    if chk.code == 0
        && !chk.stdout.trim().is_empty()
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
        return TaskResult::new(
            "fwupd",
            "drivers",
            "LVFS hardware firmware",
            Status::UpToDate,
        )
        .with_before_after("current", "current")
        .with_sudo(true)
        .with_note("No firmware updates pending");
    }
    if ctx.dry_run {
        return TaskResult::new(
            "fwupd",
            "drivers",
            "LVFS hardware firmware",
            Status::Available,
        )
        .with_before_after("older", format!("{} update(s)", updates.len()))
        .with_sudo(true)
        .with_item_count(updates.len())
        .with_notes(updates.into_iter().take(5).collect());
    }
    if !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo fwupdmgr refresh --force && sudo fwupdmgr update -y");
        let mut n = vec!["Skipped (no sudo available)".to_string()];
        n.extend(updates.iter().take(3).cloned());
        return TaskResult::new(
            "fwupd",
            "drivers",
            "LVFS hardware firmware",
            Status::Skipped,
        )
        .with_before_after("older", format!("{} pending", updates.len()))
        .with_sudo(true)
        .with_notes(n);
    }
    let up = ctx.run(
        &[SUDO_BIN, FWUPDMGR_BIN, "update", "-y", "--no-reboot-check"],
        600.0,
    );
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
    TaskResult::new(
        "fwupd",
        "drivers",
        "LVFS hardware firmware",
        Status::Updated,
    )
    .with_before_after("older", "updated")
    .with_sudo(true)
    .with_notes(updates.into_iter().take(5).collect())
}
