use crate::cleaner::{CleanerErrorKind, newest_mtime_age_days, newest_mtime_age_days_with_limits};
use crate::model::{CleanupTier, DiskSnapshot, Status};
use crate::paths::HostPaths;
use crate::tasks::cleanup::aggressive::{
    select_prunable_kernels, task_cleanup_aggressive_with_rpm,
};
use crate::tasks::cleanup::deep::{
    BtrfsBalanceOutcome, finalize_deep_result, run_btrfs_balance_step,
};
use crate::tasks::cleanup::{
    build_cleanup_tier_plan, task_cleanup_aggressive, task_cleanup_deep_builds_and_worktrees,
    task_cleanup_safe_caches_and_tmp, task_cleanup_versioned_tools,
};
use crate::tests::{backdate_2020, make_test_ctx, run_git, tree_snapshot};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::Ordering;
use tempfile::TempDir;

#[test]
fn test_dry_run_zero_mutation_and_live_idempotency() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(hp.cache.join("pip")).unwrap();
    fs::write(hp.cache.join("pip").join("pkg.whl"), b"whl".repeat(100)).unwrap();
    fs::create_dir_all(hp.trash.join("files")).unwrap();
    fs::write(hp.trash.join("files").join("old.txt"), b"trash").unwrap();
    fs::create_dir_all(&hp.claude_versions).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();
    for v in ["2.1.332", "2.1.336", "2.1.341"] {
        fs::write(hp.claude_versions.join(v), b"c".repeat(200)).unwrap();
    }
    symlink(
        hp.claude_versions.join("2.1.341"),
        hp.local_bin.join("claude"),
    )
    .unwrap();
    let vm = hp.local_share.join("mytakes-macos");
    fs::create_dir_all(&vm).unwrap();
    fs::write(vm.join("macos.qcow2"), b"QCOW2").unwrap();

    let before = tree_snapshot(&home);
    for tier in [
        CleanupTier::Safe,
        CleanupTier::Deep,
        CleanupTier::Aggressive,
    ] {
        let ctx = make_test_ctx(&home, tier, true);
        let _ = task_cleanup_versioned_tools(&ctx);
        let _ = task_cleanup_safe_caches_and_tmp(&ctx);
        let _ = task_cleanup_deep_builds_and_worktrees(&ctx);
        let _ = task_cleanup_aggressive(&ctx);
        assert_eq!(
            tree_snapshot(&home),
            before,
            "Dry-run mutated tree in tier {tier:?}"
        );
    }

    // Live run 1 cleans; run 2 is idempotent with 0 bytes reclaimed
    let ctx1 = make_test_ctx(&home, CleanupTier::Deep, false);
    let r1_v = task_cleanup_versioned_tools(&ctx1);
    let r1_s = task_cleanup_safe_caches_and_tmp(&ctx1);
    let r1_d = task_cleanup_deep_builds_and_worktrees(&ctx1);
    assert!(r1_v.reclaimed_bytes + r1_s.reclaimed_bytes + r1_d.reclaimed_bytes > 0);
    assert!(
        vm.join("macos.qcow2").is_file(),
        "Protected VM was deleted!"
    );
    assert!(!hp.claude_versions.join("2.1.332").exists());
    assert!(hp.claude_versions.join("2.1.336").exists());
    assert!(hp.claude_versions.join("2.1.341").exists());

    let after_run1 = tree_snapshot(&home);
    let ctx2 = make_test_ctx(&home, CleanupTier::Deep, false);
    let r2_v = task_cleanup_versioned_tools(&ctx2);
    let r2_s = task_cleanup_safe_caches_and_tmp(&ctx2);
    let r2_d = task_cleanup_deep_builds_and_worktrees(&ctx2);
    assert_eq!(
        r2_v.reclaimed_bytes + r2_s.reclaimed_bytes + r2_d.reclaimed_bytes,
        0
    );
    assert_eq!(tree_snapshot(&home), after_run1);
}

#[test]
fn test_secret_guards_detached_worktree_protected_across_all_tiers() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let guards = hp.local_share.join("sigtunnel-secret-guards");
    fs::create_dir_all(&guards).unwrap();
    let hook = guards.join("pre-commit-guard.py");
    fs::write(&hook, b"# protected guard").unwrap();
    backdate_2020(&[&hook, &guards]);

    for tier in [
        CleanupTier::Safe,
        CleanupTier::Deep,
        CleanupTier::Aggressive,
    ] {
        let ctx = make_test_ctx(&home, tier, false);
        let _ = task_cleanup_safe_caches_and_tmp(&ctx);
        let _ = task_cleanup_deep_builds_and_worktrees(&ctx);
        let _ = task_cleanup_aggressive(&ctx);
        assert!(
            hook.is_file(),
            "sigtunnel-secret-guards deleted in tier {tier:?}!"
        );
    }
}

#[test]
fn test_five_gate_git_worktree_matrix_real_git_including_relative_gitdir() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let bare = home.join(".bare").join("lab-setup.git");
    let repo = home
        .join("Desktop")
        .join("Workspace")
        .join("sigtunnel")
        .join("lab-setup");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo).unwrap();

    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    run_git(&repo, &["init", "-b", "dev"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-u", "origin", "dev"]);

    let mut ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx.enable_test_local_git_remotes();
    let rtb = ctx.hp.claude_run_tools_build.clone();
    fs::create_dir_all(&rtb).unwrap();

    let wt_clean = rtb.join("wt-clean");
    let wt_dirty_untracked = rtb.join("wt-dirty-untracked");
    let wt_dirty_modified = rtb.join("wt-dirty-modified");
    let wt_unmerged = rtb.join("wt-unmerged");
    let wt_locked = rtb.join("wt-locked");
    let wt_rel_dirty = ctx.hp.workspace.join("sigtunnel-rel-dirty");
    for wt in [
        &wt_clean,
        &wt_dirty_untracked,
        &wt_dirty_modified,
        &wt_unmerged,
        &wt_locked,
        &wt_rel_dirty,
    ] {
        run_git(
            &repo,
            &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"],
        );
    }
    fs::write(wt_dirty_untracked.join("wip.txt"), "dirty\n").unwrap();
    fs::write(wt_dirty_modified.join("README.md"), "modified!\n").unwrap();
    run_git(&wt_unmerged, &["checkout", "-b", "unmerged-feat"]);
    fs::write(wt_unmerged.join("feat.txt"), "important\n").unwrap();
    run_git(&wt_unmerged, &["add", "feat.txt"]);
    run_git(&wt_unmerged, &["commit", "-m", "unmerged"]);
    run_git(&repo, &["worktree", "lock", &wt_locked.to_string_lossy()]);

    // Rewrite sibling worktree `.git` to a relative `gitdir:` path and leave dirty file
    fs::write(
        wt_rel_dirty.join(".git"),
        "gitdir: ../sigtunnel/lab-setup/.git/worktrees/sigtunnel-rel-dirty\n",
    )
    .unwrap();
    fs::write(wt_rel_dirty.join("rel-wip.txt"), "keep\n").unwrap();
    // R12-05: Deep worktrees enforce mandatory recursive 7-day minimum age; backdate `wt_clean`
    // so the clean+merged worktree passes the age gate while dirty/unmerged/locked fail their gates.
    backdate_2020(&[
        &wt_clean.join(".git"),
        &wt_clean.join("README.md"),
        &wt_clean,
    ]);

    let res = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert_eq!(res.status, Status::Cleaned);
    assert!(!wt_clean.exists(), "Clean+merged worktree was not removed!");
    assert!(
        wt_dirty_untracked.exists(),
        "Dirty untracked worktree was deleted!"
    );
    assert!(
        wt_dirty_modified.exists(),
        "Dirty modified worktree was deleted!"
    );
    assert!(wt_unmerged.exists(), "Unmerged worktree was deleted!");
    assert!(wt_locked.exists(), "Locked worktree was deleted!");
    assert!(
        wt_rel_dirty.exists(),
        "Relative-gitdir dirty sibling worktree was deleted!"
    );
}

#[test]
fn test_claude_aws_and_uv_python_versioned_pruning() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // AWS CLI v2: 3 versions, current -> 2.15.0; keep active + previous, prune oldest
    let aws_v2 = hp.local_share.join("aws-cli").join("v2");
    fs::create_dir_all(&aws_v2).unwrap();
    for v in ["2.13.0", "2.14.0", "2.15.0"] {
        let d = aws_v2.join(v).join("bin");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("aws"), b"aws-bin").unwrap();
    }
    symlink(aws_v2.join("2.15.0"), aws_v2.join("current")).unwrap();

    // UV Python (R12-06):
    // - `3.11.0` referenced by pyvenv.cfg -> survives
    // - `3.12.0` sole installation in 3.12 family -> survives (never deletes sole minor series!)
    // - `3.13.0`, `3.13.1`, `3.13.2` in same 3.13 family -> `3.13.2` active + `3.13.1` rollback
    //   survive, while oldest unreferenced `3.13.0` is superseded and pruned!
    fs::create_dir_all(&hp.uv_python).unwrap();
    let py_ref = hp.uv_python.join("cpython-3.11.0-linux-x86_64-gnu");
    let py_sole_minor = hp.uv_python.join("cpython-3.12.0-linux-x86_64-gnu");
    let py_old_313 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_rb_313 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_new_313 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [
        &py_ref,
        &py_sole_minor,
        &py_old_313,
        &py_rb_313,
        &py_new_313,
    ] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    symlink(
        &py_new_313,
        hp.uv_python.join("cpython-3.13-linux-x86_64-gnu"),
    )
    .unwrap();
    let venv_dir = hp.workspace.join("my-app").join(".venv");
    fs::create_dir_all(&venv_dir).unwrap();
    fs::write(
        venv_dir.join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_ref.display()),
    )
    .unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let res = task_cleanup_versioned_tools(&ctx);
    assert_eq!(res.status, Status::Cleaned);
    assert!(
        !aws_v2.join("2.13.0").exists(),
        "Oldest AWS CLI should be pruned"
    );
    assert!(
        aws_v2.join("2.14.0").exists(),
        "Previous AWS CLI should be kept"
    );
    assert!(
        aws_v2.join("2.15.0").exists(),
        "Active AWS CLI should be kept"
    );
    assert!(
        py_ref.exists(),
        "pyvenv.cfg-referenced UV Python MUST survive!"
    );
    assert!(
        py_sole_minor.exists(),
        "Sole UV Python installation in 3.12 minor family MUST survive!"
    );
    assert!(
        !py_old_313.exists(),
        "3rd oldest unreferenced patch in 3.13 family should be pruned"
    );
    assert!(
        py_rb_313.exists(),
        "Rollback patch (3.13.1) in 3.13 family MUST survive!"
    );
    assert!(
        py_new_313.exists(),
        "Active newest patch (3.13.2) in 3.13 family MUST survive!"
    );
}

#[test]
fn test_downloads_pdf_jpeg_protected_vs_old_installers_tier3() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.downloads).unwrap();

    let pdf = hp.downloads.join("tax.pdf");
    let jpg = hp.downloads.join("photo.jpeg");
    let zip = hp.downloads.join("archive.zip");
    let fresh_rpm = hp.downloads.join("fresh.rpm");
    let old_rpm = hp.downloads.join("old-installer.rpm");
    let old_iso = hp.downloads.join("fedora-old.iso");
    for f in [&pdf, &jpg, &zip, &fresh_rpm, &old_rpm, &old_iso] {
        fs::write(f, b"bytes-12345").unwrap();
    }
    backdate_2020(&[&pdf, &jpg, &zip, &old_rpm, &old_iso]);

    // Tier 2 (Deep) MUST leave Downloads completely untouched
    let ctx_deep = make_test_ctx(&home, CleanupTier::Deep, false);
    let _ = task_cleanup_deep_builds_and_worktrees(&ctx_deep);
    assert!(old_rpm.is_file() && old_iso.is_file());

    // Tier 3 (Aggressive) prunes ONLY >30d installers; keeps .pdf/.jpeg/.zip and fresh .rpm
    let ctx_aggr = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let res = task_cleanup_aggressive(&ctx_aggr);
    assert_eq!(res.status, Status::Cleaned);
    assert!(!old_rpm.exists() && !old_iso.exists());
    assert!(pdf.is_file() && jpg.is_file() && zip.is_file() && fresh_rpm.is_file());
}

#[test]
fn test_kernel_pruning_protects_running_and_keeps_at_least_two() {
    let k3 = vec![
        "6.18.1-200.fc45.x86_64".to_string(),
        "6.18.2-200.fc45.x86_64".to_string(),
        "6.18.3-200.fc45.x86_64".to_string(),
    ];
    // Running newest -> prune oldest (keep 2)
    assert_eq!(
        select_prunable_kernels(&k3, "6.18.3-200.fc45.x86_64"),
        vec!["6.18.1-200.fc45.x86_64".to_string()]
    );
    // Only 2 kernels -> prune 0
    assert!(select_prunable_kernels(&k3[1..], "6.18.3-200.fc45.x86_64").is_empty());
    // Running oldest -> oldest is protected AND 2 newest kept -> prune 0
    assert!(select_prunable_kernels(&k3, "6.18.1-200.fc45.x86_64").is_empty());
}

#[test]
fn test_lab_rust_migration_preserves_evidence_cleans_hidden_scratch() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let lab = hp.lab_rust_migration.clone();
    let att = lab.join("attestations");
    let prod = lab.join("prod-release");
    let tmp_s = lab.join(".tmp");
    let preflight = lab.join(".preflight");
    let snaps = lab.join(".review_snaps");
    for d in [&att, &prod, &tmp_s, &preflight, &snaps] {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("data.json"), b"content").unwrap();
    }
    backdate_2020(&[
        &att.join("data.json"),
        &att,
        &prod.join("data.json"),
        &prod,
        &tmp_s.join("data.json"),
        &tmp_s,
        &preflight.join("data.json"),
        &preflight,
        &snaps.join("data.json"),
        &snaps,
    ]);

    let ctx = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let res = task_cleanup_aggressive(&ctx);
    assert_eq!(res.status, Status::Cleaned);
    assert!(
        att.join("data.json").is_file(),
        "attestations evidence MUST survive!"
    );
    assert!(
        prod.join("data.json").is_file(),
        "prod-release evidence MUST survive!"
    );
    assert!(!tmp_s.exists() && !preflight.exists() && !snaps.exists());
}

#[test]
fn test_unresolved_var_tmp_git_worktree_kept_never_deleted() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let wt = ctx.hp.var_tmp.join("claude-orphan-wt");
    fs::create_dir_all(&wt).unwrap();
    fs::write(
        wt.join(".git"),
        "gitdir: /nonexistent/repo/.git/worktrees/orphan\n",
    )
    .unwrap();
    fs::write(wt.join("uncommitted.rs"), "fn important() {}\n").unwrap();
    backdate_2020(&[&wt.join(".git"), &wt.join("uncommitted.rs"), &wt]);

    let res = task_cleanup_safe_caches_and_tmp(&ctx);
    assert!(
        wt.join("uncommitted.rs").is_file(),
        "Unresolved /var/tmp worktree was deleted instead of kept!"
    );
    assert!(
        res.notes
            .iter()
            .any(|n| n.contains("Kept") && n.contains("claude-orphan-wt")),
        "Expected keep-and-report note, got: {:?}",
        res.notes
    );
}

#[test]
fn test_newest_mtime_detects_deep_cargo_deps() {
    let td = TempDir::new().unwrap();
    let target = td.path().join("target");
    let deps = target.join("debug").join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(deps.join("libfoo.rlib"), b"fresh").unwrap();
    backdate_2020(&[&target, &target.join("debug"), &deps]);
    assert!(
        newest_mtime_age_days(&target) < 0.1,
        "Expected deep deps/ mtime to mark target/ fresh, got {} days",
        newest_mtime_age_days(&target)
    );
}

#[test]
fn test_clean_deep_zero_bytes_deferred_is_up_to_date() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, true);
    let recent_target = ctx
        .hp
        .antigravity_brain
        .join("conv-123")
        .join("scratch")
        .join("target");
    fs::create_dir_all(&recent_target).unwrap();
    fs::write(recent_target.join("a.bin"), b"1234").unwrap();

    let res = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert_eq!(
        res.status,
        Status::UpToDate,
        "Deferred recent scratch with 0 reclaimable bytes must not report Available: {res:?}"
    );
}

#[test]
fn test_r9_04_safe_clean_recursive_age_nested_git_and_fail_closed_limits() {
    // R9-04: Safe Clean `/var/tmp` MUST recursively inspect ALL descendants via FD-relative
    // `openat2(BENEATH|NO_SYMLINKS|NO_XDEV)` for BOTH newest mtime AND nested `.git` at ANY depth,
    // failing CLOSED (retaining candidate) on unreadable descendants or entry/depth safety-cap overflow,
    // using the exact same predicate in both dry-run and live mode!
    use std::os::unix::fs::PermissionsExt;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.var_tmp).unwrap();

    // 1. Nested freshly edited file inside 10+ day old parent dirs -> MUST be retained!
    let site_preview = hp.var_tmp.join("site-preview");
    let preview_src = site_preview.join("src");
    fs::create_dir_all(&preview_src).unwrap();
    let draft = preview_src.join("draft.txt");
    fs::write(&draft, b"active user draft edited today").unwrap();
    // Backdate BOTH outer and inner directories to 2020 while leaving `draft.txt` modified NOW
    backdate_2020(&[&preview_src, &site_preview]);
    assert!(
        newest_mtime_age_days(&site_preview) < 0.1,
        "Recursive newest_mtime_age_days MUST detect freshly edited src/draft.txt!"
    );

    // 2. Nested `.git` repository (both `.git` dir AND `.git` file) inside old dirs -> MUST be retained!
    let site_nested_git = hp.var_tmp.join("site-nested-git");
    let nested_repo_git = site_nested_git
        .join("deep")
        .join("sub")
        .join("repo")
        .join(".git");
    fs::create_dir_all(&nested_repo_git).unwrap();
    let git_head = nested_repo_git.join("HEAD");
    fs::write(&git_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[
        &git_head,
        &nested_repo_git,
        &site_nested_git.join("deep").join("sub").join("repo"),
        &site_nested_git.join("deep").join("sub"),
        &site_nested_git.join("deep"),
        &site_nested_git,
    ]);

    let site_nested_wt = hp.var_tmp.join("site-nested-wt");
    let nested_wt_dir = site_nested_wt.join("a").join("b").join("wt");
    fs::create_dir_all(&nested_wt_dir).unwrap();
    let nested_wt_git = nested_wt_dir.join(".git");
    fs::write(&nested_wt_git, b"gitdir: /some/repo/.git/worktrees/wt\n").unwrap();
    backdate_2020(&[
        &nested_wt_git,
        &nested_wt_dir,
        &site_nested_wt.join("a").join("b"),
        &site_nested_wt.join("a"),
        &site_nested_wt,
    ]);

    // 3. Unreadable nested subdirectory inside old tree -> MUST fail closed and retain!
    let site_unreadable = hp.var_tmp.join("site-unreadable");
    let locked_dir = site_unreadable.join("a").join("b").join("locked");
    fs::create_dir_all(&locked_dir).unwrap();
    let hidden_file = locked_dir.join("secret.txt");
    fs::write(&hidden_file, b"cannot inspect me").unwrap();
    backdate_2020(&[
        &hidden_file,
        &locked_dir,
        &site_unreadable.join("a").join("b"),
        &site_unreadable.join("a"),
        &site_unreadable,
    ]);
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();

    // Ensure fail-closed age returns 0.0 on unreadable nested dir
    assert_eq!(
        newest_mtime_age_days(&site_unreadable),
        0.0,
        "Unreadable nested dir MUST fail closed to 0.0 days!"
    );

    // Dry-run & live run MUST NOT estimate or delete ANY of cases 1, 2, 3!
    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let dry_res = task_cleanup_safe_caches_and_tmp(&dry_ctx);
    assert_eq!(
        dry_res.estimated_reclaim_bytes, 0,
        "Dry-run MUST NOT estimate protected/recent/nested-git/unreadable /var/tmp trees: {dry_res:?}"
    );
    assert_eq!(dry_res.reclaimed_bytes, 0);

    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let live_res = task_cleanup_safe_caches_and_tmp(&live_ctx);
    assert_eq!(
        live_res.reclaimed_bytes, 0,
        "Live run MUST NOT reclaim protected/recent/nested-git/unreadable /var/tmp trees: {live_res:?}"
    );
    assert!(
        draft.is_file(),
        "R9-04: Nested freshly edited src/draft.txt MUST survive!"
    );
    assert!(
        git_head.is_file(),
        "R9-04: Nested .git directory repo MUST survive!"
    );
    assert!(
        nested_wt_git.is_file(),
        "R9-04: Nested .git worktree file MUST survive!"
    );
    assert!(
        site_unreadable.exists(),
        "R9-04: Tree with unreadable nested subdir MUST fail closed and survive!"
    );
    assert!(
        live_res
            .notes
            .iter()
            .any(|n| n.contains("site-nested-git") && n.contains("nested .git")),
        "Expected nested .git keep note, got: {:?}",
        live_res.notes
    );
    assert!(
        live_res
            .notes
            .iter()
            .any(|n| n.contains("site-unreadable") && n.contains("retained fail-closed")),
        "Expected fail-closed unreadable keep note, got: {:?}",
        live_res.notes
    );

    // Restore permissions on `locked_dir` before testing caps & TempDir teardown
    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();

    // 4. Traversal entry-cap AND depth-cap overflow -> MUST fail closed and retain!
    let site_capped = hp.var_tmp.join("site-capped");
    let cap_sub = site_capped.join("sub");
    fs::create_dir_all(&cap_sub).unwrap();
    let mut cap_paths = vec![cap_sub.clone(), site_capped.clone()];
    for i in 0..5 {
        let f = cap_sub.join(format!("f{i}.txt"));
        fs::write(&f, b"old-bytes").unwrap();
        cap_paths.insert(0, f);
    }
    let cap_refs: Vec<&std::path::Path> =
        cap_paths.iter().map(std::path::PathBuf::as_path).collect();
    backdate_2020(&cap_refs);

    assert_eq!(
        newest_mtime_age_days_with_limits(&site_capped, 3, 64),
        0.0,
        "Entry cap overflow MUST fail closed to 0.0 days!"
    );
    let entry_cap_err = live_ctx
        .cleaner
        .safe_delete_aged_no_git_with_limits(
            &site_capped,
            std::slice::from_ref(&hp.var_tmp),
            7.0,
            true,
            3,
            64,
        )
        .unwrap_err();
    assert!(
        entry_cap_err.message.contains("safety cap"),
        "Expected entry safety cap error, got: {entry_cap_err}"
    );
    assert!(
        site_capped.exists(),
        "Entry safety cap overflow MUST retain directory untouched!"
    );

    let depth_cap_err = live_ctx
        .cleaner
        .safe_delete_aged_no_git_with_limits(
            &site_capped,
            std::slice::from_ref(&hp.var_tmp),
            7.0,
            true,
            100,
            0,
        )
        .unwrap_err();
    assert!(
        depth_cap_err.message.contains("depth exceeds safety cap"),
        "Expected depth safety cap error, got: {depth_cap_err}"
    );
    assert!(
        site_capped.exists(),
        "Depth safety cap overflow MUST retain directory untouched!"
    );

    // 5. Positive control: genuinely old (>7d) clean scratch with NO `.git` IS estimated & cleaned,
    //    while `site-preview`, `site-nested-git`, and `site-nested-wt` remain untouched!
    let site_old = hp.var_tmp.join("site-old-scratch");
    let old_sub = site_old.join("sub");
    fs::create_dir_all(&old_sub).unwrap();
    let old_file = old_sub.join("stale.txt");
    fs::write(&old_file, b"stale scratch bytes").unwrap();
    backdate_2020(&[&old_file, &old_sub, &site_old]);

    // Remove site_capped and site_unreadable from this positive-control pass (site_unreadable is now readable/old)
    fs::remove_dir_all(&site_capped).unwrap();
    fs::remove_dir_all(&site_unreadable).unwrap();

    let dry_res2 = task_cleanup_safe_caches_and_tmp(&dry_ctx);
    assert_eq!(dry_res2.status, Status::Available);
    assert_eq!(
        dry_res2.estimated_reclaim_bytes,
        b"stale scratch bytes".len() as u64
    );

    let live_res2 = task_cleanup_safe_caches_and_tmp(&live_ctx);
    assert_eq!(live_res2.status, Status::Cleaned);
    assert_eq!(
        live_res2.reclaimed_bytes,
        b"stale scratch bytes".len() as u64
    );
    assert!(
        !site_old.exists(),
        "Old clean scratch dir should be deleted"
    );
    assert!(draft.is_file(), "site-preview must still survive");
    assert!(git_head.is_file(), "site-nested-git must still survive");
    assert!(nested_wt_git.is_file(), "site-nested-wt must still survive");
}

