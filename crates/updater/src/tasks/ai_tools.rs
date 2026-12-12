use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{
    ANTIGRAVITY_MANIFEST_URL, REX_RELEASE_API_URL, REX_RUNE_LATEST_JSON_URL, Status, TaskResult,
    ver_cmp,
};
use crate::sys::{
    atomic_replace_file, atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir,
    copy_dir_recursive, file_sha256_hex, io_join, is_process_running, parse_simple_yaml_manifest,
    read_asar_package_version, tmp_tag,
};
use regex::Regex;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

fn cli_self_update(
    ctx: &RunContext,
    tid: &str,
    name: &str,
    binary: &Path,
    ver_args: &[&str],
    upd_args: &[&str],
    service_name: Option<&str>,
) -> TaskResult {
    if !binary.exists() {
        return TaskResult::new(tid, "ai-tools", name, Status::Skipped)
            .with_note(format!("{} not found", binary.display()));
    }
    let bin_s = binary.to_string_lossy().to_string();
    let mut ver_cmd = vec![bin_s.as_str()];
    ver_cmd.extend_from_slice(ver_args);
    let before_s = ctx
        .run(&ver_cmd, 15.0)
        .stdout
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    if ctx.dry_run {
        let bname = binary.file_name().and_then(|n| n.to_str()).unwrap_or(tid);
        return TaskResult::new(tid, "ai-tools", name, Status::Skipped)
            .with_before_after(&before_s, &before_s)
            .with_note(format!(
                "Dry-run: native updater `{bname} {}` skipped",
                upd_args.join(" ")
            ));
    }

    let mut upd_cmd = vec![bin_s.as_str()];
    upd_cmd.extend_from_slice(upd_args);
    let up = ctx.run(&upd_cmd, 180.0);
    let after_s = ctx
        .run(&ver_cmd, 15.0)
        .stdout
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| before_s.clone());
    if up.code != 0 && after_s == before_s {
        let err = if !up.stderr.trim().is_empty() {
            snip(&up.stderr, 200)
        } else {
            snip(&up.stdout, 200)
        };
        return TaskResult::new(tid, "ai-tools", name, Status::Failed)
            .with_before_after(&before_s, &after_s)
            .with_error(err);
    }

    let changed = after_s != before_s;
    let mut notes = Vec::new();
    if changed && let Some(svc) = service_name {
        let act = ctx.run(&["systemctl", "--user", "is-active", "--quiet", svc], 10.0);
        if act.code == 0 {
            if ctx.args.restart_services {
                let _ = ctx.run(&["systemctl", "--user", "restart", svc], 30.0);
                notes.push(format!("Restarted {svc}"));
            } else {
                ctx.add_service_restart(format!("{svc} (user)"));
                notes.push(format!("{svc} active — pass --restart-services or restart manually"));
            }
        }
    }
    TaskResult::new(
        tid,
        "ai-tools",
        name,
        if changed {
            Status::Updated
        } else {
            Status::UpToDate
        },
    )
    .with_before_after(&before_s, &after_s)
    .with_notes(notes)
}

pub fn task_claude_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "claude",
        "Claude Code CLI",
        &ctx.hp.local_bin.join("claude"),
        &["--version"],
        &["update"],
        Some("claude-remote-control.service"),
    )
}

pub fn task_codex_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "codex",
        "Codex CLI",
        &ctx.hp.local_bin.join("codex"),
        &["--version"],
        &["update"],
        None,
    )
}

