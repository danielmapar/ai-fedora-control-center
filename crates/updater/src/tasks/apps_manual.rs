use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{
    GITHUB_DOWNLOAD_HOSTS, KITTY_VERSION_URL, POSTMAN_CHANGELOG_URL, SIGNAL_ALLOWED_HOSTS,
    SIGNAL_APPIMAGE_GPG_FPR, SIGNAL_DESKTOP_BASE, SIGNAL_FEED_URL, Status, TaskResult, ver_cmp,
};
use crate::paths::TAR_BIN;
use crate::sys::{
    atomic_replace_file, atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir,
    file_sha256_hex, file_sha512_b64, gpg_verify_isolated, is_process_running,
    parse_simple_yaml_manifest, tmp_tag, write_private_atomic,
};
use regex::Regex;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::LazyLock;

fn cached_file_sha512_b64(ctx: &RunContext, path: &Path) -> std::io::Result<String> {
    let meta = fs::metadata(path)?;
    let key = format!("{}:{}:{}", meta.ino(), meta.mtime(), meta.len());
    let cache_path = ctx.hp.cache.join("ai-control").join("signal-sha512.cache");
    if let Ok(raw) = fs::read_to_string(&cache_path)
        && let Some((k, hash)) = raw.trim().split_once('\t')
        && k == key
        && !hash.is_empty()
    {
        return Ok(hash.to_string());
    }
    let hash = file_sha512_b64(path)?;
    if ctx.args.stream || !ctx.dry_run {
        let _ = write_private_atomic(&cache_path, format!("{key}\t{hash}\n").as_bytes());
    }
    Ok(hash)
}

pub fn task_signal_desktop(ctx: &RunContext) -> TaskResult {
    let appimage = ctx.hp.local_bin.join("signal-desktop.AppImage");
    if !appimage.is_file() {
        return TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Skipped,
        )
        .with_note("not installed");
    }

    let (man_res, sha_res) = ctx.io_join(
        || {
            ctx.http
                .get_text_with_hosts(SIGNAL_FEED_URL, 20, Some(SIGNAL_ALLOWED_HOSTS))
        },
        || cached_file_sha512_b64(ctx, &appimage),
    );
    let man_text = match man_res {
        Ok(t) => t,
        Err(e) => {
            return TaskResult::new(
                "signal",
                "apps-manual",
                "Signal Desktop (AppImage)",
                Status::Failed,
            )
            .with_error(e);
        }
    };
    let manifest = parse_simple_yaml_manifest(&man_text);
    let latest_ver = manifest.fields.get("version").cloned().unwrap_or_default();
    let expected_sha512 = manifest.fields.get("sha512").cloned().unwrap_or_default();
    let rel_path = manifest.fields.get("path").cloned().unwrap_or_default();
    if latest_ver.is_empty() || expected_sha512.is_empty() || rel_path.is_empty() {
        return TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Failed,
        )
        .with_error("Incomplete Signal Desktop latest-linux.yml manifest");
    }

    let ver_file = ctx.hp.messaging_setup.join("signal-version.txt");
    let local_ver = fs::read_to_string(&ver_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "installed".to_string());
    let local_sha512 = match sha_res {
        Ok(h) => h,
        Err(e) => {
            return TaskResult::new(
                "signal",
                "apps-manual",
                "Signal Desktop (AppImage)",
                Status::Failed,
            )
            .with_before_after(&local_ver, &local_ver)
            .with_error(e.to_string());
        }
    };

    if local_sha512 == expected_sha512 {
        if !ctx.dry_run && ctx.hp.messaging_setup.is_dir() {
            let _ = fs::write(&ver_file, format!("{latest_ver}\n"));
        }
        return TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::UpToDate,
        )
        .with_before_after(&latest_ver, &latest_ver)
        .with_note("SHA-512 matches updates.signal.org");
    }
    if ctx.dry_run {
        return TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Available,
        )
        .with_before_after(&local_ver, &latest_ver)
        .with_note(format!(
            "Would download {rel_path} with SHA-512 + GPG verification"
        ));
    }
    if is_process_running("signal-desktop") && !ctx.args.force_gui_replace {
        ctx.add_notice(format!(
            "Signal Desktop {local_ver} -> {latest_ver} deferred because GUI is running."
        ));
        return TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Deferred,
        )
        .with_before_after(&local_ver, &latest_ver)
        .with_defer_reason("application_running")
        .with_note("Signal Desktop is running");
    }

    let res = (|| -> Result<(), String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-signal-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let fname = Path::new(&rel_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("signal.AppImage");
        let img_tmp = tmp.path().join(fname);
        let sig_tmp = tmp.path().join(format!("{fname}.gpg"));
        let exp_size = manifest
            .files
            .iter()
            .find(|f| f.get("url").map(String::as_str) == Some(rel_path.as_str()))
            .and_then(|f| f.get("size"))
            .and_then(|s| s.parse::<u64>().ok());
        ctx.http.download_verified_with_hosts(
            &format!("{SIGNAL_DESKTOP_BASE}/{rel_path}"),
            &img_tmp,
            None,
            Some(&expected_sha512),
            None,
            exp_size,
            true,
            300,
            Some(SIGNAL_ALLOWED_HOSTS),
        )?;
        ctx.http.download_verified_with_hosts(
            &format!("{SIGNAL_DESKTOP_BASE}/{rel_path}.gpg"),
            &sig_tmp,
            None,
            None,
            None,
            None,
            false,
            30,
            Some(SIGNAL_ALLOWED_HOSTS),
        )?;
        let kr = ctx.hp.messaging_setup.join("signal-appimage.gpg");
        gpg_verify_isolated(
            &ctx.http,
            &sig_tmp,
            &img_tmp,
            kr.is_file().then_some(kr.as_path()),
            None,
            None,
            SIGNAL_APPIMAGE_GPG_FPR,
            &ctx.env,
        )?;
        atomic_replace_file(&img_tmp, &appimage, 0o700).map_err(|e| e.to_string())?;
        if ctx.hp.messaging_setup.is_dir() {
            let _ = fs::write(&ver_file, format!("{latest_ver}\n"));
            if let Ok(h256) = file_sha256_hex(&appimage) {
                let _ = fs::write(
                    ctx.hp.messaging_setup.join("signal-desktop.sha256"),
                    format!("{h256}  signal-desktop.AppImage\n"),
                );
            }
        }
        Ok(())
    })();
    match res {
        Ok(()) => TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Updated,
        )
        .with_before_after(&local_ver, &latest_ver)
        .with_note("SHA-512 + GPG verified"),
        Err(e) => TaskResult::new(
            "signal",
            "apps-manual",
            "Signal Desktop (AppImage)",
            Status::Failed,
        )
        .with_before_after(&local_ver, &local_ver)
        .with_error(e),
    }
}

