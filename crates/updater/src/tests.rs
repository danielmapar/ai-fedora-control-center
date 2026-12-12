use crate::cleaner::{SafeCleaner, apparent_size_bytes, newest_mtime_age_days};
use crate::ctx::RunContext;
use crate::model::{CliArgs, CleanupTier, Status, fmt_bytes, rpmvercmp_evr, ver_cmp};
use crate::paths::{HostPaths, build_canonical_env, build_protected_paths};
use crate::sys::{
    Console, HttpClient, InstanceLock, SudoSession, cleanup_owned_staging_dir, run_cmd,
    verify_gpg_validsig_stdout,
};
use crate::tasks::ai_tools::select_rex_linux_artifact;
use crate::tasks::cleanup::{
    task_cleanup_aggressive, task_cleanup_deep_builds_and_worktrees,
    task_cleanup_safe_caches_and_tmp, task_cleanup_versioned_tools,
};
use crate::tasks::clis::parse_android_sdk_updates;
use crate::tasks::{build_task_registry, select_tasks};
use clap::Parser;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

fn make_test_ctx(home: &Path, cleanup: CleanupTier, dry_run: bool) -> RunContext {
    let hp = HostPaths::for_home(Some(home.to_path_buf()));
    let mut env = build_canonical_env(&hp);
    // Keep tests 100% hermetic: only system /usr/bin:/bin on PATH (never touch host uv/npm/etc.)
    env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    env.insert("HOME".to_string(), hp.home.to_string_lossy().to_string());
    let console = Arc::new(Console::new(false, true, false, false, None).unwrap());
    let sudo = Arc::new(SudoSession::new(false));
    let cleaner = SafeCleaner::new(
        build_protected_paths(&hp),
        env.clone(),
        Arc::clone(&console),
        dry_run,
    );
    let mut args = CliArgs::parse_from(["ai-control-updater", "--log-file", "none"]);
    args.cleanup = cleanup;
    args.dry_run = dry_run;
    RunContext::new(
        args,
        hp,
        HashMap::new(),
        env,
        console,
        sudo,
        cleaner,
        HttpClient::new(),
        None,
    )
}

fn tree_snapshot(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut items = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
            items.push((rel, meta.len()));
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    items.sort();
    items
}

#[test]
fn test_version_comparison_and_bytes() {
    assert!(ver_cmp("2.1.332", "2.1.341").is_lt());
    assert!(ver_cmp("v24.14.1", "24.14.1").is_eq());
    assert!(ver_cmp("7.3.9", "7.3.8").is_gt());
    assert_eq!(fmt_bytes(0), "0 B");
    assert_eq!(fmt_bytes(1024 * 1024), "1.00 MiB");
}

#[test]
fn test_safecleaner_ancestors_vs_legitimate_children() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    // Ancestor roots must NEVER be deletable
    for anc in [&ctx.hp.home, &ctx.hp.cache, &ctx.hp.workspace, &ctx.hp.sigtunnel] {
        fs::create_dir_all(anc).unwrap();
        assert!(
            ctx.cleaner
                .assert_safe(anc, &[PathBuf::from("/")], false, false)
                .is_err(),
            "Ancestor {} was NOT blocked!",
            anc.display()
        );
    }

    // Legitimate allowlisted child inside ~/.cache/pip MUST be deletable!
    let pip = ctx.hp.cache.join("pip");
    fs::create_dir_all(&pip).unwrap();
    let whl = pip.join("pkg.whl");
    fs::write(&whl, b"hello").unwrap();
    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete(&whl, std::slice::from_ref(&pip), false, false, false)
        .expect("Legitimate cache child must be deletable!");
    assert!(ok);
    assert_eq!(sz, 5);
    assert!(!whl.exists());
}

#[test]
fn test_safecleaner_blocks_all_protected_subtrees_and_symlink_escape() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    let vm_dir = ctx.hp.local_share.join("mytakes-macos");
    fs::create_dir_all(&vm_dir).unwrap();
    let vm_file = vm_dir.join("macos.qcow2");
    fs::write(&vm_file, b"QCOW2").unwrap();

    let guards = ctx.hp.local_share.join("sigtunnel-secret-guards");
    fs::create_dir_all(&guards).unwrap();
    let guard_f = guards.join("hook.py");
    fs::write(&guard_f, b"# guard").unwrap();

    assert!(
        ctx.cleaner
            .safe_delete(&vm_file, &[ctx.hp.local_share.clone()], false, false, false)
            .is_err()
    );
    assert!(
        ctx.cleaner
            .safe_delete(&guard_f, &[ctx.hp.local_share.clone()], false, false, false)
            .is_err()
    );

    // Symlink inside cache pointing to VM must be refused when allow_symlink=false
    let cache_dir = ctx.hp.cache.join("pip");
    fs::create_dir_all(&cache_dir).unwrap();
    let escape = cache_dir.join("escape-link");
    symlink(&vm_file, &escape).unwrap();
    assert!(
        ctx.cleaner
            .safe_delete(&escape, std::slice::from_ref(&cache_dir), false, false, false)
            .is_err()
    );
    assert!(vm_file.exists());
}

