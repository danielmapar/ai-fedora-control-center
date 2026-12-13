use crate::model::{CleanupTier, DiskSnapshot, Status, TaskResult};
use crate::paths::{HostPaths, SUDO_BIN, resolve_system_bin};
use crate::report::build_report;
use crate::sys::{
    Console, HttpClient, InstanceLock, SudoSession,
    fs_atomic::{
        ensure_private_dir, open_private_append_file, open_private_append_file_in_dir,
        resolve_output_parent, write_private_atomic, write_private_file_in_user_dir,
    },
    http_util::{MAX_API_BYTES, validate_https_url},
    redact::{redact_argv, redact_secrets},
    run_cmd,
};
use crate::tasks::ai_tools::ide::resolve_antigravity_deb_url;
use crate::tasks::ai_tools::{find_file_named, find_file_suffix};
use crate::tasks::cleanup::caches::task_cleanup_safe_caches_and_tmp;
use crate::tasks::cleanup::deep::task_cleanup_deep_builds_and_worktrees;
use crate::tasks::cleanup::podman::{select_podman_targets, validate_container_reinspect_json};
use crate::tasks::clis::cloud::verify_aws_cli_archive;
use crate::tasks::code::git::task_git_repos;
use crate::tasks::code::git_ssh::{
    RepoTransportPolicy, classify_repo_transport, ensure_private_ssh_control_dir,
    is_safe_git_fetch_refspec, is_safe_git_remote_url, verify_git_toplevel,
};
use crate::tasks::system::claude_desktop::collect_rpm_file_lines;
use crate::tasks::system::desktop::is_valid_ego_uuid;
use crate::tasks::system::drivers::verify_displaylink_rpm;
use crate::tests::{backdate_2020, make_test_ctx, run_git};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::thread;
use tempfile::TempDir;

#[test]
fn test_http_rejects_302_https_to_http_downgrade_redirect() {
    // AC-SEC-3: Local TCP mock returns 302 redirecting to plaintext http:// -> MUST be rejected!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://evil.example.invalid/payload\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let origin = format!("http://{addr}");
    let http = HttpClient::new_with_test_loopback_origin(origin.clone());
    let err = http
        .get_bytes(&format!("{origin}/start"), 5, 1)
        .expect_err("Expected 302 downgrade to http:// to be rejected!");
    assert!(
        err.contains("Unsafe redirect") || err.contains("non-HTTPS"),
        "Unexpected error: {err}"
    );
    let _ = srv.join();
}

#[test]
fn test_http_enforces_max_api_bytes_cap_without_oom() {
    // AC-SEC-3: Streaming > 16 MiB response MUST be aborted by MAX_API_BYTES cap!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let over_len = MAX_API_BYTES + 4096;
    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {over_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes());
            let chunk = vec![b'A'; 65536];
            let mut sent = 0usize;
            while sent < over_len {
                let n = (over_len - sent).min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    break;
                }
                sent += n;
            }
        }
    });

    let origin = format!("http://{addr}");
    let http = HttpClient::new_with_test_loopback_origin(origin.clone());
    let err = http
        .get_bytes(&format!("{origin}/bomb"), 10, 1)
        .expect_err("Expected oversized response to fail safety cap!");
    assert!(
        err.contains("safety cap") || err.contains("exceeded"),
        "Unexpected error: {err}"
    );
    let _ = srv.join();
}

#[test]
fn test_url_and_antigravity_origin_allowlist_and_mandatory_hash() {
    // AC-SEC-3 & AC-SEC-6: Enforce HTTPS, reject credentials/third-party hosts, enforce require_hash
    assert!(validate_https_url("http://example.com/a", None).is_err());
    assert!(validate_https_url("https://user:pass@example.com/a", None).is_err());
    assert!(validate_https_url("https://evil.example/a", Some(&["dl.google.com"])).is_err());
    assert!(validate_https_url("https://dl.google.com/a", Some(&["dl.google.com"])).is_ok());

    assert!(
        resolve_antigravity_deb_url("https://evil.attacker.example/antigravity.deb").is_err(),
        "Third-party Antigravity URL must be refused!"
    );
    assert!(
        resolve_antigravity_deb_url("http://dl.google.com/antigravity.deb").is_err(),
        "Plaintext Antigravity URL must be refused!"
    );
    assert!(
        resolve_antigravity_deb_url("../../etc/passwd").is_err(),
        "Traversal Antigravity manifest path must be refused!"
    );
    let ok_url = resolve_antigravity_deb_url("antigravity_1.0_amd64.deb").unwrap();
    assert!(ok_url.starts_with("https://antigravity-hub-auto-updater"));

    // Mandatory hash gate refuses download when require_hash == true and digest is absent
    let td = TempDir::new().unwrap();
    let dest = td.path().join("asset.tar.xz");
    let http = HttpClient::new();
    let err = http
        .download_verified(
            "https://github.com/kovidgoyal/kitty/releases/download/v0.1/kitty.txz",
            &dest,
            None,
            None,
            None,
            None,
            true,
            5,
        )
        .expect_err("Expected require_hash=true with None digest to fail!");
    assert!(err.contains("Mandatory integrity digest missing"));
}

#[test]
fn test_aws_cli_tampered_gpg_sig_and_unsigned_rpm_refused() {
    // AC-SEC-6: AWS CLI v2 tampered detached signature MUST fail verification before extraction!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let ctx = make_test_ctx(&home, CleanupTier::Safe, false);

    let zip_path = td.path().join("awscli.zip");
    let sig_path = td.path().join("awscli.zip.sig");
    fs::write(&zip_path, b"PK\x03\x04fake-aws-payload").unwrap();
    fs::write(
        &sig_path,
        b"-----BEGIN PGP SIGNATURE-----\nINVALID\n-----END PGP SIGNATURE-----\n",
    )
    .unwrap();
    assert!(
        verify_aws_cli_archive(&ctx.http, &sig_path, &zip_path, &ctx.env).is_err(),
        "Tampered AWS CLI signature must be refused!"
    );

    // DisplayLink fake/unsigned RPM MUST be refused before dnf5!
    let fake_rpm = td.path().join("displaylink-fake.rpm");
    fs::write(&fake_rpm, b"not-a-valid-rpm-header").unwrap();
    assert!(
        verify_displaylink_rpm(&ctx, &fake_rpm, "6.2.0-1").is_err(),
        "Fake/unsigned RPM must be refused!"
    );
}

#[test]
fn test_absolute_sudo_path_never_shadowed_by_malicious_path_entry() {
    // AC-SEC-4: Fake executable `sudo` earlier in PATH must NEVER be resolved or invoked!
    let td = TempDir::new().unwrap();
    let fake_bin = td.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let canary = td.path().join("pwned-sudo-canary");
    let fake_sudo = fake_bin.join("sudo");
    fs::write(
        &fake_sudo,
        format!("#!/bin/sh\necho PWNED > '{}'\nexit 0\n", canary.display()),
    )
    .unwrap();
    fs::set_permissions(&fake_sudo, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(SudoSession::sudo_bin(), "/usr/bin/sudo");
    assert_eq!(resolve_system_bin(SUDO_BIN), "/usr/bin/sudo");
    assert!(SUDO_BIN.starts_with('/'));

    // Even if a custom PATH has `fake_bin` FIRST, executing `SUDO_BIN` runs `/usr/bin/sudo`, never `fake_sudo`
    let mut env_map = HashMap::new();
    env_map.insert(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", fake_bin.display()),
    );
    let _ = run_cmd(
        &[SUDO_BIN, "-V"],
        5.0,
        Some(&env_map),
        None,
        None,
        None,
        1.0,
    );
    assert!(
        !canary.exists(),
        "Shadowed PATH sudo was invoked instead of /usr/bin/sudo!"
    );
}

#[test]
fn test_ego_uuid_validation_and_claude_chrome_sandbox_suid_scoping() {
    // AC-SEC-5: Reject path traversal / invalid chars in EGO extension UUIDs
    assert!(is_valid_ego_uuid("appindicatorsupport@rgcjonas.gmail.com"));
    assert!(is_valid_ego_uuid("ai-control@danielmapar"));
    for bad in [
        "", "../evil", "foo/bar", "foo\\bar", ".hidden", "a..b", "bad uuid",
    ] {
        assert!(!is_valid_ego_uuid(bad), "Should reject EGO UUID: {bad:?}");
    }

    // AC-SEC-5: `%attr(4755,root,root)` ONLY on `/usr/lib/claude-desktop/chrome-sandbox` (or `/opt/...`)
    let td = TempDir::new().unwrap();
    let root = td.path();
    let ok_sandbox = root.join("usr/lib/claude-desktop/chrome-sandbox");
    let decoy_doc = root.join("usr/share/doc/chrome-sandbox");
    let decoy_tmp = root.join("tmp/chrome-sandbox");
    for p in [&ok_sandbox, &decoy_doc, &decoy_tmp] {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"elf").unwrap();
    }
    let mut lines = Vec::new();
    collect_rpm_file_lines(root, root, &mut lines).unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l == "%attr(4755,root,root) \"/usr/lib/claude-desktop/chrome-sandbox\""),
        "Expected SUID attr on exact claude-desktop chrome-sandbox path: {lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("4755") && l.contains("/usr/share/doc/chrome-sandbox")),
        "Decoy /usr/share/doc/chrome-sandbox must NOT receive SUID!"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("4755") && l.contains("/tmp/chrome-sandbox")),
        "Decoy /tmp/chrome-sandbox must NOT receive SUID!"
    );
}

