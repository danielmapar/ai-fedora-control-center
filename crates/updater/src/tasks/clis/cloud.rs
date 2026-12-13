use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{
    AWS_ALLOWED_HOSTS, AWS_CLI_GPG_FPR, AWS_CLI_PGP_PUBLIC_KEY, AWS_CLI_SIG_URL, AWS_CLI_ZIP_URL,
    GITHUB_DOWNLOAD_HOSTS, Status, TaskResult, parse_version_tuple, ver_cmp,
};
use crate::sys::{HttpClient, atomic_replace_file, gpg_verify_isolated};
use crate::tasks::code::git_ssh::{GIT_ISOLATION_ARGS, sanitized_git_env};
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::LazyLock;

/// Verify AWS CLI v2 zip against its detached `.zip.sig` using the official pinned AWS CLI Team PGP key.
pub fn verify_aws_cli_archive(
    http: &HttpClient,
    sig_path: &Path,
    zip_path: &Path,
    env_map: &HashMap<String, String>,
) -> Result<(), String> {
    gpg_verify_isolated(
        http,
        sig_path,
        zip_path,
        None,
        None,
        Some(AWS_CLI_PGP_PUBLIC_KEY),
        AWS_CLI_GPG_FPR,
        env_map,
    )
}

pub fn task_aws_cli(ctx: &RunContext) -> TaskResult {
    let aws_bin = ctx.hp.local_bin.join("aws");
    if !aws_bin.exists() {
        return TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Skipped)
            .with_note("not installed");
    }
    let aws_s = aws_bin.to_string_lossy().to_string();
    static AWS_VER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"aws-cli/(\d+\.\d+\.\d+)").unwrap());
    static SEMVER_EXACT_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d+\.\d+\.\d+)$").unwrap());
    static CL_V2_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^(2\.\d+\.\d+)\s*$").unwrap());

    let fast_installed = fs::read_link(ctx.hp.local_share.join("aws-cli/v2/current"))
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
        .filter(|s| SEMVER_EXACT_RE.is_match(s));

    let (installed, cl_res) = if let Some(ver) = fast_installed {
        (
            ver,
            ctx.http.get_range_text(
                "https://raw.githubusercontent.com/aws/aws-cli/v2/CHANGELOG.rst",
                8192,
                10,
            ),
        )
    } else {
        let (cur_p, cl) = ctx.io_join(
            || ctx.run(&[&aws_s, "--version"], 15.0),
            || {
                ctx.http.get_range_text(
                    "https://raw.githubusercontent.com/aws/aws-cli/v2/CHANGELOG.rst",
                    8192,
                    10,
                )
            },
        );
        let combined = format!("{}{}", cur_p.stdout, cur_p.stderr);
        let ver = AWS_VER_RE
            .captures(&combined)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| "unknown".to_string());
        (ver, cl)
    };

    let mut latest = cl_res
        .ok()
        .and_then(|t| CL_V2_RE.captures(&t).map(|c| c[1].to_string()))
        .unwrap_or_default();
    if latest.is_empty() {
        let mut argv = Vec::with_capacity(1 + GIT_ISOLATION_ARGS.len() + 6);
        argv.push(ctx.git_bin());
        argv.extend_from_slice(GIT_ISOLATION_ARGS);
        argv.extend_from_slice(&[
            "ls-remote",
            "--tags",
            "--refs",
            "--sort=-v:refname",
            "https://github.com/aws/aws-cli.git",
            "2.*",
        ]);
        let git_env = sanitized_git_env(ctx, false);
        let lsr = ctx.run_with_env(&argv, &git_env, None, 30.0);
        if lsr.code == 0 {
            static TAG_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"^2\.\d+\.\d+$").unwrap());
            latest = lsr
                .stdout
                .lines()
                .filter_map(|ln| ln.split_once("refs/tags/").map(|(_, r)| r.trim()))
                .filter(|t| TAG_RE.is_match(t))
                .max_by_key(|t| parse_version_tuple(t))
                .map(String::from)
                .unwrap_or_default();
        }
    }
    if latest.is_empty() {
        return TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error("Could not determine latest AWS CLI v2 version");
    }
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Available)
            .with_before_after(&installed, &latest);
    }

    let res = (|| -> Result<(), String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-awscli-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let zpath = tmp.path().join("awscliv2.zip");
        let sig_path = tmp.path().join("awscliv2.zip.sig");
        // AC-SEC-3 / AC-SEC-6: Download both zip and detached .sig from official AWS host
        // and verify against AWS CLI Team's pinned PGP key BEFORE extraction!
        let (r_zip, r_sig) = ctx.io_join(
            || {
                ctx.http.download_verified_with_hosts(
                    AWS_CLI_ZIP_URL,
                    &zpath,
                    None,
                    None,
                    None,
                    None,
                    false,
                    300,
                    Some(AWS_ALLOWED_HOSTS),
                )
            },
            || {
                ctx.http.download_verified_with_hosts(
                    AWS_CLI_SIG_URL,
                    &sig_path,
                    None,
                    None,
                    None,
                    None,
                    false,
                    60,
                    Some(AWS_ALLOWED_HOSTS),
                )
            },
        );
        r_zip?;
        r_sig?;
        verify_aws_cli_archive(&ctx.http, &sig_path, &zpath, &ctx.env)?;

        let file = fs::File::open(&zpath).map_err(|e| e.to_string())?;
        let mut zf = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        zf.extract(tmp.path()).map_err(|e| e.to_string())?;
        let installer = tmp.path().join("aws").join("install");
        fs::set_permissions(&installer, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let ins_s = installer.to_string_lossy().to_string();
        let idir = ctx
            .hp
            .local_share
            .join("aws-cli")
            .to_string_lossy()
            .to_string();
        let bdir = ctx.hp.local_bin.to_string_lossy().to_string();
        let r = ctx.run(
            &[
                &ins_s,
                "--install-dir",
                &idir,
                "--bin-dir",
                &bdir,
                "--update",
            ],
            300.0,
        );
        if r.code != 0 {
            return Err(format!("aws install failed: {}", snip(&r.stderr, 200)));
        }
        Ok(())
    })();
    match res {
        Ok(()) => TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Updated)
            .with_before_after(&installed, &latest)
            .with_note("Verified detached PGP signature (AWS CLI Team)"),
        Err(e) => TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}