#[test]
fn test_r10_04_nested_git_protected_in_linked_worktrees_and_deep_build_scratch() {
    // R10-04: Ignored nested `.git` repositories MUST be protected in BOTH:
    //   1. Linked Git worktree cleanup (`worktrees.rs` + `caches.rs` + `deep.rs`), where `git status`
    //      omits `.gitignore`'d nested repos like `build/sub-repo/.git` or `vendor/dep/.git`!
    //   2. Deep Clean ordinary build scratch (`builds.rs`), where `scratch-example/src/.git` or a
    //      recently edited nested file sits below top level!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let bare = home.join(".bare").join("app.git");
    let repo = home
        .join("Desktop")
        .join("Workspace")
        .join("sigtunnel")
        .join("app");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo).unwrap();

    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    run_git(&repo, &["init", "-b", "dev"]);
    fs::write(repo.join(".gitignore"), "build/\nvendor/\n").unwrap();
    fs::write(repo.join("README.md"), "app\n").unwrap();
    run_git(&repo, &["add", ".gitignore", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-u", "origin", "dev"]);

    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.claude_run_tools_build).unwrap();
    fs::create_dir_all(&hp.var_tmp).unwrap();

    // 1a. Deep-clean linked worktree with IGNORED nested repo `build/sub-repo/.git`
    let wt_nested_deep = hp.claude_run_tools_build.join("wt-ignored-nested-git");
    let wt_truly_clean = hp.claude_run_tools_build.join("wt-truly-clean");
    // 1b. Safe-clean `/var/tmp` linked worktree (>7d) with IGNORED nested repo `vendor/dep/.git`
    let wt_nested_tmp = hp.var_tmp.join("claude-wt-ignored-nested-git");
    for wt in [&wt_nested_deep, &wt_truly_clean, &wt_nested_tmp] {
        run_git(
            &repo,
            &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"],
        );
    }

    let deep_nested_git = wt_nested_deep.join("build").join("sub-repo").join(".git");
    fs::create_dir_all(&deep_nested_git).unwrap();
    let deep_nested_head = deep_nested_git.join("HEAD");
    fs::write(&deep_nested_head, b"ref: refs/heads/main\n").unwrap();
    // Backdate BOTH deep worktrees to 2020 so `wt_nested_deep` is rejected specifically for nested
    // `.git` and `wt_truly_clean` passes the mandatory 7-day worktree age gate (R12-05).
    backdate_2020(&[
        &deep_nested_head,
        &deep_nested_git,
        &wt_nested_deep.join("build").join("sub-repo"),
        &wt_nested_deep.join("build"),
        &wt_nested_deep.join(".git"),
        &wt_nested_deep.join(".gitignore"),
        &wt_nested_deep.join("README.md"),
        &wt_nested_deep,
        &wt_truly_clean.join(".git"),
        &wt_truly_clean.join(".gitignore"),
        &wt_truly_clean.join("README.md"),
        &wt_truly_clean,
    ]);

    let tmp_nested_git = wt_nested_tmp.join("vendor").join("dep").join(".git");
    fs::create_dir_all(&tmp_nested_git).unwrap();
    let tmp_nested_head = tmp_nested_git.join("HEAD");
    fs::write(&tmp_nested_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[
        &tmp_nested_head,
        &tmp_nested_git,
        &wt_nested_tmp.join("vendor").join("dep"),
        &wt_nested_tmp.join("vendor"),
        &wt_nested_tmp.join(".git"),
        &wt_nested_tmp.join(".gitignore"),
        &wt_nested_tmp.join("README.md"),
        &wt_nested_tmp,
    ]);

    // 2. Deep Clean ordinary build scratch inside `~/.claude/run-tools/build/`
    let scratch_nested_git = hp.claude_run_tools_build.join("scratch-nested-git");
    let sng_git = scratch_nested_git.join("src").join(".git");
    fs::create_dir_all(&sng_git).unwrap();
    let sng_head = sng_git.join("HEAD");
    fs::write(&sng_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[
        &sng_head,
        &sng_git,
        &scratch_nested_git.join("src"),
        &scratch_nested_git,
    ]);

    let scratch_recent = hp.claude_run_tools_build.join("scratch-recent-nested");
    let sr_deep = scratch_recent.join("deep");
    fs::create_dir_all(&sr_deep).unwrap();
    let sr_draft = sr_deep.join("draft.txt");
    fs::write(&sr_draft, b"fresh draft").unwrap();
    backdate_2020(&[&sr_deep, &scratch_recent]);

    let scratch_old_clean = hp.claude_run_tools_build.join("scratch-old-clean");
    let soc_out = scratch_old_clean.join("out");
    fs::create_dir_all(&soc_out).unwrap();
    let soc_obj = soc_out.join("a.o");
    fs::write(&soc_obj, b"stale object").unwrap();
    backdate_2020(&[&soc_obj, &soc_out, &scratch_old_clean]);

    // Dry-run Safe + Deep: nested-git trees MUST NOT be estimated or touched!
    let mut dry_ctx = make_test_ctx(&home, CleanupTier::Deep, true);
    dry_ctx.enable_test_local_git_remotes();
    let safe_dry = task_cleanup_safe_caches_and_tmp(&dry_ctx);
    assert_eq!(
        safe_dry.estimated_reclaim_bytes, 0,
        "Safe dry-run MUST NOT estimate /var/tmp worktree containing ignored nested .git: {safe_dry:?}"
    );
    let deep_dry = task_cleanup_deep_builds_and_worktrees(&dry_ctx);
    assert!(
        deep_dry
            .notes
            .iter()
            .any(|n| n.contains("scratch-nested-git") && n.contains("nested .git")),
        "Deep dry-run must report kept build scratch with nested .git: {:?}",
        deep_dry.notes
    );

    // Live Safe + Deep: nested-git linked worktrees + nested-git/recent build scratch MUST SURVIVE,
    // while clean control worktree & old clean build scratch ARE removed!
    let mut live_ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    live_ctx.enable_test_local_git_remotes();
    let safe_live = task_cleanup_safe_caches_and_tmp(&live_ctx);
    let deep_live = task_cleanup_deep_builds_and_worktrees(&live_ctx);

    assert!(
        tmp_nested_head.is_file(),
        "R10-04: /var/tmp linked worktree with ignored vendor/dep/.git MUST survive!"
    );
    assert!(
        safe_live
            .notes
            .iter()
            .any(|n| n.contains("claude-wt-ignored-nested-git") && n.contains("nested .git")),
        "Expected keep note for /var/tmp worktree nested .git, got: {:?}",
        safe_live.notes
    );
    assert!(
        deep_nested_head.is_file(),
        "R10-04: Deep-clean linked worktree with ignored build/sub-repo/.git MUST survive!"
    );
    assert!(
        !wt_truly_clean.exists(),
        "Truly clean merged linked worktree without nested .git should still be removed!"
    );
    assert!(
        sng_head.is_file(),
        "R10-04: Deep-clean build scratch with nested src/.git MUST survive!"
    );
    assert!(
        sr_draft.is_file(),
        "R10-04: Deep-clean build scratch with freshly edited deep/draft.txt MUST survive!"
    );
    assert!(
        !scratch_old_clean.exists(),
        "Old clean build scratch without nested .git should still be removed: {deep_live:?}"
    );
}

#[test]
fn test_r11_03_deep_and_aggressive_scratch_enforce_aged_no_git_inventory_policy() {
    // R11-03: `.t-audit`, `.tmp_op`, `.tmp_v2`, Buildah cache (`builds.rs`), AND Aggressive
    // `lab-rust-migration` hidden scratch (`aggressive.rs`) MUST ALL enforce bounded aged/no-Git
    // inventory-verified deletion — retaining nested `.git` repos AND fresh nested descendants!
    use crate::sys::current_uid;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.var_tmp).unwrap();

    // 1. `~/.t-audit/project/.git/HEAD` (all backdated to 2020) -> MUST be retained!
    let t_audit = hp.home.join(".t-audit");
    let t_audit_git = t_audit.join("project").join(".git");
    fs::create_dir_all(&t_audit_git).unwrap();
    let t_audit_head = t_audit_git.join("HEAD");
    fs::write(&t_audit_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[
        &t_audit_head,
        &t_audit_git,
        &t_audit.join("project"),
        &t_audit,
    ]);

    // 2. `~/.tmp_op/sub/fresh.txt` (parent backdated to 2020, `fresh.txt` modified NOW) -> MUST be retained!
    let tmp_op = hp.home.join(".tmp_op");
    let tmp_op_sub = tmp_op.join("sub");
    fs::create_dir_all(&tmp_op_sub).unwrap();
    let tmp_op_fresh = tmp_op_sub.join("fresh.txt");
    fs::write(&tmp_op_fresh, b"recent tmp_op file").unwrap();
    backdate_2020(&[&tmp_op_sub, &tmp_op]);

    // 3. `~/.tmp_v2/clean-old/artifact.bin` (all backdated to 2020, NO `.git`) -> child cleaned, container kept!
    let tmp_v2 = hp.home.join(".tmp_v2");
    let tmp_v2_old = tmp_v2.join("clean-old");
    fs::create_dir_all(&tmp_v2_old).unwrap();
    let tmp_v2_file = tmp_v2_old.join("artifact.bin");
    fs::write(&tmp_v2_file, b"old-tmp-v2").unwrap();
    backdate_2020(&[&tmp_v2_file, &tmp_v2_old, &tmp_v2]);

    // 4. `/var/tmp/buildah-cache-<uid>/layer/.git/HEAD` (all backdated to 2020) -> MUST be retained!
    let bcache = hp.var_tmp.join(format!("buildah-cache-{}", current_uid()));
    let bcache_git = bcache.join("layer").join(".git");
    fs::create_dir_all(&bcache_git).unwrap();
    let bcache_head = bcache_git.join("HEAD");
    fs::write(&bcache_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[&bcache_head, &bcache_git, &bcache.join("layer"), &bcache]);

    // 5. Aggressive `lab-rust-migration`: `.tmp` with nested `.git`, `.preflight` with fresh nested
    //    file, AND `.review_snaps` genuinely old & clean -> first 2 retained, 3rd cleaned!
    let lrm = &hp.lab_rust_migration;
    let lrm_tmp = lrm.join(".tmp");
    let lrm_tmp_git = lrm_tmp.join("repo").join(".git");
    fs::create_dir_all(&lrm_tmp_git).unwrap();
    let lrm_tmp_head = lrm_tmp_git.join("HEAD");
    fs::write(&lrm_tmp_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[&lrm_tmp_head, &lrm_tmp_git, &lrm_tmp.join("repo"), &lrm_tmp]);

    let lrm_pre = lrm.join(".preflight");
    let lrm_pre_sub = lrm_pre.join("sub");
    fs::create_dir_all(&lrm_pre_sub).unwrap();
    let lrm_pre_fresh = lrm_pre_sub.join("fresh.txt");
    fs::write(&lrm_pre_fresh, b"recent preflight output").unwrap();
    backdate_2020(&[&lrm_pre_sub, &lrm_pre]);

    let lrm_snaps = lrm.join(".review_snaps");
    fs::create_dir_all(&lrm_snaps).unwrap();
    let lrm_snaps_old = lrm_snaps.join("stale.json");
    fs::write(&lrm_snaps_old, b"{}").unwrap();
    backdate_2020(&[&lrm_snaps_old, &lrm_snaps, lrm]);

    // Verify root-level buildah inspection directly (deterministic even if host runs podman/buildah)
    let deep_dry = make_test_ctx(&home, CleanupTier::Deep, true);
    let bcache_err = deep_dry
        .cleaner
        .inspect_aged_no_git_root(&bcache, std::slice::from_ref(&hp.var_tmp), 1.0)
        .unwrap_err();
    assert!(
        bcache_err.message.contains("nested .git"),
        "Buildah cache with nested .git MUST fail closed: {bcache_err}"
    );

    // Run Deep Clean (dry-run + live)
    let deep_live = make_test_ctx(&home, CleanupTier::Deep, false);
    let deep_res = task_cleanup_deep_builds_and_worktrees(&deep_live);
    assert!(
        t_audit_head.is_file(),
        "R11-03: ~/.t-audit/project/.git MUST survive Deep Clean!"
    );
    assert!(
        deep_res
            .notes
            .iter()
            .any(|n| n.contains(".t-audit") && n.contains("nested .git")),
        "Expected keep note for .t-audit nested .git, got: {:?}",
        deep_res.notes
    );
    assert!(
        tmp_op_fresh.is_file(),
        "R11-03: ~/.tmp_op/sub/fresh.txt MUST survive Deep Clean!"
    );
    assert!(
        bcache_head.is_file(),
        "R11-03: buildah-cache with nested .git MUST survive Deep Clean!"
    );
    assert!(
        !tmp_v2_old.exists() && tmp_v2.is_dir(),
        "Old clean ~/.tmp_v2 child should be cleaned while keeping outer container dir"
    );

    // Run Aggressive Clean (dry-run + live)
    let aggr_live = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let aggr_res = task_cleanup_aggressive(&aggr_live);
    assert!(
        lrm_tmp_head.is_file(),
        "R11-03: lab-rust-migration/.tmp with nested .git MUST survive Aggressive Clean!"
    );
    assert!(
        lrm_pre_fresh.is_file(),
        "R11-03: lab-rust-migration/.preflight with fresh nested file MUST survive Aggressive Clean!"
    );
    assert!(
        !lrm_snaps.exists(),
        "Old clean lab-rust-migration/.review_snaps should still be removed: {aggr_res:?}"
    );
    assert!(
        aggr_res
            .notes
            .iter()
            .any(|n| n.contains(".tmp") && n.contains("nested .git")),
        "Expected Skipped note for .tmp nested .git, got: {:?}",
        aggr_res.notes
    );
}