#[test]
fn test_private_ssh_control_dir_and_untrusted_repo_sshcommand_never_executed() {
    // AC-SEC-5/AC-SEC-7: Private 0o700 SSH ControlPath outside /tmp + untrusted core.sshCommand refused
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    let ctrl_dir = ensure_private_ssh_control_dir(&hp).unwrap();
    assert!(
        !ctrl_dir.starts_with("/tmp"),
        "SSH ControlPath must never live under shared /tmp: {}",
        ctrl_dir.display()
    );
    let mode = fs::symlink_metadata(&ctrl_dir).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o700, "SSH control dir must be 0o700, got {:o}", mode);

    // Real git repo with repo-local core.sshCommand pointing to a canary payload
    let repo = hp.sigtunnel.join("untrusted-repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "hi\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "init"]);
    let canary = td.path().join("ssh-command-executed");
    let evil_cmd = format!("sh -c 'echo PWNED > {}'", canary.display());
    run_git(&repo, &["config", "--local", "core.sshCommand", &evil_cmd]);
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@example.invalid:org/repo.git",
        ],
    );

    let ctx = make_test_ctx(&home, CleanupTier::None, true);
    let pol = classify_repo_transport(&ctx, &repo, &HashMap::new());
    assert!(
        matches!(pol, RepoTransportPolicy::UntrustedCustomTransport { .. }),
        "Expected UntrustedCustomTransport, got {pol:?}"
    );

    let res = task_git_repos(&ctx);
    assert!(
        !canary.exists(),
        "Untrusted repo core.sshCommand WAS EXECUTED!"
    );
    assert_eq!(
        res.status,
        Status::Skipped,
        "Repo with untrusted transport must be reported Skipped, never UpToDate: {res:?}"
    );
    assert_eq!(ctx.repo_counts().skipped, 1);
}

#[test]
fn test_find_file_ignores_symlinks_and_broken_git_symlink_preserved() {
    // AC-SEC-5/AC-SEC-7: Archive extraction lookups use symlink_metadata; broken .git symlink not deleted
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let outside_bin = home.join("outside-target-bin");
    fs::write(&outside_bin, b"real").unwrap();

    let extracted = td.path().join("extract");
    fs::create_dir_all(&extracted).unwrap();
    symlink(&outside_bin, extracted.join("rex")).unwrap();
    symlink(&outside_bin, extracted.join("foo.deb")).unwrap();
    assert!(
        find_file_named(&extracted, "rex").is_none(),
        "find_file_named must ignore symlinks!"
    );
    assert!(
        find_file_suffix(&extracted, Path::new("foo.deb")).is_none(),
        "find_file_suffix must ignore symlinks!"
    );

    // Broken `.git` symlink inside Claude run-tools/build scratch MUST protect dir from blind deletion
    let ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    let scratch = ctx.hp.claude_run_tools_build.join("tmp-broken-wt");
    fs::create_dir_all(&scratch).unwrap();
    symlink(home.join("nonexistent-gitdir"), scratch.join(".git")).unwrap();
    fs::write(scratch.join("wip.rs"), b"keep").unwrap();
    backdate_2020(&[&scratch.join("wip.rs"), &scratch]);

    let _ = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert!(
        scratch.join("wip.rs").is_file(),
        "Directory with broken .git symlink was deleted as plain scratch!"
    );
}

#[test]
fn test_secret_redaction_and_private_modes_and_bounded_capture() {
    // AC-SEC-8: Canary secrets redacted across Console, run_cmd, Report/TaskResult JSON & snapshots
    let canaries = [
        "secret_bearer_canary_1234",
        "ghp_CanaryToken1234567890ABCD",
        "github_pat_CanaryPat1234567890",
        "sk-ant-CanarySecretKey123456789",
        "AIzaSyCanaryGoogleApiKey1234567890",
        "hunter2canary",
        "query_canary_999",
    ];
    let dirty_text = "\
Authorization: Bearer secret_bearer_canary_1234
token=ghp_CanaryToken1234567890ABCD
pat=github_pat_CanaryPat1234567890
anthropic=sk-ant-CanarySecretKey123456789
google=AIzaSyCanaryGoogleApiKey1234567890
url=https://alice:hunter2canary@example.com/repo?access_token=query_canary_999";

    let cleaned = redact_secrets(dirty_text);
    for c in &canaries {
        assert!(
            !cleaned.contains(c),
            "Canary {c} leaked in redact_secrets: {cleaned}"
        );
    }
    let argv_clean = redact_argv(&[
        "curl",
        "-H",
        "Authorization: Bearer secret_bearer_canary_1234",
        "https://alice:hunter2canary@example.com/api?access_token=query_canary_999",
    ]);
    for c in [
        "secret_bearer_canary_1234",
        "hunter2canary",
        "query_canary_999",
    ] {
        assert!(
            !argv_clean.contains(c),
            "Canary {c} leaked in redact_argv: {argv_clean}"
        );
    }

    // Console log file: verify 0o600 file, 0o700 dir, AND zero canary leakage
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let log_dir = td.path().join("private-logs");
    let log_path = log_dir.join("run.log");
    let console = Console::new(false, true, true, true, Some(log_path.clone())).unwrap();
    console.info(dirty_text);
    console.debug(dirty_text);
    let _ = run_cmd(
        &[
            "/usr/bin/sh",
            "-c",
            "echo 'Authorization: Bearer secret_bearer_canary_1234' >&2; exit 1",
        ],
        5.0,
        None,
        None,
        None,
        Some(&console),
        1.0,
    );
    drop(console);
    assert_eq!(
        fs::symlink_metadata(&log_dir).unwrap().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&log_path).unwrap().mode() & 0o777,
        0o600
    );
    let log_body = fs::read_to_string(&log_path).unwrap();
    for c in &canaries {
        assert!(!log_body.contains(c), "Canary {c} leaked in log file!");
    }

    // Report JSON + atomic private snapshot file
    let ctx = make_test_ctx(&home, CleanupTier::None, true);
    ctx.add_notice(dirty_text);
    let tr = TaskResult::new("t1", "code", "Test", Status::Failed)
        .with_before_after("ok", dirty_text)
        .with_note(dirty_text)
        .with_error(dirty_text);
    let report = build_report(
        &ctx.args,
        &ctx,
        "Fedora",
        "host",
        "6.18",
        &DiskSnapshot::default(),
        &DiskSnapshot::default(),
        &[tr],
        Vec::new(),
        &["t1"],
    );
    let snap_path = td.path().join("state").join("snap.json");
    let json = serde_json::to_string_pretty(&report).unwrap();
    write_private_atomic(&snap_path, json.as_bytes()).unwrap();
    assert_eq!(
        fs::symlink_metadata(snap_path.parent().unwrap())
            .unwrap()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&snap_path).unwrap().mode() & 0o777,
        0o600
    );
    let snap_body = fs::read_to_string(&snap_path).unwrap();
    for c in &canaries {
        assert!(!snap_body.contains(c), "Canary {c} leaked in Report JSON!");
    }

    // Symlink target MUST be refused by private writers & InstanceLock
    let victim = td.path().join("victim.txt");
    fs::write(&victim, b"ORIGINAL").unwrap();
    let sym = td.path().join("sym-dest");
    symlink(&victim, &sym).unwrap();
    assert!(write_private_atomic(&sym, b"OVERWRITE").is_err());
    assert!(open_private_append_file(&sym).is_err());
    assert!(ensure_private_dir(&sym).is_err());
    let mut sym_lock = InstanceLock::new(Some(sym));
    assert!(sym_lock.acquire().is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"ORIGINAL");

    // UID-scoped /tmp fallback path for InstanceLock (when /run/user/<uid> is absent)
    let fallback = InstanceLock::default_lock_path_for(None, 999_999);
    assert_eq!(
        fallback,
        PathBuf::from("/tmp/ai-control-updater-999999/update-py.lock")
    );

    // Bounded stdout capture caps > 5 MiB output preserving head + marker + tail
    let noisy = run_cmd(
        &[
            "/usr/bin/python3",
            "-c",
            "import sys; sys.stdout.write('HEAD_MARK_' + 'X'*(5*1024*1024) + '_TAIL_MARK')",
        ],
        15.0,
        None,
        None,
        None,
        None,
        1.0,
    );
    assert_eq!(noisy.code, 0);
    assert!(noisy.truncated);
    assert!(noisy.stdout.starts_with("HEAD_MARK_"));
    assert!(noisy.stdout.ends_with("_TAIL_MARK"));
    assert!(noisy.stdout.contains("output truncated"));
    assert!(noisy.stdout.len() < 4 * 1024 * 1024 + 512);
}

