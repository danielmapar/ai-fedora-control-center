use crate::cleaner::{CleanerErrorKind, ContainerEmptyOutcome, newest_mtime_age_days_strict};
use crate::ctx::{RunContext, snip};
use crate::model::{CLAUDE_BUILD_SCRATCH_PREFIXES, fmt_bytes};
use crate::paths::HostPaths;
use crate::sys::{current_uid, matching_running_processes};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

pub(crate) fn stat_real_dir_strict(p: &Path, label: &str, issues: &mut Vec<String>) -> bool {
    match fs::symlink_metadata(p) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            issues.push(format!("cannot stat {label} ({}): {e}", p.display()));
            false
        }
    }
}

pub(crate) fn read_dir_paths_strict(
    dir: &Path,
    label: &str,
    issues: &mut Vec<String>,
) -> Vec<PathBuf> {
    if !stat_real_dir_strict(dir, label, issues) {
        return Vec::new();
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            issues.push(format!("cannot read {label} ({}): {e}", dir.display()));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for entry_res in rd {
        match entry_res {
            Ok(e) => out.push(e.path()),
            Err(e) => issues.push(format!(
                "cannot read entry in {label} ({}): {e}",
                dir.display()
            )),
        }
    }
    out
}

fn find_workspace_cargo_tomls(
    hp: &HostPaths,
    max_depth: usize,
    issues: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !stat_real_dir_strict(&hp.workspace, "workspace", issues) {
        return out;
    }
    walk_cargo_tomls(&hp.workspace, 0, max_depth, &mut out, issues);
    out
}

fn walk_cargo_tomls(
    cur: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
    issues: &mut Vec<String>,
) {
    if depth >= 1
        && fs::symlink_metadata(cur.join("Cargo.toml"))
            .map(|m| m.is_file())
            .unwrap_or(false)
    {
        out.push(cur.join("Cargo.toml"));
    }
    if depth >= max_depth {
        return;
    }
    let mut dirs: Vec<PathBuf> = read_dir_paths_strict(cur, "workspace", issues)
        .into_iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !matches!(
                name,
                ".git"
                    | "node_modules"
                    | "target"
                    | "iphone-backup"
                    | "pi-backups"
                    | "lab-rust-migration"
            ) && stat_real_dir_strict(p, "workspace subdir", issues)
        })
        .collect();
    dirs.sort();
    for d in dirs {
        walk_cargo_tomls(&d, depth + 1, max_depth, out, issues);
    }
}

fn is_brain_scratch_build_name(name: &str) -> bool {
    name == "target" || name.starts_with(".shared-target") || name.starts_with("cargo-target-")
}

/// Clean non-worktree build scratch, aged Antigravity brain targets, workspace Rust `target/`,
/// workspace JS/Python caches, and deep dev caches — always passing trusted base roots.
pub(crate) fn clean_build_artifacts_and_dev_caches(
    ctx: &RunContext,
    notes: &mut Vec<String>,
    errors: &mut Vec<String>,
    scan_issues: &mut Vec<String>,
) -> u64 {
    let procs_running =
        matching_running_processes(&["/java", "gradle", "buildah", "podman", "/cargo", "/rustc"]);
    clean_build_artifacts_and_dev_caches_with_guards(
        ctx,
        notes,
        errors,
        scan_issues,
        [
            procs_running[0],
            procs_running[1],
            procs_running[2],
            procs_running[3],
            procs_running[4],
            procs_running[5],
        ],
    )
}

