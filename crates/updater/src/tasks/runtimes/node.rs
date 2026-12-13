use crate::ctx::{RunContext, assert_exec, snip};
use crate::model::{NODE_INDEX_URL, NODEJS_ALLOWED_HOSTS, Status, TaskResult, ver_cmp};
use crate::paths::TAR_BIN;
use crate::sys::{
    atomic_swap_dir, atomic_symlink, cleanup_owned_staging_dir, run_bounded_pool, tmp_tag,
};
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

fn detect_node_major_pin(ctx: &RunContext) -> u32 {
    if let Some(m) = ctx.args.node_major {
        return m;
    }
    static NODE_TV_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*nodejs\s+(\d+)\.").unwrap());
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
        val.get("version")
            .and_then(|v| v.as_str())
            .map(String::from)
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
        return TaskResult::new(
            "nodejs",
            "runtimes",
            "Node.js LTS & global npm",
            Status::Skipped,
        )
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

    if ctx.dry_run
        && let (Some(installed), Some(prefix)) = (fast_node_ver.clone(), node_prefix.as_ref())
    {
        let globals = scan_global_npm_packages(prefix);
        let pool_limit = ctx.args.workers.clamp(1, 6);
        let (idx_res, npm_res) = ctx.io_join(
            || ctx.http.get_json(NODE_INDEX_URL, 15),
            || -> Result<Vec<String>, String> {
                if globals.is_empty() {
                    return Ok(Vec::new());
                }
                let checks = run_bounded_pool(
                    globals,
                    pool_limit,
                    Some(&ctx.cancel),
                    |(pkg, cur_v)| -> Result<Option<String>, String> {
                        let encoded = pkg.replace('/', "%2F");
                        let url = format!("https://registry.npmjs.org/{encoded}/latest");
                        let meta = ctx.http.get_json(&url, 10)?;
                        let latest = meta.get("version").and_then(|v| v.as_str()).unwrap_or("");
                        if !latest.is_empty() && ver_cmp(cur_v, latest).is_lt() {
                            Ok(Some(pkg.clone()))
                        } else {
                            Ok(None)
                        }
                    },
                );
                let mut out = Vec::new();
                for r in checks {
                    if let Some(p) = r? {
                        out.push(p);
                    }
                }
                out.sort();
                Ok(out)
            },
        );
        let index = match idx_res {
            Ok(serde_json::Value::Array(arr)) => arr,
            Ok(_) => {
                return TaskResult::new(
                    "nodejs",
                    "runtimes",
                    "Node.js LTS & global npm",
                    Status::Failed,
                )
                .with_before_after(&installed, &installed)
                .with_error("Unexpected nodejs.org index JSON");
            }
            Err(e) => {
                return TaskResult::new(
                    "nodejs",
                    "runtimes",
                    "Node.js LTS & global npm",
                    Status::Failed,
                )
                .with_before_after(&installed, &installed)
                .with_error(e);
            }
        };
        let outdated_pkgs = match npm_res {
            Ok(v) => v,
            Err(e) => {
                return TaskResult::new(
                    "nodejs",
                    "runtimes",
                    "Node.js LTS & global npm",
                    Status::Failed,
                )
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
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::Failed,
            )
            .with_before_after(&installed, &installed)
            .with_error(format!(
                "No linux-x64 Node v{major}.x release found in nodejs.org index"
            ));
        };
        let node_needs_update = ver_cmp(&installed, latest_node).is_lt();
        if !node_needs_update && outdated_pkgs.is_empty() {
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::UpToDate,
            )
            .with_before_after(&installed, &installed)
            .with_note(format!(
                "Pinned to Node {major}.x LTS (.tool-versions); 0 outdated global npm pkgs"
            ));
        }
        let mut notes = Vec::new();
        if node_needs_update {
            notes.push(format!(
                "Would upgrade Node {installed} -> {latest_node} (v{major}.x pin)"
            ));
        }
        if !outdated_pkgs.is_empty() {
            notes.push(format!(
                "Would update global npm: {}",
                outdated_pkgs.join(", ")
            ));
        }
        let after = if node_needs_update {
            latest_node.to_string()
        } else {
            format!("{installed} (+{} npm)", outdated_pkgs.len())
        };
        return TaskResult::new(
            "nodejs",
            "runtimes",
            "Node.js LTS & global npm",
            Status::Available,
        )
        .with_before_after(&installed, after)
        .with_notes(notes);
    }

    let (cur_p, (idx_res, npm_out_opt)) = ctx.io_join(
        || ctx.run(&[&node_s, "-v"], 15.0),
        || {
            ctx.io_join(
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
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::Failed,
            )
            .with_before_after(&installed, &installed)
            .with_error("Unexpected nodejs.org index JSON");
        }
        Err(e) => {
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::Failed,
            )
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
        return TaskResult::new(
            "nodejs",
            "runtimes",
            "Node.js LTS & global npm",
            Status::Failed,
        )
        .with_before_after(&installed, &installed)
        .with_error(format!(
            "No linux-x64 Node v{major}.x release found in nodejs.org index"
        ));
    };
    let node_needs_update = ver_cmp(&installed, latest_node).is_lt();

    let mut outdated_pkgs: Vec<String> = Vec::new();
    if let Some(out_p) = npm_out_opt
        && !out_p.stdout.trim().is_empty()
    {
        match serde_json::from_str::<serde_json::Value>(&out_p.stdout) {
            Ok(serde_json::Value::Object(map)) => {
                if let Some(err_v) = map.get("error") {
                    let summary = err_v
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| err_v.to_string());
                    return TaskResult::new(
                        "nodejs",
                        "runtimes",
                        "Node.js LTS & global npm",
                        Status::Failed,
                    )
                    .with_before_after(&installed, &installed)
                    .with_error(format!("npm outdated -g failed: {}", snip(&summary, 180)));
                }
                outdated_pkgs = map.keys().cloned().collect();
                outdated_pkgs.sort();
            }
            Err(_) if out_p.code != 0 && out_p.code != 1 => {
                return TaskResult::new(
                    "nodejs",
                    "runtimes",
                    "Node.js LTS & global npm",
                    Status::Failed,
                )
                .with_before_after(&installed, &installed)
                .with_error(format!("npm outdated -g failed (rc={})", out_p.code));
            }
            _ => {}
        }
    }

    if !node_needs_update && outdated_pkgs.is_empty() {
        return TaskResult::new(
            "nodejs",
            "runtimes",
            "Node.js LTS & global npm",
            Status::UpToDate,
        )
        .with_before_after(&installed, &installed)
        .with_note(format!(
            "Pinned to Node {major}.x LTS (.tool-versions); 0 outdated global npm pkgs"
        ));
    }

    if ctx.dry_run {
        let mut notes = Vec::new();
        if node_needs_update {
            notes.push(format!(
                "Would upgrade Node {installed} -> {latest_node} (v{major}.x pin)"
            ));
        }
        if !outdated_pkgs.is_empty() {
            notes.push(format!(
                "Would update global npm: {}",
                outdated_pkgs.join(", ")
            ));
        }
        let after = if node_needs_update {
            latest_node.to_string()
        } else {
            format!("{installed} (+{} npm)", outdated_pkgs.len())
        };
        return TaskResult::new(
            "nodejs",
            "runtimes",
            "Node.js LTS & global npm",
            Status::Available,
        )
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
        let sums_text =
            match ctx
                .http
                .get_text_with_hosts(&sums_url, 20, Some(NODEJS_ALLOWED_HOSTS))
            {
                Ok(t) => t,
                Err(e) => {
                    return TaskResult::new(
                        "nodejs",
                        "runtimes",
                        "Node.js LTS & global npm",
                        Status::Failed,
                    )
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
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::Failed,
            )
            .with_before_after(&installed, &installed)
            .with_error(format!(
                "Could not find SHA-256 for {tar_name} in SHASUMS256.txt"
            ));
        };
        let tag = tmp_tag();
        let stage = ctx.hp.nodejs_share.join(format!(".upd-node.stage.{tag}"));
        let staged_target = ctx
            .hp
            .nodejs_share
            .join(format!(".upd-node-{latest_node}.new.{tag}"));
        let final_dir = ctx
            .hp
            .nodejs_share
            .join(format!("node-{latest_node}-linux-x64"));

        let up_res = (|| -> Result<(), String> {
            let tmp = tempfile::Builder::new()
                .prefix("upd-node-")
                .tempdir()
                .map_err(|e| e.to_string())?;
            let tpath = tmp.path().join(&tar_name);
            ctx.http.download_verified_with_hosts(
                &format!("https://nodejs.org/dist/{latest_node}/{tar_name}"),
                &tpath,
                Some(&sha),
                None,
                None,
                None,
                true,
                300,
                Some(NODEJS_ALLOWED_HOSTS),
            )?;
            fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
            let tp_s = tpath.to_string_lossy().to_string();
            let st_s = stage.to_string_lossy().to_string();
            let ex = ctx.run(&[TAR_BIN, "-xJf", &tp_s, "-C", &st_s], 180.0);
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
            let new_npm_s = final_dir
                .join("bin")
                .join("npm")
                .to_string_lossy()
                .to_string();
            for pkg in &existing_globals {
                let spec = format!("{pkg}@latest");
                let ins =
                    ctx.run_with_env(&[&new_npm_s, "install", "-g", &spec], &new_env, None, 300.0);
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
                atomic_symlink(
                    &final_dir.join("bin").join(base_cmd),
                    &ctx.hp.local_bin.join(base_cmd),
                )
                .map_err(|e| e.to_string())?;
            }
            if final_dir.join("bin").join("gemini").exists() {
                let _ = atomic_symlink(
                    &final_dir.join("bin").join("gemini"),
                    &ctx.hp.local_bin.join("gemini"),
                );
            }
            assert_exec(&ctx.hp.local_bin.join("node"), &["-v"], ctx)?;
            notes.push(format!("Node upgraded {installed} -> {latest_node}"));
            if let Some(ref old_p) = old_prefix
                && *old_p != final_dir
                && old_p.starts_with(&ctx.hp.nodejs_share)
            {
                match ctx.cleaner.safe_delete(
                    old_p,
                    std::slice::from_ref(&ctx.hp.local_share),
                    false,
                    false,
                    false,
                ) {
                    Ok((true, _, _)) => {
                        if let Some(n) = old_p.file_name().and_then(|s| s.to_str()) {
                            notes.push(format!("Removed superseded {n}"));
                        }
                    }
                    Ok((false, _, _)) => {}
                    Err(e) => {
                        if e.is_actionable() {
                            return Err(format!(
                                "Node upgraded {installed} -> {latest_node}, but removing superseded {} failed: {}",
                                old_p.display(),
                                e.message
                            ));
                        }
                        if let Some(n) = old_p.file_name().and_then(|s| s.to_str()) {
                            notes.push(format!("Kept superseded {n} ({})", e.message));
                        }
                    }
                }
            }
            Ok(())
        })();
        let _ = cleanup_owned_staging_dir(&stage);
        let _ = cleanup_owned_staging_dir(&staged_target);
        if let Err(e) = up_res {
            return TaskResult::new(
                "nodejs",
                "runtimes",
                "Node.js LTS & global npm",
                Status::Failed,
            )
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
                return TaskResult::new(
                    "nodejs",
                    "runtimes",
                    "Node.js LTS & global npm",
                    Status::Failed,
                )
                .with_before_after(&installed, &installed)
                .with_error(format!(
                    "npm install -g {spec} failed: {}",
                    snip(&r.stderr, 160)
                ));
            }
            updated_names.push(pkg.clone());
            notes.push(format!("Updated npm global {pkg}"));
        }
        format!("{installed} (+{})", updated_names.join(", "))
    };

    TaskResult::new(
        "nodejs",
        "runtimes",
        "Node.js LTS & global npm",
        Status::Updated,
    )
    .with_before_after(&installed, after_str)
    .with_notes(notes)
}