#[test]
fn test_r11_05_downloads_regular_file_races_and_worktree_ignored_fresh_file() {
    // R11-05:
    // 1. Aggressive Downloads pruning uses `safe_delete_aged_regular_file` (`S_ISREG` + exact
    //    `(dev, ino)` + `>=30d` + `unlinkat(..., 0)`), retaining both a fresh replacement file
    //    AND a replacement directory of the same name!
    // 2. Worktree age check enforces recursive newest-mtime across ALL files (including
    //    `.gitignore`'d files invisible to `git status`) in BOTH discovery AND live recheck!
    use crate::tasks::cleanup::worktrees::{
        WORKTREE_MIN_AGE_DAYS, check_worktree_5_gates, existing_merge_refs,
    };
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::MetadataExt;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.downloads).unwrap();

    // 1a. Downloads installer concurrently replaced with a fresh regular file of the same name
    let rpm1 = hp.downloads.join("pkg-fresh-swap.rpm");
    fs::write(&rpm1, b"old-rpm-bytes").unwrap();
    backdate_2020(&[&rpm1]);

    let ctx1 = make_test_ctx(&home, CleanupTier::Aggressive, false);
    ctx1.cleaner.set_after_inspect_hook(|p| {
        fs::remove_file(p).unwrap();
        fs::write(p, b"BRAND NEW FRESH RPM").unwrap();
    });
    let r1 = task_cleanup_aggressive(&ctx1);
    assert_eq!(
        fs::read_to_string(&rpm1).unwrap(),
        "BRAND NEW FRESH RPM",
        "R11-05: fresh replacement installer file MUST survive: {r1:?}"
    );
    assert_eq!(r1.reclaimed_bytes, 0);

    // 1b. Downloads installer concurrently replaced with a directory of the same name
    let appimg = hp.downloads.join("tool-dir-swap.AppImage");
    fs::write(&appimg, b"old-appimage").unwrap();
    backdate_2020(&[&appimg]);
    // Remove rpm1 (it's fresh anyway) so hook fires on `appimg` deterministically
    fs::remove_file(&rpm1).unwrap();

    let ctx2 = make_test_ctx(&home, CleanupTier::Aggressive, false);
    ctx2.cleaner.set_after_inspect_hook(|p| {
        fs::remove_file(p).unwrap();
        fs::create_dir(p).unwrap();
        fs::write(p.join("precious.dat"), b"DIRECTORY MUST NOT BE RECURSED").unwrap();
        backdate_2020(&[&p.join("precious.dat"), p]);
    });
    let r2 = task_cleanup_aggressive(&ctx2);
    assert_eq!(
        fs::read_to_string(appimg.join("precious.dat")).unwrap(),
        "DIRECTORY MUST NOT BE RECURSED",
        "R11-05: replacement directory at installer path MUST survive untouched: {r2:?}"
    );
    assert_eq!(r2.reclaimed_bytes, 0);

    // 1c. Direct `safe_delete_aged_regular_file` refuses directory, symlink, and wrong (dev, ino)
    let dir_err = ctx2
        .cleaner
        .safe_delete_aged_regular_file(&appimg, std::slice::from_ref(&hp.downloads), 30.0, None)
        .unwrap_err();
    assert!(dir_err.message.contains("not a regular file"));

    let old_iso = hp.downloads.join("old-ok.iso");
    fs::write(&old_iso, b"old-iso-bytes").unwrap();
    backdate_2020(&[&old_iso]);
    let st_iso = fs::symlink_metadata(&old_iso).unwrap();
    let wrong_ino_err = ctx2
        .cleaner
        .safe_delete_aged_regular_file(
            &old_iso,
            std::slice::from_ref(&hp.downloads),
            30.0,
            Some((st_iso.dev(), st_iso.ino().wrapping_add(999))),
        )
        .unwrap_err();
    assert!(wrong_ino_err.message.contains("dev/ino mismatch"));
    assert!(old_iso.is_file());

    // Exact matching (dev, ino) + >30d regular file deletes cleanly
    let (ok_iso, sz_iso, _) = ctx2
        .cleaner
        .safe_delete_aged_regular_file(
            &old_iso,
            std::slice::from_ref(&hp.downloads),
            30.0,
            Some((st_iso.dev(), st_iso.ino())),
        )
        .unwrap();
    assert!(ok_iso);
    assert_eq!(sz_iso, b"old-iso-bytes".len() as u64);
    assert!(!old_iso.exists());

    // 2. Linked worktree with freshly created `.gitignore`'d file retained in BOTH discovery & live recheck!
    let bare = home.join(".bare").join("wt-age.git");
    let repo = home
        .join("Desktop")
        .join("Workspace")
        .join("sigtunnel")
        .join("wt-age");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&hp.var_tmp).unwrap();

    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    run_git(&repo, &["init", "-b", "dev"]);
    fs::write(repo.join(".gitignore"), "ignored-*.bin\n").unwrap();
    fs::write(repo.join("README.md"), "wt-age\n").unwrap();
    run_git(&repo, &["add", ".gitignore", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-u", "origin", "dev"]);

    let wt = hp.var_tmp.join("claude-wt-ignored-fresh");
    run_git(
        &repo,
        &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"],
    );
    backdate_2020(&[
        &wt.join(".git"),
        &wt.join(".gitignore"),
        &wt.join("README.md"),
        &wt,
    ]);

    let mut ctx_wt = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_wt.enable_test_local_git_remotes();
    let mrefs = existing_merge_refs(&repo);
    let locked = HashSet::new();
    let approved = HashMap::new();

    // Before ignored fresh file exists -> passes 5-gate + 7d recursive age check
    let (code_before, _) = check_worktree_5_gates(
        &ctx_wt,
        &wt,
        &repo,
        std::slice::from_ref(&hp.var_tmp),
        &locked,
        None,
        &mrefs,
        None,
        &approved,
        WORKTREE_MIN_AGE_DAYS,
    );
    assert_eq!(code_before, "ok");

    // Now create a fresh `.gitignore`'d file (`git status` still reports clean!)
    let ignored_fresh = wt.join("ignored-fresh.bin");
    fs::write(&ignored_fresh, b"FRESH IGNORED ARTIFACT").unwrap();
    // Backdate outer `wt` dir so detection MUST come from recursive descendant inspection!
    backdate_2020(&[&wt]);

    // Live recheck via `check_worktree_5_gates(..., WORKTREE_MIN_AGE_DAYS)` MUST reject as `"recent"`!
    let (code_after, reason_after) = check_worktree_5_gates(
        &ctx_wt,
        &wt,
        &repo,
        std::slice::from_ref(&hp.var_tmp),
        &locked,
        None,
        &mrefs,
        None,
        &approved,
        WORKTREE_MIN_AGE_DAYS,
    );
    assert_eq!(
        code_after, "recent",
        "R11-05: live worktree recheck MUST reject freshly created .gitignore'd file: {reason_after}"
    );

    // End-to-end Safe Clean (dry-run + live) MUST retain the worktree and its ignored file!
    let mut ctx_wt_dry = make_test_ctx(&home, CleanupTier::Safe, true);
    ctx_wt_dry.enable_test_local_git_remotes();
    let dry_safe = task_cleanup_safe_caches_and_tmp(&ctx_wt_dry);
    assert_eq!(dry_safe.estimated_reclaim_bytes, 0);

    let live_safe = task_cleanup_safe_caches_and_tmp(&ctx_wt);
    assert_eq!(live_safe.reclaimed_bytes, 0);
    assert_eq!(
        fs::read_to_string(&ignored_fresh).unwrap(),
        "FRESH IGNORED ARTIFACT",
        "R11-05: linked worktree with freshly created .gitignore'd file MUST survive!"
    );
}

#[test]
fn test_r12_05_deep_clean_worktree_enforces_mandatory_recursive_age_on_ignored_files() {
    // R12-05: Deep Clean worktree cleanup MUST enforce mandatory `WORKTREE_MIN_AGE_DAYS` (7d)
    // across ALL descendants (including `.gitignore`'d files) in BOTH discovery AND live recheck!
    use crate::tasks::cleanup::worktrees::{
        WORKTREE_MIN_AGE_DAYS, check_worktree_5_gates, existing_merge_refs,
    };
    use std::collections::{HashMap, HashSet};

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let bare = home.join(".bare").join("deep-wt-age.git");
    let repo = hp.sigtunnel.join("deep-wt-age");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo).unwrap();

    assert!(
        Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    run_git(&repo, &["init", "-b", "dev"]);
    fs::write(repo.join(".gitignore"), "ignored-*.bin\n").unwrap();
    fs::write(repo.join("README.md"), "deep-wt-age\n").unwrap();
    run_git(&repo, &["add", ".gitignore", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-u", "origin", "dev"]);

    // 1. Merged Workspace worktree with an initially fresh `.gitignore`'d descendant -> RETAINED!
    let wt_fresh_ignored = hp.workspace.join("sigtunnel-fresh-ignored");
    // 2. Merged Workspace worktree backdated first, then fresh `.gitignore`'d file added before recheck -> RETAINED!
    let wt_recheck_ignored = hp.workspace.join("sigtunnel-recheck-ignored");
    // 3. Truly old (>7d) clean+merged Workspace worktree with NO fresh files -> REMOVED!
    let wt_old_clean = hp.workspace.join("sigtunnel-old-clean");
    for wt in [&wt_fresh_ignored, &wt_recheck_ignored, &wt_old_clean] {
        run_git(
            &repo,
            &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"],
        );
        backdate_2020(&[
            &wt.join(".git"),
            &wt.join(".gitignore"),
            &wt.join("README.md"),
            wt,
        ]);
    }
    let fresh1 = wt_fresh_ignored.join("ignored-initial.bin");
    fs::write(&fresh1, b"DEEP INITIAL FRESH IGNORED").unwrap();
    backdate_2020(&[&wt_fresh_ignored]);

    let mut ctx_deep = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx_deep.enable_test_local_git_remotes();
    let mrefs = existing_merge_refs(&repo);
    let locked = HashSet::new();
    let approved = HashMap::new();
    let allowed = vec![hp.workspace.clone()];

    // Verify `wt_recheck_ignored` initially passes mandatory 7d check, then fails live recheck
    // once a fresh `.gitignore`'d file appears!
    assert_eq!(
        check_worktree_5_gates(
            &ctx_deep,
            &wt_recheck_ignored,
            &repo,
            &allowed,
            &locked,
            None,
            &mrefs,
            None,
            &approved,
            WORKTREE_MIN_AGE_DAYS,
        )
        .0,
        "ok"
    );
    let fresh2 = wt_recheck_ignored.join("ignored-late.bin");
    fs::write(&fresh2, b"DEEP LATE FRESH IGNORED").unwrap();
    backdate_2020(&[&wt_recheck_ignored]);
    assert_eq!(
        check_worktree_5_gates(
            &ctx_deep,
            &wt_recheck_ignored,
            &repo,
            &allowed,
            &locked,
            None,
            &mrefs,
            None,
            &approved,
            WORKTREE_MIN_AGE_DAYS,
        )
        .0,
        "recent"
    );

    // End-to-end Deep Clean (dry-run + live): BOTH worktrees with fresh `.gitignore`'d files
    // survive untouched while `wt_old_clean` (>7d, no fresh descendants) is cleanly removed!
    let res = task_cleanup_deep_builds_and_worktrees(&ctx_deep);
    assert_eq!(res.status, Status::Cleaned);
    assert_eq!(
        fs::read_to_string(&fresh1).unwrap(),
        "DEEP INITIAL FRESH IGNORED",
        "R12-05: Deep Clean worktree with initially fresh .gitignore'd file MUST survive!"
    );
    assert_eq!(
        fs::read_to_string(&fresh2).unwrap(),
        "DEEP LATE FRESH IGNORED",
        "R12-05: Deep Clean worktree with newly created .gitignore'd file MUST survive!"
    );
    assert!(
        !wt_old_clean.exists(),
        "Truly old (>7d) clean+merged Workspace worktree should be removed!"
    );
}

#[test]
fn test_r12_06_versions_strict_semver_layout_family_supersession_and_rollback() {
    // R12-06: Safe Clean `versions.rs` MUST:
    // 1. Retain non-version dirs (`notes/`) and unexpected-layout dirs in AWS CLI v2 container.
    // 2. Retain non-version files (`notes.txt`) and newer staged versions in Claude versions container.
    // 3. Retain sole uv Python installs, retain newest + 1 rollback patch per `(major, minor, platform)`
    //    family, prune ONLY >=3rd oldest unreferenced patch in the same family, and FAIL CLOSED
    //    when reference discovery encounters an unreadable directory!
    use std::os::unix::fs::PermissionsExt;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // 1. AWS CLI v2: active `2.15.0`, rollback `2.14.0`, PLUS non-version `notes/` and
    //    bad-layout `2.12.0/` (missing `bin/aws`) -> ALL FOUR MUST SURVIVE!
    let aws_v2 = hp.local_share.join("aws-cli").join("v2");
    for v in ["2.14.0", "2.15.0"] {
        fs::create_dir_all(aws_v2.join(v).join("bin")).unwrap();
        fs::write(aws_v2.join(v).join("bin").join("aws"), b"aws").unwrap();
    }
    symlink(aws_v2.join("2.15.0"), aws_v2.join("current")).unwrap();
    let aws_notes = aws_v2.join("notes");
    fs::create_dir_all(&aws_notes).unwrap();
    fs::write(aws_notes.join("keep.md"), b"important user notes").unwrap();
    let aws_bad_layout = aws_v2.join("2.12.0");
    fs::create_dir_all(&aws_bad_layout).unwrap();
    fs::write(aws_bad_layout.join("custom.dat"), b"not an aws layout").unwrap();

    // 2. Claude versions: active `2.1.341`, rollback `2.1.336`, PLUS non-version `notes.txt`
    //    and newer staged `2.1.999` -> ALL FOUR MUST SURVIVE!
    fs::create_dir_all(&hp.claude_versions).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();
    for f in ["2.1.336", "2.1.341", "2.1.999", "notes.txt"] {
        fs::write(hp.claude_versions.join(f), b"data").unwrap();
    }
    symlink(
        hp.claude_versions.join("2.1.341"),
        hp.local_bin.join("claude"),
    )
    .unwrap();

    // 3. uv Python:
    //    - Sole `3.14.0` -> MUST SURVIVE
    //    - Two patches `3.13.1` & `3.13.2` -> BOTH MUST SURVIVE (newest + 1 rollback!)
    fs::create_dir_all(&hp.uv_python).unwrap();
    let py_sole = hp.uv_python.join("cpython-3.14.0-linux-x86_64-gnu");
    let py_313_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_313_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_sole, &py_313_1, &py_313_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let ctx1 = make_test_ctx(&home, CleanupTier::Safe, false);
    let r1 = task_cleanup_versioned_tools(&ctx1);
    assert_eq!(
        r1.status,
        Status::UpToDate,
        "Nothing should be pruned: {r1:?}"
    );
    assert!(
        aws_notes.join("keep.md").is_file(),
        "AWS notes/ MUST survive!"
    );
    assert!(
        aws_bad_layout.join("custom.dat").is_file(),
        "AWS dir without bin/aws layout MUST survive!"
    );
    assert!(
        hp.claude_versions.join("notes.txt").is_file(),
        "Claude non-version file MUST survive!"
    );
    assert!(
        hp.claude_versions.join("2.1.999").is_file(),
        "Claude newer staged version MUST survive!"
    );
    assert!(
        py_sole.exists(),
        "Sole uv Python installation MUST survive!"
    );
    assert!(py_313_1.exists(), "Rollback patch 3.13.1 MUST survive!");
    assert!(py_313_2.exists(), "Newest patch 3.13.2 MUST survive!");

    // 4. Add a 3rd older patch `3.13.0` + unreadable workspace dir -> reference discovery MUST
    //    FAIL CLOSED, return Status::Deferred, and retain `3.13.0`!
    let py_313_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    fs::create_dir_all(py_313_0.join("bin")).unwrap();
    let py_313_0_bin = py_313_0.join("bin").join("python3");
    fs::write(&py_313_0_bin, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&py_313_0_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let locked_ws = hp.workspace.join("locked-proj");
    fs::create_dir_all(&locked_ws).unwrap();
    fs::set_permissions(&locked_ws, fs::Permissions::from_mode(0o000)).unwrap();

    let r_unreadable = task_cleanup_versioned_tools(&ctx1);
    fs::set_permissions(&locked_ws, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        r_unreadable.status,
        Status::Deferred,
        "Zero-work fail-closed reference scan MUST report Status::Deferred: {r_unreadable:?}"
    );
    assert!(
        py_313_0.exists(),
        "Unreadable workspace dir MUST fail closed and retain uv Python 3.13.0: {r_unreadable:?}"
    );
    assert!(
        r_unreadable.notes.iter().any(|n| n.contains("fail-closed")),
        "Expected fail-closed note on unreadable reference scan: {:?}",
        r_unreadable.notes
    );

    // 5. Reference `3.13.0` via symlink -> MUST still survive even when workspace is readable!
    let ref_link = hp.uv_python.join("cpython-3.13.0-pinned");
    symlink(&py_313_0, &ref_link).unwrap();
    let _ = task_cleanup_versioned_tools(&ctx1);
    assert!(
        py_313_0.exists(),
        "Symlink-referenced 3rd oldest patch 3.13.0 MUST survive!"
    );

    // 6. Remove reference symlink -> now 3rd oldest unreferenced `3.13.0` IS pruned while `3.13.1`,
    //    `3.13.2`, and sole `3.14.0` ALL survive!
    fs::remove_file(&ref_link).unwrap();
    let r_final = task_cleanup_versioned_tools(&ctx1);
    assert_eq!(r_final.status, Status::Cleaned);
    assert!(
        !py_313_0.exists(),
        "Unreferenced 3rd oldest 3.13.0 should be pruned"
    );
    assert!(py_313_1.exists(), "Rollback 3.13.1 MUST survive");
    assert!(py_313_2.exists(), "Newest 3.13.2 MUST survive");
    assert!(py_sole.exists(), "Sole 3.14.0 MUST survive");
}

#[test]
fn test_r13_05_depth5_venv_reference_fails_closed_and_preserves_oldest_patch() {
    // R13-05: A nested `.venv/pyvenv.cfg` at depth 5 under Workspace (`repo/services/api/backend/.venv`)
    // exceeds `collect_pyvenv_cfgs` depth limit 4 -> MUST FAIL CLOSED (NOT silently return Ok!),
    // preserve the referenced oldest patch `3.13.0`, report `Status::Deferred`, AND mark tier plans
    // incomplete (`estimate_complete == false`)!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    fs::create_dir_all(&hp.uv_python).unwrap();
    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Depth 5 under Workspace: Workspace(0)/repo(1)/services(2)/api(3)/backend(4)/.venv(5)/pyvenv.cfg
    let deep_venv = hp
        .workspace
        .join("repo")
        .join("services")
        .join("api")
        .join("backend")
        .join(".venv");
    fs::create_dir_all(&deep_venv).unwrap();
    fs::write(
        deep_venv.join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_0.display()),
    )
    .unwrap();

    // Dry-run check
    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_dry = task_cleanup_versioned_tools(&dry_ctx);
    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "Depth-truncated dry-run MUST report Status::Deferred (0 B): {r_dry:?}"
    );
    assert_eq!(r_dry.estimated_reclaim_bytes, 0);
    assert!(
        r_dry
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("truncated at depth limit")),
        "Expected depth-limit defer_reason, got: {:?}",
        r_dry.defer_reason
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    let safe_plan = plans.get("safe").expect("safe tier plan");
    assert!(
        !safe_plan.estimate_complete,
        "Depth-truncated scan MUST set estimate_complete=false: {safe_plan:?}"
    );
    assert!(
        safe_plan
            .unscanned_categories
            .iter()
            .any(|c| c.contains("Superseded tool versions")),
        "Safe plan must list clean-versions in unscanned_categories: {:?}",
        safe_plan.unscanned_categories
    );

    // Live check: `3.13.0` MUST survive!
    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_versioned_tools(&live_ctx);
    assert_eq!(r_live.status, Status::Deferred);
    assert_eq!(r_live.reclaimed_bytes, 0);
    assert!(
        py_0.exists(),
        "R13-05: Referenced depth-5 oldest patch 3.13.0 MUST survive fail-closed!"
    );
    assert!(py_1.exists() && py_2.exists());
}

#[test]
fn test_r13_05_broken_newer_cpython_layouts_do_not_evict_working_interpreter() {
    // R13-05: Broken newer CPython directories (`bin/python3` is a directory, dangling symlink,
    // non-executable 0o644 file, or symlink escaping outside the install dir) MUST NOT count as
    // valid installations occupying the 2 retained rollback slots — so working `3.13.0` & `3.13.1`
    // BOTH survive!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();

    // Two valid executable installations (working rollback + active)
    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    for d in [&py_0, &py_1] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 4 broken newer installations that MUST NOT occupy retained rollback slots:
    // (a) `bin/python3` is a directory!
    let py_dir_bin = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    fs::create_dir_all(py_dir_bin.join("bin").join("python3")).unwrap();

    // (b) `bin/python3` is a dangling symlink!
    let py_dangling = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    fs::create_dir_all(py_dangling.join("bin")).unwrap();
    symlink(
        py_dangling.join("bin").join("nonexistent-python3.13"),
        py_dangling.join("bin").join("python3"),
    )
    .unwrap();

    // (c) `bin/python3` is a non-executable regular file (0o644)!
    let py_nonexec = hp.uv_python.join("cpython-3.13.4-linux-x86_64-gnu");
    fs::create_dir_all(py_nonexec.join("bin")).unwrap();
    let nonexec = py_nonexec.join("bin").join("python3");
    fs::write(&nonexec, b"not executable").unwrap();
    fs::set_permissions(&nonexec, fs::Permissions::from_mode(0o644)).unwrap();

    // (d) `bin/python3` symlinks OUTSIDE the installation directory!
    let outside_exe = home.join("outside-python");
    fs::write(&outside_exe, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&outside_exe, fs::Permissions::from_mode(0o755)).unwrap();
    let py_escape = hp.uv_python.join("cpython-3.13.5-linux-x86_64-gnu");
    fs::create_dir_all(py_escape.join("bin")).unwrap();
    symlink(&outside_exe, py_escape.join("bin").join("python3")).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let res = task_cleanup_versioned_tools(&ctx);
    assert_eq!(
        res.status,
        Status::UpToDate,
        "Broken newer layouts must NOT trigger pruning of working interpreters: {res:?}"
    );
    assert!(
        py_0.exists(),
        "R13-05: Working 3.13.0 MUST survive (not evicted by broken newer layouts)!"
    );
    assert!(py_1.exists(), "R13-05: Working 3.13.1 MUST survive!");

    // Also verify a valid internal symlink (`bin/python3` -> `bin/python3.13` 0o755 inside same dir)
    // IS recognized as valid, so adding a real 3rd working install `3.13.6` prunes `3.13.0` while
    // retaining `3.13.1` + `3.13.6`!
    let py_6 = hp.uv_python.join("cpython-3.13.6-linux-x86_64-gnu");
    fs::create_dir_all(py_6.join("bin")).unwrap();
    let py_6_real = py_6.join("bin").join("python3.13");
    fs::write(&py_6_real, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&py_6_real, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("python3.13", py_6.join("bin").join("python3")).unwrap();

    let res2 = task_cleanup_versioned_tools(&ctx);
    assert_eq!(res2.status, Status::Cleaned, "{res2:?}");
    assert!(
        !py_0.exists(),
        "Oldest 3.13.0 pruned once 2 newer valid layouts exist"
    );
    assert!(py_1.exists(), "Rollback 3.13.1 survives");
    assert!(
        py_6.exists(),
        "Newest valid internal-symlink 3.13.6 survives"
    );
}

#[test]
fn test_r13_09_quarantine_rollback_failure_propagates_recovery_path_through_task() {
    // R13-09: When a cleanup task hits a quarantine rollback failure (e.g. concurrent injection +
    // original path recreated causing EEXIST), the task MUST NOT silently discard the error — it
    // MUST return `Status::Failed` with the verbatim rollback error and `.ai-control-rm-...`
    // recovery path in `res.error`, and the quarantined directory MUST exist intact on disk!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let var_tmp = ctx.hp.var_tmp.clone();

    let cand = var_tmp.join("site-rb-test");
    let sub = cand.join("sub");
    let old_file = sub.join("old.txt");
    fs::create_dir_all(&sub).unwrap();
    fs::write(&old_file, b"ORIGINAL PAYLOAD").unwrap();
    backdate_2020(&[&old_file, &sub, &cand]);

    let captured_q = std::sync::Arc::new(std::sync::Mutex::new(None::<PathBuf>));
    let captured_q_hook = captured_q.clone();
    ctx.cleaner
        .set_after_quarantine_hook(move |q_path, orig_path| {
            *captured_q_hook.lock().unwrap() = Some(q_path.to_path_buf());
            // Inject an uninspected entry inside quarantine -> preflight aborts before deletion;
            // recreate `orig_path` -> rollback renameat(NOREPLACE) deterministically fails EEXIST!
            fs::write(q_path.join("sub").join("late.txt"), b"LATE RACE").unwrap();
            fs::create_dir_all(orig_path).unwrap();
        });

    let res = task_cleanup_safe_caches_and_tmp(&ctx);
    let q_path = captured_q
        .lock()
        .unwrap()
        .clone()
        .expect("after_quarantine_hook must fire");

    assert_eq!(
        res.status,
        Status::Failed,
        "R13-09: Quarantine rollback failure MUST fail the cleanup task: {res:?}"
    );
    let err_msg = res.error.as_deref().unwrap_or("");
    assert!(
        err_msg.contains("quarantine rollback failed") && err_msg.contains(".ai-control-rm-"),
        "R13-09: Task error must surface rollback failure & recovery prefix, got: {err_msg}"
    );
    assert!(
        err_msg.contains(&q_path.display().to_string()),
        "R13-09: Task error must name exact recovery path {}, got: {err_msg}",
        q_path.display()
    );
    assert_eq!(
        fs::read_to_string(q_path.join("sub").join("old.txt")).unwrap(),
        "ORIGINAL PAYLOAD",
        "Original file MUST remain recoverable inside the quarantined directory!"
    );
    assert_eq!(
        fs::read_to_string(q_path.join("sub").join("late.txt")).unwrap(),
        "LATE RACE"
    );
}

#[test]
fn test_r13_13_versions_deferred_on_incomplete_scan_and_failed_btrfs_balance_not_cleaned() {
    // R13-13 / Neon R13-01:
    // Part A: `clean-versions` with incomplete uv reference scan reports:
    //   - `Status::Deferred` (0 B) when nothing else is reclaimable (NEVER `Available` or `Cleaned`!),
    //   - `Status::Available` + `defer_reason.is_some()` when other versions (e.g. Claude) ARE
    //     reclaimable, so `build_cleanup_tier_plan()` sets `estimate_complete == false`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    fs::create_dir_all(&hp.uv_python).unwrap();
    for v in ["3.13.0", "3.13.1", "3.13.2"] {
        let d = hp.uv_python.join(format!("cpython-{v}-linux-x86_64-gnu"));
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let locked_ws = hp.workspace.join("locked-r13");
    fs::create_dir_all(&locked_ws).unwrap();
    fs::set_permissions(&locked_ws, fs::Permissions::from_mode(0o000)).unwrap();

    // Zero other reclaimable versions -> Status::Deferred in BOTH dry-run and live mode!
    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_zero_dry = task_cleanup_versioned_tools(&dry_ctx);
    assert_eq!(r_zero_dry.status, Status::Deferred, "{r_zero_dry:?}");
    assert_eq!(r_zero_dry.estimated_reclaim_bytes, 0);

    // Add a superseded Claude version -> partial dry-run reports Available + defer_reason,
    // and `build_cleanup_tier_plan` marks `estimate_complete == false`!
    fs::create_dir_all(&hp.claude_versions).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();
    for v in ["2.1.330", "2.1.336", "2.1.341"] {
        fs::write(hp.claude_versions.join(v), b"claude-bin-bytes").unwrap();
    }
    symlink(
        hp.claude_versions.join("2.1.341"),
        hp.local_bin.join("claude"),
    )
    .unwrap();
    let r_partial_dry = task_cleanup_versioned_tools(&dry_ctx);
    fs::set_permissions(&locked_ws, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(r_partial_dry.status, Status::Available, "{r_partial_dry:?}");
    assert!(r_partial_dry.estimated_reclaim_bytes > 0);
    assert!(
        r_partial_dry.defer_reason.is_some(),
        "Partial scan must attach defer_reason: {r_partial_dry:?}"
    );
    let plans = build_cleanup_tier_plan(&[r_partial_dry], None);
    let safe_plan = plans.get("safe").expect("safe plan");
    assert!(
        !safe_plan.estimate_complete,
        "Partial clean-versions scan MUST mark estimate_complete=false: {safe_plan:?}"
    );
    assert!(
        safe_plan
            .unscanned_categories
            .iter()
            .any(|c| c.contains("Superseded tool versions") && c.contains("partial")),
        "Safe plan must disclose partial clean-versions coverage: {:?}",
        safe_plan.unscanned_categories
    );

    // Part B: Failed Btrfs balance MUST return `Status::Failed` (NEVER `Status::Cleaned`!),
    // and no-sudo skipped Btrfs balance with 0 other work MUST return `Status::Deferred`!
    let fake_bin_dir = td.path().join("fake-bins");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let fake_sudo = fake_bin_dir.join("fake-sudo");
    fs::write(&fake_sudo, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&fake_sudo, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_btrfs_fail = fake_bin_dir.join("fake-btrfs-fail");
    fs::write(
        &fake_btrfs_fail,
        "#!/bin/sh\necho 'balance ioctl failed' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake_btrfs_fail, fs::Permissions::from_mode(0o755)).unwrap();

    let gib: u64 = 1024 * 1024 * 1024;
    let low_unalloc_snap = DiskSnapshot {
        btrfs_total_bytes: Some(1000 * gib),
        btrfs_allocated_bytes: Some(920 * gib),
        btrfs_used_bytes: Some(600 * gib),
        btrfs_unallocated_bytes: Some(80 * gib),
        ..Default::default()
    };

    // B1: Live sudo-available failing btrfs balance -> BtrfsBalanceOutcome::Failed -> Status::Failed!
    let live_ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    live_ctx.sudo.available.store(true, Ordering::Relaxed);
    let mut notes_fail = Vec::new();
    let mut errors_fail = Vec::new();
    let outcome_fail = run_btrfs_balance_step(
        &live_ctx,
        &low_unalloc_snap,
        &fake_sudo.to_string_lossy(),
        &fake_btrfs_fail.to_string_lossy(),
        &mut notes_fail,
        &mut errors_fail,
    );
    assert_eq!(outcome_fail, BtrfsBalanceOutcome::Failed);
    let tr_fail = finalize_deep_result(false, 4096, 0, outcome_fail, notes_fail, errors_fail);
    assert_eq!(
        tr_fail.status,
        Status::Failed,
        "R13-13: Failed Btrfs balance MUST return Status::Failed even when other bytes reclaimed!"
    );
    assert!(
        tr_fail
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Filtered Btrfs balance failed") && e.contains("ioctl")),
        "Expected Btrfs failure details in error, got: {:?}",
        tr_fail.error
    );

    // B2: Live no-sudo skipped btrfs balance with 0 other work -> Status::Deferred (NEVER Cleaned!)
    let nosudo_ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    let mut notes_skip = Vec::new();
    let mut errors_skip = Vec::new();
    let outcome_skip = run_btrfs_balance_step(
        &nosudo_ctx,
        &low_unalloc_snap,
        &fake_sudo.to_string_lossy(),
        &fake_btrfs_fail.to_string_lossy(),
        &mut notes_skip,
        &mut errors_skip,
    );
    assert_eq!(outcome_skip, BtrfsBalanceOutcome::SkippedNoSudo);
    let tr_skip = finalize_deep_result(false, 0, 0, outcome_skip, notes_skip, errors_skip);
    assert_eq!(
        tr_skip.status,
        Status::Deferred,
        "R13-13: No-sudo skipped Btrfs balance with 0 other work MUST return Status::Deferred!"
    );
    assert!(tr_skip.defer_reason.is_some());
}

#[test]
fn test_r14_05_symlinked_venv_protects_referenced_oldest_cpython_patch() {
    // R14-05: A symlinked `.venv` inside Workspace pointing to an external venv directory with
    // `pyvenv.cfg` MUST be inspected directly so its referenced older CPython patch survives while
    // genuinely unreferenced older patches are still pruned cleanly!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    let py_3 = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2, &py_3] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // External venv dir (including deep site-packages) referenced via symlink `Workspace/app/.venv`
    let ext_venv = home.join("ext-venvs").join("app-venv");
    fs::create_dir_all(
        ext_venv
            .join("lib")
            .join("python3.13")
            .join("site-packages")
            .join("a")
            .join("b")
            .join("c"),
    )
    .unwrap();
    fs::write(
        ext_venv.join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_1.display()),
    )
    .unwrap();

    let proj = hp.workspace.join("app");
    fs::create_dir_all(&proj).unwrap();
    symlink(&ext_venv, proj.join(".venv")).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let res = task_cleanup_versioned_tools(&ctx);
    assert_eq!(res.status, Status::Cleaned, "{res:?}");
    assert!(
        !py_0.exists(),
        "Unreferenced 4th oldest patch 3.13.0 should be pruned"
    );
    assert!(
        py_1.exists(),
        "R14-05: Symlinked .venv MUST protect referenced older patch 3.13.1!"
    );
    assert!(py_2.exists(), "Rollback 3.13.2 MUST survive");
    assert!(py_3.exists(), "Newest 3.13.3 MUST survive");
}

#[test]
fn test_r14_05_symlinked_discovery_root_and_dangling_venv_defer_uv_pruning() {
    // R14-05: A symlinked discovery root (`Workspace`), a dangling `.venv` symlink, OR a symlinked
    // subdirectory inside `Workspace` MUST fail closed (`Status::Deferred`, `estimate_complete ==
    // false`) and preserve ALL uv Python installations!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Case A: Symlinked `Workspace` discovery root -> DEFERRED, 3.13.0 preserved!
    let real_ws = home.join("real-workspace");
    fs::create_dir_all(real_ws.join("app").join(".venv")).unwrap();
    fs::write(
        real_ws.join("app").join(".venv").join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_0.display()),
    )
    .unwrap();
    fs::create_dir_all(hp.workspace.parent().unwrap()).unwrap();
    symlink(&real_ws, &hp.workspace).unwrap();

    let ctx_live = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_root = task_cleanup_versioned_tools(&ctx_live);
    assert_eq!(r_root.status, Status::Deferred, "{r_root:?}");
    assert!(
        r_root
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("symlinked discovery root")),
        "Expected symlinked discovery root defer_reason, got: {:?}",
        r_root.defer_reason
    );
    assert!(
        py_0.exists(),
        "R14-05 Case A: 3.13.0 MUST survive symlinked discovery root!"
    );
    let plans = build_cleanup_tier_plan(&[r_root], None);
    assert!(!plans.get("safe").unwrap().estimate_complete);

    // Case B: Real `Workspace` with a dangling `.venv` symlink -> DEFERRED, 3.13.0 preserved!
    fs::remove_file(&hp.workspace).unwrap();
    let proj = hp.workspace.join("broken-proj");
    fs::create_dir_all(&proj).unwrap();
    symlink(home.join("does-not-exist-venv"), proj.join(".venv")).unwrap();

    let r_dangling = task_cleanup_versioned_tools(&ctx_live);
    assert_eq!(r_dangling.status, Status::Deferred, "{r_dangling:?}");
    assert!(
        r_dangling
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("dangling")),
        "Expected dangling venv defer_reason, got: {:?}",
        r_dangling.defer_reason
    );
    assert!(
        py_0.exists(),
        "R14-05 Case B: 3.13.0 MUST survive dangling .venv symlink!"
    );

    // Case C: Real `Workspace` with a symlinked subdirectory (`proj/linked-sub -> real_ws`)
    fs::remove_file(proj.join(".venv")).unwrap();
    symlink(&real_ws, proj.join("linked-sub")).unwrap();
    let r_dirlink = task_cleanup_versioned_tools(&ctx_live);
    assert_eq!(r_dirlink.status, Status::Deferred, "{r_dirlink:?}");
    assert!(
        r_dirlink
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("symlinked directory")),
        "Expected symlinked directory defer_reason, got: {:?}",
        r_dirlink.defer_reason
    );
    assert!(
        py_0.exists(),
        "R14-05 Case C: 3.13.0 MUST survive symlinked subdirectory!"
    );
}

#[test]
fn test_r14_10_failed_rpm_query_and_partial_kernel_status_never_report_uptodate_or_complete() {
    // R14-10: A failed or timed-out `rpm -q kernel-core` query MUST NEVER be conflated with an
    // empty kernel inventory (`Status::UpToDate`), AND partial/deferred kernel coverage MUST mark
    // Aggressive `CleanupTierPlan::estimate_complete == false`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let bin_dir = td.path().join("fake-rpm");
    fs::create_dir_all(&bin_dir).unwrap();

    let rpm_fail = bin_dir.join("rpm-fail");
    fs::write(
        &rpm_fail,
        "#!/bin/sh\necho 'rpmdb open failed' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&rpm_fail, fs::Permissions::from_mode(0o755)).unwrap();

    let rpm_timeout = bin_dir.join("rpm-timeout");
    fs::write(&rpm_timeout, "#!/bin/sh\necho 'timed out' >&2\nexit 124\n").unwrap();
    fs::set_permissions(&rpm_timeout, fs::Permissions::from_mode(0o755)).unwrap();

    // Case A: Dry-run with 0 other targets + failed / timed-out RPM -> Status::Deferred (NOT UpToDate)
    let dry_ctx = make_test_ctx(&home, CleanupTier::Aggressive, true);
    let r_dry_fail = task_cleanup_aggressive_with_rpm(&dry_ctx, &rpm_fail.to_string_lossy());
    assert_eq!(r_dry_fail.status, Status::Deferred, "{r_dry_fail:?}");
    assert!(
        r_dry_fail
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("rpm kernel-core query failed")),
        "Expected rpm failure defer_reason, got: {:?}",
        r_dry_fail.defer_reason
    );
    let r_dry_to = task_cleanup_aggressive_with_rpm(&dry_ctx, &rpm_timeout.to_string_lossy());
    assert_eq!(r_dry_to.status, Status::Deferred, "{r_dry_to:?}");
    assert!(
        r_dry_to
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("timed out")),
        "Expected rpm timeout defer_reason, got: {:?}",
        r_dry_to.defer_reason
    );

    // Case B: Dry-run with reclaimable old Downloads .rpm + failed RPM -> Available + defer_reason,
    // AND Aggressive tier plan MUST set `estimate_complete == false`!
    fs::create_dir_all(&hp.downloads).unwrap();
    let old_rpm = hp.downloads.join("old-installer.rpm");
    fs::write(&old_rpm, b"old-rpm-installer-bytes").unwrap();
    backdate_2020(&[&old_rpm]);

    let r_partial = task_cleanup_aggressive_with_rpm(&dry_ctx, &rpm_fail.to_string_lossy());
    assert_eq!(r_partial.status, Status::Available, "{r_partial:?}");
    assert!(r_partial.estimated_reclaim_bytes > 0);
    assert!(
        r_partial.defer_reason.is_some(),
        "Partial aggressive scan must attach defer_reason: {r_partial:?}"
    );
    // Supply complete safe + deep tasks alongside partial clean-aggressive so only aggressive is partial
    let ok_task =
        |id: &str, layer: &str| crate::model::TaskResult::new(id, layer, id, Status::UpToDate);
    let plans = build_cleanup_tier_plan(
        &[
            ok_task("clean-system", "cleanup-safe"),
            ok_task("clean-podman", "cleanup-safe"),
            ok_task("clean-versions", "cleanup-safe"),
            ok_task("clean-safe-caches", "cleanup-safe"),
            ok_task("clean-deep", "cleanup-deep"),
            r_partial,
        ],
        None,
    );
    assert!(plans.get("deep").unwrap().estimate_complete);
    let aggr_plan = plans.get("aggressive").unwrap();
    assert!(
        !aggr_plan.estimate_complete,
        "R14-10: Partial kernel inventory MUST mark aggressive estimate_complete=false: {aggr_plan:?}"
    );
    assert!(
        aggr_plan
            .unscanned_categories
            .iter()
            .any(|c| c.contains("Superseded kernels") && c.contains("partial")),
        "Aggressive unscanned_categories must disclose partial kernel scan: {:?}",
        aggr_plan.unscanned_categories
    );

    // Case C: Live mode with failed RPM -> Status::Failed (NEVER UpToDate or Cleaned!)
    let live_ctx = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let r_live_fail = task_cleanup_aggressive_with_rpm(&live_ctx, &rpm_fail.to_string_lossy());
    assert_eq!(r_live_fail.status, Status::Failed, "{r_live_fail:?}");
    assert!(
        r_live_fail
            .error
            .as_deref()
            .is_some_and(|e| e.contains("rpm kernel-core query failed")),
        "Expected RPM error in live mode, got: {:?}",
        r_live_fail.error
    );
}

#[test]
fn test_r14_11_retention_notes_failed_uv_git_prune_and_typed_permission_error() {
    // R14-11 / Neon R14-02:
    // 1. Retention-only `"Kept ..."` notes with 0 B reclaimed and no prune commands MUST return
    //    `Status::UpToDate` (NEVER `Status::Cleaned`!).
    // 2. Non-zero `uv cache prune` MUST fail the task (NEVER claim `Status::Cleaned`!).
    // 3. Non-zero `git worktree prune` MUST fail the task!
    // 4. Typed `CleanerErrorKind::PermissionOrIo` on a non-writable cache directory MUST NOT be
    //    silently discarded — it propagates to `Status::Failed`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // 1. Retention-only note in `/var/tmp` (nested `.git`) -> Status::UpToDate (NEVER Cleaned!)
    let nested_git = hp.var_tmp.join("site-keep-git").join("repo").join(".git");
    fs::create_dir_all(&nested_git).unwrap();
    let head = nested_git.join("HEAD");
    fs::write(&head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[
        &head,
        &nested_git,
        &hp.var_tmp.join("site-keep-git").join("repo"),
        &hp.var_tmp.join("site-keep-git"),
    ]);

    let ctx1 = make_test_ctx(&home, CleanupTier::Safe, false);
    let r1 = task_cleanup_safe_caches_and_tmp(&ctx1);
    assert_eq!(
        r1.status,
        Status::UpToDate,
        "R14-11: Retention-only 'Kept ...' notes MUST return Status::UpToDate, not Cleaned: {r1:?}"
    );
    assert!(
        r1.notes.iter().any(|n| n.contains("Kept")),
        "Expected retention note in notes: {:?}",
        r1.notes
    );

    // 2. Failed `uv cache prune` -> Status::Failed!
    fs::create_dir_all(&hp.local_bin).unwrap();
    let fake_uv = hp.local_bin.join("uv");
    fs::write(&fake_uv, "#!/bin/sh\necho 'uv cache corrupt' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();

    let r2 = task_cleanup_safe_caches_and_tmp(&ctx1);
    assert_eq!(
        r2.status,
        Status::Failed,
        "R14-11: Failed uv cache prune MUST return Status::Failed: {r2:?}"
    );
    assert!(
        r2.error
            .as_deref()
            .is_some_and(|e| e.contains("uv cache prune failed")),
        "Expected uv cache prune error, got: {:?}",
        r2.error
    );
    fs::remove_file(&fake_uv).unwrap();

    // 3. Failed `git worktree prune` -> Status::Failed!
    let repo = hp.sigtunnel.join("broken-wt-repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q"]);
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/repo.git",
        ],
    );
    let fake_git = td.path().join("fake-git-prune-fail");
    fs::write(
        &fake_git,
        "#!/bin/sh\ncase \"$*\" in\n  *\"worktree prune\"*) echo 'fatal: worktree prune failed' >&2; exit 128 ;;\n  *) exec /usr/bin/git \"$@\" ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx3 = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx3.set_test_git_bin(fake_git);
    let r3 = task_cleanup_safe_caches_and_tmp(&ctx3);
    fs::remove_dir_all(&repo).unwrap();
    assert_eq!(
        r3.status,
        Status::Failed,
        "R14-11: Failed git worktree prune MUST return Status::Failed: {r3:?}"
    );
    assert!(
        r3.error
            .as_deref()
            .is_some_and(|e| e.contains("git worktree prune failed")),
        "Expected git worktree prune error, got: {:?}",
        r3.error
    );

    // 4. Typed `CleanerErrorKind::PermissionOrIo` on read-only cache dir (0o555) -> Status::Failed!
    let ro_sub = hp.cache.join("pip").join("ro-locked");
    fs::create_dir_all(&ro_sub).unwrap();
    let trapped = ro_sub.join("trapped.whl");
    fs::write(&trapped, b"CANNOT UNLINK").unwrap();
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o555)).unwrap();

    let direct_err = ctx1
        .cleaner
        .safe_delete(
            &ro_sub,
            std::slice::from_ref(&hp.cache),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        direct_err.kind,
        CleanerErrorKind::PermissionOrIo,
        "Read-only dir deletion failure MUST be typed PermissionOrIo: {direct_err:?}"
    );
    assert!(direct_err.is_actionable());

    let r4 = task_cleanup_safe_caches_and_tmp(&ctx1);
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        r4.status,
        Status::Failed,
        "R14-11: Typed PermissionOrIo failure MUST propagate to Status::Failed: {r4:?}"
    );
    assert!(
        r4.error
            .as_deref()
            .is_some_and(|e| e.contains("Permission denied")),
        "Expected Permission denied error in task result, got: {:?}",
        r4.error
    );
}

