mod cleaner_tests;
mod cleanup_policy_tests;
mod concurrency_tests;
mod security_tests;

use crate::cleaner::{SafeCleaner, apparent_size_bytes, newest_mtime_age_days};
use crate::ctx::{InheritedPath, RunContext};
use crate::model::{CleanupTier, CliArgs, fmt_bytes, rpmvercmp_evr, ver_cmp};
use crate::paths::{
    HostPaths, build_canonical_env, build_canonical_env_from_raw, build_protected_paths,
};
use crate::sys::{
    BtrfsProbe, CancelToken, ConcurrencyBudget, Console, HttpClient, InstanceLock, SudoSession,
    gpg::verify_gpg_validsig_stdout,
};
use crate::tasks::ai_tools::rex::select_rex_linux_artifact;
use crate::tasks::clis::android::parse_android_sdk_updates;
use crate::tasks::{build_task_registry, select_tasks};
use clap::Parser;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

pub(crate) fn make_test_ctx(home: &Path, cleanup: CleanupTier, dry_run: bool) -> RunContext {
    make_test_ctx_with_workers(home, cleanup, dry_run, 4)
}

pub(crate) fn make_test_ctx_with_workers(
    home: &Path,
    cleanup: CleanupTier,
    dry_run: bool,
    workers: usize,
) -> RunContext {
    let hp = HostPaths::for_home(Some(home.to_path_buf()));
    let mut env = build_canonical_env(&hp);
    // Keep tests 100% hermetic: only system /usr/bin:/bin on PATH (never touch host uv/npm/etc.)
    env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    env.insert("HOME".to_string(), hp.home.to_string_lossy().to_string());
    let console = Arc::new(Console::new(false, true, false, false, None).unwrap());
    let sudo = Arc::new(SudoSession::new(false));
    let cancel = CancelToken::new();
    let cleaner = SafeCleaner::new(
        build_protected_paths(&hp),
        env.clone(),
        Arc::clone(&console),
        dry_run,
        Arc::clone(&cancel),
    );
    let mut args = CliArgs::parse_from(["ai-control-updater", "--log-file", "none"]);
    args.cleanup_arg = Some(cleanup);
    args.dry_run = dry_run;
    args.workers = workers.max(1);
    let budget = ConcurrencyBudget::new(args.workers);
    let http = HttpClient::new().with_concurrency(Arc::clone(&budget), Arc::clone(&cancel));
    RunContext::new(
        args,
        hp,
        HashMap::new(),
        env,
        InheritedPath::Present("/usr/bin:/bin".to_string()),
        console,
        sudo,
        cleaner,
        http,
        cancel,
        budget,
        Arc::new(BtrfsProbe::new()),
    )
}

/// Build a test `RunContext` through the REAL production `build_canonical_env_from_raw()` path
/// while preserving `raw_inherited_path` captured BEFORE canonicalization (R25-01).
pub(crate) fn make_test_ctx_from_raw_path(
    home: &Path,
    cleanup: CleanupTier,
    dry_run: bool,
    raw_path: InheritedPath,
) -> RunContext {
    let hp = HostPaths::for_home(Some(home.to_path_buf()));
    let mut raw_env = HashMap::new();
    raw_env.insert("HOME".to_string(), hp.home.to_string_lossy().to_string());
    if let InheritedPath::Present(ref p) = raw_path {
        raw_env.insert("PATH".to_string(), p.clone());
    }
    let mut env = build_canonical_env_from_raw(&hp, raw_env);
    env.insert("HOME".to_string(), hp.home.to_string_lossy().to_string());
    let console = Arc::new(Console::new(false, true, false, false, None).unwrap());
    let sudo = Arc::new(SudoSession::new(false));
    let cancel = CancelToken::new();
    let cleaner = SafeCleaner::new(
        build_protected_paths(&hp),
        env.clone(),
        Arc::clone(&console),
        dry_run,
        Arc::clone(&cancel),
    );
    let mut args = CliArgs::parse_from(["ai-control-updater", "--log-file", "none"]);
    args.cleanup_arg = Some(cleanup);
    args.dry_run = dry_run;
    args.workers = 4;
    let budget = ConcurrencyBudget::new(args.workers);
    let http = HttpClient::new().with_concurrency(Arc::clone(&budget), Arc::clone(&cancel));
    RunContext::new(
        args,
        hp,
        HashMap::new(),
        env,
        raw_path,
        console,
        sudo,
        cleaner,
        http,
        cancel,
        budget,
        Arc::new(BtrfsProbe::new()),
    )
}