pub fn task_agy_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "agy",
        "Antigravity CLI (agy)",
        &ctx.hp.local_bin.join("agy"),
        &["--version"],
        &["update"],
        Some("antigravity-cli-daemon.service"),
    )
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
    let (installed_opt, man_res) = io_join(
        || read_asar_package_version(&asar),
        || ctx.http.get_text(ANTIGRAVITY_MANIFEST_URL, 20),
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
        .with_note("GUI process is currently running");
    }

    let Some(deb_entry) = manifest
        .files
        .iter()
        .find(|f| f.get("url").map(|u| u.ends_with(".deb")).unwrap_or(false))
    else {
        return TaskResult::new("antigravity-ide", "ai-tools", "Antigravity Desktop IDE", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error("No .deb entry in Antigravity manifest");
    };
    let raw_url = deb_entry.get("url").cloned().unwrap_or_default();
    let base_url = ANTIGRAVITY_MANIFEST_URL
        .rsplit_once('/')
        .map(|(b, _)| b)
        .unwrap_or("");
    let deb_url = if raw_url.starts_with("https://") {
        raw_url
    } else {
        format!("{base_url}/{raw_url}")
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
        ctx.http.download_verified(
            &deb_url,
            &deb_path,
            None,
            deb_entry.get("sha512").map(String::as_str),
            None,
            exp_size,
            true,
            300,
        )?;
        let ar_dir = tmp.path().join("ar");
        fs::create_dir(&ar_dir).map_err(|e| e.to_string())?;
        let deb_s = deb_path.to_string_lossy().to_string();
        if ctx.run_in(&["ar", "x", &deb_s], &ar_dir, 120.0).code != 0 {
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
        if ctx.run(&["tar", "-xf", &dt_s, "-C", &ex_s], 180.0).code != 0 {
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
        atomic_symlink(&opt_dir.join("antigravity"), &ctx.hp.local_bin.join("antigravity"))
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

pub fn task_ai_memory(ctx: &RunContext) -> TaskResult {
    let bin_path = ctx.hp.local_bin.join("ai-memory");
    if !bin_path.exists() {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Skipped)
            .with_note("not installed");
    }
    let bin_s = bin_path.to_string_lossy().to_string();
    static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = io_join(
        || ctx.run(&[&bin_s, "--version"], 15.0),
        || ctx.http.github_latest_tag("akitaonrails", "ai-memory"),
    );
    let installed = SEMVER_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match tag_res {
        Ok(t) => t.trim_start_matches('v').to_string(),
        Err(e) => {
            return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Available)
            .with_before_after(&installed, &latest);
    }
    let up = ctx.run(&[&bin_s, "upgrade"], 180.0);
    if up.code != 0 {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(snip(&up.stderr, 200));
    }
    let mut notes = Vec::new();
    if ctx
        .run(&["systemctl", "--user", "is-active", "--quiet", "ai-memory.service"], 10.0)
        .code
        == 0
    {
        let _ = ctx.run(&["systemctl", "--user", "restart", "ai-memory.service"], 30.0);
        notes.push("Restarted ai-memory.service".to_string());
    }
    TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Updated)
        .with_before_after(&installed, &latest)
        .with_notes(notes)
}

pub fn select_rex_linux_artifact<'a>(
    artifacts: &'a [serde_json::Value],
) -> Option<&'a serde_json::Value> {
    let linux_amd64: Vec<&serde_json::Value> = artifacts
        .iter()
        .filter(|a| {
            a.get("os").and_then(|v| v.as_str()) == Some("linux")
                && a.get("arch").and_then(|v| v.as_str()) == Some("amd64")
                && a.get("downloadUrl").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
        })
        .collect();
    let fname = |a: &&'a serde_json::Value| -> &'a str {
        a.get("filename").and_then(|v| v.as_str()).unwrap_or("")
    };
    linux_amd64
        .iter()
        .find(|a| fname(a) == "rex-linux-amd64.tar.gz")
        .or_else(|| {
            linux_amd64
                .iter()
                .find(|a| fname(a).ends_with(".tar.gz") && !fname(a).contains("musl"))
        })
        .or_else(|| linux_amd64.iter().find(|a| fname(a).ends_with(".tar.gz")))
        .or_else(|| {
            linux_amd64
                .iter()
                .find(|a| fname(a).ends_with(".zip") && !fname(a).contains("musl"))
        })
        .or_else(|| linux_amd64.first())
        .copied()
}