#[test]
fn test_r15_05_active_local_bin_python_launcher_protects_oldest_cpython_patch() {
    // R15-05: Active `~/.local/bin` Python launchers pointing into `uv/python/` MUST protect
    // their target CPython patch (even if it is the oldest of 3+ valid patches), and dangling
    // python launchers or unreadable `~/.local/bin` MUST fail closed (`Status::Deferred`)!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    let py_3 = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2, &py_3] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Active `~/.local/bin/python3.13` launcher points into 3rd-oldest `3.13.1`!
    let launcher = hp.local_bin.join("python3.13");
    symlink(py_1.join("bin").join("python3"), &launcher).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let res = task_cleanup_versioned_tools(&ctx);
    assert_eq!(res.status, Status::Cleaned, "{res:?}");
    assert!(
        !py_0.exists(),
        "Unreferenced 4th-oldest patch 3.13.0 should be pruned"
    );
    assert!(
        py_1.exists(),
        "R15-05: Active ~/.local/bin/python3.13 launcher target 3.13.1 MUST survive!"
    );
    assert!(py_2.exists() && py_3.exists());

    // Now test fail-closed when `~/.local/bin` contains a dangling python launcher symlink
    let py_old_again = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    fs::create_dir_all(py_old_again.join("bin")).unwrap();
    let py3_old = py_old_again.join("bin").join("python3");
    fs::write(&py3_old, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&py3_old, fs::Permissions::from_mode(0o755)).unwrap();

    let broken_launcher = hp.local_bin.join("python3.14");
    symlink(
        hp.uv_python
            .join("cpython-3.14.0-linux-x86_64-gnu")
            .join("bin")
            .join("python3"),
        &broken_launcher,
    )
    .unwrap();
    let res_broken = task_cleanup_versioned_tools(&ctx);
    assert_eq!(res_broken.status, Status::Deferred, "{res_broken:?}");
    assert!(
        py_old_again.exists(),
        "Dangling python launcher in ~/.local/bin MUST fail closed and retain 3.13.0!"
    );
    fs::remove_file(&broken_launcher).unwrap();

    // Unreadable `~/.local/bin` (0o000) MUST also fail closed!
    fs::set_permissions(&hp.local_bin, fs::Permissions::from_mode(0o000)).unwrap();
    let res_unreadable = task_cleanup_versioned_tools(&ctx);
    fs::set_permissions(&hp.local_bin, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        res_unreadable.status,
        Status::Deferred,
        "Unreadable ~/.local/bin MUST fail closed: {res_unreadable:?}"
    );
    assert!(py_old_again.exists());
}

#[test]
fn test_r15_05_nested_venv_beside_pyvenv_cfg_still_discovered_and_protected() {
    // R15-05: Encountering `pyvenv.cfg` in a directory MUST skip ONLY standard venv internal
    // subtrees (`bin`, `lib`, `lib64`, `include`, `share`, `Scripts`) while STILL discovering a
    // sibling/nested `.venv/pyvenv.cfg` beside it!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Parent dir has `pyvenv.cfg` (referencing 3.13.2) + deep `lib/python3.13/site-packages/...`
    // (internal venv subtree skipped without depth truncation) + sibling `service/.venv/pyvenv.cfg`
    // referencing oldest `3.13.0`!
    let monorepo = hp.workspace.join("monorepo");
    fs::create_dir_all(
        monorepo
            .join("lib")
            .join("python3.13")
            .join("site-packages")
            .join("a")
            .join("b")
            .join("c"),
    )
    .unwrap();
    fs::write(
        monorepo.join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_2.display()),
    )
    .unwrap();
    let nested_venv = monorepo.join("service").join(".venv");
    fs::create_dir_all(&nested_venv).unwrap();
    fs::write(
        nested_venv.join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_0.display()),
    )
    .unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let res = task_cleanup_versioned_tools(&ctx);
    assert_eq!(
        res.status,
        Status::UpToDate,
        "Sibling/nested .venv beside pyvenv.cfg should be discovered cleanly (no false truncation): {res:?}"
    );
    assert!(
        py_0.exists(),
        "R15-05: Oldest patch 3.13.0 referenced by nested .venv beside pyvenv.cfg MUST survive!"
    );
    assert!(py_1.exists() && py_2.exists());
}

#[test]
fn test_r15_11_followup_rpm_query_error_distinguished_from_not_installed_and_defers() {
    // R15-11: Follow-up `rpm -q <companion-pkg>` queries MUST treat a package as absent ONLY when
    // `rc == 1` AND output confirms `"is not installed"` (non-truncated); an exit-1 rpmdb error
    // MUST defer in dry-run (marking Aggressive `estimate_complete == false`) and fail in live mode!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let running_k = crate::sys::kernel_release();

    let fake_rpm = td.path().join("fake-rpm-followup-err");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"-q\" ] && [ \"$2\" = \"kernel-core\" ]; then\n\
           echo \"6.0.0-1.fc45.x86_64\"\n\
           echo \"99.0.0-1.fc45.x86_64\"\n\
           echo \"{running_k}\"\n\
           exit 0\n\
         fi\n\
         case \"$*\" in\n\
           *kernel-6.0.0-1.fc45.x86_64*) echo 'package kernel-6.0.0-1.fc45.x86_64 is not installed'; exit 1 ;;\n\
           *kernel-core-6.0.0-1.fc45.x86_64*) echo 'kernel-core-6.0.0-1.fc45.x86_64'; exit 0 ;;\n\
           *kernel-modules-6.0.0-1.fc45.x86_64*) echo 'error: rpmdb: BDB0113 Thread/process failed' >&2; exit 1 ;;\n\
           *) echo 'package unknown is not installed'; exit 1 ;;\n\
         esac\n"
    );
    fs::write(&fake_rpm, script).unwrap();
    fs::set_permissions(&fake_rpm, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_rpm_s = fake_rpm.to_string_lossy().to_string();

    // Dry-run -> Status::Deferred + defer_reason + aggressive.estimate_complete == false!
    let dry_ctx = make_test_ctx(&home, CleanupTier::Aggressive, true);
    let r_dry = task_cleanup_aggressive_with_rpm(&dry_ctx, &fake_rpm_s);
    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "R15-11: Follow-up rpm exit-1 DB error MUST defer in dry-run: {r_dry:?}"
    );
    assert!(
        r_dry
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("rpm query for kernel-modules-6.0.0-1.fc45.x86_64 failed")),
        "Expected follow-up rpm failure in defer_reason, got: {:?}",
        r_dry.defer_reason
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    assert!(!plans.get("aggressive").unwrap().estimate_complete);

    // Live mode -> Status::Failed with exact error (never proceeds to partial dnf5 remove!)
    let live_ctx = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let r_live = task_cleanup_aggressive_with_rpm(&live_ctx, &fake_rpm_s);
    assert_eq!(
        r_live.status,
        Status::Failed,
        "R15-11: Follow-up rpm exit-1 DB error MUST fail in live mode: {r_live:?}"
    );
    assert!(
        r_live.error.as_deref().is_some_and(
            |e| e.contains("kernel-modules-6.0.0-1.fc45.x86_64") && e.contains("rpmdb")
        ),
        "Expected follow-up rpm error detail, got: {:?}",
        r_live.error
    );
}

#[test]
fn test_r15_12_permission_io_error_never_coerced_to_absent_or_zero_estimate() {
    // R15-12: Only `ErrorKind::NotFound` means absent! Permission/I/O errors on `symlink_metadata`
    // or `read_dir` MUST return typed `CleanerErrorKind::PermissionOrIo` from `SafeCleaner`, defer
    // (marking `estimate_complete == false`) in dry-run, and return `Status::Failed` in live mode!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // Part A: Direct `safe_delete` and `safe_delete_aged_regular_file` on a file inside a 0o000
    // parent directory -> MUST return `Err(PermissionOrIo)`, NEVER `Ok((false, 0, "already absent"))`!
    let locked_parent = hp.cache.join("locked-parent");
    fs::create_dir_all(&locked_parent).unwrap();
    let inner_file = locked_parent.join("secret.whl");
    fs::write(&inner_file, b"LOCKED").unwrap();
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();

    let ctx_direct = make_test_ctx(&home, CleanupTier::Safe, false);
    let err1 = ctx_direct
        .cleaner
        .safe_delete(
            &inner_file,
            std::slice::from_ref(&hp.cache),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err1.kind,
        CleanerErrorKind::PermissionOrIo,
        "safe_delete on EACCES target MUST return PermissionOrIo, not 'already absent': {err1:?}"
    );
    let err2 = ctx_direct
        .cleaner
        .safe_delete_aged_regular_file(&inner_file, std::slice::from_ref(&hp.cache), 30.0, None)
        .unwrap_err();
    assert_eq!(
        err2.kind,
        CleanerErrorKind::PermissionOrIo,
        "safe_delete_aged_regular_file on EACCES target MUST return PermissionOrIo: {err2:?}"
    );
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o755)).unwrap();

    // Part B: Unreadable `~/.cache/pip` (0o000) in `task_cleanup_safe_caches_and_tmp`:
    // Dry-run -> `Status::Deferred` + `defer_reason` + `safe.estimate_complete == false`!
    // Live -> `Status::Failed`!
    let pip_dir = hp.cache.join("pip");
    fs::create_dir_all(&pip_dir).unwrap();
    fs::write(pip_dir.join("cached.whl"), b"12345").unwrap();
    fs::set_permissions(&pip_dir, fs::Permissions::from_mode(0o000)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_dry = task_cleanup_safe_caches_and_tmp(&dry_ctx);
    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_safe_caches_and_tmp(&live_ctx);
    fs::set_permissions(&pip_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "R15-12: Unreadable cache dir in dry-run MUST defer instead of reporting UpToDate 0 B: {r_dry:?}"
    );
    assert!(
        r_dry
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("cannot read")),
        "Expected unreadable dir defer_reason, got: {:?}",
        r_dry.defer_reason
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    assert!(
        !plans.get("safe").unwrap().estimate_complete,
        "Unreadable cache dir MUST set safe.estimate_complete = false!"
    );

    assert_eq!(
        r_live.status,
        Status::Failed,
        "R15-12: Unreadable cache dir in live mode MUST fail: {r_live:?}"
    );
    assert!(
        r_live
            .error
            .as_deref()
            .is_some_and(|e| e.contains("cannot read")),
        "Expected unreadable dir error in live mode, got: {:?}",
        r_live.error
    );
}

#[test]
fn test_r16_05_bounded_shebang_handles_large_non_utf8_and_unreadable_launchers() {
    // R16-05: `~/.local/bin` launcher scanning MUST NOT skip files > 4096 B or fail on non-UTF-8
    // trailing bytes after line 1, AND MUST fail closed on unreadable (`chmod 000`) launchers!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    let py_3 = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2, &py_3] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Case A: > 4096 B (6 KiB) executable script with direct shebang to `3.13.1`!
    let big_launcher = hp.local_bin.join("big-tool");
    let mut big_body = format!("#!{}/bin/python3\n", py_1.display()).into_bytes();
    big_body.extend(vec![b'#'; 6144]);
    fs::write(&big_launcher, &big_body).unwrap();
    fs::set_permissions(&big_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    // Case B: Valid shebang to `3.13.0` followed by raw non-UTF-8 binary payload (0xFF, 0xFE, 0x80)!
    let bin_launcher = hp.local_bin.join("zipapp-tool");
    let mut bin_body = format!("#!{}/bin/python3\n", py_0.display()).into_bytes();
    bin_body.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04, 0xff, 0xfe, 0x80, 0xc3, 0x28]);
    fs::write(&bin_launcher, &bin_body).unwrap();
    fs::set_permissions(&bin_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_ab = task_cleanup_versioned_tools(&ctx);
    assert_eq!(
        r_ab.status,
        Status::UpToDate,
        "Both 3.13.0 (non-UTF-8 zipapp) and 3.13.1 (>4 KiB script) must be protected: {r_ab:?}"
    );
    assert!(
        py_1.exists(),
        "R16-05 Case A: >4096 B executable launcher target 3.13.1 MUST survive!"
    );
    assert!(
        py_0.exists(),
        "R16-05 Case B: shebang + non-UTF-8 body launcher target 3.13.0 MUST survive!"
    );

    // Case C: Remove `zipapp-tool` so 3.13.0 would otherwise be prunable, then add unreadable
    // `chmod 000` launcher in `~/.local/bin` -> MUST fail closed (`Status::Deferred`) and retain 3.13.0!
    fs::remove_file(&bin_launcher).unwrap();
    let locked_launcher = hp.local_bin.join("locked-tool");
    fs::write(&locked_launcher, b"#!/bin/sh\necho locked\n").unwrap();
    fs::set_permissions(&locked_launcher, fs::Permissions::from_mode(0o000)).unwrap();

    let r_c = task_cleanup_versioned_tools(&ctx);
    fs::set_permissions(&locked_launcher, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        r_c.status,
        Status::Deferred,
        "R16-05 Case C: unreadable chmod 000 launcher MUST fail closed (Deferred): {r_c:?}"
    );
    assert!(
        r_c.defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("locked-tool")),
        "Expected unreadable launcher name in defer_reason, got: {:?}",
        r_c.defer_reason
    );
    assert!(
        py_0.exists(),
        "R16-05 Case C: unreadable launcher MUST fail closed and retain 3.13.0!"
    );
}

