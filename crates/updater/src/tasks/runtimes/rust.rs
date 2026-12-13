use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{GITHUB_DOWNLOAD_HOSTS, Status, TaskResult, ver_cmp};
use crate::sys::{atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir, tmp_tag};
use regex::Regex;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

pub fn task_rust_toolchain(ctx: &RunContext) -> TaskResult {
    if ctx.which("rustup").is_none() {
        return TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::Skipped)
            .with_note("rustup not found");
    }
    let chk = ctx.run(&["rustup", "check"], 60.0);
    if chk.code != 0 {
        return TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::Failed)
            .with_error(format!(
                "rustup check failed (rc={}): {}",
                chk.code,
                snip(&chk.stderr, 180)
            ));
    }
    let lines: Vec<String> = chk
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let has_update = lines
        .iter()
        .any(|l| l.to_ascii_lowercase().contains("update available"));
    let cur = lines
        .iter()
        .find(|l| l.starts_with("stable-"))
        .cloned()
        .unwrap_or_else(|| "installed".to_string());
    if !has_update {
        return TaskResult::new(
            "rustup",
            "runtimes",
            "Rustup & toolchains",
            Status::UpToDate,
        )
        .with_before_after(&cur, &cur)
        .with_note("rustup & stable up to date");
    }
    if ctx.dry_run {
        return TaskResult::new(
            "rustup",
            "runtimes",
            "Rustup & toolchains",
            Status::Available,
        )
        .with_before_after(&cur, "update available")
        .with_notes(lines.into_iter().take(4).collect());
    }
    let _ = ctx.run(&["rustup", "self", "update"], 300.0);
    let up = ctx.run(&["rustup", "update"], 600.0);
    if up.code != 0 {
        return TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::Failed)
            .with_before_after(&cur, &cur)
            .with_error(snip(&up.stderr, 200));
    }
    let after_chk = ctx.run(&["rustup", "check"], 60.0);
    let after = after_chk
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("stable-"))
        .unwrap_or("updated")
        .to_string();
    TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::Updated)
        .with_before_after(&cur, &after)
}

pub fn task_cargo_deny(ctx: &RunContext) -> TaskResult {
    if ctx.which("cargo-deny").is_none() {
        return TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::Skipped)
            .with_note("not installed");
    }
    static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = ctx.io_join(
        || ctx.run(&["cargo-deny", "--version"], 15.0),
        || ctx.http.github_latest_tag("EmbarkStudios", "cargo-deny"),
    );
    let installed = SEMVER_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match tag_res {
        Ok(t) => t.trim_start_matches('v').to_string(),
        Err(e) => {
            return TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::Available)
            .with_before_after(&installed, &latest);
    }
    let up = ctx.run(&["cargo", "install", "--locked", "cargo-deny"], 900.0);
    if up.code != 0 {
        return TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(snip(&up.stderr, 200));
    }
    TaskResult::new("cargo-deny", "runtimes", "cargo-deny", Status::Updated)
        .with_before_after(&installed, &latest)
}

pub fn task_kani(ctx: &RunContext) -> TaskResult {
    if ctx.which("kani").is_none() {
        return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Skipped)
            .with_note("not installed");
    }
    static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = ctx.io_join(
        || ctx.run(&["kani", "--version"], 15.0),
        || ctx.http.github_latest_tag("model-checking", "kani"),
    );
    let installed = SEMVER_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match tag_res {
        Ok(t) => t
            .strip_prefix("kani-")
            .unwrap_or(&t)
            .trim_start_matches('v')
            .to_string(),
        Err(e) => {
            return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Available)
            .with_before_after(&installed, &latest);
    }
    let up = ctx.run(&["cargo", "install", "--locked", "kani-verifier"], 900.0);
    if up.code != 0 {
        return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(snip(&up.stderr, 200));
    }
    let setup = ctx.run(&["cargo", "kani", "setup"], 600.0);
    if setup.code != 0 {
        return TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Failed)
            .with_before_after(&installed, &latest)
            .with_error(format!(
                "cargo kani setup failed: {}",
                snip(&setup.stderr, 200)
            ));
    }
    TaskResult::new("kani", "runtimes", "Kani Rust Verifier", Status::Updated)
        .with_before_after(&installed, &latest)
}

