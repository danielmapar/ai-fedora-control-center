use crate::cleaner::ContainerEmptyOutcome;
use crate::cleaner::fd_ops::{assert_no_mount_boundary_with_table, parse_mountinfo_points};
use crate::cleaner::priv_ops::{FallbackKind, run_fd_relative_helper};
use crate::model::CleanupTier;
use crate::sys::cleanup_owned_staging_dir;
use crate::tasks::cleanup::{
    task_cleanup_deep_builds_and_worktrees, task_cleanup_safe_caches_and_tmp,
};
use crate::tests::{backdate_2020, make_test_ctx};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn test_safecleaner_ancestors_dotdot_equal_and_outside_root() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    // Ancestor roots must NEVER be deletable
    for anc in [
        &ctx.hp.home,
        &ctx.hp.cache,
        &ctx.hp.workspace,
        &ctx.hp.sigtunnel,
    ] {
        fs::create_dir_all(anc).unwrap();
        assert!(
            ctx.cleaner
                .assert_safe(anc, &[PathBuf::from("/")], false, false)
                .is_err(),
            "Ancestor {} was NOT blocked!",
            anc.display()
        );
    }

    // Legitimate allowlisted child inside ~/.cache/pip MUST be deletable
    let pip = ctx.hp.cache.join("pip");
    fs::create_dir_all(&pip).unwrap();
    let whl = pip.join("pkg.whl");
    fs::write(&whl, b"hello").unwrap();
    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete(
            &whl,
            std::slice::from_ref(&ctx.hp.cache),
            false,
            false,
            false,
        )
        .expect("Legitimate cache child must be deletable!");
    assert!(ok);
    assert_eq!(sz, 5);
    assert!(!whl.exists());

    // Equal-to-root and outside-root must be blocked
    assert!(
        ctx.cleaner
            .safe_delete(&pip, std::slice::from_ref(&pip), false, false, false)
            .is_err()
    );
    let outside = home.join("other.txt");
    fs::write(&outside, b"keep").unwrap();
    assert!(
        ctx.cleaner
            .safe_delete(
                &outside,
                std::slice::from_ref(&ctx.hp.cache),
                false,
                false,
                false
            )
            .is_err()
    );
    assert!(outside.is_file());

    // `..` traversal escaping allowed root must be refused
    let dotdot = pip.join("..").join("..").join("other.txt");
    assert!(
        ctx.cleaner
            .safe_delete(
                &dotdot,
                std::slice::from_ref(&ctx.hp.cache),
                false,
                false,
                false
            )
            .is_err()
    );
    assert!(outside.is_file());
}

#[test]
fn test_safecleaner_blocks_all_protected_subtrees_and_symlink_escape() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    let protected_subtrees = [
        ctx.hp.local_share.join("mytakes-macos"),
        ctx.hp.local_share.join("sigtunnel-secret-guards"),
        ctx.hp.local_share.join("keyrings"),
        ctx.hp.local_share.join("ai-memory"),
        ctx.hp.local_share.join("whatsapp-web"),
        ctx.hp.local_share.join("sigtunnel-login"),
        ctx.hp.home.join(".ssh"),
        ctx.hp.home.join(".gnupg"),
        ctx.hp.home.join(".aws"),
        ctx.hp.home.join(".pki"),
        ctx.hp.home.join(".config").join("1Password"),
        ctx.hp
            .home
            .join(".config")
            .join("one-password-service-account"),
        ctx.hp.home.join(".config").join("google-chrome"),
        ctx.hp.home.join(".mozilla"),
        ctx.hp.home.join(".claude").join("skills"),
        ctx.hp.home.join(".agents").join("skills"),
        ctx.hp.cache.join("ms-playwright"),
        ctx.hp.home.join("Documents"),
        ctx.hp.home.join("Pictures"),
        ctx.hp.home.join("Videos"),
        ctx.hp.home.join("Music"),
        ctx.hp.home.join(".android").join("avd"),
        ctx.hp.android_sdk.clone(),
        ctx.hp.workspace.join("iphone-backup"),
        ctx.hp.workspace.join("pi-backups"),
    ];
    for dir in &protected_subtrees {
        fs::create_dir_all(dir).unwrap();
        let sentinel = dir.join("sentinel.dat");
        fs::write(&sentinel, b"PROTECTED").unwrap();
        assert!(
            ctx.cleaner
                .safe_delete(&sentinel, std::slice::from_ref(&home), false, false, false)
                .is_err(),
            "Protected subtree {} was NOT blocked!",
            dir.display()
        );
        assert!(sentinel.is_file());
    }

    // Symlink inside cache pointing to VM must be refused when allow_symlink=false
    let vm_file = ctx
        .hp
        .local_share
        .join("mytakes-macos")
        .join("sentinel.dat");
    let cache_dir = ctx.hp.cache.join("pip");
    fs::create_dir_all(&cache_dir).unwrap();
    let escape = cache_dir.join("escape-link");
    symlink(&vm_file, &escape).unwrap();
    assert!(
        ctx.cleaner
            .safe_delete(
                &escape,
                std::slice::from_ref(&ctx.hp.cache),
                false,
                false,
                false
            )
            .is_err()
    );
    assert!(vm_file.exists());
}

#[test]
fn test_safecleaner_blocks_redirected_intermediate_node_modules_symlink() {
    // AC-SEC-1: Untrusted `node_modules` symlink pointing outside Workspace MUST NOT be followed!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    let outside_dir = home.join("precious-outside");
    fs::create_dir_all(outside_dir.join(".cache")).unwrap();
    let sentinel = outside_dir.join(".cache").join("sentinel.txt");
    fs::write(&sentinel, b"MUST SURVIVE").unwrap();

    let repo = ctx.hp.sigtunnel.join("evil-repo");
    fs::create_dir_all(&repo).unwrap();
    symlink(&outside_dir, repo.join("node_modules")).unwrap();

    // Direct call via SafeCleaner with trusted base root MUST reject
    assert!(
        ctx.cleaner
            .safe_delete(
                &repo.join("node_modules").join(".cache"),
                std::slice::from_ref(&ctx.hp.sigtunnel),
                false,
                false,
                false,
            )
            .is_err()
    );

    // Full clean-deep run MUST leave outside sentinel completely untouched and reclaim 0 bytes
    let res = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert_eq!(res.reclaimed_bytes, 0);
    assert!(
        sentinel.is_file(),
        "Redirected node_modules/.cache deleted outside file!"
    );
}

#[test]
fn test_safecleaner_blocks_redirected_firefox_profile_symlink() {
    // AC-SEC-1: Redirected Firefox profile symlink pointing outside ~/.cache MUST NOT be followed!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let outside = home.join("precious-profile");
    fs::create_dir_all(outside.join("cache2")).unwrap();
    let sentinel = outside.join("cache2").join("important.bin");
    fs::write(&sentinel, b"KEEP ME").unwrap();

    let ff = ctx.hp.cache.join("mozilla").join("firefox");
    fs::create_dir_all(&ff).unwrap();
    symlink(&outside, ff.join("prof.default-release")).unwrap();

    let res = task_cleanup_safe_caches_and_tmp(&ctx);
    assert_eq!(res.reclaimed_bytes, 0);
    assert!(
        sentinel.is_file(),
        "Redirected Firefox profile symlink deleted outside file!"
    );
}

#[test]
fn test_safecleaner_blocks_symlink_inside_deleted_subtree() {
    // AC-SEC-1/AC-SEC-5: Symlink placed inside a target directory must ONLY unlink the symlink itself,
    // never descend into its external target!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let outside = home.join("victim-dir");
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("keep.txt");
    fs::write(&sentinel, b"DO NOT TOUCH").unwrap();

    let cache_target = ctx.hp.cache.join("pip").join("nested-job");
    fs::create_dir_all(&cache_target).unwrap();
    fs::write(cache_target.join("ok.whl"), b"1234").unwrap();
    symlink(&outside, cache_target.join("symlink-trap")).unwrap();

    let (ok, _, _) = ctx
        .cleaner
        .safe_delete(
            &cache_target,
            std::slice::from_ref(&ctx.hp.cache),
            false,
            false,
            false,
        )
        .expect(
            "Directory containing a symlink should unlink the symlink safely without descending",
        );
    assert!(ok);
    assert!(!cache_target.exists());
    assert!(
        sentinel.is_file(),
        "Symlink inside deleted dir traversed into external victim!"
    );
}

#[test]
fn test_safecleaner_blocks_same_device_bind_mount_boundary() {
    // AC-SEC-1: Same-device bind mount inside target or ancestor MUST fail closed via mountinfo!
    let fake_mountinfo = "\
22 1 0:21 / / rw,relatime - btrfs /dev/nvme0n1p3 rw
105 22 0:21 /home/user/vault /home/user/.cache/pip/bound-vault rw,relatime - btrfs /dev/nvme0n1p3 rw
";
    let mounts = parse_mountinfo_points(fake_mountinfo).unwrap();
    assert!(
        mounts
            .iter()
            .any(|p| p == &PathBuf::from("/home/user/.cache/pip/bound-vault"))
    );
    let root = PathBuf::from("/home/user/.cache");
    let target = PathBuf::from("/home/user/.cache/pip");
    let err = assert_no_mount_boundary_with_table(&root, &target, fake_mountinfo);
    assert!(
        err.is_err(),
        "Expected same-device bind mount inside target to be rejected!"
    );

    let safe_target = PathBuf::from("/home/user/.cache/other-dir");
    assert!(assert_no_mount_boundary_with_table(&root, &safe_target, fake_mountinfo).is_ok());
}

#[test]
fn test_safecleaner_fails_closed_on_unreadable_descendant_dir() {
    // AC-SEC-1: Unreadable descendant dir (`chmod 0o000`) MUST fail closed with 0 bytes reclaimed!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let target = ctx.hp.cache.join("pip").join("unreadable-case");
    let locked = target.join("secret-sub");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("data.bin"), b"12345678").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let res = ctx.cleaner.safe_delete(
        &target,
        std::slice::from_ref(&ctx.hp.cache),
        false,
        false,
        false,
    );

    // Restore permissions BEFORE assertions so TempDir always cleans up cleanly
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
    assert!(
        res.is_err(),
        "Expected unreadable descendant dir to fail closed!"
    );
    assert!(locked.join("data.bin").is_file());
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
        .safe_delete(
            &live_link,
            std::slice::from_ref(&ctx.hp.trash),
            true,
            false,
            false,
        )
        .unwrap();
    let (ok2, _, _) = ctx
        .cleaner
        .safe_delete(
            &dangling,
            std::slice::from_ref(&ctx.hp.trash),
            true,
            false,
            false,
        )
        .unwrap();
    assert!(ok1 && ok2);
    assert!(fs::symlink_metadata(&live_link).is_err());
    assert!(fs::symlink_metadata(&dangling).is_err());
    assert!(
        precious.is_file(),
        "Symlink target in Documents was deleted!"
    );
}

#[test]
fn test_safecleaner_live_open_fd_blocks_then_succeeds_after_exit() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let dir = ctx.hp.cache.join("pip").join("busy-dir");
    fs::create_dir_all(&dir).unwrap();
    let held = dir.join("held.bin");
    fs::write(&held, b"in-use").unwrap();

    // Spawn a child holding an open FD on `held.bin`
    let mut child = Command::new("/usr/bin/python3")
        .args([
            "-c",
            "import sys, time; f=open(sys.argv[1],'rb'); print('READY', flush=True); time.sleep(30)",
            &held.to_string_lossy(),
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait until child prints READY so FD is guaranteed open
    {
        use std::io::{BufRead, BufReader};
        let mut line = String::new();
        let mut rdr = BufReader::new(child.stdout.take().unwrap());
        let _ = rdr.read_line(&mut line);
        assert!(line.contains("READY"));
    }

    let blocked = ctx.cleaner.safe_delete(
        &held,
        std::slice::from_ref(&ctx.hp.cache),
        false,
        false,
        false,
    );
    assert!(blocked.is_err(), "Expected open FD to block safe_delete!");
    assert!(held.is_file());

    // Kill and reap holder; targeted PID re-check allows immediate deletion without waiting for TTL!
    let _ = child.kill();
    let _ = child.wait();
    thread::sleep(Duration::from_millis(20));

    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete(
            &held,
            std::slice::from_ref(&ctx.hp.cache),
            false,
            false,
            false,
        )
        .expect("Deletion should succeed once holder process exits!");
    assert!(ok);
    assert_eq!(sz, 6);
    assert!(!held.exists());
}

#[test]
fn test_safecleaner_200_file_delete_uses_at_most_two_proc_scans() {
    // AC-SPD-4: OpenHandlesSnapshot 500ms TTL cache prevents O(N) /proc rescans per file!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let batch_dir = ctx.hp.cache.join("pip").join("batch-200");
    fs::create_dir_all(&batch_dir).unwrap();
    let mut files = Vec::with_capacity(200);
    for i in 0..200 {
        let p = batch_dir.join(format!("item-{i:03}.whl"));
        fs::write(&p, b"wheel-bytes").unwrap();
        files.push(p);
    }

    for f in &files {
        let (ok, _, _) = ctx
            .cleaner
            .safe_delete(f, std::slice::from_ref(&ctx.hp.cache), false, false, false)
            .unwrap();
        assert!(ok);
    }
    let scans = ctx.cleaner.open_handles_scan_count();
    assert!(
        scans <= 2,
        "Expected <= 2 /proc open-handle scans for 200 deletes, got {scans}"
    );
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
fn test_r2_02_fallback_helper_blocks_replacement_unreadable_mount_and_preserves_non_utf8() {
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    fs::create_dir_all(&pip).unwrap();

    // 1. Non-UTF-8 raw filename bytes preserved cleanly in BOTH SafeCleaner and FD-relative helper!
    let raw_name_a = OsStr::from_bytes(b"bad-\xff\xfe-direct.whl");
    let raw_path_a = pip.join(raw_name_a);
    fs::write(&raw_path_a, b"raw-bytes").unwrap();
    let (ok_a, sz_a, _) = ctx
        .cleaner
        .safe_delete(
            &raw_path_a,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .expect("SafeCleaner must preserve raw non-UTF-8 filename bytes!");
    assert!(ok_a && sz_a == 9 && fs::symlink_metadata(&raw_path_a).is_err());

    let raw_name_b = OsStr::from_bytes(b"bad-\xff\xfe-helper.whl");
    let raw_path_b = pip.join(raw_name_b);
    let sibling = pip.join("sibling-keep.whl");
    fs::write(&raw_path_b, b"helper-raw").unwrap();
    fs::write(&sibling, b"KEEP").unwrap();
    let st_b = fs::symlink_metadata(&raw_path_b).unwrap();
    run_fd_relative_helper(
        &[],
        &cache_root,
        &PathBuf::from("pip").join(raw_name_b),
        st_b.dev(),
        st_b.ino(),
        st_b.mtime(),
        st_b.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .expect("FD-relative fallback helper must preserve raw non-UTF-8 filename bytes!");
    assert!(fs::symlink_metadata(&raw_path_b).is_err());
    assert!(sibling.is_file());

    // 2. Concurrent inode replacement (TOCTOU swap) -> helper REJECTS and outside sentinel survives!
    let outside = home.join("outside-victim");
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel.dat");
    fs::write(&sentinel, b"DO NOT DELETE").unwrap();

    let swap_dir = pip.join("swap-target");
    fs::create_dir_all(&swap_dir).unwrap();
    let orig_st = fs::symlink_metadata(&swap_dir).unwrap();
    fs::remove_dir(&swap_dir).unwrap();
    symlink(&outside, &swap_dir).unwrap();
    let swap_res = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/swap-target"),
        orig_st.dev(),
        orig_st.ino(),
        orig_st.mtime(),
        orig_st.mtime_nsec() as u64,
        FallbackKind::Dir,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    );
    assert!(
        swap_res.is_err(),
        "FD-relative helper MUST reject replaced target!"
    );
    assert!(sentinel.is_file(), "Outside sentinel was touched on swap!");
    let _ = fs::remove_file(&swap_dir);

    // 3. Unreadable descendant fails closed EVEN with allow_subuid=true AND in dry-run AND in helper!
    let unread_dir = pip.join("unreadable-subuid");
    let locked = unread_dir.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("secret.bin"), b"123456").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let dry_ctx = make_test_ctx(&home, CleanupTier::Deep, true);
    let dry_res = dry_ctx.cleaner.safe_delete(
        &unread_dir,
        std::slice::from_ref(&cache_root),
        false,
        true,
        false,
    );
    let live_res = ctx.cleaner.safe_delete(
        &unread_dir,
        std::slice::from_ref(&cache_root),
        false,
        true,
        false,
    );
    let u_st = fs::symlink_metadata(&unread_dir).unwrap();
    let helper_unread = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/unreadable-subuid"),
        u_st.dev(),
        u_st.ino(),
        u_st.mtime(),
        u_st.mtime_nsec() as u64,
        FallbackKind::Dir,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    );
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
    assert!(
        dry_res.is_err(),
        "Dry-run with allow_subuid must fail closed on unreadable dir!"
    );
    assert!(
        live_res.is_err(),
        "Live allow_subuid must fail closed on unreadable dir!"
    );
    assert!(
        helper_unread.is_err(),
        "Helper must fail closed on unreadable dir!"
    );
    assert!(locked.join("secret.bin").is_file());

    // 4. Same-device mount boundary inside target rejected by FD-relative helper!
    let bound_dir = pip.join("bound-sub");
    fs::create_dir_all(&bound_dir).unwrap();
    let bound_sentinel = bound_dir.join("keep.dat");
    fs::write(&bound_sentinel, b"BOUND").unwrap();
    let b_st = fs::symlink_metadata(&bound_dir).unwrap();
    let fake_mi = td.path().join("fake-mountinfo");
    fs::write(
        &fake_mi,
        format!(
            "22 1 0:21 / / rw - btrfs /dev/nvme0n1 rw\n\
             99 22 0:21 /vault {} rw - btrfs /dev/nvme0n1 rw\n",
            bound_dir.display()
        ),
    )
    .unwrap();
    let mi_res = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/bound-sub"),
        b_st.dev(),
        b_st.ino(),
        b_st.mtime(),
        b_st.mtime_nsec() as u64,
        FallbackKind::Dir,
        &[],
        false,
        None,
        None,
        &fake_mi,
        &ctx.env,
        None,
        None,
    );
    assert!(mi_res.is_err(), "Helper MUST reject mount boundary!");
    assert!(bound_sentinel.is_file());

    // 5. Privileged sudo deletion outside allowlisted system cache roots is refused immediately!
    let priv_res = ctx.cleaner.safe_delete(
        &sibling,
        std::slice::from_ref(&cache_root),
        false,
        false,
        true,
    );
    assert!(
        priv_res.is_err(),
        "use_sudo outside allowlisted roots must be refused!"
    );
    assert!(sibling.is_file());
}

