use crate::ctx::{RunContext, assert_exec};
use crate::model::{
    GITHUB_DOWNLOAD_HOSTS, REX_RELEASE_API_URL, REX_RUNE_LATEST_JSON_URL, Status, TaskResult,
    ver_cmp,
};
use crate::sys::{atomic_replace_file, file_sha256_hex, write_private_atomic};
use crate::tasks::ai_tools::find_file_named;
use regex::Regex;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

pub fn select_rex_linux_artifact<'a>(
    artifacts: &'a [serde_json::Value],
) -> Option<&'a serde_json::Value> {
    let linux_amd64: Vec<&serde_json::Value> = artifacts
        .iter()
        .filter(|a| {
            a.get("os").and_then(|v| v.as_str()) == Some("linux")
                && a.get("arch").and_then(|v| v.as_str()) == Some("amd64")
                && a.get("downloadUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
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
    let (cur_p, rel_res) = ctx.io_join(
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
        let arts = rel
            .get("artifacts")
            .and_then(|v| v.as_array())
            .unwrap_or(&empty);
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
            ctx.add_service_restart(
                "rex.service (user — restart when terminal sessions can detach)",
            );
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

    let receipt_ver = fs::read_to_string(ctx.hp.rex_rune_state.join("install.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("version")?.as_str().map(String::from))
        .filter(|s| SEMVER_RE.is_match(s));

    let (installed, meta_res) = if let Some(v) = receipt_ver {
        (v, ctx.http.get_json(REX_RUNE_LATEST_JSON_URL, 15))
    } else {
        let (cur_p, m) = ctx.io_join(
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
                if latest.is_empty() {
                    "update available"
                } else {
                    &latest
                },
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
        ctx.http.download_verified_with_hosts(
            url,
            &tpath,
            sha,
            None,
            None,
            exp_size,
            true,
            300,
            Some(GITHUB_DOWNLOAD_HOSTS),
        )?;
        let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(gz);
        ar.unpack(tmp.path()).map_err(|e| e.to_string())?;
        let bin = find_file_named(tmp.path(), "rex-rune")
            .ok_or_else(|| "Extracted rex-rune archive missing binary".to_string())?;
        atomic_replace_file(&bin, &rr_bin, 0o755).map_err(|e| e.to_string())?;
        assert_exec(&rr_bin, &["--version"], ctx)?;
        let receipt = serde_json::json!({
            "schema": 1,
            "path": rr_bin.to_string_lossy(),
            "version": latest,
            "sha256": file_sha256_hex(&rr_bin).unwrap_or_default(),
        });
        write_private_atomic(
            &ctx.hp.rex_rune_state.join("install.json"),
            format!("{receipt}\n").as_bytes(),
        )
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
