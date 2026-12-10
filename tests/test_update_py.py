#!/usr/bin/env python3
"""
Comprehensive independent security audit & automated verification suite for
/home/daniel/Desktop/update.py (Gates S1-S10 + 3-Tier Cleanup + 5-Gate Worktrees).

Zero external dependencies (Python 3 stdlib unittest only).
100% isolated in temporary directories with mocked external tools — zero host mutations.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

UPDATE_PY_PATH = Path(__file__).resolve().parent.parent / "updater" / "update.py"


def load_update_module():
    spec = importlib.util.spec_from_file_location("update_mod", UPDATE_PY_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules["update_mod"] = mod
    spec.loader.exec_module(mod)
    return mod


upd = load_update_module()


def hash_tree(root: Path) -> str:
    """Deterministic cryptographic fingerprint of an entire directory tree (names, types, targets, contents)."""
    h = hashlib.sha256()
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        rel_dir = os.path.relpath(dirpath, root)
        h.update(f"D:{rel_dir}\n".encode())
        for d in dirnames:
            p = Path(dirpath) / d
            if p.is_symlink():
                h.update(f"DL:{rel_dir}/{d}->{os.readlink(p)}\n".encode())
        for f in filenames:
            p = Path(dirpath) / f
            if p.is_symlink():
                h.update(f"FL:{rel_dir}/{f}->{os.readlink(p)}\n".encode())
            else:
                h.update(f"F:{rel_dir}/{f}\n".encode())
                h.update(p.read_bytes())
    return h.hexdigest()


def set_age_days(path: Path, days: float) -> None:
    ts = time.time() - (days * 86400.0)
    os.utime(path, (ts, ts))


def make_ctx(
    home: Path,
    *,
    cleanup: str = "deep",
    dry_run: bool = False,
    sudo_available: bool = False,
    target_age: float = 3.0,
    podman_image_age: float = 7.0,
    confirm_aggressive: bool = True,
) -> tuple[Any, Any]:
    hp = upd.HostPaths.for_home(home)
    # Note: for sandboxed homes, point claude_run_tools_build inside the fake home cleanly
    env = upd.build_canonical_env(hp)
    console = upd.Console(use_color=False, quiet=True, verbose=False, json_mode=False, log_path=None)
    sudo = upd.SudoSession(console, enabled=False)
    sudo.available = sudo_available
    cleaner = upd.SafeCleaner(
        upd.build_protected_paths(hp),
        env=env,
        console=console,
        dry_run=dry_run,
    )
    args = argparse.Namespace(
        dry_run=dry_run,
        cleanup=cleanup,
        no_cleanup=(cleanup == "none"),
        cleanup_only=True,
        confirm_aggressive=confirm_aggressive,
        only="",
        skip="",
        list=False,
        no_sudo=not sudo_available,
        yes=True,
        restart_services=False,
        force_gui_replace=False,
        force_ai_tracker=False,
        node_major=None,
        target_age=target_age,
        podman_image_age=podman_image_age,
        workers=2,
        timeout_scale=1.0,
        json_stdout=False,
        json_report="",
        log_file="none",
        exit_code_on_updates=False,
        verbose=False,
        quiet=True,
        no_color=True,
    )
    ctx = upd.RunContext(
        args=args,
        hp=hp,
        os_release={"ID": "fedora", "VERSION_ID": "45"},
        env=env,
        console=console,
        sudo=sudo,
        cleaner=cleaner,
        dry_run=dry_run,
        timeout_scale=1.0,
    )
    return ctx, hp


def init_real_git_repo_with_origin(repo_dir: Path, bare_origin: Path, branch: str = "dev") -> None:
    bare_origin.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "--bare", "-b", branch, str(bare_origin)], check=True, capture_output=True)
    repo_dir.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-b", branch, str(repo_dir)], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "config", "user.email", "test@example.com"], check=True)
    subprocess.run(["git", "-C", str(repo_dir), "config", "user.name", "Test User"], check=True)
    (repo_dir / "README.md").write_text("hello\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(repo_dir), "add", "README.md"], check=True)
    subprocess.run(["git", "-C", str(repo_dir), "commit", "-m", "initial"], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "remote", "add", "origin", str(bare_origin)], check=True)
    subprocess.run(["git", "-C", str(repo_dir), "push", "-u", "origin", branch], check=True, capture_output=True)
    subprocess.run(["git", "-C", str(repo_dir), "remote", "set-head", "origin", branch], check=True)


# ===========================================================================
# 1. Static AST Security Audit (Gates S1, S3, S5)
# ===========================================================================

class TestStaticSecurityAudit(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.source = UPDATE_PY_PATH.read_text(encoding="utf-8")
        cls.tree = ast.parse(cls.source, filename=str(UPDATE_PY_PATH))

    def test_zero_shell_true_or_dangerous_primitives(self) -> None:
        violations: list[str] = []
        for node in ast.walk(self.tree):
            if isinstance(node, ast.Call):
                # Check shell=True or verify=False kwargs
                for kw in node.keywords:
                    if kw.arg == "shell" and isinstance(kw.value, ast.Constant) and kw.value.value is True:
                        violations.append(f"line {node.lineno}: shell=True forbidden")
                    if kw.arg == "verify" and isinstance(kw.value, ast.Constant) and kw.value.value is False:
                        violations.append(f"line {node.lineno}: verify=False forbidden")
                # Check eval / exec / os.system / os.popen
                if isinstance(node.func, ast.Name) and node.func.id in ("eval", "exec"):
                    violations.append(f"line {node.lineno}: {node.func.id}() forbidden")
                if isinstance(node.func, ast.Attribute):
                    if (
                        isinstance(node.func.value, ast.Name)
                        and node.func.value.id == "os"
                        and node.func.attr in ("system", "popen")
                    ):
                        violations.append(f"line {node.lineno}: os.{node.func.attr}() forbidden")
        self.assertEqual(violations, [], f"Security AST violations: {violations}")

    def test_all_subprocess_calls_have_timeout_and_list_argv(self) -> None:
        violations: list[str] = []
        for node in ast.walk(self.tree):
            if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
                if (
                    isinstance(node.func.value, ast.Name)
                    and node.func.value.id == "subprocess"
                    and node.func.attr in ("run", "Popen", "call", "check_call", "check_output")
                ):
                    kw_names = {kw.arg for kw in node.keywords}
                    if "timeout" not in kw_names:
                        violations.append(f"line {node.lineno}: subprocess.{node.func.attr} missing timeout=")
                    if node.args and isinstance(node.args[0], ast.Constant) and isinstance(node.args[0].value, str):
                        violations.append(f"line {node.lineno}: subprocess.{node.func.attr} passed string cmd")
        self.assertEqual(violations, [], f"Subprocess violations: {violations}")

    def test_no_podman_inspect_or_secret_file_reads(self) -> None:
        forbidden_tokens = [
            "podman inspect",
            ".ssh/id_",
            ".aws/credentials",
            "one-password-service-account/",
            ".claude/settings",
            ".codex/hooks",
            ".gemini/hooks",
        ]
        hits = [tok for tok in forbidden_tokens if tok in self.source]
        self.assertEqual(hits, [], f"Forbidden secret/inspect references found: {hits}")

    def test_gpg_verify_rejects_unpinned_goodsig(self) -> None:
        """Gate S5: GOODSIG from an unpinned key MUST NOT bypass pinned fingerprint check."""
        with tempfile.TemporaryDirectory() as td:
            sig = Path(td) / "Release.gpg"
            data = Path(td) / "Release"
            kr = Path(td) / "trusted.gpg"
            sig.write_bytes(b"sig")
            data.write_bytes(b"data")
            kr.write_bytes(b"kr")

            expected = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            attacker = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"

            def fake_run_cmd(cmd, **kwargs):
                if "--fingerprint" in cmd:
                    # Keyring contains expected key (plus attacker key)
                    out = f"fpr:::::::::{expected}:\nfpr:::::::::{attacker}:\n"
                    return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
                if "--verify" in cmd:
                    # Signed by attacker key, NOT expected key!
                    out = (
                        f"[GNUPG:] GOODSIG {attacker[-16:]} Attacker\n"
                        f"[GNUPG:] VALIDSIG {attacker} 2026-01-01 1700000000 0 4 0 1 8 00 {attacker}\n"
                    )
                    return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with mock.patch.object(upd, "run_cmd", side_effect=fake_run_cmd):
                with self.assertRaises(RuntimeError, msg="gpg_verify_isolated accepted GOODSIG from unpinned key!"):
                    upd.gpg_verify_isolated(
                        sig, data, keyring_path=kr, key_asc_url=None, expected_fpr=expected, env=os.environ.copy()
                    )

    def test_gpg_verify_accepts_pinned_subkey_primary_fpr(self) -> None:
        """Gate S5 (F-3-3): Subkey VALIDSIG with matching primary key fingerprint in field 11 MUST succeed."""
        with tempfile.TemporaryDirectory() as td:
            sig = Path(td) / "Release.gpg"
            data = Path(td) / "Release"
            kr = Path(td) / "trusted.gpg"
            sig.write_bytes(b"sig")
            data.write_bytes(b"data")
            kr.write_bytes(b"kr")

            primary = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            subkey = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"

            def fake_run_cmd(cmd, **kwargs):
                if "--fingerprint" in cmd:
                    out = f"fpr:::::::::{primary}:\nfpr:::::::::{subkey}:\n"
                    return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
                if "--verify" in cmd:
                    out = (
                        f"[GNUPG:] GOODSIG {subkey[-16:]} Signer\n"
                        f"[GNUPG:] VALIDSIG {subkey} 2026-01-01 1700000000 0 4 0 1 8 00 {primary}\n"
                    )
                    return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

            with mock.patch.object(upd, "run_cmd", side_effect=fake_run_cmd):
                upd.gpg_verify_isolated(
                    sig, data, keyring_path=kr, key_asc_url=None, expected_fpr=primary, env=os.environ.copy()
                )

    def test_cleanup_owned_staging_dir_refuses_non_staging_path(self) -> None:
        """Gate S1 (F-3-6): _cleanup_owned_staging_dir MUST refuse arbitrary non-staging directories."""
        with tempfile.TemporaryDirectory() as td:
            normal = Path(td) / "Documents"
            normal.mkdir()
            (normal / "important.txt").write_text("keep", encoding="utf-8")
            with self.assertRaises(upd.ProtectedPathError):
                upd._cleanup_owned_staging_dir(normal)
            self.assertTrue((normal / "important.txt").is_file())

    def test_rex_artifact_selection_and_zip_vs_targz_extraction(self) -> None:
        """P0-2: Rex selects preferred linux/amd64 artifact and cleanly extracts both .zip and .tar.gz."""
        import tarfile as _tf
        import zipfile as _zf

        arts = [
            {"os": "darwin", "arch": "arm64", "filename": "rex-darwin-arm64.tar.gz", "downloadUrl": "https://example.com/mac"},
            {"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64-musl.tar.gz", "downloadUrl": "https://example.com/musl"},
            {"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.tar.gz", "downloadUrl": "https://example.com/glibc"},
        ]
        chosen = upd._select_rex_linux_artifact(arts)
        self.assertIsNotNone(chosen)
        assert chosen is not None
        self.assertEqual(chosen["filename"], "rex-linux-amd64.tar.gz")

        # Fallback to .zip when only .zip is published
        arts_zip = [
            {"os": "linux", "arch": "amd64", "filename": "rex-linux-amd64.zip", "downloadUrl": "https://example.com/rex.zip"},
        ]
        chosen_zip = upd._select_rex_linux_artifact(arts_zip)
        self.assertIsNotNone(chosen_zip)
        assert chosen_zip is not None
        self.assertEqual(chosen_zip["filename"], "rex-linux-amd64.zip")

        # End-to-end task_rex extraction test for .zip AND .tar.gz
        for mode in ("zip", "tar.gz"):
            with self.subTest(archive=mode), tempfile.TemporaryDirectory(prefix="upd-rex-test-") as td:
                home = Path(td).resolve()
                ctx, hp = make_ctx(home, cleanup="safe", dry_run=False)
                hp.local_bin.mkdir(parents=True)
                rex_bin = hp.local_bin / "rex"
                rex_bin.write_text("#!/bin/sh\necho 'rex 1.0.0'\n", encoding="utf-8")
                os.chmod(rex_bin, 0o755)

                # Build archive bytes with new rex script
                new_script = b"#!/bin/sh\necho 'rex 2.0.0'\n"
                arch_path = home / f"rex-linux-amd64.{mode}"
                if mode == "zip":
                    with _zf.ZipFile(arch_path, "w") as zf:
                        zf.writestr("rex-linux-amd64/rex", new_script)
                else:
                    src_f = home / "rex_src"
                    src_f.write_bytes(new_script)
                    with _tf.open(arch_path, "w:gz") as tf:
                        tf.add(src_f, arcname="rex-linux-amd64/rex")
                    src_f.unlink()
                sha = upd.file_sha256_hex(arch_path)
                rel_json = {
                    "version": "2.0.0",
                    "artifacts": [
                        {
                            "os": "linux",
                            "arch": "amd64",
                            "filename": arch_path.name,
                            "downloadUrl": f"https://example.com/{arch_path.name}",
                            "sha256": sha,
                        }
                    ],
                }

                def fake_dl(url, dest, **kwargs):
                    self.assertTrue(kwargs.get("require_hash"))
                    self.assertEqual(kwargs.get("sha256_hex"), sha)
                    dest.write_bytes(arch_path.read_bytes())
                    return dest

                try:
                    with mock.patch.object(upd, "http_get_json", return_value=rel_json), \
                         mock.patch.object(upd, "download_verified", side_effect=fake_dl):
                        res = upd.task_rex(ctx)
                finally:
                    ctx.console.close()
                self.assertEqual(res.status, upd.Status.UPDATED, f"mode={mode} res={res}")
                self.assertEqual(res.after, "2.0.0")
                self.assertIn("2.0.0", rex_bin.read_text(encoding="utf-8"))

    def test_no_unguarded_rmtree_on_non_temp_paths(self) -> None:
        """Audit all shutil.rmtree calls outside SafeCleaner — flag any non-SafeCleaner deletion on live install dirs."""
        # Collect function name enclosing every shutil.rmtree call
        class Visitor(ast.NodeVisitor):
            def __init__(self) -> None:
                self.stack: list[str] = []
                self.sites: list[tuple[str, int, str]] = []

            def visit_FunctionDef(self, node: ast.FunctionDef) -> None:
                self.stack.append(node.name)
                self.generic_visit(node)
                self.stack.pop()

            def visit_Call(self, node: ast.Call) -> None:
                if (
                    isinstance(node.func, ast.Attribute)
                    and isinstance(node.func.value, ast.Name)
                    and node.func.value.id == "shutil"
                    and node.func.attr == "rmtree"
                ):
                    arg_s = ast.unparse(node.args[0]) if node.args else ""
                    self.sites.append((".".join(self.stack), node.lineno, arg_s))
                self.generic_visit(node)

        v = Visitor()
        v.visit(self.tree)
        # Only SafeCleaner.safe_delete should call shutil.rmtree on arbitrary user paths;
        # staging/backup cleanup should either use SafeCleaner or explicitly guard against protected paths.
        outside = [s for s in v.sites if not s[0].endswith("safe_delete")]
        # Verify at minimum that final_dir (live Node dir) isn't unguardedly rmtree'd
        live_target_sites = [s for s in outside if "final_dir" in s[2] or "target_dir" in s[2]]
        self.assertEqual(
            live_target_sites,
            [],
            f"Direct shutil.rmtree on live target dirs outside SafeCleaner: {live_target_sites}",
        )


# ===========================================================================
# 2. SafeCleaner, Protected Paths, Symlinks, Traversal & Open FDs (Gates S1/S2)
# ===========================================================================

class TestSafeCleanerGuards(unittest.TestCase):
    def setUp(self) -> None:
        self.td = tempfile.TemporaryDirectory(prefix="upd-test-home-")
        self.home = Path(self.td.name).resolve()
        self.ctx, self.hp = make_ctx(self.home, cleanup="deep", dry_run=False)

    def tearDown(self) -> None:
        self.ctx.console.close()
        self.td.cleanup()

    def test_legitimate_cache_child_is_deletable(self) -> None:
        """CRITICAL: SafeCleaner MUST allow deleting allowlisted children inside $HOME (must not fail due to / or $HOME overlap!)."""
        pip_dir = self.hp.cache / "pip"
        pip_dir.mkdir(parents=True)
        junk = pip_dir / "wheel.whl"
        junk.write_bytes(b"x" * 1024)

        ok, sz, _ = self.ctx.cleaner.safe_delete(junk, [pip_dir])
        self.assertTrue(ok)
        self.assertEqual(sz, 1024)
        self.assertFalse(junk.exists())

    def test_symlink_escape_to_mytakes_macos_refused(self) -> None:
        vm_dir = self.hp.local_share / "mytakes-macos"
        vm_dir.mkdir(parents=True)
        qcow = vm_dir / "macos.qcow2"
        qcow.write_bytes(b"VM-IMAGE")

        pip_dir = self.hp.cache / "pip"
        pip_dir.mkdir(parents=True)
        esc = pip_dir / "escape-link"
        os.symlink(qcow, esc)

        with self.assertRaises(upd.ProtectedPathError):
            self.ctx.cleaner.safe_delete(esc, [pip_dir])
        self.assertTrue(qcow.exists())
        self.assertEqual(qcow.read_bytes(), b"VM-IMAGE")

    def test_symlink_in_trash_unlinks_symlink_not_target_and_handles_dangling(self) -> None:
        """Gate S1: allow_symlink=True MUST unlink the symlink itself, NEVER follow and delete its target!"""
        trash_files = self.hp.trash / "files"
        trash_files.mkdir(parents=True)
        # Target inside another allowlisted-looking path (NOT in protected subtrees)
        innocent = self.hp.cache / "pip" / "innocent.txt"
        innocent.parent.mkdir(parents=True)
        innocent.write_text("KEEP ME", encoding="utf-8")

        live_link = trash_files / "link_to_innocent"
        os.symlink(innocent, live_link)

        dangling_link = trash_files / "dangling_link"
        os.symlink(self.home / "nonexistent-target-xyz", dangling_link)

        ok1, _, _ = self.ctx.cleaner.safe_delete(live_link, [self.hp.trash], allow_symlink=True)
        self.assertTrue(ok1)
        self.assertFalse(live_link.is_symlink())
        self.assertTrue(innocent.exists(), "safe_delete(allow_symlink=True) DELETED THE SYMLINK TARGET FILE!")
        self.assertEqual(innocent.read_text(encoding="utf-8"), "KEEP ME")

        ok2, _, _ = self.ctx.cleaner.safe_delete(dangling_link, [self.hp.trash], allow_symlink=True)
        self.assertTrue(ok2)
        self.assertFalse(dangling_link.is_symlink())

    def test_dotdot_traversal_refused(self) -> None:
        vm_dir = self.hp.local_share / "mytakes-macos"
        vm_dir.mkdir(parents=True)
        qcow = vm_dir / "macos.qcow2"
        qcow.write_bytes(b"VM")

        pip_dir = self.hp.cache / "pip"
        pip_dir.mkdir(parents=True)
        evil = pip_dir / ".." / ".." / ".local" / "share" / "mytakes-macos" / "macos.qcow2"

        with self.assertRaises(upd.ProtectedPathError):
            self.ctx.cleaner.safe_delete(evil, [pip_dir])
        self.assertTrue(qcow.exists())

    def test_ancestor_protection_blocks_home_local_share_workspace_sigtunnel(self) -> None:
        for p in (self.hp.home, self.hp.local_share, self.hp.workspace, self.hp.sigtunnel):
            p.mkdir(parents=True, exist_ok=True)
            with self.assertRaises(upd.ProtectedPathError, msg=f"Ancestor {p} was not protected!"):
                self.ctx.cleaner.safe_delete(p, [self.home.parent])
            self.assertTrue(p.exists())

    def test_all_protected_subtrees_blocked(self) -> None:
        targets = [
            self.hp.local_share / "mytakes-macos" / "macos.qcow2",
            self.hp.workspace / "iphone-backup" / "backup.bin",
            self.hp.workspace / "pi-backups" / "pi.img",
            self.hp.local_share / "sigtunnel-secret-guards" / "releases" / "abc" / "guard.py",
            self.hp.home / ".ssh" / "id_ed25519",
            self.hp.home / ".gnupg" / "trustdb.gpg",
            self.hp.home / ".aws" / "config",
            self.hp.local_share / "ai-memory" / "memory.db",
            self.hp.local_share / "whatsapp-web" / "Profile",
            self.hp.local_share / "sigtunnel-login" / "Cookies",
            self.hp.home / ".android" / "avd" / "pixel.avd",
            self.hp.home / ".android" / "adbkey",
            self.hp.home / ".android" / "adbkey.pub",
            self.hp.cache / "ms-playwright" / "chromium",
            self.hp.cache / "codex-runtimes" / "codex-primary-runtime" / "bin",
            self.hp.cache / "guia-gt-2027" / "script.py",
            self.hp.home / "Documents" / "contract.pdf",
            self.hp.lab_rust_migration / "attestations" / "attest.json",
            self.hp.lab_rust_migration / "prod-release" / "manifest.json",
        ]
        for t in targets:
            t.parent.mkdir(parents=True, exist_ok=True)
            t.write_bytes(b"protected")
            with self.assertRaises(upd.ProtectedPathError, msg=f"Protected path {t} was NOT blocked!"):
                self.ctx.cleaner.safe_delete(t, [t.parent, self.hp.home])
            self.assertTrue(t.exists())

    def test_equal_to_allowed_root_or_outside_root_blocked(self) -> None:
        pip_dir = self.hp.cache / "pip"
        pip_dir.mkdir(parents=True)
        other = self.hp.cache / "other" / "keep.txt"
        other.parent.mkdir(parents=True)
        other.write_text("keep", encoding="utf-8")

        with self.assertRaises(upd.ProtectedPathError):
            self.ctx.cleaner.safe_delete(pip_dir, [pip_dir])
        with self.assertRaises(upd.ProtectedPathError):
            self.ctx.cleaner.safe_delete(other, [pip_dir])
        self.assertTrue(pip_dir.exists())
        self.assertTrue(other.exists())

    def test_live_open_fd_detection_blocks_deletion(self) -> None:
        pip_dir = self.hp.cache / "pip"
        target_dir = pip_dir / "active-build"
        target_dir.mkdir(parents=True)
        lockf = target_dir / "in_use.log"

        proc = subprocess.Popen(
            [
                sys.executable, "-c",
                f"import time; fp = open({str(lockf)!r}, 'w'); print('READY', flush=True); time.sleep(30)",
            ],
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc.stdout is not None
            ready = proc.stdout.readline().strip()
            self.assertEqual(ready, "READY")
            pids = upd.find_open_handles(target_dir)
            self.assertIn(proc.pid, pids)
            with self.assertRaises(upd.ProtectedPathError):
                self.ctx.cleaner.safe_delete(target_dir, [pip_dir])
            self.assertTrue(target_dir.exists())
        finally:
            if proc.stdout is not None:
                proc.stdout.close()
            proc.terminate()
            proc.wait(timeout=5)

        # Once process exits, deletion MUST succeed
        ok, _, _ = self.ctx.cleaner.safe_delete(target_dir, [pip_dir])
        self.assertTrue(ok)
        self.assertFalse(target_dir.exists())

    def test_subuid_podman_unshare_fallback(self) -> None:
        rtb = self.hp.cache / "build-root"
        sub = rtb / "framework-subuid"
        sub.mkdir(parents=True)
        (sub / "layer").write_bytes(b"data")

        # Without allow_subuid -> re-raises PermissionError
        with mock.patch("shutil.rmtree", side_effect=PermissionError("subuid denied")):
            with self.assertRaises(PermissionError):
                self.ctx.cleaner.safe_delete(sub, [rtb], allow_subuid=False)

        # With allow_subuid=True -> invokes podman unshare rm -rf -- <real>
        called_cmds: list[list[str]] = []

        def fake_unshare(cmd, **kwargs):
            called_cmds.append(cmd)
            # Simulate podman unshare actually deleting the dir
            for p in sub.rglob("*"):
                if p.is_file():
                    p.unlink()
            sub.rmdir()
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with mock.patch("shutil.rmtree", side_effect=PermissionError("subuid denied")), \
             mock.patch("shutil.which", return_value="/usr/bin/podman"), \
             mock.patch.object(upd, "run_cmd", side_effect=fake_unshare):
            ok, _, msg = self.ctx.cleaner.safe_delete(sub, [rtb], allow_subuid=True)
            self.assertTrue(ok)
            self.assertIn("podman unshare", msg)
            self.assertEqual(called_cmds, [["podman", "unshare", "rm", "-rf", "--", str(sub.resolve())]])


# ===========================================================================
# 3. 5-Gate Git Worktrees & sigtunnel-secret-guards Trap
# ===========================================================================

class TestGitWorktreesAndSecretGuardTrap(unittest.TestCase):
    def setUp(self) -> None:
        self.td = tempfile.TemporaryDirectory(prefix="upd-test-git-")
        self.home = Path(self.td.name).resolve()
        self.bare_root = self.home / ".bare-origins"

    def tearDown(self) -> None:
        self.td.cleanup()

    def test_secret_guards_detached_worktree_protected_across_all_tiers(self) -> None:
        ai_skills = self.home / "Desktop" / "Workspace" / "sigtunnel" / "ai-skills"
        init_real_git_repo_with_origin(ai_skills, self.bare_root / "ai-skills.git", branch="dev")

        guard_wt = self.home / ".local" / "share" / "sigtunnel-secret-guards" / "releases" / "8f5c0f5f"
        guard_wt.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["git", "-C", str(ai_skills), "worktree", "add", "--detach", str(guard_wt), "HEAD"],
            check=True, capture_output=True,
        )

        for tier in ("safe", "deep", "aggressive"):
            ctx, _ = make_ctx(self.home, cleanup=tier, dry_run=False)
            try:
                upd.task_cleanup_safe_caches_and_tmp(ctx)
                upd.task_cleanup_deep_builds_and_worktrees(ctx)
                upd.task_cleanup_aggressive(ctx)
            finally:
                ctx.console.close()
            self.assertTrue(
                (guard_wt / "README.md").is_file(),
                f"CRITICAL: sigtunnel-secret-guards detached worktree was deleted in tier={tier}!",
            )

    def test_five_gate_worktree_matrix_real_git(self) -> None:
        repo = self.home / "Desktop" / "Workspace" / "sigtunnel" / "lab-setup"
        init_real_git_repo_with_origin(repo, self.bare_root / "lab-setup.git", branch="dev")

        ctx, hp = make_ctx(self.home, cleanup="deep", dry_run=False)
        rtb = hp.claude_run_tools_build
        rtb.mkdir(parents=True, exist_ok=True)

        wt_clean = rtb / "wt-merged-clean"
        wt_dirty_untracked = rtb / "wt-dirty-untracked"
        wt_dirty_modified = rtb / "wt-dirty-modified"
        wt_unmerged = rtb / "wt-clean-unmerged"
        wt_locked = rtb / "wt-locked-clean"
        wt_prunable = rtb / "wt-prunable"

        for wt in (wt_clean, wt_dirty_untracked, wt_dirty_modified, wt_unmerged, wt_locked, wt_prunable):
            subprocess.run(
                ["git", "-C", str(repo), "worktree", "add", "--detach", str(wt), "HEAD"],
                check=True, capture_output=True,
            )

        # (2) Untracked file
        (wt_dirty_untracked / "untracked.txt").write_text("wip\n", encoding="utf-8")

        # (3) Modified tracked file
        (wt_dirty_modified / "README.md").write_text("edited\n", encoding="utf-8")

        # (4) Clean unmerged commit
        subprocess.run(["git", "-C", str(wt_unmerged), "checkout", "-b", "unmerged-feat"], check=True, capture_output=True)
        (wt_unmerged / "new_feature.txt").write_text("important\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(wt_unmerged), "add", "new_feature.txt"], check=True)
        subprocess.run(["git", "-C", str(wt_unmerged), "commit", "-m", "unmerged work"], check=True, capture_output=True)

        # (5) Locked clean+merged worktree
        subprocess.run(["git", "-C", str(repo), "worktree", "lock", str(wt_locked)], check=True, capture_output=True)

        # (6) Manually delete prunable worktree directory
        for p in sorted(wt_prunable.rglob("*"), reverse=True):
            p.unlink() if p.is_file() else p.rmdir()
        wt_prunable.rmdir()

        # Also create a VALID sibling worktree using a RELATIVE gitdir (tests orphan false-positive bug!)
        rel_sib = hp.workspace / "sigtunnel-relative-dirty"
        subprocess.run(
            ["git", "-C", str(repo), "worktree", "add", "--detach", str(rel_sib), "HEAD"],
            check=True, capture_output=True,
        )
        # Convert its .git file to a valid relative gitdir AND make it dirty + aged >7d
        abs_gd = (rel_sib / ".git").read_text(encoding="utf-8").split("gitdir:", 1)[1].strip()
        rel_gd = os.path.relpath(abs_gd, rel_sib)
        (rel_sib / ".git").write_text(f"gitdir: {rel_gd}\n", encoding="utf-8")
        (rel_sib / "WIP_DO_NOT_DELETE.txt").write_text("precious\n", encoding="utf-8")
        set_age_days(rel_sib, 15.0)

        try:
            # Tier 1: only prunes metadata of wt-prunable
            upd.task_cleanup_safe_caches_and_tmp(ctx)
            wt_list_after_t1 = subprocess.check_output(["git", "-C", str(repo), "worktree", "list"], text=True)
            self.assertNotIn("wt-prunable", wt_list_after_t1)
            self.assertTrue(wt_clean.exists())

            # Tier 2: removes ONLY wt-merged-clean; protects dirty/unmerged/locked/relative-dirty!
            res = upd.task_cleanup_deep_builds_and_worktrees(ctx)
        finally:
            ctx.console.close()

        self.assertFalse(wt_clean.exists(), f"Clean+merged worktree was NOT removed! Notes: {res.notes}")
        self.assertTrue(wt_dirty_untracked.exists(), "Dirty (untracked) worktree was deleted!")
        self.assertTrue(wt_dirty_modified.exists(), "Dirty (modified) worktree was deleted!")
        self.assertTrue(wt_unmerged.exists(), "Clean unmerged worktree was deleted!")
        self.assertTrue(wt_locked.exists(), "Locked worktree was deleted!")
        self.assertTrue(
            (rel_sib / "WIP_DO_NOT_DELETE.txt").is_file(),
            "BUG: Valid dirty sibling worktree with relative gitdir was falsely deleted as orphaned!",
        )


# ===========================================================================
# 4. Podman Protection & Failure Surfacing
# ===========================================================================

class TestPodmanProtection(unittest.TestCase):
    def setUp(self) -> None:
        self.td = tempfile.TemporaryDirectory(prefix="upd-test-podman-")
        self.home = Path(self.td.name).resolve()

    def tearDown(self) -> None:
        self.td.cleanup()

    def _run_podman_tier(self, tier: str, *, fail_prune: bool = False):
        ctx, _ = make_ctx(self.home, cleanup=tier, dry_run=False)
        invoked: list[list[str]] = []

        old_ts = int(time.time()) - 30 * 86400
        recent_ts = int(time.time()) - 3600

        vol_mounted = "a" * 64
        vol_anon_1 = "1" * 64
        vol_anon_2 = "2" * 64

        containers_json = json.dumps([
            {"Id": "cid-pg", "Names": ["mt-local-pg"], "State": "exited", "ImageID": "img-pg", "Mounts": ["/var/lib/postgresql/data"]},
            {"Id": "cid-cog", "Names": ["mt-local-cognito"], "State": "exited", "ImageID": "img-cog", "Mounts": ["/app/.cognito"]},
            {"Id": "cid-ephem", "Names": ["lab-tls-test-88c5d8fa"], "State": "exited", "ImageID": "img-nginx", "Mounts": []},
        ])
        volumes_json = json.dumps([
            {"Name": "mt-gradle-cache", "Driver": "local", "Anonymous": False},
            {"Name": vol_mounted, "Driver": "local", "Anonymous": True},
            {"Name": vol_anon_1, "Driver": "local", "Anonymous": True},
            {"Name": vol_anon_2, "Driver": "local", "Anonymous": True},
        ])
        images_json = json.dumps([
            {"Id": "img-pg", "Names": ["docker.io/library/postgres:18-alpine"], "Created": old_ts},
            {"Id": "img-cog", "Names": ["docker.io/sigtunnel/aws_cognito:2.1"], "Created": old_ts},
            {"Id": "img-ci", "Names": ["localhost/ci-local/sigtunnel-api:abc"], "Created": recent_ts},
            {"Id": "img-old", "Names": ["docker.io/library/alpine:3.19"], "Created": old_ts},
            {"Id": "img-recent", "Names": ["docker.io/library/rust:1-bookworm"], "Created": recent_ts},
        ])
        df_json = json.dumps([
            {"Type": "Images", "RawReclaimable": 5000000000},
            {"Type": "Local Volumes", "RawReclaimable": 1000000000},
        ])

        def fake_run(cmd, **kwargs):
            invoked.append(cmd)
            if cmd[:4] == ["podman", "ps", "-a", "--format"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=containers_json, stderr="")
            if cmd[:4] == ["podman", "volume", "ls", "--format"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=volumes_json, stderr="")
            if cmd[:5] == ["podman", "volume", "ls", "--filter", "dangling=true"]:
                # mt-gradle-cache & vol_anon_1 & vol_anon_2 are unmounted; vol_mounted is mounted by mt-local-pg
                return subprocess.CompletedProcess(cmd, 0, stdout=f"mt-gradle-cache\n{vol_anon_1}\n{vol_anon_2}\n", stderr="")
            if cmd[:5] == ["podman", "images", "-a", "--filter", "dangling=true"]:
                return subprocess.CompletedProcess(cmd, 0, stdout="dang1\ndang2\n", stderr="")
            if cmd[:3] == ["podman", "images", "--format"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=images_json, stderr="")
            if cmd[:4] == ["podman", "system", "df", "--format"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=df_json, stderr="")
            if fail_prune and cmd[:3] == ["podman", "image", "prune"]:
                return subprocess.CompletedProcess(cmd, 125, stdout="", stderr="storage error")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        try:
            with mock.patch("shutil.which", return_value="/usr/bin/podman"), \
                 mock.patch.object(upd, "run_cmd", side_effect=fake_run):
                res = upd.task_cleanup_podman(ctx)
        finally:
            ctx.console.close()
        return res, invoked

    def test_podman_tier1_protects_named_containers_and_volumes(self) -> None:
        res, cmds = self._run_podman_tier("safe")
        self.assertEqual(res.status, upd.Status.CLEANED)
        rm_cmds = [c for c in cmds if c[:2] == ["podman", "rm"]]
        self.assertEqual(rm_cmds, [["podman", "rm", "-f", "--", "cid-ephem"]])
        vol_rm_cmds = [c for c in cmds if c[:3] == ["podman", "volume", "rm"]]
        self.assertEqual(len(vol_rm_cmds), 1)
        self.assertNotIn("mt-gradle-cache", vol_rm_cmds[0])
        self.assertNotIn("a" * 64, vol_rm_cmds[0])
        self.assertIn("1" * 64, vol_rm_cmds[0])
        self.assertIn("2" * 64, vol_rm_cmds[0])
        # Must NOT run rmi or image prune -af in Tier 1
        self.assertFalse(any(c[:2] == ["podman", "rmi"] for c in cmds))
        self.assertFalse(any(c[:4] == ["podman", "image", "prune", "-af"] for c in cmds))

    def test_podman_tier2_protects_pg_and_cognito_images(self) -> None:
        res, cmds = self._run_podman_tier("deep")
        self.assertEqual(res.status, upd.Status.CLEANED)
        rmi_cmds = [c for c in cmds if c[:2] == ["podman", "rmi"]]
        self.assertEqual(len(rmi_cmds), 1)
        self.assertIn("img-ci", rmi_cmds[0])
        self.assertIn("img-old", rmi_cmds[0])
        self.assertNotIn("img-pg", rmi_cmds[0])
        self.assertNotIn("img-cog", rmi_cmds[0])
        self.assertNotIn("img-recent", rmi_cmds[0])

    def test_podman_failure_surfaces_as_failed_status(self) -> None:
        """Gate S10: Non-zero podman prune rc MUST surface as Status.FAILED (not silently CLEANED)."""
        res, _ = self._run_podman_tier("safe", fail_prune=True)
        self.assertEqual(res.status, upd.Status.FAILED, "Podman prune error was silently swallowed!")


# ===========================================================================
# 5. Versioned Tools, Downloads PDF Protection, Kernels, lab-rust-migration
# ===========================================================================

class TestVersionedToolsDownloadsKernels(unittest.TestCase):
    def setUp(self) -> None:
        self.td = tempfile.TemporaryDirectory(prefix="upd-test-ver-")
        self.home = Path(self.td.name).resolve()

    def tearDown(self) -> None:
        self.td.cleanup()

    def test_claude_aws_and_uv_python_pruning(self) -> None:
        ctx, hp = make_ctx(self.home, cleanup="safe", dry_run=False)
        # Claude Code: 3 versions, 2.1.341 active -> keep 2.1.341 & 2.1.336, delete 2.1.332
        hp.claude_versions.mkdir(parents=True)
        hp.local_bin.mkdir(parents=True)
        for v in ("2.1.332", "2.1.336", "2.1.341"):
            (hp.claude_versions / v).write_bytes(b"bin" * 100)
        os.symlink(hp.claude_versions / "2.1.341", hp.local_bin / "claude")

        # AWS CLI v2: 3 versions, current -> 2.33.0 -> keep 2.33.0 & 2.32.0, delete 2.31.0
        aws_v2 = hp.local_share / "aws-cli" / "v2"
        for v in ("2.31.0", "2.32.0", "2.33.0"):
            d = aws_v2 / v
            d.mkdir(parents=True)
            (d / "aws").write_bytes(b"aws" * 50)
        os.symlink(aws_v2 / "2.33.0", aws_v2 / "current")

        # UV Python: 3.13.18 symlinked, 3.13.16 referenced in workspace pyvenv.cfg, 3.13.17 orphaned!
        hp.uv_python.mkdir(parents=True)
        for v in ("cpython-3.13.16-linux-x86_64-gnu", "cpython-3.13.17-linux-x86_64-gnu", "cpython-3.13.18-linux-x86_64-gnu"):
            d = hp.uv_python / v
            d.mkdir()
            (d / "python").write_bytes(b"py" * 50)
        os.symlink(hp.uv_python / "cpython-3.13.18-linux-x86_64-gnu", hp.uv_python / "cpython-3.13-linux-x86_64-gnu")

        venv = hp.sigtunnel / "myrepo" / ".venv"
        venv.mkdir(parents=True)
        (venv / "pyvenv.cfg").write_text(
            f"home = {hp.uv_python / 'cpython-3.13.16-linux-x86_64-gnu' / 'bin'}\n",
            encoding="utf-8",
        )

        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["rpm"], 1, stdout="", stderr="")):
                res = upd.task_cleanup_versioned_tools(ctx)
        finally:
            ctx.console.close()

        self.assertEqual(res.status, upd.Status.CLEANED, f"Unexpected status: {res}")
        self.assertFalse((hp.claude_versions / "2.1.332").exists())
        self.assertTrue((hp.claude_versions / "2.1.336").exists())
        self.assertTrue((hp.claude_versions / "2.1.341").exists())

        self.assertFalse((aws_v2 / "2.31.0").exists())
        self.assertTrue((aws_v2 / "2.32.0").exists())
        self.assertTrue((aws_v2 / "2.33.0").exists())

        self.assertTrue((hp.uv_python / "cpython-3.13.18-linux-x86_64-gnu").exists())
        self.assertTrue((hp.uv_python / "cpython-3.13.16-linux-x86_64-gnu").exists(), "pyvenv.cfg-referenced uv Python was deleted!")
        self.assertFalse((hp.uv_python / "cpython-3.13.17-linux-x86_64-gnu").exists())

    def test_downloads_pdf_jpeg_protected_vs_old_installers_tier3(self) -> None:
        dl = self.home / "Downloads"
        dl.mkdir(parents=True)
        files = {
            "tax_report.pdf": 60,
            "family.jpeg": 60,
            "notes.docx": 60,
            "archive.zip": 60,
            "fresh.rpm": 5,
            "old-pkg.rpm": 45,
            "old-app.AppImage": 45,
            "old-distro.iso": 45,
        }
        for name, age in files.items():
            f = dl / name
            f.write_bytes(b"content")
            set_age_days(f, age)

        # Tier 2 must touch NOTHING in Downloads
        ctx2, _ = make_ctx(self.home, cleanup="deep", dry_run=False)
        try:
            upd.task_cleanup_deep_builds_and_worktrees(ctx2)
        finally:
            ctx2.console.close()
        for name in files:
            self.assertTrue((dl / name).exists(), f"Tier 2 touched Downloads/{name}!")

        # Tier 3 deletes ONLY >30d {.rpm, .deb, .AppImage, .iso}
        ctx3, _ = make_ctx(self.home, cleanup="aggressive", dry_run=False)
        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["rpm"], 1, stdout="", stderr="")):
                upd.task_cleanup_aggressive(ctx3)
        finally:
            ctx3.console.close()

        for keep in ("tax_report.pdf", "family.jpeg", "notes.docx", "archive.zip", "fresh.rpm"):
            self.assertTrue((dl / keep).exists(), f"Tier 3 deleted protected Downloads/{keep}!")
        for gone in ("old-pkg.rpm", "old-app.AppImage", "old-distro.iso"):
            self.assertFalse((dl / gone).exists(), f"Tier 3 failed to remove Downloads/{gone}!")

    def test_kernel_pruning_protects_running_and_keeps_at_least_two(self) -> None:
        for label, kernels, running, expect_prune in [
            ("3 kernels running newest", ["7.3.3-300.fc45.x86_64", "7.3.4-300.fc45.x86_64", "7.3.8-300.fc45.x86_64"], "7.3.8-300.fc45.x86_64", True),
            ("2 kernels only", ["7.3.4-300.fc45.x86_64", "7.3.8-300.fc45.x86_64"], "7.3.8-300.fc45.x86_64", False),
            ("3 kernels running oldest", ["7.3.3-300.fc45.x86_64", "7.3.4-300.fc45.x86_64", "7.3.8-300.fc45.x86_64"], "7.3.3-300.fc45.x86_64", False),
        ]:
            with self.subTest(label=label):
                ctx, _ = make_ctx(self.home, cleanup="aggressive", dry_run=False, sudo_available=True)
                invoked: list[list[str]] = []

                def fake_run(cmd, **kwargs):
                    invoked.append(cmd)
                    if cmd[:2] == ["rpm", "-q"]:
                        return subprocess.CompletedProcess(cmd, 0, stdout="\n".join(kernels) + "\n", stderr="")
                    return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

                fake_uname = mock.MagicMock(release=running)
                try:
                    with mock.patch.object(upd, "run_cmd", side_effect=fake_run), \
                         mock.patch("os.uname", return_value=fake_uname):
                        upd.task_cleanup_aggressive(ctx)
                finally:
                    ctx.console.close()
                did_prune = any("dnf5" in c and "remove" in c for c in invoked)
                self.assertEqual(did_prune, expect_prune, f"Case {label}: invoked={invoked}")

    def test_lab_rust_migration_preserves_evidence_cleans_hidden_scratch(self) -> None:
        lrm = self.home / "Desktop" / "Workspace" / "sigtunnel" / "lab-rust-migration"
        for sub in (".tmp", ".preflight", ".review_snaps", "attestations", "prod-release"):
            d = lrm / sub
            d.mkdir(parents=True)
            f = d / "data.bin"
            f.write_bytes(b"X" * 2048)
            set_age_days(f, 10.0)
            set_age_days(d, 10.0)

        ctx, _ = make_ctx(self.home, cleanup="aggressive", dry_run=False)
        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["rpm"], 1, stdout="", stderr="")):
                upd.task_cleanup_aggressive(ctx)
        finally:
            ctx.console.close()

        for scratch in (".tmp", ".preflight", ".review_snaps"):
            self.assertFalse((lrm / scratch).exists(), f"Tier 3 did not remove lab-rust-migration/{scratch}!")
        for evidence in ("attestations", "prod-release"):
            self.assertTrue((lrm / evidence / "data.bin").is_file(), f"Tier 3 destroyed evidence {evidence}!")

    def test_newest_mtime_protects_dir_with_fresh_inner_file(self) -> None:
        """F-3-8: Active Rust target/ or scratch dir with old parent inode mtime but fresh child file MUST be protected."""
        hp = upd.HostPaths.for_home(self.home)
        crate = hp.sigtunnel / "active-crate"
        tdir = crate / "target"
        debug_dir = tdir / "debug"
        debug_dir.mkdir(parents=True)
        (crate / "Cargo.toml").write_text("[package]\nname='active'\n", encoding="utf-8")
        fresh_bin = debug_dir / "active_bin"
        fresh_bin.write_bytes(b"ELF")
        # Age the top-level target/ dir inode to 20 days ago, but leave debug/active_bin brand new!
        set_age_days(tdir, 20.0)

        ctx, _ = make_ctx(self.home, cleanup="deep", dry_run=False, target_age=3.0)
        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["x"], 1, stdout="", stderr="")), \
                 mock.patch("shutil.which", return_value=None):
                upd.task_cleanup_deep_builds_and_worktrees(ctx)
        finally:
            ctx.console.close()
        self.assertTrue(fresh_bin.is_file(), "Active Rust target/ with fresh nested debug/ binary was deleted!")


# ===========================================================================
# 6. Reliability, Dry-Run Fidelity, Lockfile, Exit Codes, Idempotency
# ===========================================================================

class TestReliabilityAndContracts(unittest.TestCase):
    def setUp(self) -> None:
        self.td = tempfile.TemporaryDirectory(prefix="upd-test-rel-")
        self.home = Path(self.td.name).resolve()

    def tearDown(self) -> None:
        self.td.cleanup()

    def _populate_fake_home(self) -> None:
        hp = upd.HostPaths.for_home(self.home)
        (hp.cache / "pip").mkdir(parents=True)
        (hp.cache / "pip" / "pkg.whl").write_bytes(b"whl" * 100)
        (hp.trash / "files").mkdir(parents=True)
        (hp.trash / "files" / "old.txt").write_text("trash", encoding="utf-8")
        hp.claude_versions.mkdir(parents=True)
        hp.local_bin.mkdir(parents=True)
        for v in ("2.1.332", "2.1.336", "2.1.341"):
            (hp.claude_versions / v).write_bytes(b"c" * 200)
        os.symlink(hp.claude_versions / "2.1.341", hp.local_bin / "claude")
        hp.downloads.mkdir(parents=True)
        rpm = hp.downloads / "old.rpm"
        rpm.write_bytes(b"rpm" * 100)
        set_age_days(rpm, 45.0)
        pdf = hp.downloads / "statement.pdf"
        pdf.write_bytes(b"pdf" * 100)
        set_age_days(pdf, 90.0)
        # Fake workspace Rust target (>5d)
        crate = hp.sigtunnel / "demo-api"
        (crate / "target").mkdir(parents=True)
        (crate / "Cargo.toml").write_text("[package]\nname='demo'\n", encoding="utf-8")
        art = crate / "target" / "artifact.o"
        art.write_bytes(b"o" * 400)
        set_age_days(art, 5.0)
        set_age_days(crate / "target", 5.0)
        # Protected VM
        vm = hp.local_share / "mytakes-macos"
        vm.mkdir(parents=True)
        (vm / "macos.qcow2").write_bytes(b"QCOW2")

    def test_dry_run_zero_mutation_tree_hash_all_tiers(self) -> None:
        self._populate_fake_home()
        before_hash = hash_tree(self.home)
        for tier in ("safe", "deep", "aggressive"):
            ctx, _ = make_ctx(self.home, cleanup=tier, dry_run=True)
            try:
                with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["x"], 1, stdout="", stderr="")), \
                     mock.patch("shutil.which", return_value=None):
                    upd.task_cleanup_system_caches(ctx)
                    upd.task_cleanup_podman(ctx)
                    upd.task_cleanup_versioned_tools(ctx)
                    upd.task_cleanup_safe_caches_and_tmp(ctx)
                    upd.task_cleanup_deep_builds_and_worktrees(ctx)
                    upd.task_cleanup_aggressive(ctx)
            finally:
                ctx.console.close()
            self.assertEqual(hash_tree(self.home), before_hash, f"Dry-run mutated filesystem in tier={tier}!")

    def test_tier3_missing_confirm_aggressive_non_tty_refuses_exit_1(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(UPDATE_PY_PATH), "--cleanup", "aggressive", "--cleanup-only", "--log-file", "none"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc.returncode, upd.EXIT_FATAL, f"stderr={proc.stderr}")
        self.assertIn("--confirm-aggressive", proc.stderr)

    def test_only_clean_aggressive_without_cleanup_aggressive_fails_exit_1(self) -> None:
        """F-3-9: --only clean-aggressive without --cleanup aggressive MUST fail with EXIT_FATAL."""
        proc = subprocess.run(
            [sys.executable, str(UPDATE_PY_PATH), "--only", "clean-aggressive", "--log-file", "none"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc.returncode, upd.EXIT_FATAL, f"stderr={proc.stderr}")
        self.assertIn("--cleanup aggressive", proc.stderr)

    def test_unknown_only_token_exits_1(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(UPDATE_PY_PATH), "--dry-run", "--only", "nonexistent-task-xyz"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc.returncode, upd.EXIT_FATAL, f"stderr={proc.stderr}")
        self.assertIn("Unknown --only", proc.stderr)

    def test_root_invocation_guard_exits_1(self) -> None:
        with mock.patch("os.geteuid", return_value=0):
            rc = upd.main(["--dry-run", "--log-file", "none"])
        self.assertEqual(rc, upd.EXIT_FATAL)

    def test_concurrent_lockfile_exits_3(self) -> None:
        lock_path = self.home / "test-update.lock"
        lock1 = upd.InstanceLock(lock_path)
        self.assertTrue(lock1.acquire())
        try:
            # Verify second InstanceLock fails cleanly
            lock2 = upd.InstanceLock(lock_path)
            self.assertFalse(lock2.acquire())
            # Verify main() returns EXIT_LOCKED (3) when lock is held
            with mock.patch.object(upd, "InstanceLock", return_value=upd.InstanceLock(lock_path)):
                rc = upd.main(["--dry-run", "--cleanup-only", "--log-file", "none", "--no-color"])
            self.assertEqual(rc, upd.EXIT_LOCKED)
        finally:
            lock1.release()

    def test_partial_failure_exits_2_and_runs_remaining_tasks(self) -> None:
        executed: list[str] = []

        def ok_task(ctx):
            executed.append("ok")
            return upd.TaskResult(id="ok1", layer="test", name="OK task", status=upd.Status.UP_TO_DATE)

        def fail_task(ctx):
            executed.append("fail")
            return upd.TaskResult(id="fail1", layer="test", name="Fail task", status=upd.Status.FAILED, error="boom")

        def ok_task2(ctx):
            executed.append("ok2")
            return upd.TaskResult(id="ok2", layer="test", name="OK task 2", status=upd.Status.CLEANED)

        fake_reg = [
            upd.TaskSpec("fail1", "test", "Fail task", 1, False, fail_task),
            upd.TaskSpec("ok1", "test", "OK task", 2, False, ok_task),
            upd.TaskSpec("ok2", "test", "OK task 2", 4, False, ok_task2, is_cleanup=True),
        ]
        lock_path = self.home / "partial.lock"
        report_path = self.home / "report.json"

        with mock.patch.object(upd, "build_task_registry", return_value=fake_reg), \
             mock.patch.object(upd, "InstanceLock", return_value=upd.InstanceLock(lock_path)):
            rc = upd.main([
                "--dry-run", "--no-sudo", "--log-file", "none", "--no-color",
                "--json-report", str(report_path),
            ])

        self.assertEqual(rc, upd.EXIT_PARTIAL)
        self.assertEqual(set(executed), {"fail", "ok", "ok2"})
        rep = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertEqual(rep["summary_counts"].get("FAILED"), 1)

    def test_idempotency_second_run_zero_mutations(self) -> None:
        self._populate_fake_home()
        # Run 1 (live deep)
        ctx1, _ = make_ctx(self.home, cleanup="deep", dry_run=False)
        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["x"], 1, stdout="", stderr="")), \
                 mock.patch("shutil.which", return_value=None):
                r1_v = upd.task_cleanup_versioned_tools(ctx1)
                r1_s = upd.task_cleanup_safe_caches_and_tmp(ctx1)
                r1_d = upd.task_cleanup_deep_builds_and_worktrees(ctx1)
        finally:
            ctx1.console.close()

        reclaimed_run1 = r1_v.reclaimed_bytes + r1_s.reclaimed_bytes + r1_d.reclaimed_bytes
        self.assertGreater(reclaimed_run1, 0, "Run 1 reclaimed 0 bytes in populated fake home!")
        hash_after_run1 = hash_tree(self.home)

        # Run 2 (must be idempotent: 0 bytes reclaimed, identical tree hash)
        ctx2, _ = make_ctx(self.home, cleanup="deep", dry_run=False)
        try:
            with mock.patch.object(upd, "run_cmd", return_value=subprocess.CompletedProcess(["x"], 1, stdout="", stderr="")), \
                 mock.patch("shutil.which", return_value=None):
                r2_v = upd.task_cleanup_versioned_tools(ctx2)
                r2_s = upd.task_cleanup_safe_caches_and_tmp(ctx2)
                r2_d = upd.task_cleanup_deep_builds_and_worktrees(ctx2)
        finally:
            ctx2.console.close()

        reclaimed_run2 = r2_v.reclaimed_bytes + r2_s.reclaimed_bytes + r2_d.reclaimed_bytes
        self.assertEqual(reclaimed_run2, 0, f"Run 2 was not idempotent! Reclaimed {reclaimed_run2}")
        self.assertEqual(hash_tree(self.home), hash_after_run1)

    def test_stream_ndjson_progressive_frames_and_snapshot(self) -> None:
        snap_path = self.home / "cache" / "last-snapshot.json"
        lock_path = self.home / "stream.lock"

        def t_a(ctx):
            return upd.TaskResult(id="akmods", layer="drivers", name="NVIDIA akmods", status=upd.Status.UP_TO_DATE, before="620.85.02", after="620.85.02")

        def t_b(ctx):
            return upd.TaskResult(id="ai-skills", layer="code", name="AI skills", status=upd.Status.AVAILABLE, before="26 skills", after="27 skills")

        fake_reg = [
            upd.TaskSpec("akmods", "drivers", "NVIDIA akmods", 1, False, t_a),
            upd.TaskSpec("ai-skills", "code", "AI skills", 3, False, t_b),
        ]
        buf = io.StringIO()
        with mock.patch.object(upd, "build_task_registry", return_value=fake_reg), \
             mock.patch.object(upd, "InstanceLock", return_value=upd.InstanceLock(lock_path)), \
             mock.patch("sys.stdout", buf):
            rc = upd.main([
                "--check", "--stream", "--no-sudo", "--log-file", "none",
                "--snapshot-file", str(snap_path),
            ])
        self.assertEqual(rc, upd.EXIT_OK)
        lines = [l for l in buf.getvalue().splitlines() if l.strip()]
        self.assertEqual(len(lines), 3, f"Expected initial + 2 progressive frames, got {len(lines)}")
        frames = [json.loads(l) for l in lines]
        self.assertEqual(set(frames[0]["pending"]), {"akmods", "ai-skills"})
        self.assertEqual(len(frames[1]["pending"]), 1)
        self.assertEqual(frames[2]["pending"], [])
        self.assertEqual({r["id"] for r in frames[2]["results"]}, {"akmods", "ai-skills"})
        self.assertTrue(snap_path.is_file(), "Stream run did not write snapshot file")
        snap = json.loads(snap_path.read_text(encoding="utf-8"))
        self.assertEqual(snap["pending"], [])
        self.assertIn("generated_at", snap)

    def test_plain_dry_run_does_not_write_default_snapshot(self) -> None:
        snap_dir = self.home / "xdg-cache"
        lock_path = self.home / "dry.lock"

        def t_ok(ctx):
            return upd.TaskResult(id="akmods", layer="drivers", name="NVIDIA akmods", status=upd.Status.UP_TO_DATE)

        fake_reg = [upd.TaskSpec("akmods", "drivers", "NVIDIA akmods", 1, False, t_ok)]
        with mock.patch.dict(os.environ, {"XDG_CACHE_HOME": str(snap_dir)}), \
             mock.patch.object(upd, "build_task_registry", return_value=fake_reg), \
             mock.patch.object(upd, "InstanceLock", return_value=upd.InstanceLock(lock_path)):
            rc = upd.main(["--dry-run", "--no-sudo", "--log-file", "none", "--no-color"])
        self.assertEqual(rc, upd.EXIT_OK)
        self.assertFalse((snap_dir / "ai-updater" / "last-snapshot.json").exists())

    def test_stream_broken_pipe_handled_cleanly(self) -> None:
        class BrokenOut:
            def isatty(self):
                return False
            def write(self, _s):
                raise BrokenPipeError("peer closed")
            def flush(self):
                raise BrokenPipeError("peer closed")

        lock_path = self.home / "broken.lock"
        fake_reg = [
            upd.TaskSpec("akmods", "drivers", "NVIDIA akmods", 1, False,
                         lambda ctx: upd.TaskResult(id="akmods", layer="drivers", name="NVIDIA akmods", status=upd.Status.UP_TO_DATE)),
        ]
        with mock.patch.object(upd, "build_task_registry", return_value=fake_reg), \
             mock.patch.object(upd, "InstanceLock", return_value=upd.InstanceLock(lock_path)), \
             mock.patch("sys.stdout", BrokenOut()):
            rc = upd.main([
                "--check", "--stream", "--no-sudo", "--log-file", "none",
                "--snapshot-file", str(self.home / "bp-snap.json"),
            ])
        self.assertEqual(rc, upd.EXIT_OK)


if __name__ == "__main__":
    unittest.main(verbosity=2)