#[test]
fn test_r10_05_r10_09_streaming_dir_cap_and_inventory_verified_toctou_races() {
    // R10-09: Streaming `read_dir_entry_names` enforces `max_entries` mid-stream and aborts
    //         IMMEDIATELY on entry `limit + 1` without loading unbounded entries into memory!
    // R10-05: `safe_delete_aged_no_git` uses inventory-verified `remove_inspected_dir_contents_fd`
    //         so ANY new file, replaced child inode/type, nested `.git`, or modified top-level file
    //         appearing between inspection and removal ABORTS immediately and SURVIVES untouched!
    use crate::cleaner::fd_ops::{FdRemoveError, open_trusted_root_fd, read_dir_entry_names};
    use crate::tests::backdate_2020;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let var_tmp = ctx.hp.var_tmp.clone();
    fs::create_dir_all(&var_tmp).unwrap();

    // --- R10-09: Streaming entry limit aborts immediately on entry `limit + 1` ---
    let many_dir = var_tmp.join("site-streaming-cap");
    fs::create_dir_all(&many_dir).unwrap();
    for i in 0..250 {
        fs::write(many_dir.join(format!("entry-{i:03}.tmp")), b"x").unwrap();
    }
    let (many_fd, _) = open_trusted_root_fd(&many_dir).unwrap();
    assert!(
        matches!(
            read_dir_entry_names(&many_fd, Some(5)),
            Err(FdRemoveError::EntryLimitExceeded(5))
        ),
        "R10-09: streaming read_dir_entry_names MUST abort immediately at limit=5!"
    );
    let empty_dir = var_tmp.join("site-empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let (empty_fd, _) = open_trusted_root_fd(&empty_dir).unwrap();
    assert!(read_dir_entry_names(&empty_fd, Some(0)).unwrap().is_empty());
    fs::write(empty_dir.join("one.tmp"), b"1").unwrap();
    assert!(matches!(
        read_dir_entry_names(&empty_fd, Some(0)),
        Err(FdRemoveError::EntryLimitExceeded(0))
    ));

    // --- R10-05 Case 1: Fresh file created inside inspected dir between inspection & deletion ---
    let d1 = var_tmp.join("site-race-new");
    let d1_sub = d1.join("sub");
    fs::create_dir_all(&d1_sub).unwrap();
    let d1_old = d1_sub.join("old.txt");
    fs::write(&d1_old, b"old").unwrap();
    backdate_2020(&[&d1_old, &d1_sub, &d1]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let late = root.join("sub").join("fresh.txt");
        fs::write(&late, b"NEVER DELETE ME").unwrap();
    });
    let err1 = ctx
        .cleaner
        .safe_delete_aged_no_git(&d1, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err1.message.contains("uninspected")
            || err1.message.contains("modification")
            || err1.message.contains("modified"),
        "Case 1 expected race rejection, got: {err1}"
    );
    assert_eq!(
        fs::read_to_string(d1_sub.join("fresh.txt")).unwrap(),
        "NEVER DELETE ME",
        "R10-05 Case 1: freshly created file MUST survive!"
    );

    // --- R10-05 Case 2: Inspected child replaced with a new directory / different inode ---
    let d2 = var_tmp.join("site-race-swap");
    let d2_sub = d2.join("sub");
    fs::create_dir_all(&d2_sub).unwrap();
    let d2_victim = d2_sub.join("victim.txt");
    fs::write(&d2_victim, b"old-file").unwrap();
    backdate_2020(&[&d2_victim, &d2_sub, &d2]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let sub = root.join("sub");
        let victim = sub.join("victim.txt");
        fs::remove_file(&victim).unwrap();
        fs::create_dir(&victim).unwrap();
        let precious = victim.join("precious.dat");
        fs::write(&precious, b"SWAP SURVIVES").unwrap();
        // Backdate `sub` AND `root` so rejection MUST come from child inode/type verification!
        backdate_2020(&[&precious, &victim, &sub, root]);
    });
    let err2 = ctx
        .cleaner
        .safe_delete_aged_no_git(&d2, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err2.message.contains("replacement") || err2.message.contains("modified"),
        "Case 2 expected replacement rejection, got: {err2}"
    );
    assert_eq!(
        fs::read_to_string(d2_victim.join("precious.dat")).unwrap(),
        "SWAP SURVIVES",
        "R10-05 Case 2: replacement directory/file MUST survive!"
    );

    // --- R10-05 Case 3: Nested `.git` repo created/moved in between inspection & deletion ---
    let d3 = var_tmp.join("site-race-git");
    let d3_sub = d3.join("sub");
    fs::create_dir_all(&d3_sub).unwrap();
    let d3_old = d3_sub.join("old.txt");
    fs::write(&d3_old, b"old").unwrap();
    backdate_2020(&[&d3_old, &d3_sub, &d3]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let sub = root.join("sub");
        let git_dir = sub.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        let head = git_dir.join("HEAD");
        fs::write(&head, b"ref: refs/heads/main\n").unwrap();
        // Even backdating `sub` & `root` cannot bypass inventory verification!
        backdate_2020(&[&head, &git_dir, &sub, root]);
    });
    let err3 = ctx
        .cleaner
        .safe_delete_aged_no_git(&d3, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err3.message.contains("uninspected") || err3.message.contains("modified"),
        "Case 3 expected uninspected entry rejection, got: {err3}"
    );
    assert!(
        d3_sub.join(".git").join("HEAD").is_file(),
        "R10-05 Case 3: nested .git raced in after inspection MUST survive!"
    );

    // --- R10-05 Case 4: Top-level file modified in place between inspection & unlink ---
    let f4 = var_tmp.join("site-race-file.tmp");
    fs::write(&f4, b"old").unwrap();
    backdate_2020(&[&f4]);
    ctx.cleaner.set_after_inspect_hook(|p| {
        fs::write(p, b"FRESH CONTENT").unwrap();
    });
    let err4 = ctx
        .cleaner
        .safe_delete_aged_no_git(&f4, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err4.message.contains("modification") || err4.message.contains("replacement"),
        "Case 4 expected modification rejection, got: {err4}"
    );
    assert_eq!(fs::read_to_string(&f4).unwrap(), "FRESH CONTENT");

    // --- R10-05 Case 5: Positive control — untouched backdated dir is cleanly deleted ---
    let d5 = var_tmp.join("site-race-clean");
    let d5_sub = d5.join("sub");
    fs::create_dir_all(&d5_sub).unwrap();
    let d5_old = d5_sub.join("old.txt");
    fs::write(&d5_old, b"clean-delete-bytes").unwrap();
    backdate_2020(&[&d5_old, &d5_sub, &d5]);

    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete_aged_no_git(&d5, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap();
    assert!(ok);
    assert_eq!(sz, b"clean-delete-bytes".len() as u64);
    assert!(!d5.exists());
}

#[test]
fn test_r11_04_outer_directory_rename_before_descent_preserves_all_contents() {
    // R11-04: If an external process renames the inspected outer directory to a non-candidate path
    // between inspection and deletion (either leaving the slot absent or replacing it with a new
    // directory), `safe_delete_aged_no_git` MUST abort BEFORE descending into contents — preserving
    // 100% of the renamed directory's files AND leaving zero `.ai-control-rm-*` quarantine dirs!
    use crate::tests::backdate_2020;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let var_tmp = ctx.hp.var_tmp.clone();
    fs::create_dir_all(&var_tmp).unwrap();

    // Case 1: Outer dir renamed away (original path becomes ENOENT)
    let orig1 = var_tmp.join("site-preview");
    let orig1_sub = orig1.join("sub");
    fs::create_dir_all(&orig1_sub).unwrap();
    let orig1_doc = orig1_sub.join("doc.txt");
    fs::write(&orig1_doc, b"KEEP MY RENAMED DIR").unwrap();
    backdate_2020(&[&orig1_doc, &orig1_sub, &orig1]);

    let kept1 = var_tmp.join("site-preview-kept");
    let kept1_hook = kept1.clone();
    ctx.cleaner.set_after_inspect_hook(move |p| {
        fs::rename(p, &kept1_hook).unwrap();
    });
    let err1 = ctx
        .cleaner
        .safe_delete_aged_no_git(&orig1, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err1.message.contains("moved") || err1.message.contains("vanished"),
        "Case 1 expected outer move refusal, got: {err1}"
    );
    assert_eq!(
        fs::read_to_string(kept1.join("sub").join("doc.txt")).unwrap(),
        "KEEP MY RENAMED DIR",
        "R11-04 Case 1: ALL contents of renamed directory MUST survive untouched!"
    );

    // Case 2: Outer dir renamed away AND original path replaced by a brand-new directory
    let orig2 = var_tmp.join("site-preview-2");
    let orig2_sub = orig2.join("sub");
    fs::create_dir_all(&orig2_sub).unwrap();
    let orig2_doc = orig2_sub.join("doc.txt");
    fs::write(&orig2_doc, b"ORIGINAL KEPT").unwrap();
    backdate_2020(&[&orig2_doc, &orig2_sub, &orig2]);

    let kept2 = var_tmp.join("site-preview-2-kept");
    let kept2_hook = kept2.clone();
    ctx.cleaner.set_after_inspect_hook(move |p| {
        fs::rename(p, &kept2_hook).unwrap();
        fs::create_dir_all(p).unwrap();
        fs::write(p.join("new.txt"), b"BRAND NEW DIR").unwrap();
        backdate_2020(&[&p.join("new.txt"), p]);
    });
    let err2 = ctx
        .cleaner
        .safe_delete_aged_no_git(&orig2, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err2.message.contains("replaced") || err2.message.contains("moved"),
        "Case 2 expected outer replacement refusal, got: {err2}"
    );
    assert_eq!(
        fs::read_to_string(kept2.join("sub").join("doc.txt")).unwrap(),
        "ORIGINAL KEPT",
        "R11-04 Case 2: original renamed dir contents MUST survive untouched!"
    );
    assert_eq!(
        fs::read_to_string(orig2.join("new.txt")).unwrap(),
        "BRAND NEW DIR",
        "R11-04 Case 2: replacement dir contents MUST survive untouched!"
    );

    // Verify ZERO leftover `.ai-control-rm-*` quarantine directories remain!
    let leftover_quarantine: Vec<_> = fs::read_dir(&var_tmp)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-")
        })
        .collect();
    assert!(
        leftover_quarantine.is_empty(),
        "Zero quarantine leftovers should remain: {leftover_quarantine:?}"
    );
}

#[test]
fn test_r12_03_pinned_approved_container_rejects_injected_aged_entry_and_git_leaf() {
    // R12-03: `inspect_aged_no_git_root()` pins the open container FD + exact bounded inventory
    // (`ApprovedScratchContainer`) and `empty_approved_scratch_container()` reuses ONLY that
    // inventory (ZERO second `fs::read_dir()`), rejecting injected aged entries AND `.git` leaves!
    use crate::tests::backdate_2020;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    // 1. Direct `.git` leaf rejected by BOTH `safe_delete_aged_no_git` and `inspect_aged_no_git_root`
    let direct_git = home.join(".tmp_op").join(".git");
    fs::create_dir_all(&direct_git).unwrap();
    let direct_head = direct_git.join("HEAD");
    fs::write(&direct_head, b"ref: refs/heads/main\n").unwrap();
    backdate_2020(&[&direct_head, &direct_git, &home.join(".tmp_op")]);

    let leaf_err = ctx
        .cleaner
        .safe_delete_aged_no_git(&direct_git, std::slice::from_ref(&home), 3.0, false)
        .unwrap_err();
    assert!(
        leaf_err.message.contains(".git"),
        "Direct .git leaf MUST be refused: {leaf_err}"
    );
    assert!(direct_head.is_file());
    fs::remove_dir_all(&direct_git).unwrap();

    // 2. Injecting a new backdated aged entry between root approval and container emptying aborts
    //    with ZERO entries deleted!
    let container = home.join(".tmp_op");
    let old_file = container.join("old.dat");
    fs::write(&old_file, b"original-old").unwrap();
    backdate_2020(&[&old_file, &container]);

    let approved1 = ctx
        .cleaner
        .inspect_aged_no_git_root(&container, std::slice::from_ref(&home), 3.0)
        .unwrap()
        .expect("aged clean container should be approved");
    ctx.cleaner.set_after_inspect_hook(|root| {
        let injected = root.join("injected-aged.dat");
        fs::write(&injected, b"SNEAKY AGED ENTRY").unwrap();
        // Backdate BOTH injected file AND container so rejection MUST come from inventory mismatch!
        backdate_2020(&[&injected, root]);
    });
    let err1 = ctx
        .cleaner
        .empty_approved_scratch_container(&approved1)
        .unwrap_err();
    assert!(
        err1.message.contains("uninspected") || err1.message.contains("modified"),
        "Injected aged entry MUST abort container emptying: {err1}"
    );
    assert!(
        old_file.is_file(),
        "Original entry must remain untouched when aborting!"
    );
    assert_eq!(
        fs::read_to_string(container.join("injected-aged.dat")).unwrap(),
        "SNEAKY AGED ENTRY"
    );
    fs::remove_file(container.join("injected-aged.dat")).unwrap();
    backdate_2020(&[&old_file, &container]);

    // 3. Injecting a `.git` dir directly inside the container between approval & emptying aborts!
    let approved2 = ctx
        .cleaner
        .inspect_aged_no_git_root(&container, std::slice::from_ref(&home), 3.0)
        .unwrap()
        .expect("aged clean container should be approved");
    ctx.cleaner.set_after_inspect_hook(|root| {
        let g = root.join(".git");
        fs::create_dir_all(&g).unwrap();
        let h = g.join("HEAD");
        fs::write(&h, b"ref: refs/heads/main\n").unwrap();
        backdate_2020(&[&h, &g, root]);
    });
    let err2 = ctx
        .cleaner
        .empty_approved_scratch_container(&approved2)
        .unwrap_err();
    assert!(
        err2.message.contains("uninspected") || err2.message.contains("modified"),
        "Injected .git dir MUST abort container emptying: {err2}"
    );
    assert!(old_file.is_file());
    assert!(container.join(".git").join("HEAD").is_file());
    fs::remove_dir_all(container.join(".git")).unwrap();
    backdate_2020(&[&old_file, &container]);

    // 4. Positive control: untouched approved container empties cleanly while preserving container dir
    let approved3 = ctx
        .cleaner
        .inspect_aged_no_git_root(&container, std::slice::from_ref(&home), 3.0)
        .unwrap()
        .expect("aged clean container should be approved");
    let (sz, _) = ctx
        .cleaner
        .empty_approved_scratch_container(&approved3)
        .unwrap();
    assert_eq!(sz, b"original-old".len() as u64);
    assert!(container.is_dir(), "Outer container directory must survive");
    assert!(!old_file.exists(), "Approved old child should be removed");
}