pub fn task_gcloud(ctx: &RunContext) -> TaskResult {
    let gc_bin = ctx.hp.local_bin.join("gcloud");
    if !gc_bin.exists() {
        return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Skipped)
            .with_note("not installed");
    }
    let gc_s = gc_bin.to_string_lossy().to_string();
    static GC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Google Cloud SDK\s+(\S+)").unwrap());

    if ctx.dry_run
        && let Ok(real_bin) = fs::canonicalize(&gc_bin)
        && let Some(sdk_root) = real_bin.parent().and_then(|b| b.parent())
        && let Ok(raw_ver) = fs::read_to_string(sdk_root.join("VERSION"))
    {
        let installed = raw_ver.trim().to_string();
        if !installed.is_empty()
            && let Ok(meta) = ctx.http.get_json(
                "https://dl.google.com/dl/cloudsdk/channels/rapid/components-2.json",
                12,
            )
            && let Some(latest) = meta.get("version").and_then(|v| v.as_str())
        {
            if !ver_cmp(&installed, latest).is_lt() {
                return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::UpToDate)
                    .with_before_after(&installed, &installed);
            }
            return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Available)
                .with_before_after(&installed, latest)
                .with_note(format!("Google Cloud SDK {installed} -> {latest}"));
        }
    }

    let (ver_p, chk) = ctx.io_join(
        || ctx.run(&[&gc_s, "version"], 20.0),
        || ctx.run(&[&gc_s, "components", "list", "--format=json"], 60.0),
    );
    let installed = GC_RE
        .captures(&ver_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());

    if chk.code != 0 {
        return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(format!(
                "gcloud components list failed (rc={}): {}",
                chk.code,
                snip(&chk.stderr, 180)
            ));
    }

    let mut updates = Vec::new();
    if !chk.stdout.trim().is_empty()
        && let Ok(serde_json::Value::Array(comps)) = serde_json::from_str(&chk.stdout)
    {
        for c in comps {
            if c.get("state")
                .and_then(|s| s.get("name"))
                .and_then(|v| v.as_str())
                == Some("Update Available")
            {
                updates.push(
                    c.get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string(),
                );
            }
        }
    }
    if updates.is_empty() {
        return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Available)
            .with_before_after(&installed, format!("{} component(s)", updates.len()))
            .with_item_count(updates.len())
            .with_notes(updates.into_iter().take(6).collect());
    }
    let up = ctx.run(&[&gc_s, "components", "update", "--quiet"], 600.0);
    if up.code != 0 {
        return TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(snip(&up.stderr, 200));
    }
    let after_p = ctx.run(&[&gc_s, "version"], 20.0);
    let after = GC_RE
        .captures(&after_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "updated".to_string());
    TaskResult::new("gcloud", "clis", "Google Cloud SDK", Status::Updated)
        .with_before_after(&installed, &after)
        .with_note(format!("Updated {} component(s)", updates.len()))
}