#[test]
fn test_podman_safe_cleanup_protects_paused_running_and_ambiguous_volumes() {
    // AC-SEC-10 + R2-06: Require affirmative management labels (NEVER `tmp-` prefix heuristic!)
    // and strict valid boolean/state metadata during reinspection!
    let ephem_label = serde_json::json!({"ai-control.ephemeral": "true"});
    let st_label = serde_json::json!({"sigtunnel.ephemeral": "true"});
    let containers = vec![
        serde_json::json!({"Id": "c10000000001", "Names": ["lab-tls-test-ok"], "State": "exited", "ImageID": "aa0000000001", "Labels": ephem_label}),
        serde_json::json!({"Id": "c20000000002", "Names": ["tmp-paused"], "State": "paused", "ImageID": "aa0000000002", "Labels": ephem_label}),
        serde_json::json!({"Id": "c30000000003", "Names": ["tmp-running"], "State": "running", "ImageID": "aa0000000003", "Labels": ephem_label}),
        serde_json::json!({"Id": "c40000000004", "Names": ["tmp-restarting"], "State": "restarting", "ImageID": "aa0000000004", "Labels": ephem_label}),
        serde_json::json!({"Id": "c50000000005", "Names": ["tmp-unknown"], "State": "", "ImageID": "aa0000000005", "Labels": ephem_label}),
        serde_json::json!({"Id": "c60000000006", "Names": ["mt-local-pg"], "State": "exited", "ImageID": "aa0000000006", "Labels": ephem_label}),
        serde_json::json!({"Id": "c70000000007", "Names": ["mt-local-cognito"], "State": "exited", "ImageID": "aa0000000007", "Labels": ephem_label}),
        serde_json::json!({"Id": "c80000000008", "Names": ["tmp-backup"], "State": "exited", "ImageID": "aa0000000008"}),
        serde_json::json!({"Id": "c90000000009", "Names": ["ci-local-test-1"], "State": "created", "ImageID": "aa0000000009", "Labels": st_label}),
        serde_json::json!({"Id": "ca000000000a", "Names": ["lab-tls-test-unlabeled"], "State": "exited", "ImageID": "aa000000000a", "Labels": {}}),
    ];
    let hex_anon_dangling = "a".repeat(64);
    let hex_missing_anon = "b".repeat(64);
    let hex_false_anon = "c".repeat(64);
    let hex_mounted = "d".repeat(64);
    let volumes = vec![
        serde_json::json!({"Name": hex_anon_dangling, "Anonymous": true, "MountCount": 0}),
        serde_json::json!({"Name": hex_missing_anon, "MountCount": 0}),
        serde_json::json!({"Name": hex_false_anon, "Anonymous": false, "MountCount": 0}),
        serde_json::json!({"Name": hex_mounted, "Anonymous": true, "MountCount": 1}),
        serde_json::json!({"Name": "mt-gradle-cache", "Anonymous": false, "MountCount": 0}),
    ];
    let images = vec![
        serde_json::json!({"Id": "aa0000000006", "Names": ["docker.io/library/postgres:16"], "Size": 400_000_000u64, "Created": 1_000_000i64}),
        serde_json::json!({"Id": "aa0000000007", "Names": ["local/cognito:latest"], "Size": 200_000_000u64, "Created": 1_000_000i64}),
        serde_json::json!({"Id": "dd0000000001", "Dangling": true, "Size": 50_000_000u64, "Created": 1_000_000i64}),
    ];

    let dangling_vols: HashSet<String> = [
        hex_anon_dangling.clone(),
        hex_missing_anon.clone(),
        hex_false_anon.clone(),
        "mt-gradle-cache".to_string(),
    ]
    .into_iter()
    .collect();
    let dang_imgs = vec!["dd0000000001".to_string()];

    let plan = select_podman_targets(
        &containers,
        &volumes,
        &dangling_vols,
        &dang_imgs,
        &images,
        CleanupTier::Deep.rank(),
        2_000_000,
    )
    .unwrap();
    // Unrelated stopped `tmp-backup` (c8), unlabeled `lab-tls-test-unlabeled` (c10), and labeled `mt-local-pg` (c6) MUST survive!
    assert_eq!(
        plan.ephemeral_cids,
        vec!["c10000000001".to_string(), "c90000000009".to_string()]
    );
    assert_eq!(plan.anon_dangling_vols, vec![hex_anon_dangling]);
    assert_eq!(plan.unknown_size_items, 3);
    assert!(
        plan.deep_img_ids
            .iter()
            .all(|id| id != "aa0000000006" && id != "aa0000000007"),
        "Protected pg/cognito images must never be pruned: {:?}",
        plan.deep_img_ids
    );

    // Re-inspect JSON gate MUST accept valid stopped labeled containers and reject paused,
    // malformed/missing booleans, protected names, AND unlabeled containers!
    let ok_json = serde_json::json!([{
        "Id": "c10000000001",
        "Name": "/lab-tls-test-ok",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
        "Config": {"Labels": {"ai-control.ephemeral": "true"}},
        "Mounts": []
    }])
    .to_string();
    assert_eq!(
        validate_container_reinspect_json(&ok_json, &["c10000000001".to_string()]).unwrap(),
        vec!["c10000000001".to_string()]
    );
    for bad_row in [
        serde_json::json!({
            "Id": "c90000000009",
            "Name": "/ci-local-test-1",
            "State": {"Status": "paused", "Running": false, "Paused": true, "Restarting": false},
            "Config": {"Labels": {"sigtunnel.ephemeral": "true"}},
            "Mounts": []
        }),
        serde_json::json!({
            "Id": "c0000000000d",
            "Name": "/lab-tls-test-m",
            "State": {"Status": "exited", "Running": "maybe", "Paused": false, "Restarting": false},
            "Config": {"Labels": {"ai-control.ephemeral": "true"}},
            "Mounts": []
        }),
        serde_json::json!({
            "Id": "c0000000000e",
            "Name": "/lab-tls-test-e",
            "State": {"Status": "exited", "Paused": false, "Restarting": false},
            "Config": {"Labels": {"ai-control.ephemeral": "true"}},
            "Mounts": []
        }),
        serde_json::json!({
            "Id": "c0000000000f",
            "Name": "/tmp-backup",
            "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false},
            "Config": {"Labels": {}},
            "Mounts": []
        }),
    ] {
        let cid = bad_row["Id"].as_str().unwrap().to_string();
        let raw = serde_json::json!([bad_row]).to_string();
        assert!(
            validate_container_reinspect_json(&raw, &[cid]).is_err(),
            "Ineligible/malformed container row MUST be rejected: {raw}"
        );
    }
}