#[test]
fn test_r12_04_relocated_ancestor_parent_aborts_before_quarantine_and_preserves_contents() {
    // R12-04: If an ancestor directory relocates `parent_dir` OUTSIDE the authorized cleanup root
    // between inspection and deletion (either leaving the slot absent or replacing `parent_dir`
    // with a decoy directory of a different inode), re-resolving parent from trusted root via
    // `openat2(BENEATH|NO_SYMLINKS|NO_XDEV)` MUST abort BEFORE quarantine & preserve 100% of files!
    use crate::tests::backdate_2020;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let var_tmp = ctx.hp.var_tmp.clone();
    let docs = home.join("Documents");
    fs::create_dir_all(&var_tmp).unwrap();
    fs::create_dir_all(&docs).unwrap();

    // Case 1: Ancestor `work-parent` moved out of `var_tmp` into `~/Documents/work-parent`
    let parent1 = var_tmp.join("work-parent");
    let target1 = parent1.join("site-target");
    let sub1 = target1.join("sub");
    fs::create_dir_all(&sub1).unwrap();
    let file1 = sub1.join("important.txt");
    fs::write(&file1, b"OUTSIDE ROOT MUST SURVIVE").unwrap();
    backdate_2020(&[&file1, &sub1, &target1, &parent1]);

    let moved_parent1 = docs.join("work-parent");
    let p1_src = parent1.clone();
    let p1_dst = moved_parent1.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::rename(&p1_src, &p1_dst).unwrap();
    });
    let err1 = ctx
        .cleaner
        .safe_delete_aged_no_git(&target1, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err1.message.contains("no longer reachable") || err1.message.contains("relocated"),
        "Case 1 expected ancestor-relocation refusal, got: {err1}"
    );
    assert_eq!(
        fs::read_to_string(
            moved_parent1
                .join("site-target")
                .join("sub")
                .join("important.txt")
        )
        .unwrap(),
        "OUTSIDE ROOT MUST SURVIVE",
        "R12-04 Case 1: relocated ancestor contents MUST survive 100% intact!"
    );

    // Case 2: Ancestor moved out of `var_tmp` AND replaced by a decoy dir at same path (new inode!)
    let parent2 = var_tmp.join("work-parent-2");
    let target2 = parent2.join("site-target-2");
    fs::create_dir_all(&target2).unwrap();
    let file2 = target2.join("orig.txt");
    fs::write(&file2, b"ORIGINAL MOVED OUT").unwrap();
    backdate_2020(&[&file2, &target2, &parent2]);

    let moved_parent2 = docs.join("work-parent-2");
    let p2_src = parent2.clone();
    let p2_dst = moved_parent2.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::rename(&p2_src, &p2_dst).unwrap();
        let decoy_target = p2_src.join("site-target-2");
        fs::create_dir_all(&decoy_target).unwrap();
        fs::write(decoy_target.join("decoy.txt"), b"DECOY KEPT").unwrap();
        backdate_2020(&[&decoy_target.join("decoy.txt"), &decoy_target, &p2_src]);
    });
    let err2 = ctx
        .cleaner
        .safe_delete_aged_no_git(&target2, std::slice::from_ref(&var_tmp), 7.0, false)
        .unwrap_err();
    assert!(
        err2.message.contains("relocated or replaced"),
        "Case 2 expected parent inode mismatch refusal, got: {err2}"
    );
    assert_eq!(
        fs::read_to_string(moved_parent2.join("site-target-2").join("orig.txt")).unwrap(),
        "ORIGINAL MOVED OUT"
    );
    assert_eq!(
        fs::read_to_string(target2.join("decoy.txt")).unwrap(),
        "DECOY KEPT"
    );
}

#[test]
fn test_r13_04_generic_regular_file_safe_delete_rejects_replacement_and_relocated_parent() {
    // R13-04: EVERY unprivileged regular-file deletion — including generic `safe_delete()`
    // (`inventory_verified == false`) — MUST re-resolve parent binding from the trusted root,
    // quarantine-rename with `NOREPLACE`, re-verify `(S_ISREG, dev, ino, mtime)`, and propagate
    // quarantine rollback failures with the exact recovery path!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    let docs = home.join("Documents");
    fs::create_dir_all(&pip).unwrap();
    fs::create_dir_all(&docs).unwrap();

    // Case A: Concurrent replacement with a brand-new regular file of the same name -> ABORT!
    let f1 = pip.join("pkg1.whl");
    fs::write(&f1, b"ORIGINAL WHEEL").unwrap();
    backdate_2020(&[&f1]);
    let f1_hook = f1.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::remove_file(&f1_hook).unwrap();
        fs::write(&f1_hook, b"REPLACED FRESH WHEEL").unwrap();
    });
    let err_a = ctx
        .cleaner
        .safe_delete(&f1, std::slice::from_ref(&cache_root), false, false, false)
        .unwrap_err();
    assert!(
        err_a.message.contains("concurrent replacement"),
        "Case A expected identity/mtime change refusal, got: {err_a}"
    );
    assert_eq!(
        fs::read_to_string(&f1).unwrap(),
        "REPLACED FRESH WHEEL",
        "Case A: replacement file MUST survive intact!"
    );

    // Case B: In-place content/mtime edit (same inode, newer mtime) -> ABORT!
    let f2 = pip.join("pkg2.whl");
    fs::write(&f2, b"OLD CONTENT").unwrap();
    backdate_2020(&[&f2]);
    let f2_hook = f2.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::write(&f2_hook, b"EDITED IN PLACE").unwrap();
    });
    let err_b = ctx
        .cleaner
        .safe_delete(&f2, std::slice::from_ref(&cache_root), false, false, false)
        .unwrap_err();
    assert!(
        err_b.message.contains("concurrent replacement"),
        "Case B expected in-place mtime refusal, got: {err_b}"
    );
    assert_eq!(
        fs::read_to_string(&f2).unwrap(),
        "EDITED IN PLACE",
        "Case B: in-place edited file MUST survive intact!"
    );

    // Case C: Ancestor/parent subdir relocated outside trusted root before quarantine -> ABORT!
    let sub = pip.join("nested");
    fs::create_dir_all(&sub).unwrap();
    let f3 = sub.join("important.dat");
    fs::write(&f3, b"RELOCATED MUST SURVIVE").unwrap();
    backdate_2020(&[&f3, &sub]);
    let moved_sub = docs.join("nested-kept");
    let sub_src = sub.clone();
    let sub_dst = moved_sub.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::rename(&sub_src, &sub_dst).unwrap();
    });
    let err_c = ctx
        .cleaner
        .safe_delete(&f3, std::slice::from_ref(&cache_root), false, false, false)
        .unwrap_err();
    assert!(
        err_c.message.contains("no longer reachable") || err_c.message.contains("relocated"),
        "Case C expected parent-relocation refusal, got: {err_c}"
    );
    assert_eq!(
        fs::read_to_string(moved_sub.join("important.dat")).unwrap(),
        "RELOCATED MUST SURVIVE",
        "Case C: file in relocated parent MUST survive outside trusted root!"
    );

    // Case D: Untouched regular file deletes cleanly with zero `.ai-control-rm-*` leftovers!
    let f4 = pip.join("cleanable.whl");
    fs::write(&f4, b"SAFE TO DELETE").unwrap();
    backdate_2020(&[&f4]);
    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete(&f4, std::slice::from_ref(&cache_root), false, false, false)
        .unwrap();
    assert!(ok && sz == 14);
    assert!(!f4.exists());
    for entry in fs::read_dir(&pip).unwrap().flatten() {
        let n = entry.file_name().to_string_lossy().to_string();
        assert!(
            !n.starts_with(".ai-control-rm-"),
            "Unexpected leftover quarantine entry: {n}"
        );
    }

    // Case E: Post-quarantine mutation + conflicting recreated original path -> surfaces rollback
    // failure with exact `.ai-control-rm-...` recovery path AND preserves quarantined file!
    let f5 = pip.join("rollback-file.whl");
    fs::write(&f5, b"ORIGINAL").unwrap();
    backdate_2020(&[&f5]);
    let saved_q = std::sync::Arc::new(std::sync::Mutex::new(None::<PathBuf>));
    let saved_q_hook = saved_q.clone();
    ctx.cleaner
        .set_after_quarantine_hook(move |q_path, orig_path| {
            *saved_q_hook.lock().unwrap() = Some(q_path.to_path_buf());
            fs::write(q_path, b"MUTATED IN QUARANTINE").unwrap();
            fs::write(orig_path, b"CONFLICTING RECREATED").unwrap();
        });
    let err_e = ctx
        .cleaner
        .safe_delete(&f5, std::slice::from_ref(&cache_root), false, false, false)
        .unwrap_err();
    let q_path = saved_q.lock().unwrap().clone().unwrap();
    assert!(
        err_e.message.contains("quarantine rollback failed")
            && err_e.message.contains(".ai-control-rm-"),
        "Case E expected rollback error with recovery path, got: {err_e}"
    );
    assert!(
        err_e.message.contains(&q_path.display().to_string()),
        "Case E error should name exact recovery path {}, got: {err_e}",
        q_path.display()
    );
    assert_eq!(
        fs::read_to_string(&q_path).unwrap(),
        "MUTATED IN QUARANTINE",
        "Quarantined file MUST remain recoverable at reported path!"
    );
    assert_eq!(fs::read_to_string(&f5).unwrap(), "CONFLICTING RECREATED");
}

#[test]
fn test_r13_08_modified_second_child_aborts_before_deleting_first_child() {
    // R13-08: `empty_approved_scratch_container_with_progress` MUST preflight-verify EVERY
    // approved child & descendant across the entire pinned inventory BEFORE deleting child #1 —
    // so modifying child #2 (even without altering the container's own mtime!) aborts cleanly
    // with `ContainerEmptyOutcome::Retained` and leaves child #1 100% intact!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);

    let tmp_op = home.join(".tmp_op");
    let first = tmp_op.join("a_first.dat");
    let second_dir = tmp_op.join("b_second");
    let second_inner = second_dir.join("inner.dat");
    fs::create_dir_all(&second_dir).unwrap();
    fs::write(&first, b"FIRST MUST SURVIVE").unwrap();
    fs::write(&second_inner, b"SECOND ORIGINAL").unwrap();
    backdate_2020(&[&first, &second_inner, &second_dir, &tmp_op]);

    let approved = ctx
        .cleaner
        .inspect_aged_no_git_root(&tmp_op, std::slice::from_ref(&home), 3.0)
        .unwrap()
        .expect("backdated container should approve");

    // Mutate child #2's nested file AFTER inspection while keeping container mtime unchanged!
    let second_inner_hook = second_inner.clone();
    let second_dir_hook = second_dir.clone();
    let tmp_op_hook = tmp_op.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::write(&second_inner_hook, b"SECOND MODIFIED").unwrap();
        // Preserve parent dir mtimes to mirror in-place child modification
        backdate_2020(&[&second_dir_hook, &tmp_op_hook]);
    });

    match ctx
        .cleaner
        .empty_approved_scratch_container_with_progress(&approved)
    {
        ContainerEmptyOutcome::Retained { reason, .. } => {
            assert!(
                reason.contains("concurrent modification or replacement"),
                "Expected preflight identity/mtime refusal, got: {reason}"
            );
        }
        other => panic!("Expected ContainerEmptyOutcome::Retained, got: {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&first).unwrap(),
        "FIRST MUST SURVIVE",
        "R13-08: Child #1 MUST survive when child #2 fails preflight!"
    );
    assert_eq!(
        fs::read_to_string(&second_inner).unwrap(),
        "SECOND MODIFIED",
        "R13-08: Modified child #2 MUST survive intact!"
    );

    // Re-backdate everything cleanly -> now re-approval + emptying completes and removes both!
    backdate_2020(&[&first, &second_inner, &second_dir, &tmp_op]);
    let approved_clean = ctx
        .cleaner
        .inspect_aged_no_git_root(&tmp_op, std::slice::from_ref(&home), 3.0)
        .unwrap()
        .expect("re-backdated container should approve");
    match ctx
        .cleaner
        .empty_approved_scratch_container_with_progress(&approved_clean)
    {
        ContainerEmptyOutcome::Completed { bytes } => {
            assert!(bytes >= 30);
        }
        other => panic!("Expected ContainerEmptyOutcome::Completed, got: {other:?}"),
    }
    assert!(tmp_op.is_dir(), "Outer container dir stays intact");
    assert!(!first.exists() && !second_dir.exists());
}