#[test]
fn test_r16_10_followup_rpm_rejects_mixed_rpmdb_error_and_mismatched_package_name() {
    // R16-10: Follow-up `rpm -q <nevra>` confirmed absence requires `rc == 1`, `!truncated`,
    // empty stderr, AND exact single stdout line `package <nevra> is not installed`!
    use crate::tasks::cleanup::aggressive::is_confirmed_rpm_absent;

    assert!(is_confirmed_rpm_absent(
        "kernel-6.0.0-1.fc45.x86_64",
        1,
        "package kernel-6.0.0-1.fc45.x86_64 is not installed\n",
        "",
        false
    ));
    assert!(
        !is_confirmed_rpm_absent(
            "kernel-6.0.0-1.fc45.x86_64",
            1,
            "package kernel-6.0.0-1.fc45.x86_64 is not installed\n",
            "error: rpmdb: BDB0113 Thread/process failed\n",
            false
        ),
        "Mixed absence stdout + rpmdb stderr MUST be rejected!"
    );
    assert!(
        !is_confirmed_rpm_absent(
            "kernel-6.0.0-1.fc45.x86_64",
            1,
            "package other-pkg-6.0.0-1.fc45.x86_64 is not installed\n",
            "",
            false
        ),
        "Mismatched package name MUST be rejected!"
    );
    assert!(
        !is_confirmed_rpm_absent(
            "kernel-6.0.0-1.fc45.x86_64",
            1,
            "package kernel-6.0.0-1.fc45.x86_64 is not installed\nwarning: extra diagnostic\n",
            "",
            false
        ),
        "Extra stdout diagnostic lines MUST be rejected!"
    );

    // End-to-end: fake rpm emits BOTH `"package ... is not installed"` on stdout AND rpmdb error on stderr!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let running_k = crate::sys::kernel_release();

    let fake_rpm_mixed = td.path().join("fake-rpm-mixed");
    let script_mixed = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"-q\" ] && [ \"$2\" = \"kernel-core\" ]; then\n\
           echo \"6.0.0-1.fc45.x86_64\"\n\
           echo \"99.0.0-1.fc45.x86_64\"\n\
           echo \"{running_k}\"\n\
           exit 0\n\
         fi\n\
         if [ \"$2\" = \"kernel-6.0.0-1.fc45.x86_64\" ]; then\n\
           echo \"package kernel-6.0.0-1.fc45.x86_64 is not installed\"\n\
           echo \"error: rpmdb: corrupt database\" >&2\n\
           exit 1\n\
         fi\n\
         echo \"package $2 is not installed\"; exit 1\n"
    );
    fs::write(&fake_rpm_mixed, script_mixed).unwrap();
    fs::set_permissions(&fake_rpm_mixed, fs::Permissions::from_mode(0o755)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Aggressive, true);
    let r_mixed_dry = task_cleanup_aggressive_with_rpm(&dry_ctx, &fake_rpm_mixed.to_string_lossy());
    assert_eq!(r_mixed_dry.status, Status::Deferred, "{r_mixed_dry:?}");
    let live_ctx = make_test_ctx(&home, CleanupTier::Aggressive, false);
    let r_mixed_live =
        task_cleanup_aggressive_with_rpm(&live_ctx, &fake_rpm_mixed.to_string_lossy());
    assert_eq!(r_mixed_live.status, Status::Failed, "{r_mixed_live:?}");

    // End-to-end: mismatched package name on stdout with empty stderr -> rejected!
    let fake_rpm_mismatch = td.path().join("fake-rpm-mismatch");
    let script_mismatch = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"-q\" ] && [ \"$2\" = \"kernel-core\" ]; then\n\
           echo \"6.0.0-1.fc45.x86_64\"\n\
           echo \"99.0.0-1.fc45.x86_64\"\n\
           echo \"{running_k}\"\n\
           exit 0\n\
         fi\n\
         echo \"package wrong-pkg-1.0 is not installed\"; exit 1\n"
    );
    fs::write(&fake_rpm_mismatch, script_mismatch).unwrap();
    fs::set_permissions(&fake_rpm_mismatch, fs::Permissions::from_mode(0o755)).unwrap();

    let r_mis_dry =
        task_cleanup_aggressive_with_rpm(&dry_ctx, &fake_rpm_mismatch.to_string_lossy());
    assert_eq!(r_mis_dry.status, Status::Deferred, "{r_mis_dry:?}");
    let r_mis_live =
        task_cleanup_aggressive_with_rpm(&live_ctx, &fake_rpm_mismatch.to_string_lossy());
    assert_eq!(r_mis_live.status, Status::Failed, "{r_mis_live:?}");
}

#[test]
fn test_r16_11_unreadable_browser_cache_root_never_reports_uptodate_or_complete() {
    // R16-11: Unreadable browser cache roots (`~/.cache/google-chrome`, `~/.cache/mozilla/firefox`)
    // MUST NEVER be swallowed by `.flatten()` / `is_real_dir` — dry-run MUST return
    // `Status::Deferred` + `estimate_complete == false`, live MUST return `Status::Failed`, and
    // `apparent_size_bytes_strict` MUST distinguish `NotFound` (`Ok(0)`) from `EACCES` (`Err`)!
    use crate::cleaner::apparent_size_bytes_strict;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    let gc_prof = hp.cache.join("google-chrome").join("Default").join("Cache");
    let moz_prof = hp
        .cache
        .join("mozilla")
        .join("firefox")
        .join("abc.default")
        .join("cache2");
    fs::create_dir_all(&gc_prof).unwrap();
    fs::create_dir_all(&moz_prof).unwrap();
    fs::write(gc_prof.join("data_0"), b"CHROME CACHE").unwrap();
    fs::write(moz_prof.join("entries"), b"FIREFOX CACHE").unwrap();

    let gc_root = hp.cache.join("google-chrome");
    let moz_root = hp.cache.join("mozilla").join("firefox");
    fs::set_permissions(&gc_root, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&moz_root, fs::Permissions::from_mode(0o000)).unwrap();

    // Direct strict size helper check
    assert_eq!(
        apparent_size_bytes_strict(&hp.cache.join("does-not-exist-xyz")).unwrap(),
        0
    );
    assert!(
        apparent_size_bytes_strict(&gc_root).is_err(),
        "apparent_size_bytes_strict MUST return Err on unreadable dir!"
    );

    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_dry = task_cleanup_safe_caches_and_tmp(&dry_ctx);
    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_safe_caches_and_tmp(&live_ctx);

    fs::set_permissions(&gc_root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&moz_root, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "R16-11: Unreadable browser cache roots in dry-run MUST defer, not UpToDate: {r_dry:?}"
    );
    let reason = r_dry.defer_reason.as_deref().unwrap_or("");
    assert!(
        reason.contains("google-chrome") && reason.contains("firefox"),
        "Expected both google-chrome and firefox in defer_reason, got: {reason}"
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    assert!(
        !plans.get("safe").unwrap().estimate_complete,
        "R16-11: Unreadable browser cache root MUST set safe.estimate_complete = false!"
    );

    assert_eq!(
        r_live.status,
        Status::Failed,
        "R16-11: Unreadable browser cache roots in live mode MUST fail: {r_live:?}"
    );
    let err_s = r_live.error.as_deref().unwrap_or("");
    assert!(
        err_s.contains("google-chrome") && err_s.contains("firefox"),
        "Expected both google-chrome and firefox in live error, got: {err_s}"
    );
}

#[test]
fn test_r17_03_symlinked_external_launcher_shebang_protects_uv_python_and_defers_on_unreadable() {
    // R17-03: A `~/.local/bin/<tool>` symlink pointing to an external script (outside `uv/python/`)
    // whose `#!` references an older uv Python interpreter MUST protect that interpreter from
    // pruning — and if the symlink target is unreadable, pruning MUST defer fail-closed!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    let py_3 = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2, &py_3] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // External tool script outside `uv/python/` referencing `3.13.1` in its shebang!
    let ext_dir = home.join("opt-tools");
    fs::create_dir_all(&ext_dir).unwrap();
    let ext_script = ext_dir.join("mytool.py");
    fs::write(
        &ext_script,
        format!("#!{}/bin/python3\nprint('ok')\n", py_1.display()),
    )
    .unwrap();
    fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o755)).unwrap();
    let link_bin = hp.local_bin.join("mytool");
    symlink(&ext_script, &link_bin).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r1 = task_cleanup_versioned_tools(&ctx);
    assert_eq!(r1.status, Status::Cleaned, "{r1:?}");
    assert!(!py_0.exists(), "Unreferenced 3.13.0 should be pruned");
    assert!(
        py_1.exists(),
        "R17-03: uv Python 3.13.1 referenced via symlinked external launcher MUST survive!"
    );
    assert!(py_2.exists() && py_3.exists());

    // Now recreate 3.13.0 and make external symlink target unreadable (`0o000`) -> MUST defer!
    fs::create_dir_all(py_0.join("bin")).unwrap();
    let py3_0 = py_0.join("bin").join("python3");
    fs::write(&py3_0, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&py3_0, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o000)).unwrap();

    let r2 = task_cleanup_versioned_tools(&ctx);
    fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        r2.status,
        Status::Deferred,
        "R17-03: Unreadable symlinked launcher target MUST defer pruning fail-closed: {r2:?}"
    );
    assert!(
        py_0.exists(),
        "R17-03: Unreadable symlinked launcher target MUST retain 3.13.0!"
    );
}

#[test]
fn test_r17_05_systemctl_is_active_requires_positively_established_inactive() {
    // R17-05: `classify_systemctl_is_active` MUST NEVER treat query failures (`130` cancelled,
    // `124` timeout, `127` spawn error, truncation, stderr diagnostics, empty/ambiguous stdout)
    // as inactive!
    use crate::sys::CmdOutput;
    use crate::tasks::cleanup::system::{SystemdUnitActivity, classify_systemctl_is_active};

    let mk = |code: i32, stdout: &str, stderr: &str, truncated: bool| CmdOutput {
        code,
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
        truncated,
    };

    assert_eq!(
        classify_systemctl_is_active(&mk(0, "active\n", "", false)),
        SystemdUnitActivity::Active
    );
    assert_eq!(
        classify_systemctl_is_active(&mk(3, "inactive\n", "", false)),
        SystemdUnitActivity::Inactive
    );
    assert_eq!(
        classify_systemctl_is_active(&mk(4, "inactive\n", "", false)),
        SystemdUnitActivity::Inactive
    );
    for bad in [
        mk(130, "", "cancelled", false),
        mk(124, "", "timed out", false),
        mk(127, "", "spawn /usr/bin/systemctl failed", false),
        mk(3, "inactive\n", "Failed to connect to bus\n", false),
        mk(3, "inactive\n", "", true),
        mk(3, "", "", false),
        mk(1, "inactive\n", "", false),
    ] {
        assert!(
            matches!(
                classify_systemctl_is_active(&bad),
                SystemdUnitActivity::QueryFailed(_)
            ),
            "R17-05: Query failure {bad:?} MUST NOT authorize cleanup as Inactive!"
        );
    }
}

#[test]
fn test_r17_09_unreadable_target_and_aws_v2_never_silently_become_zero_work() {
    // R17-09:
    //  (A) Unreadable Rust `Workspace/proj/target/locked` MUST return `Err` from
    //      `newest_mtime_age_days_strict`, defer (`estimate_complete == false`) in dry-run, and
    //      return `Status::Failed` in live mode!
    //  (B) Unreadable `~/.local/share/aws-cli/v2` MUST defer (`estimate_complete == false`) in
    //      dry-run and return `Status::Failed` in live mode!
    use crate::cleaner::newest_mtime_age_days_strict;
    use crate::tasks::cleanup::builds::clean_build_artifacts_and_dev_caches_with_guards;
    use crate::tasks::cleanup::task_cleanup_deep_builds_and_worktrees;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // Part A1: Unreadable subdir inside Workspace/proj/target/ tested directly with deterministic
    // non-busy process guards (immune to ambient `cargo test` parent process!).
    let proj = hp.workspace.join("rust-proj");
    let target = proj.join("target");
    let locked_sub = target.join("locked-sub");
    fs::create_dir_all(&locked_sub).unwrap();
    fs::write(proj.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    fs::write(locked_sub.join("artifact.rlib"), b"12345").unwrap();
    backdate_2020(&[&locked_sub.join("artifact.rlib"), &locked_sub, &target]);
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();

    assert!(
        newest_mtime_age_days_strict(&target).is_err(),
        "R17-09: newest_mtime_age_days_strict MUST return Err on unreadable descendant!"
    );

    let dry_deep_ctx = make_test_ctx(&home, CleanupTier::Deep, true);
    let mut d_notes = Vec::new();
    let mut d_errs = Vec::new();
    let mut d_issues = Vec::new();
    let d_reclaimed = clean_build_artifacts_and_dev_caches_with_guards(
        &dry_deep_ctx,
        &mut d_notes,
        &mut d_errs,
        &mut d_issues,
        [false; 6],
    );
    assert_eq!(d_reclaimed, 0);
    assert!(
        !d_issues.is_empty(),
        "R17-09: Unreadable Workspace target/ in dry-run MUST populate scan_issues (not silently become 0 work)!"
    );

    let live_deep_ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    let mut l_notes = Vec::new();
    let mut l_errs = Vec::new();
    let mut l_issues = Vec::new();
    let _ = clean_build_artifacts_and_dev_caches_with_guards(
        &live_deep_ctx,
        &mut l_notes,
        &mut l_errs,
        &mut l_issues,
        [false; 6],
    );
    assert!(
        !l_errs.is_empty(),
        "R17-09: Unreadable Workspace target/ in live mode MUST populate errors!"
    );
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o755)).unwrap();

    // Part A2: End-to-end `task_cleanup_deep_builds_and_worktrees` with unreadable aged scratch
    // subdir (`~/.tmp_op/locked`) -> dry-run MUST return `Status::Deferred` + `estimate_complete == false`,
    // live MUST return `Status::Failed`!
    let tmp_op_locked = hp.home.join(".tmp_op").join("locked-sub");
    fs::create_dir_all(&tmp_op_locked).unwrap();
    fs::write(tmp_op_locked.join("item.bin"), b"12345").unwrap();
    backdate_2020(&[
        &tmp_op_locked.join("item.bin"),
        &tmp_op_locked,
        &hp.home.join(".tmp_op"),
    ]);
    fs::set_permissions(&tmp_op_locked, fs::Permissions::from_mode(0o000)).unwrap();

    let r_deep_dry = task_cleanup_deep_builds_and_worktrees(&dry_deep_ctx);
    let r_deep_live = task_cleanup_deep_builds_and_worktrees(&live_deep_ctx);
    fs::set_permissions(&tmp_op_locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_deep_dry.status,
        Status::Deferred,
        "R17-09: Unreadable Deep scratch in dry-run MUST defer, not UpToDate: {r_deep_dry:?}"
    );
    let plans_deep = build_cleanup_tier_plan(&[r_deep_dry], None);
    assert!(
        !plans_deep.get("deep").unwrap().estimate_complete,
        "R17-09: Unreadable Deep scratch MUST set deep.estimate_complete = false!"
    );
    assert_eq!(
        r_deep_live.status,
        Status::Failed,
        "R17-09: Unreadable Deep scratch in live mode MUST fail: {r_deep_live:?}"
    );

    // Part B: Unreadable `~/.local/share/aws-cli/v2`
    let aws_v2 = hp.local_share.join("aws-cli").join("v2");
    fs::create_dir_all(&aws_v2).unwrap();
    fs::set_permissions(&aws_v2, fs::Permissions::from_mode(0o000)).unwrap();

    let dry_ver_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_ver_dry = task_cleanup_versioned_tools(&dry_ver_ctx);
    let live_ver_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_ver_live = task_cleanup_versioned_tools(&live_ver_ctx);
    fs::set_permissions(&aws_v2, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_ver_dry.status,
        Status::Deferred,
        "R17-09: Unreadable aws-cli/v2 in dry-run MUST defer, not UpToDate: {r_ver_dry:?}"
    );
    let plans_ver = build_cleanup_tier_plan(&[r_ver_dry], None);
    assert!(
        !plans_ver.get("safe").unwrap().estimate_complete,
        "R17-09: Unreadable aws-cli/v2 MUST set safe.estimate_complete = false!"
    );
    assert_eq!(
        r_ver_live.status,
        Status::Failed,
        "R17-09: Unreadable aws-cli/v2 in live mode MUST fail: {r_ver_live:?}"
    );
}

#[test]
fn test_r17_12_rpm_absence_parser_enforces_literal_single_line_and_empty_stderr() {
    // R17-12: Literal single-line RPM absence validation — reject trailing/leading blank lines,
    // leading/trailing spaces, and whitespace-only stderr!
    use crate::tasks::cleanup::aggressive::is_confirmed_rpm_absent;

    let nevra = "kernel-6.0.0-1.fc45.x86_64";
    assert!(is_confirmed_rpm_absent(
        nevra,
        1,
        "package kernel-6.0.0-1.fc45.x86_64 is not installed\n",
        "",
        false
    ));
    assert!(is_confirmed_rpm_absent(
        nevra,
        1,
        "package kernel-6.0.0-1.fc45.x86_64 is not installed",
        "",
        false
    ));
    assert!(
        !is_confirmed_rpm_absent(
            nevra,
            1,
            "package kernel-6.0.0-1.fc45.x86_64 is not installed\n\n",
            "",
            false
        ),
        "R17-12: Trailing blank line MUST be rejected!"
    );
    assert!(
        !is_confirmed_rpm_absent(
            nevra,
            1,
            "\npackage kernel-6.0.0-1.fc45.x86_64 is not installed\n",
            "",
            false
        ),
        "R17-12: Leading blank line MUST be rejected!"
    );
    assert!(
        !is_confirmed_rpm_absent(
            nevra,
            1,
            " package kernel-6.0.0-1.fc45.x86_64 is not installed \n",
            "",
            false
        ),
        "R17-12: Leading/trailing whitespace on stdout MUST be rejected!"
    );
    assert!(
        !is_confirmed_rpm_absent(
            nevra,
            1,
            "package kernel-6.0.0-1.fc45.x86_64 is not installed\n",
            "   \n",
            false
        ),
        "R17-12: Whitespace-only stderr MUST be rejected!"
    );
}

#[test]
fn test_r18_02_env_s_quoted_interpreter_unterminated_quote_and_dir_symlink() {
    // R18-02:
    //  (A) `#!/usr/bin/env -S "<path>/bin/python3" -u` (double- AND single-quoted) MUST tokenize
    //      POSIX shell words cleanly and protect the referenced oldest uv CPython patch!
    //  (B) Unterminated quote in `env -S` shebang MUST fail closed and defer uv Python pruning!
    //  (C) External symlink in `~/.local/bin` pointing to a DIRECTORY MUST fail closed and defer!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    let py_3 = hp.uv_python.join("cpython-3.13.3-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2, &py_3] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // (A) Quoted `env -S` absolute interpreter path protects 3.13.1 while unreferenced 3.13.0 prunes!
    let quoted_launcher = hp.local_bin.join("quoted-env-s");
    fs::write(
        &quoted_launcher,
        format!(
            "#!/usr/bin/env -S \"{}/bin/python3\" -u\nprint('ok')\n",
            py_1.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&quoted_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let single_quoted = hp.local_bin.join("single-quoted-env-s");
    fs::write(
        &single_quoted,
        format!(
            "#!/usr/bin/env --split-string='{}/bin/python3' -B\nprint('ok')\n",
            py_1.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&single_quoted, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx_a = make_test_ctx(&home, CleanupTier::Safe, false);
    let res_a = task_cleanup_versioned_tools(&ctx_a);
    assert_eq!(res_a.status, Status::Cleaned, "{res_a:?}");
    assert!(!py_0.exists(), "Unreferenced oldest 3.13.0 should prune");
    assert!(
        py_1.exists(),
        "R18-02 (A): Quoted `env -S` referenced interpreter 3.13.1 MUST be protected!"
    );
    assert!(py_2.exists() && py_3.exists());

    // Recreate 3.13.0 so pruning would occur unless deferred fail-closed!
    fs::create_dir_all(py_0.join("bin")).unwrap();
    let py3_0 = py_0.join("bin").join("python3");
    fs::write(&py3_0, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&py3_0, fs::Permissions::from_mode(0o755)).unwrap();

    // (B) Unterminated quote in `env -S` -> fail closed (Deferred) and keep 3.13.0!
    let bad_quote = hp.local_bin.join("bad-quote-env-s");
    fs::write(
        &bad_quote,
        format!(
            "#!/usr/bin/env -S \"{}/bin/python3 -u\nprint('bad')\n",
            py_0.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&bad_quote, fs::Permissions::from_mode(0o755)).unwrap();

    let ctx_b = make_test_ctx(&home, CleanupTier::Safe, false);
    let res_b = task_cleanup_versioned_tools(&ctx_b);
    assert_eq!(
        res_b.status,
        Status::Deferred,
        "R18-02 (B): Unterminated quote in `env -S` MUST fail closed & defer: {res_b:?}"
    );
    assert!(
        py_0.exists(),
        "R18-02 (B): 3.13.0 MUST survive when `env -S` quoting is malformed!"
    );
    fs::remove_file(&bad_quote).unwrap();

    // (C) External symlink in `~/.local/bin` pointing to a DIRECTORY -> fail closed (Deferred)!
    let ext_dir = home.join("ext-tool-dir");
    fs::create_dir_all(&ext_dir).unwrap();
    let dir_link = hp.local_bin.join("dir-tool-link");
    symlink(&ext_dir, &dir_link).unwrap();

    let ctx_c = make_test_ctx(&home, CleanupTier::Safe, false);
    let res_c = task_cleanup_versioned_tools(&ctx_c);
    assert_eq!(
        res_c.status,
        Status::Deferred,
        "R18-02 (C): External directory symlink in ~/.local/bin MUST fail closed & defer: {res_c:?}"
    );
    assert!(
        res_c
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("non-regular target")),
        "Expected non-regular target defer_reason, got: {:?}",
        res_c.defer_reason
    );
    assert!(
        py_0.exists(),
        "R18-02 (C): 3.13.0 MUST survive when ~/.local/bin contains an external directory symlink!"
    );
}

#[test]
fn test_r18_08_unreadable_claude_bin_cpython_layout_and_worktree_age_fail_closed() {
    // R18-08 (Astra + Neon R18-02): Zero remaining swallowed scan errors!
    //  (A) Unreadable `~/.local/bin` during `claude_bin` resolution -> dry-run Deferred
    //      (`safe.estimate_complete == false`) and live Failed (NEVER silently UpToDate!).
    //  (B) Unreadable `cpython-*/bin` (`chmod 000`) -> `has_valid_cpython_layout_strict` returns
    //      Err, deferring uv Python pruning instead of misclassifying a valid install as broken!
    //  (C) Unreadable subdirectory inside `Workspace/sigtunnel-*` -> `newest_mtime_age_days_strict`
    //      reports incomplete scan in `task_cleanup_deep_builds_and_worktrees`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // (A) Claude versions present + `~/.local/bin` chmod 0o000 -> symlink_metadata(&hp.claude_bin) EACCES!
    fs::create_dir_all(&hp.claude_versions).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();
    fs::write(hp.claude_versions.join("2.1.100"), b"old").unwrap();
    fs::write(hp.claude_versions.join("2.1.101"), b"new").unwrap();
    fs::set_permissions(&hp.local_bin, fs::Permissions::from_mode(0o000)).unwrap();

    let dry_a = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_a_dry = task_cleanup_versioned_tools(&dry_a);
    let live_a = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_a_live = task_cleanup_versioned_tools(&live_a);
    fs::set_permissions(&hp.local_bin, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_a_dry.status,
        Status::Deferred,
        "R18-08 (A): Unreadable claude_bin parent in dry-run MUST defer: {r_a_dry:?}"
    );
    let plans_a = build_cleanup_tier_plan(&[r_a_dry], None);
    assert!(!plans_a["safe"].estimate_complete);
    assert_eq!(
        r_a_live.status,
        Status::Failed,
        "R18-08 (A): Unreadable claude_bin parent in live mode MUST fail: {r_a_live:?}"
    );
    assert!(hp.claude_versions.join("2.1.100").exists());
    assert!(hp.claude_versions.join("2.1.101").exists());
    fs::remove_dir_all(&hp.claude_versions).unwrap();

    // (B) Unreadable `cpython-*/bin` (`0o000`) -> defer uv Python pruning, keep all 3 patches!
    fs::create_dir_all(&hp.uv_python).unwrap();
    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::set_permissions(py_2.join("bin"), fs::Permissions::from_mode(0o000)).unwrap();

    let dry_b = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_b_dry = task_cleanup_versioned_tools(&dry_b);
    let live_b = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_b_live = task_cleanup_versioned_tools(&live_b);
    fs::set_permissions(py_2.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_b_dry.status,
        Status::Deferred,
        "R18-08 (B): Unreadable cpython bin/ in dry-run MUST defer: {r_b_dry:?}"
    );
    let plans_b = build_cleanup_tier_plan(&[r_b_dry], None);
    assert!(!plans_b["safe"].estimate_complete);
    assert_eq!(
        r_b_live.status,
        Status::Deferred,
        "R18-08 (B): Unreadable cpython bin/ in live mode MUST defer uv pruning fail-closed: {r_b_live:?}"
    );
    assert!(
        r_b_live
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("cannot stat")),
        "Expected exact cpython stat error in defer_reason, got: {:?}",
        r_b_live.defer_reason
    );
    assert!(
        py_0.exists() && py_1.exists() && py_2.exists(),
        "R18-08 (B): All CPython patches MUST survive unreadable bin/ inspection!"
    );

    // (C) Unreadable nested dir inside `Workspace/sigtunnel-orphan` -> `deep.rs` strict age check
    //     reports incomplete scan (dry-run Deferred with deep.estimate_complete == false, live Failed)!
    let orphan_wt = hp.workspace.join("sigtunnel-orphan-r18-08");
    let locked_sub = orphan_wt.join("locked-sub");
    fs::create_dir_all(&locked_sub).unwrap();
    fs::write(locked_sub.join("secret.txt"), b"LOCKED").unwrap();
    backdate_2020(&[&locked_sub, &orphan_wt]);
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();

    let dry_c = make_test_ctx(&home, CleanupTier::Deep, true);
    let r_c_dry = task_cleanup_deep_builds_and_worktrees(&dry_c);
    let live_c = make_test_ctx(&home, CleanupTier::Deep, false);
    let r_c_live = task_cleanup_deep_builds_and_worktrees(&live_c);
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_c_dry.status,
        Status::Deferred,
        "R18-08 (C): Unreadable orphan worktree subtree in dry-run MUST defer: {r_c_dry:?}"
    );
    let plans_c = build_cleanup_tier_plan(&[r_c_dry], None);
    assert!(!plans_c["deep"].estimate_complete);
    assert_eq!(
        r_c_live.status,
        Status::Failed,
        "R18-08 (C): Unreadable orphan worktree subtree in live mode MUST fail: {r_c_live:?}"
    );
}

#[test]
fn test_r19_01_env_s_variable_expansion_shebang_defers_uv_pruning() {
    // R19-01: `#!/usr/bin/env -S "${HOME}/.local/share/uv/python/.../bin/python3" -u` (and any
    // dynamic `$VAR`/`${VAR}`/backtick expansion in `env -S` outside single quotes) MUST fail
    // closed and defer uv Python pruning so the referenced oldest patch is NEVER deleted!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let launcher = hp.local_bin.join("env-s-home-var");
    fs::write(
        &launcher,
        "#!/usr/bin/env -S \"${HOME}/.local/share/uv/python/cpython-3.13.0-linux-x86_64-gnu/bin/python3\" -u\nprint('hi')\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_dry = task_cleanup_versioned_tools(&dry_ctx);
    assert_eq!(
        r_dry.status,
        Status::Deferred,
        "R19-01: Dynamic `${{HOME}}` inside env -S MUST defer in dry-run: {r_dry:?}"
    );
    let plans = build_cleanup_tier_plan(&[r_dry], None);
    assert!(!plans["safe"].estimate_complete);

    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_versioned_tools(&live_ctx);
    assert_eq!(
        r_live.status,
        Status::Deferred,
        "R19-01: Dynamic `${{HOME}}` inside env -S MUST defer in live mode: {r_live:?}"
    );
    assert!(
        r_live
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("dynamic variable/command expansion")),
        "Expected dynamic expansion defer_reason, got: {:?}",
        r_live.defer_reason
    );
    assert!(
        py_0.exists(),
        "R19-01: Oldest uv CPython patch 3.13.0 MUST survive dynamic `${{HOME}}` env -S shebang!"
    );
    assert!(py_1.exists() && py_2.exists());
}

#[test]
fn test_r19_08_unreadable_external_dir_symlink_in_workspace_defers_uv_pruning() {
    // R19-08: A non-venv-named symlink in `Workspace` (e.g. `my-project`) whose target cannot be
    // inspected due to EACCES (unreadable parent/external dir that could conceal a virtualenv!)
    // MUST fail closed and defer uv Python pruning rather than silently returning `false`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.workspace).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let locked_parent = home.join("locked-external");
    let ext_project = locked_parent.join("secret-proj");
    fs::create_dir_all(ext_project.join(".venv")).unwrap();
    fs::write(
        ext_project.join(".venv").join("pyvenv.cfg"),
        format!("home = {}/bin\n", py_0.display()),
    )
    .unwrap();
    let non_venv_link = hp.workspace.join("my-project");
    symlink(&ext_project, &non_venv_link).unwrap();
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o000)).unwrap();

    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_versioned_tools(&live_ctx);
    fs::set_permissions(&locked_parent, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        r_live.status,
        Status::Deferred,
        "R19-08: Unreadable external dir symlink `my-project` MUST defer uv pruning: {r_live:?}"
    );
    assert!(
        r_live
            .defer_reason
            .as_deref()
            .is_some_and(|s| s.contains("cannot inspect symlink target")),
        "Expected symlink-target metadata error in defer_reason, got: {:?}",
        r_live.defer_reason
    );
    assert!(
        py_0.exists(),
        "R19-08: Oldest patch 3.13.0 MUST survive unreadable external workspace symlink!"
    );
}

