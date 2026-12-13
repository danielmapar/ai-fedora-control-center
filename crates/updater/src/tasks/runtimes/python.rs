use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult, parse_version_tuple, ver_cmp};
use crate::paths::discover_uv_bin;
use regex::Regex;
use std::fs;
use std::path::PathBuf;
use std::sync::LazyLock;

pub fn task_uv_and_python(ctx: &RunContext) -> TaskResult {
    let Some(uv_bin) = discover_uv_bin(&ctx.hp) else {
        return TaskResult::new(
            "uv-python",
            "runtimes",
            "uv & managed Python",
            Status::Skipped,
        )
        .with_note("uv binary not found");
    };
    let uv_s = uv_bin.to_string_lossy().to_string();
    let cur_uv = ctx
        .run(&[&uv_s, "--version"], 15.0)
        .stdout
        .trim()
        .to_string();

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
        let (dry_self, plist) = ctx.io_join(
            || ctx.run(&[&uv_s, "self", "update", "--dry-run"], 30.0),
            || ctx.run(&[&uv_s, "python", "list", "--managed-python"], 30.0),
        );
        if dry_self.code != 0 {
            return TaskResult::new(
                "uv-python",
                "runtimes",
                "uv & managed Python",
                Status::Failed,
            )
            .with_before_after(&cur_uv, &cur_uv)
            .with_error(format!(
                "uv self update --dry-run failed (rc={}): {}",
                dry_self.code,
                snip(&dry_self.stderr, 160)
            ));
        }
        if plist.code != 0 {
            return TaskResult::new(
                "uv-python",
                "runtimes",
                "uv & managed Python",
                Status::Failed,
            )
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
            if needs_any {
                "update available"
            } else {
                &cur_uv
            },
        )
        .with_notes(notes);
    }

    let mut notes = Vec::new();
    let mut errors = Vec::new();
    let mut changed = false;
    let su = ctx.run(&[&uv_s, "self", "update"], 180.0);
    let after_uv = ctx
        .run(&[&uv_s, "--version"], 15.0)
        .stdout
        .trim()
        .to_string();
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
            errors.push(format!(
                "uv python upgrade {minor}: {}",
                snip(&up.stderr, 120)
            ));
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
        return TaskResult::new(
            "uv-python",
            "runtimes",
            "uv & managed Python",
            Status::Failed,
        )
        .with_before_after(&cur_uv, &after_uv)
        .with_notes(notes)
        .with_error(errors.join("; "));
    }
    let minors: Vec<&str> = managed_links.iter().map(|(m, _)| m.as_str()).collect();
    if notes.is_empty() {
        notes.push(format!(
            "Managed Pythons ({}) up to date",
            minors.join(", ")
        ));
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
