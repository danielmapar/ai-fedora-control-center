use crate::ctx::RunContext;
use crate::model::{
    ANTIGRAVITY_ALLOWED_HOSTS, ANTIGRAVITY_MANIFEST_URL, Status, TaskResult, ver_cmp,
};
use crate::paths::{AR_BIN, TAR_BIN};
use crate::sys::{
    atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir, copy_dir_recursive,
    is_process_running, parse_simple_yaml_manifest, read_asar_package_version, tmp_tag,
    validate_https_url,
};
use crate::tasks::ai_tools::find_file_suffix;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolve and validate a `.deb` URL from Antigravity's manifest strictly against
/// official Google/Antigravity HTTPS origins (rejects untrusted hosts, HTTP, and `..` paths).
pub fn resolve_antigravity_deb_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("Empty .deb URL in Antigravity manifest".to_string());
    }
    let candidate = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        if trimmed.contains("..") || trimmed.starts_with('/') || trimmed.contains('\\') {
            return Err(format!(
                "Unsafe relative path in Antigravity manifest: {trimmed:?}"
            ));
        }
        let base_url = ANTIGRAVITY_MANIFEST_URL
            .rsplit_once('/')
            .map(|(b, _)| b)
            .unwrap_or("");
        format!("{base_url}/{trimmed}")
    };
    validate_https_url(&candidate, Some(ANTIGRAVITY_ALLOWED_HOSTS))?;
    Ok(candidate)
}

pub fn task_antigravity_desktop(ctx: &RunContext) -> TaskResult {
    let opt_dir = &ctx.hp.antigravity_opt;
    let asar = opt_dir.join("resources").join("app.asar");
    if !asar.is_file() {
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Skipped,
        )
        .with_note("not installed");
    }
    let (installed_opt, man_res) = ctx.io_join(
        || read_asar_package_version(&asar),
        || {
            ctx.http.get_text_with_hosts(
                ANTIGRAVITY_MANIFEST_URL,
                20,
                Some(ANTIGRAVITY_ALLOWED_HOSTS),
            )
        },
    );
    let installed = installed_opt.unwrap_or_else(|| "unknown".to_string());
    let man_text = match man_res {
        Ok(t) => t,
        Err(e) => {
            return TaskResult::new(
                "antigravity-ide",
                "ai-tools",
                "Antigravity Desktop IDE",
                Status::Failed,
            )
            .with_before_after(&installed, &installed)
            .with_error(e);
        }
    };
    let manifest = parse_simple_yaml_manifest(&man_text);
    let latest = manifest.fields.get("version").cloned().unwrap_or_default();
    if latest.is_empty() {
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Failed,
        )
        .with_before_after(&installed, &installed)
        .with_error("Could not parse Antigravity manifest");
    }
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::UpToDate,
        )
        .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Available,
        )
        .with_before_after(&installed, &latest);
    }
    if is_process_running("/Antigravity/antigravity") && !ctx.args.force_gui_replace {
        ctx.add_notice(format!(
            "Antigravity Desktop IDE {installed} -> {latest} deferred because GUI is running (close it or pass --force-gui-replace)."
        ));
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Deferred,
        )
        .with_before_after(&installed, &latest)
        .with_defer_reason("application_running")
        .with_note("GUI process is currently running");
    }

    let Some(deb_entry) = manifest
        .files
        .iter()
        .find(|f| f.get("url").map(|u| u.ends_with(".deb")).unwrap_or(false))
    else {
        return TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Failed,
        )
        .with_before_after(&installed, &installed)
        .with_error("No .deb entry in Antigravity manifest");
    };
    let raw_url = deb_entry.get("url").cloned().unwrap_or_default();
    let deb_url = match resolve_antigravity_deb_url(&raw_url) {
        Ok(u) => u,
        Err(e) => {
            return TaskResult::new(
                "antigravity-ide",
                "ai-tools",
                "Antigravity Desktop IDE",
                Status::Failed,
            )
            .with_before_after(&installed, &installed)
            .with_error(e);
        }
    };
    let staged = opt_dir
        .parent()
        .unwrap_or(opt_dir)
        .join(format!(".upd-Antigravity.new.{}", tmp_tag()));

    let res = (|| -> Result<(), String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-antigravity-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let deb_path = tmp.path().join("Antigravity.deb");
        let exp_size = deb_entry.get("size").and_then(|s| s.parse::<u64>().ok());
        ctx.http.download_verified_with_hosts(
            &deb_url,
            &deb_path,
            None,
            deb_entry.get("sha512").map(String::as_str),
            None,
            exp_size,
            true,
            300,
            Some(ANTIGRAVITY_ALLOWED_HOSTS),
        )?;
        let ar_dir = tmp.path().join("ar");
        fs::create_dir(&ar_dir).map_err(|e| e.to_string())?;
        let deb_s = deb_path.to_string_lossy().to_string();
        if ctx.run_in(&[AR_BIN, "x", &deb_s], &ar_dir, 120.0).code != 0 {
            return Err("ar x failed on Antigravity.deb".to_string());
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
        let data_tar = data_tars
            .first()
            .ok_or_else(|| "data.tar.* missing from Antigravity.deb".to_string())?;
        let ext_dir = tmp.path().join("ext");
        fs::create_dir(&ext_dir).map_err(|e| e.to_string())?;
        let dt_s = data_tar.to_string_lossy().to_string();
        let ex_s = ext_dir.to_string_lossy().to_string();
        if ctx.run(&[TAR_BIN, "-xf", &dt_s, "-C", &ex_s], 180.0).code != 0 {
            return Err("tar extract failed on Antigravity.deb".to_string());
        }
        let asar_found = find_file_suffix(&ext_dir, Path::new("resources/app.asar"))
            .ok_or_else(|| "Extracted Antigravity.deb missing resources/app.asar".to_string())?;
        let src_root = asar_found
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| "Invalid Antigravity extracted layout".to_string())?;
        cleanup_owned_staging_dir(&staged)?;
        copy_dir_recursive(src_root, &staged).map_err(|e| e.to_string())?;
        if opt_dir.join("icon.png").is_file() && !staged.join("icon.png").exists() {
            let _ = fs::copy(opt_dir.join("icon.png"), staged.join("icon.png"));
        }
        let exp_ver = latest.clone();
        atomic_swap_dir(
            &staged,
            opt_dir,
            Some(move |d: &Path| {
                let got = read_asar_package_version(&d.join("resources").join("app.asar"));
                if got.as_deref() != Some(exp_ver.as_str()) {
                    return Err(format!(
                        "ASAR version check failed: got {got:?}, expected {exp_ver}"
                    ));
                }
                Ok(())
            }),
        )?;
        atomic_symlink(
            &opt_dir.join("antigravity"),
            &ctx.hp.local_bin.join("antigravity"),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = cleanup_owned_staging_dir(&staged);
    match res {
        Ok(()) => TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Updated,
        )
        .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new(
            "antigravity-ide",
            "ai-tools",
            "Antigravity Desktop IDE",
            Status::Failed,
        )
        .with_before_after(&installed, &installed)
        .with_error(e),
    }
}