#[test]
fn test_r14_04_generic_safe_delete_directory_preserves_replaced_and_injected_nested_files() {
    // R14-04: Ordinary `safe_delete()` on directories (`min_age_days=None, forbid_nested_git=false`)
    // MUST also use the bounded inspected inventory + whole-tree preflight + parent-FD file
    // quarantine (`remove_inspected_dir_contents_fd_tracked`), NEVER live re-enumeration!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    fs::create_dir_all(&pip).unwrap();

    // Case A: Replace an inspected nested file after inspection (keeping parent mtimes unchanged)
    let dir_a = pip.join("batch-replace");
    let sub_a = dir_a.join("sub");
    fs::create_dir_all(&sub_a).unwrap();
    let a_keep = sub_a.join("a_first.dat");
    let b_swap = sub_a.join("b_second.dat");
    fs::write(&a_keep, b"FIRST SIBLING").unwrap();
    fs::write(&b_swap, b"ORIGINAL SECOND").unwrap();
    backdate_2020(&[&a_keep, &b_swap, &sub_a, &dir_a]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let sub = root.join("sub");
        let second = sub.join("b_second.dat");
        fs::remove_file(&second).unwrap();
        fs::write(&second, b"REPLACED NESTED").unwrap();
        backdate_2020(&[&sub, root]);
    });
    let err_a = ctx
        .cleaner
        .safe_delete(
            &dir_a,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert!(
        err_a
            .message
            .contains("concurrent modification or replacement"),
        "Case A expected preflight replacement refusal, got: {err_a}"
    );
    assert_eq!(
        fs::read_to_string(&a_keep).unwrap(),
        "FIRST SIBLING",
        "R14-04 Case A: sibling file MUST survive preflight abort!"
    );
    assert_eq!(
        fs::read_to_string(&b_swap).unwrap(),
        "REPLACED NESTED",
        "R14-04 Case A: replaced nested file MUST survive!"
    );

    // Case B: Inject a brand-new uninspected nested file after inspection
    let dir_b = pip.join("batch-inject");
    let sub_b = dir_b.join("sub");
    fs::create_dir_all(&sub_b).unwrap();
    let b_orig = sub_b.join("orig.dat");
    fs::write(&b_orig, b"ORIG FILE").unwrap();
    backdate_2020(&[&b_orig, &sub_b, &dir_b]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let sub = root.join("sub");
        let injected = sub.join("injected.dat");
        fs::write(&injected, b"INJECTED NESTED").unwrap();
        backdate_2020(&[&injected, &sub, root]);
    });
    let err_b = ctx
        .cleaner
        .safe_delete(
            &dir_b,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert!(
        err_b.message.contains("uninspected") || err_b.message.contains("modified"),
        "Case B expected uninspected entry refusal, got: {err_b}"
    );
    assert_eq!(
        fs::read_to_string(&b_orig).unwrap(),
        "ORIG FILE",
        "R14-04 Case B: original file MUST survive abort!"
    );
    assert_eq!(
        fs::read_to_string(sub_b.join("injected.dat")).unwrap(),
        "INJECTED NESTED",
        "R14-04 Case B: injected nested file MUST survive!"
    );

    // Case C: Positive control — untouched cache dir removes cleanly with zero quarantine leftovers
    let dir_c = pip.join("batch-clean");
    let sub_c = dir_c.join("sub");
    fs::create_dir_all(&sub_c).unwrap();
    fs::write(sub_c.join("clean.dat"), b"CLEANABLE CACHE").unwrap();
    let (ok, sz, _) = ctx
        .cleaner
        .safe_delete(
            &dir_c,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap();
    assert!(ok && sz == 15);
    assert!(!dir_c.exists());
    for e in fs::read_dir(&pip).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "Unexpected quarantine leftover: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r15_04_inspected_symlink_replaced_by_regular_file_survives_across_dir_and_direct_delete() {
    // R15-04: EVERY permitted non-directory entry (regular files AND symlinks — both direct Trash
    // symlinks and nested symlinks inside deleted directories!) MUST use parent-FD atomic
    // quarantine (`renameat2(NOREPLACE)`) + exact post-rename `(file_type, dev, ino, mtime)`
    // verification before `unlinkat`, so a symlink concurrently replaced by a regular file NEVER
    // gets unlinked!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let trash_root = ctx.hp.trash.clone();
    let trash_files = trash_root.join("files");
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    let outside = home.join("outside-sentinel.txt");
    fs::create_dir_all(&trash_files).unwrap();
    fs::create_dir_all(&pip).unwrap();
    fs::write(&outside, b"OUTSIDE TARGET SAFE").unwrap();

    // Case A: Direct Trash symlink replaced by regular file BEFORE quarantine -> ABORT!
    let link_a = trash_files.join("sym-a");
    symlink(&outside, &link_a).unwrap();
    let link_a_hook = link_a.clone();
    ctx.cleaner.set_after_inspect_hook(move |_| {
        fs::remove_file(&link_a_hook).unwrap();
        fs::write(&link_a_hook, b"PRECIOUS REGULAR FILE").unwrap();
    });
    let err_a = ctx
        .cleaner
        .safe_delete(
            &link_a,
            std::slice::from_ref(&trash_root),
            true,
            false,
            false,
        )
        .unwrap_err();
    assert!(
        err_a.message.contains("concurrent replacement") || err_a.message.contains("type change"),
        "Case A expected type/identity refusal, got: {err_a}"
    );
    assert_eq!(
        fs::read_to_string(&link_a).unwrap(),
        "PRECIOUS REGULAR FILE",
        "R15-04 Case A: replacement regular file MUST survive!"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE TARGET SAFE");

    // Case B (R15-04 + R18-06): Direct Trash symlink replaced by regular file AFTER atomic
    // quarantine rename -> post-quarantine `statat(SYMLINK_NOFOLLOW)` detects `RegularFile != Symlink`,
    // AND R18-06 identity-verified rollback refuses to reverse-rename an unrelated replacement over
    // the original name! The replacement survives safely at the quarantine path, never unlinked!
    let link_b = trash_files.join("sym-b");
    symlink(&outside, &link_b).unwrap();
    let captured_q: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_q_hook = std::sync::Arc::clone(&captured_q);
    ctx.cleaner
        .set_after_quarantine_hook(move |q_path, _orig_path| {
            *captured_q_hook.lock().unwrap() = Some(q_path.to_path_buf());
            fs::remove_file(q_path).unwrap();
            fs::write(q_path, b"QUARANTINE SWAP FILE").unwrap();
        });
    let err_b = ctx
        .cleaner
        .safe_delete(
            &link_b,
            std::slice::from_ref(&trash_root),
            true,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err_b.kind,
        crate::cleaner::CleanerErrorKind::RollbackFailed,
        "R18-06 Case B expected RollbackFailed on replaced quarantine entry, got: {err_b:?}"
    );
    assert!(
        err_b
            .message
            .contains("concurrent replacement detected during quarantine")
            && err_b.message.contains("quarantine rollback refused"),
        "Case B expected post-quarantine replacement + rollback refusal, got: {err_b}"
    );
    let q_path = captured_q
        .lock()
        .unwrap()
        .clone()
        .expect("after_quarantine_hook must capture quarantine path");
    assert!(
        fs::symlink_metadata(&link_b).is_err(),
        "R18-06 Case B: unrelated replacement MUST NOT be renamed back to original link_b"
    );
    assert_eq!(
        fs::read_to_string(&q_path).unwrap(),
        "QUARANTINE SWAP FILE",
        "R15-04 + R18-06 Case B: replacement regular file MUST survive intact at quarantine path!"
    );
    fs::remove_file(&q_path).unwrap();
    assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE TARGET SAFE");

    // Case C: Nested symlink inside deleted directory replaced by regular file -> ABORT & preserve!
    let dir_c = pip.join("dir-with-sym");
    let sub_c = dir_c.join("sub");
    fs::create_dir_all(&sub_c).unwrap();
    let nested_sym = sub_c.join("link");
    let sibling = sub_c.join("sibling.dat");
    symlink(&outside, &nested_sym).unwrap();
    fs::write(&sibling, b"SIBLING KEPT").unwrap();
    backdate_2020(&[&sibling, &sub_c, &dir_c]);

    ctx.cleaner.set_after_inspect_hook(|root| {
        let sub = root.join("sub");
        let s = sub.join("link");
        fs::remove_file(&s).unwrap();
        fs::write(&s, b"NESTED REGULAR REPLACEMENT").unwrap();
        backdate_2020(&[&sub, root]);
    });
    let err_c = ctx
        .cleaner
        .safe_delete(
            &dir_c,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert!(
        err_c
            .message
            .contains("concurrent modification or replacement"),
        "Case C expected nested symlink replacement refusal, got: {err_c}"
    );
    assert_eq!(
        fs::read_to_string(&nested_sym).unwrap(),
        "NESTED REGULAR REPLACEMENT",
        "R15-04 Case C: replacement regular file inside directory MUST survive!"
    );
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "SIBLING KEPT");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE TARGET SAFE");

    // Case D: Untouched Trash symlink AND untouched nested symlink inside dir both delete cleanly
    // via quarantine without touching `outside` and with zero quarantine leftovers!
    let link_ok = trash_files.join("sym-ok");
    symlink(&outside, &link_ok).unwrap();
    let (ok1, _, _) = ctx
        .cleaner
        .safe_delete(
            &link_ok,
            std::slice::from_ref(&trash_root),
            true,
            false,
            false,
        )
        .unwrap();
    assert!(ok1 && fs::symlink_metadata(&link_ok).is_err());

    let dir_ok = pip.join("dir-sym-ok");
    fs::create_dir_all(&dir_ok).unwrap();
    symlink(&outside, dir_ok.join("inner-link")).unwrap();
    let (ok2, _, _) = ctx
        .cleaner
        .safe_delete(
            &dir_ok,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap();
    assert!(ok2 && !dir_ok.exists());
    assert_eq!(
        fs::read_to_string(&outside).unwrap(),
        "OUTSIDE TARGET SAFE",
        "Symlink target outside cleanup roots MUST stay untouched!"
    );
    for e in fs::read_dir(&trash_files).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "Unexpected Trash quarantine leftover: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r16_04_privileged_helper_preserves_inventory_preflight_and_quarantine() {
    // R16-04: Run the ACTUAL generated FD-relative Python helper (`/usr/bin/python3 -I -S`, no
    // sudo) against inspected directory inventories and prove:
    //  (A) Newly introduced nested child after inspection -> preflight aborts BEFORE deleting #1!
    //  (B) Replaced child regular file after inspection -> aborts and replacement + siblings survive!
    //  (C) Replaced nested symlink -> aborts and regular-file replacement survives!
    //  (D) Unmodified approved tree (regular file, subdir, symlink, non-UTF-8 name) -> cleanly
    //      deleted via parent-FD quarantine with zero quarantine leftovers and outside target safe!
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    fs::create_dir_all(&pip).unwrap();

    let outside = home.join("outside-helper-keep.txt");
    fs::write(&outside, b"OUTSIDE KEEP").unwrap();

    // --- Case A: Newly introduced child after inspection -> ABORT with ZERO files deleted ---
    let dir_a = pip.join("helper-new-child");
    let sub_a = dir_a.join("sub");
    fs::create_dir_all(&sub_a).unwrap();
    let f_a1 = dir_a.join("first.txt");
    let f_a2 = sub_a.join("second.txt");
    fs::write(&f_a1, b"FIRST").unwrap();
    fs::write(&f_a2, b"SECOND").unwrap();

    let (fd_a, st_a) = open_trusted_root_fd(&dir_a).unwrap();
    let insp_a = inspect_dir_subtree_fd(&fd_a, st_a.st_dev, &dir_a, st_a.st_mtime).unwrap();
    drop(fd_a);

    // Inject new child AFTER inspection!
    let injected = sub_a.join("injected-after-inspect.txt");
    fs::write(&injected, b"NEWLY CREATED KEEP").unwrap();
    let err_a = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/helper-new-child"),
        st_a.st_dev,
        st_a.st_ino,
        st_a.st_mtime,
        st_a.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_a.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_a.message.contains("changed after inspection")
            || err_a.message.contains("modified")
            || err_a.message.contains("new or missing entry"),
        "R16-04 Case A expected preflight rejection, got: {err_a}"
    );
    assert_eq!(fs::read_to_string(&f_a1).unwrap(), "FIRST");
    assert_eq!(fs::read_to_string(&f_a2).unwrap(), "SECOND");
    assert_eq!(fs::read_to_string(&injected).unwrap(), "NEWLY CREATED KEEP");

    // --- Case B: Replaced regular child after inspection -> ABORT and replacement survives ---
    let dir_b = pip.join("helper-replaced-child");
    let sub_b = dir_b.join("sub");
    fs::create_dir_all(&sub_b).unwrap();
    let f_b1 = dir_b.join("keep-sibling.txt");
    let f_b2 = sub_b.join("victim.txt");
    fs::write(&f_b1, b"SIBLING").unwrap();
    fs::write(&f_b2, b"ORIGINAL").unwrap();

    let (fd_b, st_b) = open_trusted_root_fd(&dir_b).unwrap();
    let insp_b = inspect_dir_subtree_fd(&fd_b, st_b.st_dev, &dir_b, st_b.st_mtime).unwrap();
    drop(fd_b);

    // Replace nested file (new inode!) while keeping outer dir_b untouched!
    fs::remove_file(&f_b2).unwrap();
    fs::write(&f_b2, b"REPLACEMENT KEEP").unwrap();
    let err_b = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/helper-replaced-child"),
        st_b.st_dev,
        st_b.st_ino,
        st_b.st_mtime,
        st_b.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_b.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_b.message.contains("changed") || err_b.message.contains("identity"),
        "R16-04 Case B expected replacement rejection, got: {err_b}"
    );
    assert_eq!(fs::read_to_string(&f_b1).unwrap(), "SIBLING");
    assert_eq!(fs::read_to_string(&f_b2).unwrap(), "REPLACEMENT KEEP");

    // --- Case C: Replaced nested symlink -> ABORT and regular-file replacement survives ---
    let dir_c = pip.join("helper-replaced-sym");
    let sub_c = dir_c.join("sub");
    fs::create_dir_all(&sub_c).unwrap();
    let sym_c = sub_c.join("link-entry");
    symlink(&outside, &sym_c).unwrap();

    let (fd_c, st_c) = open_trusted_root_fd(&dir_c).unwrap();
    let insp_c = inspect_dir_subtree_fd(&fd_c, st_c.st_dev, &dir_c, st_c.st_mtime).unwrap();
    drop(fd_c);

    fs::remove_file(&sym_c).unwrap();
    fs::write(&sym_c, b"REGULAR REPLACED SYMLINK").unwrap();
    let err_c = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/helper-replaced-sym"),
        st_c.st_dev,
        st_c.st_ino,
        st_c.st_mtime,
        st_c.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_c.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_c.message.contains("changed") || err_c.message.contains("identity"),
        "R16-04 Case C expected symlink replacement rejection, got: {err_c}"
    );
    assert_eq!(
        fs::read_to_string(&sym_c).unwrap(),
        "REGULAR REPLACED SYMLINK"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE KEEP");

    // --- Case D: Unmodified approved tree (regular + nested + symlink + non-UTF-8) -> CLEANLY DELETED ---
    let dir_d = pip.join("helper-approved-ok");
    let sub_d = dir_d.join("sub");
    fs::create_dir_all(&sub_d).unwrap();
    fs::write(dir_d.join("ok.txt"), b"DELETE ME").unwrap();
    fs::write(sub_d.join(OsStr::from_bytes(b"raw-\xff\xfe.bin")), b"RAW").unwrap();
    symlink(&outside, sub_d.join("inner-sym")).unwrap();

    let (fd_d, st_d) = open_trusted_root_fd(&dir_d).unwrap();
    let insp_d = inspect_dir_subtree_fd(&fd_d, st_d.st_dev, &dir_d, st_d.st_mtime).unwrap();
    drop(fd_d);

    run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/helper-approved-ok"),
        st_d.st_dev,
        st_d.st_ino,
        st_d.st_mtime,
        st_d.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_d.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .expect("R16-04 Case D: unmodified approved inventory MUST delete cleanly!");
    assert!(!dir_d.exists());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE KEEP");
    for e in fs::read_dir(&pip).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "Unexpected helper quarantine leftover: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r17_04_privileged_helper_enforces_age_cutoff_on_verified_descriptors() {
    // R17-04: The privileged FD-relative helper MUST enforce the exact integer `max_mtime_secs`
    // and `min_age_days` cutoff on verified descriptors (BOTH single-file AND nested directory
    // trees!), rejecting fresh candidates even when `(dev, ino, mtime)` match the payload!
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};
    use crate::tests::backdate_2020;
    use std::time::{SystemTime, UNIX_EPOCH};

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let pip = cache_root.join("pip");
    fs::create_dir_all(&pip).unwrap();

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let cutoff_7d = now_secs - 7 * 86_400;

    // Case A: Fresh regular file (mtime == now > cutoff_7d) -> helper REJECTS and file survives!
    let fresh_file = pip.join("fresh.core.zst");
    fs::write(&fresh_file, b"FRESH COREDUMP").unwrap();
    let st_f = fs::symlink_metadata(&fresh_file).unwrap();
    let err_f = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/fresh.core.zst"),
        st_f.dev(),
        st_f.ino(),
        st_f.mtime(),
        st_f.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        Some(cutoff_7d),
        Some(7.0),
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_f.message.contains("max_mtime_secs") || err_f.message.contains("min_age_days"),
        "R17-04 Case A expected age cutoff rejection, got: {err_f}"
    );
    assert_eq!(fs::read_to_string(&fresh_file).unwrap(), "FRESH COREDUMP");

    // Case B: Aged outer dir containing a FRESH nested child -> preflight REJECTS before deleting #1!
    let aged_dir = pip.join("aged-with-fresh-child");
    fs::create_dir_all(&aged_dir).unwrap();
    let old_child = aged_dir.join("old.dat");
    let fresh_child = aged_dir.join("fresh.dat");
    fs::write(&old_child, b"OLD").unwrap();
    fs::write(&fresh_child, b"FRESH").unwrap();
    backdate_2020(&[&old_child, &aged_dir]);

    let (fd_d, st_d) = open_trusted_root_fd(&aged_dir).unwrap();
    let insp_d = inspect_dir_subtree_fd(&fd_d, st_d.st_dev, &aged_dir, st_d.st_mtime).unwrap();
    drop(fd_d);

    let err_d = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/aged-with-fresh-child"),
        st_d.st_dev,
        st_d.st_ino,
        st_d.st_mtime,
        st_d.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_d.entries,
        false,
        Some(cutoff_7d),
        Some(7.0),
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err_d.message.contains("max_mtime_secs") || err_d.message.contains("min_age_days"),
        "R17-04 Case B expected nested age cutoff rejection, got: {err_d}"
    );
    assert_eq!(fs::read_to_string(&old_child).unwrap(), "OLD");
    assert_eq!(fs::read_to_string(&fresh_child).unwrap(), "FRESH");

    // Case C: Genuine aged (>7d) file -> accepted and cleanly deleted!
    let old_file = pip.join("old.core.zst");
    fs::write(&old_file, b"OLD COREDUMP").unwrap();
    backdate_2020(&[&old_file]);
    let st_o = fs::symlink_metadata(&old_file).unwrap();
    run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("pip/old.core.zst"),
        st_o.dev(),
        st_o.ino(),
        st_o.mtime(),
        st_o.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        Some(cutoff_7d),
        Some(7.0),
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .expect("R17-04 Case C: aged file older than 7-day cutoff MUST delete cleanly!");
    assert!(!old_file.exists());
}