#[test]
fn test_r19_12_noop_git_worktree_and_uv_cache_prune_return_up_to_date_and_skip_sync() {
    // R19-12: Confirmed mutation MUST be tracked separately from exit-0!
    //  (A) Unit checks on `uv_cache_prune_did_mutate` & `git_worktree_prune_did_mutate`
    //  (B) Live `task_cleanup_safe_caches_and_tmp` with a clean primary Git repo (zero stale
    //      worktrees) + fake `uv` printing `"No unused entries found"` returns `Status::UpToDate`
    //      and `should_sync_after_run == false`!
    //  (C) When a genuine stale worktree IS pruned (`git worktree prune --verbose` emits output),
    //      `task_cleanup_safe_caches_and_tmp` returns `Status::Cleaned` and `should_sync_after_run == true`!
    use crate::should_sync_after_run;
    use crate::tasks::cleanup::caches::{git_worktree_prune_did_mutate, uv_cache_prune_did_mutate};

    assert!(!uv_cache_prune_did_mutate("", ""));
    assert!(!uv_cache_prune_did_mutate("", "No unused entries found\n"));
    assert!(!uv_cache_prune_did_mutate("Removed 0 files\n", ""));
    assert!(uv_cache_prune_did_mutate(
        "",
        "Removed 4 files (12.3 MiB)\n"
    ));
    assert!(!git_worktree_prune_did_mutate("", ""));
    assert!(git_worktree_prune_did_mutate(
        "",
        "Removing worktrees/wt1: gitdir file points to non-existent location\n"
    ));

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.local_bin).unwrap();
    fs::create_dir_all(&hp.sigtunnel).unwrap();

    // Fake `uv` returning exit 0 with `"No unused entries found"`
    let fake_uv = hp.local_bin.join("uv");
    fs::write(
        &fake_uv,
        "#!/bin/sh\necho 'No unused entries found' >&2\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();

    // Real clean primary git repo under `Workspace/sigtunnel/repo-a` with valid HTTPS `origin`
    let repo = hp.sigtunnel.join("repo-a");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/sigtunnel/repo-a.git",
        ],
    );
    fs::write(repo.join("README.md"), b"ok\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);

    // (B) No-op live cleanup -> Status::UpToDate & should_sync_after_run == false!
    let mut ctx_noop = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_noop.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", hp.local_bin.display()),
    );
    assert_eq!(ctx_noop.primary_git_repos().len(), 1);
    let r_noop = task_cleanup_safe_caches_and_tmp(&ctx_noop);
    assert_eq!(
        r_noop.status,
        Status::UpToDate,
        "R19-12: No-op git worktree prune + no-op uv cache prune MUST return Status::UpToDate: {r_noop:?}"
    );
    assert!(
        !should_sync_after_run(false, &[r_noop]),
        "R19-12: No-op prune run MUST NOT trigger global sync()!"
    );

    // (C) Create a genuine stale worktree entry, delete its checkout dir, run live cleanup ->
    //     `git worktree prune --verbose` emits `"Removing worktrees/..."` -> Status::Cleaned + sync!
    let wt_dir = td.path().join("stale-wt-checkout");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "stale-wt",
            wt_dir.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&wt_dir).unwrap();

    let mut ctx_mut = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_mut.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", hp.local_bin.display()),
    );
    let r_mut = task_cleanup_safe_caches_and_tmp(&ctx_mut);
    assert_eq!(
        r_mut.status,
        Status::Cleaned,
        "R19-12: Confirmed stale worktree prune MUST return Status::Cleaned: {r_mut:?}"
    );
    assert!(
        should_sync_after_run(false, &[r_mut]),
        "R19-12: Confirmed worktree prune mutation MUST trigger post-run sync()!"
    );
}

#[test]
fn test_r20_01_env_s_path_assignment_and_resolution_altering_options_protect_oldest_patch() {
    // R20-01:
    //  (A) `#!/usr/bin/env -S PATH=<uv_3.13.0_bin> python3 -u` MUST resolve bare `python3` against
    //      the explicit `PATH=` override and protect the referenced oldest patch (`3.13.0`) in BOTH
    //      dry-run AND live mode!
    //  (B) Resolution-altering `env` options (`-i`, `-u`, `-C`, `UV_PYTHON=`, relative `PATH=`) MUST
    //      fail closed and defer uv Python pruning!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // (A) Explicit `PATH=<uv_3.13.0_bin>` resolves bare `python3` -> protects 3.13.0 in dry-run & live!
    let path_launcher = hp.local_bin.join("env-s-path-override");
    fs::write(
        &path_launcher,
        format!(
            "#!/usr/bin/env -S PATH={}/bin python3 -u\nprint('ok')\n",
            py_0.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Safe, true);
    let r_dry = task_cleanup_versioned_tools(&dry_ctx);
    assert_eq!(
        r_dry.status,
        Status::UpToDate,
        "R20-01 (A): Dry-run MUST see oldest 3.13.0 protected via env -S PATH=: {r_dry:?}"
    );
    assert_eq!(r_dry.estimated_reclaim_bytes, 0);

    let live_ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let r_live = task_cleanup_versioned_tools(&live_ctx);
    assert_eq!(
        r_live.status,
        Status::UpToDate,
        "R20-01 (A): Live run MUST preserve oldest 3.13.0 referenced via env -S PATH=: {r_live:?}"
    );
    assert!(
        py_0.exists(),
        "R20-01 (A): Oldest patch 3.13.0 MUST survive `env -S PATH=<3.13.0/bin> python3`!"
    );
    assert!(py_1.exists() && py_2.exists());
    fs::remove_file(&path_launcher).unwrap();

    // (B) Resolution-altering `-i` / `UV_PYTHON=` / relative `PATH=.:...` MUST fail closed & defer!
    for (name, shebang) in [
        ("env-s-ignore-env", "#!/usr/bin/env -S -i python3\n"),
        (
            "env-s-uv-python",
            "#!/usr/bin/env -S UV_PYTHON=3.13.0 uv run python\n",
        ),
        (
            "env-s-relative-path",
            "#!/usr/bin/env -S PATH=.:/usr/bin python3\n",
        ),
    ] {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R20-01 (B): {name} MUST fail closed and defer uv pruning: {res:?}"
        );
        assert!(
            py_0.exists(),
            "R20-01 (B): 3.13.0 MUST survive when {name} defers pruning!"
        );
        fs::remove_file(&lp).unwrap();
    }
}

#[test]
fn test_r20_08_upstream_multiline_uv_cache_prune_noop_missing_and_removal() {
    // R20-08 (Astra + Neon R20-01): Upstream Astral `uv cache prune` multi-line output classification:
    //  (A) Multi-line no-op (`Pruning cache at: ...\nNo unused entries found\n`) -> UpToDate, 0 syncs!
    //  (B) Missing cache (`No cache found at: ...\n`) -> UpToDate, 0 syncs!
    //  (C) Positive removal (`Pruning cache at: ...\nRemoved 42 files (12.3 MiB)\n`) -> Cleaned, sync!
    use crate::should_sync_after_run;
    use crate::tasks::cleanup::caches::uv_cache_prune_did_mutate;

    assert!(!uv_cache_prune_did_mutate(
        "",
        "Pruning cache at: /home/daniel/.cache/uv\nNo unused entries found\n"
    ));
    assert!(!uv_cache_prune_did_mutate(
        "",
        "No cache found at: /home/daniel/.cache/uv\n"
    ));
    assert!(uv_cache_prune_did_mutate(
        "",
        "Pruning cache at: /home/daniel/.cache/uv\nRemoved 42 files (12.3 MiB)\n"
    ));

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.local_bin).unwrap();
    let fake_uv = hp.local_bin.join("uv");

    // (A) Multi-line no-op end-to-end
    fs::write(
        &fake_uv,
        "#!/bin/sh\nprintf 'Pruning cache at: /tmp/uv-cache\\nNo unused entries found\\n' >&2\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();
    let mut ctx_a = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_a.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", hp.local_bin.display()),
    );
    let res_a = task_cleanup_safe_caches_and_tmp(&ctx_a);
    assert_eq!(res_a.status, Status::UpToDate, "R20-08 (A): {res_a:?}");
    assert!(!should_sync_after_run(false, &[res_a]));

    // (B) Missing cache end-to-end
    fs::write(
        &fake_uv,
        "#!/bin/sh\nprintf 'No cache found at: /tmp/uv-cache\\n' >&2\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();
    let mut ctx_b = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_b.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", hp.local_bin.display()),
    );
    let res_b = task_cleanup_safe_caches_and_tmp(&ctx_b);
    assert_eq!(res_b.status, Status::UpToDate, "R20-08 (B): {res_b:?}");
    assert!(!should_sync_after_run(false, &[res_b]));

    // (C) Positive removal end-to-end
    fs::write(
        &fake_uv,
        "#!/bin/sh\nprintf 'Pruning cache at: /tmp/uv-cache\\nRemoved 42 files (12.3 MiB)\\n' >&2\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();
    let mut ctx_c = make_test_ctx(&home, CleanupTier::Safe, false);
    ctx_c.env.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", hp.local_bin.display()),
    );
    let res_c = task_cleanup_safe_caches_and_tmp(&ctx_c);
    assert_eq!(res_c.status, Status::Cleaned, "R20-08 (C): {res_c:?}");
    assert!(should_sync_after_run(false, &[res_c]));
}