pub fn task_verus(ctx: &RunContext) -> TaskResult {
    let verus_dir = ctx.hp.verus_extract.join("verus-x86-linux");
    let vjson = verus_dir.join("version.json");
    if !vjson.is_file() {
        return TaskResult::new("verus", "runtimes", "Verus verifier", Status::Skipped)
            .with_note("not installed");
    }
    let installed = fs::read_to_string(&vjson)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("verus")?.get("version")?.as_str().map(String::from))
        .unwrap_or_else(|| "unknown".to_string());
    let latest_tag = match ctx.http.github_latest_tag("verus-lang", "verus") {
        Ok(t) => t,
        Err(e) => {
            return TaskResult::new("verus", "runtimes", "Verus verifier", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    let latest = latest_tag
        .strip_prefix("release/")
        .unwrap_or(&latest_tag)
        .to_string();
    if installed == latest {
        return TaskResult::new("verus", "runtimes", "Verus verifier", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("verus", "runtimes", "Verus verifier", Status::Available)
            .with_before_after(&installed, &latest);
    }

    let asset_name = format!("verus-{latest}-x86-linux.zip");
    let zip_url =
        format!("https://github.com/verus-lang/verus/releases/download/{latest_tag}/{asset_name}");
    let sha256 =
        ctx.http
            .github_release_asset_sha256("verus-lang", "verus", &latest_tag, &asset_name);
    let tag = tmp_tag();
    let staged_parent = ctx.hp.verus_extract.join(format!(".upd-verus.stage.{tag}"));
    let staged_target = ctx
        .hp
        .verus_extract
        .join(format!(".upd-verus-x86-linux.new.{tag}"));

    let res = (|| -> Result<(), String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-verus-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let zpath = tmp.path().join(&asset_name);
        // AC-SEC-3: require mandatory SHA-256 digest and constrain GitHub download hosts!
        ctx.http.download_verified_with_hosts(
            &zip_url,
            &zpath,
            sha256.as_deref(),
            None,
            None,
            None,
            true,
            300,
            Some(GITHUB_DOWNLOAD_HOSTS),
        )?;
        fs::create_dir_all(&staged_parent).map_err(|e| e.to_string())?;
        let file = fs::File::open(&zpath).map_err(|e| e.to_string())?;
        let mut zf = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        zf.extract(&staged_parent).map_err(|e| e.to_string())?;
        let extracted = staged_parent.join("verus-x86-linux");
        if !extracted.join("verus").is_file() {
            return Err("Extracted Verus archive missing verus binary".to_string());
        }
        if let Ok(raw) = fs::read_to_string(extracted.join("version.json"))
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(tc_raw) = val
                .get("verus")
                .and_then(|v| v.get("toolchain"))
                .and_then(|v| v.as_str())
        {
            let req_tc = tc_raw.split_whitespace().next().unwrap_or("");
            if !req_tc.is_empty() && ctx.which("rustup").is_some() {
                let tc_list = ctx.run(&["rustup", "toolchain", "list"], 30.0).stdout;
                if !tc_list.contains(req_tc) {
                    let _ = ctx.run(
                        &[
                            "rustup",
                            "toolchain",
                            "install",
                            req_tc,
                            "--profile",
                            "minimal",
                        ],
                        600.0,
                    );
                }
            }
        }
        fs::rename(&extracted, &staged_target).map_err(|e| e.to_string())?;
        atomic_swap_dir(
            &staged_target,
            &verus_dir,
            Some(|d: &Path| assert_exec(&d.join("verus"), &["--version"], ctx)),
        )?;
        atomic_symlink(&verus_dir.join("verus"), &ctx.hp.local_bin.join("verus"))
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = cleanup_owned_staging_dir(&staged_parent);
    let _ = cleanup_owned_staging_dir(&staged_target);
    match res {
        Ok(()) => TaskResult::new("verus", "runtimes", "Verus verifier", Status::Updated)
            .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new("verus", "runtimes", "Verus verifier", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}