#[test]
fn test_safecleaner_trash_symlink_unlinks_only_link_never_target() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let docs = ctx.hp.home.join("Documents");
    fs::create_dir_all(&docs).unwrap();
    let precious = docs.join("important.txt");
    fs::write(&precious, b"DO NOT DELETE").unwrap();

    let trash_files = ctx.hp.trash.join("files");
    fs::create_dir_all(&trash_files).unwrap();
    let live_link = trash_files.join("link-to-doc");
    symlink(&precious, &live_link).unwrap();
    let dangling = trash_files.join("dangling-link");
    symlink(home.join("nonexistent-target-123"), &dangling).unwrap();

    let (ok1, _, _) = ctx
        .cleaner
        .safe_delete(&live_link, std::slice::from_ref(&trash_files), true, false, false)
        .unwrap();
    let (ok2, _, _) = ctx
        .cleaner
        .safe_delete(&dangling, std::slice::from_ref(&trash_files), true, false, false)
        .unwrap();
    assert!(ok1 && ok2);
    assert!(fs::symlink_metadata(&live_link).is_err());
    assert!(fs::symlink_metadata(&dangling).is_err());
    assert!(precious.is_file(), "Symlink target in Documents was deleted!");
}

#[test]
fn test_gpg_validsig_subkey_primary_fingerprint_and_unpinned_reject() {
    let pinned = "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE";
    // Subkey sig with matching primary key in field 11 MUST succeed
    let subkey_out = format!(
        "[GNUPG:] GOODSIG 1122334455667788 Anthropic\n\
         [GNUPG:] VALIDSIG AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA 2026-01-01 1767225600 0 4 0 1 10 00 {pinned}\n"
    );
    assert!(verify_gpg_validsig_stdout(&subkey_out, pinned).is_ok());

    // GOODSIG from unpinned key MUST fail
    let bad_out = "[GNUPG:] GOODSIG 9988776655443322 Evil\n\
                   [GNUPG:] VALIDSIG BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB 2026-01-01 1767225600 0 4 0 1 10 00 CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC\n";
    assert!(verify_gpg_validsig_stdout(bad_out, pinned).is_err());
}

#[test]
fn test_cleanup_owned_staging_dir_refuses_non_staging() {
    let td = TempDir::new().unwrap();
    let regular = td.path().join("normal-dir");
    fs::create_dir(&regular).unwrap();
    assert!(cleanup_owned_staging_dir(&regular).is_err());
    assert!(regular.exists());
}

#[test]
fn test_instance_lock_prevents_concurrent_runs() {
    let td = TempDir::new().unwrap();
    let lp = td.path().join("test.lock");
    let mut l1 = InstanceLock::new(Some(lp.clone()));
    assert!(l1.acquire().unwrap());
    let mut l2 = InstanceLock::new(Some(lp));
    assert!(!l2.acquire().unwrap());
    l1.release();
    assert!(l2.acquire().unwrap());
}

#[test]
fn test_rex_artifact_selection_prefers_targz_over_zip() {
    let arts = vec![
        serde_json::json!({"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.zip", "downloadUrl": "https://x/z"}),
        serde_json::json!({"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.tar.gz", "downloadUrl": "https://x/t"}),
    ];
    let picked = select_rex_linux_artifact(&arts).unwrap();
    assert_eq!(picked["filename"], "rex-linux-amd64.tar.gz");
}