pub(crate) fn tree_snapshot(root: &Path) -> Vec<(PathBuf, u64)> {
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

pub(crate) fn backdate_2020(paths: &[&Path]) {
    for p in paths {
        let _ = Command::new("/usr/bin/touch")
            .args(["-t", "202001010000"])
            .arg(p)
            .status();
    }
}

pub(crate) fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@local")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@local")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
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
fn test_rpmvercmp_evr_semantics() {
    use std::cmp::Ordering;
    assert_eq!(rpmvercmp_evr("1.0-1.fc45", "1.0-2.fc45"), Ordering::Less);
    assert_eq!(rpmvercmp_evr("1.0-1.fc45", "1.0-1.fc45"), Ordering::Equal);
    assert_eq!(rpmvercmp_evr("1:1.0-1", "0:9.9-9"), Ordering::Greater);
    assert_eq!(rpmvercmp_evr("1.0~rc1-1", "1.0-1"), Ordering::Less);
    assert_eq!(rpmvercmp_evr("1.0^20260101-1", "1.0-1"), Ordering::Greater);
    assert_eq!(rpmvercmp_evr("1.01-1", "1.1-1"), Ordering::Equal);
    assert_eq!(
        rpmvercmp_evr("6.2.1-1.fc45", "6.2.0-1.fc45"),
        Ordering::Greater
    );
}

#[test]
fn test_gpg_validsig_subkey_primary_fingerprint_and_unpinned_reject() {
    let pinned = "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE";
    let subkey_out = format!(
        "[GNUPG:] GOODSIG 1122334455667788 Anthropic\n\
         [GNUPG:] VALIDSIG AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA 2026-01-01 1767225600 0 4 0 1 10 00 {pinned}\n"
    );
    assert!(verify_gpg_validsig_stdout(&subkey_out, pinned).is_ok());

    let bad_out = "[GNUPG:] GOODSIG 9988776655443322 Evil\n\
                   [GNUPG:] VALIDSIG BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB 2026-01-01 1767225600 0 4 0 1 10 00 CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC\n";
    assert!(verify_gpg_validsig_stdout(bad_out, pinned).is_err());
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
fn test_rex_artifact_selection_prefers_targz_and_falls_back_to_zip() {
    let both = vec![
        serde_json::json!({"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.zip", "downloadUrl": "https://x/z"}),
        serde_json::json!({"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.tar.gz", "downloadUrl": "https://x/t"}),
    ];
    let picked = select_rex_linux_artifact(&both).unwrap();
    assert_eq!(picked["filename"], "rex-linux-amd64.tar.gz");

    let zip_only = vec![
        serde_json::json!({"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.zip", "downloadUrl": "https://x/z"}),
    ];
    let picked_zip = select_rex_linux_artifact(&zip_only).unwrap();
    assert_eq!(picked_zip["filename"], "rex-linux-amd64.zip");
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
    assert!(
        upds.iter()
            .any(|u| u.contains("emulator: 37.2.12 -> 37.3.10"))
    );
    assert!(
        upds.iter()
            .any(|u| u.contains("platform-tools: 37.0.0 -> 37.0.3"))
    );
}

#[test]
fn test_task_registry_and_filters() {
    let reg = build_task_registry();
    assert_eq!(reg.len(), 38);
    let args = CliArgs::parse_from(["ai-control-updater", "--only", "nonexistent-xyz"]);
    assert!(select_tasks(&reg, &args).is_err());

    let args_ok =
        CliArgs::parse_from(["ai-control-updater", "--cleanup-only", "--cleanup", "deep"]);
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