#[test]
fn test_r17_06_cancellation_stops_cleanup_loops_and_terminates_stalled_helper() {
    // R17-06:
    //  (A) Cooperative cancellation mid-loop stops BEFORE dispatching candidate #2!
    //  (B) A stalled privileged helper is killed promptly on cancellation with `CleanerErrorKind::Cancelled`!
    //  (C) A stalled privileged helper exceeding its deadline is killed promptly with timeout error!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;
    use crate::sys::CancelToken;
    use crate::tasks::cleanup::task_cleanup_safe_caches_and_tmp;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let pip = ctx.hp.cache.join("pip");
    fs::create_dir_all(&pip).unwrap();

    let f1 = pip.join("a-first.whl");
    let f2 = pip.join("b-second.whl");
    fs::write(&f1, b"FIRST").unwrap();
    fs::write(&f2, b"SECOND").unwrap();

    // Trigger cancellation immediately after inspecting the first candidate!
    let cancel_hook = Arc::clone(&ctx.cancel);
    ctx.cleaner.set_after_inspect_hook(move |_| {
        cancel_hook.trigger();
    });
    let res = task_cleanup_safe_caches_and_tmp(&ctx);
    assert_eq!(res.status, crate::model::Status::Failed, "{res:?}");
    assert!(
        f1.exists() && f2.exists(),
        "R17-06 Case A: Cancellation before delete MUST preserve BOTH candidate #1 and candidate #2!"
    );

    // Case B: Stalled helper terminated promptly when CancelToken triggers!
    let cancel_b = CancelToken::new();
    let cancel_bg = Arc::clone(&cancel_b);
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_bg.trigger();
    });
    let st_f1 = fs::symlink_metadata(&f1).unwrap();
    let t0 = Instant::now();
    let err_b = run_fd_relative_helper_with_timeout(
        &["/bin/sh", "-c", "sleep 30", "--"],
        &ctx.hp.cache,
        Path::new("pip/a-first.whl"),
        st_f1.dev(),
        st_f1.ino(),
        st_f1.mtime(),
        st_f1.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        Some(&cancel_b),
        10.0,
    )
    .unwrap_err();
    let elapsed_b = t0.elapsed();
    let _ = stopper.join();
    assert_eq!(
        err_b.kind,
        CleanerErrorKind::Cancelled,
        "R17-06 Case B expected CleanerErrorKind::Cancelled, got: {err_b:?}"
    );
    assert!(
        elapsed_b < Duration::from_secs(3),
        "R17-06 Case B: cancelled helper took too long to terminate: {elapsed_b:?}"
    );

    // Case C: Stalled helper terminated promptly on bounded deadline expiry!
    let t1 = Instant::now();
    let err_c = run_fd_relative_helper_with_timeout(
        &["/bin/sh", "-c", "sleep 30", "--"],
        &ctx.hp.cache,
        Path::new("pip/a-first.whl"),
        st_f1.dev(),
        st_f1.ino(),
        st_f1.mtime(),
        st_f1.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.15,
    )
    .unwrap_err();
    let elapsed_c = t1.elapsed();
    assert!(
        err_c.message.contains("timed out"),
        "R17-06 Case C expected timeout error, got: {err_c:?}"
    );
    assert!(
        elapsed_c < Duration::from_secs(3),
        "R17-06 Case C: timed-out helper took too long to terminate: {elapsed_c:?}"
    );
    assert!(f1.exists() && f2.exists());
}

#[test]
fn test_r17_07_failed_initial_quarantine_rename_never_triggers_false_rollback() {
    // R17-07: If initial `renameat2(RENAME_NOREPLACE)` fails (e.g. read-only parent `0o555` ->
    // EACCES), `FD_REL_DELETE_PY` MUST NOT attempt any bogus reverse-rename or emit a misleading
    // `"quarantine rollback failed"` error / `CleanerErrorKind::RollbackFailed`!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let ro_parent = cache_root.join("ro-parent");
    let target_dir = ro_parent.join("target-dir");
    let target_file = ro_parent.join("target-file.dat");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("keep.txt"), b"KEEP DIR").unwrap();
    fs::write(&target_file, b"KEEP FILE").unwrap();

    let (fd_d, st_d) = open_trusted_root_fd(&target_dir).unwrap();
    let insp_d = inspect_dir_subtree_fd(&fd_d, st_d.st_dev, &target_dir, st_d.st_mtime).unwrap();
    drop(fd_d);
    let st_f = fs::symlink_metadata(&target_file).unwrap();

    // Lock parent directory to 0o555 so initial quarantine `renameat2` fails with EACCES!
    fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();

    let err_dir = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("ro-parent/target-dir"),
        st_d.st_dev,
        st_d.st_ino,
        st_d.st_mtime,
        st_d.st_mtime_nsec,
        FallbackKind::Dir,
        &insp_d.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();

    let err_file = run_fd_relative_helper(
        &[],
        &cache_root,
        Path::new("ro-parent/target-file.dat"),
        st_f.dev(),
        st_f.ino(),
        st_f.mtime(),
        st_f.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
    )
    .unwrap_err();

    fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755)).unwrap();

    assert_ne!(
        err_dir.kind,
        CleanerErrorKind::RollbackFailed,
        "R17-07: Failed initial dir quarantine MUST NOT emit RollbackFailed: {err_dir:?}"
    );
    assert!(
        !err_dir.message.contains("quarantine rollback"),
        "R17-07: Failed initial dir quarantine MUST NOT claim quarantine rollback: {err_dir}"
    );
    assert_ne!(
        err_file.kind,
        CleanerErrorKind::RollbackFailed,
        "R17-07: Failed initial file quarantine MUST NOT emit RollbackFailed: {err_file:?}"
    );
    assert!(
        !err_file.message.contains("quarantine rollback"),
        "R17-07: Failed initial file quarantine MUST NOT claim quarantine rollback: {err_file}"
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("keep.txt")).unwrap(),
        "KEEP DIR"
    );
    assert_eq!(fs::read_to_string(&target_file).unwrap(), "KEEP FILE");
}

#[test]
fn test_r18_03_recursive_deletion_stops_immediately_on_cancellation() {
    // R18-03: Recursive directory deletion MUST check `CancelToken` before every destructive step:
    //  (A) Cancelled right after quarantine (0 children removed) -> clean rollback, original tree
    //      100% intact, zero quarantine leftovers, typed `CleanerErrorKind::Cancelled`!
    //  (B) Cancelled right after removing child #1 of 3 -> stops immediately before children #2/#3,
    //      rolls back remaining quarantined outer dir cleanly, preserves remaining files, and
    //      returns typed `CleanerErrorKind::Cancelled` with partial-progress disclosure!
    use crate::cleaner::CleanerErrorKind;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();

    // Case A: Cancel during post-quarantine hook (0 children removed -> full clean rollback!)
    let ctx_a = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx_a.hp.cache.clone();
    let dir_a = cache_root.join("r18-03-cancel-zero");
    fs::create_dir_all(&dir_a).unwrap();
    fs::write(dir_a.join("alpha.txt"), b"ALPHA").unwrap();
    fs::write(dir_a.join("beta.txt"), b"BETA").unwrap();

    let cancel_a = std::sync::Arc::clone(&ctx_a.cancel);
    ctx_a.cleaner.set_after_quarantine_hook(move |_q, _orig| {
        cancel_a.trigger();
    });
    let err_a = ctx_a
        .cleaner
        .safe_delete(
            &dir_a,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err_a.kind,
        CleanerErrorKind::Cancelled,
        "R18-03 Case A MUST preserve CleanerErrorKind::Cancelled: {err_a:?}"
    );
    assert_eq!(
        fs::read_to_string(dir_a.join("alpha.txt")).unwrap(),
        "ALPHA"
    );
    assert_eq!(fs::read_to_string(dir_a.join("beta.txt")).unwrap(), "BETA");
    for e in fs::read_dir(&cache_root).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "R18-03 Case A left quarantine behind: {:?}",
            e.file_name()
        );
    }

    // Case B: Cancel right after child #1 is removed from a 3-file directory -> stops BEFORE #2/#3!
    let ctx_b = make_test_ctx(&home, CleanupTier::Safe, false);
    let dir_b = cache_root.join("r18-03-cancel-mid");
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_b.join("f1.txt"), b"ONE").unwrap();
    fs::write(dir_b.join("f2.txt"), b"TWO").unwrap();
    fs::write(dir_b.join("f3.txt"), b"THREE").unwrap();

    let cancel_b = std::sync::Arc::clone(&ctx_b.cancel);
    let hook_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_hits_cb = std::sync::Arc::clone(&hook_hits);
    ctx_b.cleaner.set_after_first_child_removed_hook(move || {
        hook_hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        cancel_b.trigger();
    });
    let err_b = ctx_b
        .cleaner
        .safe_delete(
            &dir_b,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err_b.kind,
        CleanerErrorKind::Cancelled,
        "R18-03 Case B MUST preserve CleanerErrorKind::Cancelled: {err_b:?}"
    );
    assert!(
        err_b.message.contains("Partial cleanup failure")
            && err_b.message.contains("removed 1 item(s)"),
        "R18-03 Case B MUST report exact partial progress after 1 child: {err_b}"
    );
    assert_eq!(hook_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let surviving: Vec<_> = fs::read_dir(&dir_b)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(
        surviving.len(),
        2,
        "R18-03 Case B: 2 of 3 files MUST survive when cancelled after child #1! surviving={surviving:?}"
    );
}

#[test]
fn test_r18_04_cooperative_sigterm_rolls_back_quarantine_and_reports_json() {
    // R18-04: Cooperative SIGTERM sent to `FD_REL_DELETE_PY` after quarantine MUST trigger Python's
    // `CancelledBySignal` handler, roll back the quarantined directory cleanly to its original
    // name, leave zero `.ai-control-rm-*` staging leftovers, and return typed
    // `CleanerErrorKind::Cancelled` with structured JSON recovery report!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let target_dir = cache_root.join("r18-04-coop-dir");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("important.dat"), b"KEEP ON SIGTERM").unwrap();

    let (fd_d, st) = open_trusted_root_fd(&target_dir).unwrap();
    let insp = inspect_dir_subtree_fd(&fd_d, st.st_dev, &target_dir, st.st_mtime).unwrap();
    drop(fd_d);

    let mut env = ctx.env.clone();
    env.insert(
        "AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS".to_string(),
        "2000".to_string(),
    );

    let cancel = crate::sys::CancelToken::new();
    let cancel_trigger = std::sync::Arc::clone(&cancel);
    let cache_for_thread = cache_root.clone();
    // Wait until quarantine entry appears (deterministic sync with helper!) then trigger cancel!
    let waiter = thread::spawn(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(rd) = fs::read_dir(&cache_for_thread)
                && rd.flatten().any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".ai-control-rm-")
                })
            {
                cancel_trigger.trigger();
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        cancel_trigger.trigger();
    });

    let err = run_fd_relative_helper_with_timeout(
        &[],
        &cache_root,
        Path::new("r18-04-coop-dir"),
        st.st_dev,
        st.st_ino,
        st.st_mtime,
        st.st_mtime_nsec,
        FallbackKind::Dir,
        &insp.entries,
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &env,
        None,
        Some(cancel.as_ref()),
        10.0,
    )
    .unwrap_err();
    waiter.join().unwrap();

    assert_eq!(
        err.kind,
        CleanerErrorKind::Cancelled,
        "R18-04: Cooperative SIGTERM MUST return CleanerErrorKind::Cancelled: {err:?}"
    );
    assert!(
        err.message.contains("[quarantine rolled back cleanly]"),
        "R18-04: Expected clean cooperative JSON rollback notice, got: {err}"
    );
    assert_eq!(
        fs::read_to_string(target_dir.join("important.dat")).unwrap(),
        "KEEP ON SIGTERM",
        "R18-04: Original quarantined directory & file MUST be restored intact!"
    );
    for e in fs::read_dir(&cache_root).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "R18-04: Cooperative rollback left staging entry behind: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r18_05_inherited_stdio_pipe_grandchild_bounded_by_unified_deadline() {
    // R18-05: A leader process that exits immediately while leaving a background grandchild holding
    // stdout/stderr open MUST still finish strictly within the unified deadline (never blocking 30s
    // on unbounded `join()`!) and kill the grandchild process group!
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    fs::create_dir_all(&cache_root).unwrap();
    let dummy = cache_root.join("dummy.txt");
    fs::write(&dummy, b"X").unwrap();
    let md = fs::symlink_metadata(&dummy).unwrap();

    let start = std::time::Instant::now();
    let err = run_fd_relative_helper_with_timeout(
        &["/bin/sh", "-c", "sleep 30 & exit 0", "--"],
        &cache_root,
        Path::new("dummy.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.25,
    )
    .unwrap_err();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "R18-05: Helper hung waiting for inherited grandchild stdio pipe ({elapsed:?})! err={err}"
    );
    assert!(
        err.message.contains("timed out") && err.message.contains("inherited stdio"),
        "R18-05: Expected inherited stdio timeout error, got: {err}"
    );
    assert_eq!(fs::read_to_string(&dummy).unwrap(), "X");
}

#[test]
fn test_r18_06_rust_rollback_validates_identity_before_reverse_rename() {
    // R18-06: Before ANY Rust rollback reverse-rename from quarantine back to the original name,
    // `safe_rollback_rename_fd()` MUST verify the quarantined entry still matches the original
    // `(file_type, dev, ino)`! If an attacker/process replaced the quarantined directory with a
    // different entry (new inode / different file type), rollback MUST refuse and return
    // `CleanerErrorKind::RollbackFailed` without overwriting or renaming the unrelated entry!
    use crate::cleaner::CleanerErrorKind;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let target_dir = cache_root.join("r18-06-dir");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("old.txt"), b"OLD").unwrap();

    let captured_q: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_q_hook = std::sync::Arc::clone(&captured_q);
    ctx.cleaner.set_after_quarantine_hook(move |q_path, _orig| {
        *captured_q_hook.lock().unwrap() = Some(q_path.to_path_buf());
        // Replace the quarantined directory with a completely unrelated regular file!
        fs::remove_dir_all(q_path).unwrap();
        fs::write(q_path, b"UNRELATED REPLACEMENT AT QUARANTINE").unwrap();
    });

    let err = ctx
        .cleaner
        .safe_delete(
            &target_dir,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err.kind,
        CleanerErrorKind::RollbackFailed,
        "R18-06: Identity mismatch on quarantine rollback MUST emit RollbackFailed: {err:?}"
    );
    assert!(
        err.message.contains("quarantine rollback refused"),
        "R18-06: Expected explicit 'quarantine rollback refused' diagnostic, got: {err}"
    );
    assert!(
        !target_dir.exists(),
        "R18-06: Unrelated replacement MUST NOT be reverse-renamed back to original path!"
    );
    let q_path = captured_q.lock().unwrap().clone().unwrap();
    assert_eq!(
        fs::read_to_string(&q_path).unwrap(),
        "UNRELATED REPLACEMENT AT QUARANTINE",
        "R18-06: Unrelated replacement MUST survive untouched at quarantine path!"
    );
}