#[test]
fn test_android_sdk_update_parser() {
    let sample = "\
Installed packages:
  Path                 | Version  | Description
  -------              | -------  | -------
  emulator               37.2.12  ->  37.3.10  Android Emulator
  platform-tools       | 37.0.0   | Android SDK Platform-Tools

Available Packages:
  platform-tools       | 37.0.3   | Android SDK Platform-Tools

A new version of Android CLI is available.
";
    let (upds, cli) = parse_android_sdk_updates(sample);
    assert!(cli);
    assert!(upds.iter().any(|u| u.contains("emulator: 37.2.12 -> 37.3.10")));
    assert!(upds.iter().any(|u| u.contains("platform-tools: 37.0.0 -> 37.0.3")));
}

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
    symlink(hp.claude_versions.join("2.1.341"), hp.local_bin.join("claude")).unwrap();
    let vm = hp.local_share.join("mytakes-macos");
    fs::create_dir_all(&vm).unwrap();
    fs::write(vm.join("macos.qcow2"), b"QCOW2").unwrap();

    let before = tree_snapshot(&home);
    for tier in [CleanupTier::Safe, CleanupTier::Deep, CleanupTier::Aggressive] {
        let ctx = make_test_ctx(&home, tier, true);
        let _ = task_cleanup_versioned_tools(&ctx);
        let _ = task_cleanup_safe_caches_and_tmp(&ctx);
        let _ = task_cleanup_deep_builds_and_worktrees(&ctx);
        let _ = task_cleanup_aggressive(&ctx);
        assert_eq!(tree_snapshot(&home), before, "Dry-run mutated tree in tier {tier:?}");
    }

    // Live run 1 cleans; run 2 is idempotent with 0 bytes reclaimed
    let ctx1 = make_test_ctx(&home, CleanupTier::Deep, false);
    let r1_v = task_cleanup_versioned_tools(&ctx1);
    let r1_s = task_cleanup_safe_caches_and_tmp(&ctx1);
    let r1_d = task_cleanup_deep_builds_and_worktrees(&ctx1);
    assert!(r1_v.reclaimed_bytes + r1_s.reclaimed_bytes + r1_d.reclaimed_bytes > 0);
    assert!(vm.join("macos.qcow2").is_file(), "Protected VM was deleted!");
    assert!(!hp.claude_versions.join("2.1.332").exists());
    assert!(hp.claude_versions.join("2.1.336").exists());
    assert!(hp.claude_versions.join("2.1.341").exists());

    let after_run1 = tree_snapshot(&home);
    let ctx2 = make_test_ctx(&home, CleanupTier::Deep, false);
    let r2_v = task_cleanup_versioned_tools(&ctx2);
    let r2_s = task_cleanup_safe_caches_and_tmp(&ctx2);
    let r2_d = task_cleanup_deep_builds_and_worktrees(&ctx2);
    assert_eq!(r2_v.reclaimed_bytes + r2_s.reclaimed_bytes + r2_d.reclaimed_bytes, 0);
    assert_eq!(tree_snapshot(&home), after_run1);
}

#[test]
fn test_five_gate_git_worktree_matrix_real_git() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let bare = home.join(".bare").join("lab-setup.git");
    let repo = home.join("Desktop").join("Workspace").join("sigtunnel").join("lab-setup");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };

    assert!(Command::new("git").args(["init", "--bare", &bare.to_string_lossy()]).status().unwrap().success());
    git(&repo, &["init", "-b", "dev"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "init"]);
    git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    git(&repo, &["push", "-u", "origin", "dev"]);

    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    let rtb = ctx.hp.claude_run_tools_build.clone();
    fs::create_dir_all(&rtb).unwrap();

    let wt_clean = rtb.join("wt-clean");
    let wt_dirty = rtb.join("wt-dirty");
    let wt_unmerged = rtb.join("wt-unmerged");
    let wt_locked = rtb.join("wt-locked");
    for wt in [&wt_clean, &wt_dirty, &wt_unmerged, &wt_locked] {
        git(&repo, &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"]);
    }
    fs::write(wt_dirty.join("wip.txt"), "dirty\n").unwrap();
    git(&wt_unmerged, &["checkout", "-b", "unmerged-feat"]);
    fs::write(wt_unmerged.join("feat.txt"), "important\n").unwrap();
    git(&wt_unmerged, &["add", "feat.txt"]);
    git(&wt_unmerged, &["commit", "-m", "unmerged"]);
    git(&repo, &["worktree", "lock", &wt_locked.to_string_lossy()]);

    let res = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert_eq!(res.status, Status::Cleaned);
    assert!(!wt_clean.exists(), "Clean+merged worktree was not removed!");
    assert!(wt_dirty.exists(), "Dirty worktree was deleted!");
    assert!(wt_unmerged.exists(), "Unmerged worktree was deleted!");
    assert!(wt_locked.exists(), "Locked worktree was deleted!");
}