#[test]
fn test_r2_05_git_config_fail_closed_and_recording_fixture_isolation() {
    // R2-05: Unapproved local executable configs fail closed; corrupt config fails closed;
    // recording Git fixture proves ordinary repo checks run with full isolation flags!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let canary = td.path().join("git-helper-canary");

    for (idx, (key, val)) in [
        (
            "core.fsmonitor",
            format!("sh -c 'echo PWN > {}'", canary.display()),
        ),
        (
            "core.hooksPath",
            td.path().join("evil-hooks").to_string_lossy().into_owned(),
        ),
        (
            "credential.helper",
            format!("!sh -c 'echo PWN > {}'", canary.display()),
        ),
        (
            "filter.evil.clean",
            format!("sh -c 'echo PWN > {}'", canary.display()),
        ),
        (
            "remote.origin.uploadpack",
            format!("sh -c 'echo PWN > {}'", canary.display()),
        ),
        ("include.path", "/etc/gitconfig".to_string()),
    ]
    .into_iter()
    .enumerate()
    {
        let repo = hp.sigtunnel.join(format!("danger-repo-{idx}"));
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "ok\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);
        run_git(&repo, &["config", "--local", key, &val]);
        let ctx = make_test_ctx(&home, CleanupTier::None, true);
        let pol = classify_repo_transport(&ctx, &repo, &HashMap::new());
        assert!(
            matches!(pol, RepoTransportPolicy::UntrustedCustomTransport { .. }),
            "Dangerous key {key} must be classified untrusted, got {pol:?}"
        );
    }

    // Corrupt `.git/config` causes `git config --local --list` to fail -> MUST fail closed!
    let corrupt_repo = hp.sigtunnel.join("corrupt-cfg-repo");
    fs::create_dir_all(&corrupt_repo).unwrap();
    run_git(&corrupt_repo, &["init", "-b", "main"]);
    fs::write(
        corrupt_repo.join(".git").join("config"),
        "[broken section\n\tbad = \n",
    )
    .unwrap();
    let ctx_bad = make_test_ctx(&home, CleanupTier::None, true);
    let pol_bad = classify_repo_transport(&ctx_bad, &corrupt_repo, &HashMap::new());
    assert!(
        matches!(
            pol_bad,
            RepoTransportPolicy::UntrustedCustomTransport { .. }
        ),
        "Corrupt git config must fail closed, got {pol_bad:?}"
    );

    for e in fs::read_dir(&hp.sigtunnel).unwrap().flatten() {
        let _ = fs::remove_dir_all(e.path());
    }

    // Ordinary clean repo + local bare remote + recording Git fixture!
    let bare = td.path().join("origin.git");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    let good_repo = hp.sigtunnel.join("clean-repo");
    fs::create_dir_all(&good_repo).unwrap();
    run_git(&good_repo, &["init", "-b", "main"]);
    fs::write(good_repo.join("README.md"), "clean\n").unwrap();
    run_git(&good_repo, &["add", "README.md"]);
    run_git(&good_repo, &["commit", "-m", "init"]);
    run_git(
        &good_repo,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    run_git(&good_repo, &["push", "-u", "origin", "main"]);

    let record_log = td.path().join("recorded-git.log");
    let recorder = td.path().join("recording-git.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
            record_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_rec = make_test_ctx(&home, CleanupTier::None, true);
    ctx_rec.enable_test_local_git_remotes();
    ctx_rec.set_test_git_bin(recorder);
    let res = task_git_repos(&ctx_rec);
    assert!(!canary.exists(), "External helper canary was invoked!");
    assert_eq!(
        res.status,
        Status::UpToDate,
        "Clean repo should check cleanly: {res:?}"
    );

    let logged = fs::read_to_string(&record_log).unwrap();
    assert!(!logged.trim().is_empty());
    for line in logged.lines() {
        assert!(
            line.contains("core.fsmonitor=false"),
            "Missing fsmonitor isolation: {line}"
        );
        assert!(
            line.contains("core.hooksPath=/dev/null"),
            "Missing hooksPath isolation: {line}"
        );
        assert!(
            line.contains("protocol.ext.allow=never"),
            "Missing ext protocol isolation: {line}"
        );
        assert!(
            line.contains("credential.helper="),
            "Missing credential helper isolation: {line}"
        );
    }
}

#[test]
fn test_r2_07_user_output_dir_preserves_0755_bare_relative_and_propagates_error() {
    // R2-07: User-selected output dir keeps 0o755, created file is 0o600, bare relative resolves to '.',
    // and unwritable destinations return Err!
    let td = TempDir::new().unwrap();
    let user_dir = td.path().join("user-out-0755");
    fs::create_dir_all(&user_dir).unwrap();
    fs::set_permissions(&user_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let report_file = user_dir.join("report.json");
    write_private_file_in_user_dir(&report_file, b"{\"ok\":true}\n").unwrap();
    assert_eq!(
        fs::symlink_metadata(&user_dir).unwrap().mode() & 0o777,
        0o755,
        "Existing user directory mode MUST remain 0o755!"
    );
    assert_eq!(
        fs::symlink_metadata(&report_file).unwrap().mode() & 0o777,
        0o600,
        "Created user report file MUST be 0o600!"
    );

    let log_file = user_dir.join("user.log");
    let _f = open_private_append_file_in_dir(&log_file, false).unwrap();
    assert_eq!(
        fs::symlink_metadata(&user_dir).unwrap().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::symlink_metadata(&log_file).unwrap().mode() & 0o777,
        0o600
    );

    // Bare relative filename resolves parent cleanly to "."
    assert_eq!(
        resolve_output_parent(Path::new("report.json")),
        PathBuf::from(".")
    );
    assert_eq!(
        resolve_output_parent(Path::new("sub/report.json")),
        PathBuf::from("sub")
    );

    // Unwritable destination returns explicit Err
    let ro_dir = td.path().join("readonly-dir");
    fs::create_dir_all(&ro_dir).unwrap();
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let err_res = write_private_file_in_user_dir(&ro_dir.join("out.json"), b"{}");
    let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755));
    assert!(err_res.is_err(), "Unwritable destination MUST return Err!");
}

#[test]
fn test_r2_16_per_arg_redaction_strips_multiword_and_quoted_canaries() {
    // R2-16: Multiword and quoted sensitive arguments must be redacted BEFORE joining!
    let argv = [
        "/usr/bin/echo",
        "--password",
        "canary_alpha canary_beta canary_gamma",
        "--token=\"canary_quoted_one canary_quoted_two\"",
        "--api-key=canary_eq_one canary_eq_two",
        "-H",
        "Authorization: Bearer canary_hdr_one canary_hdr_two",
        "GITHUB_TOKEN=canary_env_one canary_env_two",
    ];
    let redacted = redact_argv(&argv);
    let canaries = [
        "canary_alpha",
        "canary_beta",
        "canary_gamma",
        "canary_quoted_one",
        "canary_quoted_two",
        "canary_eq_one",
        "canary_eq_two",
        "canary_hdr_one",
        "canary_hdr_two",
        "canary_env_one",
        "canary_env_two",
    ];
    for c in &canaries {
        assert!(
            !redacted.contains(c),
            "Canary {c} leaked in redact_argv: {redacted}"
        );
    }

    // Verify debug AND completion logs from run_cmd contain ZERO multiword canaries
    let td = TempDir::new().unwrap();
    let log_path = td.path().join("logs").join("redacted.log");
    let console = Console::new(false, true, true, true, Some(log_path.clone())).unwrap();
    let _ = run_cmd(&argv, 5.0, None, None, None, Some(&console), 1.0);
    drop(console);
    let log_txt = fs::read_to_string(&log_path).unwrap();
    assert!(log_txt.contains("CMD rc=0:"));
    for c in &canaries {
        assert!(
            !log_txt.contains(c),
            "Canary {c} leaked in debug/completion log: {log_txt}"
        );
    }

    // Verify quoted multiword secret in free-form Report notes/errors is also redacted
    let quoted_err = r#"command failed: --password "canary_alpha canary_beta" Authorization: Bearer "canary_hdr_one canary_hdr_two""#;
    let cleaned = redact_secrets(quoted_err);
    for c in [
        "canary_alpha",
        "canary_beta",
        "canary_hdr_one",
        "canary_hdr_two",
    ] {
        assert!(
            !cleaned.contains(c),
            "Quoted canary {c} leaked in redact_secrets: {cleaned}"
        );
    }
}

#[test]
fn test_r2_05_worktree_cleanup_enforces_git_trust_and_isolation() {
    // R2-05: Recording-Git fixture covering BOTH deep worktree cleanup AND safe `/var/tmp` + `worktree prune`:
    // 1. An untrusted repo with `core.fsmonitor` pointing to a canary + clean/merged worktrees is skipped fail-closed
    //    (canary NEVER created, worktrees SURVIVE in both deep and safe cleanup).
    // 2. An ordinary clean repo's clean+merged worktrees ARE removed cleanly in both deep and safe cleanup.
    // 3. EVERY single recorded Git command across both cleanup tasks carries full `GIT_ISOLATION_ARGS`!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let canary = td.path().join("cleanup-git-canary");

    let deep_wt_root = hp.cache.join("task22-integration.r3");
    fs::create_dir_all(&deep_wt_root).unwrap();
    fs::create_dir_all(&hp.var_tmp).unwrap();

    let bare_bad = td.path().join("bad-origin.git");
    let bare_good = td.path().join("good-origin.git");
    for bare in [&bare_bad, &bare_good] {
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["init", "--bare", &bare.to_string_lossy()])
                .status()
                .unwrap()
                .success()
        );
    }

    // Repo A: untrusted local config (`core.fsmonitor` -> canary) + clean+merged worktrees in BOTH deep & var_tmp
    let bad_repo = hp.sigtunnel.join("untrusted-wt-repo");
    fs::create_dir_all(&bad_repo).unwrap();
    run_git(&bad_repo, &["init", "-b", "main"]);
    fs::write(bad_repo.join("README.md"), "untrusted\n").unwrap();
    run_git(&bad_repo, &["add", "README.md"]);
    run_git(&bad_repo, &["commit", "-m", "init"]);
    run_git(
        &bad_repo,
        &["remote", "add", "origin", &bare_bad.to_string_lossy()],
    );
    run_git(&bad_repo, &["push", "-u", "origin", "main"]);
    let bad_deep_wt = deep_wt_root.join("bad-deep-wt");
    run_git(
        &bad_repo,
        &[
            "worktree",
            "add",
            &bad_deep_wt.to_string_lossy(),
            "-b",
            "wt-bad-deep",
        ],
    );
    let bad_vt_wt = hp.var_tmp.join("claude-bad-wt");
    run_git(
        &bad_repo,
        &[
            "worktree",
            "add",
            &bad_vt_wt.to_string_lossy(),
            "-b",
            "wt-bad-vt",
        ],
    );
    backdate_2020(&[
        &bad_vt_wt,
        &bad_vt_wt.join("README.md"),
        &bad_vt_wt.join(".git"),
    ]);
    // Inject dangerous repo-local config AFTER setting up the worktrees
    run_git(
        &bad_repo,
        &[
            "config",
            "--local",
            "core.fsmonitor",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );

    // Repo B: ordinary clean repo + clean+merged worktrees in BOTH deep & var_tmp
    let good_repo = hp.sigtunnel.join("clean-wt-repo");
    fs::create_dir_all(&good_repo).unwrap();
    run_git(&good_repo, &["init", "-b", "main"]);
    fs::write(good_repo.join("README.md"), "clean\n").unwrap();
    run_git(&good_repo, &["add", "README.md"]);
    run_git(&good_repo, &["commit", "-m", "init"]);
    run_git(
        &good_repo,
        &["remote", "add", "origin", &bare_good.to_string_lossy()],
    );
    run_git(&good_repo, &["push", "-u", "origin", "main"]);
    let good_deep_wt = deep_wt_root.join("good-deep-wt");
    run_git(
        &good_repo,
        &[
            "worktree",
            "add",
            &good_deep_wt.to_string_lossy(),
            "-b",
            "wt-good-deep",
        ],
    );
    let good_vt_wt = hp.var_tmp.join("claude-good-wt");
    run_git(
        &good_repo,
        &[
            "worktree",
            "add",
            &good_vt_wt.to_string_lossy(),
            "-b",
            "wt-good-vt",
        ],
    );
    backdate_2020(&[
        &bad_deep_wt,
        &bad_deep_wt.join("README.md"),
        &bad_deep_wt.join(".git"),
        &good_deep_wt,
        &good_deep_wt.join("README.md"),
        &good_deep_wt.join(".git"),
        &good_vt_wt,
        &good_vt_wt.join("README.md"),
        &good_vt_wt.join(".git"),
    ]);

    let record_log = td.path().join("cleanup-recorded-git.log");
    let recorder = td.path().join("cleanup-recording-git.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
            record_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx.enable_test_local_git_remotes();
    ctx.set_test_git_bin(recorder);

    let res_deep = task_cleanup_deep_builds_and_worktrees(&ctx);
    assert!(
        !canary.exists(),
        "Untrusted repo core.fsmonitor MUST NOT execute during deep worktree cleanup!"
    );
    assert!(
        bad_deep_wt.exists(),
        "Untrusted repo worktree MUST be skipped fail-closed during deep cleanup!"
    );
    assert!(
        !good_deep_wt.exists(),
        "Clean ordinary repo worktree should be removed cleanly during deep cleanup: {res_deep:?}"
    );
    assert!(
        res_deep
            .notes
            .iter()
            .any(|n| n.contains("unapproved/unreadable local Git config")),
        "Deep cleanup notes should report skipped untrusted repo: {:?}",
        res_deep.notes
    );

    let res_safe = task_cleanup_safe_caches_and_tmp(&ctx);
    assert!(
        !canary.exists(),
        "Untrusted repo core.fsmonitor MUST NOT execute during safe worktree cleanup/prune!"
    );
    assert!(
        bad_vt_wt.exists(),
        "Untrusted repo /var/tmp worktree MUST be preserved fail-closed!"
    );
    assert!(
        !good_vt_wt.exists(),
        "Clean ordinary repo /var/tmp worktree should be removed cleanly: {res_safe:?}"
    );
    assert!(
        res_safe
            .notes
            .iter()
            .any(|n| n.contains("untrusted main repo config")),
        "Safe cleanup notes should report kept untrusted /var/tmp worktree: {:?}",
        res_safe.notes
    );
    assert!(
        res_safe
            .notes
            .iter()
            .any(|n| n.contains("unapproved/unreadable local Git config")),
        "Safe cleanup notes should report skipped untrusted repo during worktree prune: {:?}",
        res_safe.notes
    );

    let logged = fs::read_to_string(&record_log).unwrap();
    assert!(
        !logged.trim().is_empty(),
        "Expected recorded git commands from worktree cleanup!"
    );
    for line in logged.lines() {
        assert!(
            line.contains("core.fsmonitor=false"),
            "Cleanup git command missing fsmonitor isolation: {line}"
        );
        assert!(
            line.contains("core.hooksPath=/dev/null"),
            "Cleanup git command missing hooksPath isolation: {line}"
        );
        assert!(
            line.contains("protocol.ext.allow=never"),
            "Cleanup git command missing ext protocol isolation: {line}"
        );
        assert!(
            line.contains("credential.helper="),
            "Cleanup git command missing credential.helper isolation: {line}"
        );
    }
}

#[test]
fn test_r4_01_worktree_only_config_and_filters_rejected_in_update_and_cleanup() {
    // R4-01: Worktree-scoped executable config (`extensions.worktreeConfig = true` +
    // `git config --worktree core.fsmonitor ...` / `filter.evil.clean ...`) MUST fail closed
    // across BOTH `task_git_repos` (repo update check) AND deep/safe worktree cleanup!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let canary = td.path().join("r4-01-worktree-canary");

    let bare_a = td.path().join("wt-primary-origin.git");
    let bare_b = td.path().join("wt-cleanup-origin.git");
    for bare in [&bare_a, &bare_b] {
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["init", "--bare", &bare.to_string_lossy()])
                .status()
                .unwrap()
                .success()
        );
    }

    // 1. Primary repo with clean `.git/config` (except `extensions.worktreeConfig = true`)
    //    and malicious settings ONLY in `config.worktree` (`--worktree` scope)!
    let wt_primary = hp.sigtunnel.join("wt-scope-primary");
    fs::create_dir_all(&wt_primary).unwrap();
    run_git(&wt_primary, &["init", "-b", "main"]);
    fs::write(wt_primary.join(".gitattributes"), "* filter=evil\n").unwrap();
    fs::write(wt_primary.join("README.md"), "hello\n").unwrap();
    run_git(&wt_primary, &["add", ".gitattributes", "README.md"]);
    run_git(&wt_primary, &["commit", "-m", "init"]);
    run_git(
        &wt_primary,
        &["remote", "add", "origin", &bare_a.to_string_lossy()],
    );
    run_git(&wt_primary, &["push", "-u", "origin", "main"]);
    run_git(
        &wt_primary,
        &["config", "extensions.worktreeConfig", "true"],
    );
    run_git(
        &wt_primary,
        &[
            "config",
            "--worktree",
            "core.fsmonitor",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );
    run_git(
        &wt_primary,
        &[
            "config",
            "--worktree",
            "filter.evil.clean",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );

    let mut ctx_check = make_test_ctx(&home, CleanupTier::None, true);
    ctx_check.enable_test_local_git_remotes();
    let pol = classify_repo_transport(&ctx_check, &wt_primary, &HashMap::new());
    match pol {
        RepoTransportPolicy::UntrustedCustomTransport { ref reason } => {
            assert!(
                reason.contains("worktree:core.fsmonitor")
                    && reason.contains("worktree:filter.evil.clean"),
                "Expected worktree-scoped keys in reason, got: {reason}"
            );
        }
        other => panic!("Worktree-only executable config MUST fail closed, got {other:?}"),
    }

    let update_res = task_git_repos(&ctx_check);
    assert!(
        !canary.exists(),
        "Worktree-scoped fsmonitor/filter MUST NOT execute during repo update check!"
    );
    assert_eq!(
        update_res.status,
        Status::Skipped,
        "Worktree-config untrusted repo must be skipped, not UpToDate: {update_res:?}"
    );
    assert_eq!(update_res.skipped_count, Some(1));

    // Remove wt_primary before testing linked worktrees under cleanup
    fs::remove_dir_all(&wt_primary).unwrap();

    // 2. Clean main repo with `extensions.worktreeConfig = true`, NO dangerous keys in main repo,
    //    and linked worktrees where `evil` sets worktree-only `core.fsmonitor` + `filter.evil.*`!
    let deep_wt_root = hp.cache.join("task22-integration.r5");
    fs::create_dir_all(&deep_wt_root).unwrap();
    fs::create_dir_all(&hp.var_tmp).unwrap();

    let main_repo = hp.sigtunnel.join("clean-main-with-evil-wt");
    fs::create_dir_all(&main_repo).unwrap();
    run_git(&main_repo, &["init", "-b", "main"]);
    fs::write(main_repo.join(".gitattributes"), "* filter=evil\n").unwrap();
    fs::write(main_repo.join("README.md"), "clean main\n").unwrap();
    run_git(&main_repo, &["add", ".gitattributes", "README.md"]);
    run_git(&main_repo, &["commit", "-m", "init"]);
    run_git(
        &main_repo,
        &["remote", "add", "origin", &bare_b.to_string_lossy()],
    );
    run_git(&main_repo, &["push", "-u", "origin", "main"]);
    run_git(&main_repo, &["config", "extensions.worktreeConfig", "true"]);

    let evil_deep_wt = deep_wt_root.join("evil-wt");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            &evil_deep_wt.to_string_lossy(),
            "-b",
            "wt-evil-deep",
        ],
    );
    run_git(
        &evil_deep_wt,
        &[
            "config",
            "--worktree",
            "core.fsmonitor",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );
    run_git(
        &evil_deep_wt,
        &[
            "config",
            "--worktree",
            "filter.evil.clean",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );

    let good_deep_wt = deep_wt_root.join("good-wt");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            &good_deep_wt.to_string_lossy(),
            "-b",
            "wt-good-deep",
        ],
    );
    backdate_2020(&[
        &evil_deep_wt.join(".gitattributes"),
        &evil_deep_wt.join("README.md"),
        &evil_deep_wt.join(".git"),
        &evil_deep_wt,
        &good_deep_wt.join(".gitattributes"),
        &good_deep_wt.join("README.md"),
        &good_deep_wt.join(".git"),
        &good_deep_wt,
    ]);

    let evil_vt_wt = hp.var_tmp.join("claude-evil-wt");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            &evil_vt_wt.to_string_lossy(),
            "-b",
            "wt-evil-vt",
        ],
    );
    run_git(
        &evil_vt_wt,
        &[
            "config",
            "--worktree",
            "filter.evil.process",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );
    backdate_2020(&[
        &evil_vt_wt,
        &evil_vt_wt.join(".gitattributes"),
        &evil_vt_wt.join("README.md"),
        &evil_vt_wt.join(".git"),
    ]);

    let mut ctx_live = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx_live.enable_test_local_git_remotes();
    assert_eq!(
        classify_repo_transport(&ctx_live, &main_repo, &HashMap::new()),
        RepoTransportPolicy::Standard
    );
    assert!(matches!(
        classify_repo_transport(&ctx_live, &evil_deep_wt, &HashMap::new()),
        RepoTransportPolicy::UntrustedCustomTransport { .. }
    ));
    assert!(matches!(
        classify_repo_transport(&ctx_live, &evil_vt_wt, &HashMap::new()),
        RepoTransportPolicy::UntrustedCustomTransport { .. }
    ));

    let res_deep = task_cleanup_deep_builds_and_worktrees(&ctx_live);
    assert!(
        !canary.exists(),
        "Linked worktree fsmonitor/filter MUST NOT execute during deep cleanup!"
    );
    assert!(
        evil_deep_wt.exists(),
        "Linked worktree with worktree-only executable config MUST survive deep cleanup!"
    );
    assert!(
        !good_deep_wt.exists(),
        "Clean sibling worktree should be removed during deep cleanup: {res_deep:?}"
    );
    assert!(
        res_deep
            .notes
            .iter()
            .any(|n| n.contains("unapproved/unreadable local Git config")),
        "Deep cleanup notes should surface skipped untrusted worktree: {:?}",
        res_deep.notes
    );

    let res_safe = task_cleanup_safe_caches_and_tmp(&ctx_live);
    assert!(
        !canary.exists(),
        "Linked worktree filter.process MUST NOT execute during safe /var/tmp cleanup!"
    );
    assert!(
        evil_vt_wt.exists(),
        "Linked /var/tmp worktree with worktree-only filter MUST be preserved!"
    );
    assert!(
        res_safe
            .notes
            .iter()
            .any(|n| n.contains("untrusted worktree config")),
        "Safe cleanup notes should report untrusted worktree config: {:?}",
        res_safe.notes
    );
}