#[test]
fn test_r19_02_nested_sigterm_inside_child_quarantine_rolls_back_both_child_and_outer_dir() {
    // R19-02 / Neon R19-01: When cooperative SIGTERM hits `FD_REL_DELETE_PY` INSIDE
    // `quarantine_unlink_non_dir` for a child of a directory, Python MUST roll back BOTH the
    // child quarantine AND the outer directory quarantine cleanly (never calling `sys.exit()`
    // inside child quarantine and stranding `.ai-control-rm-*`!) AND report accurate `removed_entries`!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();

    // Helper: run one nested-SIGTERM case pausing on child index 1 or 2
    let run_case = |dir_name: &str, child_idx: &str| {
        let target_dir = cache_root.join(dir_name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("child1.txt"), b"CHILD ONE").unwrap();
        fs::write(target_dir.join("child2.txt"), b"CHILD TWO").unwrap();

        let (fd_d, st) = open_trusted_root_fd(&target_dir).unwrap();
        let insp = inspect_dir_subtree_fd(&fd_d, st.st_dev, &target_dir, st.st_mtime).unwrap();
        drop(fd_d);

        let mut env = ctx.env.clone();
        env.insert(
            "AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS".to_string(),
            "2000".to_string(),
        );
        env.insert(
            "AI_CONTROL_TEST_PAUSE_CHILD_INDEX".to_string(),
            child_idx.to_string(),
        );
        let cancel = crate::sys::CancelToken::new();
        let cancel_trigger = std::sync::Arc::clone(&cancel);
        let cache_for_thread = cache_root.clone();
        let want_child_idx: usize = child_idx.parse().unwrap();
        // Wait until a nested `.ai-control-rm-*` child appears inside the outer `.ai-control-rm-*`
        // directory (and for child #2, wait until the first child has already been unlinked, so
        // only 2 entries remain: 1 unremoved child + 1 quarantined child -> total 1 entry? Actually
        // in dir of 2 files, during child #2 quarantine only 1 entry exists inside outer_q!).
        let waiter = thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Ok(rd) = fs::read_dir(&cache_for_thread) {
                    for outer in rd.flatten() {
                        if outer
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".ai-control-rm-")
                            && let Ok(inner_rd) = fs::read_dir(outer.path())
                        {
                            let inner_names: Vec<String> = inner_rd
                                .flatten()
                                .map(|e| e.file_name().to_string_lossy().into_owned())
                                .collect();
                            let has_inner_q =
                                inner_names.iter().any(|n| n.starts_with(".ai-control-rm-"));
                            let expected_len = if want_child_idx == 1 { 2 } else { 1 };
                            if has_inner_q && inner_names.len() == expected_len {
                                cancel_trigger.trigger();
                                return;
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            cancel_trigger.trigger();
        });

        let err = run_fd_relative_helper_with_timeout(
            &[],
            &cache_root,
            Path::new(dir_name),
            st.st_dev,
            st.st_ino,
            st.st_mtime,
            st.st_mtime_nsec,
            FallbackKind::Dir,
            &insp.entries,
            false,
            None,
            None,
            Path::new("/proc/self/mountinfo"),
            &env,
            None,
            Some(cancel.as_ref()),
            10.0,
        )
        .unwrap_err();
        waiter.join().unwrap();
        (target_dir, err)
    };

    // Case A: SIGTERM during child #1 quarantine -> 0 items removed, BOTH child #1, child #2, and
    // outer dir restored cleanly with zero `.ai-control-rm-*` leftovers!
    let (dir_a, err_a) = run_case("r19-02-child1", "1");
    assert_eq!(err_a.kind, CleanerErrorKind::Cancelled, "{err_a:?}");
    assert!(
        err_a.message.contains("[quarantine rolled back cleanly]")
            && !err_a.message.contains("Partial cleanup failure"),
        "R19-02 Case A expected clean zero-removal rollback, got: {err_a}"
    );
    assert_eq!(
        fs::read_to_string(dir_a.join("child1.txt")).unwrap(),
        "CHILD ONE"
    );
    assert_eq!(
        fs::read_to_string(dir_a.join("child2.txt")).unwrap(),
        "CHILD TWO"
    );

    // Case B: SIGTERM during child #2 quarantine (after child #1 was unlinked!) -> reports
    // `removed 1 item(s) before abort`, rolls back BOTH child #2 AND outer dir cleanly, zero leftovers!
    let (dir_b, err_b) = run_case("r19-02-child2", "2");
    assert_eq!(err_b.kind, CleanerErrorKind::Cancelled, "{err_b:?}");
    assert!(
        err_b
            .message
            .contains("Partial cleanup failure (removed 1 item(s) before abort)")
            && err_b.message.contains("[quarantine rolled back cleanly]"),
        "R19-02 Case B expected accurate removed_entries=1 + clean outer/child rollback, got: {err_b}"
    );
    assert!(
        dir_b.exists(),
        "R19-02 Case B: Outer directory MUST be restored (not stranded as .ai-control-rm-*!)"
    );
    let surviving_b: Vec<String> = fs::read_dir(&dir_b)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        surviving_b.len(),
        1,
        "R19-02 Case B: 2nd child MUST be restored intact inside restored outer dir: {surviving_b:?}"
    );
    assert!(
        !surviving_b[0].starts_with(".ai-control-rm-"),
        "R19-02 Case B: inner child must not stay quarantined: {surviving_b:?}"
    );

    // Zero stranded `.ai-control-rm-*` entries anywhere under `cache_root`!
    for e in fs::read_dir(&cache_root).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "R19-02: Stranded outer quarantine entry: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r19_04_cancellation_after_last_child_before_final_rmdir_preserves_outer_dir() {
    // R19-04: When cancellation triggers right after removing the LAST child (1 of 1), recursive
    // deletion MUST halt BEFORE outer `unlinkat(REMOVEDIR)`, roll back the outer directory cleanly,
    // leave zero `.ai-control-rm-*` staging leftovers, and return `CleanerErrorKind::Cancelled`!
    use crate::cleaner::CleanerErrorKind;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let target_dir = cache_root.join("r19-04-single-child");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("only.txt"), b"ONLY").unwrap();

    let cancel = std::sync::Arc::clone(&ctx.cancel);
    ctx.cleaner.set_after_first_child_removed_hook(move || {
        cancel.trigger();
    });

    let err = ctx
        .cleaner
        .safe_delete(
            &target_dir,
            std::slice::from_ref(&cache_root),
            false,
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(
        err.kind,
        CleanerErrorKind::Cancelled,
        "R19-04: Cancellation after last child MUST return CleanerErrorKind::Cancelled: {err:?}"
    );
    assert!(
        err.message.contains("Partial cleanup failure")
            && err.message.contains("removed 1 item(s)"),
        "R19-04: Expected partial progress report, got: {err}"
    );
    assert!(
        target_dir.is_dir(),
        "R19-04: Outer directory MUST NOT be removed when cancelled before final REMOVEDIR!"
    );
    for e in fs::read_dir(&cache_root).unwrap().flatten() {
        assert!(
            !e.file_name()
                .to_string_lossy()
                .starts_with(".ai-control-rm-"),
            "R19-04: Leftover quarantine entry: {:?}",
            e.file_name()
        );
    }
}

#[test]
fn test_r19_06_r20_04_independent_stdout_stderr_over_64kib_and_pipe_read_error() {
    // R19-06 + R20-04:
    //  (A) Stdout-only >64 KiB grandchild (stderr redirected `2>/dev/null` for ENTIRE subshell!)
    //      still times out instead of mistaking the 64 KiB capture cap for EOF!
    //  (B) Stderr-only >64 KiB grandchild (stdout redirected `1>/dev/null` for ENTIRE subshell!)
    //      independently times out instead of mistaking the 64 KiB capture cap for EOF!
    //  (C) Non-`Interrupted` `io::Error` in `spawn_bounded_pipe_reader` propagates distinctly as
    //      `PipeDrainOutcome::ReadError` (NEVER silently converted into `PipeDrainOutcome::Eof`)!
    use crate::cleaner::priv_ops::{
        PipeDrainOutcome, drain_rx_bounded, run_fd_relative_helper_with_timeout,
        spawn_bounded_pipe_reader,
    };
    use std::io;
    use std::sync::mpsc;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    fs::create_dir_all(&cache_root).unwrap();
    let dummy = cache_root.join("dummy-r19-06.txt");
    fs::write(&dummy, b"KEEP").unwrap();
    let md = fs::symlink_metadata(&dummy).unwrap();

    for (label, cmd_str) in [
        (
            "stdout-only",
            "(dd if=/dev/zero bs=4096 count=32; sleep 30) 2>/dev/null & exit 0",
        ),
        (
            "stderr-only",
            "(dd if=/dev/zero bs=4096 count=32 >&2; sleep 30) 1>/dev/null & exit 0",
        ),
    ] {
        let start = std::time::Instant::now();
        let err = run_fd_relative_helper_with_timeout(
            &["/bin/sh", "-c", cmd_str, "--"],
            &cache_root,
            Path::new("dummy-r19-06.txt"),
            md.dev(),
            md.ino(),
            md.mtime(),
            md.mtime_nsec() as u64,
            FallbackKind::File,
            &[],
            false,
            None,
            None,
            Path::new("/proc/self/mountinfo"),
            &ctx.env,
            None,
            None,
            0.30,
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "R20-04 ({label}): Helper hung waiting for >64 KiB grandchild pipe ({elapsed:?})! err={err}"
        );
        assert!(
            err.message.contains("timed out") && err.message.contains("inherited stdio"),
            "R20-04 ({label}): Expected inherited-stdio timeout error (NOT false EOF!), got: {err}"
        );
    }
    assert_eq!(fs::read_to_string(&dummy).unwrap(), "KEEP");

    // (C) Failing Read returning non-EINTR io::Error MUST produce PipeDrainOutcome::ReadError!
    struct FailingReader;
    impl io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("simulated EIO"))
        }
    }
    let (tx, rx) = mpsc::channel();
    let shared = spawn_bounded_pipe_reader(FailingReader, tx);
    let out = drain_rx_bounded(
        &rx,
        &shared,
        std::time::Instant::now() + Duration::from_secs(2),
        None,
    );
    match out {
        PipeDrainOutcome::ReadError { err: msg, .. } => assert!(
            msg.contains("simulated EIO"),
            "Expected simulated EIO in ReadError, got: {msg}"
        ),
        other => panic!("R20-04: Expected PipeDrainOutcome::ReadError, got: {other:?}"),
    }
}

