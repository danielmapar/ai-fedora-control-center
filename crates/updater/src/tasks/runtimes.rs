use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{NODE_INDEX_URL, Status, TaskResult, parse_version_tuple, ver_cmp};
use crate::paths::discover_uv_bin;
use crate::sys::{atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir, io_join, tmp_tag};
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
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
        return TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::UpToDate)
            .with_before_after(&cur, &cur)
            .with_note("rustup & stable up to date");
    }
    if ctx.dry_run {
        return TaskResult::new("rustup", "runtimes", "Rustup & toolchains", Status::Available)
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
    let (cur_p, tag_res) = io_join(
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
    let (cur_p, tag_res) = io_join(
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
            .with_error(format!("cargo kani setup failed: {}", snip(&setup.stderr, 200)));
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
    let zip_url = format!("https://github.com/verus-lang/verus/releases/download/{latest_tag}/{asset_name}");
    let sha256 = ctx
        .http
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
        ctx.http.download_verified(
            &zip_url,
            &zpath,
            sha256.as_deref(),
            None,
            None,
            None,
            false,
            300,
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
            && let Some(tc_raw) = val.get("verus").and_then(|v| v.get("toolchain")).and_then(|v| v.as_str())
        {
            let req_tc = tc_raw.split_whitespace().next().unwrap_or("");
            if !req_tc.is_empty() && ctx.which("rustup").is_some() {
                let tc_list = ctx.run(&["rustup", "toolchain", "list"], 30.0).stdout;
                if !tc_list.contains(req_tc) {
                    let _ = ctx.run(
                        &["rustup", "toolchain", "install", req_tc, "--profile", "minimal"],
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

fn detect_node_major_pin(ctx: &RunContext) -> u32 {
    if let Some(m) = ctx.args.node_major {
        return m;
    }
    static NODE_TV_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*nodejs\s+(\d+)\.").unwrap());
    let mut counts: HashMap<u32, usize> = HashMap::new();
    if let Ok(entries) = fs::read_dir(&ctx.hp.sigtunnel) {
        for e in entries.flatten() {
            let tv = e.path().join(".tool-versions");
            if let Ok(txt) = fs::read_to_string(&tv) {
                for line in txt.lines() {
                    if let Some(c) = NODE_TV_RE.captures(line)
                        && let Ok(maj) = c[1].parse::<u32>()
                    {
                        *counts.entry(maj).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    counts
        .into_iter()
        .max_by_key(|&(maj, cnt)| (cnt, maj))
        .map(|(maj, _)| maj)
        .unwrap_or(24)
}

fn scan_global_npm_packages(node_prefix: &Path) -> Vec<(String, String)> {
    let mut pkgs = Vec::new();
    let nm = node_prefix.join("lib").join("node_modules");
    let Ok(entries) = fs::read_dir(&nm) else {
        return pkgs;
    };
    let read_ver = |dir: &Path| -> Option<String> {
        let raw = fs::read_to_string(dir.join("package.json")).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        val.get("version").and_then(|v| v.as_str()).map(String::from)
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if !p.is_dir() || name.starts_with('.') || name == "npm" || name == "corepack" {
            continue;
        }
        if name.starts_with('@') {
            if let Ok(sub) = fs::read_dir(&p) {
                for se in sub.flatten() {
                    let sp = se.path();
                    if sp.is_dir()
                        && let Some(ver) = read_ver(&sp)
                    {
                        let full = format!("{name}/{}", se.file_name().to_string_lossy());
                        pkgs.push((full, ver));
                    }
                }
            }
        } else if let Some(ver) = read_ver(&p) {
            pkgs.push((name, ver));
        }
    }
    pkgs.sort_by(|a, b| a.0.cmp(&b.0));
    pkgs
}

pub fn task_node_and_npm(ctx: &RunContext) -> TaskResult {
    let node_bin = ctx.hp.local_bin.join("node");
    if !node_bin.exists() {
        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Skipped)
            .with_note("~/.local/bin/node not found");
    }
    let node_s = node_bin.to_string_lossy().to_string();
    let npm_bin = ctx.hp.local_bin.join("npm");
    let npm_s = npm_bin.to_string_lossy().to_string();
    let major = detect_node_major_pin(ctx);

    static NODE_DIR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"node-(v\d+\.\d+\.\d+)-").unwrap());
    let node_prefix = fs::canonicalize(&node_bin)
        .ok()
        .and_then(|p| p.parent().and_then(|b| b.parent()).map(Path::to_path_buf));
    let fast_node_ver = node_prefix
        .as_ref()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()))
        .and_then(|n| NODE_DIR_RE.captures(n).map(|c| c[1].to_string()));

    // In dry-run mode, read local Node version + global package.json directly in pure Rust
    // and check registry.npmjs.org/<pkg>/latest in parallel (~0.25s vs 5.05s `npm outdated -g`!).
    if ctx.dry_run
        && let (Some(installed), Some(prefix)) = (fast_node_ver.clone(), node_prefix.as_ref())
    {
        let globals = scan_global_npm_packages(prefix);
        let (idx_res, npm_res) = io_join(
            || ctx.http.get_json(NODE_INDEX_URL, 15),
            || -> Result<Vec<String>, String> {
                if globals.is_empty() {
                    return Ok(Vec::new());
                }
                std::thread::scope(|s| {
                    let handles: Vec<_> = globals
                        .iter()
                        .map(|(pkg, cur_v)| {
                            s.spawn(move || -> Result<Option<String>, String> {
                                let encoded = pkg.replace('/', "%2F");
                                let url = format!("https://registry.npmjs.org/{encoded}/latest");
                                let meta = ctx.http.get_json(&url, 10)?;
                                let latest = meta
                                    .get("version")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if !latest.is_empty() && ver_cmp(cur_v, latest).is_lt() {
                                    Ok(Some(pkg.clone()))
                                } else {
                                    Ok(None)
                                }
                            })
                        })
                        .collect();
                    let mut out = Vec::new();
                    for h in handles {
                        match h.join() {
                            Ok(Ok(Some(p))) => out.push(p),
                            Ok(Ok(None)) => {}
                            Ok(Err(e)) => return Err(e),
                            Err(_) => return Err("npm registry worker panicked".into()),
                        }
                    }
                    out.sort();
                    Ok(out)
                })
            },
        );
        let index = match idx_res {
            Ok(serde_json::Value::Array(arr)) => arr,
            Ok(_) => {
                return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                    .with_before_after(&installed, &installed)
                    .with_error("Unexpected nodejs.org index JSON");
            }
            Err(e) => {
                return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                    .with_before_after(&installed, &installed)
                    .with_error(e);
            }
        };
        let outdated_pkgs = match npm_res {
            Ok(v) => v,
            Err(e) => {
                return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                    .with_before_after(&installed, &installed)
                    .with_error(format!("npm registry check failed: {e}"));
            }
        };
        let prefix_v = format!("v{major}.");
        let cand = index.iter().find(|x| {
            let ver_ok = x
                .get("version")
                .and_then(|v| v.as_str())
                .map(|s| s.starts_with(&prefix_v))
                .unwrap_or(false);
            let file_ok = x
                .get("files")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().any(|f| f.as_str() == Some("linux-x64")))
                .unwrap_or(false);
            ver_ok && file_ok
        });
        let Some(latest_node) = cand.and_then(|c| c.get("version")).and_then(|v| v.as_str()) else {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(format!("No linux-x64 Node v{major}.x release found in nodejs.org index"));
        };
        let node_needs_update = ver_cmp(&installed, latest_node).is_lt();
        if !node_needs_update && outdated_pkgs.is_empty() {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::UpToDate)
                .with_before_after(&installed, &installed)
                .with_note(format!(
                    "Pinned to Node {major}.x LTS (.tool-versions); 0 outdated global npm pkgs"
                ));
        }
        let mut notes = Vec::new();
        if node_needs_update {
            notes.push(format!("Would upgrade Node {installed} -> {latest_node} (v{major}.x pin)"));
        }
        if !outdated_pkgs.is_empty() {
            notes.push(format!("Would update global npm: {}", outdated_pkgs.join(", ")));
        }
        let after = if node_needs_update {
            latest_node.to_string()
        } else {
            format!("{installed} (+{} npm)", outdated_pkgs.len())
        };
        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Available)
            .with_before_after(&installed, after)
            .with_notes(notes);
    }

    // Run node -v, nodejs.org index fetch, and npm outdated -g concurrently!
    let (cur_p, (idx_res, npm_out_opt)) = io_join(
        || ctx.run(&[&node_s, "-v"], 15.0),
        || {
            io_join(
                || ctx.http.get_json(NODE_INDEX_URL, 20),
                || {
                    npm_bin
                        .exists()
                        .then(|| ctx.run(&[&npm_s, "outdated", "-g", "--json"], 60.0))
                },
            )
        },
    );
    let installed = cur_p.stdout.trim().to_string();
    let index = match idx_res {
        Ok(serde_json::Value::Array(arr)) => arr,
        Ok(_) => {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error("Unexpected nodejs.org index JSON");
        }
        Err(e) => {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };

    let prefix = format!("v{major}.");
    let cand = index.iter().find(|x| {
        let ver_ok = x
            .get("version")
            .and_then(|v| v.as_str())
            .map(|s| s.starts_with(&prefix))
            .unwrap_or(false);
        let file_ok = x
            .get("files")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|f| f.as_str() == Some("linux-x64")))
            .unwrap_or(false);
        ver_ok && file_ok
    });
    let Some(latest_node) = cand.and_then(|c| c.get("version")).and_then(|v| v.as_str()) else {
        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(format!("No linux-x64 Node v{major}.x release found in nodejs.org index"));
    };
    let node_needs_update = ver_cmp(&installed, latest_node).is_lt();

    let mut outdated_pkgs: Vec<String> = Vec::new();
    if let Some(out_p) = npm_out_opt {
        if !out_p.stdout.trim().is_empty() {
            match serde_json::from_str::<serde_json::Value>(&out_p.stdout) {
                Ok(serde_json::Value::Object(map)) => {
                    if let Some(err_v) = map.get("error") {
                        let summary = err_v
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| err_v.to_string());
                        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                            .with_before_after(&installed, &installed)
                            .with_error(format!("npm outdated -g failed: {}", snip(&summary, 180)));
                    }
                    outdated_pkgs = map.keys().cloned().collect();
                    outdated_pkgs.sort();
                }
                Err(_) if out_p.code != 0 && out_p.code != 1 => {
                    return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                        .with_before_after(&installed, &installed)
                        .with_error(format!("npm outdated -g failed (rc={})", out_p.code));
                }
                _ => {}
            }
        }
    }

    if !node_needs_update && outdated_pkgs.is_empty() {
        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::UpToDate)
            .with_before_after(&installed, &installed)
            .with_note(format!(
                "Pinned to Node {major}.x LTS (.tool-versions); 0 outdated global npm pkgs"
            ));
    }

    if ctx.dry_run {
        let mut notes = Vec::new();
        if node_needs_update {
            notes.push(format!("Would upgrade Node {installed} -> {latest_node} (v{major}.x pin)"));
        }
        if !outdated_pkgs.is_empty() {
            notes.push(format!("Would update global npm: {}", outdated_pkgs.join(", ")));
        }
        let after = if node_needs_update {
            latest_node.to_string()
        } else {
            format!("{installed} (+{} npm)", outdated_pkgs.len())
        };
        return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Available)
            .with_before_after(&installed, after)
            .with_notes(notes);
    }

    let mut notes = Vec::new();
    let after_str = if node_needs_update {
        let mut existing_globals: Vec<String> = Vec::new();
        if npm_bin.exists() {
            let gl = ctx.run(&[&npm_s, "list", "-g", "--depth=0", "--json"], 30.0);
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&gl.stdout)
                && let Some(deps) = val.get("dependencies").and_then(|v| v.as_object())
            {
                for k in deps.keys() {
                    if k != "npm" && k != "corepack" {
                        existing_globals.push(k.clone());
                    }
                }
            }
        }
        let old_prefix = fs::canonicalize(&node_bin)
            .ok()
            .and_then(|p| p.parent().and_then(|b| b.parent()).map(Path::to_path_buf));
        let tar_name = format!("node-{latest_node}-linux-x64.tar.xz");
        let sums_url = format!("https://nodejs.org/dist/{latest_node}/SHASUMS256.txt");
        let sums_text = match ctx.http.get_text(&sums_url, 20) {
            Ok(t) => t,
            Err(e) => {
                return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                    .with_before_after(&installed, &installed)
                    .with_error(e);
            }
        };
        let sha256_hex = sums_text.lines().find_map(|line| {
            let mut it = line.split_whitespace();
            let h = it.next()?;
            let n = it.next()?;
            (n == tar_name).then(|| h.to_string())
        });
        let Some(sha) = sha256_hex else {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(format!("Could not find SHA-256 for {tar_name} in SHASUMS256.txt"));
        };
        let tag = tmp_tag();
        let stage = ctx.hp.nodejs_share.join(format!(".upd-node.stage.{tag}"));
        let staged_target = ctx
            .hp
            .nodejs_share
            .join(format!(".upd-node-{latest_node}.new.{tag}"));
        let final_dir = ctx.hp.nodejs_share.join(format!("node-{latest_node}-linux-x64"));

        let up_res = (|| -> Result<(), String> {
            let tmp = tempfile::Builder::new()
                .prefix("upd-node-")
                .tempdir()
                .map_err(|e| e.to_string())?;
            let tpath = tmp.path().join(&tar_name);
            ctx.http.download_verified(
                &format!("https://nodejs.org/dist/{latest_node}/{tar_name}"),
                &tpath,
                Some(&sha),
                None,
                None,
                None,
                true,
                300,
            )?;
            fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
            let tp_s = tpath.to_string_lossy().to_string();
            let st_s = stage.to_string_lossy().to_string();
            let ex = ctx.run(&["tar", "-xJf", &tp_s, "-C", &st_s], 180.0);
            if ex.code != 0 {
                return Err(format!("tar -xJf failed: {}", snip(&ex.stderr, 180)));
            }
            let extracted = stage.join(format!("node-{latest_node}-linux-x64"));
            fs::rename(&extracted, &staged_target).map_err(|e| e.to_string())?;
            atomic_swap_dir(
                &staged_target,
                &final_dir,
                Some(|d: &Path| assert_exec(&d.join("bin").join("node"), &["-v"], ctx)),
            )?;
            let mut new_env = ctx.env.clone();
            let prev_path = new_env.get("PATH").cloned().unwrap_or_default();
            new_env.insert(
                "PATH".to_string(),
                format!("{}:{prev_path}", final_dir.join("bin").display()),
            );
            let new_npm_s = final_dir.join("bin").join("npm").to_string_lossy().to_string();
            for pkg in &existing_globals {
                let spec = format!("{pkg}@latest");
                let ins = ctx.run_with_env(&[&new_npm_s, "install", "-g", &spec], &new_env, None, 300.0);
                if ins.code != 0 {
                    return Err(format!(
                        "Reinstalling global npm {pkg} failed: {}",
                        snip(&ins.stderr, 160)
                    ));
                }
            }
            if let Some(ref old_p) = old_prefix
                && let Ok(entries) = fs::read_dir(&ctx.hp.local_bin)
            {
                for e in entries.flatten() {
                    let ep = e.path();
                    if ep.is_symlink()
                        && let Ok(real) = fs::canonicalize(&ep)
                        && real.starts_with(old_p)
                    {
                        let cand_bin = final_dir.join("bin").join(e.file_name());
                        if cand_bin.exists() {
                            let _ = atomic_symlink(&cand_bin, &ep);
                        }
                    }
                }
            }
            for base_cmd in ["node", "npm", "npx"] {
                atomic_symlink(&final_dir.join("bin").join(base_cmd), &ctx.hp.local_bin.join(base_cmd))
                    .map_err(|e| e.to_string())?;
            }
            if final_dir.join("bin").join("gemini").exists() {
                let _ = atomic_symlink(&final_dir.join("bin").join("gemini"), &ctx.hp.local_bin.join("gemini"));
            }
            assert_exec(&ctx.hp.local_bin.join("node"), &["-v"], ctx)?;
            notes.push(format!("Node upgraded {installed} -> {latest_node}"));
            if let Some(ref old_p) = old_prefix
                && *old_p != final_dir
                && old_p.starts_with(&ctx.hp.nodejs_share)
            {
                let _ = ctx
                    .cleaner
                    .safe_delete(old_p, std::slice::from_ref(&ctx.hp.nodejs_share), false, false, false);
                if let Some(n) = old_p.file_name().and_then(|s| s.to_str()) {
                    notes.push(format!("Removed superseded {n}"));
                }
            }
            Ok(())
        })();
        let _ = cleanup_owned_staging_dir(&stage);
        let _ = cleanup_owned_staging_dir(&staged_target);
        if let Err(e) = up_res {
            return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
        latest_node.to_string()
    } else {
        let mut updated_names = Vec::new();
        for pkg in &outdated_pkgs {
            let spec = format!("{pkg}@latest");
            let r = ctx.run(&[&npm_s, "install", "-g", &spec], 300.0);
            if r.code != 0 {
                return TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Failed)
                    .with_before_after(&installed, &installed)
                    .with_error(format!("npm install -g {spec} failed: {}", snip(&r.stderr, 160)));
            }
            updated_names.push(pkg.clone());
            notes.push(format!("Updated npm global {pkg}"));
        }
        format!("{installed} (+{})", updated_names.join(", "))
    };

    TaskResult::new("nodejs", "runtimes", "Node.js LTS & global npm", Status::Updated)
        .with_before_after(&installed, after_str)
        .with_notes(notes)
}