#[test]
fn test_r4_01_oversized_truncated_git_config_fails_closed() {
    // R4-01: An oversized `.git/config` whose `git config --list` output exceeds `MAX_CMD_CAPTURE_BYTES`
    // (4 MiB) sets `CmdOutput.truncated == true` and MUST be rejected fail-closed (never trusted!),
    // even when a dangerous key sits in the omitted middle window!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let canary = td.path().join("r4-01-oversized-canary");

    let bare = td.path().join("oversized-origin.git");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    let big_repo = hp.sigtunnel.join("oversized-cfg-repo");
    fs::create_dir_all(&big_repo).unwrap();
    run_git(&big_repo, &["init", "-b", "main"]);
    fs::write(big_repo.join("README.md"), "big\n").unwrap();
    run_git(&big_repo, &["add", "README.md"]);
    run_git(&big_repo, &["commit", "-m", "init"]);
    run_git(
        &big_repo,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    run_git(&big_repo, &["push", "-u", "origin", "main"]);

    // Append > 4.6 MiB of valid Git config entries with a dangerous key hidden right in the middle (~2.3 MiB)!
    let cfg_path = big_repo.join(".git").join("config");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    let chunk = "a".repeat(2048);
    cfg.push_str("\n[pad]\n");
    for i in 0..1150 {
        cfg.push_str(&format!("\tk{i} = {chunk}\n"));
    }
    cfg.push_str(&format!(
        "[core]\n\tfsmonitor = sh -c 'echo PWN > {}'\n[pad2]\n",
        canary.display()
    ));
    for i in 0..1150 {
        cfg.push_str(&format!("\tm{i} = {chunk}\n"));
    }
    fs::write(&cfg_path, cfg).unwrap();

    let ctx = make_test_ctx(&home, CleanupTier::None, true);
    let pol = classify_repo_transport(&ctx, &big_repo, &HashMap::new());
    match pol {
        RepoTransportPolicy::UntrustedCustomTransport { ref reason } => {
            assert!(
                reason.contains("truncated"),
                "Oversized git config must fail closed due to truncation, got: {reason}"
            );
        }
        other => panic!("Oversized truncated git config MUST fail closed, got {other:?}"),
    }

    let res = task_git_repos(&ctx);
    assert!(
        !canary.exists(),
        "Hidden fsmonitor in oversized git config MUST NEVER execute!"
    );
    assert_eq!(
        res.status,
        Status::Skipped,
        "Oversized truncated config repo must be skipped: {res:?}"
    );
    assert_eq!(res.skipped_count, Some(1));
}

#[test]
fn test_r5_01_strict_allowlist_blocks_config_hooks_http_proxy_remote_vcs_and_future_keys() {
    // R5-01: Strict safe-key allowlist in `classify_repo_transport()` blocks Git 2.56+ config-based
    // hooks (`hook.<name>.command` / `hook.<name>.event`), `http.proxy`, `remote.<name>.vcs`,
    // remote-helper `::` URLs, and arbitrary unknown/future keys across BOTH `local` and `worktree`
    // scopes in BOTH `task_git_repos` (update/pull) AND worktree cleanup!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));
    let canary = td.path().join("r5-01-hook-canary");

    let bare = td.path().join("r5-origin.git");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", "-b", "main", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );

    // 1. Direct classification matrix across `local` scope (all MUST fail closed!)
    for (idx, entries) in [
        vec![
            ("hook.pre-merge.event", "post-merge".to_string()),
            (
                "hook.pre-merge.command",
                format!("sh -c 'echo PWN > {}'", canary.display()),
            ),
        ],
        vec![("http.proxy", "http://127.0.0.1:9999".to_string())],
        vec![("remote.origin.vcs", "evilhelper".to_string())],
        vec![(
            "remote.origin.url",
            format!("ext::sh -c 'echo PWN > {}'", canary.display()),
        )],
        vec![(
            "futureexec.runner.cmd",
            format!("sh -c 'echo PWN > {}'", canary.display()),
        )],
    ]
    .into_iter()
    .enumerate()
    {
        let repo = hp.sigtunnel.join(format!("r5-bad-local-{idx}"));
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "ok\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);
        run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
        for (k, v) in &entries {
            run_git(&repo, &["config", "--local", k, v]);
        }
        let ctx = make_test_ctx(&home, CleanupTier::None, true);
        let pol = classify_repo_transport(&ctx, &repo, &HashMap::new());
        assert!(
            matches!(pol, RepoTransportPolicy::UntrustedCustomTransport { .. }),
            "Case {idx} ({entries:?}) MUST fail closed under strict allowlist, got {pol:?}"
        );
    }

    // 2. End-to-end live `task_git_repos` (update/pull path) with a real pending commit + local `hook.*`!
    for e in fs::read_dir(&hp.sigtunnel).unwrap().flatten() {
        let _ = fs::remove_dir_all(e.path());
    }
    let hook_repo = hp.sigtunnel.join("hook-pull-repo");
    fs::create_dir_all(&hook_repo).unwrap();
    run_git(&hook_repo, &["init", "-b", "main"]);
    fs::write(hook_repo.join("README.md"), "v1\n").unwrap();
    run_git(&hook_repo, &["add", "README.md"]);
    run_git(&hook_repo, &["commit", "-m", "v1"]);
    run_git(
        &hook_repo,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    run_git(&hook_repo, &["push", "-u", "origin", "main"]);
    // Push a second commit from a sibling clone so `hook_repo` is behind and would pull if trusted!
    let pusher = td.path().join("pusher");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["clone", &bare.to_string_lossy(), &pusher.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    fs::write(pusher.join("README.md"), "v2\n").unwrap();
    run_git(&pusher, &["add", "README.md"]);
    run_git(&pusher, &["commit", "-m", "v2"]);
    run_git(&pusher, &["push", "origin", "main"]);

    run_git(
        &hook_repo,
        &["config", "--local", "hook.pre-merge.event", "post-merge"],
    );
    run_git(
        &hook_repo,
        &[
            "config",
            "--local",
            "hook.pre-merge.command",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );
    let mut ctx_pull = make_test_ctx(&home, CleanupTier::None, false);
    ctx_pull.enable_test_local_git_remotes();
    let pull_res = task_git_repos(&ctx_pull);
    assert!(
        !canary.exists(),
        "Config-defined hook MUST NOT execute during live git pull!"
    );
    assert_eq!(
        pull_res.status,
        Status::Skipped,
        "Repo with hook.* config MUST be skipped in live update: {pull_res:?}"
    );
    assert_eq!(pull_res.skipped_count, Some(1));

    // 3. Worktree-scope `hook.*` + `http.proxy` + `remote.origin.vcs` in deep & safe worktree cleanup,
    //    alongside a benign repo verifying standard metadata keys remain allowed!
    fs::remove_dir_all(&hook_repo).unwrap();
    let deep_wt_root = hp.cache.join("task22-integration.r6");
    fs::create_dir_all(&deep_wt_root).unwrap();
    fs::create_dir_all(&hp.var_tmp).unwrap();

    let clean_repo = hp.sigtunnel.join("clean-r6-repo");
    fs::create_dir_all(&clean_repo).unwrap();
    run_git(&clean_repo, &["init", "-b", "main"]);
    fs::write(clean_repo.join("README.md"), "clean\n").unwrap();
    run_git(&clean_repo, &["add", "README.md"]);
    run_git(&clean_repo, &["commit", "-m", "init"]);
    run_git(
        &clean_repo,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    run_git(
        &clean_repo,
        &["config", "extensions.worktreeConfig", "true"],
    );
    run_git(&clean_repo, &["config", "rerere.enabled", "true"]);
    run_git(
        &clean_repo,
        &["config", "branch.main.vscode-merge-base", "origin/main"],
    );
    run_git(&clean_repo, &["config", "oh-my-zsh.lastversion", "2026"]);
    run_git(
        &clean_repo,
        &["config", "fetch.fsck.zeropaddedfilemode", "ignore"],
    );

    let hook_wt = deep_wt_root.join("hook-wt");
    run_git(
        &clean_repo,
        &[
            "worktree",
            "add",
            &hook_wt.to_string_lossy(),
            "-b",
            "wt-hook",
        ],
    );
    run_git(
        &hook_wt,
        &[
            "config",
            "--worktree",
            "hook.pre-merge.event",
            "post-checkout",
        ],
    );
    run_git(
        &hook_wt,
        &[
            "config",
            "--worktree",
            "hook.pre-merge.command",
            &format!("sh -c 'echo PWN > {}'", canary.display()),
        ],
    );

    let proxy_vt_wt = hp.var_tmp.join("claude-proxy-wt");
    run_git(
        &clean_repo,
        &[
            "worktree",
            "add",
            &proxy_vt_wt.to_string_lossy(),
            "-b",
            "wt-proxy",
        ],
    );
    run_git(
        &proxy_vt_wt,
        &[
            "config",
            "--worktree",
            "http.proxy",
            "http://127.0.0.1:9999",
        ],
    );
    backdate_2020(&[
        &proxy_vt_wt,
        &proxy_vt_wt.join("README.md"),
        &proxy_vt_wt.join(".git"),
    ]);

    let ok_wt = deep_wt_root.join("ok-wt");
    run_git(
        &clean_repo,
        &["worktree", "add", &ok_wt.to_string_lossy(), "-b", "wt-ok"],
    );
    backdate_2020(&[
        &hook_wt.join("README.md"),
        &hook_wt.join(".git"),
        &hook_wt,
        &ok_wt.join("README.md"),
        &ok_wt.join(".git"),
        &ok_wt,
    ]);

    let mut ctx_clean = make_test_ctx(&home, CleanupTier::Deep, false);
    ctx_clean.enable_test_local_git_remotes();
    assert_eq!(
        classify_repo_transport(&ctx_clean, &clean_repo, &HashMap::new()),
        RepoTransportPolicy::Standard,
        "Standard benign repo metadata keys must remain allowed!"
    );
    assert!(matches!(
        classify_repo_transport(&ctx_clean, &hook_wt, &HashMap::new()),
        RepoTransportPolicy::UntrustedCustomTransport { .. }
    ));
    assert!(matches!(
        classify_repo_transport(&ctx_clean, &proxy_vt_wt, &HashMap::new()),
        RepoTransportPolicy::UntrustedCustomTransport { .. }
    ));

    let res_deep = task_cleanup_deep_builds_and_worktrees(&ctx_clean);
    assert!(!canary.exists(), "Worktree config hook MUST NOT execute!");
    assert!(
        hook_wt.exists(),
        "Worktree with hook.* config MUST survive deep cleanup!"
    );
    assert!(
        !ok_wt.exists(),
        "Benign sibling worktree should be removed cleanly: {res_deep:?}"
    );

    let res_safe = task_cleanup_safe_caches_and_tmp(&ctx_clean);
    assert!(
        proxy_vt_wt.exists(),
        "Worktree with worktree-scoped http.proxy MUST survive safe /var/tmp cleanup: {res_safe:?}"
    );
    assert!(
        res_safe
            .notes
            .iter()
            .any(|n| n.contains("untrusted worktree config")),
        "Safe cleanup notes should explain kept untrusted worktree: {:?}",
        res_safe.notes
    );
}

#[test]
fn test_r6_01_rejects_core_worktree_redirection_and_enforces_strict_remote_protocols() {
    // R6-01:
    // 1. Strict remote URL validation permits ONLY https://, ssh://, and validated SCP-style URLs
    //    in production (rejecting hg://, s3://, custom://, git://, http://, fd::, ext::, file://, local paths).
    // 2. `core.worktree` is rejected fail-closed in BOTH `local` and `worktree` scopes across update & cleanup,
    //    and `verify_git_toplevel()` independently catches working-tree redirection (e.g. GIT_WORK_TREE).
    // 3. Git execution args enforce `-c protocol.allow=never -c protocol.https.allow=always -c protocol.ssh.allow=always`
    //    without `protocol.file.allow=always` in production policy!
    for good in [
        "https://github.com/org/repo.git",
        "https://github.com:443/org/repo.git",
        "ssh://git@github.com/org/repo.git",
        "ssh://git@github.com:22/org/repo.git",
        "git@github.com:org/repo.git",
        "github.com:org/repo.git",
    ] {
        assert!(
            is_safe_git_remote_url(good, false),
            "Valid remote URL should be accepted: {good}"
        );
    }
    for bad in [
        "",
        "hg://example.com/repo",
        "s3://bucket/repo",
        "custom://host/repo",
        "git://host/repo.git",
        "http://host/repo.git",
        "fd::3",
        "ext::sh -c id",
        "file:///tmp/origin.git",
        "/tmp/origin.git",
        "-oProxyCommand=evil:repo",
        "bareword:repo",
        "https://github.com/org/repo with space",
    ] {
        assert!(
            !is_safe_git_remote_url(bad, false),
            "Unsafe/unapproved remote URL MUST be rejected in production policy: {bad}"
        );
    }

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // Separate clean directory target for `core.worktree` redirection attack
    let decoy_dir = td.path().join("other-clean-dir");
    fs::create_dir_all(&decoy_dir).unwrap();
    fs::write(decoy_dir.join("sentinel.txt"), "decoy\n").unwrap();

    // Repo A: `local` scope `core.worktree` redirection -> rejected fail-closed!
    let redir_repo = hp.sigtunnel.join("worktree-redir-repo");
    fs::create_dir_all(&redir_repo).unwrap();
    run_git(&redir_repo, &["init", "-b", "main"]);
    fs::write(redir_repo.join("README.md"), "real\n").unwrap();
    run_git(&redir_repo, &["add", "README.md"]);
    run_git(&redir_repo, &["commit", "-m", "init"]);
    run_git(
        &redir_repo,
        &["remote", "add", "origin", "https://github.com/org/repo.git"],
    );
    run_git(
        &redir_repo,
        &[
            "config",
            "--local",
            "core.worktree",
            &decoy_dir.to_string_lossy(),
        ],
    );

    let ctx_prod = make_test_ctx(&home, CleanupTier::None, true);
    match classify_repo_transport(&ctx_prod, &redir_repo, &HashMap::new()) {
        RepoTransportPolicy::UntrustedCustomTransport { ref reason } => {
            assert!(
                reason.contains("core.worktree"),
                "core.worktree redirection must be flagged, got: {reason}"
            );
        }
        other => panic!("Repo with core.worktree MUST fail closed, got {other:?}"),
    }
    let upd = task_git_repos(&ctx_prod);
    assert_eq!(upd.status, Status::Skipped);
    assert_eq!(upd.skipped_count, Some(1));

    // Repo B: Independent `verify_git_toplevel` rejects `GIT_WORK_TREE` redirection even on a clean repo!
    fs::remove_dir_all(&redir_repo).unwrap();
    let clean_repo = hp.sigtunnel.join("clean-https-repo");
    fs::create_dir_all(&clean_repo).unwrap();
    run_git(&clean_repo, &["init", "-b", "main"]);
    fs::write(clean_repo.join("README.md"), "ok\n").unwrap();
    run_git(&clean_repo, &["add", "README.md"]);
    run_git(&clean_repo, &["commit", "-m", "init"]);
    run_git(
        &clean_repo,
        &["remote", "add", "origin", "https://github.com/org/repo.git"],
    );

    // Record Git execution flags under production policy (`allow_local_git_remotes() == false`)!
    let record_log = td.path().join("r6-proto-git.log");
    let recorder = td.path().join("r6-recording-git.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
            record_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx_rec = make_test_ctx(&home, CleanupTier::None, true);
    ctx_rec.set_test_git_bin(recorder);
    assert_eq!(
        classify_repo_transport(&ctx_rec, &clean_repo, &HashMap::new()),
        RepoTransportPolicy::Standard
    );
    let logged = fs::read_to_string(&record_log).unwrap();
    assert!(!logged.trim().is_empty());
    for line in logged.lines() {
        assert!(
            line.contains("protocol.allow=never"),
            "Missing protocol.allow=never: {line}"
        );
        assert!(
            line.contains("protocol.https.allow=always"),
            "Missing protocol.https.allow=always: {line}"
        );
        assert!(
            line.contains("protocol.ssh.allow=always"),
            "Missing protocol.ssh.allow=always: {line}"
        );
        assert!(
            !line.contains("protocol.file.allow=always"),
            "Production policy MUST NOT enable protocol.file.allow=always: {line}"
        );
    }

    // Independent `verify_git_toplevel()` detects repo-local `core.worktree` redirection even if called directly,
    // while hostile `GIT_WORK_TREE` in `ctx.env` is stripped completely by `sanitized_git_env()`!
    let mut ctx_wt_env = make_test_ctx(&home, CleanupTier::None, true);
    ctx_wt_env.env.insert(
        "GIT_WORK_TREE".to_string(),
        decoy_dir.to_string_lossy().into_owned(),
    );
    assert_eq!(
        verify_git_toplevel(&ctx_wt_env, &clean_repo).unwrap(),
        fs::canonicalize(&clean_repo).unwrap(),
        "sanitized_git_env must strip hostile GIT_WORK_TREE from inherited env!"
    );
    run_git(
        &clean_repo,
        &[
            "config",
            "--local",
            "core.worktree",
            &decoy_dir.to_string_lossy(),
        ],
    );
    let err = verify_git_toplevel(&ctx_prod, &clean_repo).unwrap_err();
    assert!(
        err.contains("working tree redirection"),
        "verify_git_toplevel must independently detect core.worktree redirection, got: {err}"
    );
    run_git(
        &clean_repo,
        &["config", "--local", "--unset", "core.worktree"],
    );

    // Repo C: Every unapproved remote URL scheme rejected by `classify_repo_transport` under production policy!
    for bad_url in [
        "hg://example.com/repo",
        "s3://bucket/repo",
        "custom://host/repo",
        "git://host/repo.git",
        "http://host/repo.git",
        "fd::3",
        "file:///tmp/origin.git",
    ] {
        run_git(&clean_repo, &["remote", "set-url", "origin", bad_url]);
        let pol = classify_repo_transport(&ctx_prod, &clean_repo, &HashMap::new());
        assert!(
            matches!(pol, RepoTransportPolicy::UntrustedCustomTransport { .. }),
            "Unapproved remote URL {bad_url} MUST be rejected by classifier, got {pol:?}"
        );
    }
}

#[test]
fn test_r7_02_sanitized_git_env_no_tag_prune_and_exact_oid_fast_forward() {
    // R7-02:
    // 1. Inherited `GIT_ALLOW_PROTOCOL=file:ext` / `GIT_SSH_COMMAND` / `GIT_CONFIG_PARAMETERS`
    //    are stripped by `sanitized_git_env()`, enforcing `GIT_ALLOW_PROTOCOL=https:ssh` in prod.
    // 2. Non-standard `remote.<name>.fetch` refspecs & `fetch.pruneTags`/`remote.*.pruneTags`/
    //    `remote.*.mirror` fail closed, and live constrained fetch NEVER deletes local-only tags
    //    even if host `~/.gitconfig` sets `fetch.pruneTags = true`!
    // 3. Live sync fast-forwards ONLY the exact checked `origin` commit OID (`git merge --ff-only
    //    --no-edit <oid>`), NEVER pulling from a different remote configured via `branch.<name>.remote`!
    assert!(is_safe_git_fetch_refspec(
        "origin",
        "+refs/heads/*:refs/remotes/origin/*"
    ));
    assert!(is_safe_git_fetch_refspec(
        "origin",
        "refs/heads/main:refs/remotes/origin/main"
    ));
    for bad_spec in [
        "",
        "+refs/tags/*:refs/tags/*",
        "+refs/heads/*:refs/heads/*",
        "+refs/heads/*:refs/remotes/other/*",
        "^refs/heads/main",
        "+refs/heads/main:refs/tags/v1",
        "refs/heads/main",
    ] {
        assert!(
            !is_safe_git_fetch_refspec("origin", bad_spec),
            "Non-standard fetch refspec MUST be rejected: {bad_spec}"
        );
    }

    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    // 1. Verify sanitized Git env overrides hostile inherited `GIT_ALLOW_PROTOCOL=file:ext`
    let env_log = td.path().join("r7-git-env.log");
    let env_recorder = td.path().join("r7-env-git.sh");
    fs::write(
        &env_recorder,
        format!(
            "#!/usr/bin/sh\nprintf 'PROTO=%s SSH=%s CFG=%s WT=%s\\n' \"$GIT_ALLOW_PROTOCOL\" \"$GIT_SSH_COMMAND\" \"$GIT_CONFIG_PARAMETERS\" \"$GIT_WORK_TREE\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
            env_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&env_recorder, fs::Permissions::from_mode(0o755)).unwrap();

    let probe_repo = hp.sigtunnel.join("env-probe-repo");
    fs::create_dir_all(&probe_repo).unwrap();
    run_git(&probe_repo, &["init", "-b", "main"]);
    fs::write(probe_repo.join("README.md"), "ok\n").unwrap();
    run_git(&probe_repo, &["add", "README.md"]);
    run_git(&probe_repo, &["commit", "-m", "init"]);
    run_git(
        &probe_repo,
        &["remote", "add", "origin", "https://github.com/org/repo.git"],
    );

    let mut ctx_hostile = make_test_ctx(&home, CleanupTier::None, true);
    ctx_hostile
        .env
        .insert("GIT_ALLOW_PROTOCOL".to_string(), "file:ext".to_string());
    ctx_hostile
        .env
        .insert("GIT_SSH_COMMAND".to_string(), "sh -c pwn".to_string());
    ctx_hostile.env.insert(
        "GIT_CONFIG_PARAMETERS".to_string(),
        "'protocol.file.allow=always'".to_string(),
    );
    ctx_hostile
        .env
        .insert("GIT_WORK_TREE".to_string(), "/tmp/nonexistent".to_string());
    ctx_hostile.set_test_git_bin(env_recorder);

    assert_eq!(
        classify_repo_transport(&ctx_hostile, &probe_repo, &HashMap::new()),
        RepoTransportPolicy::Standard
    );
    let env_lines = fs::read_to_string(&env_log).unwrap();
    assert!(!env_lines.trim().is_empty());
    for line in env_lines.lines() {
        assert_eq!(
            line.trim(),
            "PROTO=https:ssh SSH= CFG= WT=",
            "Hostile GIT_* env vars leaked into Git subprocess: {line}"
        );
    }

    // Verify tag-pruning / mirror / bad fetch refspec configs fail closed in allowlist
    for (k, v) in [
        ("fetch.pruneTags", "true"),
        ("remote.origin.pruneTags", "true"),
        ("remote.origin.mirror", "true"),
        ("remote.origin.fetch", "+refs/tags/*:refs/tags/*"),
    ] {
        run_git(&probe_repo, &["config", "--local", k, v]);
        let pol = classify_repo_transport(&ctx_hostile, &probe_repo, &HashMap::new());
        assert!(
            matches!(pol, RepoTransportPolicy::UntrustedCustomTransport { .. }),
            "Key {k}={v} MUST be rejected fail-closed, got {pol:?}"
        );
        run_git(&probe_repo, &["config", "--local", "--unset", k]);
    }
    fs::remove_dir_all(&probe_repo).unwrap();

    // 2 & 3. End-to-end live update:
    //   - Host `~/.gitconfig` sets `fetch.pruneTags = true` -> local-only tag `local-only-v1` MUST SURVIVE!
    //   - Repo has TWO remotes: `origin` (commit O2) and `alt` (commit A2 with `EVIL.txt`), and
    //     `branch.main.remote = alt`! Live update MUST fast-forward ONLY to `origin`'s checked OID O2!
    fs::write(
        hp.home.join(".gitconfig"),
        "[fetch]\n\tpruneTags = true\n[user]\n\tname = Test\n\temail = test@example.com\n",
    )
    .unwrap();

    let bare_origin = td.path().join("r7-origin.git");
    let bare_alt = td.path().join("r7-alt.git");
    for bare in [&bare_origin, &bare_alt] {
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["init", "--bare", "-b", "main", &bare.to_string_lossy()])
                .status()
                .unwrap()
                .success()
        );
    }

    let sync_repo = hp.sigtunnel.join("exact-oid-repo");
    fs::create_dir_all(&sync_repo).unwrap();
    run_git(&sync_repo, &["init", "-b", "main"]);
    fs::write(sync_repo.join("README.md"), "base\n").unwrap();
    run_git(&sync_repo, &["add", "README.md"]);
    run_git(&sync_repo, &["commit", "-m", "base"]);
    run_git(
        &sync_repo,
        &["remote", "add", "origin", &bare_origin.to_string_lossy()],
    );
    run_git(
        &sync_repo,
        &["remote", "add", "alt", &bare_alt.to_string_lossy()],
    );
    run_git(&sync_repo, &["push", "-u", "origin", "main"]);
    run_git(&sync_repo, &["push", "alt", "main"]);
    // Create a local-only tag NOT present on origin!
    run_git(&sync_repo, &["tag", "local-only-v1"]);

    // Push benign commit O2 to `origin`
    let push_o = td.path().join("push-origin");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args([
                "clone",
                &bare_origin.to_string_lossy(),
                &push_o.to_string_lossy()
            ])
            .status()
            .unwrap()
            .success()
    );
    fs::write(push_o.join("README.md"), "origin-v2\n").unwrap();
    run_git(&push_o, &["add", "README.md"]);
    run_git(&push_o, &["commit", "-m", "origin v2"]);
    run_git(&push_o, &["push", "origin", "main"]);
    let origin_oid_out = std::process::Command::new("/usr/bin/git")
        .args(["-C", &push_o.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    let expected_origin_oid = String::from_utf8_lossy(&origin_oid_out.stdout)
        .trim()
        .to_string();

    // Push a DIFFERENT commit A2 (`EVIL.txt`) to `alt` and point `branch.main.remote = alt`!
    let push_a = td.path().join("push-alt");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args([
                "clone",
                &bare_alt.to_string_lossy(),
                &push_a.to_string_lossy()
            ])
            .status()
            .unwrap()
            .success()
    );
    fs::write(push_a.join("EVIL.txt"), "wrong-remote\n").unwrap();
    run_git(&push_a, &["add", "EVIL.txt"]);
    run_git(&push_a, &["commit", "-m", "alt v2"]);
    run_git(&push_a, &["push", "origin", "main"]);

    run_git(
        &sync_repo,
        &["config", "--local", "branch.main.remote", "alt"],
    );
    run_git(
        &sync_repo,
        &["config", "--local", "branch.main.merge", "refs/heads/main"],
    );

    let mut ctx_live = make_test_ctx(&home, CleanupTier::None, false);
    ctx_live.enable_test_local_git_remotes();
    let res = task_git_repos(&ctx_live);
    assert_eq!(
        res.status,
        Status::Updated,
        "Repo should fast-forward cleanly to exact origin OID: {res:?}"
    );

    // HEAD MUST equal exact `origin` OID O2 (NEVER `alt`'s commit!)
    let head_out = std::process::Command::new("/usr/bin/git")
        .args(["-C", &sync_repo.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&head_out.stdout).trim(),
        expected_origin_oid,
        "Live update MUST fast-forward ONLY the checked origin commit OID, never branch.*.remote!"
    );
    assert!(
        !sync_repo.join("EVIL.txt").exists(),
        "File from alternate remote `alt` MUST NOT be merged!"
    );

    // Local-only tag `local-only-v1` MUST SURVIVE untouched!
    let tag_out = std::process::Command::new("/usr/bin/git")
        .args([
            "-C",
            &sync_repo.to_string_lossy(),
            "tag",
            "-l",
            "local-only-v1",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&tag_out.stdout).trim(),
        "local-only-v1",
        "Local-only tag MUST NOT be pruned during unattended fetch!"
    );
}

#[test]
fn test_r8_03_git_fetch_refmap_blocks_extra_tracking_ref_mapping() {
    // R8-03: Even when `remote.origin.fetch` contains an additional allowed tracking mapping
    // (`+refs/heads/main:refs/remotes/origin/other`), constrained live fetch MUST pass `--refmap=`
    // and `--no-recurse-submodules`, updating ONLY `refs/remotes/origin/main` while leaving
    // `refs/remotes/origin/other` uncreated/unmodified!
    let td = TempDir::new().unwrap();
    let home = fs::canonicalize(td.path()).unwrap();
    let hp = HostPaths::for_home(Some(home.clone()));

    let bare = td.path().join("r8-origin.git");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", "-b", "main", &bare.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );

    let repo = hp.sigtunnel.join("r8-refmap-repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "v1\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "v1"]);
    run_git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    run_git(&repo, &["push", "-u", "origin", "main"]);
    // Configure an additional tracking mapping that Git would normally update without `--refmap=`!
    run_git(
        &repo,
        &[
            "config",
            "--local",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/other",
        ],
    );

    // Push commit v2 from a sibling clone
    let pusher = td.path().join("r8-pusher");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["clone", &bare.to_string_lossy(), &pusher.to_string_lossy()])
            .status()
            .unwrap()
            .success()
    );
    fs::write(pusher.join("README.md"), "v2\n").unwrap();
    run_git(&pusher, &["add", "README.md"]);
    run_git(&pusher, &["commit", "-m", "v2"]);
    run_git(&pusher, &["push", "origin", "main"]);

    let record_log = td.path().join("r8-fetch-git.log");
    let recorder = td.path().join("r8-recording-git.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec /usr/bin/git \"$@\"\n",
            record_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o755)).unwrap();

    let mut ctx = make_test_ctx(&home, CleanupTier::None, false);
    ctx.enable_test_local_git_remotes();
    ctx.set_test_git_bin(recorder);
    let res = task_git_repos(&ctx);
    assert_eq!(
        res.status,
        Status::Updated,
        "Repo should update cleanly with --refmap=: {res:?}"
    );

    // `refs/remotes/origin/main` updated, while `refs/remotes/origin/other` MUST NOT exist!
    let main_ref = std::process::Command::new("/usr/bin/git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "show-ref",
            "--verify",
            "refs/remotes/origin/main",
        ])
        .status()
        .unwrap();
    assert!(main_ref.success(), "refs/remotes/origin/main should exist");
    let other_ref = std::process::Command::new("/usr/bin/git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "show-ref",
            "--verify",
            "refs/remotes/origin/other",
        ])
        .status()
        .unwrap();
    assert!(
        !other_ref.success(),
        "refs/remotes/origin/other MUST NOT be created when --refmap= is enforced!"
    );

    // Verify recorded `git fetch` invocation carries `--refmap=` and `--no-recurse-submodules`!
    let logged = fs::read_to_string(&record_log).unwrap();
    let fetch_line = logged
        .lines()
        .find(|l| l.contains(" fetch "))
        .expect("Expected a recorded git fetch command");
    assert!(
        fetch_line.contains("--refmap="),
        "git fetch missing --refmap=: {fetch_line}"
    );
    assert!(
        fetch_line.contains("--no-recurse-submodules"),
        "git fetch missing --no-recurse-submodules: {fetch_line}"
    );
}
