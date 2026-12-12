use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{AWS_CLI_ZIP_URL, Status, TaskResult, parse_version_tuple, ver_cmp};
use crate::paths::discover_android_cmdline_bin;
use crate::sys::{atomic_replace_file, io_join};
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::LazyLock;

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

    // Fast path (~0.01ms vs 1.5s PyInstaller boot): read ~/.local/share/aws-cli/v2/current symlink target
    let fast_installed = fs::read_link(ctx.hp.local_share.join("aws-cli/v2/current"))
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
        .filter(|s| SEMVER_EXACT_RE.is_match(s));

    // Fetch ONLY first 8 KiB of CHANGELOG.rst via Range GET (8 KiB instead of 4.5 MiB!)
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
        let (cur_p, cl) = io_join(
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
        let lsr = ctx.run(
            &[
                "git",
                "ls-remote",
                "--tags",
                "--refs",
                "--sort=-v:refname",
                "https://github.com/aws/aws-cli.git",
                "2.*",
            ],
            30.0,
        );
        if lsr.code == 0 {
            static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^2\.\d+\.\d+$").unwrap());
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
        ctx.http
            .download_verified(AWS_CLI_ZIP_URL, &zpath, None, None, None, None, false, 300)?;
        let file = fs::File::open(&zpath).map_err(|e| e.to_string())?;
        let mut zf = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        zf.extract(tmp.path()).map_err(|e| e.to_string())?;
        let installer = tmp.path().join("aws").join("install");
        fs::set_permissions(&installer, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let ins_s = installer.to_string_lossy().to_string();
        let idir = ctx.hp.local_share.join("aws-cli").to_string_lossy().to_string();
        let bdir = ctx.hp.local_bin.to_string_lossy().to_string();
        let r = ctx.run(
            &[&ins_s, "--install-dir", &idir, "--bin-dir", &bdir, "--update"],
            300.0,
        );
        if r.code != 0 {
            return Err(format!("aws install failed: {}", snip(&r.stderr, 200)));
        }
        Ok(())
    })();
    match res {
        Ok(()) => TaskResult::new("aws-cli", "clis", "AWS CLI v2", Status::Updated)
            .with_before_after(&installed, &latest),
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

    // Ultra-fast dry-run path (~0.15s vs 5.0s Python SDK boot): compare local VERSION against
    // official Google Cloud SDK rapid components-2.json (gzipped + ETag cached)!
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

    let (ver_p, chk) = io_join(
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
    static GH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"gh version\s+(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = io_join(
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
        let sums = ctx.http.get_text(
            &format!("https://github.com/cli/cli/releases/download/v{latest}/gh_{latest}_checksums.txt"),
            20,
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
        ctx.http.download_verified(
            &format!("https://github.com/cli/cli/releases/download/v{latest}/{tar_name}"),
            &tpath,
            Some(&sha),
            None,
            None,
            None,
            true,
            180,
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

pub fn parse_android_sdk_updates(output: &str) -> (Vec<String>, bool) {
    let mut installed: HashMap<String, String> = HashMap::new();
    let mut available: HashMap<String, String> = HashMap::new();
    let mut updates: Vec<String> = Vec::new();
    let mut section = "";
    static ARR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\S+)\s+(\S+)\s+->\s+(\S+)").unwrap());
    static VER_START_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\d.]+").unwrap());

    for raw in output.lines() {
        let line = raw.trim();
        let low = line.to_ascii_lowercase();
        if low.starts_with("installed packages:") {
            section = "installed";
            continue;
        }
        if low.starts_with("available updates:") {
            section = "updates";
            continue;
        }
        if low.starts_with("available packages:") {
            section = "available";
            continue;
        }
        if line.is_empty() || line.starts_with("---") || line.starts_with("Path") {
            continue;
        }
        if section == "updates" {
            if line.contains('|') || line.contains(" -> ") || line.split_whitespace().count() >= 2 {
                updates.push(line.to_string());
            }
        } else if section == "installed" || section == "available" {
            if line.contains('|') {
                let parts: Vec<&str> = line.split('|').map(str::trim).collect();
                if parts.len() >= 2 {
                    let map = if section == "installed" {
                        &mut installed
                    } else {
                        &mut available
                    };
                    map.insert(parts[0].to_string(), parts[1].to_string());
                }
            } else {
                if section == "installed"
                    && let Some(c) = ARR_RE.captures(line)
                {
                    updates.push(format!("{}: {} -> {}", &c[1], &c[2], &c[3]));
                    continue;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 && VER_START_RE.is_match(parts[1]) {
                    let map = if section == "installed" {
                        &mut installed
                    } else {
                        &mut available
                    };
                    map.insert(parts[0].to_string(), parts[1].to_string());
                }
            }
        }
    }
    for (pkg, cur_v) in &installed {
        if let Some(avail_v) = available.get(pkg)
            && ver_cmp(cur_v, avail_v).is_lt()
        {
            let entry = format!("{pkg}: {cur_v} -> {avail_v}");
            if !updates.contains(&entry) {
                updates.push(entry);
            }
        }
    }
    let cli_update = output
        .to_ascii_lowercase()
        .contains("new version of android cli is available");
    (updates, cli_update)
}

fn parse_xml_revision(block: &str) -> Option<String> {
    let tag_val = |tag: &str| -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = block.find(&open)? + open.len();
        let end = block[start..].find(&close)?;
        Some(block[start..start + end].trim().to_string())
    };
    let maj = tag_val("major")?;
    let mut ver = maj;
    if let Some(min) = tag_val("minor") {
        ver.push('.');
        ver.push_str(&min);
        if let Some(mic) = tag_val("micro") {
            ver.push('.');
            ver.push_str(&mic);
        }
    }
    Some(ver)
}

fn scan_installed_android_packages(sdk_root: &std::path::Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut stack = vec![(sdk_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let pkg_xml = dir.join("package.xml");
        if pkg_xml.is_file()
            && let Ok(txt) = fs::read_to_string(&pkg_xml)
            && let Some(lp_idx) = txt.find("<localPackage")
        {
            let slice = &txt[lp_idx..];
            if let Some(p_start) = slice.find("path=\"") {
                let after = &slice[p_start + 6..];
                if let Some(p_end) = after.find('"') {
                    let pkg_path = &after[..p_end];
                    if let Some(rev_s) = slice.find("<revision>")
                        && let Some(rev_e) = slice[rev_s..].find("</revision>")
                        && let Some(ver) = parse_xml_revision(&slice[rev_s..rev_s + rev_e])
                    {
                        out.insert(pkg_path.to_string(), ver);
                    }
                }
            }
            continue;
        }
        if depth >= 3 {
            continue;
        }
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name();
                let ns = name.to_string_lossy();
                if p.is_dir()
                    && !p.is_symlink()
                    && !ns.starts_with('.')
                    && !matches!(ns.as_ref(), "licenses" | "system-images")
                {
                    stack.push((p, depth + 1));
                }
            }
        }
    }
    out
}

fn fast_check_android_sdk_xml(ctx: &RunContext) -> Option<Vec<String>> {
    let installed = scan_installed_android_packages(&ctx.hp.android_sdk);
    if installed.is_empty() {
        return None;
    }
    let xml = ctx
        .http
        .get_text_cached(
            "https://dl.google.com/android/repository/repository2-3.xml",
            12,
            300,
        )
        .ok()?;
    let mut remote_max: HashMap<String, String> = HashMap::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find("<remotePackage ") {
        let start = pos + rel;
        let Some(end_rel) = xml[start..].find("</remotePackage>") else {
            break;
        };
        let block = &xml[start..start + end_rel];
        pos = start + end_rel + 16;

        // Ignore preview/beta/canary channels (keep stable channel-0 only)
        if block.contains("channel-1") || block.contains("channel-2") || block.contains("channel-3") {
            continue;
        }
        if let Some(p_s) = block.find("path=\"") {
            let after = &block[p_s + 6..];
            if let Some(p_e) = after.find('"') {
                let pkg_path = &after[..p_e];
                if !installed.contains_key(pkg_path) {
                    continue;
                }
                if let Some(rev_s) = block.find("<revision>")
                    && let Some(rev_e) = block[rev_s..].find("</revision>")
                    && let Some(ver) = parse_xml_revision(&block[rev_s..rev_s + rev_e])
                {
                    let replace = remote_max
                        .get(pkg_path)
                        .is_none_or(|prev| ver_cmp(prev, &ver).is_lt());
                    if replace {
                        remote_max.insert(pkg_path.to_string(), ver);
                    }
                }
            }
        }
    }
    if remote_max.is_empty() {
        return None;
    }
    let mut updates = Vec::new();
    let mut keys: Vec<&String> = installed.keys().collect();
    keys.sort();
    for pkg in keys {
        if let (Some(cur_v), Some(rem_v)) = (installed.get(pkg), remote_max.get(pkg))
            && ver_cmp(cur_v, rem_v).is_lt()
        {
            updates.push(format!("{pkg}: {cur_v} -> {rem_v}"));
        }
    }
    Some(updates)
}

pub fn task_android_sdk(ctx: &RunContext) -> TaskResult {
    let Some(cmd_bin) = discover_android_cmdline_bin(&ctx.hp) else {
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Skipped)
            .with_note("Android SDK cmdline-tools not found");
    };
    let android_cli = cmd_bin.join("android");
    let sdkmgr = cmd_bin.join("sdkmanager");
    if !android_cli.is_file() && !sdkmgr.is_file() {
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Skipped)
            .with_note("No android/sdkmanager binary found");
    }

    // Ultra-fast pure-Rust check (~0.25s vs 11.0s JVM startup): compare local package.xml
    // against Google's gzipped/ETag repository2-3.xml in dry-run mode!
    if ctx.dry_run
        && let Some(pkg_updates) = fast_check_android_sdk_xml(ctx)
    {
        if pkg_updates.is_empty() {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::UpToDate)
                .with_before_after("current", "current")
                .with_note("All installed Android SDK packages current (repository2-3.xml)");
        }
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Available)
            .with_before_after("older", format!("{} update(s)", pkg_updates.len()))
            .with_notes(pkg_updates.into_iter().take(5).collect());
    }

    let chk = if android_cli.is_file() {
        let a_s = android_cli.to_string_lossy().to_string();
        let flag = format!("--sdk={}", ctx.hp.android_sdk.display());
        ctx.run(&[&a_s, &flag, "sdk", "list"], 90.0)
    } else {
        let s_s = sdkmgr.to_string_lossy().to_string();
        let flag = format!("--sdk_root={}", ctx.hp.android_sdk.display());
        ctx.run(&[&s_s, &flag, "--list"], 90.0)
    };
    if chk.code != 0 {
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Failed)
            .with_error(format!(
                "Android SDK list failed (rc={}): {}",
                chk.code,
                snip(&chk.stderr, 180)
            ));
    }

    let out = format!("{}\n{}", chk.stdout, chk.stderr);
    let (pkg_updates, cli_update) = parse_android_sdk_updates(&out);
    if pkg_updates.is_empty() && !cli_update {
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::UpToDate)
            .with_before_after("current", "current")
            .with_note("All installed Android SDK packages & CLI current");
    }
    if ctx.dry_run {
        let mut notes: Vec<String> = pkg_updates.iter().take(5).cloned().collect();
        if cli_update {
            notes.push("New Android CLI version available".to_string());
        }
        return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Available)
            .with_before_after(
                "older",
                format!("{} update(s)", pkg_updates.len() + usize::from(cli_update)),
            )
            .with_notes(notes);
    }

    let mut notes = Vec::new();
    let yes_feed = "y\n".repeat(20);
    if android_cli.is_file() {
        let a_s = android_cli.to_string_lossy().to_string();
        let flag = format!("--sdk={}", ctx.hp.android_sdk.display());
        let r_cli = ctx.run(&[&a_s, &flag, "update"], 300.0);
        if r_cli.code != 0 {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Failed)
                .with_error(format!("android update failed: {}", snip(&r_cli.stderr, 180)));
        }
        if format!("{}{}", r_cli.stdout, r_cli.stderr)
            .to_ascii_lowercase()
            .contains("successfully updated")
        {
            notes.push("Updated Android CLI".to_string());
        }
        let r_sdk = ctx.run_with_stdin(
            &[&a_s, &flag, "sdk", "update", "--no-downgrade"],
            &yes_feed,
            900.0,
        );
        if r_sdk.code != 0 {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Failed)
                .with_error(format!("android sdk update failed: {}", snip(&r_sdk.stderr, 180)));
        }
        notes.push(format!("Updated {} SDK package(s) via android CLI", pkg_updates.len()));
    } else {
        let s_s = sdkmgr.to_string_lossy().to_string();
        let flag = format!("--sdk_root={}", ctx.hp.android_sdk.display());
        let r_sdk = ctx.run_with_stdin(&[&s_s, &flag, "--update"], &yes_feed, 900.0);
        if r_sdk.code != 0 {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Failed)
                .with_error(snip(&r_sdk.stderr, 180));
        }
        notes.push(format!("Updated {} SDK package(s) via sdkmanager", pkg_updates.len()));
    }
    TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Updated)
        .with_before_after("older", "current")
        .with_notes(notes)
}