pub fn task_rex(ctx: &RunContext) -> TaskResult {
    let rex_bin = ctx.hp.local_bin.join("rex");
    if !rex_bin.exists() {
        return TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Skipped)
            .with_note("not installed");
    }
    let rex_s = rex_bin.to_string_lossy().to_string();
    static REX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"rex\s+(\S+)").unwrap());
    let (cur_p, rel_res) = io_join(
        || ctx.run(&[&rex_s, "version"], 15.0),
        || ctx.http.get_json(REX_RELEASE_API_URL, 20),
    );
    let installed = REX_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let rel = match rel_res {
        Ok(r) => r,
        Err(e) => {
            return TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    let latest = rel
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if latest.is_empty() {
        return TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error("Empty Rex release response");
    }
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Available)
            .with_before_after(&installed, &latest);
    }

    let res = (|| -> Result<(), String> {
        let empty = Vec::new();
        let arts = rel.get("artifacts").and_then(|v| v.as_array()).unwrap_or(&empty);
        let art = select_rex_linux_artifact(arts)
            .ok_or_else(|| "No linux/amd64 artifact in Rex release API".to_string())?;
        let raw_name = art
            .get("filename")
            .and_then(|v| v.as_str())
            .unwrap_or("rex.tar.gz");
        let fname = Path::new(raw_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rex.tar.gz");
        let url = art
            .get("downloadUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing downloadUrl".to_string())?;
        let sha = art.get("sha256").and_then(|v| v.as_str());
        let tmp = tempfile::Builder::new()
            .prefix("upd-rex-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let tpath = tmp.path().join(fname);
        ctx.http
            .download_verified(url, &tpath, sha, None, None, None, true, 180)?;
        if fname.ends_with(".zip") {
            let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
            let mut zf = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
            zf.extract(tmp.path()).map_err(|e| e.to_string())?;
        } else {
            let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
            let gz = flate2::read::GzDecoder::new(f);
            let mut ar = tar::Archive::new(gz);
            ar.unpack(tmp.path()).map_err(|e| e.to_string())?;
        }
        let bin = find_file_named(tmp.path(), "rex")
            .ok_or_else(|| "Extracted Rex archive missing rex binary".to_string())?;
        atomic_replace_file(&bin, &rex_bin, 0o755).map_err(|e| e.to_string())?;
        assert_exec(&rex_bin, &["version"], ctx)?;
        Ok(())
    })();
    match res {
        Ok(()) => {
            ctx.add_service_restart("rex.service (user — restart when terminal sessions can detach)");
            TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Updated)
                .with_before_after(&installed, &latest)
                .with_note("Binary replaced; live rex.service untouched")
        }
        Err(e) => TaskResult::new("rex", "ai-tools", "Rex multiplexer", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}

pub fn task_rex_rune(ctx: &RunContext) -> TaskResult {
    let rr_bin = ctx.hp.local_bin.join("rex-rune");
    if !rr_bin.exists() {
        return TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::Skipped)
            .with_note("not installed");
    }
    let rr_s = rr_bin.to_string_lossy().to_string();
    static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());

    // Fast path (~0.15s vs 4.1s `--check-update`): read local version from install.json
    // and compare directly against `latest.json` (gzip + ETag cached)!
    let receipt_ver = fs::read_to_string(ctx.hp.rex_rune_state.join("install.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("version")?.as_str().map(String::from))
        .filter(|s| SEMVER_RE.is_match(s));

    let (installed, meta_res) = if let Some(v) = receipt_ver {
        (v, ctx.http.get_json(REX_RUNE_LATEST_JSON_URL, 15))
    } else {
        let (cur_p, m) = io_join(
            || ctx.run(&[&rr_s, "--version"], 15.0),
            || ctx.http.get_json(REX_RUNE_LATEST_JSON_URL, 15),
        );
        let v = SEMVER_RE
            .captures(&cur_p.stdout)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| "unknown".to_string());
        (v, m)
    };

    let meta = match meta_res {
        Ok(m) => m,
        Err(e) => {
            return TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    let latest = meta
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if installed != "unknown" && !latest.is_empty() && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::Available)
            .with_before_after(
                &installed,
                if latest.is_empty() { "update available" } else { &latest },
            );
    }

    let res = (|| -> Result<(), String> {
        let arch = meta
            .get("targets")
            .and_then(|t| t.get("x86_64-linux-gnu"))
            .and_then(|t| t.get("archive"))
            .ok_or_else(|| "No x86_64-linux-gnu archive in rex-rune latest.json".to_string())?;
        let url = arch
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "No archive URL in rex-rune latest.json".to_string())?;
        let sha = arch.get("sha256").and_then(|v| v.as_str());
        let exp_size = arch.get("size").and_then(|v| v.as_u64());
        let tmp = tempfile::Builder::new()
            .prefix("upd-rexrune-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let tpath = tmp.path().join("rex-rune.tar.gz");
        ctx.http
            .download_verified(url, &tpath, sha, None, None, exp_size, true, 300)?;
        let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(gz);
        ar.unpack(tmp.path()).map_err(|e| e.to_string())?;
        let bin = find_file_named(tmp.path(), "rex-rune")
            .ok_or_else(|| "Extracted rex-rune archive missing binary".to_string())?;
        atomic_replace_file(&bin, &rr_bin, 0o755).map_err(|e| e.to_string())?;
        assert_exec(&rr_bin, &["--version"], ctx)?;
        fs::create_dir_all(&ctx.hp.rex_rune_state).map_err(|e| e.to_string())?;
        let receipt = serde_json::json!({
            "schema": 1,
            "path": rr_bin.to_string_lossy(),
            "version": latest,
            "sha256": file_sha256_hex(&rr_bin).unwrap_or_default(),
        });
        let r_tmp = ctx
            .hp
            .rex_rune_state
            .join(format!(".upd-install.json.{}", tmp_tag()));
        fs::write(&r_tmp, format!("{receipt}\n")).map_err(|e| e.to_string())?;
        fs::set_permissions(&r_tmp, fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        fs::rename(&r_tmp, ctx.hp.rex_rune_state.join("install.json"))
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match res {
        Ok(()) => TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::Updated)
            .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new("rex-rune", "ai-tools", "Rex Rune", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}

fn find_file_named(root: &Path, name: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() && p.file_name().and_then(|n| n.to_str()) == Some(name) {
                return Some(p);
            }
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            }
        }
    }
    None
}

fn find_file_suffix(root: &Path, suffix: &Path) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() && p.ends_with(suffix) {
                return Some(p);
            }
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            }
        }
    }
    None
}