pub(crate) fn clean_build_artifacts_and_dev_caches_with_guards(
    ctx: &RunContext,
    notes: &mut Vec<String>,
    errors: &mut Vec<String>,
    scan_issues: &mut Vec<String>,
    procs_running: [bool; 6],
) -> u64 {
    let mut reclaimed = 0u64;
    let scratch_age = ctx.args.scratch_age;

    // 2. Non-worktree ephemeral build scratch inside Claude run-tools/build
    // R10-04 / R10-05: Route ALL ordinary build-scratch candidates through `safe_delete_aged_no_git`
    // (complete recursive newest-mtime + nested `.git` rejection at any depth + fail-closed limits +
    // inventory-verified TOCTOU-safe deletion!). Trusted base root is `~/.claude`.
    let rtb = &ctx.hp.claude_run_tools_build;
    let claude_root = ctx.hp.home.join(".claude");
    let rtb_entries = read_dir_paths_strict(rtb, "claude run-tools/build", scan_issues);
    if !rtb_entries.is_empty() {
        let mut candidates: Vec<PathBuf> = rtb_entries
            .into_iter()
            .filter(|child| {
                let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
                CLAUDE_BUILD_SCRATCH_PREFIXES
                    .iter()
                    .any(|p| name.starts_with(p))
                    && stat_real_dir_strict(child, "claude build scratch", scan_issues)
                    && fs::symlink_metadata(child.join(".git")).is_err()
            })
            .collect();
        candidates.sort();
        let trusted_claude = std::slice::from_ref(&claude_root);
        let mut kept_notes: Vec<String> = Vec::new();
        let (rtb_cnt, rtb_sz): (usize, u64) = if ctx.dry_run {
            let outcomes: Vec<(usize, u64, Option<String>, Option<String>)> = candidates
                .par_iter()
                .map(|c| {
                    let cname = c.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    match ctx.cleaner.safe_delete_aged_no_git(
                        c,
                        trusted_claude,
                        scratch_age,
                        false,
                    ) {
                        Ok((true, sz, _)) => (1usize, sz, None, None),
                        Ok((false, _, _)) => (0, 0, None, None),
                        Err(e) if e.is_actionable() => (
                            0,
                            0,
                            Some(format!(
                                "Kept build scratch {cname} (incomplete inspection — retained fail-closed)"
                            )),
                            Some(format!("Build scratch {cname}: {}", e.message)),
                        ),
                        Err(e) if e.message.contains("nested .git") => (
                            0,
                            0,
                            Some(format!(
                                "Kept build scratch {cname} (contains nested .git repository)"
                            )),
                            None,
                        ),
                        Err(e)
                            if e.message.to_ascii_lowercase().contains("unreadable")
                                || e.message.contains("safety cap") =>
                        {
                            (
                                0,
                                0,
                                Some(format!(
                                    "Kept build scratch {cname} (incomplete inspection — retained fail-closed)"
                                )),
                                None,
                            )
                        }
                        Err(_) => (0, 0, None, None),
                    }
                })
                .collect();
            let mut cnt = 0usize;
            let mut sz_tot = 0u64;
            for (c_add, s_add, note, issue) in outcomes {
                cnt += c_add;
                sz_tot = sz_tot.saturating_add(s_add);
                if let Some(n) = note {
                    kept_notes.push(n);
                }
                if let Some(m) = issue {
                    scan_issues.push(m);
                }
            }
            (cnt, sz_tot)
        } else {
            let mut cnt = 0usize;
            let mut sz_tot = 0u64;
            for c in candidates {
                if ctx.is_cancelled() {
                    errors.push("clean-deep cancelled".to_string());
                    break;
                }
                let cname = c.file_name().and_then(|n| n.to_str()).unwrap_or("");
                match ctx
                    .cleaner
                    .safe_delete_aged_no_git(&c, trusted_claude, scratch_age, false)
                {
                    Ok((true, sz, _)) => {
                        cnt += 1;
                        sz_tot = sz_tot.saturating_add(sz);
                    }
                    Ok((false, _, _)) => {}
                    Err(e) if e.is_actionable() => {
                        errors.push(e.message);
                    }
                    Err(e) if e.message.contains("nested .git") => {
                        kept_notes.push(format!(
                            "Kept build scratch {cname} (contains nested .git repository)"
                        ));
                    }
                    Err(e)
                        if e.message.to_ascii_lowercase().contains("unreadable")
                            || e.message.contains("safety cap") =>
                    {
                        kept_notes.push(format!(
                            "Kept build scratch {cname} (incomplete inspection — retained fail-closed)"
                        ));
                    }
                    Err(_) => {}
                }
            }
            (cnt, sz_tot)
        };
        notes.extend(kept_notes);
        if rtb_cnt > 0 {
            reclaimed = reclaimed.saturating_add(rtb_sz);
            notes.push(format!(
                "Claude run-tools/build scratch ({rtb_cnt} dirs): {}",
                fmt_bytes(rtb_sz)
            ));
        }
    }

    // 3. Old Antigravity brain/*/scratch Cargo target dirs ONLY (trusted base root = hp.antigravity_brain!)
    let brain_root = &ctx.hp.antigravity_brain;
    let brain_entries = read_dir_paths_strict(brain_root, "antigravity brain", scan_issues);
    if !brain_entries.is_empty() {
        let convs: Vec<PathBuf> = brain_entries
            .into_iter()
            .filter(|p| stat_real_dir_strict(p, "antigravity brain conv", scan_issues))
            .collect();
        let trusted_brain = std::slice::from_ref(brain_root);
        let outcomes: Vec<(usize, u64, usize, Vec<String>)> = convs
            .par_iter()
            .map(|conv_dir| {
                let scratch = conv_dir.join("scratch");
                let mut l_errs = Vec::new();
                let scratch_entries = read_dir_paths_strict(&scratch, "brain scratch", &mut l_errs);
                if scratch_entries.is_empty() {
                    return (0usize, 0u64, 0usize, l_errs);
                }
                let conv_age = match newest_mtime_age_days_strict(conv_dir) {
                    Ok(Some(a)) => a,
                    Ok(None) => return (0usize, 0u64, 0usize, l_errs),
                    Err(e) => {
                        l_errs.push(format!("brain conv {}: {e}", conv_dir.display()));
                        return (0usize, 0u64, 0usize, l_errs);
                    }
                };
                let mut l_cnt = 0usize;
                let mut l_sz = 0u64;
                let mut l_def = 0usize;
                for child in scratch_entries {
                    if ctx.is_cancelled() {
                        l_errs.push("clean-deep cancelled".to_string());
                        break;
                    }
                    let name = child
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !is_brain_scratch_build_name(&name)
                        || !stat_real_dir_strict(&child, "brain scratch target", &mut l_errs)
                    {
                        continue;
                    }
                    let age = match newest_mtime_age_days_strict(&child) {
                        Ok(Some(a)) => a,
                        Ok(None) => continue,
                        Err(e) => {
                            l_errs.push(format!("brain scratch {}: {e}", child.display()));
                            continue;
                        }
                    };
                    if conv_age < scratch_age.min(3.0) || age < scratch_age {
                        l_def += 1;
                        continue;
                    }
                    match ctx.cleaner.safe_delete_aged_no_git(
                        &child,
                        trusted_brain,
                        scratch_age,
                        false,
                    ) {
                        Ok((true, sz, _)) => {
                            l_sz = l_sz.saturating_add(sz);
                            l_cnt += 1;
                        }
                        Ok((false, _, _)) => {}
                        Err(e) if e.is_actionable() => l_errs.push(e.message),
                        Err(_) => {}
                    }
                }
                (l_cnt, l_sz, l_def, l_errs)
            })
            .collect();
        let mut brain_cnt = 0usize;
        let mut brain_sz = 0u64;
        let mut deferred_brain_cnt = 0usize;
        for (c, s, d, errs) in outcomes {
            brain_cnt += c;
            brain_sz = brain_sz.saturating_add(s);
            deferred_brain_cnt += d;
            if ctx.dry_run {
                scan_issues.extend(errs);
            } else {
                errors.extend(errs);
            }
        }
        reclaimed = reclaimed.saturating_add(brain_sz);
        if brain_cnt > 0 {
            notes.push(format!(
                "Antigravity brain/*/scratch Cargo targets ({brain_cnt}): {}",
                fmt_bytes(brain_sz)
            ));
        }
        if deferred_brain_cnt > 0 {
            notes.push(format!(
                "Deferred {deferred_brain_cnt} recent brain/*/scratch Cargo target dir(s) (<{scratch_age:.0}d; override with --scratch-age)"
            ));
        }
    }

    // Guard flags captured once (or injected deterministically in tests)
    let cargo_busy = procs_running[4] || procs_running[5];

    // 4. Workspace Rust target/ dirs & JS/Python caches (trusted base roots = hp.workspace / hp.sigtunnel!)
    // R17-09: Pass EVERY discovered real `target/` dir directly to `safe_delete_aged_no_git` and
    // propagate actionable errors (unreadable subtrees, EACCES, etc.) into `scan_issues` (dry-run)
    // or `errors` (live) — NEVER silently coerce scan failures into `(0, 0)`!
    let min_age = ctx.args.target_age;
    let target_cands: Vec<PathBuf> = if cargo_busy || ctx.is_cancelled() {
        Vec::new()
    } else {
        find_workspace_cargo_tomls(&ctx.hp, 3, scan_issues)
            .into_iter()
            .filter_map(|ct| {
                let parent = ct.parent()?;
                let tdir = parent.join("target");
                stat_real_dir_strict(&tdir, "workspace target", scan_issues).then_some(tdir)
            })
            .collect()
    };
    let trusted_ws = std::slice::from_ref(&ctx.hp.workspace);
    let (tgt_cnt, tgt_sz): (usize, u64) = if ctx.dry_run {
        let outcomes: Vec<(usize, u64, Option<String>)> = target_cands
            .par_iter()
            .map(|tdir| {
                match ctx
                    .cleaner
                    .safe_delete_aged_no_git(tdir, trusted_ws, min_age, false)
                {
                    Ok((true, sz, _)) => (1usize, sz, None),
                    Ok((false, _, _)) => (0, 0, None),
                    Err(e) if e.is_actionable() => (
                        0,
                        0,
                        Some(format!(
                            "Workspace target {}: {}",
                            tdir.display(),
                            e.message
                        )),
                    ),
                    Err(_) => (0, 0, None),
                }
            })
            .collect();
        let mut cnt = 0usize;
        let mut sz_tot = 0u64;
        for (c, s, issue) in outcomes {
            cnt += c;
            sz_tot = sz_tot.saturating_add(s);
            if let Some(m) = issue {
                scan_issues.push(m);
            }
        }
        (cnt, sz_tot)
    } else {
        let mut cnt = 0usize;
        let mut sz_tot = 0u64;
        for tdir in target_cands {
            if ctx.is_cancelled() {
                errors.push("clean-deep cancelled".to_string());
                break;
            }
            match ctx
                .cleaner
                .safe_delete_aged_no_git(&tdir, trusted_ws, min_age, false)
            {
                Ok((true, sz, _)) => {
                    cnt += 1;
                    sz_tot = sz_tot.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => errors.push(e.message),
                Err(_) => {}
            }
        }
        (cnt, sz_tot)
    };
    if tgt_cnt > 0 {
        reclaimed = reclaimed.saturating_add(tgt_sz);
        notes.push(format!(
            "Workspace Rust target/ ({tgt_cnt} dirs, >={min_age:.0}d): {}",
            fmt_bytes(tgt_sz)
        ));
    }

    let mut ws_cache_sz = 0u64;
    let trusted_st = std::slice::from_ref(&ctx.hp.sigtunnel);
    for cpath in [
        ctx.hp.sigtunnel.join(".pytest_cache"),
        ctx.hp.sigtunnel.join(".ruff_cache"),
    ] {
        if ctx.is_cancelled() {
            if !ctx.dry_run {
                errors.push("clean-deep cancelled".to_string());
            }
            break;
        }
        if stat_real_dir_strict(&cpath, "workspace cache", scan_issues) {
            match ctx
                .cleaner
                .safe_delete(&cpath, trusted_st, false, false, false)
            {
                Ok((true, sz, _)) => {
                    ws_cache_sz = ws_cache_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    if ctx.dry_run {
                        scan_issues.push(e.message);
                    } else {
                        errors.push(e.message);
                    }
                }
                Err(_) => {}
            }
        }
    }
    // AC-SEC-1: NEVER pass unverified `node_modules` as allowed_root! Always pass trusted `hp.sigtunnel`!
    for repo_dir in read_dir_paths_strict(&ctx.hp.sigtunnel, "sigtunnel workspace", scan_issues) {
        if ctx.is_cancelled() {
            if !ctx.dry_run {
                errors.push("clean-deep cancelled".to_string());
            }
            break;
        }
        if !stat_real_dir_strict(&repo_dir, "sigtunnel repo", scan_issues) {
            continue;
        }
        let nm = repo_dir.join("node_modules");
        if !stat_real_dir_strict(&nm, "node_modules", scan_issues) {
            continue;
        }
        let nm_cache = nm.join(".cache");
        if stat_real_dir_strict(&nm_cache, "node_modules/.cache", scan_issues) {
            match ctx
                .cleaner
                .safe_delete(&nm_cache, trusted_st, false, false, false)
            {
                Ok((true, sz, _)) => {
                    ws_cache_sz = ws_cache_sz.saturating_add(sz);
                    reclaimed = reclaimed.saturating_add(sz);
                }
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => {
                    if ctx.dry_run {
                        scan_issues.push(e.message);
                    } else {
                        errors.push(e.message);
                    }
                }
                Err(_) => {}
            }
        }
    }
    if ws_cache_sz > 0 {
        notes.push(format!(
            "Workspace .pytest_cache/.ruff_cache/node_modules/.cache: {}",
            fmt_bytes(ws_cache_sz)
        ));
    }

    // 5a. Lossless tool/package caches (paired with trusted base roots)
    let mut deep_cache_dirs: Vec<(PathBuf, PathBuf)> = vec![
        (ctx.hp.cache.join("pre-commit"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("sigtunnel-ci"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("puppeteer"), ctx.hp.cache.clone()),
        (ctx.hp.cache.join("dotslash"), ctx.hp.cache.clone()),
    ];
    if !cargo_busy {
        let cargo_root = ctx.hp.home.join(".cargo");
        deep_cache_dirs.push((
            cargo_root.join("registry").join("cache"),
            cargo_root.clone(),
        ));
        deep_cache_dirs.push((cargo_root.join("registry").join("src"), cargo_root));
    }
    if !procs_running[0] && !procs_running[1] {
        let gradle_root = ctx.hp.home.join(".gradle");
        deep_cache_dirs.push((gradle_root.join("caches"), gradle_root));
    }

    let mut deep_cache_items: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (target, trusted_root) in deep_cache_dirs {
        match fs::symlink_metadata(&target) {
            Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                let msg = format!("cannot stat deep cache {}: {e}", target.display());
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
                continue;
            }
        }
        match fs::read_dir(&target) {
            Ok(rd) => {
                for entry_res in rd {
                    match entry_res {
                        Ok(e) => deep_cache_items.push((e.path(), trusted_root.clone())),
                        Err(e) => {
                            let msg = format!(
                                "cannot read deep cache entry in {}: {e}",
                                target.display()
                            );
                            if ctx.dry_run {
                                scan_issues.push(msg);
                            } else {
                                errors.push(msg);
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let msg = format!("cannot read deep cache {}: {e}", target.display());
                if ctx.dry_run {
                    scan_issues.push(msg);
                } else {
                    errors.push(msg);
                }
            }
        }
    }

    let mut dev_sz: u64 = if ctx.dry_run {
        let outcomes: Vec<(u64, Option<String>)> = deep_cache_items
            .par_iter()
            .map(|(child, trusted_root)| {
                match ctx.cleaner.safe_delete(
                    child,
                    std::slice::from_ref(trusted_root),
                    false,
                    false,
                    false,
                ) {
                    Ok((true, sz, _)) => (sz, None),
                    Ok((false, _, _)) => (0, None),
                    Err(e) if e.is_actionable() => (
                        0,
                        Some(format!("Deep cache {}: {}", child.display(), e.message)),
                    ),
                    Err(_) => (0, None),
                }
            })
            .collect();
        let mut s = 0u64;
        for (sz, issue) in outcomes {
            s = s.saturating_add(sz);
            if let Some(m) = issue {
                scan_issues.push(m);
            }
        }
        s
    } else {
        let mut s = 0u64;
        for (child, trusted_root) in deep_cache_items {
            if ctx.is_cancelled() {
                errors.push("clean-deep cancelled".to_string());
                break;
            }
            match ctx.cleaner.safe_delete(
                &child,
                std::slice::from_ref(&trusted_root),
                false,
                false,
                false,
            ) {
                Ok((true, sz, _)) => s = s.saturating_add(sz),
                Ok((false, _, _)) => {}
                Err(e) if e.is_actionable() => errors.push(e.message),
                Err(_) => {}
            }
        }
        s
    };

    // 5b. Aged home/tmp scratch roots (`.tmp_op`, `.tmp_v2`, `.t-audit` >=3d; Buildah cache >=1d)
    // R11-03 / R12-03 / R13-08 / R17-09: Pin approved container inventory, preflight-verify ALL
    // entries before removing child #1, propagate actionable inspection failures in BOTH dry-run
    // and live mode, and surface partial failures honestly!
    let mut aged_scratch_roots: Vec<(PathBuf, PathBuf, f64)> = vec![
        (ctx.hp.home.join(".tmp_op"), ctx.hp.home.clone(), 3.0),
        (ctx.hp.home.join(".tmp_v2"), ctx.hp.home.clone(), 3.0),
        (ctx.hp.home.join(".t-audit"), ctx.hp.home.clone(), 3.0),
    ];
    let bcache = ctx
        .hp
        .var_tmp
        .join(format!("buildah-cache-{}", current_uid()));
    if !procs_running[2] && !procs_running[3] {
        aged_scratch_roots.push((bcache, ctx.hp.var_tmp.clone(), 1.0));
    }
    for (scratch_root, trusted_base, min_age) in aged_scratch_roots {
        if ctx.is_cancelled() {
            if !ctx.dry_run {
                errors.push("clean-deep cancelled".to_string());
            }
            break;
        }
        if !stat_real_dir_strict(&scratch_root, "aged scratch root", scan_issues) {
            continue;
        }
        let rname = scratch_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("scratch");
        match ctx.cleaner.inspect_aged_no_git_root(
            &scratch_root,
            std::slice::from_ref(&trusted_base),
            min_age,
        ) {
            Ok(Some(approved)) => {
                match ctx
                    .cleaner
                    .empty_approved_scratch_container_with_progress(&approved)
                {
                    ContainerEmptyOutcome::Completed { bytes } => {
                        dev_sz = dev_sz.saturating_add(bytes);
                    }
                    ContainerEmptyOutcome::Retained { reason, kind } => {
                        if kind != CleanerErrorKind::PolicyProtected {
                            if !ctx.dry_run {
                                errors.push(format!("{rname}: {reason}"));
                            } else {
                                scan_issues.push(format!("{rname}: {reason}"));
                                notes.push(format!("Kept {rname} ({reason})"));
                            }
                        } else {
                            notes.push(format!("Kept {rname} ({reason})"));
                        }
                    }
                    ContainerEmptyOutcome::PartialFailure {
                        removed_entries,
                        removed_bytes,
                        reason,
                        kind,
                    } => {
                        dev_sz = dev_sz.saturating_add(removed_bytes);
                        let tag = if kind == CleanerErrorKind::RollbackFailed {
                            " [rollback failed]"
                        } else {
                            ""
                        };
                        errors.push(format!(
                            "Partial cleanup failure{tag} in {rname} (removed {removed_entries} item(s), {} before abort): {reason}",
                            fmt_bytes(removed_bytes)
                        ));
                    }
                }
            }
            Ok(None) => continue,
            Err(e) if e.is_actionable() => {
                if !ctx.dry_run {
                    errors.push(e.message);
                } else {
                    scan_issues.push(format!("{rname}: {}", e.message));
                    notes.push(format!(
                        "Kept {rname} (incomplete inspection — retained fail-closed)"
                    ));
                }
                continue;
            }
            Err(e) if e.message.contains("nested .git") || e.message.contains(".git") => {
                notes.push(format!("Kept {rname} (contains nested .git repository)"));
                continue;
            }
            Err(e)
                if e.message.to_ascii_lowercase().contains("unreadable")
                    || e.message.contains("safety cap") =>
            {
                notes.push(format!(
                    "Kept {rname} (incomplete inspection — retained fail-closed)"
                ));
                continue;
            }
            Err(_) => continue,
        }
    }
    if dev_sz > 0 {
        reclaimed = reclaimed.saturating_add(dev_sz);
        notes.push(format!(
            "Deep dev caches & ~/.tmp_* dirs: {}",
            fmt_bytes(dev_sz)
        ));
    }

    let npm_bin = ctx.hp.local_bin.join("npm");
    if npm_bin.exists() && !ctx.dry_run && !ctx.is_cancelled() {
        let npm_s = npm_bin.to_string_lossy().to_string();
        let r_npm = ctx.run(&[&npm_s, "cache", "clean", "--force"], 120.0);
        if r_npm.code == 0 {
            notes.push("npm cache clean --force".to_string());
        } else {
            errors.push(format!(
                "npm cache clean --force failed (rc={}): {}",
                r_npm.code,
                snip(&r_npm.stderr, 120)
            ));
        }
    }

    reclaimed
}