pub fn task_uv_and_python(ctx: &RunContext) -> TaskResult {
    let Some(uv_bin) = discover_uv_bin(&ctx.hp) else {
        return TaskResult::new("uv-python", "runtimes", "uv & managed Python", Status::Skipped)
            .with_note("uv binary not found");
    };
    let uv_s = uv_bin.to_string_lossy().to_string();
    let cur_uv = ctx.run(&[&uv_s, "--version"], 15.0).stdout.trim().to_string();

    static MINOR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^cpython-(3\.\d+)-").unwrap());
    let mut managed_links: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&ctx.hp.uv_python) {
        let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        items.sort();
        for item in items {
            if item.is_symlink()
                && let Some(name) = item.file_name().and_then(|n| n.to_str())
                && let Some(c) = MINOR_RE.captures(name)
            {
                managed_links.push((c[1].to_string(), item));
            }
        }
    }

    if ctx.dry_run {
        let (dry_self, plist) = io_join(
            || ctx.run(&[&uv_s, "self", "update", "--dry-run"], 30.0),
            || ctx.run(&[&uv_s, "python", "list", "--managed-python"], 30.0),
        );
        if dry_self.code != 0 {
            return TaskResult::new("uv-python", "runtimes", "uv & managed Python", Status::Failed)
                .with_before_after(&cur_uv, &cur_uv)
                .with_error(format!(
                    "uv self update --dry-run failed (rc={}): {}",
                    dry_self.code,
                    snip(&dry_self.stderr, 160)
                ));
        }
        if plist.code != 0 {
            return TaskResult::new("uv-python", "runtimes", "uv & managed Python", Status::Failed)
                .with_before_after(&cur_uv, &cur_uv)
                .with_error(format!(
                    "uv python list failed (rc={}): {}",
                    plist.code,
                    snip(&plist.stderr, 160)
                ));
        }
        let combined = format!("{}\n{}", dry_self.stdout, dry_self.stderr).to_ascii_lowercase();
        let needs_uv = combined.contains("would update");
        let mut py_avail = Vec::new();
        {
            for (minor, sym) in &managed_links {
                let Ok(real) = fs::canonicalize(sym) else {
                    continue;
                };
                let cur_name = real.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let pat = format!(r"cpython-({}\.\d+)-", regex::escape(minor));
                let Ok(re) = Regex::new(&pat) else {
                    continue;
                };
                let Some(cur_v) = re.captures(cur_name).map(|c| c[1].to_string()) else {
                    continue;
                };
                let best_v = re
                    .captures_iter(&plist.stdout)
                    .map(|c| c[1].to_string())
                    .max_by_key(|v| parse_version_tuple(v));
                if let Some(bv) = best_v
                    && ver_cmp(&cur_v, &bv).is_lt()
                {
                    py_avail.push(format!("Python {cur_v} -> {bv}"));
                }
            }
        }
        let needs_any = needs_uv || !py_avail.is_empty();
        let minors: Vec<&str> = managed_links.iter().map(|(m, _)| m.as_str()).collect();
        let mut notes = vec![format!(
            "Managed minors: {}",
            if minors.is_empty() {
                "none".to_string()
            } else {
                minors.join(", ")
            }
        )];
        notes.extend(py_avail);
        return TaskResult::new(
            "uv-python",
            "runtimes",
            "uv & managed Python",
            if needs_any {
                Status::Available
            } else {
                Status::UpToDate
            },
        )
        .with_before_after(
            &cur_uv,
            if needs_any { "update available" } else { &cur_uv },
        )
        .with_notes(notes);
    }

    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut changed = false;
    let su = ctx.run(&[&uv_s, "self", "update"], 180.0);
    let after_uv = ctx.run(&[&uv_s, "--version"], 15.0).stdout.trim().to_string();
    if after_uv != cur_uv {
        changed = true;
        notes.push(format!("uv {cur_uv} -> {after_uv}"));
    } else if su.code != 0 {
        notes.push(format!("uv self update note: {}", snip(&su.stderr, 120)));
    }
    for (minor, sym) in &managed_links {
        let before_py = fs::canonicalize(sym)
            .ok()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .unwrap_or_else(|| "missing".to_string());
        let up = ctx.run(&[&uv_s, "python", "upgrade", minor], 300.0);
        if up.code != 0 {
            errors.push(format!("uv python upgrade {minor}: {}", snip(&up.stderr, 120)));
            continue;
        }
        let after_py = fs::canonicalize(sym)
            .ok()
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .unwrap_or_else(|| before_py.clone());
        if after_py != before_py {
            changed = true;
            notes.push(format!("Python {minor}: {before_py} -> {after_py}"));
        }
    }
    if !errors.is_empty() {
        return TaskResult::new("uv-python", "runtimes", "uv & managed Python", Status::Failed)
            .with_before_after(&cur_uv, &after_uv)
            .with_notes(notes)
            .with_error(errors.join("; "));
    }
    let minors: Vec<&str> = managed_links.iter().map(|(m, _)| m.as_str()).collect();
    if notes.is_empty() {
        notes.push(format!("Managed Pythons ({}) up to date", minors.join(", ")));
    }
    TaskResult::new(
        "uv-python",
        "runtimes",
        "uv & managed Python",
        if changed {
            Status::Updated
        } else {
            Status::UpToDate
        },
    )
    .with_before_after(&cur_uv, &after_uv)
    .with_notes(notes)
}