pub fn task_postman(ctx: &RunContext) -> TaskResult {
    let pkg_json = ctx
        .hp
        .postman_opt
        .join("app")
        .join("resources")
        .join("app")
        .join("package.json");
    if !pkg_json.is_file() {
        return TaskResult::new("postman", "apps-manual", "Postman", Status::Skipped)
            .with_note("not installed");
    }
    let installed = fs::read_to_string(&pkg_json)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("version")?.as_str().map(String::from))
        .unwrap_or_else(|| "unknown".to_string());
    let cl = match ctx.http.get_json(POSTMAN_CHANGELOG_URL, 20) {
        Ok(c) => c,
        Err(e) => {
            return TaskResult::new("postman", "apps-manual", "Postman", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    let Some(top) = cl
        .get("changelog")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
    else {
        return TaskResult::new("postman", "apps-manual", "Postman", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error("Empty Postman changelog");
    };
    let latest = top
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if installed != "unknown" && !latest.is_empty() && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("postman", "apps-manual", "Postman", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("postman", "apps-manual", "Postman", Status::Available)
            .with_before_after(&installed, &latest);
    }
    if is_process_running("/Postman/") && !ctx.args.force_gui_replace {
        ctx.add_notice(format!(
            "Postman {installed} -> {latest} deferred because GUI is running."
        ));
        return TaskResult::new("postman", "apps-manual", "Postman", Status::Deferred)
            .with_before_after(&installed, &latest)
            .with_defer_reason("application_running")
            .with_note("Postman is running");
    }

    let tag = tmp_tag();
    let stage_parent = ctx.hp.local_opt.join(format!(".upd-Postman.stage.{tag}"));
    let staged_target = ctx.hp.local_opt.join(format!(".upd-Postman.new.{tag}"));

    let res = (|| -> Result<(), String> {
        let asset = top
            .get("assets")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| "Postman changelog missing asset".to_string())?;
        let url = asset
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Postman changelog missing asset URL".to_string())?;
        let sha1 = asset.get("hash").and_then(|v| v.as_str());
        let exp_size = asset.get("size").and_then(|v| v.as_u64());
        let tmp = tempfile::Builder::new()
            .prefix("upd-postman-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let tpath = tmp.path().join(format!("postman-{latest}.tar.gz"));
        ctx.http
            .download_verified(url, &tpath, None, None, sha1, exp_size, true, 300)?;
        fs::create_dir_all(&stage_parent).map_err(|e| e.to_string())?;
        let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(gz);
        ar.unpack(&stage_parent).map_err(|e| e.to_string())?;
        let extracted = stage_parent.join("Postman");
        if !extracted.join("Postman").exists() {
            return Err("Extracted Postman archive missing Postman executable".to_string());
        }
        fs::rename(&extracted, &staged_target).map_err(|e| e.to_string())?;
        let exp_ver = latest.clone();
        atomic_swap_dir(
            &staged_target,
            &ctx.hp.postman_opt,
            Some(move |d: &Path| {
                let p = d
                    .join("app")
                    .join("resources")
                    .join("app")
                    .join("package.json");
                let raw = fs::read_to_string(&p).map_err(|e| e.to_string())?;
                let val: serde_json::Value =
                    serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                let got = val.get("version").and_then(|v| v.as_str()).unwrap_or("");
                if got != exp_ver {
                    return Err(format!(
                        "Version check failed: got {got}, expected {exp_ver}"
                    ));
                }
                Ok(())
            }),
        )?;
        atomic_symlink(
            &ctx.hp.postman_opt.join("Postman"),
            &ctx.hp.local_bin.join("postman"),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = cleanup_owned_staging_dir(&stage_parent);
    let _ = cleanup_owned_staging_dir(&staged_target);
    match res {
        Ok(()) => TaskResult::new("postman", "apps-manual", "Postman", Status::Updated)
            .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new("postman", "apps-manual", "Postman", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}

pub fn task_kitty(ctx: &RunContext) -> TaskResult {
    let kitty_bin = ctx.hp.local_bin.join("kitty");
    if !kitty_bin.exists() {
        return TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::Skipped)
            .with_note("not installed");
    }
    let kitty_s = kitty_bin.to_string_lossy().to_string();
    static KITTY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"kitty\s+(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, latest_res) = ctx.io_join(
        || ctx.run(&[&kitty_s, "--version"], 15.0),
        || ctx.http.get_text(KITTY_VERSION_URL, 20),
    );
    let installed = KITTY_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match latest_res {
        Ok(t) => t.trim().trim_start_matches('v').to_string(),
        Err(e) => {
            return TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::Available)
            .with_before_after(&installed, &latest);
    }

    let asset_name = format!("kitty-{latest}-x86_64.txz");
    let txz_url =
        format!("https://github.com/kovidgoyal/kitty/releases/download/v{latest}/{asset_name}");
    let sha256 = ctx.http.github_release_asset_sha256(
        "kovidgoyal",
        "kitty",
        &format!("v{latest}"),
        &asset_name,
    );
    let staged = ctx
        .hp
        .kitty_app
        .parent()
        .unwrap_or(&ctx.hp.kitty_app)
        .join(format!(".upd-kitty.app.new.{}", tmp_tag()));

    let res = (|| -> Result<(), String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-kitty-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let tpath = tmp.path().join(&asset_name);
        // AC-SEC-3: require mandatory SHA-256 digest and constrain GitHub download hosts!
        ctx.http.download_verified_with_hosts(
            &txz_url,
            &tpath,
            sha256.as_deref(),
            None,
            None,
            None,
            true,
            300,
            Some(GITHUB_DOWNLOAD_HOSTS),
        )?;
        fs::create_dir_all(&staged).map_err(|e| e.to_string())?;
        let tp_s = tpath.to_string_lossy().to_string();
        let st_s = staged.to_string_lossy().to_string();
        let ex = ctx.run(&[TAR_BIN, "-xJf", &tp_s, "-C", &st_s], 180.0);
        if ex.code != 0 {
            return Err(format!("tar -xJf kitty failed: {}", snip(&ex.stderr, 180)));
        }
        atomic_swap_dir(
            &staged,
            &ctx.hp.kitty_app,
            Some(|d: &Path| assert_exec(&d.join("bin").join("kitty"), &["--version"], ctx)),
        )?;
        atomic_symlink(
            &ctx.hp.kitty_app.join("bin").join("kitty"),
            &ctx.hp.local_bin.join("kitty"),
        )
        .map_err(|e| e.to_string())?;
        atomic_symlink(
            &ctx.hp.kitty_app.join("bin").join("kitten"),
            &ctx.hp.local_bin.join("kitten"),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = cleanup_owned_staging_dir(&staged);
    match res {
        Ok(()) => TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::Updated)
            .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new("kitty", "apps-manual", "Kitty terminal", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}