#[test]
fn test_r21_01_env_s_all_six_bypasses_and_inherited_path_chain() {
    // R21-01: Covers ALL 6 forms in BOTH dry-run AND live 3-patch fixtures:
    //  1. `#!/usr/bin/env -S -i UV_PYTHON=3.13.0 /usr/bin/uv run python` (no `-i` shadowing!)
    //  2. `#!/usr/bin/env -S --chdir=/tmp /usr/bin/uv run python` & `-S -C/tmp /usr/bin/uv run python`
    //  3. `#!/usr/bin/env -S PATH=<uv_bin> -a /usr/bin/fake python3` & `-S -P <uv_bin> python3`
    //  4. `#!/usr/bin/env -iS python3`
    //  5. Recursive inherited `PATH=` wrapper chain (`~/.local/bin/tool` -> `/opt/shims/pyshim` -> oldest `python3`)
    //  6. GNU `env -S` `PATH=<oldest_bin>\_python3` (plus `\c` / unrecognized escape fail-closed)
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    // Forms 1-4 + unrecognized `\c` / `\q` escapes: MUST fail closed (Deferred) in dry-run & live!
    let fail_closed_cases = vec![
        (
            "case1-i-uv-python",
            "#!/usr/bin/env -S -i UV_PYTHON=3.13.0 /usr/bin/uv run python\n".to_string(),
        ),
        (
            "case2a-chdir-eq",
            "#!/usr/bin/env -S --chdir=/tmp /usr/bin/uv run python\n".to_string(),
        ),
        (
            "case2b-short-C-inline",
            "#!/usr/bin/env -S -C/tmp /usr/bin/uv run python\n".to_string(),
        ),
        (
            "case3a-argv0-flag",
            format!(
                "#!/usr/bin/env -S PATH={} -a /usr/bin/fake python3\n",
                py0_bin.display()
            ),
        ),
        (
            "case3b-altpath-P",
            format!("#!/usr/bin/env -S -P {} python3\n", py0_bin.display()),
        ),
        (
            "case4-bundled-iS",
            "#!/usr/bin/env -iS python3\n".to_string(),
        ),
        (
            "case6b-gnu-backslash-c",
            format!("#!/usr/bin/env -S PATH={}\\cpython3\n", py0_bin.display()),
        ),
    ];
    for (name, shebang) in &fail_closed_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();

        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R21-01 ({name}, dry={dry}): MUST fail closed and defer uv pruning: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R21-01 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }

    // Form 5: Recursive inherited `PATH=` wrapper chain:
    //   `~/.local/bin/tool` -> `opt-shims/pyshim` (`#!/usr/bin/env python3`) -> `py_0/bin/python3`
    let opt_shims = home.join("opt-shims");
    fs::create_dir_all(&opt_shims).unwrap();
    let pyshim = opt_shims.join("pyshim");
    fs::write(&pyshim, "#!/usr/bin/env python3\nprint('shim')\n").unwrap();
    fs::set_permissions(&pyshim, fs::Permissions::from_mode(0o755)).unwrap();

    let tool = hp.local_bin.join("case5-wrapper-chain");
    fs::write(
        &tool,
        format!(
            "#!/usr/bin/env -S PATH={}:{} pyshim\nprint('tool')\n",
            opt_shims.display(),
            py0_bin.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R21-01 (Form 5, dry={dry}): Inherited PATH wrapper chain MUST resolve & protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&tool).unwrap();

    // Form 6: GNU `env -S` unquoted `\_` argument separator (`PATH=<py0_bin>\_python3`)
    let sep_tool = hp.local_bin.join("case6-gnu-underscore-sep");
    fs::write(
        &sep_tool,
        format!(
            "#!/usr/bin/env -S PATH={}\\_python3\nprint('sep')\n",
            py0_bin.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&sep_tool, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R21-01 (Form 6, dry={dry}): GNU `\\_` separator MUST resolve & protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
}

#[test]
fn test_r21_03_uv_cache_prune_precise_positive_count_and_informational_filtering() {
    // R21-03:
    //  1. `Removed 0` / `Removed 0 files` -> `false` -> `Status::UpToDate`, `should_sync == false`
    //  2. `Pruning cache at: /tmp/already clean/uv\nRemoved 1 file (12.3 MiB)\n` -> `true` -> `Cleaned` + sync!
    //  3. `warning: already clean\nRemoved 1 directory\n` -> `true` -> `Cleaned` + sync!
    use crate::should_sync_after_run;
    use crate::tasks::cleanup::caches::uv_cache_prune_did_mutate;

    assert!(!uv_cache_prune_did_mutate("", "Removed 0\n"));
    assert!(!uv_cache_prune_did_mutate("", "Removed 0 files\n"));
    assert!(uv_cache_prune_did_mutate(
        "",
        "Pruning cache at: /tmp/already clean/uv\nRemoved 1 file (12.3 MiB)\n"
    ));
    assert!(uv_cache_prune_did_mutate(
        "",
        "warning: already clean\nRemoved 1 directory\n"
    ));

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.local_bin).unwrap();
    let fake_uv = hp.local_bin.join("uv");

    for (label, stderr_body, expect_cleaned, expect_sync) in [
        ("removed-zero", "Removed 0\\n", false, false),
        (
            "already-clean-path",
            "Pruning cache at: /tmp/already clean/uv\\nRemoved 1 file (12.3 MiB)\\n",
            true,
            true,
        ),
        (
            "warning-already-clean",
            "warning: already clean\\nRemoved 1 directory\\n",
            true,
            true,
        ),
    ] {
        fs::write(
            &fake_uv,
            format!("#!/bin/sh\nprintf '{stderr_body}' >&2\nexit 0\n"),
        )
        .unwrap();
        fs::set_permissions(&fake_uv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut ctx = make_test_ctx(&home, CleanupTier::Safe, false);
        ctx.env.insert(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", hp.local_bin.display()),
        );
        let res = task_cleanup_safe_caches_and_tmp(&ctx);
        let want_status = if expect_cleaned {
            Status::Cleaned
        } else {
            Status::UpToDate
        };
        assert_eq!(
            res.status, want_status,
            "R21-03 ({label}): unexpected status: {res:?}"
        );
        assert_eq!(
            should_sync_after_run(false, &[res]),
            expect_sync,
            "R21-03 ({label}): unexpected should_sync_after_run"
        );
    }
}

#[test]
fn test_r22_01_r22_02_env_post_dashdash_legacy_dash_and_recursive_abs_launcher() {
    // R22-01 + R22-02: Covers ALL 5 forms (plus direct shebang wrapper) in BOTH dry-run AND live
    // 3-patch fixtures:
    //  1. `#!/usr/bin/env -S -- UV_PYTHON=3.13.0 /usr/bin/uv run python` -> Deferred!
    //  2. `#!/usr/bin/env -S -- - python3` -> Deferred!
    //  3. `#!/usr/bin/env -S PATH=<py0_bin> /opt/shims/pyshim` AND
    //     `#!/usr/bin/env -S PATH=<alias_bin> /opt/shims/pyshim` -> protects oldest 3.13.0!
    //  4. `#!/usr/bin/env -S PATH=<py0_bin> /usr/bin/env python3` -> Deferred!
    //  5. `#!/usr/bin/env -S PATH=.:/usr/bin /opt/shims/pyshim` -> Deferred!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    let opt_shims = home.join("opt-shims");
    fs::create_dir_all(&opt_shims).unwrap();
    let pyshim = opt_shims.join("pyshim");
    fs::write(&pyshim, "#!/usr/bin/env python3\nprint('shim')\n").unwrap();
    fs::set_permissions(&pyshim, fs::Permissions::from_mode(0o755)).unwrap();

    let alias_bin = home.join("opt-alias-bin");
    fs::create_dir_all(&alias_bin).unwrap();
    symlink(py0_bin.join("python3"), alias_bin.join("python3")).unwrap();

    // Forms 1, 2, 4, 5: MUST fail closed (Deferred) in BOTH dry-run AND live!
    let fail_closed_cases = vec![
        (
            "r22-form1-post-dashdash-uv-python",
            "#!/usr/bin/env -S -- UV_PYTHON=3.13.0 /usr/bin/uv run python\n".to_string(),
        ),
        (
            "r22-form2-post-dashdash-legacy-dash",
            "#!/usr/bin/env -S -- - python3\n".to_string(),
        ),
        (
            "r22-form4-nested-env-under-path",
            format!(
                "#!/usr/bin/env -S PATH={} /usr/bin/env python3\n",
                py0_bin.display()
            ),
        ),
        (
            "r22-form5-relative-path-with-abs-shim",
            format!("#!/usr/bin/env -S PATH=.:/usr/bin {}\n", pyshim.display()),
        ),
    ];
    for (name, shebang) in &fail_closed_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R22 ({name}, dry={dry}): MUST fail closed and defer uv pruning: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R22 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }

    // Form 3a & 3b: Absolute external wrapper under explicit `PATH=<py0_bin>` AND `PATH=<alias_bin>`
    // MUST recursively inspect `/opt/shims/pyshim` with inherited `PATH`, resolving & protecting `3.13.0`!
    for (name, path_dir) in [
        ("r22-form3a-abs-shim-direct-path", &py0_bin),
        ("r22-form3b-abs-shim-alias-path", &alias_bin),
    ] {
        let lp = hp.local_bin.join(name);
        fs::write(
            &lp,
            format!(
                "#!/usr/bin/env -S PATH={} {}\n",
                path_dir.display(),
                pyshim.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R22 ({name}, dry={dry}): Absolute wrapper with PATH= MUST resolve & protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }

    // Direct non-`env` shebang wrapper `#!/opt/shims/direct-shim` -> `#!/usr/bin/env -S "<py0_bin>/python3"`
    let direct_shim = opt_shims.join("direct-shim");
    fs::write(
        &direct_shim,
        format!("#!/usr/bin/env -S \"{}/python3\" -u\n", py0_bin.display()),
    )
    .unwrap();
    fs::set_permissions(&direct_shim, fs::Permissions::from_mode(0o755)).unwrap();
    let direct_tool = hp.local_bin.join("r22-direct-shebang-wrapper");
    fs::write(&direct_tool, format!("#!{}\n", direct_shim.display())).unwrap();
    fs::set_permissions(&direct_tool, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R22 (direct-wrapper, dry={dry}): Direct shebang wrapper MUST protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
}

#[test]
fn test_r23_01_r23_02_nested_env_variants_non_utf8_shebang_and_flag_eq_uv_path() {
    // R23-01 (Astra + Neon): Unconditional fail-closed on bare, unoverridden, and symlinked nested
    //                        `env` shebangs!
    // R23-02 (Astra): Strict UTF-8 check on shebang line 1 ONLY — non-UTF-8 `0xff` external symlink
    //                 fails closed & defers instead of mangling into U+FFFD!
    // R23-02 (Neon): Trailing `--python=<uv_py_path>` flags in BOTH `env -S` and direct shebangs
    //                extract and protect the referenced CPython patch!
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    let shims = home.join("shims");
    fs::create_dir_all(&shims).unwrap();
    let alias_bin = home.join("alias-bin");
    fs::create_dir_all(&alias_bin).unwrap();
    symlink(py0_bin.join("python3"), alias_bin.join("python3")).unwrap();

    let env_link = shims.join("env-link");
    symlink("/usr/bin/env", &env_link).unwrap();

    // --- R23-01: ALL 4 nested/symlinked `env` forms MUST defer in dry-run & live ---
    let nested_env_cases = vec![
        (
            "r23-1-bare-env-with-path",
            format!(
                "#!/usr/bin/env -S PATH={}:/usr/bin env python3\n",
                alias_bin.display()
            ),
        ),
        (
            "r23-2a-abs-env-without-outer-path",
            format!(
                "#!/usr/bin/env -S /usr/bin/env PATH={} python3\n",
                py0_bin.display()
            ),
        ),
        (
            "r23-2b-bare-env-without-outer-path",
            format!("#!/usr/bin/env -S env PATH={} python3\n", py0_bin.display()),
        ),
        (
            "r23-3-nested-env-uv-python",
            "#!/usr/bin/env -S /usr/bin/env UV_PYTHON=3.13.0 /usr/bin/uv run python\n".to_string(),
        ),
        (
            "r23-4a-nested-symlink-env",
            format!(
                "#!/usr/bin/env -S PATH={} {} python3\n",
                alias_bin.display(),
                env_link.display()
            ),
        ),
        (
            "r23-4b-direct-symlink-env",
            format!(
                "#!{} -S PATH={} python3\n",
                env_link.display(),
                alias_bin.display()
            ),
        ),
    ];
    for (name, shebang) in &nested_env_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R23-01 ({name}, dry={dry}): MUST fail closed and defer uv pruning: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R23-01 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }

    // --- R23-02 (Astra): Non-UTF-8 `0xff` byte on shebang line 1 MUST defer & keep 3.13.0 ---
    let non_utf8_link = shims.join(OsStr::from_bytes(b"py\xfflink"));
    symlink(py0_bin.join("python3"), &non_utf8_link).unwrap();
    let non_utf8_launcher = hp.local_bin.join("r23-non-utf8-shebang");
    let mut raw_script = b"#!".to_vec();
    raw_script.extend_from_slice(non_utf8_link.as_os_str().as_bytes());
    raw_script.extend_from_slice(b"\nprint('ok')\n");
    fs::write(&non_utf8_launcher, &raw_script).unwrap();
    fs::set_permissions(&non_utf8_launcher, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R23-02 (dry={dry}): Non-UTF-8 shebang line 1 MUST fail closed & defer: {res:?}"
        );
        assert!(
            res.defer_reason
                .as_deref()
                .is_some_and(|s| s.contains("non-UTF-8")),
            "R23-02: Expected non-UTF-8 line-1 defer_reason, got: {:?}",
            res.defer_reason
        );
        assert!(
            py_0.exists(),
            "R23-02 (dry={dry}): Oldest patch 3.13.0 MUST survive non-UTF-8 shebang symlink!"
        );
    }
    fs::remove_file(&non_utf8_launcher).unwrap();

    // --- Neon R23-02: Trailing `--python=<py0_bin|alias_bin>/python3` protects 3.13.0 ---
    let flag_eq_cases = vec![
        (
            "r23-neon-env-s-flag-eq",
            format!(
                "#!/usr/bin/env -S /usr/bin/uv run --python={}/python3\n",
                py0_bin.display()
            ),
        ),
        (
            "r23-neon-direct-flag-eq",
            format!("#!/usr/bin/uv run --python={}/python3\n", py0_bin.display()),
        ),
        (
            "r23-neon-env-s-flag-eq-alias",
            format!(
                "#!/usr/bin/env -S /usr/bin/uv run --python={}/python3\n",
                alias_bin.display()
            ),
        ),
        (
            "r23-neon-direct-flag-eq-alias",
            format!(
                "#!/usr/bin/uv run --python={}/python3\n",
                alias_bin.display()
            ),
        ),
    ];
    for (name, shebang) in &flag_eq_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "Neon R23-02 ({name}, dry={dry}): `--python=<py0>` MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }
}

#[test]
fn test_r24_01_inherited_path_env_alias_and_wrapper_protection() {
    // R24-01 (Astra P1): Inherited `ctx.path_var()` directories MUST be searched in `execvp(3)`
    // order for bare `env` commands so:
    //  (A) External `env-link -> /usr/bin/env` on inherited PATH defers uv Python pruning!
    //  (B) External `#!` script wrapper on inherited PATH is recursively scanned & protects 3.13.0!
    //  (C) Relative/empty inherited PATH entry fails closed when resolving a bare `env` command!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    let ext_bin = home.join("ext-path-bin");
    fs::create_dir_all(&ext_bin).unwrap();
    let alias_bin = home.join("alias-bin");
    fs::create_dir_all(&alias_bin).unwrap();
    symlink(py0_bin.join("python3"), alias_bin.join("python3")).unwrap();

    // (A) `ext-path-bin/env-link -> /usr/bin/env` on inherited PATH
    symlink("/usr/bin/env", ext_bin.join("env-link")).unwrap();
    let launcher_a = hp.local_bin.join("r24-01-env-alias");
    fs::write(
        &launcher_a,
        format!(
            "#!/usr/bin/env -S env-link PATH={} python3\n",
            alias_bin.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher_a, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let mut ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let raw_p = format!("{}:/usr/bin:/bin", ext_bin.display());
        ctx.env.insert("PATH".to_string(), raw_p.clone());
        ctx.set_raw_inherited_path(crate::ctx::InheritedPath::Present(raw_p));
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R24-01 (A, dry={dry}): Inherited PATH `env-link` MUST fail closed & defer: {res:?}"
        );
        assert!(
            py_0.exists(),
            "R24-01 (A, dry={dry}): Oldest patch 3.13.0 MUST survive inherited PATH env alias!"
        );
    }
    fs::remove_file(&launcher_a).unwrap();

    // (B) External `#!` wrapper `ext-path-bin/pyshim` on inherited PATH protects 3.13.0!
    let pyshim = ext_bin.join("pyshim");
    fs::write(
        &pyshim,
        format!("#!/usr/bin/env -S PATH={} python3\n", py0_bin.display()),
    )
    .unwrap();
    fs::set_permissions(&pyshim, fs::Permissions::from_mode(0o755)).unwrap();
    let launcher_b = hp.local_bin.join("r24-01-ext-wrapper");
    fs::write(&launcher_b, "#!/usr/bin/env pyshim\n").unwrap();
    fs::set_permissions(&launcher_b, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let mut ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let raw_p = format!("{}:/usr/bin:/bin", ext_bin.display());
        ctx.env.insert("PATH".to_string(), raw_p.clone());
        ctx.set_raw_inherited_path(crate::ctx::InheritedPath::Present(raw_p));
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R24-01 (B, dry={dry}): Inherited PATH wrapper `pyshim` MUST protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&launcher_b).unwrap();

    // (C) Relative entry `.` in inherited PATH fails closed when resolving bare `env` command!
    let launcher_c = hp.local_bin.join("r24-01-rel-path");
    fs::write(&launcher_c, "#!/usr/bin/env python3\n").unwrap();
    fs::set_permissions(&launcher_c, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let mut ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        ctx.env
            .insert("PATH".to_string(), ".:/usr/bin:/bin".to_string());
        ctx.set_raw_inherited_path(crate::ctx::InheritedPath::Present(
            ".:/usr/bin:/bin".to_string(),
        ));
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R24-01 (C, dry={dry}): Relative inherited PATH MUST fail closed & defer: {res:?}"
        );
        assert!(py_0.exists());
    }
    fs::remove_file(&launcher_c).unwrap();
}

#[test]
fn test_r24_02_r24_03_uv_root_env_symlink_rejection_and_spaced_direct_shebang_arg() {
    // R24-02 (Astra P1): `<uv_python>/env-link -> /usr/bin/env` MUST canonicalize FIRST and fail
    //                    closed in BOTH direct AND nested `env -S` shebangs (never bypassed by
    //                    lexical `starts_with(uv_py_real)`!).
    // R24-03 (Astra P2): Direct shebang `#!<shims>/launcher --python=<dir with spaces>/python3`
    //                    inspects the complete trimmed `argv[1]` (preserving spaces!) and protects
    //                    the referenced oldest CPython patch!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    let alias_bin = home.join("alias-bin");
    fs::create_dir_all(&alias_bin).unwrap();
    symlink(py0_bin.join("python3"), alias_bin.join("python3")).unwrap();

    // Place `env-link -> /usr/bin/env` DIRECTLY inside `<uv_python>`!
    let uv_env_link = hp.uv_python.join("env-link");
    symlink("/usr/bin/env", &uv_env_link).unwrap();

    let r24_02_cases = vec![
        (
            "r24-02-direct-uv-env-link",
            format!(
                "#!{} -S PATH={} python3\n",
                uv_env_link.display(),
                alias_bin.display()
            ),
        ),
        (
            "r24-02-nested-uv-env-link",
            format!(
                "#!/usr/bin/env -S {} PATH={} python3\n",
                uv_env_link.display(),
                alias_bin.display()
            ),
        ),
    ];
    for (name, shebang) in &r24_02_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R24-02 ({name}, dry={dry}): `<uv_python>/env-link` MUST fail closed & defer: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R24-02 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }
    fs::remove_file(&uv_env_link).unwrap();

    // R24-03: Direct shebang `--python=<dir with spaces>/python3` (unquoted AND quoted)
    let shims = home.join("shims");
    fs::create_dir_all(&shims).unwrap();
    let custom_launcher = shims.join("launcher");
    fs::write(&custom_launcher, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&custom_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let spaced_dir = home.join("My Tools");
    fs::create_dir_all(&spaced_dir).unwrap();
    let spaced_py = spaced_dir.join("python3");
    symlink(py0_bin.join("python3"), &spaced_py).unwrap();

    let r24_03_cases = vec![
        (
            "r24-03-spaced-unquoted",
            format!(
                "#!{} --python={}\n",
                custom_launcher.display(),
                spaced_py.display()
            ),
        ),
        (
            "r24-03-spaced-quoted",
            format!(
                "#!{} --python=\"{}\"\n",
                custom_launcher.display(),
                spaced_py.display()
            ),
        ),
    ];
    for (name, shebang) in &r24_03_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R24-03 ({name}, dry={dry}): Spaced direct shebang `--python=` MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }
}

#[test]
fn test_r25_01_r25_02_r25_03_raw_inherited_path_canonical_env_dispatch_and_spaced_env_arg() {
    // R25-01 (Astra P1): Production `build_canonical_env_from_raw()` prepends `/usr/bin` and strips
    //                    empty entries — `RunContext` MUST preserve the raw unnormalized inherited
    //                    `PATH` so:
    //                    (A) `<shim_dir>:/usr/bin` still finds `<shim_dir>/python3 -> py0` BEFORE
    //                        `/usr/bin/python3` and protects 3.13.0!
    //                    (B) `":/usr/bin"` (empty leading component) still fails closed & defers!
    // R25-02 (Astra P1): `#!<shims>/env -v` where `<shims>/env -> <py0_bin>/python3` canonicalizes
    //                    FIRST so it takes the direct-interpreter path and protects 3.13.0!
    // R25-03 (Astra P2): `#!/usr/bin/env <dir with spaces>/python3` (no `-S`) treats the ENTIRE
    //                    trimmed argument as one argv[1] path and protects 3.13.0!
    use crate::ctx::InheritedPath;
    use crate::tests::make_test_ctx_from_raw_path;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    // --- R25-01 (A): Production canonicalization prepends `/usr/bin`, but raw inherited PATH
    //     has `<shim_dir>` FIRST! ---
    let shim_dir = home.join("python-shims");
    fs::create_dir_all(&shim_dir).unwrap();
    symlink(py0_bin.join("python3"), shim_dir.join("python3")).unwrap();

    let launcher_env_py = hp.local_bin.join("r25-01-env-py");
    fs::write(&launcher_env_py, "#!/usr/bin/env python3\n").unwrap();
    fs::set_permissions(&launcher_env_py, fs::Permissions::from_mode(0o755)).unwrap();

    let raw_shim_first = format!("{}:/usr/bin", shim_dir.display());
    for dry in [true, false] {
        let ctx = make_test_ctx_from_raw_path(
            &home,
            CleanupTier::Safe,
            dry,
            InheritedPath::Present(raw_shim_first.clone()),
        );
        // Sanity check: production `build_canonical_env_from_raw()` really DID put `/usr/bin`
        // BEFORE `<shim_dir>` in `ctx.path_var()`, proving `versions.rs` used `raw_inherited_path`!
        let usr_pos = ctx.path_var().find("/usr/bin").unwrap();
        let shim_pos = ctx
            .path_var()
            .find(&shim_dir.display().to_string())
            .unwrap();
        assert!(
            usr_pos < shim_pos,
            "Sanity check: expected canonical env PATH to place /usr/bin before shim_dir: {}",
            ctx.path_var()
        );
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R25-01 (A, dry={dry}): Raw inherited PATH `<shim_dir>:/usr/bin` MUST protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }

    // --- R25-01 (B): Empty leading component `":/usr/bin"` stripped by `build_canonical_env`
    //     MUST still fail closed & defer pruning! ---
    for dry in [true, false] {
        let ctx = make_test_ctx_from_raw_path(
            &home,
            CleanupTier::Safe,
            dry,
            InheritedPath::Present(":/usr/bin".to_string()),
        );
        assert!(
            !ctx.path_var().starts_with(':'),
            "Sanity check: canonical env stripped leading ':'"
        );
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R25-01 (B, dry={dry}): Empty component in raw inherited PATH `:/usr/bin` MUST defer: {res:?}"
        );
        assert!(py_0.exists());
    }
    fs::remove_file(&launcher_env_py).unwrap();

    // --- R25-02: `#!<shims>/env -v` where `<shims>/env -> <py0_bin>/python3` protects 3.13.0 ---
    let fake_env_symlink = shim_dir.join("env");
    symlink(py0_bin.join("python3"), &fake_env_symlink).unwrap();
    let launcher_r25_02 = hp.local_bin.join("r25-02-symlink-named-env");
    fs::write(
        &launcher_r25_02,
        format!("#!{} -v\nprint('ok')\n", fake_env_symlink.display()),
    )
    .unwrap();
    fs::set_permissions(&launcher_r25_02, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R25-02 (dry={dry}): `#!<shims>/env -v` (-> py0) MUST NOT enter GNU env parser & MUST protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&launcher_r25_02).unwrap();

    // --- R25-03: `#!/usr/bin/env <dir with spaces>/python3` (no `-S`) protects 3.13.0 ---
    let spaced_dir = home.join("My Tools");
    fs::create_dir_all(&spaced_dir).unwrap();
    let spaced_py = spaced_dir.join("python3");
    symlink(py0_bin.join("python3"), &spaced_py).unwrap();
    let launcher_r25_03 = hp.local_bin.join("r25-03-env-spaced-arg");
    fs::write(
        &launcher_r25_03,
        format!("#!/usr/bin/env {}\nprint('ok')\n", spaced_py.display()),
    )
    .unwrap();
    fs::set_permissions(&launcher_r25_03, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R25-03 (dry={dry}): `#!/usr/bin/env <dir with spaces>/python3` MUST protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&launcher_r25_03).unwrap();
}

#[test]
fn test_r26_01_r26_03_stale_path_candidate_does_not_mask_later_shim_and_nbsp_shebang_preserved() {
    // R26-01 (Astra P1): An earlier executable on PATH whose `#!` interpreter disappeared
    //                    (`ENOENT`) MUST NOT mask a later working Python shim (both inherited PATH
    //                    and explicit `env -S PATH=...`)!
    // R26-03 (Astra P2): Linux `fs/binfmt_script.c` trims ONLY ASCII `' '` and `'\t'` (NOT
    //                    Unicode NBSP `\u{00a0}`), so shims ending in `\u{00a0}` MUST be preserved
    //                    and protect `cpython-3.13.0`!
    use crate::ctx::InheritedPath;
    use crate::tests::make_test_ctx_from_raw_path;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    // --- R26-01: dir1/python3 has missing `#!` interpreter; dir2/python3 -> py0 ---
    let dir1 = home.join("stale-path-1");
    let dir2 = home.join("active-path-2");
    fs::create_dir_all(&dir1).unwrap();
    fs::create_dir_all(&dir2).unwrap();
    let stale_py = dir1.join("python3");
    fs::write(&stale_py, "#!/nonexistent/r26-interp\nprint('stale')\n").unwrap();
    fs::set_permissions(&stale_py, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(py0_bin.join("python3"), dir2.join("python3")).unwrap();

    // (A) Inherited PATH = dir1:dir2:/usr/bin
    let launcher_inh = hp.local_bin.join("r26-01-inherited");
    fs::write(&launcher_inh, "#!/usr/bin/env python3\n").unwrap();
    fs::set_permissions(&launcher_inh, fs::Permissions::from_mode(0o755)).unwrap();
    let raw_two_dir = format!("{}:{}:/usr/bin", dir1.display(), dir2.display());
    for dry in [true, false] {
        let ctx = make_test_ctx_from_raw_path(
            &home,
            CleanupTier::Safe,
            dry,
            InheritedPath::Present(raw_two_dir.clone()),
        );
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R26-01 (inherited PATH, dry={dry}): Stale dir1/python3 MUST NOT mask dir2/python3: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&launcher_inh).unwrap();

    // (B) Explicit `env -S PATH=dir1:dir2 python3`
    let launcher_exp = hp.local_bin.join("r26-01-explicit");
    fs::write(
        &launcher_exp,
        format!(
            "#!/usr/bin/env -S PATH={}:{} python3\n",
            dir1.display(),
            dir2.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher_exp, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R26-01 (explicit PATH=, dry={dry}): Stale dir1/python3 MUST NOT mask dir2/python3: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&launcher_exp).unwrap();

    // --- R26-03: External shim filename ending in Unicode NBSP `\u{00a0}` ---
    let shims = home.join("nbsp-shims");
    fs::create_dir_all(&shims).unwrap();
    let nbsp_shim = shims.join("py\u{00a0}");
    symlink(py0_bin.join("python3"), &nbsp_shim).unwrap();

    let r26_03_cases = vec![
        (
            "r26-03-env-nbsp",
            format!("#!/usr/bin/env {}\nprint('ok')\n", nbsp_shim.display()),
        ),
        (
            "r26-03-direct-nbsp",
            format!("#!{}\nprint('ok')\n", nbsp_shim.display()),
        ),
        (
            "r26-03-direct-flag-nbsp",
            format!("#!/usr/bin/uv run --python={}\n", nbsp_shim.display()),
        ),
    ];
    for (name, shebang) in &r26_03_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, shebang).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R26-03 ({name}, dry={dry}): Trailing U+00A0 in shebang MUST NOT be stripped & MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }
}