pub fn task_gh_cli(ctx: &RunContext) -> TaskResult {
    let gh_bin = ctx.hp.local_bin.join("gh");
    if !gh_bin.exists() {
        return TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::Skipped)
            .with_note("not installed");
    }
    let gh_s = gh_bin.to_string_lossy().to_string();
    static GH_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gh version\s+(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = ctx.io_join(
        || ctx.run(&[&gh_s, "--version"], 15.0),
        || ctx.http.github_latest_tag("cli", "cli"),
    );
    let installed = GH_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match tag_res {
        Ok(t) => t.trim_start_matches('v').to_string(),
        Err(e) => {
            return TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::Available)
            .with_before_after(&installed, &latest);
    }

    let res = (|| -> Result<(), String> {
        let tar_name = format!("gh_{latest}_linux_amd64.tar.gz");
        let sums = ctx.http.get_text_with_hosts(
            &format!(
                "https://github.com/cli/cli/releases/download/v{latest}/gh_{latest}_checksums.txt"
            ),
            20,
            Some(GITHUB_DOWNLOAD_HOSTS),
        )?;
        let sha = sums
            .lines()
            .find_map(|ln| {
                let mut it = ln.split_whitespace();
                let h = it.next()?;
                let n = it.next()?;
                (n == tar_name).then(|| h.to_string())
            })
            .ok_or_else(|| format!("Checksum for {tar_name} missing in gh checksums.txt"))?;
        let tmp = tempfile::Builder::new()
            .prefix("upd-gh-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let tpath = tmp.path().join(&tar_name);
        ctx.http.download_verified_with_hosts(
            &format!("https://github.com/cli/cli/releases/download/v{latest}/{tar_name}"),
            &tpath,
            Some(&sha),
            None,
            None,
            None,
            true,
            180,
            Some(GITHUB_DOWNLOAD_HOSTS),
        )?;
        let f = fs::File::open(&tpath).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(f);
        let mut ar = tar::Archive::new(gz);
        ar.unpack(tmp.path()).map_err(|e| e.to_string())?;
        let extracted = tmp
            .path()
            .join(format!("gh_{latest}_linux_amd64"))
            .join("bin")
            .join("gh");
        atomic_replace_file(&extracted, &gh_bin, 0o755).map_err(|e| e.to_string())?;
        assert_exec(&gh_bin, &["--version"], ctx)?;
        Ok(())
    })();
    match res {
        Ok(()) => TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::Updated)
            .with_before_after(&installed, &latest),
        Err(e) => TaskResult::new("gh", "clis", "GitHub CLI (gh)", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(e),
    }
}
