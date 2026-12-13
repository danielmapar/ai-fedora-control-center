use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult, ver_cmp};
use crate::paths::discover_android_cmdline_bin;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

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

fn scan_installed_android_packages(sdk_root: &Path) -> HashMap<String, String> {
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
                if fs::symlink_metadata(&p)
                    .map(|m| m.is_dir())
                    .unwrap_or(false)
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

        if block.contains("channel-1") || block.contains("channel-2") || block.contains("channel-3")
        {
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

    if ctx.dry_run
        && let Some(pkg_updates) = fast_check_android_sdk_xml(ctx)
    {
        if pkg_updates.is_empty() {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::UpToDate)
                .with_before_after("current", "current")
                .with_note("All installed Android SDK packages current (repository2-3.xml)");
        }
        return TaskResult::new(
            "android-sdk",
            "clis",
            "Android SDK & CLI",
            Status::Available,
        )
        .with_before_after("older", format!("{} update(s)", pkg_updates.len()))
        .with_item_count(pkg_updates.len())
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
        let total = pkg_updates.len() + usize::from(cli_update);
        return TaskResult::new(
            "android-sdk",
            "clis",
            "Android SDK & CLI",
            Status::Available,
        )
        .with_before_after("older", format!("{total} update(s)"))
        .with_item_count(total)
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
                .with_error(format!(
                    "android update failed: {}",
                    snip(&r_cli.stderr, 180)
                ));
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
                .with_error(format!(
                    "android sdk update failed: {}",
                    snip(&r_sdk.stderr, 180)
                ));
        }
        notes.push(format!(
            "Updated {} SDK package(s) via android CLI",
            pkg_updates.len()
        ));
    } else {
        let s_s = sdkmgr.to_string_lossy().to_string();
        let flag = format!("--sdk_root={}", ctx.hp.android_sdk.display());
        let r_sdk = ctx.run_with_stdin(&[&s_s, &flag, "--update"], &yes_feed, 900.0);
        if r_sdk.code != 0 {
            return TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Failed)
                .with_error(snip(&r_sdk.stderr, 180));
        }
        notes.push(format!(
            "Updated {} SDK package(s) via sdkmanager",
            pkg_updates.len()
        ));
    }
    TaskResult::new("android-sdk", "clis", "Android SDK & CLI", Status::Updated)
        .with_before_after("older", "current")
        .with_notes(notes)
}