#[test]
fn test_r26_02_non_utf8_process_env_never_panics_and_fails_closed() {
    // R26-02 (Astra P2): Spawns a real child process whose kernel `environ` contains invalid UTF-8
    // bytes in `PATH` (`/usr/bin:\xff`) and another env var (`BAD_NON_UTF8=val\xff`), verifying:
    //  1. `InheritedPath::capture_from_process_env()` returns `InheritedPath::NonUtf8`.
    //  2. Real production `build_canonical_env(&hp)` succeeds WITHOUT panicking/aborting!
    //  3. `task_cleanup_versioned_tools()` fails closed (`Status::Deferred`) and preserves 3.13.0!
    use crate::cleaner::SafeCleaner;
    use crate::ctx::{InheritedPath, RunContext};
    use crate::model::CliArgs;
    use crate::paths::{build_canonical_env, build_protected_paths};
    use crate::sys::{
        BtrfsProbe, CancelToken, ConcurrencyBudget, Console, HttpClient, SudoSession,
    };
    use clap::Parser;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    use std::sync::Arc;

    if std::env::var_os("AI_CONTROL_TEST_R26_02_CHILD").is_some() {
        let raw_inherited = InheritedPath::capture_from_process_env();
        assert_eq!(
            raw_inherited,
            InheritedPath::NonUtf8,
            "R26-02 child: Expected InheritedPath::NonUtf8"
        );
        let td = TempDir::new().unwrap();
        let home = fs::canonicalize(td.path()).unwrap();
        let hp = HostPaths::for_home(Some(home.clone()));
        let mut env_map = build_canonical_env(&hp);
        assert!(
            !env_map.contains_key("BAD_NON_UTF8"),
            "R26-02 child: Non-UTF-8 env var should be safely skipped"
        );
        assert!(
            env_map.get("PATH").is_some_and(|p| p.contains("/usr/bin")),
            "R26-02 child: build_canonical_env MUST populate valid normalized PATH"
        );
        env_map.insert("HOME".to_string(), hp.home.to_string_lossy().to_string());

        fs::create_dir_all(&hp.uv_python).unwrap();
        fs::create_dir_all(&hp.local_bin).unwrap();
        let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
        let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
        let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
        for d in [&py_0, &py_1, &py_2] {
            fs::create_dir_all(d.join("bin")).unwrap();
            let py3 = d.join("bin").join("python3");
            fs::write(&py3, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let launcher = hp.local_bin.join("r26-02-launcher");
        fs::write(&launcher, "#!/usr/bin/env python3\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

        for dry in [true, false] {
            let console = Arc::new(Console::new(false, true, false, false, None).unwrap());
            let sudo = Arc::new(SudoSession::new(false));
            let cancel = CancelToken::new();
            let cleaner = SafeCleaner::new(
                build_protected_paths(&hp),
                env_map.clone(),
                Arc::clone(&console),
                dry,
                Arc::clone(&cancel),
            );
            let mut args = CliArgs::parse_from(["ai-control-updater", "--log-file", "none"]);
            args.cleanup_arg = Some(CleanupTier::Safe);
            args.dry_run = dry;
            args.workers = 2;
            let budget = ConcurrencyBudget::new(2);
            let http = HttpClient::new().with_concurrency(Arc::clone(&budget), Arc::clone(&cancel));
            let ctx = RunContext::new(
                args,
                hp.clone(),
                HashMap::new(),
                env_map.clone(),
                raw_inherited.clone(),
                console,
                sudo,
                cleaner,
                http,
                cancel,
                budget,
                Arc::new(BtrfsProbe::new()),
            );
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R26-02 child (dry={dry}): Non-UTF-8 PATH MUST fail closed & defer: {res:?}"
            );
            assert!(py_0.exists());
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([
            "--exact",
            "tests::cleanup_policy_tests::test_r26_02_non_utf8_process_env_never_panics_and_fails_closed",
            "--nocapture",
        ])
        .env("AI_CONTROL_TEST_R26_02_CHILD", "1")
        .env("PATH", OsStr::from_bytes(b"/usr/bin:\xff"))
        .env("BAD_NON_UTF8", OsStr::from_bytes(b"val\xff"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "R26-02: Child process with non-UTF-8 PATH MUST NOT panic/abort! status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn test_r27_01_distlib_and_posix_shell_wrappers_protect_or_fail_closed() {
    // R27-01 (Astra P1): Pip/distlib `/bin/sh` bootstrap console scripts (and general POSIX shell
    // wrappers) for ANY launcher filename (`tool`, `tool-spaced`, etc.) MUST protect referenced
    // uv Python patches, fail closed on dynamic `$PYTHON_BIN` distlib bootstraps, and never cause
    // false-positive deferrals on ordinary benign `#!/bin/sh\necho ok` scripts!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    let spaced_dir = home.join("My Tools");
    fs::create_dir_all(&spaced_dir).unwrap();
    let spaced_py = spaced_dir.join("python3");
    symlink(py0_bin.join("python3"), &spaced_py).unwrap();

    let apos_dir = home.join("Dan's Tools");
    fs::create_dir_all(&apos_dir).unwrap();
    let apos_py = apos_dir.join("python3");
    symlink(py0_bin.join("python3"), &apos_py).unwrap();
    let apos_py_sq = apos_py.display().to_string().replace('\'', "'\\''");

    let protected_cases = vec![
        (
            "tool",
            format!(
                "#!/bin/sh\n'''exec' '{}/python3' \"$0\" \"$@\"\n' '''\n\"\"\"multiline\ndon't break\n\"\"\"\nprint('hi')\n",
                py0_bin.display()
            ),
        ),
        (
            "tool-spaced",
            format!(
                "#!/bin/sh\n'''exec' '{}' \"$0\" \"$@\"\n' '''\n",
                spaced_py.display()
            ),
        ),
        (
            "tool-apostrophe",
            format!("#!/bin/sh\n'''exec' '{apos_py_sq}' \"$0\" \"$@\"\n' '''\n"),
        ),
        (
            "tool-dquoted",
            format!(
                "#!/bin/sh\n'''exec' \"{}\" \"$0\" \"$@\"\n' '''\n",
                spaced_py.display()
            ),
        ),
        (
            "tool-env-sh",
            format!("#!/usr/bin/env sh\nexec '{}' \"$@\"\n", spaced_py.display()),
        ),
    ];

    for (name, script) in &protected_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R27-01 ({name}, dry={dry}): Distlib/shell wrapper MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }

    // Ambiguous dynamic distlib bootstrap MUST fail closed (Status::Deferred) & keep 3.13.0!
    let ambig = hp.local_bin.join("tool-ambig");
    fs::write(
        &ambig,
        "#!/bin/sh\n'''exec' \"$PYTHON_BIN\" \"$0\" \"$@\"\n' '''\n",
    )
    .unwrap();
    fs::set_permissions(&ambig, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R27-01 (ambig, dry={dry}): Dynamic distlib `$PYTHON_BIN` MUST fail closed: {res:?}"
        );
        assert!(py_0.exists());
    }
    fs::remove_file(&ambig).unwrap();

    // Ordinary benign shell script MUST NOT trigger a false-positive deferral!
    let benign = hp.local_bin.join("hello-tool");
    fs::write(&benign, "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(&benign, fs::Permissions::from_mode(0o755)).unwrap();
    let ctx_dry = make_test_ctx(&home, CleanupTier::Safe, true);
    let res_dry = task_cleanup_versioned_tools(&ctx_dry);
    assert_eq!(
        res_dry.status,
        Status::Available,
        "R27-01 (benign): `#!/bin/sh\\necho ok` MUST NOT falsely defer pruning: {res_dry:?}"
    );
    fs::remove_file(&benign).unwrap();
}

#[test]
fn test_r27_02_cr_in_shebang_preserved_and_binprm_255_bound_enforced() {
    // R27-02 (Astra P2):
    //  1. Linux `fs/binfmt_script.c` preserves `\r` (0x0d) in interpreter filenames -> a direct
    //     symlink `<shims>/py\r -> <py0_bin>/python3` with `#!<shims>/py\r\n` MUST protect 3.13.0!
    //  2. Linux `BINPRM_BUF_SIZE = 256` (255 bytes max before `\n`) -> a `#!` line >= 255 bytes
    //     MUST fail closed (`Status::Deferred`) and preserve 3.13.0!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    // (1) Direct external symlink ending in `\r` (`0x0d`)
    let shims = home.join("cr-shims");
    fs::create_dir_all(&shims).unwrap();
    let cr_shim = shims.join("py\r");
    symlink(py0_bin.join("python3"), &cr_shim).unwrap();
    let lp_cr = hp.local_bin.join("r27-02-cr-shebang");
    fs::write(
        &lp_cr,
        format!("#!{}\nprint('ok')\n", cr_shim.display()).as_bytes(),
    )
    .unwrap();
    fs::set_permissions(&lp_cr, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::UpToDate,
            "R27-02 (CR, dry={dry}): Trailing `\\r` in shebang interpreter MUST be preserved & protect 3.13.0: {res:?}"
        );
        assert!(py_0.exists() && py_1.exists() && py_2.exists());
    }
    fs::remove_file(&lp_cr).unwrap();

    // (2) Overlength >= 255-byte `#!` line MUST fail closed & defer pruning!
    let pad = "a".repeat(260);
    let lp_long = hp.local_bin.join("r27-02-overlength");
    fs::write(&lp_long, format!("#!/bin/sh {pad}\necho hi\n")).unwrap();
    fs::set_permissions(&lp_long, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R27-02 (BINPRM_BUF_SIZE, dry={dry}): >=255-byte shebang MUST fail closed & defer: {res:?}"
        );
        assert!(py_0.exists());
    }
    fs::remove_file(&lp_long).unwrap();
}

#[test]
fn test_r28_01_compound_shell_launchers_protect_or_fail_closed() {
    // R28-01 (Astra P1): Compound POSIX shell launchers (`&&`, `;`, `||`, subshells `(...)`,
    // `{ ...; }`, `if ...; then ...`) MUST inspect EVERY unquoted command segment so:
    //  1. `tool`: `#!/bin/sh\ncd / && exec '<py0_bin>/python3' "$@"` -> protects 3.13.0!
    //  2. `tool-semi`: `#!/bin/sh\nset -e; exec '<py0_bin>/python3' "$@"` -> protects 3.13.0!
    //  3. `tool-or`: `#!/bin/sh\ntest -f /nonexistent || '<py0_bin>/python3' "$@"` -> protects 3.13.0!
    //     (and also via symlinked `<My Tools>/python3` without `cpython-` in the script text!)
    //  4. `tool-subshell`: `#!/bin/sh\n(cd / && exec "$PYTHON_BIN" "$@")` -> fails closed (Deferred)!
    //  5. `hello-compound`: `#!/bin/sh\ncd / && echo ok` -> benign (NOT falsely deferred)!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");
    let spaced_dir = home.join("My Tools");
    fs::create_dir_all(&spaced_dir).unwrap();
    let spaced_py = spaced_dir.join("python3");
    symlink(py0_bin.join("python3"), &spaced_py).unwrap();

    let protected_cases = vec![
        (
            "tool",
            format!(
                "#!/bin/sh\ncd / && exec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "tool-semi",
            format!(
                "#!/bin/sh\nset -e; exec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "tool-or",
            format!(
                "#!/bin/sh\ntest -f /nonexistent || '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "tool-or-alias",
            format!(
                "#!/bin/sh\ntest -f /nonexistent || '{}' \"$@\"\n",
                spaced_py.display()
            ),
        ),
        (
            "tool-if-then",
            format!(
                "#!/bin/sh\nif test -d /; then exec '{}' \"$@\"; fi\n",
                spaced_py.display()
            ),
        ),
    ];
    for (name, script) in &protected_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R28-01 ({name}, dry={dry}): Compound shell launcher MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }

    // (4) Subshell with dynamic `$PYTHON_BIN` MUST fail closed (`Status::Deferred`) & keep 3.13.0!
    let subshell = hp.local_bin.join("tool-subshell");
    fs::write(
        &subshell,
        "#!/bin/sh\n(cd / && exec \"$PYTHON_BIN\" \"$@\")\n",
    )
    .unwrap();
    fs::set_permissions(&subshell, fs::Permissions::from_mode(0o755)).unwrap();
    for dry in [true, false] {
        let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
        let res = task_cleanup_versioned_tools(&ctx);
        assert_eq!(
            res.status,
            Status::Deferred,
            "R28-01 (subshell, dry={dry}): Subshell `exec \"$PYTHON_BIN\"` MUST fail closed: {res:?}"
        );
        assert!(py_0.exists());
    }
    fs::remove_file(&subshell).unwrap();

    // (5) Benign compound shell script MUST NOT cause false-positive deferral!
    let benign = hp.local_bin.join("hello-compound");
    fs::write(&benign, "#!/bin/sh\ncd / && echo ok\n").unwrap();
    fs::set_permissions(&benign, fs::Permissions::from_mode(0o755)).unwrap();
    let ctx_dry = make_test_ctx(&home, CleanupTier::Safe, true);
    let res_dry = task_cleanup_versioned_tools(&ctx_dry);
    assert_eq!(
        res_dry.status,
        Status::Available,
        "R28-01 (benign): `cd / && echo ok` MUST NOT falsely defer pruning: {res_dry:?}"
    );
    fs::remove_file(&benign).unwrap();
}

#[test]
fn test_r29_01_generic_expanded_command_and_shell_continuation_hygiene() {
    // Astra R29-01 (P1): Unconditionally fail closed on ANY expanded executed command word
    //                    (`exec "$RUNTIME"`, `cd / && "$RUNNER" "$@"`) regardless of variable name,
    //                    while benign literal commands with expanded args (`echo "$MSG"`) stay
    //                    `Status::Available` (zero false deferrals)!
    // Neon R29-01 (P2): Quote/comment/backslash-parity-aware `\<newline>` joining preserves:
    //                   - `# trailing backslash \` comment lines before `exec '<py0_bin>/python3'`
    //                   - `echo \\` even-backslash runs before `exec "$RUNTIME"`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    fs::create_dir_all(&hp.uv_python).unwrap();
    fs::create_dir_all(&hp.local_bin).unwrap();

    let py_0 = hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
    let py_1 = hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
    let py_2 = hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
    for d in [&py_0, &py_1, &py_2] {
        fs::create_dir_all(d.join("bin")).unwrap();
        let py3 = d.join("bin").join("python3");
        fs::write(&py3, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let py0_bin = py_0.join("bin");

    // --- Astra R29-01 + Neon R29-01 + R30-01 + R31-01 + R31-02: MUST fail closed (`Deferred`) ---
    let pad_4100 = format!("{}\n", "#".repeat(4100));
    let pad_70k = format!("{}\n", "#".repeat(70_000));
    let fail_closed_cases = vec![
        (
            "r29-exec-generic-var",
            format!(
                "#!/bin/sh\nRUNTIME='{}/python3'\nexec \"$RUNTIME\" \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r29-compound-generic-runner",
            "#!/bin/sh\ncd / && \"$RUNNER\" \"$@\"\n".to_string(),
        ),
        (
            "r29-even-backslash-before-exec",
            "#!/bin/sh\necho \\\\\nexec \"$RUNTIME\" \"$@\"\n".to_string(),
        ),
        (
            "r30-exec-grouped-cl",
            "#!/bin/bash\nexec -cl \"$RUNTIME\" \"$@\"\n".to_string(),
        ),
        (
            "r30-exec-attached-a",
            "#!/bin/bash\nexec -amytool \"$RUNTIME\" \"$@\"\n".to_string(),
        ),
        (
            "r30-exec-unknown-opt",
            "#!/bin/bash\nexec -z \"$RUNTIME\" \"$@\"\n".to_string(),
        ),
        (
            "r30-while-dynamic",
            "#!/bin/sh\nwhile \"$RUNTIME\"; do break; done\n".to_string(),
        ),
        (
            "r30-until-dynamic",
            "#!/bin/sh\nuntil \"$RUNTIME\"; do break; done\n".to_string(),
        ),
        (
            "r30-command-p-dynamic",
            "#!/bin/sh\ncommand -p \"$RUNNER\" \"$@\"\n".to_string(),
        ),
        (
            "r31-01-exec-sep-a-at",
            "#!/bin/bash\nexec -a \"$@\"\n".to_string(),
        ),
        (
            "r31-01-exec-grouped-cla-at",
            "#!/bin/bash\nexec -cla \"$@\"\n".to_string(),
        ),
        (
            "r31-01-exec-attached-a-at",
            "#!/bin/bash\nexec -a\"$@\"\n".to_string(),
        ),
        (
            "r31-02-5kib-bash-expanded-exec",
            format!("#!/bin/bash\n{pad_4100}exec \"$RUNTIME\" \"$@\"\n"),
        ),
        (
            "r31-02-70kib-non-distlib-bash",
            format!("#!/bin/bash\n{pad_70k}echo ok\n"),
        ),
        (
            "r32-01-exec-a-brace-expansion",
            format!(
                "#!/bin/bash\nexec -a {{mytool,{}/python3}}\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-01-exec-a-glob-operand",
            format!(
                "#!/bin/bash\nexec -a /tmp/p* {}/python3\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-01-exec-glob-cmd",
            "#!/bin/bash\nexec /home/*/python3\n".to_string(),
        ),
        (
            "r32-01-exec-tilde-user-cmd",
            "#!/bin/bash\nexec ~daniel/bin/python3\n".to_string(),
        ),
        (
            "r32-01-exec-a-proc-subst",
            "#!/bin/bash\nexec -a <(echo mytool) \"$RUNTIME\"\n".to_string(),
        ),
        (
            "r32-01-exec-extglob-cmd",
            "#!/bin/bash\nexec @(py|python3)\n".to_string(),
        ),
        (
            "r32-02-70kib-commandless-distlib",
            format!("#!/bin/sh\n'''exec'\n' '''\n{pad_70k}echo ok\n"),
        ),
        (
            "r32-02-70kib-distlib-missing-closer",
            format!("#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n{pad_70k}echo ok\n"),
        ),
        (
            "r33-02-70kib-distlib-background",
            format!(
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\" &\n' '''\n{pad_70k}echo ok\n"
            ),
        ),
        (
            "r33-02-70kib-distlib-subshell",
            format!(
                "#!/bin/sh\n( '''exec' '/usr/bin/python3' \"$0\" \"$@\" )\n' '''\n{pad_70k}echo ok\n"
            ),
        ),
        (
            "r33-02-70kib-distlib-redirection",
            format!(
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\" 2>/dev/null\n' '''\n{pad_70k}echo ok\n"
            ),
        ),
        (
            "r33-03-exec-a-adj-proc-subst",
            "#!/bin/bash\nexec -a foo<(echo bar) echo ok\n".to_string(),
        ),
        (
            "r33-03-exec-a-adj-proc-subst-quoted-paren",
            "#!/bin/bash\nexec -a foo<(echo \"a)b\")baz echo ok\n".to_string(),
        ),
        (
            "r33-03-exec-a-leading-proc-subst-suffix",
            "#!/bin/bash\nexec -a <(echo a)foo echo ok\n".to_string(),
        ),
        (
            "r33-03-cmd-adj-proc-subst",
            "#!/bin/bash\nfoo<(echo bar) arg\n".to_string(),
        ),
        (
            "r33-03-exec-star-extglob",
            "#!/bin/bash\nexec *(py|python3)\n".to_string(),
        ),
        (
            "r33-03-exec-a-star-extglob",
            "#!/bin/bash\nexec -a *(a|b) echo ok\n".to_string(),
        ),
        (
            "r33-03-exec-cmdsubst-quoted-paren",
            "#!/bin/bash\nexec $(echo \"a)b\")\n".to_string(),
        ),
    ];
    for (name, script) in &fail_closed_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R29/R30/R31/R32/R33 ({name}, dry={dry}): Dynamic/unsupported/overlength target MUST fail closed: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R29/R30/R31/R32/R33 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }

    // --- R33-01 Raw-byte non-UTF-8 prior/executable shell line fail-closed regressions ---
    let mut r33_01_if_non_utf8 = Vec::new();
    r33_01_if_non_utf8.extend_from_slice(
        b"#!/bin/sh\nif false; then # \xff\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n' '''\nfi\nexec '",
    );
    r33_01_if_non_utf8.extend_from_slice(py0_bin.to_string_lossy().as_bytes());
    r33_01_if_non_utf8.extend_from_slice(b"/python3' \"$@\"\n");

    let r33_01_exec_non_utf8 = b"#!/bin/sh\n\"$RUNTIME\" \"$@\" # \xff\n".to_vec();

    let mut r33_01_comment_non_utf8_70k = Vec::new();
    r33_01_comment_non_utf8_70k.extend_from_slice(
        b"#!/bin/sh\n# comment \xff\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n' '''\n",
    );
    r33_01_comment_non_utf8_70k.extend_from_slice(pad_70k.as_bytes());
    r33_01_comment_non_utf8_70k.extend_from_slice(b"echo ok\n");

    let fail_closed_raw_cases: Vec<(&str, Vec<u8>)> = vec![
        ("r33-01-non-utf8-if-before-distlib", r33_01_if_non_utf8),
        ("r33-01-non-utf8-exec-stmt", r33_01_exec_non_utf8),
        (
            "r33-01-non-utf8-comment-before-70k-distlib",
            r33_01_comment_non_utf8_70k,
        ),
    ];
    for (name, raw_script) in &fail_closed_raw_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, raw_script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::Deferred,
                "R33-01 ({name}, dry={dry}): Non-UTF-8 executable/prior line MUST fail closed: {res:?}"
            );
            assert!(
                py_0.exists(),
                "R33-01 ({name}, dry={dry}): Oldest patch 3.13.0 MUST survive!"
            );
        }
        fs::remove_file(&lp).unwrap();
    }

    // --- Neon R29-01 + R30-01 + R31-01 + R31-02 literal protected targets (`UpToDate`) ---
    let protected_cases = vec![
        (
            "r29-comment-trailing-bs",
            format!(
                "#!/bin/sh\n# trailing backslash \\\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r30-exec-cl-literal",
            format!(
                "#!/bin/bash\nexec -cl '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r30-exec-attached-a-literal",
            format!(
                "#!/bin/bash\nexec -amytool '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r31-01-exec-sep-a-literal",
            format!(
                "#!/bin/bash\nexec -a mytool '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r30-while-literal",
            format!(
                "#!/bin/sh\nwhile '{}/python3' -c ''; do break; done\n",
                py0_bin.display()
            ),
        ),
        (
            "r30-command-p-literal",
            format!(
                "#!/bin/sh\ncommand -p '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r31-02-5kib-bash-literal-cpython",
            format!(
                "#!/bin/bash\n{pad_4100}exec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r31-02-70kib-distlib-cpython",
            format!(
                "#!/bin/sh\n'''exec' '{}/python3' \"$0\" \"$@\"\n' '''\n{pad_70k}print('ok')\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-01-exec-a-quoted-braces",
            format!(
                "#!/bin/bash\nexec -a '{{literal,name}}' '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-02-commandless-distlib-below-64k",
            format!(
                "#!/bin/sh\n'''exec'\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-02-dashdash-distlib-below-64k",
            format!(
                "#!/bin/sh\n'''exec' --\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-02-redir-only-distlib-below-64k",
            format!(
                "#!/bin/sh\n'''exec' 2>/dev/null\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-02-missing-closer-distlib-below-64k",
            format!(
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r32-02-prior-stmt-distlib-below-64k",
            format!(
                "#!/bin/sh\nif false; then\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n' '''\nfi\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r33-02-distlib-background-below-64k",
            format!(
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\" &\n' '''\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
        (
            "r33-02-distlib-subshell-below-64k",
            format!(
                "#!/bin/sh\n( '''exec' '/usr/bin/python3' \"$0\" \"$@\" )\n' '''\nexec '{}/python3' \"$@\"\n",
                py0_bin.display()
            ),
        ),
    ];
    for (name, script) in &protected_cases {
        let lp = hp.local_bin.join(name);
        fs::write(&lp, script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();
        for dry in [true, false] {
            let ctx = make_test_ctx(&home, CleanupTier::Safe, dry);
            let res = task_cleanup_versioned_tools(&ctx);
            assert_eq!(
                res.status,
                Status::UpToDate,
                "R29/R30/R31 ({name}, dry={dry}): Literal target MUST protect 3.13.0: {res:?}"
            );
            assert!(py_0.exists() && py_1.exists() && py_2.exists());
        }
        fs::remove_file(&lp).unwrap();
    }

    // --- R31-03 Benign controls: isolated fresh fixture verifying BOTH dry-run (`Available`,
    //     all 3 kept) AND live (`Cleaned`, oldest removed & 2 newer patches preserved)! ---
    let benign_cases: Vec<(&str, String)> = vec![
        (
            "r29-benign-compound",
            "#!/bin/sh\ncd / && echo ok\n".to_string(),
        ),
        (
            "r29-benign-var-arg",
            "#!/bin/sh\nMSG=hi\necho \"$MSG\"\n".to_string(),
        ),
        (
            "r30-benign-while-false",
            "#!/bin/sh\nwhile false; do echo ok; done\n".to_string(),
        ),
        (
            "r30-benign-command-p",
            "#!/bin/sh\ncommand -p echo ok\n".to_string(),
        ),
        (
            "r31-01-benign-exec-a",
            "#!/bin/bash\nexec -a mytool echo ok\n".to_string(),
        ),
        (
            "r31-02-benign-5kib-bash",
            format!("#!/bin/bash\n{pad_4100}echo ok\n"),
        ),
        (
            "r31-02-benign-70kib-distlib-sys-py",
            format!(
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n' '''\n{pad_70k}print('ok')\n"
            ),
        ),
        (
            "r32-01-benign-brace-group",
            "#!/bin/sh\n{ echo ok; }\n".to_string(),
        ),
        (
            "r32-01-benign-test-bracket",
            "#!/bin/sh\n[ -f /etc/hosts ] && echo ok\n".to_string(),
        ),
        (
            "r33-03-benign-echo-adj-proc-subst",
            "#!/bin/bash\necho foo<(echo bar)\n".to_string(),
        ),
    ];
    for (name, script) in &benign_cases {
        let iso_td = TempDir::new().unwrap();
        let iso_home = fs::canonicalize(iso_td.path()).unwrap();
        let iso_hp = HostPaths::for_home(Some(iso_home.clone()));
        fs::create_dir_all(&iso_hp.uv_python).unwrap();
        fs::create_dir_all(&iso_hp.local_bin).unwrap();
        let iso_py0 = iso_hp.uv_python.join("cpython-3.13.0-linux-x86_64-gnu");
        let iso_py1 = iso_hp.uv_python.join("cpython-3.13.1-linux-x86_64-gnu");
        let iso_py2 = iso_hp.uv_python.join("cpython-3.13.2-linux-x86_64-gnu");
        for d in [&iso_py0, &iso_py1, &iso_py2] {
            fs::create_dir_all(d.join("bin")).unwrap();
            let py3 = d.join("bin").join("python3");
            fs::write(&py3, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&py3, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let lp = iso_hp.local_bin.join(name);
        fs::write(&lp, script).unwrap();
        fs::set_permissions(&lp, fs::Permissions::from_mode(0o755)).unwrap();

        let ctx_dry = make_test_ctx(&iso_home, CleanupTier::Safe, true);
        let res_dry = task_cleanup_versioned_tools(&ctx_dry);
        assert_eq!(
            res_dry.status,
            Status::Available,
            "R31-03 ({name}, dry=true): Benign shell launcher MUST NOT falsely defer: {res_dry:?}"
        );
        assert!(iso_py0.exists() && iso_py1.exists() && iso_py2.exists());

        let ctx_live = make_test_ctx(&iso_home, CleanupTier::Safe, false);
        let res_live = task_cleanup_versioned_tools(&ctx_live);
        assert_eq!(
            res_live.status,
            Status::Cleaned,
            "R31-03 ({name}, dry=false): Benign shell launcher MUST prune oldest patch live: {res_live:?}"
        );
        assert!(
            !iso_py0.exists() && iso_py1.exists() && iso_py2.exists(),
            "R31-03 ({name}, dry=false): Expected oldest patch pruned & 2 newer patches preserved!"
        );
    }
}