#[test]
fn test_r20_02_simultaneous_outer_and_inner_rollback_failures_preserve_both_recovery_paths() {
    // R20-02:
    //  (A) When BOTH outer AND inner rollback fail during nested SIGTERM, the structured JSON
    //      report and Rust error MUST preserve BOTH recovery paths: `parent/<outer_qname>` AND
    //      `parent/<outer_qname>/<inner_qname>`!
    //  (B) When ONLY inner rollback fails (outer dir rolls back cleanly), the recovery path MUST
    //      point to `<target_dir>/<inner_qname>` (under the restored original target dir)!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();

    let run_rb_case = |dir_name: &str, block_outer: bool| {
        let target_dir = cache_root.join(dir_name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("child1.txt"), b"CHILD ONE").unwrap();

        let (fd_d, st) = open_trusted_root_fd(&target_dir).unwrap();
        let insp = inspect_dir_subtree_fd(&fd_d, st.st_dev, &target_dir, st.st_mtime).unwrap();
        drop(fd_d);

        let mut env = ctx.env.clone();
        env.insert(
            "AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS".to_string(),
            "2000".to_string(),
        );
        env.insert(
            "AI_CONTROL_TEST_PAUSE_CHILD_INDEX".to_string(),
            "1".to_string(),
        );

        let cancel = crate::sys::CancelToken::new();
        let cancel_trigger = std::sync::Arc::clone(&cancel);
        let cache_for_thread = cache_root.clone();
        let orig_dir_for_thread = target_dir.clone();
        let captured = std::sync::Arc::new(std::sync::Mutex::new((String::new(), String::new())));
        let captured_cb = std::sync::Arc::clone(&captured);

        let waiter = thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Ok(rd) = fs::read_dir(&cache_for_thread) {
                    for outer in rd.flatten() {
                        let oname = outer.file_name().to_string_lossy().into_owned();
                        if oname.starts_with(".ai-control-rm-")
                            && let Ok(inner_rd) = fs::read_dir(outer.path())
                        {
                            for inner in inner_rd.flatten() {
                                let iname = inner.file_name().to_string_lossy().into_owned();
                                if iname.starts_with(".ai-control-rm-") {
                                    // Block inner rollback by occupying original `child1.txt`!
                                    fs::write(outer.path().join("child1.txt"), b"BLOCKER").unwrap();
                                    if block_outer {
                                        // Block outer rollback by occupying original `dir_name`!
                                        fs::create_dir(&orig_dir_for_thread).unwrap();
                                    }
                                    *captured_cb.lock().unwrap() = (oname, iname);
                                    cancel_trigger.trigger();
                                    return;
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            cancel_trigger.trigger();
        });

        let err = run_fd_relative_helper_with_timeout(
            &[],
            &cache_root,
            Path::new(dir_name),
            st.st_dev,
            st.st_ino,
            st.st_mtime,
            st.st_mtime_nsec,
            FallbackKind::Dir,
            &insp.entries,
            false,
            None,
            None,
            Path::new("/proc/self/mountinfo"),
            &env,
            None,
            Some(cancel.as_ref()),
            10.0,
        )
        .unwrap_err();
        waiter.join().unwrap();
        let (outer_q, inner_q) = captured.lock().unwrap().clone();
        (target_dir, outer_q, inner_q, err)
    };

    // (A) Simultaneous outer + inner rollback failures -> BOTH paths reported!
    let (_dir_a, outer_q_a, inner_q_a, err_a) = run_rb_case("r20-02-both", true);
    assert_eq!(err_a.kind, CleanerErrorKind::RollbackFailed, "{err_a:?}");
    let exp_outer_a = cache_root.join(&outer_q_a).display().to_string();
    let exp_inner_a = cache_root
        .join(&outer_q_a)
        .join(&inner_q_a)
        .display()
        .to_string();
    assert!(
        err_a.message.contains(&exp_outer_a) && err_a.message.contains(&exp_inner_a),
        "R20-02 (A): Simultaneous rollback failure MUST report BOTH {exp_outer_a} AND {exp_inner_a}, got: {err_a}"
    );
    // Clean up quarantined staging dir from case A so case B starts with a clean `cache_root`
    fs::remove_dir_all(cache_root.join(&outer_q_a)).unwrap();

    // (B) Inner-only rollback failure (outer rolled back cleanly) -> `<target_dir>/<inner_qname>`!
    let (dir_b, _outer_q_b, inner_q_b, err_b) = run_rb_case("r20-02-inner-only", false);
    assert_eq!(err_b.kind, CleanerErrorKind::RollbackFailed, "{err_b:?}");
    let exp_inner_b = dir_b.join(&inner_q_b).display().to_string();
    assert!(
        err_b.message.contains(&exp_inner_b),
        "R20-02 (B): Inner-only rollback failure MUST report {exp_inner_b}, got: {err_b}"
    );
    assert_eq!(
        fs::read_to_string(dir_b.join(&inner_q_b)).unwrap(),
        "CHILD ONE"
    );
}

#[test]
fn test_r21_02_non_cancel_inner_and_outer_rollback_paths_in_python_and_native_rust() {
    // R21-02: Non-cancellation inner rollback failures MUST preserve exact recovery locations in
    // BOTH `FD_REL_DELETE_PY` (`priv_ops.rs`) AND native Rust (`fd_ops.rs` + `cleaner/mod.rs`),
    // resolving inner paths ONLY AFTER knowing whether outer rollback succeeded or stayed quarantined!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{inspect_dir_subtree_fd, open_trusted_root_fd};
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();

    // --- Part A: Python helper (`priv_ops.rs`) ordinary non-cancel error (replacement during
    //     child quarantine + blocked rollback) for BOTH outer+inner fail AND inner-only fail! ---
    let run_py_non_cancel = |dir_name: &str, block_outer: bool| {
        let target_dir = cache_root.join(dir_name);
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("child1.txt"), b"ORIG CHILD").unwrap();
        let (fd_d, st) = open_trusted_root_fd(&target_dir).unwrap();
        let insp = inspect_dir_subtree_fd(&fd_d, st.st_dev, &target_dir, st.st_mtime).unwrap();
        drop(fd_d);

        let mut env = ctx.env.clone();
        env.insert(
            "AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS".to_string(),
            "250".to_string(),
        );
        env.insert(
            "AI_CONTROL_TEST_PAUSE_CHILD_INDEX".to_string(),
            "1".to_string(),
        );

        let cache_for_thread = cache_root.clone();
        let orig_dir_for_thread = target_dir.clone();
        let captured = std::sync::Arc::new(std::sync::Mutex::new((String::new(), String::new())));
        let captured_cb = std::sync::Arc::clone(&captured);

        let waiter = thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Ok(rd) = fs::read_dir(&cache_for_thread) {
                    for outer in rd.flatten() {
                        let oname = outer.file_name().to_string_lossy().into_owned();
                        if oname.starts_with(".ai-control-rm-")
                            && let Ok(inner_rd) = fs::read_dir(outer.path())
                        {
                            for inner in inner_rd.flatten() {
                                let iname = inner.file_name().to_string_lossy().into_owned();
                                if iname.starts_with(".ai-control-rm-") {
                                    // Replace quarantined child (causes non-cancel identity mismatch
                                    // AND identity-verified inner rollback refusal — NO SIGTERM!)
                                    fs::remove_file(inner.path()).unwrap();
                                    fs::write(inner.path(), b"REPLACED CHILD").unwrap();
                                    if block_outer {
                                        fs::create_dir(&orig_dir_for_thread).unwrap();
                                    }
                                    *captured_cb.lock().unwrap() = (oname, iname);
                                    return;
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        let err = run_fd_relative_helper_with_timeout(
            &[],
            &cache_root,
            Path::new(dir_name),
            st.st_dev,
            st.st_ino,
            st.st_mtime,
            st.st_mtime_nsec,
            FallbackKind::Dir,
            &insp.entries,
            false,
            None,
            None,
            Path::new("/proc/self/mountinfo"),
            &env,
            None,
            None,
            10.0,
        )
        .unwrap_err();
        waiter.join().unwrap();
        let (outer_q, inner_q) = captured.lock().unwrap().clone();
        (target_dir, outer_q, inner_q, err)
    };

    let (dir_pa, oq_pa, iq_pa, err_pa) = run_py_non_cancel("r21-02-py-both", true);
    assert_eq!(err_pa.kind, CleanerErrorKind::RollbackFailed, "{err_pa:?}");
    let exp_outer_pa = cache_root.join(&oq_pa).display().to_string();
    let exp_inner_pa = cache_root.join(&oq_pa).join(&iq_pa).display().to_string();
    assert!(
        err_pa.message.contains(&exp_outer_pa) && err_pa.message.contains(&exp_inner_pa),
        "R21-02 Py (both): MUST report BOTH {exp_outer_pa} AND {exp_inner_pa}, got: {err_pa}"
    );
    assert!(
        !err_pa
            .message
            .contains(&dir_pa.join(&iq_pa).display().to_string())
    );
    fs::remove_dir_all(cache_root.join(&oq_pa)).unwrap();

    let (dir_pb, _oq_pb, iq_pb, err_pb) = run_py_non_cancel("r21-02-py-inner", false);
    assert_eq!(err_pb.kind, CleanerErrorKind::RollbackFailed, "{err_pb:?}");
    let exp_inner_pb = dir_pb.join(&iq_pb).display().to_string();
    assert!(
        err_pb.message.contains(&exp_inner_pb),
        "R21-02 Py (inner-only): MUST report {exp_inner_pb}, got: {err_pb}"
    );
    fs::remove_dir_all(&dir_pb).unwrap();

    // --- Part B: Native Rust (`fd_ops.rs` + `cleaner/mod.rs`) outer+inner AND inner-only rollback ---
    let run_rust_case = |dir_name: &str, block_outer: bool| {
        let target_dir = cache_root.join(dir_name);
        let sub_dir = target_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("leaf.txt"), b"ORIG LEAF").unwrap();

        let captured = std::sync::Arc::new(std::sync::Mutex::new((PathBuf::new(), PathBuf::new())));
        let captured_cb = std::sync::Arc::clone(&captured);
        let orig_dir = target_dir.clone();
        ctx.cleaner
            .set_after_nested_quarantine_hook(move |inner_q_abs, _orig_abs| {
                // Replace quarantined leaf (causes identity mismatch & inner rollback refusal!)
                fs::remove_file(inner_q_abs).unwrap();
                fs::write(inner_q_abs, b"REPLACED LEAF").unwrap();
                if block_outer {
                    fs::create_dir(&orig_dir).unwrap();
                }
                let outer_q_dir = inner_q_abs
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .to_path_buf();
                let inner_rel = inner_q_abs
                    .strip_prefix(&outer_q_dir)
                    .unwrap()
                    .to_path_buf();
                *captured_cb.lock().unwrap() = (outer_q_dir, inner_rel);
            });

        let err = ctx
            .cleaner
            .safe_delete(
                &target_dir,
                std::slice::from_ref(&cache_root),
                false,
                false,
                false,
            )
            .unwrap_err();
        let (outer_q_dir, inner_rel) = captured.lock().unwrap().clone();
        (target_dir, outer_q_dir, inner_rel, err)
    };

    let (dir_ra, oq_ra, irel_ra, err_ra) = run_rust_case("r21-02-rust-both", true);
    assert_eq!(err_ra.kind, CleanerErrorKind::RollbackFailed, "{err_ra:?}");
    let exp_outer_ra = oq_ra.display().to_string();
    let exp_inner_ra = oq_ra.join(&irel_ra).display().to_string();
    let stale_inner_ra = dir_ra.join(&irel_ra).display().to_string();
    assert!(
        err_ra.message.contains(&exp_outer_ra) && err_ra.message.contains(&exp_inner_ra),
        "R21-02 Rust (both): MUST report BOTH {exp_outer_ra} AND {exp_inner_ra}, got: {err_ra}"
    );
    assert!(
        !err_ra.message.contains(&stale_inner_ra),
        "R21-02 Rust (both): MUST NOT report stale path {stale_inner_ra}, got: {err_ra}"
    );

    let (dir_rb, _oq_rb, irel_rb, err_rb) = run_rust_case("r21-02-rust-inner", false);
    assert_eq!(err_rb.kind, CleanerErrorKind::RollbackFailed, "{err_rb:?}");
    let exp_inner_rb = dir_rb.join(&irel_rb).display().to_string();
    assert!(
        err_rb.message.contains(&exp_inner_rb),
        "R21-02 Rust (inner-only): MUST report restored-parent path {exp_inner_rb}, got: {err_rb}"
    );
    assert_eq!(
        fs::read_to_string(dir_rb.join(&irel_rb)).unwrap(),
        "REPLACED LEAF"
    );
}

#[test]
fn test_r22_03_non_utf8_recovery_paths_survive_json_transport_on_cancel_and_non_cancel() {
    // R22-03: Non-UTF-8 (`0xff`) directory names in `FD_REL_DELETE_PY` MUST be transported as
    // raw byte arrays (`quarantine_paths_bytes`) with zero JSON lone surrogates (`\udcff`), so
    // `serde_json` deserializes cleanly on BOTH cancellation AND non-cancellation rollback failures
    // and Rust preserves the exact `\xff`-escaped recovery path(s)!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{
        format_recovery_path_bytes, inspect_dir_subtree_fd, open_trusted_root_fd,
    };
    use crate::cleaner::priv_ops::run_fd_relative_helper_with_timeout;

    assert_eq!(
        format_recovery_path_bytes(b"/tmp/bad\xffsub/.ai-control-rm-1"),
        r"/tmp/bad\xffsub/.ai-control-rm-1"
    );

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    let bad_sub_os = OsStr::from_bytes(b"bad\xffsub");

    let run_non_utf8_case = |dir_name: &str, trigger_cancel: bool, block_outer: bool| {
        let target_dir = cache_root.join(dir_name);
        let sub_dir = target_dir.join(bad_sub_os);
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("leaf.txt"), b"NON UTF8 LEAF").unwrap();

        let (fd_d, st) = open_trusted_root_fd(&target_dir).unwrap();
        let insp = inspect_dir_subtree_fd(&fd_d, st.st_dev, &target_dir, st.st_mtime).unwrap();
        drop(fd_d);

        let mut env = ctx.env.clone();
        env.insert(
            "AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS".to_string(),
            if trigger_cancel { "2000" } else { "250" }.to_string(),
        );
        env.insert(
            "AI_CONTROL_TEST_PAUSE_CHILD_INDEX".to_string(),
            "1".to_string(),
        );

        let cancel = crate::sys::CancelToken::new();
        let cancel_cb = std::sync::Arc::clone(&cancel);
        let cache_for_thread = cache_root.clone();
        let orig_dir_for_thread = target_dir.clone();
        let captured = std::sync::Arc::new(std::sync::Mutex::new((String::new(), String::new())));
        let captured_cb = std::sync::Arc::clone(&captured);

        let waiter = thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                if let Ok(rd) = fs::read_dir(&cache_for_thread) {
                    for outer in rd.flatten() {
                        let oname = outer.file_name().to_string_lossy().into_owned();
                        if oname.starts_with(".ai-control-rm-") {
                            let nested_bad = outer.path().join(OsStr::from_bytes(b"bad\xffsub"));
                            if let Ok(inner_rd) = fs::read_dir(&nested_bad) {
                                for inner in inner_rd.flatten() {
                                    let iname = inner.file_name().to_string_lossy().into_owned();
                                    if iname.starts_with(".ai-control-rm-") {
                                        if trigger_cancel {
                                            // Occupy original leaf to fail inner rollback on SIGTERM
                                            fs::write(nested_bad.join("leaf.txt"), b"BLOCKER")
                                                .unwrap();
                                        } else {
                                            // Replace quarantined leaf to trigger non-cancel mismatch + rollback refusal
                                            fs::remove_file(inner.path()).unwrap();
                                            fs::write(inner.path(), b"REPLACED").unwrap();
                                        }
                                        if block_outer {
                                            fs::create_dir(&orig_dir_for_thread).unwrap();
                                        }
                                        *captured_cb.lock().unwrap() = (oname, iname);
                                        if trigger_cancel {
                                            cancel_cb.trigger();
                                        }
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            if trigger_cancel {
                cancel_cb.trigger();
            }
        });

        let err = run_fd_relative_helper_with_timeout(
            &[],
            &cache_root,
            Path::new(dir_name),
            st.st_dev,
            st.st_ino,
            st.st_mtime,
            st.st_mtime_nsec,
            FallbackKind::Dir,
            &insp.entries,
            false,
            None,
            None,
            Path::new("/proc/self/mountinfo"),
            &env,
            None,
            if trigger_cancel {
                Some(cancel.as_ref())
            } else {
                None
            },
            10.0,
        )
        .unwrap_err();
        waiter.join().unwrap();
        let (oq, iq) = captured.lock().unwrap().clone();
        (target_dir, oq, iq, err)
    };

    // Case A: Cancellation rollback failure inside `bad\xffsub` (outer restored, inner stranded!)
    let (dir_a, _oq_a, iq_a, err_a) = run_non_utf8_case("r22-03-cancel", true, false);
    assert_eq!(err_a.kind, CleanerErrorKind::RollbackFailed, "{err_a:?}");
    let exp_a = format!(r"{}/bad\xffsub/{iq_a}", dir_a.display());
    assert!(
        err_a.message.contains("rollback_failed") && err_a.message.contains(&exp_a),
        "R22-03 Case A (cancel): Expected parsed JSON rollback_failed + escaped non-UTF-8 path {exp_a}, got: {err_a}"
    );
    fs::remove_dir_all(&dir_a).unwrap();

    // Case B: Non-cancellation simultaneous outer+inner rollback failure inside `bad\xffsub`!
    let (_dir_b, oq_b, iq_b, err_b) = run_non_utf8_case("r22-03-noncancel", false, true);
    assert_eq!(err_b.kind, CleanerErrorKind::RollbackFailed, "{err_b:?}");
    let exp_outer_b = cache_root.join(&oq_b).display().to_string();
    let exp_inner_b = format!(r"{}/{oq_b}/bad\xffsub/{iq_b}", cache_root.display());
    assert!(
        err_b.message.contains(&exp_outer_b) && err_b.message.contains(&exp_inner_b),
        "R22-03 Case B (non-cancel): Expected BOTH {exp_outer_b} AND {exp_inner_b}, got: {err_b}"
    );
}

#[test]
fn test_r23_03_unambiguous_reversible_recovery_path_escaping_and_native_rust() {
    // R23-03: `format_recovery_path_bytes` MUST be strictly injective/reversible across literal
    // backslashes, invalid UTF-8 bytes, and ASCII control bytes, AND native Rust rollback paths
    // in `cleaner/mod.rs` MUST format non-UTF-8 vs backslash-escaped names distinctly!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::fd_ops::{format_recovery_path, format_recovery_path_bytes};

    // Exact inverse decoder for `format_recovery_path_bytes`
    fn unescape_recovery_path(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                assert!(i + 1 < bytes.len(), "dangling escape in {s:?}");
                match bytes[i + 1] {
                    b'\\' => {
                        out.push(b'\\');
                        i += 2;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 2;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 2;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 2;
                    }
                    b'x' => {
                        let hex = std::str::from_utf8(&bytes[i + 2..i + 4]).unwrap();
                        out.push(u8::from_str_radix(hex, 16).unwrap());
                        i += 4;
                    }
                    other => panic!("unexpected escape \\{}", other as char),
                }
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    let raw_non_utf8 = b"/tmp/bad\xffsub/file";
    let raw_literal_esc = b"/tmp/bad\\xffsub/file";
    let raw_controls = b"/tmp/a\nb\rc\td\x01\x7f/caf\xc3\xa9";

    let f_non_utf8 = format_recovery_path_bytes(raw_non_utf8);
    let f_literal_esc = format_recovery_path_bytes(raw_literal_esc);
    let f_controls = format_recovery_path_bytes(raw_controls);

    assert_eq!(f_non_utf8, r"/tmp/bad\xffsub/file");
    assert_eq!(f_literal_esc, r"/tmp/bad\\xffsub/file");
    assert_ne!(
        f_non_utf8, f_literal_esc,
        "R23-03: non-UTF-8 0xff and literal \\xff MUST produce distinct escaped paths!"
    );
    assert_eq!(f_controls, r"/tmp/a\nb\rc\td\x01\x7f/café");
    assert_eq!(unescape_recovery_path(&f_non_utf8), raw_non_utf8);
    assert_eq!(unescape_recovery_path(&f_literal_esc), raw_literal_esc);
    assert_eq!(unescape_recovery_path(&f_controls), raw_controls);

    // Native Rust `cleaner/mod.rs` rollback path on a `bad\xffsub` dir vs `bad\xffsub` literal backslash!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();

    let run_native_sub = |dir_name: &str, sub_bytes: &[u8]| {
        let target_dir = cache_root.join(dir_name);
        let sub_dir = target_dir.join(OsStr::from_bytes(sub_bytes));
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("leaf.txt"), b"ORIG").unwrap();

        let captured = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
        let captured_cb = std::sync::Arc::clone(&captured);
        ctx.cleaner
            .set_after_nested_quarantine_hook(move |inner_q_abs, _orig_abs| {
                fs::remove_file(inner_q_abs).unwrap();
                fs::write(inner_q_abs, b"REPLACED").unwrap();
                let outer_q_dir = inner_q_abs
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .to_path_buf();
                let rel = inner_q_abs
                    .strip_prefix(&outer_q_dir)
                    .unwrap()
                    .to_path_buf();
                *captured_cb.lock().unwrap() = rel;
            });
        let err = ctx
            .cleaner
            .safe_delete(
                &target_dir,
                std::slice::from_ref(&cache_root),
                false,
                false,
                false,
            )
            .unwrap_err();
        let rel = captured.lock().unwrap().clone();
        (target_dir, rel, err)
    };

    let (d1, rel1, e1) = run_native_sub("r23-03-raw", b"bad\xffsub");
    let (d2, rel2, e2) = run_native_sub("r23-03-lit", b"bad\\xffsub");
    assert_eq!(e1.kind, CleanerErrorKind::RollbackFailed, "{e1:?}");
    assert_eq!(e2.kind, CleanerErrorKind::RollbackFailed, "{e2:?}");
    let exp1 = format_recovery_path(&d1.join(&rel1));
    let exp2 = format_recovery_path(&d2.join(&rel2));
    assert!(exp1.contains(r"bad\xffsub/"), "exp1={exp1}");
    assert!(exp2.contains(r"bad\\xffsub/"), "exp2={exp2}");
    assert!(e1.message.contains(&exp1), "e1={e1}");
    assert!(e2.message.contains(&exp2), "e2={e2}");
}

#[test]
fn test_r23_04_compact_base64_52_level_recovery_report_and_truncation_handling() {
    // R23-04:
    //  (A) Compact ASCII Base64 transport in `FD_REL_DELETE_PY::build_bounded_recovery_report`
    //      serializes a 52-level x 255-byte path (including raw 0xff and `\` bytes!) WELL under
    //      `HELPER_STDIO_CAP_BYTES` (65,536 B) and round-trips losslessly through Rust's
    //      `parse_helper_recovery_report` + `decode_helper_recovery_paths`!
    //  (B) Exceeding `_REPORT_BUDGET_BYTES` (e.g. 10 massive 15 KiB paths) stays strictly within
    //      budget and sets `recovery_paths_omitted > 0`!
    //  (C) If a failing helper ever overflows the 65,536-byte stderr capture cap, Rust surfaces an
    //      explicit truncation + quarantine-directory inspection recovery notice!
    use crate::cleaner::fd_ops::format_recovery_path_bytes;
    use crate::cleaner::priv_ops::{
        FD_REL_DELETE_PY_SRC, HELPER_STDIO_CAP_BYTES, decode_helper_recovery_paths,
        parse_helper_recovery_report, run_fd_relative_helper_with_timeout,
    };

    // Strip trailing `main()` call so we can import & invoke the exact production serializer in Python
    let py_lib = FD_REL_DELETE_PY_SRC
        .strip_suffix("\nmain()\n")
        .expect("FD_REL_DELETE_PY must end with main()");

    // Build a 52-level x 255-byte component path containing raw 0xff & literal backslash!
    let mut deep_path = b"/var/cache/dnf5daemon-server/.ai-control-rm-999-1".to_vec();
    let mut comp = vec![b'a'; 250];
    comp.extend_from_slice(b"\\\xffend"); // 255 bytes total!
    assert_eq!(comp.len(), 255);
    for _ in 0..52 {
        deep_path.push(b'/');
        deep_path.extend_from_slice(&comp);
    }
    let outer_path = b"/var/cache/dnf5daemon-server/.ai-control-rm-999-1".to_vec();

    // (A) 52-level x 255-byte outer + inner recovery report via actual Python `build_bounded_recovery_report`
    let driver_a = format!(
        "{py_lib}\n\
         comp = b'a' * 250 + b'\\\\\\xffend'\n\
         outer = b'/var/cache/dnf5daemon-server/.ai-control-rm-999-1'\n\
         deep = outer + (b'/' + comp) * 52\n\
         sys.stdout.write(build_bounded_recovery_report('rollback_failed', 'cancelled by SIGTERM', False, 1, [outer, deep]) + '\\n')\n"
    );
    let out_a = Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-c", &driver_a])
        .output()
        .unwrap();
    assert!(
        out_a.status.success(),
        "Python serializer failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let json_a = String::from_utf8(out_a.stdout).unwrap();
    assert!(
        (json_a.len() as u64) < HELPER_STDIO_CAP_BYTES,
        "R23-04 (A): 52-level x 255-byte Base64 JSON ({} B) MUST fit well under {HELPER_STDIO_CAP_BYTES} B!",
        json_a.len()
    );
    let rep_a = parse_helper_recovery_report(&json_a)
        .expect("52-level Base64 recovery report MUST parse cleanly with serde_json");
    assert_eq!(rep_a.recovery_paths_omitted, 0);
    let decoded_a = decode_helper_recovery_paths(&rep_a);
    assert_eq!(decoded_a.len(), 2);
    assert_eq!(decoded_a[0], format_recovery_path_bytes(&outer_path));
    assert_eq!(decoded_a[1], format_recovery_path_bytes(&deep_path));

    // (B) 10 huge 15 KiB paths -> report-size budget caps JSON under HELPER_STDIO_CAP_BYTES & sets omitted > 0!
    let driver_b = format!(
        "{py_lib}\n\
         big = b'/' + b'x' * 15000\n\
         sys.stdout.write(build_bounded_recovery_report('rollback_failed', 'budget test', False, 2, [big] * 10) + '\\n')\n"
    );
    let out_b = Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-c", &driver_b])
        .output()
        .unwrap();
    assert!(out_b.status.success());
    let json_b = String::from_utf8(out_b.stdout).unwrap();
    assert!((json_b.len() as u64) < HELPER_STDIO_CAP_BYTES);
    let rep_b = parse_helper_recovery_report(&json_b).unwrap();
    assert!(
        rep_b.recovery_paths_omitted > 0,
        "R23-04 (B): Budget cap MUST record recovery_paths_omitted > 0"
    );
    assert!(!decode_helper_recovery_paths(&rep_b).is_empty());

    // (C) Rust capture truncation overflow -> surfaces explicit recovery notice referencing parent dir!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    fs::create_dir_all(&cache_root).unwrap();
    let dummy = cache_root.join("dummy-r23-04.txt");
    fs::write(&dummy, b"KEEP").unwrap();
    let md = fs::symlink_metadata(&dummy).unwrap();

    let err_c = run_fd_relative_helper_with_timeout(
        &[
            "/bin/sh",
            "-c",
            "dd if=/dev/zero bs=4096 count=20 2>/dev/null | tr '\\0' 'X' >&2; exit 2",
            "--",
        ],
        &cache_root,
        Path::new("dummy-r23-04.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        5.0,
    )
    .unwrap_err();
    assert!(
        err_c
            .message
            .contains("stderr output truncated at 65536 bytes")
            && err_c.message.contains(&cache_root.display().to_string())
            && err_c.message.contains(".ai-control-rm-*"),
        "R23-04 (C): Expected explicit stderr truncation recovery notice, got: {err_c}"
    );
}

#[test]
fn test_r24_04_stdout_timeout_and_read_error_preserve_stderr_recovery_report_and_truncation() {
    // R24-04 (Astra P2): A stdout pipe timeout OR stdout ReadError MUST NEVER discard an
    // already-captured stderr recovery report (including non-UTF-8 `0xff` paths!) or stderr
    // truncation notice — BOTH diagnostics MUST be preserved in the returned error!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::priv_ops::{
        FallbackKind, PipeDrainOutcome, finalize_helper_outcome,
        run_fd_relative_helper_with_timeout,
    };
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use std::time::Instant;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    fs::create_dir_all(&cache_root).unwrap();
    let dummy = cache_root.join("dummy-r24-04.txt");
    fs::write(&dummy, b"KEEP").unwrap();
    let md = fs::symlink_metadata(&dummy).unwrap();

    // Build a valid Base64 rollback-failed JSON report carrying a raw `0xff` non-UTF-8 path!
    let mut raw_qpath = cache_root.as_os_str().as_bytes().to_vec();
    raw_qpath.extend_from_slice(b"/bad\xffsub/.ai-control-rm-999-1");
    let b64_qpath = BASE64_STANDARD.encode(&raw_qpath);
    let report_json = serde_json::json!({
        "status": "rollback_failed",
        "rolled_back": false,
        "removed_entries": 1,
        "quarantine_paths_b64": [b64_qpath],
        "recovery_paths_omitted": 0,
        "message": "inner rollback blocked by concurrent entry"
    })
    .to_string();

    // (A) Live subprocess: emits complete stderr recovery JSON + closes stderr, while a
    //     background grandchild holds stdout open past the 0.4s deadline!
    let report_file = home.join("r24-04-report.json");
    fs::write(&report_file, format!("{report_json}\n")).unwrap();
    let sh_cmd_a = format!(
        "cat '{}' >&2; exec 2>&-; (sleep 10) & exit 2",
        report_file.display()
    );
    let t0 = Instant::now();
    let err_a = run_fd_relative_helper_with_timeout(
        &["/bin/sh", "-c", &sh_cmd_a, "--"],
        &cache_root,
        Path::new("dummy-r24-04.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.4,
    )
    .unwrap_err();
    assert!(
        t0.elapsed().as_secs_f64() < 4.0,
        "R24-04 (A): Grandchild holding stdout MUST be bounded & killed promptly ({:?})",
        t0.elapsed()
    );
    assert_eq!(
        err_a.kind,
        CleanerErrorKind::RollbackFailed,
        "R24-04 (A): Expected RollbackFailed preserved over stdout timeout, got: {err_a:?}"
    );
    assert!(
        err_a.message.contains("bad\\xffsub/.ai-control-rm-999-1")
            && err_a.message.contains("stdout pipe timed out"),
        "R24-04 (A): Expected BOTH escaped 0xff recovery path AND stdout timeout in error, got: {err_a}"
    );

    // (B) Live subprocess: stderr overflows 65,536 bytes AND grandchild holds stdout open past 0.4s!
    let err_b = run_fd_relative_helper_with_timeout(
        &[
            "/bin/sh",
            "-c",
            "dd if=/dev/zero bs=4096 count=20 2>/dev/null | tr '\\0' 'X' >&2; exec 2>&-; (sleep 10) & exit 2",
            "--",
        ],
        &cache_root,
        Path::new("dummy-r24-04.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.4,
    )
    .unwrap_err();
    assert_eq!(err_b.kind, CleanerErrorKind::RollbackFailed);
    assert!(
        err_b
            .message
            .contains("stderr output truncated at 65536 bytes")
            && err_b.message.contains(".ai-control-rm-*")
            && err_b.message.contains("stdout pipe timed out"),
        "R24-04 (B): Expected BOTH stderr truncation recovery notice AND stdout timeout, got: {err_b}"
    );

    // (C) Direct `finalize_helper_outcome` unit check: stdout ReadError("EIO") paired with
    //     (1) complete stderr JSON recovery report (0xff path) AND (2) truncated stderr!
    let err_c1 = finalize_helper_outcome(
        PipeDrainOutcome::Eof {
            bytes: format!("{report_json}\n").into_bytes(),
            truncated: false,
        },
        PipeDrainOutcome::ReadError {
            err: "EIO".to_string(),
            bytes: Vec::new(),
            truncated: false,
        },
        false,
        false,
        false,
        false,
        &dummy,
        &cache_root,
        5.0,
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(err_c1.kind, CleanerErrorKind::RollbackFailed);
    assert!(
        err_c1.message.contains("bad\\xffsub/.ai-control-rm-999-1")
            && err_c1.message.contains("stdout read failed: EIO"),
        "R24-04 (C1): Expected BOTH escaped 0xff recovery path AND stdout read error, got: {err_c1}"
    );

    let err_c2 = finalize_helper_outcome(
        PipeDrainOutcome::Eof {
            bytes: vec![b'X'; 65536],
            truncated: true,
        },
        PipeDrainOutcome::ReadError {
            err: "EIO".to_string(),
            bytes: Vec::new(),
            truncated: false,
        },
        false,
        false,
        false,
        false,
        &dummy,
        &cache_root,
        5.0,
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(err_c2.kind, CleanerErrorKind::RollbackFailed);
    assert!(
        err_c2
            .message
            .contains("stderr output truncated at 65536 bytes")
            && err_c2.message.contains(".ai-control-rm-*")
            && err_c2.message.contains("stdout read failed: EIO"),
        "R24-04 (C2): Expected BOTH stderr truncation notice AND stdout read error, got: {err_c2}"
    );
}

#[test]
fn test_r25_04_both_stdout_and_stderr_held_open_preserves_recovery_report_and_truncation() {
    // R25-04 (Astra P2): When a helper writes a complete Base64 non-UTF-8 (`0xff`) recovery report
    // (or overflows >64 KiB) to stderr AND a grandchild holds BOTH stdout AND stderr open past the
    // deadline, incremental shared-buffer capture MUST still decode the recovery path (or
    // truncation notice) AND report the pipe timeout!
    use crate::cleaner::CleanerErrorKind;
    use crate::cleaner::priv_ops::{FallbackKind, run_fd_relative_helper_with_timeout};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use std::time::Instant;

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);
    let cache_root = ctx.hp.cache.clone();
    fs::create_dir_all(&cache_root).unwrap();
    let dummy = cache_root.join("dummy-r25-04.txt");
    fs::write(&dummy, b"KEEP").unwrap();
    let md = fs::symlink_metadata(&dummy).unwrap();

    let mut raw_qpath = cache_root.as_os_str().as_bytes().to_vec();
    raw_qpath.extend_from_slice(b"/bad\xffsub/.ai-control-rm-777-2");
    let b64_qpath = BASE64_STANDARD.encode(&raw_qpath);
    let report_json = serde_json::json!({
        "status": "rollback_failed",
        "rolled_back": false,
        "removed_entries": 2,
        "quarantine_paths_b64": [b64_qpath],
        "recovery_paths_omitted": 0,
        "message": "rollback blocked while grandchild held both pipes"
    })
    .to_string();
    let report_file = home.join("r25-04-report.json");
    fs::write(&report_file, format!("{report_json}\n")).unwrap();

    // (A) Grandchild inherits BOTH stdout AND stderr (no `exec 2>&-`!), so BOTH pipes time out!
    let sh_cmd_a = format!("cat '{}' >&2; (sleep 10) & exit 2", report_file.display());
    let t0 = Instant::now();
    let err_a = run_fd_relative_helper_with_timeout(
        &["/bin/sh", "-c", &sh_cmd_a, "--"],
        &cache_root,
        Path::new("dummy-r25-04.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.4,
    )
    .unwrap_err();
    assert!(
        t0.elapsed().as_secs_f64() < 4.0,
        "R25-04 (A): Grandchild holding both pipes MUST be bounded & killed promptly ({:?})",
        t0.elapsed()
    );
    assert_eq!(err_a.kind, CleanerErrorKind::RollbackFailed);
    assert!(
        err_a.message.contains("bad\\xffsub/.ai-control-rm-777-2")
            && err_a.message.contains("stderr pipe timed out")
            && err_a.message.contains("stdout pipe timed out"),
        "R25-04 (A): Expected decoded 0xff recovery path AND both stderr/stdout timeout notes, got: {err_a}"
    );

    // (B) Stderr overflows >65,536 bytes while grandchild STILL holds BOTH stdout AND stderr open!
    let err_b = run_fd_relative_helper_with_timeout(
        &[
            "/bin/sh",
            "-c",
            "dd if=/dev/zero bs=4096 count=20 2>/dev/null | tr '\\0' 'X' >&2; (sleep 10) & exit 2",
            "--",
        ],
        &cache_root,
        Path::new("dummy-r25-04.txt"),
        md.dev(),
        md.ino(),
        md.mtime(),
        md.mtime_nsec() as u64,
        FallbackKind::File,
        &[],
        false,
        None,
        None,
        Path::new("/proc/self/mountinfo"),
        &ctx.env,
        None,
        None,
        0.4,
    )
    .unwrap_err();
    assert_eq!(err_b.kind, CleanerErrorKind::RollbackFailed);
    assert!(
        err_b
            .message
            .contains("stderr output truncated at 65536 bytes")
            && err_b.message.contains(".ai-control-rm-*")
            && err_b.message.contains("stderr pipe timed out")
            && err_b.message.contains("stdout pipe timed out"),
        "R25-04 (B): Expected truncation recovery notice AND both pipe timeout notes, got: {err_b}"
    );
}