#[test]
fn test_task_registry_and_filters() {
    let reg = build_task_registry();
    assert_eq!(reg.len(), 38);
    let args = CliArgs::parse_from(["ai-control-updater", "--only", "nonexistent-xyz"]);
    assert!(select_tasks(&reg, &args).is_err());

    let args_ok = CliArgs::parse_from(["ai-control-updater", "--cleanup-only", "--cleanup", "deep"]);
    let sel = select_tasks(&reg, &args_ok).unwrap();
    assert_eq!(sel.len(), 5);
    assert!(sel.iter().all(|s| s.is_cleanup));
}

#[test]
fn test_parallel_apparent_size_and_mtime() {
    let td = TempDir::new().unwrap();
    let d1 = td.path().join("a");
    let d2 = td.path().join("b");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    let mut f1 = File::create(d1.join("f1")).unwrap();
    f1.write_all(&vec![b'x'; 4096]).unwrap();
    let mut f2 = File::create(d2.join("f2")).unwrap();
    f2.write_all(&vec![b'y'; 8192]).unwrap();
    assert_eq!(apparent_size_bytes(td.path()), 4096 + 8192);
    assert!(newest_mtime_age_days(td.path()) < 0.01);
}

#[test]
fn test_rpmvercmp_evr_semantics() {
    use std::cmp::Ordering;
    assert_eq!(rpmvercmp_evr("1.0-1.fc45", "1.0-2.fc45"), Ordering::Less);
    assert_eq!(rpmvercmp_evr("1.0-1.fc45", "1.0-1.fc45"), Ordering::Equal);
    assert_eq!(rpmvercmp_evr("1:1.0-1", "0:9.9-9"), Ordering::Greater);
    assert_eq!(rpmvercmp_evr("1.0~rc1-1", "1.0-1"), Ordering::Less);
    assert_eq!(rpmvercmp_evr("1.0^20260101-1", "1.0-1"), Ordering::Greater);
    assert_eq!(rpmvercmp_evr("1.01-1", "1.1-1"), Ordering::Equal);
    assert_eq!(rpmvercmp_evr("6.2.1-1.fc45", "6.2.0-1.fc45"), Ordering::Greater);
}

#[test]
fn test_unresolved_var_tmp_git_worktree_kept_never_deleted() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let wt = ctx.hp.var_tmp.join("claude-orphan-wt");
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), "gitdir: /nonexistent/repo/.git/worktrees/orphan\n").unwrap();
    fs::write(wt.join("uncommitted.rs"), "fn important() {}\n").unwrap();

    // Backdate mtime by 10 days using touch -d
    let old_ts = "202001010000";
    for p in [&wt.join(".git"), &wt.join("uncommitted.rs"), &wt] {
        let _ = Command::new("touch").args(["-t", old_ts]).arg(p).status();
    }

    let res = task_cleanup_safe_caches_and_tmp(&ctx);
    assert!(
        wt.join("uncommitted.rs").is_file(),
        "Unresolved /var/tmp worktree was deleted instead of kept!"
    );
    assert!(
        res.notes.iter().any(|n| n.contains("Kept") && n.contains("claude-orphan-wt")),
        "Expected keep-and-report note, got: {:?}",
        res.notes
    );
}

#[test]
fn test_process_group_timeout_kills_grandchild() {
    let t0 = std::time::Instant::now();
    // Spawn a shell that forks a background `sleep 30` inheriting stdout/stderr pipes
    let res = run_cmd(
        &["sh", "-c", "sleep 30 & wait"],
        1.2,
        None,
        None,
        None,
        None,
        1.0,
    );
    assert_eq!(res.code, 124);
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(4),
        "run_cmd hung on grandchild holding pipe: {:?}",
        t0.elapsed()
    );
}

#[test]
fn test_newest_mtime_detects_deep_cargo_deps() {
    let td = TempDir::new().unwrap();
    let target = td.path().join("target");
    let deps = target.join("debug").join("deps");
    fs::create_dir_all(&deps).unwrap();
    let artifact = deps.join("libfoo.rlib");
    fs::write(&artifact, b"fresh").unwrap();

    // Backdate parent dirs `target/` and `target/debug/` to 2020 while keeping `deps/libfoo.rlib` fresh
    for d in [&target, &target.join("debug"), &deps] {
        let _ = Command::new("touch").args(["-t", "202001010000"]).arg(d).status();
    }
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
        "Deferred recent scratch with 0 reclaimable bytes must not report Available: {:?}",
        res
    );
}
