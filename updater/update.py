#!/usr/bin/env python3
"""
update.py — Ultimate Fedora Workstation Updater & NVMe Space Reclamation Engine.

Zero external dependencies (Python 3.12+ standard library only).
Co-engineered and validated by a 3-engineer Gemini 4 Neon (XHigh) team for
Fedora Linux Workstation (DNF5, Btrfs/LUKS NVMe, NVIDIA akmods, DisplayLink/EVDI DKMS,
Flatpak, GNOME Extensions, Rust/Verus/Kani, Node.js LTS, uv/Python, Android SDK,
AWS/GCloud/GH CLIs, AI CLIs/IDEs, Manual Desktop Apps, Git Repos, Agent Skills,
and 3-tier lossless/deep/aggressive NVMe reclamation).

Safety invariants:
  - Refuses running as root (elevates only explicit system commands via sudo).
  - Never uses shell=True, os.system, eval, or exec; every subprocess has a timeout.
  - All user/system deletions flow through containment-checked SafeCleaner.safe_delete().
  - Protected subtrees (VMs, backups, security guards, credentials, active agent sessions,
    dirty/unmerged Git worktrees, personal Downloads docs) cannot be deleted at any tier.
  - --dry-run / --check performs zero mutations while exercising full discovery & guards.
"""

from __future__ import annotations

import argparse
import atexit
import base64
import concurrent.futures
import dataclasses
import enum
import fcntl
import hashlib
import json
import os
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Iterable


SCRIPT_VERSION = "1.3.0"
SCHEMA_VERSION = 1

# Exit codes (deterministic contract)
EXIT_OK = 0
EXIT_FATAL = 1
EXIT_PARTIAL = 2
EXIT_LOCKED = 3
EXIT_UPDATES_AVAILABLE = 10

# Pinned cryptographic fingerprints
ANTHROPIC_APT_GPG_FPR = "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE"
SIGNAL_APPIMAGE_GPG_FPR = "4B16B7232DFAA439AD791002EF9F501F13EED94C"

# Official upstream URLs
ANTHROPIC_APT_BASE = "https://downloads.claude.ai/claude-desktop/apt/stable"
ANTHROPIC_KEY_URL = "https://downloads.claude.ai/claude-desktop/key.asc"
SIGNAL_FEED_URL = "https://updates.signal.org/desktop/latest-linux.yml"
SIGNAL_DESKTOP_BASE = "https://updates.signal.org/desktop"
ANTIGRAVITY_MANIFEST_URL = (
    "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app"
    "/manifest/latest-x64-linux.yml"
)
POSTMAN_CHANGELOG_URL = "https://dl.pstmn.io/changelog?channel=stable&platform=linux_64"
KITTY_VERSION_URL = "https://sw.kovidgoyal.net/kitty/current-version.txt"
NODE_INDEX_URL = "https://nodejs.org/dist/index.json"
REX_RELEASE_API_URL = "https://blob.superlogical.com/api/releases/rex/stable"
REX_RUNE_LATEST_JSON_URL = (
    "https://github.com/shuv1337/rex-rune/releases/latest/download/latest.json"
)
DISPLAYLINK_RPM_API_URL = (
    "https://api.github.com/repos/displaylink-rpm/displaylink-rpm/releases/latest"
)
AWS_CLI_TAGS_API_URL = "https://api.github.com/repos/aws/aws-cli/tags?per_page=10"
AWS_CLI_ZIP_URL = "https://awscli.amazonaws.com/awscli-exe-linux-x86_64.zip"
EGO_INFO_URL = "https://extensions.gnome.org/extension-info/"

USER_AGENT = f"workstation-update-py/{SCRIPT_VERSION} (+https://localhost)"

# Strict Tier 3 Downloads allowlist (never touch personal PDFs/images/docs)
DOWNLOADS_INSTALLER_EXTS = frozenset({".rpm", ".deb", ".appimage", ".iso"})

# Strict Podman ephemeral test container name regexes (never touch mt-local-pg / mt-local-cognito)
EPHEMERAL_CONTAINER_PATTERNS = (
    re.compile(r"^lab-tls-test-"),
    re.compile(r"^tmp-"),
    re.compile(r"^ci-local-test-"),
)
PROTECTED_CONTAINER_NAMES = frozenset({"mt-local-pg", "mt-local-cognito"})
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")

# Ephemeral /var/tmp prefixes owned by the invoking user
VAR_TMP_SAFE_PREFIXES = (
    "sigtunnel-api-rust-release-build.",
    "consumer-suites",
    "serve-",
    "thermal-",
    "site-",
    "claude-",
    "codex-",
    "update-py-",
)

# Regenerable Cargo/build scratch dir names allowed inside old Antigravity brain/*/scratch
BRAIN_SCRATCH_BUILD_PATTERNS = (
    re.compile(r"^\.shared-target"),
    re.compile(r"^cargo-target-"),
    re.compile(r"^target$"),
)

# Ephemeral build subdirs under Claude run-tools/build
CLAUDE_BUILD_SCRATCH_PREFIXES = (
    "framework-",
    "scratch-",
    "tmp-codex-build-",
    "tmp-",
    "review-",
    "verify-",
)

# Disabled skills that ai-skills/scripts/install.py removes from agent skill dirs
DISABLED_SKILLS = ("mytakes-e2e-ios",)

# Staging dir prefixes owned by update.py atomic operations
OWNED_TEMP_PREFIXES = (".upd-", ".bak.", ".new.", ".stage.")


def _tmp_tag() -> str:
    return f"{os.getpid()}.{threading.get_ident()}"


class ProtectedPathError(RuntimeError):
    """Raised when a deletion target violates protected-path or containment guards."""


class Status(str, enum.Enum):
    UP_TO_DATE = "UP_TO_DATE"
    UPDATED = "UPDATED"
    AVAILABLE = "AVAILABLE"
    CLEANED = "CLEANED"
    SKIPPED = "SKIPPED"
    DEFERRED = "DEFERRED"
    FAILED = "FAILED"


@dataclasses.dataclass
class TaskResult:
    id: str
    layer: str
    name: str
    status: Status
    before: str = "-"
    after: str = "-"
    duration_s: float = 0.0
    requires_sudo: bool = False
    reclaimed_bytes: int = 0
    estimated_reclaim_bytes: int = 0
    notes: list[str] = dataclasses.field(default_factory=list)
    error: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "layer": self.layer,
            "name": self.name,
            "status": self.status.value,
            "before": self.before,
            "after": self.after,
            "duration_s": round(self.duration_s, 2),
            "requires_sudo": self.requires_sudo,
            "reclaimed_bytes": self.reclaimed_bytes,
            "estimated_reclaim_bytes": self.estimated_reclaim_bytes,
            "notes": list(self.notes),
            "error": self.error,
        }


@dataclasses.dataclass(frozen=True)
class HostPaths:
    home: Path
    workspace: Path
    sigtunnel: Path
    local_bin: Path
    local_opt: Path
    local_lib: Path
    local_share: Path
    local_state: Path
    cache: Path
    cargo_bin: Path
    android_sdk: Path
    claude_desktop_setup: Path
    messaging_setup: Path
    claude_versions: Path
    claude_run_tools_build: Path
    antigravity_opt: Path
    antigravity_brain: Path
    postman_opt: Path
    kitty_app: Path
    verus_extract: Path
    nodejs_share: Path
    uv_python: Path
    ai_memory_lib: Path
    rex_rune_state: Path
    gnome_extensions: Path
    oh_my_zsh: Path
    ai_skills_repo: Path
    ai_tracker_repo: Path
    lab_rust_migration: Path
    downloads: Path
    trash: Path

    @classmethod
    def for_home(cls, home: Path | None = None) -> "HostPaths":
        h = (home or Path.home()).resolve()
        ws = h / "Desktop" / "Workspace"
        st = ws / "sigtunnel"
        local = h / ".local"
        st_slug = "-" + str(st).lstrip("/").replace("/", "-")
        return cls(
            home=h,
            workspace=ws,
            sigtunnel=st,
            local_bin=local / "bin",
            local_opt=local / "opt",
            local_lib=local / "lib",
            local_share=local / "share",
            local_state=local / "state",
            cache=h / ".cache",
            cargo_bin=h / ".cargo" / "bin",
            android_sdk=h / "Android" / "Sdk",
            claude_desktop_setup=local / "share" / "claude-desktop-setup",
            messaging_setup=local / "share" / "messaging-app-setup",
            claude_versions=local / "share" / "claude" / "versions",
            claude_run_tools_build=h / ".claude" / "projects" / st_slug / "run-tools" / "build",
            antigravity_opt=local / "opt" / "Antigravity",
            antigravity_brain=h / ".gemini" / "antigravity-cli" / "brain",
            postman_opt=local / "opt" / "Postman",
            kitty_app=local / "kitty.app",
            verus_extract=local / "opt" / "verus" / "extract",
            nodejs_share=local / "share" / "nodejs",
            uv_python=local / "share" / "uv" / "python",
            ai_memory_lib=local / "lib" / "ai-memory",
            rex_rune_state=local / "share" / "rex-rune",
            gnome_extensions=local / "share" / "gnome-shell" / "extensions",
            oh_my_zsh=h / ".oh-my-zsh",
            ai_skills_repo=st / "ai-skills",
            ai_tracker_repo=ws / "ai-tracker-fedora-linux",
            lab_rust_migration=st / "lab-rust-migration",
            downloads=h / "Downloads",
            trash=local / "share" / "Trash",
        )


@dataclasses.dataclass(frozen=True)
class ProtectedRegistry:
    """
    Two-level NEVER-TOUCH protection model:
      - ancestors: Container roots that can NEVER be deleted themselves (nor can an
        ancestor containing them be deleted), while allowlisted children inside them
        remain eligible for cleanup.
      - subtrees: Protected data subtrees blocked symmetrically (neither target inside
        subtree nor subtree inside target can ever be deleted).
    """

    ancestors: tuple[Path, ...]
    subtrees: tuple[Path, ...]

    def __iter__(self):
        return iter(self.ancestors + self.subtrees)


def build_protected_paths(hp: HostPaths) -> ProtectedRegistry:
    """Build the immutable NEVER-TOUCH protected path registry."""
    ancestors = (
        Path("/"),
        Path("/var"),
        Path("/var/tmp"),
        hp.home,
        hp.home / "Desktop",
        hp.workspace,
        hp.sigtunnel,
        hp.home / ".local",
        hp.local_share,
        hp.local_bin,
        hp.local_opt,
        hp.local_lib,
        hp.cache,
        hp.downloads,
        hp.trash,
        hp.lab_rust_migration,
    )
    subtrees: list[Path] = [
        # System immutable roots
        Path("/boot"),
        Path("/etc"),
        Path("/usr"),
        Path("/var/lib/libvirt/images"),
        # VM images & personal backups
        hp.local_share / "mytakes-macos",
        hp.workspace / "iphone-backup",
        hp.workspace / "pi-backups",
        # Security guards, credentials, keys & agent configs
        hp.local_share / "sigtunnel-secret-guards",
        hp.home / ".ssh",
        hp.home / ".gnupg",
        hp.home / ".aws",
        hp.home / ".pki",
        hp.home / ".config" / "1Password",
        hp.home / ".config" / "one-password-service-account",
        hp.local_share / "keyrings",
        hp.local_share / "uv" / "credentials",
        hp.home / ".android" / "avd",
        hp.home / ".android" / "adbkey",
        hp.home / ".android" / "adbkey.pub",
        hp.android_sdk,
        hp.home / ".rustup" / "toolchains",
        # Knowledge bases, browser profiles & active user state
        hp.local_share / "ai-memory",
        hp.local_share / "whatsapp-web",
        hp.local_share / "sigtunnel-login",
        hp.home / ".config" / "google-chrome",
        hp.home / ".mozilla",
        hp.home / ".codex" / "sessions",
        hp.home / ".codex" / "outputs",
        hp.home / ".codex" / "packages",
        hp.home / ".gemini" / "antigravity-cli" / "conversations",
        hp.home / ".gemini" / "config",
        hp.home / ".claude" / "skills",
        hp.home / ".agents" / "skills",
        # Active SDK/E2E/tool caches
        hp.cache / "ms-playwright",
        hp.cache / "codex-runtimes" / "codex-primary-runtime",
        hp.cache / "guia-gt-2027",
        # Personal directories
        hp.home / "Documents",
        hp.home / "Pictures",
        hp.home / "Videos",
        hp.home / "Music",
        # Durable lab-rust-migration evidence
        hp.lab_rust_migration / "attestations",
        hp.lab_rust_migration / "bundles",
        hp.lab_rust_migration / "prod-release",
        hp.lab_rust_migration / "org-audit",
        hp.lab_rust_migration / "coordinator",
        hp.lab_rust_migration / "parity",
        hp.lab_rust_migration / "baseline",
        hp.lab_rust_migration / "candidate",
        hp.lab_rust_migration / "xrepo",
    ]
    # Active conversation brain dir if running inside Antigravity
    active_conv = os.environ.get("ANTIGRAVITY_CONVERSATION_ID", "").strip()
    if active_conv and re.fullmatch(r"[0-9a-fA-F-]+", active_conv):
        subtrees.append(hp.antigravity_brain / active_conv)
    return ProtectedRegistry(ancestors=ancestors, subtrees=tuple(subtrees))


# ---------------------------------------------------------------------------
# Formatting, ANSI, Logging
# ---------------------------------------------------------------------------

class Console:
    def __init__(
        self,
        *,
        use_color: bool,
        quiet: bool,
        verbose: bool,
        json_mode: bool,
        log_path: Path | None,
    ) -> None:
        self.use_color = use_color and not json_mode
        self.quiet = quiet or json_mode
        self.verbose = verbose and not json_mode
        self.json_mode = json_mode
        self._lock = threading.Lock()
        self._log_fp = None
        self.log_path = log_path
        if log_path is not None:
            log_path.parent.mkdir(parents=True, exist_ok=True)
            self._log_fp = open(log_path, "a", encoding="utf-8")

    def close(self) -> None:
        with self._lock:
            if self._log_fp is not None:
                try:
                    self._log_fp.flush()
                    self._log_fp.close()
                finally:
                    self._log_fp = None

    def _c(self, code: str, text: str) -> str:
        if not self.use_color:
            return text
        return f"\033[{code}m{text}\033[0m"

    def bold(self, text: str) -> str:
        return self._c("1", text)

    def dim(self, text: str) -> str:
        return self._c("2", text)

    def green(self, text: str) -> str:
        return self._c("32", text)

    def yellow(self, text: str) -> str:
        return self._c("33", text)

    def red(self, text: str) -> str:
        return self._c("31", text)

    def cyan(self, text: str) -> str:
        return self._c("36", text)

    def status_badge(self, st: Status) -> str:
        label = st.value
        if st in (Status.UP_TO_DATE, Status.UPDATED, Status.CLEANED):
            return self.green(label)
        if st in (Status.AVAILABLE, Status.DEFERRED, Status.SKIPPED):
            return self.yellow(label)
        return self.red(label)

    def log_only(self, msg: str) -> None:
        ts = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        with self._lock:
            if self._log_fp is not None:
                self._log_fp.write(f"[{ts}] {msg}\n")
                self._log_fp.flush()

    def info(self, msg: str) -> None:
        self.log_only(msg)
        if not self.quiet:
            with self._lock:
                print(msg, flush=True)

    def debug(self, msg: str) -> None:
        self.log_only(f"DEBUG: {msg}")
        if self.verbose:
            with self._lock:
                print(self.dim(f"  {msg}"), flush=True)

    def warn(self, msg: str) -> None:
        self.log_only(f"WARN: {msg}")
        if not self.json_mode:
            with self._lock:
                print(self.yellow(f"[WARN] {msg}"), file=sys.stderr, flush=True)

    def err(self, msg: str) -> None:
        self.log_only(f"ERROR: {msg}")
        if not self.json_mode:
            with self._lock:
                print(self.red(f"[ERROR] {msg}"), file=sys.stderr, flush=True)


def fmt_bytes(n: int) -> str:
    sign = "-" if n < 0 else ""
    v = float(abs(n))
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if v < 1024.0 or unit == "TiB":
            if unit == "B":
                return f"{sign}{int(v)} B"
            return f"{sign}{v:.2f} {unit}"
        v /= 1024.0
    return f"{sign}{v:.2f} TiB"


# ---------------------------------------------------------------------------
# Environment, OS Info, Lockfile, SudoSession
# ---------------------------------------------------------------------------

def parse_os_release() -> dict[str, str]:
    info: dict[str, str] = {}
    p = Path("/etc/os-release")
    if not p.is_file():
        return info
    for line in p.read_text(encoding="utf-8", errors="replace").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        info[k] = v.strip().strip('"').strip("'")
    return info


def discover_uv_bin(hp: HostPaths) -> Path | None:
    receipt = hp.home / ".config" / "uv" / "uv-receipt.json"
    if receipt.is_file():
        try:
            data = json.loads(receipt.read_text(encoding="utf-8"))
            prefix = data.get("install_prefix")
            if isinstance(prefix, str):
                for cand in (Path(prefix) / "uv", Path(prefix) / "bin" / "uv"):
                    if cand.is_file() and os.access(cand, os.X_OK):
                        return cand
        except Exception:
            pass
    for cand in (
        hp.local_bin / "uv",
        hp.cargo_bin / "uv",
        hp.cache / "guia-gt-2027" / "bin" / "uv",
    ):
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    found = shutil.which("uv")
    return Path(found) if found else None


def discover_android_cmdline_bin(hp: HostPaths) -> Path | None:
    root = hp.android_sdk / "cmdline-tools"
    if not root.is_dir():
        return None
    latest = root / "latest" / "bin"
    if latest.is_dir():
        return latest
    candidates: list[tuple[tuple[int, ...], Path]] = []
    for entry in root.iterdir():
        b = entry / "bin"
        if entry.is_dir() and b.is_dir():
            nums = tuple(int(x) for x in re.findall(r"\d+", entry.name)) or (0,)
            candidates.append((nums, b))
    if not candidates:
        return None
    candidates.sort(key=lambda item: item[0], reverse=True)
    return candidates[0][1]


def build_canonical_env(hp: HostPaths) -> dict[str, str]:
    env = os.environ.copy()
    extra_bins: list[Path] = [hp.local_bin, hp.cargo_bin]
    android_bin = discover_android_cmdline_bin(hp)
    if android_bin:
        extra_bins.append(android_bin)
    uv_bin = discover_uv_bin(hp)
    if uv_bin:
        extra_bins.append(uv_bin.parent)
    extra_bins.extend([Path("/usr/local/bin"), Path("/usr/bin"), Path("/usr/sbin")])
    existing = [p for p in env.get("PATH", "").split(":") if p]
    merged: list[str] = []
    for p in [str(x) for x in extra_bins if x.is_dir()] + existing:
        if p not in merged:
            merged.append(p)
    env["PATH"] = ":".join(merged)
    env["GIT_TERMINAL_PROMPT"] = "0"
    env.setdefault("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10")
    return env


class InstanceLock:
    """Exclusive non-blocking lockfile preventing overlapping update.py runs."""

    def __init__(self, lock_path: Path | None = None) -> None:
        if lock_path is not None:
            self.path = lock_path
        else:
            run_dir = Path(f"/run/user/{os.getuid()}")
            if run_dir.is_dir() and os.access(run_dir, os.W_OK):
                self.path = run_dir / "update-py.lock"
            else:
                self.path = Path.home() / ".cache" / "update-py.lock"
        self._fp = None

    def acquire(self) -> bool:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        fp = open(self.path, "a+", encoding="utf-8")
        try:
            fcntl.flock(fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            fp.close()
            return False
        fp.seek(0)
        fp.truncate()
        fp.write(f"pid={os.getpid()} started={datetime.now(timezone.utc).isoformat()}\n")
        fp.flush()
        self._fp = fp
        return True

    def release(self) -> None:
        if self._fp is not None:
            try:
                fcntl.flock(self._fp.fileno(), fcntl.LOCK_UN)
            except OSError:
                pass
            try:
                self._fp.close()
            except OSError:
                pass
            self._fp = None


class SudoSession:
    """Interactive upfront sudo validation with daemon keepalive and graceful fallback."""

    def __init__(self, console: Console, *, enabled: bool) -> None:
        self.console = console
        self.requested = enabled
        self.available = False
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.manual_commands: list[str] = []

    def add_manual_command(self, cmd: str) -> None:
        if cmd not in self.manual_commands:
            self.manual_commands.append(cmd)

    def acquire(self, privileged_task_names: list[str]) -> bool:
        if not self.requested or not privileged_task_names:
            self.available = False
            return False
        probe = subprocess.run(
            ["sudo", "-n", "true"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        if probe.returncode == 0:
            self.available = True
            self._start_keepalive()
            return True
        if not sys.stdin.isatty():
            self.console.warn(
                "No interactive TTY and sudo credentials not cached — "
                "degrading gracefully to --no-sudo for privileged steps."
            )
            self.available = False
            return False
        self.console.info(
            self.console.bold(
                "Privileged steps selected: " + ", ".join(privileged_task_names)
            )
        )
        self.console.info("Requesting sudo authentication once (kept alive for this run)...")
        auth = subprocess.run(["sudo", "-v"], timeout=120, check=False)
        if auth.returncode == 0:
            self.available = True
            self._start_keepalive()
            return True
        self.console.warn("sudo authentication cancelled/failed — skipping privileged steps.")
        self.available = False
        return False

    def _start_keepalive(self) -> None:
        def _loop() -> None:
            while not self._stop.wait(50.0):
                try:
                    subprocess.run(
                        ["sudo", "-n", "-v"],
                        capture_output=True,
                        timeout=10,
                        check=False,
                    )
                except Exception:
                    break

        self._thread = threading.Thread(target=_loop, name="sudo-keepalive", daemon=True)
        self._thread.start()
        atexit.register(self.close)

    def close(self) -> None:
        self._stop.set()


# ---------------------------------------------------------------------------
# Subprocess, HTTP, Hashing, Version & Atomic Swap Primitives
# ---------------------------------------------------------------------------

def run_cmd(
    cmd: list[str],
    *,
    timeout: float = 120.0,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
    stdin_text: str | None = None,
    console: Console | None = None,
    timeout_scale: float = 1.0,
) -> subprocess.CompletedProcess[str]:
    if not isinstance(cmd, list) or not cmd:
        raise ValueError("run_cmd requires a non-empty argv list")
    eff_timeout = max(5.0, timeout * timeout_scale)
    if console:
        console.debug("$ " + " ".join(cmd))
    if stdin_text is None:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            env=env,
            cwd=str(cwd) if cwd else None,
            timeout=eff_timeout,
            check=False,
        )
    else:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            input=stdin_text,
            env=env,
            cwd=str(cwd) if cwd else None,
            timeout=eff_timeout,
            check=False,
        )
    if console:
        console.log_only(f"CMD rc={proc.returncode}: {' '.join(cmd)}")
        if proc.returncode != 0 and proc.stderr:
            console.log_only(f"STDERR: {proc.stderr[:1000]}")
    return proc


def http_get_bytes(url: str, *, timeout: float = 20.0, retries: int = 3) -> bytes:
    if not url.startswith("https://"):
        raise ValueError(f"Refusing non-HTTPS URL: {url}")
    last_exc: Exception | None = None
    for attempt in range(retries):
        headers = {"User-Agent": USER_AGENT}
        if url.startswith("https://api.github.com/"):
            tok = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
            if tok:
                headers["Authorization"] = f"Bearer {tok}"
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except urllib.error.HTTPError as exc:
            last_exc = exc
            if 400 <= exc.code < 500 and exc.code != 429:
                raise
        except Exception as exc:
            last_exc = exc
        if attempt + 1 < retries:
            time.sleep(1.5 * (attempt + 1))
    assert last_exc is not None
    raise last_exc


def http_get_text(url: str, *, timeout: float = 20.0) -> str:
    return http_get_bytes(url, timeout=timeout).decode("utf-8", errors="replace")


def http_get_json(url: str, *, timeout: float = 20.0) -> Any:
    return json.loads(http_get_text(url, timeout=timeout))


def github_latest_tag(owner: str, repo: str, *, timeout: float = 20.0) -> str:
    """Resolve GitHub releases/latest redirect without consuming API quota."""
    url = f"https://github.com/{owner}/{repo}/releases/latest"

    class _NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            return None

    opener = urllib.request.build_opener(_NoRedirect)
    req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": USER_AGENT})
    try:
        resp = opener.open(req, timeout=timeout)
        final_url = resp.geturl()
    except urllib.error.HTTPError as exc:
        if exc.code in (301, 302, 303, 307, 308) and exc.headers.get("Location"):
            final_url = exc.headers["Location"]
        else:
            raise
    if "/releases/tag/" not in final_url:
        raise RuntimeError(f"Unexpected GitHub redirect for {owner}/{repo}: {final_url}")
    return urllib.parse.unquote(final_url.rsplit("/releases/tag/", 1)[1].strip("/"))


def github_release_asset_sha256(owner: str, repo: str, tag: str, asset_name: str) -> str | None:
    """Query GitHub release API for an asset's native sha256 digest when published."""
    try:
        qtag = urllib.parse.quote(tag, safe="")
        rel = http_get_json(f"https://api.github.com/repos/{owner}/{repo}/releases/tags/{qtag}", timeout=15.0)
        for a in rel.get("assets") or []:
            if a.get("name") == asset_name:
                dig = str(a.get("digest") or "")
                if dig.startswith("sha256:") and re.fullmatch(r"[0-9a-fA-F]{64}", dig[7:]):
                    return dig[7:].lower()
    except Exception:
        pass
    return None


def download_verified(
    url: str,
    dest: Path,
    *,
    sha256_hex: str | None = None,
    sha512_b64: str | None = None,
    sha1_hex: str | None = None,
    expected_size: int | None = None,
    require_hash: bool = False,
    timeout: float = 300.0,
) -> Path:
    if not url.startswith("https://"):
        raise ValueError(f"Refusing non-HTTPS download URL: {url}")
    if require_hash and not (sha256_hex or sha512_b64 or sha1_hex):
        raise RuntimeError(f"Mandatory integrity digest missing for download: {url}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    part = dest.with_name(f".{dest.name}.part.{_tmp_tag()}")
    h256 = hashlib.sha256() if sha256_hex else None
    h512 = hashlib.sha512() if sha512_b64 else None
    h1 = hashlib.sha1() if sha1_hex else None
    total = 0
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp, open(part, "wb") as fp:
            while True:
                chunk = resp.read(1024 * 256)
                if not chunk:
                    break
                fp.write(chunk)
                total += len(chunk)
                if h256:
                    h256.update(chunk)
                if h512:
                    h512.update(chunk)
                if h1:
                    h1.update(chunk)
            fp.flush()
            os.fsync(fp.fileno())
        if expected_size is not None and total != expected_size:
            raise RuntimeError(f"Size mismatch for {url}: got {total}, expected {expected_size}")
        if h256 and h256.hexdigest().lower() != sha256_hex.lower():
            raise RuntimeError(
                f"SHA-256 mismatch for {url}: got {h256.hexdigest()}, expected {sha256_hex}"
            )
        if h512:
            got_b64 = base64.b64encode(h512.digest()).decode("ascii")
            if got_b64 != sha512_b64:
                raise RuntimeError(f"SHA-512 mismatch for {url}: got {got_b64}, expected {sha512_b64}")
        if h1 and h1.hexdigest().lower() != sha1_hex.lower():
            raise RuntimeError(f"SHA-1 mismatch for {url}: got {h1.hexdigest()}, expected {sha1_hex}")
        os.replace(part, dest)
        return dest
    except Exception:
        try:
            if part.exists() and not part.is_symlink():
                part.unlink()
        except OSError:
            pass
        raise


def file_sha512_b64(path: Path) -> str:
    h = hashlib.sha512()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1024 * 256), b""):
            h.update(chunk)
    return base64.b64encode(h.digest()).decode("ascii")


def file_sha256_hex(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fp:
        for chunk in iter(lambda: fp.read(1024 * 256), b""):
            h.update(chunk)
    return h.hexdigest()


def gpg_verify_isolated(
    sig_path: Path,
    data_path: Path,
    *,
    keyring_path: Path | None,
    key_asc_url: str | None,
    expected_fpr: str,
    env: dict[str, str],
) -> None:
    """Verify detached GPG signature in an isolated 0700 GNUPGHOME with strict pinned VALIDSIG."""
    exp_upper = expected_fpr.upper()
    with tempfile.TemporaryDirectory(prefix="upd-gpg-") as tmp:
        os.chmod(tmp, 0o700)
        gpg_env = env.copy()
        gpg_env["GNUPGHOME"] = tmp
        kr = Path(tmp) / "trusted.gpg"
        if keyring_path and keyring_path.is_file():
            shutil.copy2(keyring_path, kr)
        elif key_asc_url:
            asc = Path(tmp) / "key.asc"
            download_verified(key_asc_url, asc, timeout=30.0)
            imp = run_cmd(
                ["gpg", "--batch", "--no-default-keyring", "--keyring", str(kr), "--import", str(asc)],
                env=gpg_env,
                timeout=30.0,
            )
            if imp.returncode != 0:
                raise RuntimeError(f"GPG key import failed: {imp.stderr.strip()}")
        else:
            raise RuntimeError("No keyring or key URL available for GPG verification")

        fpr_cmd = run_cmd(
            ["gpg", "--batch", "--no-default-keyring", "--keyring", str(kr), "--with-colons", "--fingerprint"],
            env=gpg_env,
            timeout=20.0,
        )
        fprs = {
            line.split(":")[9].upper()
            for line in fpr_cmd.stdout.splitlines()
            if line.startswith("fpr:") and len(line.split(":")) > 9
        }
        if exp_upper not in fprs:
            raise RuntimeError(f"Pinned GPG fingerprint {exp_upper} not found in keyring")

        ver = run_cmd(
            [
                "gpg", "--batch", "--no-default-keyring", "--keyring", str(kr),
                "--status-fd", "1", "--verify", str(sig_path), str(data_path),
            ],
            env=gpg_env,
            timeout=30.0,
        )
        if ver.returncode != 0:
            raise RuntimeError(f"GPG signature verification failed (rc={ver.returncode}): {ver.stderr.strip()}")

        has_goodsig = False
        has_pinned_validsig = False
        for line in ver.stdout.splitlines():
            parts = line.strip().split()
            if len(parts) >= 2 and parts[0] == "[GNUPG:]":
                if parts[1] == "GOODSIG":
                    has_goodsig = True
                elif parts[1] == "VALIDSIG" and len(parts) >= 3:
                    sig_fpr = parts[2].upper()
                    primary_fpr = parts[11].upper() if len(parts) >= 12 else ""
                    if exp_upper in (sig_fpr, primary_fpr):
                        has_pinned_validsig = True
        if not (has_goodsig and has_pinned_validsig):
            raise RuntimeError(
                f"GPG signature did not match pinned fingerprint {exp_upper} in VALIDSIG"
            )


def parse_version_tuple(v: str) -> tuple[int, ...]:
    cleaned = v.strip().lstrip("vV")
    nums = [int(x) for x in re.findall(r"\d+", cleaned)]
    return tuple(nums) if nums else (0,)


def ver_cmp(a: str, b: str) -> int:
    """Return -1 if a < b, 0 if a == b, 1 if a > b."""
    ta, tb = parse_version_tuple(a), parse_version_tuple(b)
    n = max(len(ta), len(tb))
    ta += (0,) * (n - len(ta))
    tb += (0,) * (n - len(tb))
    return -1 if ta < tb else (1 if ta > tb else 0)


def rpm_ver_cmp(installed: str, candidate: str, env: dict[str, str]) -> int:
    """Compare RPM EVR strings. Returns 1 if candidate > installed, 0 eq, -1 older."""
    vercmp = shutil.which("rpmdev-vercmp")
    if vercmp:
        p = run_cmd([vercmp, installed, candidate], env=env, timeout=10.0)
        if p.returncode == 12:
            return 1
        if p.returncode == 0:
            return 0
        if p.returncode == 11:
            return -1
    return ver_cmp(candidate, installed)


def parse_simple_yaml_manifest(text: str) -> dict[str, Any]:
    """Minimal stdlib parser for electron-builder latest-linux.yml / latest-x64-linux.yml."""
    result: dict[str, Any] = {"files": []}
    current_file: dict[str, str] | None = None
    in_files = False
    for raw in text.splitlines():
        line = raw.rstrip()
        if not line or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        stripped = line.strip()
        if indent == 0:
            in_files = False
            current_file = None
            if stripped == "files:":
                in_files = True
            elif ":" in stripped:
                k, v = stripped.split(":", 1)
                result[k.strip()] = v.strip().strip("'").strip('"')
        elif in_files:
            if stripped.startswith("- "):
                current_file = {}
                result["files"].append(current_file)
                rest = stripped[2:].strip()
                if ":" in rest:
                    k, v = rest.split(":", 1)
                    current_file[k.strip()] = v.strip().strip("'").strip('"')
            elif current_file is not None and ":" in stripped:
                k, v = stripped.split(":", 1)
                current_file[k.strip()] = v.strip().strip("'").strip('"')
    return result


def read_asar_package_version(asar_path: Path) -> str | None:
    """Read package.json['version'] directly from an Electron app.asar using stdlib."""
    if not asar_path.is_file():
        return None
    with open(asar_path, "rb") as fp:
        hdr = fp.read(16)
        if len(hdr) < 16:
            return None
        _, hdr_size, _, json_size = struct.unpack("<IIII", hdr)
        header_json = json.loads(fp.read(json_size).decode("utf-8"))
        pkg = header_json.get("files", {}).get("package.json")
        if not isinstance(pkg, dict) or "offset" not in pkg or "size" not in pkg:
            return None
        base = 8 + hdr_size
        fp.seek(base + int(pkg["offset"]))
        pkg_data = json.loads(fp.read(int(pkg["size"])).decode("utf-8"))
        ver = pkg_data.get("version")
        return str(ver) if ver else None


def atomic_replace_file(src_tmp: Path, dest: Path, mode: int = 0o755) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    sibling = dest.parent / f".upd-{dest.name}.new.{_tmp_tag()}"
    shutil.copy2(src_tmp, sibling)
    os.chmod(sibling, mode)
    with open(sibling, "rb") as fp:
        os.fsync(fp.fileno())
    os.replace(sibling, dest)


def atomic_symlink(target: Path, link_path: Path) -> None:
    link_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_link = link_path.parent / f".upd-{link_path.name}.lnk.{_tmp_tag()}"
    try:
        if tmp_link.exists() or tmp_link.is_symlink():
            tmp_link.unlink()
        os.symlink(str(target), str(tmp_link))
        os.replace(tmp_link, link_path)
    except Exception:
        try:
            if tmp_link.is_symlink():
                tmp_link.unlink()
        except OSError:
            pass
        raise


def _cleanup_owned_staging_dir(path: Path) -> None:
    """Internal helper strictly limited to update.py's own hidden staging/backup dirs."""
    if not path.exists() or path.is_symlink() or not path.is_dir():
        return
    name = path.name
    if not (name.startswith(".upd-") or ".bak." in name or ".new." in name or ".stage." in name):
        raise ProtectedPathError(f"Refusing non-staging directory removal: {path}")
    shutil.rmtree(path)


def atomic_swap_dir(
    staged_dir: Path,
    target_dir: Path,
    verify_fn: Callable[[Path], None] | None = None,
) -> None:
    """Atomically swap target_dir with staged_dir (same parent), rolling back on verify failure."""
    if staged_dir.is_symlink() or target_dir.is_symlink():
        raise ProtectedPathError("atomic_swap_dir refuses symlink staged_dir or target_dir")
    if staged_dir.parent.resolve() != target_dir.parent.resolve():
        raise ValueError("staged_dir and target_dir must share the same parent directory")
    tag = _tmp_tag()
    backup = target_dir.parent / f".upd-{target_dir.name}.bak.{tag}"
    failed_staging = target_dir.parent / f".upd-{target_dir.name}.failed.{tag}"
    if backup.exists():
        raise RuntimeError(f"Backup path already exists: {backup}")
    had_target = target_dir.exists()
    if had_target:
        os.rename(target_dir, backup)
    try:
        os.rename(staged_dir, target_dir)
        if verify_fn is not None:
            verify_fn(target_dir)
    except Exception:
        try:
            if target_dir.exists() and not target_dir.is_symlink():
                os.rename(target_dir, failed_staging)
                _cleanup_owned_staging_dir(failed_staging)
            if had_target and backup.exists():
                os.rename(backup, target_dir)
        except OSError:
            pass
        raise
    if had_target and backup.exists():
        _cleanup_owned_staging_dir(backup)


def is_process_running(exe_substr: str) -> bool:
    """Stdlib /proc check for whether a binary matching exe_substr is currently running."""
    needle = exe_substr.lower()
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return False
    my_pid = str(os.getpid())
    for entry in proc_root.iterdir():
        if not entry.name.isdigit() or entry.name == my_pid:
            continue
        try:
            exe = os.readlink(entry / "exe")
            if needle in exe.lower():
                return True
        except OSError:
            continue
    return False


# ---------------------------------------------------------------------------
# Disk & Btrfs Accounting + Safe Deletion Engine (Gates S1 & S2)
# ---------------------------------------------------------------------------

@dataclasses.dataclass
class DiskSnapshot:
    root_avail_bytes: int
    root_used_bytes: int
    boot_avail_bytes: int
    btrfs_used_bytes: int | None
    btrfs_allocated_bytes: int | None
    btrfs_unallocated_bytes: int | None
    btrfs_total_bytes: int | None
    root_total_bytes: int = 0
    boot_used_bytes: int = 0
    boot_total_bytes: int = 0

    def to_dict(self) -> dict[str, Any]:
        return dataclasses.asdict(self)


def snapshot_disk(env: dict[str, str]) -> DiskSnapshot:
    st_root = os.statvfs("/")
    root_avail = st_root.f_bavail * st_root.f_frsize
    root_used = (st_root.f_blocks - st_root.f_bfree) * st_root.f_frsize
    root_total = st_root.f_blocks * st_root.f_frsize
    boot_avail = 0
    boot_used = 0
    boot_total = 0
    if Path("/boot").exists():
        st_boot = os.statvfs("/boot")
        boot_avail = st_boot.f_bavail * st_boot.f_frsize
        boot_used = (st_boot.f_blocks - st_boot.f_bfree) * st_boot.f_frsize
        boot_total = st_boot.f_blocks * st_boot.f_frsize
    b_used = b_alloc = b_unalloc = b_total = None
    if shutil.which("btrfs"):
        p = run_cmd(["btrfs", "filesystem", "usage", "-b", "/"], env=env, timeout=15.0)
        if p.returncode == 0:
            for line in p.stdout.splitlines():
                m_dev = re.search(r"Device size:\s+(\d+)", line)
                if m_dev:
                    b_total = int(m_dev.group(1))
                m_al = re.search(r"Device allocated:\s+(\d+)", line)
                if m_al:
                    b_alloc = int(m_al.group(1))
                m_un = re.search(r"Device unallocated:\s+(\d+)", line)
                if m_un:
                    b_unalloc = int(m_un.group(1))
                m_us = re.search(r"^\s*Used:\s+(\d+)", line)
                if m_us:
                    b_used = int(m_us.group(1))
    return DiskSnapshot(
        root_avail_bytes=root_avail,
        root_used_bytes=root_used,
        boot_avail_bytes=boot_avail,
        btrfs_used_bytes=b_used,
        btrfs_allocated_bytes=b_alloc,
        btrfs_unallocated_bytes=b_unalloc,
        btrfs_total_bytes=b_total,
        root_total_bytes=root_total,
        boot_used_bytes=boot_used,
        boot_total_bytes=boot_total,
    )


def apparent_size_bytes(path: Path) -> int:
    """Compute apparent byte size without crossing mount points or following symlinks."""
    try:
        st = os.lstat(path)
    except OSError:
        return 0
    if not stat.S_ISDIR(st.st_mode):
        return st.st_size
    root_dev = st.st_dev
    total = 0
    stack = [path]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for entry in it:
                    try:
                        est = entry.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    if stat.S_ISDIR(est.st_mode):
                        if est.st_dev == root_dev:
                            stack.append(Path(entry.path))
                    else:
                        total += est.st_size
        except OSError:
            continue
    return total


def path_age_days(path: Path) -> float:
    try:
        st = os.lstat(path)
        return max(0.0, (time.time() - st.st_mtime) / 86400.0)
    except OSError:
        return 0.0


def newest_mtime_age_days(path: Path) -> float:
    """
    Determine age in days from the newest mtime across path, immediate children,
    and key nested build/log directories (debug, release, .system_generated/logs)
    so actively-used Cargo targets or active conversations are never misclassified as stale.
    """
    newest = 0.0
    try:
        st = os.lstat(path)
        newest = st.st_mtime
    except OSError:
        return 0.0
    if not stat.S_ISDIR(st.st_mode):
        return max(0.0, (time.time() - newest) / 86400.0)

    inspect_dirs = [path]
    for sub in ("debug", "release", ".system_generated/logs", "scratch"):
        cand = path / sub
        if cand.is_dir() and not cand.is_symlink():
            inspect_dirs.append(cand)
    for d in inspect_dirs:
        try:
            with os.scandir(d) as it:
                for idx, entry in enumerate(it):
                    if idx >= 400:
                        break
                    try:
                        mt = entry.stat(follow_symlinks=False).st_mtime
                        if mt > newest:
                            newest = mt
                    except OSError:
                        continue
        except OSError:
            continue
    return max(0.0, (time.time() - newest) / 86400.0)


def find_open_handles(target: Path) -> list[int]:
    """Return PIDs holding open FDs or cwd inside target (stdlib /proc scan)."""
    try:
        t_real = str(target.resolve(strict=True))
    except OSError:
        return []
    prefix = t_real.rstrip("/") + "/"
    pids: list[int] = []
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return []
    my_pid = str(os.getpid())
    for entry in proc_root.iterdir():
        if not entry.name.isdigit() or entry.name == my_pid:
            continue
        matched = False
        try:
            cwd = os.readlink(entry / "cwd")
            if cwd == t_real or cwd.startswith(prefix):
                matched = True
        except OSError:
            pass
        if not matched:
            fd_dir = entry / "fd"
            try:
                with os.scandir(fd_dir) as fds:
                    for fd in fds:
                        try:
                            dest = os.readlink(fd.path)
                        except OSError:
                            continue
                        if dest == t_real or dest.startswith(prefix):
                            matched = True
                            break
            except OSError:
                pass
        if matched:
            pids.append(int(entry.name))
    return pids


def _paths_overlap(a: Path, b: Path) -> bool:
    """True if a == b, a is inside b, or b is inside a."""
    return a == b or a.is_relative_to(b) or b.is_relative_to(a)


class SafeCleaner:
    """Centralized deletion boundary enforcing Security Gates S1 & S2."""

    def __init__(
        self,
        protected_paths: ProtectedRegistry | Iterable[Path],
        *,
        env: dict[str, str],
        console: Console,
        dry_run: bool,
    ) -> None:
        if isinstance(protected_paths, ProtectedRegistry):
            anc_raw = list(protected_paths.ancestors)
            sub_raw = list(protected_paths.subtrees)
        else:
            anc_raw = []
            sub_raw = [Path(p) for p in protected_paths]

        self.ancestors_raw: list[Path] = anc_raw
        self.ancestors_resolved: list[Path] = [self._safe_resolve(p) for p in anc_raw]
        self.subtrees_raw: list[Path] = sub_raw
        self.subtrees_resolved: list[Path] = [self._safe_resolve(p) for p in sub_raw]
        self.env = env
        self.console = console
        self.dry_run = dry_run

    @staticmethod
    def _safe_resolve(p: Path) -> Path:
        try:
            return p.resolve()
        except OSError:
            return p

    def _check_protected(self, candidate: Path) -> None:
        # 1. Protected container roots: forbid deleting the root itself OR an ancestor containing it
        for a_raw, a_res in zip(self.ancestors_raw, self.ancestors_resolved):
            if candidate == a_raw or a_raw.is_relative_to(candidate):
                raise ProtectedPathError(f"Target equals or contains protected root {a_raw}: {candidate}")
            if candidate == a_res or a_res.is_relative_to(candidate):
                raise ProtectedPathError(f"Target equals or contains protected root {a_res}: {candidate}")
        # 2. Protected subtrees: forbid full bidirectional overlap
        for s_raw, s_res in zip(self.subtrees_raw, self.subtrees_resolved):
            if _paths_overlap(candidate, s_raw) or _paths_overlap(candidate, s_res):
                raise ProtectedPathError(f"Target overlaps protected subtree {s_raw}: {candidate}")

    def assert_safe(
        self,
        target: Path,
        allowed_roots: Iterable[Path],
        *,
        allow_symlink: bool = False,
        check_open_fds: bool = True,
    ) -> tuple[Path, os.stat_result]:
        """Validate all 6 containment/safety invariants before any mutation."""
        lst = os.lstat(target)
        is_link = stat.S_ISLNK(lst.st_mode)
        if is_link and not allow_symlink:
            raise ProtectedPathError(f"Refusing symlink target: {target}")

        target_abs = Path(os.path.abspath(str(target)))
        self._check_protected(target_abs)

        if is_link:
            # Never follow symlink target: validate link's own resolved parent directory!
            parent_real = target.parent.resolve(strict=True)
            link_path = parent_real / target.name
            self._check_protected(link_path)
            parent_st = os.lstat(parent_real)
            contained = False
            for root in allowed_roots:
                try:
                    r_res = root.resolve(strict=True)
                except OSError:
                    continue
                if link_path != r_res and link_path.is_relative_to(r_res):
                    r_st = os.lstat(r_res)
                    if parent_st.st_dev != r_st.st_dev:
                        raise ProtectedPathError(f"Symlink parent crosses mount point from {r_res}: {link_path}")
                    contained = True
                    break
            if not contained:
                raise ProtectedPathError(f"Symlink {link_path} is outside allowed roots")
            return link_path, lst

        real = target.resolve(strict=True)
        self._check_protected(real)

        contained_root: Path | None = None
        for root in allowed_roots:
            try:
                r_res = root.resolve(strict=True)
            except OSError:
                continue
            if real != r_res and real.is_relative_to(r_res):
                r_st = os.lstat(r_res)
                if lst.st_dev != r_st.st_dev:
                    raise ProtectedPathError(f"Target crosses mount point from {r_res}: {real}")
                contained_root = r_res
                break
        if contained_root is None:
            raise ProtectedPathError(f"Target {real} is outside allowed roots")

        if check_open_fds:
            open_pids = find_open_handles(real)
            if open_pids:
                raise ProtectedPathError(
                    f"Target has active open handles (PIDs {open_pids[:5]}): {real}"
                )
        return real, lst

    def safe_delete(
        self,
        target: Path,
        allowed_roots: Iterable[Path],
        *,
        allow_symlink: bool = False,
        allow_subuid: bool = False,
        use_sudo: bool = False,
    ) -> tuple[bool, int, str]:
        """
        Safely remove a file, symlink (unlinking link itself, never target), or directory
        after passing all 6 safety gates.
        Returns (deleted_or_planned, apparent_bytes, message).
        """
        if not target.exists() and not target.is_symlink():
            return False, 0, "already absent"
        safe_path, lst = self.assert_safe(target, allowed_roots, allow_symlink=allow_symlink)
        is_link = stat.S_ISLNK(lst.st_mode)
        est = 0 if is_link else apparent_size_bytes(safe_path)
        if self.dry_run:
            return True, est, f"[dry-run] would remove {safe_path} ({fmt_bytes(est)})"

        if is_link or not stat.S_ISDIR(lst.st_mode):
            if use_sudo:
                p = run_cmd(["sudo", "rm", "-f", "--", str(safe_path)], env=self.env, timeout=60.0)
                if p.returncode != 0:
                    raise RuntimeError(f"sudo rm failed for {safe_path}: {p.stderr.strip()}")
            else:
                os.unlink(safe_path)
            return True, est, f"removed {safe_path} ({fmt_bytes(est)})"

        if use_sudo:
            p = run_cmd(["sudo", "rm", "-rf", "--", str(safe_path)], env=self.env, timeout=300.0)
            if p.returncode != 0:
                raise RuntimeError(f"sudo rm -rf failed for {safe_path}: {p.stderr.strip()}")
            return True, est, f"removed {safe_path} ({fmt_bytes(est)})"

        try:
            shutil.rmtree(safe_path)
            return True, est, f"removed {safe_path} ({fmt_bytes(est)})"
        except PermissionError:
            if not allow_subuid or not shutil.which("podman"):
                raise
            self.assert_safe(safe_path, allowed_roots, allow_symlink=False, check_open_fds=True)
            p = run_cmd(
                ["podman", "unshare", "rm", "-rf", "--", str(safe_path)],
                env=self.env,
                timeout=600.0,
                console=self.console,
            )
            if p.returncode != 0 or safe_path.exists():
                raise RuntimeError(f"podman unshare rm failed for {safe_path}: {p.stderr.strip()}")
            return True, est, f"removed via podman unshare {safe_path} ({fmt_bytes(est)})"


# ---------------------------------------------------------------------------
# Engine Context & Task Definitions
# ---------------------------------------------------------------------------

@dataclasses.dataclass
class RunContext:
    args: argparse.Namespace
    hp: HostPaths
    os_release: dict[str, str]
    env: dict[str, str]
    console: Console
    sudo: SudoSession
    cleaner: SafeCleaner
    dry_run: bool
    timeout_scale: float
    reboot_required: bool = False
    reboot_reasons: list[str] = dataclasses.field(default_factory=list)
    services_to_restart: list[str] = dataclasses.field(default_factory=list)
    action_notices: list[str] = dataclasses.field(default_factory=list)
    ai_tracker_head_changed: bool = False
    _lock: threading.Lock = dataclasses.field(default_factory=threading.Lock)

    def add_reboot_reason(self, reason: str) -> None:
        with self._lock:
            self.reboot_required = True
            if reason not in self.reboot_reasons:
                self.reboot_reasons.append(reason)

    def add_service_restart(self, svc: str) -> None:
        with self._lock:
            if svc not in self.services_to_restart:
                self.services_to_restart.append(svc)

    def add_notice(self, note: str) -> None:
        with self._lock:
            if note not in self.action_notices:
                self.action_notices.append(note)

    def run(
        self,
        cmd: list[str],
        *,
        timeout: float = 120.0,
        cwd: Path | None = None,
        stdin_text: str | None = None,
        env_override: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return run_cmd(
            cmd,
            timeout=timeout,
            env=env_override if env_override is not None else self.env,
            cwd=cwd,
            stdin_text=stdin_text,
            console=self.console,
            timeout_scale=self.timeout_scale,
        )


@dataclasses.dataclass(frozen=True)
class TaskSpec:
    id: str
    layer: str
    name: str
    phase: int
    requires_sudo: bool
    fn: Callable[[RunContext], TaskResult]
    is_cleanup: bool = False


# ---------------------------------------------------------------------------
# LAYER 1: Fedora DNF5 System Packages
# ---------------------------------------------------------------------------

def _newest_installed_kernel(ctx: RunContext) -> str:
    p = ctx.run(["rpm", "-q", "kernel-core", "--qf", "%{VERSION}-%{RELEASE}.%{ARCH}\n"], timeout=15.0)
    if p.returncode != 0:
        return os.uname().release
    kernels = [line.strip() for line in p.stdout.splitlines() if line.strip()]
    if not kernels:
        return os.uname().release
    kernels.sort(key=parse_version_tuple)
    return kernels[-1]


def _extract_dnf_upgrade_packages(raw: Any) -> list[dict[str, Any]]:
    """Handle both dict ({section: [pkg, ...]}) and list outputs from dnf5 check-upgrade --json."""
    if isinstance(raw, list):
        return [x for x in raw if isinstance(x, dict)]
    if isinstance(raw, dict):
        out: list[dict[str, Any]] = []
        for val in raw.values():
            if isinstance(val, list):
                out.extend(x for x in val if isinstance(x, dict))
        return out
    return []


def task_dnf_upgrade(ctx: RunContext) -> TaskResult:
    running_k = os.uname().release
    before_k = _newest_installed_kernel(ctx)

    # In --dry-run, isolate cachedir to a temp dir so ~/.cache/libdnf5 is never written;
    # pass -y so repo_gpgcheck=1 repos import configured GPG keys into the ephemeral temp cache without hanging.
    if ctx.dry_run:
        with tempfile.TemporaryDirectory(prefix="upd-dnf-dryrun-") as tmp_cache:
            chk = ctx.run(
                ["dnf5", "check-upgrade", "--refresh", "-y", "--json", f"--setopt=cachedir={tmp_cache}"],
                timeout=300.0,
            )
    else:
        chk = ctx.run(["dnf5", "check-upgrade", "--refresh", "-y", "--json"], timeout=300.0)

    pkgs: list[dict[str, Any]] = []
    if chk.returncode == 100 and chk.stdout.strip():
        try:
            pkgs = _extract_dnf_upgrade_packages(json.loads(chk.stdout))
        except json.JSONDecodeError:
            pass
    elif chk.returncode not in (0, 100):
        return TaskResult(
            id="dnf", layer="system", name="Fedora DNF5 packages",
            status=Status.FAILED, before=before_k, after=before_k, requires_sudo=True,
            error=f"dnf5 check-upgrade failed (rc={chk.returncode}): {chk.stderr.strip()[:200]}",
        )

    if chk.returncode == 0:
        return TaskResult(
            id="dnf", layer="system", name="Fedora DNF5 packages",
            status=Status.UP_TO_DATE, before=before_k, after=before_k, requires_sudo=True,
            notes=["0 RPM upgrades available across all enabled repos"],
        )

    count = len(pkgs) if pkgs else 1
    if ctx.dry_run:
        sample = ", ".join(str(p.get("name", "?")) for p in pkgs[:6])
        return TaskResult(
            id="dnf", layer="system", name="Fedora DNF5 packages",
            status=Status.AVAILABLE, before=before_k, after=f"{count} pkg(s) upgradable",
            requires_sudo=True,
            notes=[f"Would upgrade {count} RPM(s)" + (f": {sample}" if sample else "")],
        )

    if not ctx.sudo.available:
        ctx.sudo.add_manual_command("sudo dnf5 upgrade --refresh -y")
        return TaskResult(
            id="dnf", layer="system", name="Fedora DNF5 packages",
            status=Status.SKIPPED, before=before_k, after=f"{count} pending",
            requires_sudo=True, notes=["Skipped (no sudo available)"],
        )

    up = ctx.run(["sudo", "dnf5", "upgrade", "--refresh", "-y"], timeout=900.0)
    after_k = _newest_installed_kernel(ctx)
    if up.returncode != 0:
        return TaskResult(
            id="dnf", layer="system", name="Fedora DNF5 packages",
            status=Status.FAILED, before=before_k, after=after_k, requires_sudo=True,
            error=f"dnf5 upgrade failed (rc={up.returncode}): {up.stderr.strip()[:240]}",
        )
    if after_k != running_k:
        ctx.add_reboot_reason(f"Newer kernel installed ({after_k}; running {running_k})")
    return TaskResult(
        id="dnf", layer="system", name="Fedora DNF5 packages",
        status=Status.UPDATED, before=before_k, after=after_k, requires_sudo=True,
        notes=[f"Upgraded {count} RPM package(s)"],
    )


def task_needs_restarting(ctx: RunContext) -> TaskResult:
    running_k = os.uname().release
    newest_k = _newest_installed_kernel(ctx)
    notes: list[str] = []
    if newest_k != running_k:
        ctx.add_reboot_reason(f"Running kernel {running_k}, newest installed {newest_k}")
        notes.append(f"Kernel reboot pending: {running_k} -> {newest_k}")

    nr = ctx.run(["dnf5", "needs-restarting", "--cacheonly", "--json"], timeout=60.0)
    if nr.returncode == 0 and nr.stdout.strip():
        try:
            data = json.loads(nr.stdout)
            entry = data[0] if isinstance(data, list) and data else (data if isinstance(data, dict) else {})
            if entry.get("reboot_required"):
                pkgs = entry.get("packages") or []
                ctx.add_reboot_reason(f"dnf5 needs-restarting: {', '.join(pkgs[:8]) or 'core libraries'}")
                notes.append(f"Core packages require reboot ({len(pkgs)})")
        except json.JSONDecodeError:
            pass

    nrs = ctx.run(["dnf5", "needs-restarting", "--cacheonly", "-s", "--json"], timeout=60.0)
    if nrs.returncode == 0 and nrs.stdout.strip():
        try:
            svcs = json.loads(nrs.stdout)
            if isinstance(svcs, list):
                for s in svcs:
                    if isinstance(s, str):
                        ctx.add_service_restart(s)
                    elif isinstance(s, dict) and s.get("service"):
                        ctx.add_service_restart(str(s["service"]))
        except json.JSONDecodeError:
            pass

    return TaskResult(
        id="needs-restarting", layer="system", name="Reboot & service restart check",
        status=Status.DEFERRED if ctx.reboot_required else Status.UP_TO_DATE,
        before=running_k, after=newest_k, requires_sudo=False,
        notes=notes or ["No reboot required"],
    )


# ---------------------------------------------------------------------------
# LAYER 2: Drivers & Hardware Firmware (akmods, DisplayLink/EVDI, fwupd)
# ---------------------------------------------------------------------------

def task_akmods_nvidia(ctx: RunContext) -> TaskResult:
    ak = ctx.run(["rpm", "-q", "--qf", "%{VERSION}", "akmod-nvidia"], timeout=15.0)
    if ak.returncode != 0:
        return TaskResult(
            id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
            status=Status.SKIPPED, notes=["akmod-nvidia not installed"],
        )
    nv_ver = ak.stdout.strip()
    newest_k = _newest_installed_kernel(ctx)
    kmod_pkg = f"kmod-nvidia-{newest_k}"
    kmod_q = ctx.run(["rpm", "-q", "--qf", "%{VERSION}", kmod_pkg], timeout=15.0)
    has_matching_rpm = kmod_q.returncode == 0 and kmod_q.stdout.strip() == nv_ver
    ko_dir = Path(f"/lib/modules/{newest_k}/extra/nvidia")
    has_ko = ko_dir.is_dir() and any(ko_dir.glob("nvidia.ko*"))
    if has_matching_rpm and has_ko:
        return TaskResult(
            id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
            status=Status.UP_TO_DATE, before=f"{nv_ver} ({newest_k})", after=f"{nv_ver} ({newest_k})",
            requires_sudo=True, notes=["kmod version matches akmod-nvidia for newest kernel"],
        )
    kmod_cur = kmod_q.stdout.strip() if kmod_q.returncode == 0 else "missing"
    if ctx.dry_run:
        return TaskResult(
            id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
            status=Status.AVAILABLE, before=kmod_cur, after=f"{nv_ver} ({newest_k})",
            requires_sudo=True, notes=[f"Would run: sudo akmods --kernels {newest_k}"],
        )
    if not ctx.sudo.available:
        ctx.sudo.add_manual_command(f"sudo akmods --kernels {newest_k}")
        return TaskResult(
            id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
            status=Status.SKIPPED, before=kmod_cur, after=f"{nv_ver} ({newest_k})",
            requires_sudo=True, notes=["Skipped (no sudo available)"],
        )
    res = ctx.run(["sudo", "akmods", "--kernels", newest_k], timeout=900.0)
    if res.returncode != 0:
        return TaskResult(
            id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
            status=Status.FAILED, before=kmod_cur, after=kmod_cur, requires_sudo=True,
            error=f"akmods failed (rc={res.returncode}): {res.stderr.strip()[:200]}",
        )
    return TaskResult(
        id="akmods", layer="drivers", name="NVIDIA akmod kernel module",
        status=Status.UPDATED, before=kmod_cur, after=f"{nv_ver} ({newest_k})",
        requires_sudo=True, notes=[f"Built kmod-nvidia {nv_ver} for {newest_k}"],
    )


def _dkms_module_installed_for_kernel(dkms_stdout: str, kver: str) -> bool:
    return any(kver in ln and ": installed" in ln for ln in dkms_stdout.splitlines())


def task_displaylink_evdi(ctx: RunContext) -> TaskResult:
    inst = ctx.run(["rpm", "-q", "--qf", "%{VERSION}-%{RELEASE}", "displaylink"], timeout=15.0)
    if inst.returncode != 0:
        return TaskResult(
            id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
            status=Status.SKIPPED, notes=["displaylink RPM not installed"],
        )
    installed_evr = inst.stdout.strip()
    fedora_ver = int(ctx.os_release.get("VERSION_ID", "45") or "45")
    newest_k = _newest_installed_kernel(ctx)

    # Zero-API-quota GitHub release asset discovery via redirect + expanded_assets HTML
    rel_tag = github_latest_tag("displaylink-rpm", "displaylink-rpm")
    qtag = urllib.parse.quote(rel_tag, safe="")
    assets_html = http_get_text(
        f"https://github.com/displaylink-rpm/displaylink-rpm/releases/expanded_assets/{qtag}",
        timeout=20.0,
    )
    best_asset: tuple[int, str, str, str] | None = None
    pat = re.compile(r"(fedora-(\d+)-displaylink-([^\"'<>/?\s]+?)\.x86_64\.rpm)")
    parsed_assets: list[tuple[int, str, str, str]] = []
    seen_names: set[str] = set()
    for m in pat.finditer(assets_html):
        fname, fver_s, evr = m.group(1), m.group(2), m.group(3)
        if fname in seen_names:
            continue
        seen_names.add(fname)
        dl_url = f"https://github.com/displaylink-rpm/displaylink-rpm/releases/download/{qtag}/{fname}"
        parsed_assets.append((int(fver_s), evr, dl_url, fname))
    le_assets = [x for x in parsed_assets if x[0] <= fedora_ver]
    if le_assets:
        best_asset = max(le_assets, key=lambda x: x[0])
    elif parsed_assets:
        best_asset = max(parsed_assets, key=lambda x: x[0])

    needs_rpm_upgrade = False
    cand_evr = installed_evr
    cand_url = ""
    cand_fname = ""
    if best_asset:
        _, cand_evr, cand_url, cand_fname = best_asset
        if rpm_ver_cmp(installed_evr, cand_evr, ctx.env) > 0:
            needs_rpm_upgrade = True

    dkms_out = ctx.run(["dkms", "status", "-m", "evdi"], timeout=20.0)
    evdi_ok = _dkms_module_installed_for_kernel(dkms_out.stdout, newest_k)

    if not needs_rpm_upgrade and evdi_ok:
        return TaskResult(
            id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
            status=Status.UP_TO_DATE, before=installed_evr, after=installed_evr,
            requires_sudo=True, notes=[f"EVDI DKMS installed for {newest_k} ({rel_tag})"],
        )

    if ctx.dry_run:
        notes = []
        if needs_rpm_upgrade:
            notes.append(f"Would upgrade displaylink RPM {installed_evr} -> {cand_evr}")
        if not evdi_ok:
            notes.append(f"Would run: sudo dkms autoinstall -k {newest_k}")
        return TaskResult(
            id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
            status=Status.AVAILABLE, before=installed_evr, after=cand_evr,
            requires_sudo=True, notes=notes,
        )

    if not ctx.sudo.available:
        if needs_rpm_upgrade:
            ctx.sudo.add_manual_command(f"# Download & upgrade displaylink {cand_evr}: {cand_url}")
        if not evdi_ok:
            ctx.sudo.add_manual_command(f"sudo dkms autoinstall -k {newest_k}")
        return TaskResult(
            id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
            status=Status.SKIPPED, before=installed_evr, after=cand_evr,
            requires_sudo=True, notes=["Skipped (no sudo available)"],
        )

    notes: list[str] = []
    if needs_rpm_upgrade and cand_url:
        cand_sha256 = github_release_asset_sha256("displaylink-rpm", "displaylink-rpm", rel_tag, cand_fname)
        with tempfile.TemporaryDirectory(prefix="upd-displaylink-") as tmp:
            rpm_path = Path(tmp) / Path(cand_fname).name
            download_verified(cand_url, rpm_path, sha256_hex=cand_sha256, timeout=180.0)
            up = ctx.run(["sudo", "dnf5", "upgrade", "-y", str(rpm_path)], timeout=600.0)
            if up.returncode != 0:
                return TaskResult(
                    id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
                    status=Status.FAILED, before=installed_evr, after=installed_evr,
                    requires_sudo=True, error=f"dnf5 upgrade displaylink failed: {up.stderr.strip()[:200]}",
                )
            notes.append(f"Upgraded displaylink RPM to {cand_evr}")

    dkms_after = ctx.run(["dkms", "status", "-m", "evdi"], timeout=20.0)
    if not _dkms_module_installed_for_kernel(dkms_after.stdout, newest_k):
        dk = ctx.run(["sudo", "dkms", "autoinstall", "-k", newest_k], timeout=600.0)
        if dk.returncode != 0:
            return TaskResult(
                id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
                status=Status.FAILED, before=installed_evr, after=cand_evr,
                requires_sudo=True, error=f"dkms autoinstall failed: {dk.stderr.strip()[:200]}",
            )
        notes.append(f"Built EVDI DKMS for {newest_k}")

    return TaskResult(
        id="displaylink", layer="drivers", name="DisplayLink RPM & EVDI DKMS",
        status=Status.UPDATED, before=installed_evr, after=cand_evr,
        requires_sudo=True, notes=notes,
    )


def task_fwupd(ctx: RunContext) -> TaskResult:
    if not shutil.which("fwupdmgr"):
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.SKIPPED, notes=["fwupdmgr not installed"],
        )
    if not ctx.dry_run and ctx.sudo.available:
        ref = ctx.run(["sudo", "fwupdmgr", "refresh", "--force"], timeout=120.0)
        if ref.returncode not in (0, 2):
            ctx.console.warn(f"fwupdmgr refresh returned {ref.returncode}: {ref.stderr.strip()[:120]}")

    chk = ctx.run(["fwupdmgr", "get-updates", "--json"], timeout=60.0)
    if chk.returncode == 2:
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.UP_TO_DATE, before="current", after="current",
            requires_sudo=True, notes=["No LVFS firmware updates available"],
        )
    updates: list[str] = []
    if chk.returncode == 0 and chk.stdout.strip():
        try:
            data = json.loads(chk.stdout)
            for dev in data.get("Devices") or []:
                rels = dev.get("Releases") or []
                if rels:
                    updates.append(f"{dev.get('Name', 'device')} -> {rels[0].get('Version', '?')}")
        except json.JSONDecodeError:
            pass
    if not updates:
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.UP_TO_DATE, before="current", after="current",
            requires_sudo=True, notes=["No firmware updates pending"],
        )
    if ctx.dry_run:
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.AVAILABLE, before="older", after=f"{len(updates)} update(s)",
            requires_sudo=True, notes=updates[:5],
        )
    if not ctx.sudo.available:
        ctx.sudo.add_manual_command("sudo fwupdmgr refresh --force && sudo fwupdmgr update -y")
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.SKIPPED, before="older", after=f"{len(updates)} pending",
            requires_sudo=True, notes=["Skipped (no sudo available)"] + updates[:3],
        )
    up = ctx.run(["sudo", "fwupdmgr", "update", "-y", "--no-reboot-check"], timeout=600.0)
    if up.returncode not in (0, 2):
        return TaskResult(
            id="fwupd", layer="drivers", name="LVFS hardware firmware",
            status=Status.FAILED, before="older", after="failed", requires_sudo=True,
            error=f"fwupdmgr update failed (rc={up.returncode}): {up.stderr.strip()[:200]}",
        )
    ctx.add_reboot_reason("Hardware firmware updated via fwupdmgr")
    return TaskResult(
        id="fwupd", layer="drivers", name="LVFS hardware firmware",
        status=Status.UPDATED, before="older", after="updated", requires_sudo=True,
        notes=updates[:5],
    )


# ---------------------------------------------------------------------------
# LAYER 3: Claude Desktop (Anthropic APT -> Verified Local RPM)
# ---------------------------------------------------------------------------

def _parse_deb_packages(text: str) -> list[dict[str, str]]:
    stanzas: list[dict[str, str]] = []
    cur: dict[str, str] = {}
    last_key: str | None = None
    for line in text.splitlines():
        if not line.strip():
            if cur:
                stanzas.append(cur)
                cur = {}
                last_key = None
            continue
        if line[0] in (" ", "\t") and last_key:
            cur[last_key] += "\n" + line.strip()
        elif ":" in line:
            k, v = line.split(":", 1)
            last_key = k.strip()
            cur[last_key] = v.strip()
    if cur:
        stanzas.append(cur)
    return stanzas


def _escape_rpm_spec_path(abs_path: str) -> str:
    if any(ch in abs_path for ch in ("\n", "\r", '"')):
        raise RuntimeError(f"Unsafe character in RPM payload path: {abs_path!r}")
    return abs_path.replace("%", "%%")


def task_claude_desktop(ctx: RunContext) -> TaskResult:
    inst = ctx.run(["rpm", "-q", "--qf", "%{VERSION}", "claude-desktop"], timeout=15.0)
    if inst.returncode != 0:
        return TaskResult(
            id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
            status=Status.SKIPPED, notes=["claude-desktop not installed"],
        )
    installed_ver = inst.stdout.strip()
    fedora_ver = re.sub(r"[^0-9A-Za-z._]", "", ctx.os_release.get("VERSION_ID", "45")) or "45"

    with tempfile.TemporaryDirectory(prefix="upd-claude-desktop-") as tmp_s:
        tmp = Path(tmp_s)
        rel_path = tmp / "Release"
        sig_path = tmp / "Release.gpg"
        download_verified(f"{ANTHROPIC_APT_BASE}/dists/stable/Release", rel_path, timeout=30.0)
        download_verified(f"{ANTHROPIC_APT_BASE}/dists/stable/Release.gpg", sig_path, timeout=30.0)
        cached_kr = ctx.hp.claude_desktop_setup / "archive-keyring.gpg"
        gpg_verify_isolated(
            sig_path, rel_path,
            keyring_path=cached_kr if cached_kr.is_file() else None,
            key_asc_url=ANTHROPIC_KEY_URL,
            expected_fpr=ANTHROPIC_APT_GPG_FPR,
            env=ctx.env,
        )

        rel_text = rel_path.read_text(encoding="utf-8", errors="replace")
        pkg_sha256: str | None = None
        in_sha256 = False
        for line in rel_text.splitlines():
            if line.startswith("SHA256:"):
                in_sha256 = True
                continue
            if in_sha256:
                if not line.startswith(" "):
                    break
                parts = line.split()
                if len(parts) >= 3 and parts[2] == "main/binary-amd64/Packages":
                    pkg_sha256 = parts[0]
                    break
        if not pkg_sha256:
            return TaskResult(
                id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                status=Status.FAILED, before=installed_ver, after=installed_ver,
                requires_sudo=True, error="Could not locate SHA256 for Packages in Anthropic Release",
            )

        pkgs_path = tmp / "Packages"
        download_verified(
            f"{ANTHROPIC_APT_BASE}/dists/stable/main/binary-amd64/Packages",
            pkgs_path,
            sha256_hex=pkg_sha256,
            require_hash=True,
            timeout=60.0,
        )
        stanzas = [
            s for s in _parse_deb_packages(pkgs_path.read_text(encoding="utf-8", errors="replace"))
            if s.get("Package") == "claude-desktop" and s.get("Architecture") == "amd64"
        ]
        if not stanzas:
            return TaskResult(
                id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                status=Status.FAILED, before=installed_ver, after=installed_ver,
                requires_sudo=True, error="No amd64 claude-desktop stanza found in Packages",
            )
        latest = max(stanzas, key=lambda s: parse_version_tuple(s.get("Version", "0")))
        latest_ver = latest.get("Version", "")
        if not re.fullmatch(r"[0-9A-Za-z._+~-]+", latest_ver):
            raise RuntimeError(f"Invalid claude-desktop version string: {latest_ver!r}")
        if ver_cmp(installed_ver, latest_ver) >= 0:
            return TaskResult(
                id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                status=Status.UP_TO_DATE, before=installed_ver, after=installed_ver,
                requires_sudo=True, notes=["Verified against GPG-signed Anthropic APT repo"],
            )

        if ctx.dry_run:
            return TaskResult(
                id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                status=Status.AVAILABLE, before=installed_ver, after=latest_ver,
                requires_sudo=True, notes=[f"Would repackage {latest['Filename']} -> RPM & dnf5 upgrade"],
            )

        if not ctx.sudo.available:
            ctx.sudo.add_manual_command(
                f"# Repackage & install claude-desktop {latest_ver}: python3 /home/daniel/Desktop/update.py --only claude-desktop"
            )
            return TaskResult(
                id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                status=Status.SKIPPED, before=installed_ver, after=latest_ver,
                requires_sudo=True, notes=["Skipped (no sudo available)"],
            )

        for req_bin in ("ar", "rpmbuild", "tar"):
            if not shutil.which(req_bin):
                return TaskResult(
                    id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
                    status=Status.FAILED, before=installed_ver, after=installed_ver,
                    requires_sudo=True, error=f"Required build tool missing: {req_bin}",
                )

        deb_sha256 = latest.get("SHA256")
        if not deb_sha256:
            raise RuntimeError("Anthropic Packages stanza missing SHA256 for .deb")
        deb_url = f"{ANTHROPIC_APT_BASE}/{latest['Filename']}"
        deb_path = tmp / Path(latest["Filename"]).name
        download_verified(
            deb_url, deb_path,
            sha256_hex=deb_sha256,
            expected_size=int(latest["Size"]) if latest.get("Size", "").isdigit() else None,
            require_hash=True,
            timeout=300.0,
        )

        ar_dir = tmp / "deb"
        ar_dir.mkdir()
        ar_res = ctx.run(["ar", "x", str(deb_path)], cwd=ar_dir, timeout=120.0)
        if ar_res.returncode != 0:
            raise RuntimeError(f"ar x failed: {ar_res.stderr.strip()}")
        data_tars = sorted(ar_dir.glob("data.tar.*"))
        if not data_tars:
            raise RuntimeError("No data.tar.* found in claude-desktop .deb")

        stage_root = tmp / "stage"
        stage_root.mkdir()
        tar_res = ctx.run(["tar", "-xf", str(data_tars[0]), "-C", str(stage_root)], timeout=180.0)
        if tar_res.returncode != 0:
            raise RuntimeError(f"tar extract failed: {tar_res.stderr.strip()}")

        file_lines: list[str] = ["%defattr(-,root,root,-)"]
        for root_s, dirs, files in os.walk(stage_root):
            root_p = Path(root_s)
            for name in sorted(files):
                fp = root_p / name
                rel = fp.relative_to(stage_root)
                abs_str = _escape_rpm_spec_path("/" + rel.as_posix())
                if name == "chrome-sandbox":
                    file_lines.append(f'%attr(4755,root,root) "{abs_str}"')
                else:
                    file_lines.append(f'"{abs_str}"')
            for dname in sorted(dirs):
                dp = root_p / dname
                if dp.is_symlink():
                    rel = dp.relative_to(stage_root)
                    abs_str = _escape_rpm_spec_path("/" + rel.as_posix())
                    file_lines.append(f'"{abs_str}"')

        rpm_top = tmp / "rpmbuild"
        for sub in ("BUILD", "RPMS", "SOURCES", "SPECS", "SRPMS"):
            (rpm_top / sub).mkdir(parents=True)
        spec_path = rpm_top / "SPECS" / "claude-desktop.spec"
        spec_content = "\n".join([
            "%define _build_id_links none",
            "%global debug_package %{nil}",
            "%global __strip /bin/true",
            "AutoReqProv: no",
            "Name: claude-desktop",
            f"Version: {latest_ver}",
            f"Release: 1.local.fc{fedora_ver}",
            "Summary: Claude Desktop (locally repackaged from official Anthropic DEB)",
            "License: Proprietary",
            "URL: https://claude.ai",
            "",
            "%description",
            "Desktop application for Claude.ai repackaged from Anthropic's signed APT package.",
            "",
            "%install",
            f'cp -a "{_escape_rpm_spec_path(str(stage_root))}/." "%{{buildroot}}/"',
            "",
            "%files",
            *file_lines,
            "",
        ])
        spec_path.write_text(spec_content, encoding="utf-8")

        bld = ctx.run(
            ["rpmbuild", "--define", f"_topdir {rpm_top}", "-bb", str(spec_path)],
            timeout=900.0,
        )
        if bld.returncode != 0:
            raise RuntimeError(f"rpmbuild failed: {bld.stderr.strip()[:240]}")
        rpms = list((rpm_top / "RPMS" / "x86_64").glob("claude-desktop-*.rpm"))
        if not rpms:
            raise RuntimeError("rpmbuild succeeded but produced no x86_64 RPM")

        up = ctx.run(["sudo", "dnf5", "upgrade", "-y", str(rpms[0])], timeout=600.0)
        if up.returncode != 0:
            raise RuntimeError(f"dnf5 upgrade claude-desktop failed: {up.stderr.strip()[:240]}")

    return TaskResult(
        id="claude-desktop", layer="apps-rpm", name="Claude Desktop (repackaged RPM)",
        status=Status.UPDATED, before=installed_ver, after=latest_ver,
        requires_sudo=True, notes=["Repackaged in ephemeral temp dir & installed cleanly"],
    )


# ---------------------------------------------------------------------------
# LAYER 4: Flatpak (System & User + NVIDIA GL Runtime Sync)
# ---------------------------------------------------------------------------

def _flatpak_scope(ctx: RunContext, scope: str) -> TaskResult:
    is_sys = scope == "system"
    tid = f"flatpak-{scope}"
    name = f"Flatpak ({scope})"
    if not shutil.which("flatpak"):
        return TaskResult(id=tid, layer="flatpak", name=name, status=Status.SKIPPED, notes=["flatpak not installed"])

    lst = ctx.run(["flatpak", "list", f"--{scope}", "--columns=application"], timeout=30.0)
    installed_refs = {line.strip() for line in lst.stdout.splitlines() if line.strip()}
    if not installed_refs:
        return TaskResult(
            id=tid, layer="flatpak", name=name, status=Status.UP_TO_DATE,
            requires_sudo=is_sys, notes=[f"No {scope} Flatpaks installed"],
        )

    nv_ref_needed: str | None = None
    ak = ctx.run(["rpm", "-q", "--qf", "%{VERSION}", "akmod-nvidia"], timeout=15.0)
    if ak.returncode == 0 and ak.stdout.strip():
        dashed = ak.stdout.strip().replace(".", "-")
        nv_app = f"org.freedesktop.Platform.GL.nvidia-{dashed}"
        if nv_app not in installed_refs:
            nv_ref_needed = f"{nv_app}/x86_64/1.4"

    upd_chk = ctx.run(
        ["flatpak", "remote-ls", "--updates", f"--{scope}", "--columns=application,version,branch"],
        timeout=120.0,
    )
    pending = [line.strip() for line in upd_chk.stdout.splitlines() if line.strip()]

    if not pending and not nv_ref_needed:
        return TaskResult(
            id=tid, layer="flatpak", name=name, status=Status.UP_TO_DATE,
            before=f"{len(installed_refs)} refs", after=f"{len(installed_refs)} refs",
            requires_sudo=is_sys, notes=["0 updates pending"],
        )

    if ctx.dry_run:
        notes = [f"{len(pending)} update(s) available"] if pending else []
        if nv_ref_needed:
            notes.append(f"Would install matching NVIDIA GL runtime {nv_ref_needed}")
        return TaskResult(
            id=tid, layer="flatpak", name=name, status=Status.AVAILABLE,
            before=f"{len(installed_refs)} refs", after=f"{len(pending)} update(s)",
            requires_sudo=is_sys, notes=notes,
        )

    if is_sys and not ctx.sudo.available:
        ctx.sudo.add_manual_command("sudo flatpak update --system -y --noninteractive")
        return TaskResult(
            id=tid, layer="flatpak", name=name, status=Status.SKIPPED,
            before=f"{len(pending)} pending", after=f"{len(pending)} pending",
            requires_sudo=True, notes=["Skipped (no sudo available)"],
        )

    prefix = ["sudo"] if is_sys else []
    notes: list[str] = []
    if nv_ref_needed:
        r_nv = ctx.run(
            prefix + ["flatpak", "install", f"--{scope}", "-y", "--noninteractive", "flathub", nv_ref_needed],
            timeout=600.0,
        )
        if r_nv.returncode == 0:
            notes.append(f"Installed NVIDIA runtime {nv_ref_needed}")
        else:
            notes.append(f"NVIDIA runtime {nv_ref_needed} not yet on Flathub")

    if pending:
        r_up = ctx.run(prefix + ["flatpak", "update", f"--{scope}", "-y", "--noninteractive"], timeout=600.0)
        if r_up.returncode != 0:
            return TaskResult(
                id=tid, layer="flatpak", name=name, status=Status.FAILED,
                requires_sudo=is_sys, error=f"flatpak update failed: {r_up.stderr.strip()[:200]}",
            )
        notes.append(f"Updated {len(pending)} ref(s)")

    return TaskResult(
        id=tid, layer="flatpak", name=name, status=Status.UPDATED,
        before=f"{len(pending)} pending", after="current",
        requires_sudo=is_sys, notes=notes,
    )


def task_flatpak_system(ctx: RunContext) -> TaskResult:
    return _flatpak_scope(ctx, "system")


def task_flatpak_user(ctx: RunContext) -> TaskResult:
    return _flatpak_scope(ctx, "user")


# ---------------------------------------------------------------------------
# LAYER 5: GNOME Shell Extensions (extensions.gnome.org)
# ---------------------------------------------------------------------------

def task_gnome_extensions(ctx: RunContext) -> TaskResult:
    ext_dir = ctx.hp.gnome_extensions
    if not ext_dir.is_dir() or not shutil.which("gnome-shell") or not shutil.which("gnome-extensions"):
        return TaskResult(
            id="gnome-extensions", layer="desktop", name="GNOME Shell extensions (EGO)",
            status=Status.SKIPPED, notes=["GNOME Shell or user extensions directory not present"],
        )
    gs = ctx.run(["gnome-shell", "--version"], timeout=10.0)
    m = re.search(r"(\d+(?:\.\d+)?)", gs.stdout)
    shell_ver = m.group(1) if m else "51"
    shell_major = shell_ver.split(".")[0]

    checked = 0
    upgradable: list[tuple[str, int, int, str]] = []
    for entry in sorted(ext_dir.iterdir()):
        meta_path = entry / "metadata.json"
        if not entry.is_dir() or not meta_path.is_file():
            continue
        if entry.name == "ai-tracker@danielmapar":
            continue
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except Exception:
            continue
        local_v = meta.get("version")
        if not isinstance(local_v, int):
            continue
        checked += 1
        uuid = str(meta.get("uuid") or entry.name)
        q = urllib.parse.urlencode({"uuid": uuid, "shell_version": shell_ver})
        try:
            info = http_get_json(f"{EGO_INFO_URL}?{q}", timeout=20.0)
        except Exception:
            continue
        remote_v = info.get("version")
        dl_url = info.get("download_url")
        svm = info.get("shell_version_map") or {}
        if (
            isinstance(remote_v, int)
            and remote_v > local_v
            and isinstance(dl_url, str)
            and dl_url.startswith("/")
            and (not svm or shell_major in svm or shell_ver in svm)
        ):
            upgradable.append((uuid, local_v, remote_v, f"https://extensions.gnome.org{dl_url}"))

    if not upgradable:
        return TaskResult(
            id="gnome-extensions", layer="desktop", name="GNOME Shell extensions (EGO)",
            status=Status.UP_TO_DATE, before=f"{checked} ext(s)", after=f"{checked} ext(s)",
            notes=[f"All {checked} EGO extension(s) match GNOME Shell {shell_ver}"],
        )

    if ctx.dry_run:
        return TaskResult(
            id="gnome-extensions", layer="desktop", name="GNOME Shell extensions (EGO)",
            status=Status.AVAILABLE, before=f"{checked} ext(s)", after=f"{len(upgradable)} update(s)",
            notes=[f"{u}: v{a} -> v{b}" for u, a, b, _ in upgradable],
        )

    updated_notes: list[str] = []
    with tempfile.TemporaryDirectory(prefix="upd-ego-") as tmp:
        for uuid, old_v, new_v, url in upgradable:
            zpath = Path(tmp) / f"{uuid}.zip"
            download_verified(url, zpath, timeout=60.0)
            with zipfile.ZipFile(zpath) as zf:
                zmeta = json.loads(zf.read("metadata.json").decode("utf-8"))
                if zmeta.get("uuid") != uuid:
                    raise RuntimeError(f"Extension ZIP UUID mismatch for {uuid}")
            ins = ctx.run(["gnome-extensions", "install", "--force", str(zpath)], timeout=60.0)
            if ins.returncode != 0:
                raise RuntimeError(f"gnome-extensions install {uuid} failed: {ins.stderr.strip()}")
            updated_notes.append(f"{uuid}: v{old_v} -> v{new_v}")

    ctx.add_notice("GNOME Shell extension(s) updated — log out and back in to reload JS modules.")
    return TaskResult(
        id="gnome-extensions", layer="desktop", name="GNOME Shell extensions (EGO)",
        status=Status.UPDATED, before=f"{len(upgradable)} outdated", after="current",
        notes=updated_notes,
    )


# ---------------------------------------------------------------------------
# LAYER 6: Language Runtimes & Formal Verifiers (Rust, Kani, Verus, Node, uv)
# ---------------------------------------------------------------------------

def task_rust_toolchain(ctx: RunContext) -> TaskResult:
    if not shutil.which("rustup", path=ctx.env["PATH"]):
        return TaskResult(id="rustup", layer="runtimes", name="Rustup & toolchains", status=Status.SKIPPED, notes=["rustup not found"])
    chk = ctx.run(["rustup", "check"], timeout=60.0)
    lines = [l.strip() for l in chk.stdout.splitlines() if l.strip()]
    has_update = any("update available" in l.lower() for l in lines)
    cur = next((l for l in lines if l.startswith("stable-")), "installed")
    if not has_update:
        return TaskResult(
            id="rustup", layer="runtimes", name="Rustup & toolchains",
            status=Status.UP_TO_DATE, before=cur, after=cur, notes=["rustup & stable up to date"],
        )
    if ctx.dry_run:
        return TaskResult(
            id="rustup", layer="runtimes", name="Rustup & toolchains",
            status=Status.AVAILABLE, before=cur, after="update available", notes=lines[:4],
        )
    ctx.run(["rustup", "self", "update"], timeout=300.0)
    up = ctx.run(["rustup", "update"], timeout=600.0)
    if up.returncode != 0:
        return TaskResult(
            id="rustup", layer="runtimes", name="Rustup & toolchains",
            status=Status.FAILED, before=cur, after=cur, error=up.stderr.strip()[:200],
        )
    after_chk = ctx.run(["rustup", "check"], timeout=60.0)
    after = next((l.strip() for l in after_chk.stdout.splitlines() if l.strip().startswith("stable-")), "updated")
    return TaskResult(id="rustup", layer="runtimes", name="Rustup & toolchains", status=Status.UPDATED, before=cur, after=after)


def task_cargo_deny(ctx: RunContext) -> TaskResult:
    if not shutil.which("cargo-deny", path=ctx.env["PATH"]):
        return TaskResult(id="cargo-deny", layer="runtimes", name="cargo-deny", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run(["cargo-deny", "--version"], timeout=15.0)
    m = re.search(r"(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    latest = github_latest_tag("EmbarkStudios", "cargo-deny").lstrip("v")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="cargo-deny", layer="runtimes", name="cargo-deny", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="cargo-deny", layer="runtimes", name="cargo-deny", status=Status.AVAILABLE, before=installed, after=latest)
    up = ctx.run(["cargo", "install", "--locked", "cargo-deny"], timeout=900.0)
    if up.returncode != 0:
        return TaskResult(id="cargo-deny", layer="runtimes", name="cargo-deny", status=Status.FAILED, before=installed, after=installed, error=up.stderr.strip()[:200])
    return TaskResult(id="cargo-deny", layer="runtimes", name="cargo-deny", status=Status.UPDATED, before=installed, after=latest)


def task_kani(ctx: RunContext) -> TaskResult:
    if not shutil.which("kani", path=ctx.env["PATH"]):
        return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run(["kani", "--version"], timeout=15.0)
    m = re.search(r"(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    latest = github_latest_tag("model-checking", "kani").removeprefix("kani-").lstrip("v")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.AVAILABLE, before=installed, after=latest)
    up = ctx.run(["cargo", "install", "--locked", "kani-verifier"], timeout=900.0)
    if up.returncode != 0:
        return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.FAILED, before=installed, after=installed, error=up.stderr.strip()[:200])
    setup = ctx.run(["cargo", "kani", "setup"], timeout=600.0)
    if setup.returncode != 0:
        return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.FAILED, before=installed, after=latest, error=f"cargo kani setup failed: {setup.stderr.strip()[:200]}")
    return TaskResult(id="kani", layer="runtimes", name="Kani Rust Verifier", status=Status.UPDATED, before=installed, after=latest)


def task_verus(ctx: RunContext) -> TaskResult:
    verus_dir = ctx.hp.verus_extract / "verus-x86-linux"
    vjson = verus_dir / "version.json"
    if not vjson.is_file():
        return TaskResult(id="verus", layer="runtimes", name="Verus verifier", status=Status.SKIPPED, notes=["not installed"])
    installed = str(json.loads(vjson.read_text(encoding="utf-8")).get("verus", {}).get("version", "unknown"))
    latest_tag = github_latest_tag("verus-lang", "verus")
    latest = latest_tag.removeprefix("release/")
    if installed == latest:
        return TaskResult(id="verus", layer="runtimes", name="Verus verifier", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="verus", layer="runtimes", name="Verus verifier", status=Status.AVAILABLE, before=installed, after=latest)

    asset_name = f"verus-{latest}-x86-linux.zip"
    zip_url = f"https://github.com/verus-lang/verus/releases/download/{latest_tag}/{asset_name}"
    sha256 = github_release_asset_sha256("verus-lang", "verus", latest_tag, asset_name)
    tag = _tmp_tag()
    staged_parent = ctx.hp.verus_extract / f".upd-verus.stage.{tag}"
    staged_target = ctx.hp.verus_extract / f".upd-verus-x86-linux.new.{tag}"
    with tempfile.TemporaryDirectory(prefix="upd-verus-") as tmp:
        zpath = Path(tmp) / asset_name
        download_verified(zip_url, zpath, sha256_hex=sha256, timeout=300.0)
        staged_parent.mkdir(parents=True, exist_ok=True)
        try:
            with zipfile.ZipFile(zpath) as zf:
                zf.extractall(staged_parent)
            extracted = staged_parent / "verus-x86-linux"
            if not (extracted / "verus").is_file():
                raise RuntimeError("Extracted Verus archive missing verus binary")
            new_meta = json.loads((extracted / "version.json").read_text(encoding="utf-8"))
            req_tc = str(new_meta.get("verus", {}).get("toolchain", "")).split(" ")[0].strip()
            if req_tc and shutil.which("rustup", path=ctx.env["PATH"]):
                tc_list = ctx.run(["rustup", "toolchain", "list"], timeout=30.0).stdout
                if req_tc not in tc_list:
                    ctx.run(["rustup", "toolchain", "install", req_tc, "--profile", "minimal"], timeout=600.0)
            os.rename(extracted, staged_target)
            atomic_swap_dir(
                staged_target,
                verus_dir,
                verify_fn=lambda d: _assert_exec(d / "verus", ["--version"], ctx),
            )
            atomic_symlink(verus_dir / "verus", ctx.hp.local_bin / "verus")
        finally:
            _cleanup_owned_staging_dir(staged_parent)
            _cleanup_owned_staging_dir(staged_target)
    return TaskResult(id="verus", layer="runtimes", name="Verus verifier", status=Status.UPDATED, before=installed, after=latest)


def _assert_exec(binary: Path, argv_tail: list[str], ctx: RunContext) -> None:
    if not binary.is_file():
        raise RuntimeError(f"Expected binary missing: {binary}")
    os.chmod(binary, os.stat(binary).st_mode | 0o111)
    p = ctx.run([str(binary)] + argv_tail, timeout=30.0)
    if p.returncode != 0:
        raise RuntimeError(f"Verification failed for {binary}: {p.stderr.strip()[:160]}")


def _detect_node_major_pin(ctx: RunContext) -> int:
    if ctx.args.node_major is not None:
        return int(ctx.args.node_major)
    counts: dict[int, int] = {}
    if ctx.hp.sigtunnel.is_dir():
        for tv in ctx.hp.sigtunnel.glob("*/.tool-versions"):
            try:
                for line in tv.read_text(encoding="utf-8", errors="replace").splitlines():
                    m = re.match(r"^\s*nodejs\s+(\d+)\.", line)
                    if m:
                        maj = int(m.group(1))
                        counts[maj] = counts.get(maj, 0) + 1
            except OSError:
                continue
    if counts:
        return max(counts.items(), key=lambda kv: (kv[1], kv[0]))[0]
    return 24


def task_node_and_npm(ctx: RunContext) -> TaskResult:
    node_bin = ctx.hp.local_bin / "node"
    if not node_bin.exists():
        return TaskResult(id="nodejs", layer="runtimes", name="Node.js LTS & global npm", status=Status.SKIPPED, notes=["~/.local/bin/node not found"])
    cur_p = ctx.run([str(node_bin), "-v"], timeout=15.0)
    installed = cur_p.stdout.strip()
    major = _detect_node_major_pin(ctx)

    index = http_get_json(NODE_INDEX_URL, timeout=20.0)
    cand = next(
        (x for x in index if str(x.get("version", "")).startswith(f"v{major}.") and "linux-x64" in (x.get("files") or [])),
        None,
    )
    if not cand:
        return TaskResult(
            id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
            status=Status.FAILED, before=installed, after=installed,
            error=f"No linux-x64 Node v{major}.x release found in nodejs.org index",
        )
    latest_node = str(cand["version"])
    node_needs_update = ver_cmp(installed, latest_node) < 0

    npm_bin = ctx.hp.local_bin / "npm"
    outdated_pkgs: dict[str, Any] = {}
    if npm_bin.exists():
        out_p = ctx.run([str(npm_bin), "outdated", "-g", "--json"], timeout=60.0)
        if out_p.stdout.strip():
            try:
                parsed = json.loads(out_p.stdout)
                if isinstance(parsed, dict):
                    if "error" in parsed:
                        err_msg = str((parsed["error"] or {}).get("summary") or parsed["error"])[:180]
                        return TaskResult(
                            id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
                            status=Status.FAILED, before=installed, after=installed,
                            error=f"npm outdated -g failed: {err_msg}",
                        )
                    outdated_pkgs = parsed
            except json.JSONDecodeError:
                if out_p.returncode not in (0, 1):
                    return TaskResult(
                        id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
                        status=Status.FAILED, before=installed, after=installed,
                        error=f"npm outdated -g failed (rc={out_p.returncode})",
                    )

    if not node_needs_update and not outdated_pkgs:
        return TaskResult(
            id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
            status=Status.UP_TO_DATE, before=installed, after=installed,
            notes=[f"Pinned to Node {major}.x LTS (.tool-versions); 0 outdated global npm pkgs"],
        )

    if ctx.dry_run:
        notes = []
        if node_needs_update:
            notes.append(f"Would upgrade Node {installed} -> {latest_node} (v{major}.x pin)")
        if outdated_pkgs:
            notes.append("Would update global npm: " + ", ".join(sorted(outdated_pkgs.keys())))
        return TaskResult(
            id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
            status=Status.AVAILABLE, before=installed,
            after=latest_node if node_needs_update else f"{installed} (+{len(outdated_pkgs)} npm)",
            notes=notes,
        )

    notes: list[str] = []
    if node_needs_update:
        existing_globals: list[str] = []
        if npm_bin.exists():
            gl = ctx.run([str(npm_bin), "list", "-g", "--depth=0", "--json"], timeout=30.0)
            if gl.stdout.strip():
                try:
                    deps = json.loads(gl.stdout).get("dependencies") or {}
                    existing_globals = [k for k in deps.keys() if k not in ("npm", "corepack")]
                except Exception:
                    pass
        old_prefix = node_bin.resolve().parent.parent
        tar_name = f"node-{latest_node}-linux-x64.tar.xz"
        sums_text = http_get_text(f"https://nodejs.org/dist/{latest_node}/SHASUMS256.txt", timeout=20.0)
        sha256_hex: str | None = None
        for line in sums_text.splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1] == tar_name:
                sha256_hex = parts[0]
                break
        if not sha256_hex:
            raise RuntimeError(f"Could not find SHA-256 for {tar_name} in SHASUMS256.txt")

        tag = _tmp_tag()
        stage = ctx.hp.nodejs_share / f".upd-node.stage.{tag}"
        staged_target = ctx.hp.nodejs_share / f".upd-node-{latest_node}.new.{tag}"
        final_dir = ctx.hp.nodejs_share / f"node-{latest_node}-linux-x64"
        with tempfile.TemporaryDirectory(prefix="upd-node-") as tmp:
            tpath = Path(tmp) / tar_name
            download_verified(
                f"https://nodejs.org/dist/{latest_node}/{tar_name}",
                tpath, sha256_hex=sha256_hex, require_hash=True, timeout=300.0,
            )
            ctx.hp.nodejs_share.mkdir(parents=True, exist_ok=True)
            stage.mkdir()
            try:
                with tarfile.open(tpath, "r:xz") as tf:
                    tf.extractall(stage, filter="data")
                extracted = stage / f"node-{latest_node}-linux-x64"
                os.rename(extracted, staged_target)
                atomic_swap_dir(
                    staged_target,
                    final_dir,
                    verify_fn=lambda d: _assert_exec(d / "bin" / "node", ["-v"], ctx),
                )
            finally:
                _cleanup_owned_staging_dir(stage)
                _cleanup_owned_staging_dir(staged_target)

            # Reinstall global packages using the NEW Node binary first on PATH
            new_env = ctx.env.copy()
            new_env["PATH"] = f"{final_dir / 'bin'}:{new_env.get('PATH', '')}"
            new_npm = final_dir / "bin" / "npm"
            for pkg in existing_globals:
                ins = ctx.run([str(new_npm), "install", "-g", f"{pkg}@latest"], env_override=new_env, timeout=300.0)
                if ins.returncode != 0:
                    raise RuntimeError(f"Reinstalling global npm {pkg} failed: {ins.stderr.strip()[:160]}")

            for entry in ctx.hp.local_bin.iterdir():
                if entry.is_symlink():
                    try:
                        if entry.resolve().is_relative_to(old_prefix):
                            cand_bin = final_dir / "bin" / entry.name
                            if cand_bin.exists():
                                atomic_symlink(cand_bin, entry)
                    except OSError:
                        pass
            for base_cmd in ("node", "npm", "npx"):
                atomic_symlink(final_dir / "bin" / base_cmd, ctx.hp.local_bin / base_cmd)
            if (final_dir / "bin" / "gemini").exists():
                atomic_symlink(final_dir / "bin" / "gemini", ctx.hp.local_bin / "gemini")
            _assert_exec(ctx.hp.local_bin / "node", ["-v"], ctx)
            notes.append(f"Node upgraded {installed} -> {latest_node}")
            if old_prefix != final_dir and old_prefix.is_relative_to(ctx.hp.nodejs_share):
                ctx.cleaner.safe_delete(old_prefix, [ctx.hp.nodejs_share])
                notes.append(f"Removed superseded {old_prefix.name}")
        after_str = latest_node
    else:
        updated_names: list[str] = []
        for pkg in sorted(outdated_pkgs.keys()):
            r = ctx.run([str(npm_bin), "install", "-g", f"{pkg}@latest"], timeout=300.0)
            if r.returncode != 0:
                return TaskResult(
                    id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
                    status=Status.FAILED, before=installed, after=installed,
                    error=f"npm install -g {pkg}@latest failed: {r.stderr.strip()[:160]}",
                )
            updated_names.append(pkg)
            notes.append(f"Updated npm global {pkg}")
        after_str = f"{installed} (+{', '.join(updated_names)})"

    return TaskResult(
        id="nodejs", layer="runtimes", name="Node.js LTS & global npm",
        status=Status.UPDATED, before=installed, after=after_str, notes=notes,
    )


def task_uv_and_python(ctx: RunContext) -> TaskResult:
    uv_bin = discover_uv_bin(ctx.hp)
    if not uv_bin:
        return TaskResult(id="uv-python", layer="runtimes", name="uv & managed Python", status=Status.SKIPPED, notes=["uv binary not found"])
    cur_uv = ctx.run([str(uv_bin), "--version"], timeout=15.0).stdout.strip()
    managed_links: list[tuple[str, Path]] = []
    if ctx.hp.uv_python.is_dir():
        for item in sorted(ctx.hp.uv_python.iterdir()):
            m = re.match(r"^cpython-(3\.\d+)-", item.name)
            if m and item.is_symlink():
                managed_links.append((m.group(1), item))

    if ctx.dry_run:
        dry_self = ctx.run([str(uv_bin), "self", "update", "--dry-run"], timeout=30.0)
        needs_uv = "would update" in (dry_self.stdout + dry_self.stderr).lower()
        py_avail: list[str] = []
        plist = ctx.run([str(uv_bin), "python", "list", "--managed-python"], timeout=30.0)
        if plist.returncode == 0:
            for minor, sym in managed_links:
                try:
                    cur_name = sym.resolve(strict=True).name
                except OSError:
                    continue
                m_cur = re.search(rf"cpython-({re.escape(minor)}\.\d+)-", cur_name)
                if not m_cur:
                    continue
                cur_v = m_cur.group(1)
                found_vers = re.findall(rf"cpython-({re.escape(minor)}\.\d+)-", plist.stdout)
                if found_vers:
                    best_v = max(found_vers, key=parse_version_tuple)
                    if ver_cmp(cur_v, best_v) < 0:
                        py_avail.append(f"Python {cur_v} -> {best_v}")
        needs_any = needs_uv or bool(py_avail)
        notes = [f"Managed minors: {', '.join(m for m, _ in managed_links) or 'none'}"] + py_avail
        return TaskResult(
            id="uv-python", layer="runtimes", name="uv & managed Python",
            status=Status.AVAILABLE if needs_any else Status.UP_TO_DATE,
            before=cur_uv, after="update available" if needs_any else cur_uv,
            notes=notes,
        )

    notes: list[str] = []
    errors: list[str] = []
    changed = False
    su = ctx.run([str(uv_bin), "self", "update"], timeout=180.0)
    after_uv = ctx.run([str(uv_bin), "--version"], timeout=15.0).stdout.strip()
    if after_uv != cur_uv:
        changed = True
        notes.append(f"uv {cur_uv} -> {after_uv}")
    elif su.returncode != 0:
        notes.append(f"uv self update note: {su.stderr.strip()[:120]}")

    for minor, sym in managed_links:
        before_py = sym.resolve().name if sym.exists() else "missing"
        up = ctx.run([str(uv_bin), "python", "upgrade", minor], timeout=300.0)
        if up.returncode != 0:
            errors.append(f"uv python upgrade {minor}: {up.stderr.strip()[:120]}")
            continue
        after_py = sym.resolve().name if sym.exists() else before_py
        if after_py != before_py:
            changed = True
            notes.append(f"Python {minor}: {before_py} -> {after_py}")

    if errors:
        return TaskResult(
            id="uv-python", layer="runtimes", name="uv & managed Python",
            status=Status.FAILED, before=cur_uv, after=after_uv,
            notes=notes, error="; ".join(errors),
        )
    return TaskResult(
        id="uv-python", layer="runtimes", name="uv & managed Python",
        status=Status.UPDATED if changed else Status.UP_TO_DATE,
        before=cur_uv, after=after_uv,
        notes=notes or [f"Managed Pythons ({', '.join(m for m, _ in managed_links)}) up to date"],
    )


# ---------------------------------------------------------------------------
# LAYER 7: Cloud & Dev CLIs (aws, gcloud, gh, android-sdk)
# ---------------------------------------------------------------------------

def task_aws_cli(ctx: RunContext) -> TaskResult:
    aws_bin = ctx.hp.local_bin / "aws"
    if not aws_bin.exists():
        return TaskResult(id="aws-cli", layer="clis", name="AWS CLI v2", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(aws_bin), "--version"], timeout=15.0)
    m = re.search(r"aws-cli/(\d+\.\d+\.\d+)", cur_p.stdout + cur_p.stderr)
    installed = m.group(1) if m else "unknown"

    # Zero-API-quota latest AWS CLI v2 lookup via raw CHANGELOG.rst (fallback: git ls-remote)
    latest = ""
    try:
        cl_text = http_get_text("https://raw.githubusercontent.com/aws/aws-cli/v2/CHANGELOG.rst", timeout=20.0)
        m_v2 = re.search(r"^(2\.\d+\.\d+)\s*$", cl_text, re.MULTILINE)
        if m_v2:
            latest = m_v2.group(1)
    except Exception:
        pass
    if not latest:
        lsr = ctx.run(
            ["git", "ls-remote", "--tags", "--refs", "--sort=-v:refname", "https://github.com/aws/aws-cli.git", "2.*"],
            timeout=30.0,
        )
        if lsr.returncode == 0:
            v2_tags = [
                ln.split("refs/tags/", 1)[1].strip()
                for ln in lsr.stdout.splitlines()
                if "refs/tags/" in ln and re.fullmatch(r"2\.\d+\.\d+", ln.split("refs/tags/", 1)[1].strip())
            ]
            if v2_tags:
                latest = max(v2_tags, key=parse_version_tuple)
    if not latest:
        return TaskResult(id="aws-cli", layer="clis", name="AWS CLI v2", status=Status.FAILED, before=installed, after=installed, error="Could not determine latest AWS CLI v2 version")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="aws-cli", layer="clis", name="AWS CLI v2", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="aws-cli", layer="clis", name="AWS CLI v2", status=Status.AVAILABLE, before=installed, after=latest)

    with tempfile.TemporaryDirectory(prefix="upd-awscli-") as tmp:
        zpath = Path(tmp) / "awscliv2.zip"
        download_verified(AWS_CLI_ZIP_URL, zpath, timeout=300.0)
        with zipfile.ZipFile(zpath) as zf:
            zf.extractall(tmp)
        installer = Path(tmp) / "aws" / "install"
        os.chmod(installer, 0o755)
        res = ctx.run(
            [str(installer), "--install-dir", str(ctx.hp.local_share / "aws-cli"), "--bin-dir", str(ctx.hp.local_bin), "--update"],
            timeout=300.0,
        )
        if res.returncode != 0:
            raise RuntimeError(f"aws install failed: {res.stderr.strip()[:200]}")
    return TaskResult(id="aws-cli", layer="clis", name="AWS CLI v2", status=Status.UPDATED, before=installed, after=latest)


def task_gcloud(ctx: RunContext) -> TaskResult:
    gc_bin = ctx.hp.local_bin / "gcloud"
    if not gc_bin.exists():
        return TaskResult(id="gcloud", layer="clis", name="Google Cloud SDK", status=Status.SKIPPED, notes=["not installed"])
    ver_p = ctx.run([str(gc_bin), "version"], timeout=20.0)
    m = re.search(r"Google Cloud SDK\s+(\S+)", ver_p.stdout)
    installed = m.group(1) if m else "unknown"

    chk = ctx.run([str(gc_bin), "components", "list", "--format=json"], timeout=60.0)
    updates: list[str] = []
    if chk.returncode == 0 and chk.stdout.strip():
        try:
            comps = json.loads(chk.stdout)
            for c in comps:
                if str((c.get("state") or {}).get("name", "")) == "Update Available":
                    updates.append(str(c.get("id", "?")))
        except json.JSONDecodeError:
            pass
    if not updates:
        return TaskResult(id="gcloud", layer="clis", name="Google Cloud SDK", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="gcloud", layer="clis", name="Google Cloud SDK", status=Status.AVAILABLE, before=installed, after=f"{len(updates)} component(s)", notes=updates[:6])

    up = ctx.run([str(gc_bin), "components", "update", "--quiet"], timeout=600.0)
    if up.returncode != 0:
        return TaskResult(id="gcloud", layer="clis", name="Google Cloud SDK", status=Status.FAILED, before=installed, after=installed, error=up.stderr.strip()[:200])
    after_p = ctx.run([str(gc_bin), "version"], timeout=20.0)
    m2 = re.search(r"Google Cloud SDK\s+(\S+)", after_p.stdout)
    after = m2.group(1) if m2 else "updated"
    return TaskResult(id="gcloud", layer="clis", name="Google Cloud SDK", status=Status.UPDATED, before=installed, after=after, notes=[f"Updated {len(updates)} component(s)"])


def task_gh_cli(ctx: RunContext) -> TaskResult:
    gh_bin = ctx.hp.local_bin / "gh"
    if not gh_bin.exists():
        return TaskResult(id="gh", layer="clis", name="GitHub CLI (gh)", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(gh_bin), "--version"], timeout=15.0)
    m = re.search(r"gh version\s+(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    latest = github_latest_tag("cli", "cli").lstrip("v")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="gh", layer="clis", name="GitHub CLI (gh)", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="gh", layer="clis", name="GitHub CLI (gh)", status=Status.AVAILABLE, before=installed, after=latest)

    tar_name = f"gh_{latest}_linux_amd64.tar.gz"
    sums_text = http_get_text(f"https://github.com/cli/cli/releases/download/v{latest}/gh_{latest}_checksums.txt", timeout=20.0)
    sha256_hex: str | None = None
    for line in sums_text.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1] == tar_name:
            sha256_hex = parts[0]
            break
    if not sha256_hex:
        raise RuntimeError(f"Checksum for {tar_name} missing in gh checksums.txt")

    with tempfile.TemporaryDirectory(prefix="upd-gh-") as tmp:
        tpath = Path(tmp) / tar_name
        download_verified(
            f"https://github.com/cli/cli/releases/download/v{latest}/{tar_name}",
            tpath, sha256_hex=sha256_hex, require_hash=True, timeout=180.0,
        )
        with tarfile.open(tpath, "r:gz") as tf:
            tf.extractall(tmp, filter="data")
        extracted_bin = Path(tmp) / f"gh_{latest}_linux_amd64" / "bin" / "gh"
        atomic_replace_file(extracted_bin, gh_bin, mode=0o755)
        _assert_exec(gh_bin, ["--version"], ctx)
    return TaskResult(id="gh", layer="clis", name="GitHub CLI (gh)", status=Status.UPDATED, before=installed, after=latest)


def _parse_android_sdk_updates(output: str) -> tuple[list[str], bool]:
    """Parse installed vs available SDK package versions and CLI update banners."""
    installed: dict[str, str] = {}
    available: dict[str, str] = {}
    updates: list[str] = []
    section = ""
    for raw in output.splitlines():
        line = raw.strip()
        low = line.lower()
        if low.startswith("installed packages:"):
            section = "installed"
            continue
        if low.startswith("available updates:"):
            section = "updates"
            continue
        if low.startswith("available packages:"):
            section = "available"
            continue
        if not line or line.startswith("---") or line.startswith("Path"):
            continue
        if section == "updates":
            if "|" in line or " -> " in line or len(line.split()) >= 2:
                updates.append(line)
        elif section in ("installed", "available"):
            # Handle both pipe-delimited (`sdkmanager --list`) and whitespace columns (`android sdk list`)
            if "|" in line:
                parts = [p.strip() for p in line.split("|")]
                if len(parts) >= 2:
                    (installed if section == "installed" else available)[parts[0]] = parts[1]
            else:
                # Arrow update format: `emulator  37.2.12  ->  37.3.10  Android Emulator`
                m_arr = re.match(r"^(\S+)\s+(\S+)\s+->\s+(\S+)", line)
                if m_arr and section == "installed":
                    updates.append(f"{m_arr.group(1)}: {m_arr.group(2)} -> {m_arr.group(3)}")
                    continue
                parts = line.split()
                if len(parts) >= 2 and re.match(r"^[\d.]+", parts[1]):
                    (installed if section == "installed" else available)[parts[0]] = parts[1]

    for pkg, cur_v in installed.items():
        avail_v = available.get(pkg)
        if avail_v and ver_cmp(cur_v, avail_v) < 0:
            entry = f"{pkg}: {cur_v} -> {avail_v}"
            if entry not in updates:
                updates.append(entry)

    cli_update = "new version of android cli is available" in output.lower()
    return updates, cli_update


def task_android_sdk(ctx: RunContext) -> TaskResult:
    cmd_bin = discover_android_cmdline_bin(ctx.hp)
    if not cmd_bin:
        return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.SKIPPED, notes=["Android SDK cmdline-tools not found"])
    android_cli = cmd_bin / "android"
    sdkmgr = cmd_bin / "sdkmanager"
    if not android_cli.is_file() and not sdkmgr.is_file():
        return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.SKIPPED, notes=["No android/sdkmanager binary found"])

    if android_cli.is_file():
        chk = ctx.run([str(android_cli), f"--sdk={ctx.hp.android_sdk}", "sdk", "list"], timeout=90.0)
    else:
        chk = ctx.run([str(sdkmgr), f"--sdk_root={ctx.hp.android_sdk}", "--list"], timeout=90.0)
    if chk.returncode != 0:
        return TaskResult(
            id="android-sdk", layer="clis", name="Android SDK & CLI",
            status=Status.FAILED, error=f"Android SDK list failed (rc={chk.returncode}): {chk.stderr.strip()[:180]}",
        )

    out = chk.stdout + "\n" + chk.stderr
    pkg_updates, cli_update = _parse_android_sdk_updates(out)
    if not pkg_updates and not cli_update:
        return TaskResult(
            id="android-sdk", layer="clis", name="Android SDK & CLI",
            status=Status.UP_TO_DATE, before="current", after="current",
            notes=["All installed Android SDK packages & CLI current"],
        )
    if ctx.dry_run:
        notes = pkg_updates[:5]
        if cli_update:
            notes.append("New Android CLI version available")
        return TaskResult(
            id="android-sdk", layer="clis", name="Android SDK & CLI",
            status=Status.AVAILABLE, before="older", after=f"{len(pkg_updates) + int(cli_update)} update(s)",
            notes=notes,
        )

    notes: list[str] = []
    if android_cli.is_file():
        r_cli = ctx.run([str(android_cli), f"--sdk={ctx.hp.android_sdk}", "update"], timeout=300.0)
        if r_cli.returncode != 0:
            return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.FAILED, error=f"android update failed: {r_cli.stderr.strip()[:180]}")
        if "successfully updated" in (r_cli.stdout + r_cli.stderr).lower():
            notes.append("Updated Android CLI")
        r_sdk = ctx.run([str(android_cli), f"--sdk={ctx.hp.android_sdk}", "sdk", "update", "--no-downgrade"], stdin_text="y\n" * 20, timeout=900.0)
        if r_sdk.returncode != 0:
            return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.FAILED, error=f"android sdk update failed: {r_sdk.stderr.strip()[:180]}")
        notes.append(f"Updated {len(pkg_updates)} SDK package(s) via android CLI")
    else:
        r_sdk = ctx.run([str(sdkmgr), f"--sdk_root={ctx.hp.android_sdk}", "--update"], stdin_text="y\n" * 20, timeout=900.0)
        if r_sdk.returncode != 0:
            return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.FAILED, error=r_sdk.stderr.strip()[:180])
        notes.append(f"Updated {len(pkg_updates)} SDK package(s) via sdkmanager")

    return TaskResult(id="android-sdk", layer="clis", name="Android SDK & CLI", status=Status.UPDATED, before="older", after="current", notes=notes)


# ---------------------------------------------------------------------------
# LAYER 8: AI CLIs & Tools
# ---------------------------------------------------------------------------

def _cli_self_update(
    ctx: RunContext,
    *,
    tid: str,
    name: str,
    binary: Path,
    ver_args: list[str],
    upd_args: list[str],
    service_name: str | None = None,
) -> TaskResult:
    if not binary.exists():
        return TaskResult(id=tid, layer="ai-tools", name=name, status=Status.SKIPPED, notes=[f"{binary} not found"])
    before = ctx.run([str(binary)] + ver_args, timeout=15.0).stdout.strip().splitlines()
    before_s = before[0] if before else "unknown"
    if ctx.dry_run:
        return TaskResult(
            id=tid, layer="ai-tools", name=name, status=Status.SKIPPED,
            before=before_s, after=before_s, notes=[f"Dry-run: native updater `{binary.name} {' '.join(upd_args)}` skipped"],
        )
    up = ctx.run([str(binary)] + upd_args, timeout=180.0)
    after_lines = ctx.run([str(binary)] + ver_args, timeout=15.0).stdout.strip().splitlines()
    after_s = after_lines[0] if after_lines else before_s
    if up.returncode != 0 and after_s == before_s:
        return TaskResult(
            id=tid, layer="ai-tools", name=name, status=Status.FAILED,
            before=before_s, after=after_s, error=(up.stderr or up.stdout).strip()[:200],
        )
    changed = after_s != before_s
    notes: list[str] = []
    if changed and service_name:
        act = ctx.run(["systemctl", "--user", "is-active", "--quiet", service_name], timeout=10.0)
        if act.returncode == 0:
            if ctx.args.restart_services:
                ctx.run(["systemctl", "--user", "restart", service_name], timeout=30.0)
                notes.append(f"Restarted {service_name}")
            else:
                ctx.add_service_restart(f"{service_name} (user)")
                notes.append(f"{service_name} active — pass --restart-services or restart manually")
    return TaskResult(
        id=tid, layer="ai-tools", name=name,
        status=Status.UPDATED if changed else Status.UP_TO_DATE,
        before=before_s, after=after_s, notes=notes,
    )


def task_claude_cli(ctx: RunContext) -> TaskResult:
    return _cli_self_update(
        ctx, tid="claude", name="Claude Code CLI",
        binary=ctx.hp.local_bin / "claude", ver_args=["--version"], upd_args=["update"],
        service_name="claude-remote-control.service",
    )


def task_codex_cli(ctx: RunContext) -> TaskResult:
    return _cli_self_update(
        ctx, tid="codex", name="Codex CLI",
        binary=ctx.hp.local_bin / "codex", ver_args=["--version"], upd_args=["update"],
    )


def task_agy_cli(ctx: RunContext) -> TaskResult:
    return _cli_self_update(
        ctx, tid="agy", name="Antigravity CLI (agy)",
        binary=ctx.hp.local_bin / "agy", ver_args=["--version"], upd_args=["update"],
        service_name="antigravity-cli-daemon.service",
    )


def task_antigravity_desktop(ctx: RunContext) -> TaskResult:
    opt_dir = ctx.hp.antigravity_opt
    asar = opt_dir / "resources" / "app.asar"
    if not asar.is_file():
        return TaskResult(id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE", status=Status.SKIPPED, notes=["not installed"])
    installed = read_asar_package_version(asar) or "unknown"
    manifest = parse_simple_yaml_manifest(http_get_text(ANTIGRAVITY_MANIFEST_URL, timeout=20.0))
    latest = str(manifest.get("version", ""))
    if not latest:
        return TaskResult(id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE", status=Status.FAILED, before=installed, after=installed, error="Could not parse Antigravity manifest")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE", status=Status.AVAILABLE, before=installed, after=latest)

    if is_process_running("/Antigravity/antigravity") and not ctx.args.force_gui_replace:
        ctx.add_notice(f"Antigravity Desktop IDE {installed} -> {latest} deferred because GUI is running (close it or pass --force-gui-replace).")
        return TaskResult(
            id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE",
            status=Status.DEFERRED, before=installed, after=latest,
            notes=["GUI process is currently running"],
        )

    deb_entry = next((f for f in manifest.get("files", []) if str(f.get("url", "")).endswith(".deb")), None)
    if not deb_entry:
        raise RuntimeError("No .deb entry in Antigravity manifest")
    base_url = ANTIGRAVITY_MANIFEST_URL.rsplit("/", 1)[0]
    deb_url = deb_entry["url"] if deb_entry["url"].startswith("https://") else f"{base_url}/{deb_entry['url']}"
    staged = opt_dir.parent / f".upd-Antigravity.new.{_tmp_tag()}"

    with tempfile.TemporaryDirectory(prefix="upd-antigravity-") as tmp_s:
        tmp = Path(tmp_s)
        deb_path = tmp / "Antigravity.deb"
        download_verified(
            deb_url, deb_path,
            sha512_b64=deb_entry.get("sha512"),
            expected_size=int(deb_entry["size"]) if str(deb_entry.get("size", "")).isdigit() else None,
            require_hash=True,
            timeout=300.0,
        )
        ar_dir = tmp / "ar"
        ar_dir.mkdir()
        if ctx.run(["ar", "x", str(deb_path)], cwd=ar_dir, timeout=120.0).returncode != 0:
            raise RuntimeError("ar x failed on Antigravity.deb")
        data_tars = sorted(ar_dir.glob("data.tar.*"))
        if not data_tars:
            raise RuntimeError("data.tar.* missing from Antigravity.deb")
        ext_dir = tmp / "ext"
        ext_dir.mkdir()
        if ctx.run(["tar", "-xf", str(data_tars[0]), "-C", str(ext_dir)], timeout=180.0).returncode != 0:
            raise RuntimeError("tar extract failed on Antigravity.deb")
        asars = list(ext_dir.rglob("resources/app.asar"))
        if not asars:
            raise RuntimeError("Extracted Antigravity.deb missing resources/app.asar")
        src_root = asars[0].parent.parent
        try:
            _cleanup_owned_staging_dir(staged)
            shutil.copytree(src_root, staged, symlinks=True)
            if (opt_dir / "icon.png").is_file() and not (staged / "icon.png").exists():
                shutil.copy2(opt_dir / "icon.png", staged / "icon.png")
            atomic_swap_dir(
                staged,
                opt_dir,
                verify_fn=lambda d: _assert_asar_ver(d / "resources" / "app.asar", latest),
            )
            atomic_symlink(opt_dir / "antigravity", ctx.hp.local_bin / "antigravity")
        finally:
            _cleanup_owned_staging_dir(staged)
    return TaskResult(id="antigravity-ide", layer="ai-tools", name="Antigravity Desktop IDE", status=Status.UPDATED, before=installed, after=latest)


def _assert_asar_ver(asar_path: Path, expected: str) -> None:
    got = read_asar_package_version(asar_path)
    if got != expected:
        raise RuntimeError(f"ASAR version check failed: got {got}, expected {expected}")


def task_ai_memory(ctx: RunContext) -> TaskResult:
    bin_path = ctx.hp.local_bin / "ai-memory"
    if not bin_path.exists():
        return TaskResult(id="ai-memory", layer="ai-tools", name="ai-memory", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(bin_path), "--version"], timeout=15.0)
    m = re.search(r"(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    latest = github_latest_tag("akitaonrails", "ai-memory").lstrip("v")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="ai-memory", layer="ai-tools", name="ai-memory", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="ai-memory", layer="ai-tools", name="ai-memory", status=Status.AVAILABLE, before=installed, after=latest)

    up = ctx.run([str(bin_path), "upgrade"], timeout=180.0)
    if up.returncode != 0:
        return TaskResult(id="ai-memory", layer="ai-tools", name="ai-memory", status=Status.FAILED, before=installed, after=installed, error=up.stderr.strip()[:200])
    notes: list[str] = []
    if ctx.run(["systemctl", "--user", "is-active", "--quiet", "ai-memory.service"], timeout=10.0).returncode == 0:
        ctx.run(["systemctl", "--user", "restart", "ai-memory.service"], timeout=30.0)
        notes.append("Restarted ai-memory.service")
    return TaskResult(id="ai-memory", layer="ai-tools", name="ai-memory", status=Status.UPDATED, before=installed, after=latest, notes=notes)


def _select_rex_linux_artifact(artifacts: list[dict[str, Any]]) -> dict[str, Any] | None:
    linux_amd64 = [
        a for a in artifacts
        if a.get("os") == "linux" and a.get("arch") == "amd64" and a.get("downloadUrl")
    ]
    for pred in (
        lambda a: str(a.get("filename", "")) == "rex-linux-amd64.tar.gz",
        lambda a: str(a.get("filename", "")).endswith(".tar.gz") and "musl" not in str(a.get("filename", "")),
        lambda a: str(a.get("filename", "")).endswith(".tar.gz"),
        lambda a: str(a.get("filename", "")).endswith(".zip") and "musl" not in str(a.get("filename", "")),
        lambda a: True,
    ):
        found = next((a for a in linux_amd64 if pred(a)), None)
        if found:
            return found
    return None


def task_rex(ctx: RunContext) -> TaskResult:
    rex_bin = ctx.hp.local_bin / "rex"
    if not rex_bin.exists():
        return TaskResult(id="rex", layer="ai-tools", name="Rex multiplexer", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(rex_bin), "version"], timeout=15.0)
    m = re.search(r"rex\s+(\S+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    rel = http_get_json(REX_RELEASE_API_URL, timeout=20.0)
    latest = str(rel.get("version", ""))
    if not latest:
        return TaskResult(id="rex", layer="ai-tools", name="Rex multiplexer", status=Status.FAILED, before=installed, after=installed, error="Empty Rex release response")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="rex", layer="ai-tools", name="Rex multiplexer", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="rex", layer="ai-tools", name="Rex multiplexer", status=Status.AVAILABLE, before=installed, after=latest)

    art = _select_rex_linux_artifact(rel.get("artifacts") or [])
    if not art:
        raise RuntimeError("No linux/amd64 artifact in Rex release API")
    fname = Path(str(art.get("filename", "rex.tar.gz"))).name
    with tempfile.TemporaryDirectory(prefix="upd-rex-") as tmp:
        tpath = Path(tmp) / fname
        download_verified(str(art["downloadUrl"]), tpath, sha256_hex=art.get("sha256"), require_hash=True, timeout=180.0)
        if fname.endswith(".zip"):
            with zipfile.ZipFile(tpath) as zf:
                zf.extractall(tmp)
        else:
            with tarfile.open(tpath, "r:*") as tf:
                tf.extractall(tmp, filter="data")
        bins = [p for p in Path(tmp).rglob("rex") if p.is_file()]
        if not bins:
            raise RuntimeError("Extracted Rex archive missing rex binary")
        atomic_replace_file(bins[0], rex_bin, mode=0o755)
        _assert_exec(rex_bin, ["version"], ctx)
    ctx.add_service_restart("rex.service (user — restart when terminal sessions can detach)")
    return TaskResult(id="rex", layer="ai-tools", name="Rex multiplexer", status=Status.UPDATED, before=installed, after=latest, notes=["Binary replaced; live rex.service untouched"])


def task_rex_rune(ctx: RunContext) -> TaskResult:
    rr_bin = ctx.hp.local_bin / "rex-rune"
    if not rr_bin.exists():
        return TaskResult(id="rex-rune", layer="ai-tools", name="Rex Rune", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(rr_bin), "--version"], timeout=15.0)
    m = re.search(r"(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    chk = ctx.run([str(rr_bin), "--check-update"], timeout=30.0)
    if chk.returncode == 0:
        return TaskResult(id="rex-rune", layer="ai-tools", name="Rex Rune", status=Status.UP_TO_DATE, before=installed, after=installed)

    meta = http_get_json(REX_RUNE_LATEST_JSON_URL, timeout=20.0)
    latest = str(meta.get("version", ""))
    if installed != "unknown" and latest and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="rex-rune", layer="ai-tools", name="Rex Rune", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="rex-rune", layer="ai-tools", name="Rex Rune", status=Status.AVAILABLE, before=installed, after=latest or "update available")

    target = (meta.get("targets") or {}).get("x86_64-linux-gnu") or {}
    arch = target.get("archive") or {}
    url = arch.get("url")
    if not url:
        raise RuntimeError("No x86_64-linux-gnu archive URL in rex-rune latest.json")
    with tempfile.TemporaryDirectory(prefix="upd-rexrune-") as tmp:
        tpath = Path(tmp) / "rex-rune.tar.gz"
        download_verified(
            str(url), tpath,
            sha256_hex=arch.get("sha256"),
            expected_size=int(arch["size"]) if str(arch.get("size", "")).isdigit() else None,
            require_hash=True,
            timeout=300.0,
        )
        with tarfile.open(tpath, "r:gz") as tf:
            tf.extractall(tmp, filter="data")
        bins = [p for p in Path(tmp).rglob("rex-rune") if p.is_file()]
        if not bins:
            raise RuntimeError("Extracted rex-rune archive missing binary")
        atomic_replace_file(bins[0], rr_bin, mode=0o755)
        _assert_exec(rr_bin, ["--version"], ctx)
        ctx.hp.rex_rune_state.mkdir(parents=True, exist_ok=True)
        receipt = {
            "schema": 1,
            "path": str(rr_bin),
            "version": latest,
            "sha256": file_sha256_hex(rr_bin),
        }
        r_tmp = ctx.hp.rex_rune_state / f".upd-install.json.{_tmp_tag()}"
        r_tmp.write_text(json.dumps(receipt) + "\n", encoding="utf-8")
        os.chmod(r_tmp, 0o600)
        os.replace(r_tmp, ctx.hp.rex_rune_state / "install.json")
    return TaskResult(id="rex-rune", layer="ai-tools", name="Rex Rune", status=Status.UPDATED, before=installed, after=latest)


# ---------------------------------------------------------------------------
# LAYER 9: Manual Desktop Apps (Signal Desktop, Postman, Kitty)
# ---------------------------------------------------------------------------

def task_signal_desktop(ctx: RunContext) -> TaskResult:
    appimage = ctx.hp.local_bin / "signal-desktop.AppImage"
    if not appimage.is_file():
        return TaskResult(id="signal", layer="apps-manual", name="Signal Desktop (AppImage)", status=Status.SKIPPED, notes=["not installed"])
    manifest = parse_simple_yaml_manifest(http_get_text(SIGNAL_FEED_URL, timeout=20.0))
    latest_ver = str(manifest.get("version", ""))
    expected_sha512 = str(manifest.get("sha512", ""))
    rel_path = str(manifest.get("path", ""))
    if not latest_ver or not expected_sha512 or not rel_path:
        raise RuntimeError("Incomplete Signal Desktop latest-linux.yml manifest")

    ver_file = ctx.hp.messaging_setup / "signal-version.txt"
    local_ver = ver_file.read_text(encoding="utf-8").strip() if ver_file.is_file() else "installed"
    local_sha512 = file_sha512_b64(appimage)
    if local_sha512 == expected_sha512:
        if not ctx.dry_run and ctx.hp.messaging_setup.is_dir():
            ver_file.write_text(latest_ver + "\n", encoding="utf-8")
        return TaskResult(
            id="signal", layer="apps-manual", name="Signal Desktop (AppImage)",
            status=Status.UP_TO_DATE, before=latest_ver, after=latest_ver,
            notes=["SHA-512 matches updates.signal.org"],
        )
    if ctx.dry_run:
        return TaskResult(
            id="signal", layer="apps-manual", name="Signal Desktop (AppImage)",
            status=Status.AVAILABLE, before=local_ver, after=latest_ver,
            notes=[f"Would download {rel_path} with SHA-512 + GPG verification"],
        )
    if is_process_running("signal-desktop") and not ctx.args.force_gui_replace:
        ctx.add_notice(f"Signal Desktop {local_ver} -> {latest_ver} deferred because GUI is running.")
        return TaskResult(id="signal", layer="apps-manual", name="Signal Desktop (AppImage)", status=Status.DEFERRED, before=local_ver, after=latest_ver, notes=["Signal Desktop is running"])

    with tempfile.TemporaryDirectory(prefix="upd-signal-") as tmp_s:
        tmp = Path(tmp_s)
        img_tmp = tmp / Path(rel_path).name
        sig_tmp = tmp / (Path(rel_path).name + ".gpg")
        file_entry = next((f for f in manifest.get("files", []) if f.get("url") == rel_path), {})
        exp_size = int(file_entry["size"]) if str(file_entry.get("size", "")).isdigit() else None
        download_verified(
            f"{SIGNAL_DESKTOP_BASE}/{rel_path}",
            img_tmp, sha512_b64=expected_sha512, expected_size=exp_size, require_hash=True, timeout=300.0,
        )
        download_verified(f"{SIGNAL_DESKTOP_BASE}/{rel_path}.gpg", sig_tmp, timeout=30.0)
        kr = ctx.hp.messaging_setup / "signal-appimage.gpg"
        gpg_verify_isolated(
            sig_tmp, img_tmp,
            keyring_path=kr if kr.is_file() else None,
            key_asc_url=None,
            expected_fpr=SIGNAL_APPIMAGE_GPG_FPR,
            env=ctx.env,
        )
        atomic_replace_file(img_tmp, appimage, mode=0o700)
        if ctx.hp.messaging_setup.is_dir():
            ver_file.write_text(latest_ver + "\n", encoding="utf-8")
            (ctx.hp.messaging_setup / "signal-desktop.sha256").write_text(
                f"{file_sha256_hex(appimage)}  signal-desktop.AppImage\n", encoding="utf-8"
            )
    return TaskResult(id="signal", layer="apps-manual", name="Signal Desktop (AppImage)", status=Status.UPDATED, before=local_ver, after=latest_ver, notes=["SHA-512 + GPG verified"])


def task_postman(ctx: RunContext) -> TaskResult:
    pkg_json = ctx.hp.postman_opt / "app" / "resources" / "app" / "package.json"
    if not pkg_json.is_file():
        return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.SKIPPED, notes=["not installed"])
    installed = str(json.loads(pkg_json.read_text(encoding="utf-8")).get("version", "unknown"))
    cl = http_get_json(POSTMAN_CHANGELOG_URL, timeout=20.0)
    items = cl.get("changelog") or []
    if not items:
        return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.FAILED, before=installed, after=installed, error="Empty Postman changelog")
    top = items[0]
    latest = str(top.get("name", ""))
    if installed != "unknown" and latest and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.AVAILABLE, before=installed, after=latest)
    if is_process_running("/Postman/") and not ctx.args.force_gui_replace:
        ctx.add_notice(f"Postman {installed} -> {latest} deferred because GUI is running.")
        return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.DEFERRED, before=installed, after=latest, notes=["Postman is running"])

    asset = (top.get("assets") or [{}])[0]
    url = str(asset.get("url", ""))
    if not url:
        raise RuntimeError("Postman changelog missing asset URL")
    tag = _tmp_tag()
    stage_parent = ctx.hp.local_opt / f".upd-Postman.stage.{tag}"
    staged_target = ctx.hp.local_opt / f".upd-Postman.new.{tag}"
    with tempfile.TemporaryDirectory(prefix="upd-postman-") as tmp:
        tpath = Path(tmp) / f"postman-{latest}.tar.gz"
        download_verified(
            url, tpath,
            sha1_hex=asset.get("hash"),
            expected_size=int(asset["size"]) if str(asset.get("size", "")).isdigit() else None,
            require_hash=True,
            timeout=300.0,
        )
        stage_parent.mkdir(parents=True, exist_ok=True)
        try:
            with tarfile.open(tpath, "r:gz") as tf:
                tf.extractall(stage_parent, filter="data")
            extracted = stage_parent / "Postman"
            if not (extracted / "Postman").exists():
                raise RuntimeError("Extracted Postman archive missing Postman executable")
            os.rename(extracted, staged_target)
            atomic_swap_dir(
                staged_target,
                ctx.hp.postman_opt,
                verify_fn=lambda d: _assert_json_ver(d / "app" / "resources" / "app" / "package.json", latest),
            )
            atomic_symlink(ctx.hp.postman_opt / "Postman", ctx.hp.local_bin / "postman")
        finally:
            _cleanup_owned_staging_dir(stage_parent)
            _cleanup_owned_staging_dir(staged_target)
    return TaskResult(id="postman", layer="apps-manual", name="Postman", status=Status.UPDATED, before=installed, after=latest)


def _assert_json_ver(pkg_path: Path, expected: str) -> None:
    got = str(json.loads(pkg_path.read_text(encoding="utf-8")).get("version", ""))
    if got != expected:
        raise RuntimeError(f"Version check failed for {pkg_path}: got {got}, expected {expected}")


def task_kitty(ctx: RunContext) -> TaskResult:
    kitty_bin = ctx.hp.local_bin / "kitty"
    if not kitty_bin.exists():
        return TaskResult(id="kitty", layer="apps-manual", name="Kitty terminal", status=Status.SKIPPED, notes=["not installed"])
    cur_p = ctx.run([str(kitty_bin), "--version"], timeout=15.0)
    m = re.search(r"kitty\s+(\d+\.\d+\.\d+)", cur_p.stdout)
    installed = m.group(1) if m else "unknown"
    latest = http_get_text(KITTY_VERSION_URL, timeout=20.0).strip().lstrip("v")
    if installed != "unknown" and ver_cmp(installed, latest) >= 0:
        return TaskResult(id="kitty", layer="apps-manual", name="Kitty terminal", status=Status.UP_TO_DATE, before=installed, after=installed)
    if ctx.dry_run:
        return TaskResult(id="kitty", layer="apps-manual", name="Kitty terminal", status=Status.AVAILABLE, before=installed, after=latest)

    asset_name = f"kitty-{latest}-x86_64.txz"
    txz_url = f"https://github.com/kovidgoyal/kitty/releases/download/v{latest}/{asset_name}"
    sha256 = github_release_asset_sha256("kovidgoyal", "kitty", f"v{latest}", asset_name)
    staged = ctx.hp.kitty_app.parent / f".upd-kitty.app.new.{_tmp_tag()}"
    with tempfile.TemporaryDirectory(prefix="upd-kitty-") as tmp:
        tpath = Path(tmp) / asset_name
        download_verified(txz_url, tpath, sha256_hex=sha256, timeout=300.0)
        staged.mkdir(parents=True, exist_ok=True)
        try:
            with tarfile.open(tpath, "r:xz") as tf:
                tf.extractall(staged, filter="data")
            atomic_swap_dir(
                staged,
                ctx.hp.kitty_app,
                verify_fn=lambda d: _assert_exec(d / "bin" / "kitty", ["--version"], ctx),
            )
            atomic_symlink(ctx.hp.kitty_app / "bin" / "kitty", ctx.hp.local_bin / "kitty")
            atomic_symlink(ctx.hp.kitty_app / "bin" / "kitten", ctx.hp.local_bin / "kitten")
        finally:
            _cleanup_owned_staging_dir(staged)
    return TaskResult(id="kitty", layer="apps-manual", name="Kitty terminal", status=Status.UPDATED, before=installed, after=latest)


# ---------------------------------------------------------------------------
# LAYER 10: Primary Git Repositories, Agent Skills & AI Tracker Sync
# ---------------------------------------------------------------------------

def discover_primary_git_repos(hp: HostPaths) -> list[Path]:
    repos: list[Path] = []
    if hp.sigtunnel.is_dir():
        for entry in sorted(hp.sigtunnel.iterdir()):
            if entry.name.startswith(".") or not entry.is_dir() or entry.is_symlink():
                continue
            if entry.name == "community-repositories":
                for sub in sorted(entry.iterdir()):
                    if sub.is_dir() and not sub.is_symlink() and (sub / ".git").is_dir():
                        repos.append(sub)
            elif (entry / ".git").is_dir():
                repos.append(entry)
    for extra in (hp.ai_tracker_repo, hp.workspace / "ai-updater-fedora-linux", hp.workspace / "vm-control-plane", hp.oh_my_zsh):
        if extra.is_dir() and not extra.is_symlink() and (extra / ".git").is_dir():
            repos.append(extra)
    result: list[Path] = []
    for p in repos:
        cfg = p / ".git" / "config"
        if cfg.is_file() and '[remote "origin"]' in cfg.read_text(encoding="utf-8", errors="replace"):
            result.append(p)
    return result


def _update_single_repo(ctx: RunContext, repo: Path) -> tuple[str, Status, str, bool]:
    """Returns (label, status, detail, surface_note)."""
    label = repo.name if repo.parent != ctx.hp.sigtunnel / "community-repositories" else f"community/{repo.name}"
    if repo == ctx.hp.oh_my_zsh:
        label = "~/.oh-my-zsh"

    br_p = ctx.run(["git", "-C", str(repo), "symbolic-ref", "--short", "-q", "HEAD"], timeout=10.0)
    if br_p.returncode != 0:
        ctx.add_notice(f"Git repo {repo}: detached HEAD")
        return label, Status.SKIPPED, "detached HEAD", True
    branch = br_p.stdout.strip()

    if not ctx.dry_run:
        f = ctx.run(["git", "-C", str(repo), "fetch", "--prune", "--tags", "origin"], timeout=90.0)
        if f.returncode != 0 and ("timed out" in f.stderr.lower() or "banner exchange" in f.stderr.lower()):
            time.sleep(2.0)
            f = ctx.run(["git", "-C", str(repo), "fetch", "--prune", "--tags", "origin"], timeout=90.0)
        if f.returncode != 0:
            return label, Status.FAILED, f"fetch failed: {f.stderr.strip()[:120]}", True
    else:
        f = ctx.run(["git", "-C", str(repo), "ls-remote", "--symref", "origin", "HEAD", f"refs/heads/{branch}"], timeout=30.0)
        if f.returncode != 0 and ("timed out" in f.stderr.lower() or "banner exchange" in f.stderr.lower()):
            time.sleep(2.0)
            f = ctx.run(["git", "-C", str(repo), "ls-remote", "--symref", "origin", "HEAD", f"refs/heads/{branch}"], timeout=30.0)
        if f.returncode != 0:
            return label, Status.FAILED, f"ls-remote failed: {f.stderr.strip()[:120]}", True

    def_p = ctx.run(["git", "-C", str(repo), "symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"], timeout=10.0)
    def_branch = def_p.stdout.strip().removeprefix("origin/") if def_p.returncode == 0 else branch
    if ctx.dry_run:
        for line in f.stdout.splitlines():
            if line.startswith("ref: refs/heads/"):
                def_branch = line.split()[1].removeprefix("refs/heads/")
                break

    st = ctx.run(["git", "-C", str(repo), "status", "--porcelain"], timeout=15.0).stdout.splitlines()
    dirty = [l for l in st if l.strip()]
    head_full = ctx.run(["git", "-C", str(repo), "rev-parse", "HEAD"], timeout=10.0).stdout.strip()
    head_short = head_full[:10]

    if branch != def_branch:
        note = f"off default branch ({branch} != {def_branch})" + (f", dirty={len(dirty)}" if dirty else "")
        ctx.add_notice(f"Git repo {repo}: {note}")
        return label, Status.SKIPPED, note, True

    if ctx.dry_run:
        rem_sha = ""
        target_ref = f"refs/heads/{branch}"
        for line in f.stdout.splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1] == target_ref:
                rem_sha = parts[0]
                break
        if not rem_sha:
            for line in f.stdout.splitlines():
                parts = line.split()
                if len(parts) == 2 and parts[1] == "HEAD":
                    rem_sha = parts[0]
                    break
        if rem_sha and rem_sha == head_full:
            if dirty:
                ctx.add_notice(f"Git repo {repo}: clean HEAD ({branch}) with {len(dirty)} uncommitted/untracked file(s)")
                return label, Status.UP_TO_DATE, f"{branch} @ {head_short} (dirty: {len(dirty)} file(s))", True
            return label, Status.UP_TO_DATE, f"{branch} @ {head_short}", False
        # Check if local HEAD is ahead of remote SHA
        if rem_sha:
            anc = ctx.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", rem_sha, "HEAD"], timeout=10.0)
            if anc.returncode == 0:
                msg = f"{branch} @ {head_short} (ahead of origin/{branch} {rem_sha[:10]})"
                if dirty:
                    msg += f" (dirty: {len(dirty)})"
                ctx.add_notice(f"Git repo {repo}: {msg}")
                return label, Status.UP_TO_DATE, msg, True
        if dirty:
            note = f"dirty ({len(dirty)} file(s)), remote={rem_sha[:10]}"
            ctx.add_notice(f"Git repo {repo}: {note}")
            return label, Status.SKIPPED, note, True
        return label, Status.AVAILABLE, f"{branch}: {head_short} -> {rem_sha[:10]}", True

    ab_p = ctx.run(["git", "-C", str(repo), "rev-list", "--left-right", "--count", f"HEAD...origin/{branch}"], timeout=15.0)
    if ab_p.returncode != 0:
        return label, Status.SKIPPED, f"no origin/{branch}", True
    ahead_s, behind_s = ab_p.stdout.strip().split()
    ahead, behind = int(ahead_s), int(behind_s)

    if behind == 0:
        parts_extra: list[str] = []
        if ahead:
            parts_extra.append(f"ahead +{ahead}")
        if dirty:
            parts_extra.append(f"dirty: {len(dirty)} file(s)")
        extra = f" ({', '.join(parts_extra)})" if parts_extra else ""
        if parts_extra:
            ctx.add_notice(f"Git repo {repo}: {branch} @ {head_short}{extra}")
        return label, Status.UP_TO_DATE, f"{branch} @ {head_short}{extra}", bool(parts_extra)
    if dirty:
        note = f"dirty ({len(dirty)} file(s)); behind by {behind}"
        ctx.add_notice(f"Git repo {repo}: {note}")
        return label, Status.SKIPPED, note, True
    if ahead > 0:
        note = f"diverged (+{ahead}/-{behind})"
        ctx.add_notice(f"Git repo {repo}: {note}")
        return label, Status.SKIPPED, note, True

    pull = ctx.run(["git", "-C", str(repo), "pull", "--ff-only", "--quiet"], timeout=120.0)
    if pull.returncode != 0:
        return label, Status.FAILED, f"ff-only pull failed: {pull.stderr.strip()[:120]}", True
    new_short = ctx.run(["git", "-C", str(repo), "rev-parse", "--short=10", "HEAD"], timeout=10.0).stdout.strip()
    if repo == ctx.hp.ai_tracker_repo and new_short != head_short:
        ctx.ai_tracker_head_changed = True
    return label, Status.UPDATED, f"{branch}: {head_short} -> {new_short} (+{behind})", True


def task_git_repos(ctx: RunContext) -> TaskResult:
    repos = discover_primary_git_repos(ctx.hp)
    if not repos:
        return TaskResult(id="git-repos", layer="code", name="Primary Git repositories", status=Status.SKIPPED, notes=["No primary repos found"])
    workers = max(1, min(int(ctx.args.workers), 6))
    results: list[tuple[str, Status, str, bool]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futs = [pool.submit(_update_single_repo, ctx, r) for r in repos]
        for fut in concurrent.futures.as_completed(futs):
            results.append(fut.result())
    results.sort(key=lambda x: x[0])

    updated = [r for r in results if r[1] == Status.UPDATED]
    avail = [r for r in results if r[1] == Status.AVAILABLE]
    failed = [r for r in results if r[1] == Status.FAILED]

    notes = [f"{lbl}: {msg}" for lbl, _st, msg, surface in results if surface]
    if failed:
        return TaskResult(
            id="git-repos", layer="code", name="Primary Git repositories",
            status=Status.FAILED, before=f"{len(repos)} repos",
            after=f"{len(updated)} updated, {len(failed)} failed",
            notes=notes[:12], error=f"{len(failed)} repo(s) failed",
        )
    if ctx.dry_run and avail:
        return TaskResult(
            id="git-repos", layer="code", name="Primary Git repositories",
            status=Status.AVAILABLE, before=f"{len(repos)} repos", after=f"{len(avail)} behind",
            notes=notes[:12],
        )
    if updated:
        return TaskResult(
            id="git-repos", layer="code", name="Primary Git repositories",
            status=Status.UPDATED, before=f"{len(repos)} repos", after=f"{len(updated)} updated",
            notes=notes[:12],
        )
    return TaskResult(
        id="git-repos", layer="code", name="Primary Git repositories",
        status=Status.UP_TO_DATE, before=f"{len(repos)} repos", after=f"{len(repos)} synced",
        notes=notes[:12] if notes else [f"All {len(repos)} primary repos up to date & clean"],
    )


def _count_skill_diffs(hp: HostPaths) -> tuple[int, int]:
    src = hp.ai_skills_repo / "skills"
    if not src.is_dir():
        return 0, 0
    skill_dirs = sorted(d for d in src.iterdir() if d.is_dir() and (d / "SKILL.md").is_file())
    targets = [hp.home / ".agents" / "skills", hp.home / ".claude" / "skills", hp.home / ".gemini" / "config" / "skills"]
    drift = 0
    for tgt in targets:
        for disabled in DISABLED_SKILLS:
            if (tgt / disabled).exists() or (tgt / disabled).is_symlink():
                drift += 1
        for sk in skill_dirs:
            dst = tgt / sk.name
            if not dst.is_dir():
                drift += 1
                continue
            for f in sk.rglob("*"):
                if "__pycache__" in f.parts or f.suffix in (".pyc", ".pyo") or not f.is_file():
                    continue
                rel = f.relative_to(sk)
                df = dst / rel
                if not df.is_file() or df.read_bytes() != f.read_bytes():
                    drift += 1
                    break
    return len(skill_dirs), drift


def task_ai_skills(ctx: RunContext) -> TaskResult:
    installer = ctx.hp.ai_skills_repo / "scripts" / "install.py"
    if not installer.is_file():
        return TaskResult(id="ai-skills", layer="code", name="Agent skills sync", status=Status.SKIPPED, notes=["ai-skills installer not found"])
    total, drift = _count_skill_diffs(ctx.hp)
    if drift == 0:
        return TaskResult(
            id="ai-skills", layer="code", name="Agent skills sync",
            status=Status.UP_TO_DATE, before=f"{total} skills", after=f"{total} skills",
            notes=["0 diffs across Codex, Claude, and Antigravity skill roots"],
        )
    if ctx.dry_run:
        return TaskResult(
            id="ai-skills", layer="code", name="Agent skills sync",
            status=Status.AVAILABLE, before=f"{drift} drifted", after="0 diffs",
            notes=["Would run install.py sigtunnel-test-all-skills --agent all --update"],
        )
    res = ctx.run(
        [sys.executable, str(installer), "sigtunnel-test-all-skills", "--agent", "all", "--update"],
        timeout=120.0,
    )
    if res.returncode != 0:
        return TaskResult(id="ai-skills", layer="code", name="Agent skills sync", status=Status.FAILED, error=res.stderr.strip()[:200])
    total2, drift2 = _count_skill_diffs(ctx.hp)
    if drift2 != 0:
        return TaskResult(
            id="ai-skills", layer="code", name="Agent skills sync",
            status=Status.FAILED, before=f"{drift} drifted", after=f"{drift2} drifted",
            error="Skill diffs remained after install.py",
        )
    ctx.add_notice("AI skills updated — run `/skills reload` in active agent sessions.")
    return TaskResult(
        id="ai-skills", layer="code", name="Agent skills sync",
        status=Status.UPDATED, before=f"{drift} drifted", after=f"{total2} synced",
        notes=["Synced all 3 agent skill directories with 0 diffs"],
    )


def task_ai_tracker(ctx: RunContext) -> TaskResult:
    install_sh = ctx.hp.ai_tracker_repo / "install.sh"
    if not install_sh.is_file():
        return TaskResult(id="ai-tracker", layer="code", name="AI Tracker (CLI + GNOME ext)", status=Status.SKIPPED, notes=["ai-tracker repo not found"])
    missing = not (ctx.hp.local_bin / "agent-usage").exists() or not (ctx.hp.gnome_extensions / "ai-tracker@danielmapar").is_dir()
    if not ctx.ai_tracker_head_changed and not missing and not ctx.args.force_ai_tracker:
        return TaskResult(
            id="ai-tracker", layer="code", name="AI Tracker (CLI + GNOME ext)",
            status=Status.UP_TO_DATE, before="synced", after="synced",
            notes=["Repo HEAD unchanged and binaries/extension present"],
        )
    if ctx.dry_run:
        return TaskResult(id="ai-tracker", layer="code", name="AI Tracker (CLI + GNOME ext)", status=Status.AVAILABLE, before="stale/forced", after="rebuilt")
    env = ctx.env.copy()
    if (ctx.hp.cargo_bin / "cargo").exists():
        env["CARGO"] = str(ctx.hp.cargo_bin / "cargo")
    res = run_cmd(["bash", str(install_sh)], env=env, cwd=ctx.hp.ai_tracker_repo, timeout=600.0, console=ctx.console, timeout_scale=ctx.timeout_scale)
    if res.returncode != 0:
        return TaskResult(id="ai-tracker", layer="code", name="AI Tracker (CLI + GNOME ext)", status=Status.FAILED, error=res.stderr.strip()[:200])
    return TaskResult(id="ai-tracker", layer="code", name="AI Tracker (CLI + GNOME ext)", status=Status.UPDATED, before="old", after="rebuilt")


# ---------------------------------------------------------------------------
# CLEANUP ENGINE (Tiers 1: safe, 2: deep, 3: aggressive)
# ---------------------------------------------------------------------------

def _tier_rank(level: str) -> int:
    return {"none": 0, "safe": 1, "deep": 2, "aggressive": 3}[level]


def _resolve_worktree_gitdir(wt_dir: Path) -> Path | None:
    """Resolve a worktree's .git file gitdir (supporting both absolute and relative paths)."""
    gitf = wt_dir / ".git"
    if gitf.is_symlink() or not gitf.is_file():
        return None
    m = re.search(r"gitdir:\s*(.+)", gitf.read_text(encoding="utf-8", errors="replace"))
    if not m:
        return None
    raw = Path(m.group(1).strip())
    return raw if raw.is_absolute() else (wt_dir / raw).resolve()


def _check_worktree_5_gates(
    ctx: RunContext,
    wt_path: Path,
    main_repo: Path,
    allowed_roots: list[Path],
    locked_paths: set[Path],
) -> tuple[str, str]:
    """
    Enforce the 5-Gate Git Worktree Removal Protocol.
    Returns structured (status_code, detail) where status_code is one of:
      "ok" | "dirty" | "unmerged" | "locked" | "protected" | "error"
    """
    try:
        real, _ = ctx.cleaner.assert_safe(wt_path, allowed_roots, allow_symlink=False, check_open_fds=True)
    except ProtectedPathError as exc:
        return "protected", str(exc)
    except OSError as exc:
        return "error", str(exc)
    if real in locked_paths:
        return "locked", "worktree is locked"
    st = ctx.run(["git", "-C", str(real), "status", "--porcelain", "--untracked-files=all"], timeout=20.0)
    if st.returncode != 0:
        return "error", f"git status failed (rc={st.returncode})"
    if st.stdout.strip():
        cnt = len([l for l in st.stdout.splitlines() if l.strip()])
        return "dirty", f"dirty ({cnt} uncommitted file(s))"
    head = ctx.run(["git", "-C", str(real), "rev-parse", "HEAD"], timeout=10.0)
    if head.returncode != 0 or not head.stdout.strip():
        return "error", "cannot resolve worktree HEAD"
    wt_sha = head.stdout.strip()
    merged = False
    for ref in ("origin/dev", "origin/main", "dev", "main"):
        mb = ctx.run(["git", "-C", str(main_repo), "merge-base", "--is-ancestor", wt_sha, ref], timeout=15.0)
        if mb.returncode == 0:
            merged = True
            break
    if not merged:
        return "unmerged", f"unmerged HEAD {wt_sha[:10]}"
    return "ok", f"clean & merged ({wt_sha[:10]})"


def _parse_worktree_list(ctx: RunContext, repo: Path) -> list[dict[str, Any]]:
    p = ctx.run(["git", "-C", str(repo), "worktree", "list", "--porcelain"], timeout=30.0)
    if p.returncode != 0:
        return []
    entries: list[dict[str, Any]] = []
    cur: dict[str, Any] = {}
    for line in p.stdout.splitlines():
        if not line.strip():
            if cur:
                entries.append(cur)
                cur = {}
            continue
        if line.startswith("worktree "):
            cur["path"] = Path(line[len("worktree "):].strip())
        elif line == "locked" or line.startswith("locked "):
            cur["locked"] = True
        elif line == "prunable" or line.startswith("prunable "):
            cur["prunable"] = True
        elif line.startswith("HEAD "):
            cur["head"] = line[5:].strip()
    if cur:
        entries.append(cur)
    return entries


def task_cleanup_system_caches(ctx: RunContext) -> TaskResult:
    """Tier 1 (safe): DNF5 cache, dnf5daemon-server stale cache, journal vacuum, coredumps, Flatpak unused, fstrim."""
    notes: list[str] = []
    errors: list[str] = []
    reclaimed = 0
    user_work_done = False

    user_dnf_cache = ctx.hp.cache / "libdnf5"
    if user_dnf_cache.is_dir() and not user_dnf_cache.is_symlink():
        ud_sz = 0
        for child in list(user_dnf_cache.iterdir()):
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(child, [user_dnf_cache])
                if ok:
                    ud_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped {child}: {exc}")
        if ud_sz:
            user_work_done = True
            notes.append(f"~/.cache/libdnf5: {fmt_bytes(ud_sz)}")

    if shutil.which("flatpak"):
        if ctx.dry_run:
            notes.append("Would run: flatpak uninstall --user --unused -y")
        else:
            r_fu = ctx.run(["flatpak", "uninstall", "--user", "--unused", "-y", "--noninteractive"], timeout=180.0)
            if r_fu.returncode != 0:
                errors.append(f"flatpak uninstall --user --unused failed: {r_fu.stderr.strip()[:120]}")
            else:
                if "nothing unused" not in (r_fu.stdout + r_fu.stderr).lower():
                    user_work_done = True
                notes.append("Pruned unused user Flatpak runtimes")

    if ctx.dry_run:
        libdnf = Path("/var/cache/libdnf5")
        if libdnf.is_dir():
            sz = apparent_size_bytes(libdnf)
            reclaimed += sz
            notes.append(f"[dry-run] /var/cache/libdnf5: {fmt_bytes(sz)}")
        d5d = Path("/var/cache/dnf5daemon-server")
        if d5d.is_dir():
            active = ctx.run(["systemctl", "is-active", "--quiet", "dnf5daemon-server.service"], timeout=10.0)
            if active.returncode != 0:
                d5_sz = sum(apparent_size_bytes(c) for c in d5d.iterdir() if path_age_days(c) >= 7.0)
                if d5_sz:
                    reclaimed += d5_sz
                    notes.append(f"[dry-run] /var/cache/dnf5daemon-server (>7d): {fmt_bytes(d5_sz)}")
        cd = Path("/var/lib/systemd/coredump")
        if cd.is_dir():
            cd_sz = sum(apparent_size_bytes(c) for c in cd.iterdir() if path_age_days(c) >= 7.0)
            if cd_sz:
                reclaimed += cd_sz
                notes.append(f"[dry-run] /var/lib/systemd/coredump (>7d): {fmt_bytes(cd_sz)}")
        j = ctx.run(["journalctl", "--disk-usage"], timeout=15.0)
        if j.returncode == 0:
            notes.append(f"[dry-run] journal vacuum -> 500M/14d ({j.stdout.strip()})")
        notes.append("[dry-run] Would run fstrim -v / and /boot")
        return TaskResult(
            id="clean-system", layer="cleanup-safe", name="System caches, journal, Flatpak unused & TRIM",
            status=Status.AVAILABLE, requires_sudo=True, estimated_reclaim_bytes=reclaimed, notes=notes,
        )

    priv_work_done = False
    if ctx.sudo.available:
        r1 = ctx.run(["sudo", "dnf5", "clean", "all"], timeout=120.0)
        if r1.returncode != 0:
            errors.append(f"dnf5 clean all failed: {r1.stderr.strip()[:120]}")
        else:
            priv_work_done = True
            notes.append("dnf5 clean all")

        d5d = Path("/var/cache/dnf5daemon-server")
        if d5d.is_dir():
            active = ctx.run(["systemctl", "is-active", "--quiet", "dnf5daemon-server.service"], timeout=10.0)
            if active.returncode != 0:
                d5_reclaimed = 0
                for child in list(d5d.iterdir()):
                    if path_age_days(child) >= 7.0:
                        try:
                            ok, sz, _ = ctx.cleaner.safe_delete(child, [d5d], use_sudo=True)
                            if ok:
                                d5_reclaimed += sz
                                reclaimed += sz
                        except (ProtectedPathError, OSError, RuntimeError) as exc:
                            ctx.console.debug(f"Skipped {child}: {exc}")
                if d5_reclaimed:
                    priv_work_done = True
                    notes.append(f"/var/cache/dnf5daemon-server (>7d): {fmt_bytes(d5_reclaimed)}")

        cd = Path("/var/lib/systemd/coredump")
        if cd.is_dir():
            cd_sz = 0
            for child in list(cd.iterdir()):
                if path_age_days(child) >= 7.0:
                    try:
                        ok, sz, _ = ctx.cleaner.safe_delete(child, [cd], use_sudo=True)
                        if ok:
                            cd_sz += sz
                            reclaimed += sz
                    except (ProtectedPathError, OSError, RuntimeError) as exc:
                        ctx.console.debug(f"Skipped {child}: {exc}")
            if cd_sz:
                priv_work_done = True
                notes.append(f"coredumps (>7d): {fmt_bytes(cd_sz)}")

        jv = ctx.run(["sudo", "journalctl", "--vacuum-size=500M", "--vacuum-time=14d"], timeout=120.0)
        if jv.returncode != 0:
            errors.append(f"journalctl vacuum failed: {jv.stderr.strip()[:120]}")
        else:
            priv_work_done = True
            notes.append("Vacuumed systemd journal to <=500M / 14d")

        if shutil.which("flatpak"):
            r_fs = ctx.run(["sudo", "flatpak", "uninstall", "--system", "--unused", "-y", "--noninteractive"], timeout=180.0)
            if r_fs.returncode != 0:
                errors.append(f"flatpak uninstall --system --unused failed: {r_fs.stderr.strip()[:120]}")
            else:
                priv_work_done = True
                notes.append("Pruned unused system Flatpak runtimes")

        for mp in ("/", "/boot"):
            if Path(mp).is_dir():
                tr = ctx.run(["sudo", "fstrim", "-v", mp], timeout=300.0)
                if tr.returncode != 0:
                    errors.append(f"fstrim {mp} failed: {tr.stderr.strip()[:120]}")
                elif tr.stdout.strip():
                    priv_work_done = True
                    notes.append(f"fstrim {mp}: {tr.stdout.strip()}")
    else:
        ctx.sudo.add_manual_command(
            "sudo dnf5 clean all && sudo journalctl --vacuum-size=500M --vacuum-time=14d "
            "&& sudo flatpak uninstall --system --unused -y && sudo fstrim -v / && sudo fstrim -v /boot"
        )
        notes.append("Privileged system cleanups skipped (no sudo)")

    if errors:
        return TaskResult(
            id="clean-system", layer="cleanup-safe", name="System caches, journal, Flatpak unused & TRIM",
            status=Status.FAILED, requires_sudo=True, reclaimed_bytes=reclaimed, notes=notes,
            error="; ".join(errors),
        )
    if not ctx.sudo.available and not user_work_done:
        return TaskResult(
            id="clean-system", layer="cleanup-safe", name="System caches, journal, Flatpak unused & TRIM",
            status=Status.SKIPPED, requires_sudo=True, reclaimed_bytes=0, notes=notes,
        )
    return TaskResult(
        id="clean-system", layer="cleanup-safe", name="System caches, journal, Flatpak unused & TRIM",
        status=Status.CLEANED if (priv_work_done or user_work_done) else Status.UP_TO_DATE,
        requires_sudo=True, reclaimed_bytes=reclaimed, notes=notes,
    )


def task_cleanup_podman(ctx: RunContext) -> TaskResult:
    """Podman cleanup across Tier 1 (safe), Tier 2 (deep), and Tier 3 (aggressive) with strict container/volume protection."""
    if not shutil.which("podman"):
        return TaskResult(id="clean-podman", layer="cleanup-safe", name="Podman images, containers & volumes", status=Status.SKIPPED, notes=["podman not installed"])

    level = ctx.args.cleanup
    rank = _tier_rank(level)
    notes: list[str] = []
    errors: list[str] = []

    ps_p = ctx.run(["podman", "ps", "-a", "--format", "json"], timeout=30.0)
    if ps_p.returncode != 0:
        return TaskResult(
            id="clean-podman", layer=f"cleanup-{level}", name="Podman images, containers & volumes",
            status=Status.FAILED, error=f"podman ps failed: {ps_p.stderr.strip()[:160]}",
        )
    containers = json.loads(ps_p.stdout) if ps_p.stdout.strip() else []
    ephemeral_cids: list[str] = []
    protected_mounts: set[str] = set()
    protected_images: set[str] = set()
    for c in containers:
        cid = str(c.get("Id", ""))
        names = [str(n) for n in (c.get("Names") or [])]
        state = str(c.get("State", "")).lower()
        img_id = str(c.get("ImageID", ""))
        is_running = state == "running"
        is_protected_name = any(n in PROTECTED_CONTAINER_NAMES for n in names)
        is_ephemeral = (not is_running) and (not is_protected_name) and any(
            pat.match(n) for n in names for pat in EPHEMERAL_CONTAINER_PATTERNS
        )
        if is_ephemeral:
            ephemeral_cids.append(cid)
        else:
            if img_id:
                protected_images.add(img_id)
            for mnt in (c.get("Mounts") or []):
                if isinstance(mnt, str):
                    protected_mounts.add(mnt)

    vol_p = ctx.run(["podman", "volume", "ls", "--format", "json"], timeout=30.0)
    volumes = json.loads(vol_p.stdout) if vol_p.returncode == 0 and vol_p.stdout.strip() else []
    dang_vol_p = ctx.run(["podman", "volume", "ls", "--filter", "dangling=true", "--format", "{{.Name}}"], timeout=30.0)
    dangling_vols = {l.strip() for l in dang_vol_p.stdout.splitlines() if l.strip()}
    anon_dangling_vols: list[str] = []
    for v in volumes:
        vname = str(v.get("Name", ""))
        if not HEX64_RE.fullmatch(vname):
            continue
        if "Anonymous" in v and v.get("Anonymous") is not True:
            continue
        if vname in dangling_vols and vname not in protected_mounts:
            anon_dangling_vols.append(vname)
    anon_dangling_vols.sort()

    dang_imgs = [l.strip() for l in ctx.run(["podman", "images", "-a", "--filter", "dangling=true", "-q"], timeout=30.0).stdout.splitlines() if l.strip()]

    deep_img_ids: list[str] = []
    deep_img_est = 0
    if rank >= 2:
        imgs_p = ctx.run(["podman", "images", "--format", "json"], timeout=30.0)
        all_imgs = json.loads(imgs_p.stdout) if imgs_p.returncode == 0 and imgs_p.stdout.strip() else []
        age_cutoff = time.time() - (float(ctx.args.podman_image_age) * 86400.0)
        ephem_repo_prefixes = (
            "localhost/standin",
            "localhost/ci-local/",
            "localhost/sigtunnel-api-rust-test",
            "localhost/sigtunnel-api-buildtime",
            "localhost/mytakes-api-ci",
            "localhost/lab-",
        )
        for im in all_imgs:
            iid = str(im.get("Id", ""))
            if not iid or iid in protected_images:
                continue
            names = [str(n) for n in (im.get("Names") or [])]
            if not names:
                continue
            created = int(im.get("Created", 0) or 0)
            is_ephem_tag = any(n.startswith(ephem_repo_prefixes) for n in names)
            if rank >= 3 or is_ephem_tag or (created > 0 and created < age_cutoff):
                deep_img_ids.append(iid)
                if isinstance(im.get("Size"), int):
                    deep_img_est += im["Size"]

    # Tier-scoped estimate: only attribute full podman df reclaimable when rank >= 2
    est_bytes = 0
    if rank >= 2:
        df_p = ctx.run(["podman", "system", "df", "--format", "json"], timeout=60.0)
        if df_p.returncode == 0 and df_p.stdout.strip():
            try:
                df_data = json.loads(df_p.stdout)
                for row in (df_data if isinstance(df_data, list) else []):
                    if row.get("Type") in ("Images", "Local Volumes"):
                        raw_r = str(row.get("RawReclaimable", ""))
                        if raw_r.isdigit():
                            est_bytes += int(raw_r)
            except Exception:
                est_bytes = deep_img_est
    else:
        # Tier 1 safe: cap dangling image virtual sum at deduplicated podman df Images RawReclaimable
        d_sum = 0
        d_json = ctx.run(["podman", "images", "--filter", "dangling=true", "--format", "json"], timeout=30.0)
        if d_json.returncode == 0 and d_json.stdout.strip():
            try:
                for im in json.loads(d_json.stdout):
                    if isinstance(im.get("Size"), int):
                        d_sum += im["Size"]
            except Exception:
                pass
        df_img_cap = d_sum
        df_vol_reclaim = 0
        df_p = ctx.run(["podman", "system", "df", "--format", "json"], timeout=60.0)
        if df_p.returncode == 0 and df_p.stdout.strip():
            try:
                for row in json.loads(df_p.stdout):
                    raw_r = str(row.get("RawReclaimable", ""))
                    if not raw_r.isdigit():
                        continue
                    if row.get("Type") == "Images":
                        df_img_cap = int(raw_r)
                    elif row.get("Type") == "Local Volumes":
                        df_vol_reclaim = int(raw_r)
            except Exception:
                pass
        est_bytes = min(d_sum, df_img_cap) + df_vol_reclaim

    if ctx.dry_run:
        notes.append(f"Ephemeral exited containers to remove: {len(ephemeral_cids)} (protected: {len(containers) - len(ephemeral_cids)})")
        notes.append(f"Dangling images/layers to prune: {len(dang_imgs)}")
        notes.append(f"Unused anonymous (64-hex) volumes to remove: {len(anon_dangling_vols)} (named volumes protected)")
        if rank >= 2:
            notes.append(f"[tier={level}] Unused tagged/CI images to remove: {len(deep_img_ids)} + builder prune -af")
        return TaskResult(
            id="clean-podman", layer=f"cleanup-{level}", name="Podman images, containers & volumes",
            status=Status.AVAILABLE if (ephemeral_cids or dang_imgs or anon_dangling_vols or deep_img_ids) else Status.UP_TO_DATE,
            estimated_reclaim_bytes=est_bytes, notes=notes,
        )

    # Measure real reclaimed space via statvfs("/") around Podman operations (accurate on Btrfs/subuid overlays)
    avail_before = os.statvfs("/").f_bavail * os.statvfs("/").f_frsize

    if ephemeral_cids:
        r = ctx.run(["podman", "rm", "-f", "--"] + ephemeral_cids, timeout=120.0)
        if r.returncode != 0:
            errors.append(f"podman rm failed: {r.stderr.strip()[:120]}")
        else:
            notes.append(f"Removed {len(ephemeral_cids)} ephemeral exited container(s)")

    if dang_imgs:
        r = ctx.run(["podman", "image", "prune", "-f"], timeout=600.0)
        if r.returncode != 0:
            errors.append(f"podman image prune failed: {r.stderr.strip()[:120]}")
        else:
            notes.append(f"Pruned {len(dang_imgs)} dangling image/layer(s)")

    if rank == 2 and deep_img_ids:
        rm_ok = 0
        for i in range(0, len(deep_img_ids), 50):
            r = ctx.run(["podman", "rmi", "--"] + deep_img_ids[i : i + 50], timeout=300.0)
            if r.returncode == 0:
                rm_ok += len(deep_img_ids[i : i + 50])
            else:
                # Some shared parent images may fail rmi until children are gone; log and continue
                ctx.console.debug(f"podman rmi chunk partial: {r.stderr.strip()[:140]}")
        r_p2 = ctx.run(["podman", "image", "prune", "-f"], timeout=600.0)
        if r_p2.returncode != 0:
            errors.append(f"podman follow-up prune failed: {r_p2.stderr.strip()[:120]}")
        notes.append(f"Cleaned unused CI/aged tagged images ({len(deep_img_ids)} targeted)")
    elif rank >= 3:
        r = ctx.run(["podman", "image", "prune", "-af"], timeout=600.0)
        if r.returncode != 0:
            errors.append(f"podman image prune -af failed: {r.stderr.strip()[:120]}")
        else:
            notes.append("Pruned all unused tagged & dangling images (protected container images kept)")

    if rank >= 2:
        r_b = ctx.run(["podman", "builder", "prune", "-af"], timeout=300.0)
        if r_b.returncode != 0 and "in use by a container" in (r_b.stderr + r_b.stdout).lower():
            # Podman 6.x can refuse -af when a protected container references a build layer; fall back cleanly to -f
            r_b = ctx.run(["podman", "builder", "prune", "-f"], timeout=300.0)
            if r_b.returncode == 0:
                notes.append("Pruned unused Podman builder cache (protected container layers kept)")
            else:
                errors.append(f"podman builder prune -f failed: {r_b.stderr.strip()[:120]}")
        elif r_b.returncode != 0:
            errors.append(f"podman builder prune -af failed: {r_b.stderr.strip()[:120]}")
        else:
            notes.append("Pruned all Podman builder cache")
    else:
        r_b = ctx.run(["podman", "builder", "prune", "-f", "--filter", "until=168h"], timeout=300.0)
        if r_b.returncode != 0:
            errors.append(f"podman builder prune failed: {r_b.stderr.strip()[:120]}")
        else:
            notes.append("Pruned Podman builder cache (>7d)")

    if anon_dangling_vols:
        v_err = False
        for i in range(0, len(anon_dangling_vols), 50):
            r_v = ctx.run(["podman", "volume", "rm", "--"] + anon_dangling_vols[i : i + 50], timeout=180.0)
            if r_v.returncode != 0:
                v_err = True
                errors.append(f"podman volume rm failed: {r_v.stderr.strip()[:120]}")
        if not v_err:
            notes.append(f"Removed {len(anon_dangling_vols)} unused anonymous volume(s)")

    try:
        os.sync()
    except OSError:
        pass
    avail_after = os.statvfs("/").f_bavail * os.statvfs("/").f_frsize
    reclaimed = max(0, avail_after - avail_before)

    if errors:
        return TaskResult(
            id="clean-podman", layer=f"cleanup-{level}", name="Podman images, containers & volumes",
            status=Status.FAILED, reclaimed_bytes=reclaimed, notes=notes, error="; ".join(errors),
        )
    return TaskResult(
        id="clean-podman", layer=f"cleanup-{level}", name="Podman images, containers & volumes",
        status=Status.CLEANED if notes else Status.UP_TO_DATE,
        reclaimed_bytes=reclaimed, notes=notes or ["Podman storage already clean"],
    )


def task_cleanup_versioned_tools(ctx: RunContext) -> TaskResult:
    """Tier 1 (safe): Prune old Claude versions, claude-desktop-setup staging, old AWS CLI v2, old uv Pythons."""
    notes: list[str] = []
    reclaimed = 0

    # 1. Claude Code versions (keep active + 1 newest rollback)
    cv_dir = ctx.hp.claude_versions
    claude_bin = ctx.hp.local_bin / "claude"
    if cv_dir.is_dir() and not cv_dir.is_symlink() and claude_bin.exists():
        active_ver = claude_bin.resolve()
        others = [p for p in cv_dir.iterdir() if p.is_file() and not p.is_symlink() and p.resolve() != active_ver]
        others.sort(key=lambda p: (parse_version_tuple(p.name), p.stat().st_mtime), reverse=True)
        for old in others[1:]:
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(old, [cv_dir])
                if ok:
                    reclaimed += sz
                    notes.append(f"claude old version {old.name} ({fmt_bytes(sz)})")
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped {old}: {exc}")

    # 2. Claude Desktop setup staging (only if claude-desktop RPM is installed)
    cds = ctx.hp.claude_desktop_setup
    if cds.is_dir() and not cds.is_symlink():
        inst = ctx.run(["rpm", "-q", "--qf", "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}", "claude-desktop"], timeout=15.0)
        if inst.returncode == 0 and inst.stdout.strip():
            inst_nvra = inst.stdout.strip()
            for rel_junk in ("data", "control", "data.tar.xz", "control.tar.xz"):
                p = cds / rel_junk
                if p.exists() and not p.is_symlink():
                    try:
                        ok, sz, _ = ctx.cleaner.safe_delete(p, [cds])
                        if ok:
                            reclaimed += sz
                            notes.append(f"claude-desktop-setup/{rel_junk} ({fmt_bytes(sz)})")
                    except (ProtectedPathError, OSError) as exc:
                        ctx.console.debug(f"Skipped {p}: {exc}")
            for deb in cds.glob("claude-desktop_*.deb"):
                if deb.is_symlink():
                    continue
                try:
                    ok, sz, _ = ctx.cleaner.safe_delete(deb, [cds])
                    if ok:
                        reclaimed += sz
                        notes.append(f"superseded {deb.name} ({fmt_bytes(sz)})")
                except (ProtectedPathError, OSError) as exc:
                    ctx.console.debug(f"Skipped {deb}: {exc}")
            rpm_dir = cds / "rpmbuild" / "RPMS" / "x86_64"
            if rpm_dir.is_dir() and not rpm_dir.is_symlink():
                for rpm_f in rpm_dir.glob("claude-desktop-*.rpm"):
                    if rpm_f.is_symlink() or rpm_f.name == f"{inst_nvra}.rpm":
                        continue
                    try:
                        ok, sz, _ = ctx.cleaner.safe_delete(rpm_f, [cds])
                        if ok:
                            reclaimed += sz
                            notes.append(f"superseded {rpm_f.name} ({fmt_bytes(sz)})")
                    except (ProtectedPathError, OSError) as exc:
                        ctx.console.debug(f"Skipped {rpm_f}: {exc}")

    # 3. AWS CLI v2 superseded versions (keep current + 1 rollback)
    aws_v2 = ctx.hp.local_share / "aws-cli" / "v2"
    aws_cur = aws_v2 / "current"
    if aws_v2.is_dir() and not aws_v2.is_symlink() and aws_cur.is_symlink():
        cur_real = aws_cur.resolve()
        vers = [p for p in aws_v2.iterdir() if p.is_dir() and not p.is_symlink() and p.resolve() != cur_real]
        vers.sort(key=lambda p: parse_version_tuple(p.name), reverse=True)
        for old in vers[1:]:
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(old, [aws_v2])
                if ok:
                    reclaimed += sz
                    notes.append(f"aws-cli old v2/{old.name} ({fmt_bytes(sz)})")
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped {old}: {exc}")

    # 4. UV Python superseded patch dirs not symlinked and not referenced by any pyvenv.cfg
    uv_py = ctx.hp.uv_python
    if uv_py.is_dir() and not uv_py.is_symlink():
        referenced: set[Path] = set()
        for item in uv_py.iterdir():
            if item.is_symlink():
                try:
                    referenced.add(item.resolve(strict=True))
                except OSError:
                    pass
        pyvenv_roots = [ctx.hp.workspace, ctx.hp.local_share / "uv" / "tools"]
        pyvenv_globs = (
            "*/pyvenv.cfg",
            "*/*/pyvenv.cfg",
            "*/.venv/pyvenv.cfg",
            "*/*/.venv/pyvenv.cfg",
            "*/*/*/.venv/pyvenv.cfg",
            "*/venv/pyvenv.cfg",
            "*/*/venv/pyvenv.cfg",
        )
        for root in pyvenv_roots:
            if not root.is_dir():
                continue
            for pat in pyvenv_globs:
                for cfg in root.glob(pat):
                    try:
                        txt = cfg.read_text(encoding="utf-8", errors="replace")
                        for cand in uv_py.iterdir():
                            if cand.is_dir() and not cand.is_symlink() and cand.name in txt:
                                referenced.add(cand.resolve())
                    except OSError:
                        continue
        for cand in sorted(uv_py.iterdir()):
            if cand.is_dir() and not cand.is_symlink() and cand.name.startswith("cpython-"):
                if cand.resolve() not in referenced:
                    try:
                        ok, sz, _ = ctx.cleaner.safe_delete(cand, [uv_py])
                        if ok:
                            reclaimed += sz
                            notes.append(f"uv superseded {cand.name} ({fmt_bytes(sz)})")
                    except (ProtectedPathError, OSError) as exc:
                        ctx.console.debug(f"Skipped {cand}: {exc}")

    return TaskResult(
        id="clean-versions", layer="cleanup-safe", name="Superseded tool versions & staging",
        status=(Status.AVAILABLE if ctx.dry_run else Status.CLEANED) if notes else Status.UP_TO_DATE,
        reclaimed_bytes=0 if ctx.dry_run else reclaimed,
        estimated_reclaim_bytes=reclaimed if ctx.dry_run else 0,
        notes=notes or ["No superseded tool versions to prune"],
    )


def task_cleanup_safe_caches_and_tmp(ctx: RunContext) -> TaskResult:
    """Tier 1 (safe): Trash, aged /var/tmp owned ephemeral dirs, strictly allowlisted ~/.cache items, git worktree prune."""
    notes: list[str] = []
    reclaimed = 0
    uid = os.getuid()

    # 1. Trash (handles symlinks safely without touching symlink targets!)
    trash_sz = 0
    for sub in ("files", "info"):
        tdir = ctx.hp.trash / sub
        if tdir.is_dir() and not tdir.is_symlink():
            for child in list(tdir.iterdir()):
                try:
                    ok, sz, _ = ctx.cleaner.safe_delete(child, [tdir], allow_symlink=True)
                    if ok:
                        trash_sz += sz
                        reclaimed += sz
                except (ProtectedPathError, OSError) as exc:
                    ctx.console.debug(f"Skipped trash item {child}: {exc}")
    if trash_sz:
        notes.append(f"Trash emptied: {fmt_bytes(trash_sz)}")

    # 2. Owned /var/tmp ephemeral dirs > 7 days (using 5-gate worktree check if it is a git worktree!)
    var_tmp = Path("/var/tmp")
    if var_tmp.is_dir():
        vt_sz = 0
        for child in sorted(var_tmp.iterdir()):
            if child.is_symlink() or not any(child.name.startswith(p) for p in VAR_TMP_SAFE_PREFIXES):
                continue
            try:
                st = os.lstat(child)
            except OSError:
                continue
            if st.st_uid != uid or newest_mtime_age_days(child) < 7.0:
                continue
            if child.is_dir() and (child / ".git").is_file() and not (child / ".git").is_symlink():
                gd = _resolve_worktree_gitdir(child)
                main_repo = gd.parent.parent.parent if (gd and gd.parent.name == "worktrees") else None
                if main_repo and (main_repo / ".git").is_dir():
                    wts = _parse_worktree_list(ctx, main_repo)
                    locked = {w["path"].resolve() for w in wts if w.get("locked") and w.get("path") and w["path"].exists()}
                    code, reason = _check_worktree_5_gates(ctx, child, main_repo, [var_tmp], locked)
                    if code != "ok":
                        notes.append(f"Kept /var/tmp/{child.name} ({reason})")
                        continue
                    sz = apparent_size_bytes(child)
                    if ctx.dry_run:
                        vt_sz += sz
                        reclaimed += sz
                    else:
                        rm = ctx.run(["git", "-C", str(main_repo), "worktree", "remove", str(child)], timeout=120.0)
                        if rm.returncode == 0:
                            vt_sz += sz
                            reclaimed += sz
                    continue
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(child, [var_tmp], allow_subuid=True)
                if ok:
                    vt_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError, RuntimeError) as exc:
                ctx.console.debug(f"Skipped /var/tmp/{child.name}: {exc}")
        if vt_sz:
            notes.append(f"/var/tmp owned ephemeral (>7d): {fmt_bytes(vt_sz)}")

    # 3. Allowlisted lossless ~/.cache entries (strictly narrowed allowed_roots = [cdir])
    safe_cache_dirs = [
        ctx.hp.cache / "thumbnails",
        ctx.hp.cache / "pip",
        ctx.hp.cache / "node-gyp",
        ctx.hp.cache / "gnome-software",
        ctx.hp.cache / "google-chrome-headless",
        ctx.hp.cache / "flatpak",
        ctx.hp.home / ".codex" / ".tmp",
        ctx.hp.home / ".codex" / "cache",
        ctx.hp.home / ".npm" / "_npx",
    ]
    cr_dir = ctx.hp.cache / "codex-runtimes"
    if cr_dir.is_dir() and not cr_dir.is_symlink():
        for child in cr_dir.iterdir():
            if child.is_dir() and not child.is_symlink() and child.name.startswith("codex-runtime-install-"):
                safe_cache_dirs.append(child)

    gc_cache = ctx.hp.cache / "google-chrome"
    if gc_cache.is_dir() and not gc_cache.is_symlink():
        for prof in gc_cache.iterdir():
            if prof.is_dir() and not prof.is_symlink() and (prof.name == "Default" or prof.name.startswith("Profile ")):
                for sub_name in ("Cache", "Code Cache", "GPUCache"):
                    cand = prof / sub_name
                    if cand.is_dir() and not cand.is_symlink():
                        safe_cache_dirs.append(cand)
    moz_cache = ctx.hp.cache / "mozilla" / "firefox"
    if moz_cache.is_dir() and not moz_cache.is_symlink():
        for prof in moz_cache.iterdir():
            c2 = prof / "cache2"
            if c2.is_dir() and not c2.is_symlink():
                safe_cache_dirs.append(c2)

    cache_sz = 0
    for cdir in safe_cache_dirs:
        if not cdir.is_dir() or cdir.is_symlink():
            continue
        for child in list(cdir.iterdir()):
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(child, [cdir])
                if ok:
                    cache_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped cache item {child}: {exc}")
    if cache_sz:
        notes.append(f"Safe user caches: {fmt_bytes(cache_sz)}")

    uv_bin = discover_uv_bin(ctx.hp)
    if uv_bin and not ctx.dry_run:
        ctx.run([str(uv_bin), "cache", "prune"], timeout=120.0)
        notes.append("uv cache prune")

    if not ctx.dry_run:
        for repo in discover_primary_git_repos(ctx.hp):
            ctx.run(["git", "-C", str(repo), "worktree", "prune"], timeout=30.0)
        notes.append("Ran lossless git worktree prune across primary repos")

    return TaskResult(
        id="clean-safe-caches", layer="cleanup-safe", name="Trash, /var/tmp & safe user caches",
        status=(Status.AVAILABLE if ctx.dry_run else Status.CLEANED) if (reclaimed or notes) else Status.UP_TO_DATE,
        reclaimed_bytes=0 if ctx.dry_run else reclaimed,
        estimated_reclaim_bytes=reclaimed if ctx.dry_run else 0,
        notes=notes or ["Safe caches already clean"],
    )


def _find_workspace_cargo_tomls(hp: HostPaths, max_depth: int = 3) -> list[Path]:
    """Pruned os.walk for Cargo.toml files under Workspace (skips node_modules, .git, backups, lab-rust-migration)."""
    found: list[Path] = []
    if not hp.workspace.is_dir():
        return found
    skip_names = {".git", "node_modules", "target", "iphone-backup", "pi-backups", "lab-rust-migration"}
    base_depth = len(hp.workspace.parts)
    for dirpath, dirnames, filenames in os.walk(hp.workspace, followlinks=False):
        cur = Path(dirpath)
        depth = len(cur.parts) - base_depth
        if "Cargo.toml" in filenames and depth >= 1:
            found.append(cur / "Cargo.toml")
        if depth >= max_depth:
            dirnames[:] = []
            continue
        dirnames[:] = [
            d for d in sorted(dirnames)
            if d not in skip_names and not (cur / d).is_symlink()
        ]
    return found


def task_cleanup_deep_builds_and_worktrees(ctx: RunContext) -> TaskResult:
    """Tier 2 (deep): Clean+merged ephemeral & Workspace sibling worktrees, Claude run-tools/build (incl. subuid Podman VFS), old Antigravity brain Cargo targets, Workspace Rust target/, dev caches."""
    if _tier_rank(ctx.args.cleanup) < 2:
        return TaskResult(id="clean-deep", layer="cleanup-deep", name="Deep dev caches, build dirs & ephemeral worktrees", status=Status.SKIPPED, notes=[f"Skipped (--cleanup {ctx.args.cleanup})"])

    notes: list[str] = []
    reclaimed = 0
    scratch_age = float(getattr(ctx.args, "scratch_age", 7.0))

    # 1. Clean+merged ephemeral & Workspace sibling Git worktrees in allowlisted roots ONLY
    ephemeral_wt_roots: list[Path] = []
    if ctx.hp.claude_run_tools_build.is_dir() and not ctx.hp.claude_run_tools_build.is_symlink():
        ephemeral_wt_roots.append(ctx.hp.claude_run_tools_build)
    for pat in ("task22-integration.*", "g1-*"):
        for d in ctx.hp.cache.glob(pat):
            if d.is_dir() and not d.is_symlink():
                ephemeral_wt_roots.append(d)

    def _is_deep_wt_candidate(wp: Path) -> bool:
        if any(wp.is_relative_to(r.resolve()) for r in ephemeral_wt_roots if r.exists()):
            return True
        if wp.parent == ctx.hp.workspace and (wp.name.startswith("sigtunnel-") or wp.name.startswith(".task22-")):
            return True
        if wp.parent == ctx.hp.sigtunnel and wp.name.startswith(".lab-"):
            return True
        return False

    wt_allowed_roots = ephemeral_wt_roots + [ctx.hp.workspace, ctx.hp.sigtunnel]
    wt_removed = 0
    wt_skipped_dirty = 0
    wt_reclaimed = 0
    for repo in discover_primary_git_repos(ctx.hp):
        wts = _parse_worktree_list(ctx, repo)
        locked = {w["path"].resolve() for w in wts if w.get("locked") and w.get("path") and w["path"].exists()}
        for w in wts[1:]:
            wp: Path | None = w.get("path")
            if not wp or not wp.exists() or wp.is_symlink():
                continue
            try:
                w_real = wp.resolve(strict=True)
            except OSError:
                continue
            if not _is_deep_wt_candidate(w_real):
                continue
            code, _reason = _check_worktree_5_gates(ctx, w_real, repo, wt_allowed_roots, locked)
            if code != "ok":
                if code in ("dirty", "unmerged"):
                    wt_skipped_dirty += 1
                continue
            sz = apparent_size_bytes(w_real)
            if ctx.dry_run:
                wt_removed += 1
                wt_reclaimed += sz
                reclaimed += sz
            else:
                rm = ctx.run(["git", "-C", str(repo), "worktree", "remove", str(w_real)], timeout=180.0)
                if rm.returncode == 0:
                    wt_removed += 1
                    wt_reclaimed += sz
                    reclaimed += sz

    # Orphaned Workspace worktree dirs whose resolved .git gitdir no longer exists (>7d old)
    orphan_cnt = 0
    orphan_sz = 0
    for parent, prefixes in (
        (ctx.hp.workspace, ("sigtunnel-", ".task22-")),
        (ctx.hp.sigtunnel, (".lab-",)),
    ):
        if not parent.is_dir() or parent.is_symlink():
            continue
        for child in sorted(parent.iterdir()):
            if child.is_symlink() or not child.is_dir() or not any(child.name.startswith(px) for px in prefixes):
                continue
            if newest_mtime_age_days(child) < 7.0:
                continue
            gd = _resolve_worktree_gitdir(child)
            if gd is not None and "worktrees" in gd.parts and not gd.exists():
                try:
                    ok, sz, _ = ctx.cleaner.safe_delete(child, [parent])
                    if ok:
                        orphan_cnt += 1
                        orphan_sz += sz
                        reclaimed += sz
                except (ProtectedPathError, OSError) as exc:
                    ctx.console.debug(f"Skipped orphan worktree {child}: {exc}")
    if wt_removed or wt_skipped_dirty or orphan_cnt:
        notes.append(
            f"Workspace & build worktrees: {wt_removed} clean+merged ({fmt_bytes(wt_reclaimed)}), "
            f"{orphan_cnt} orphaned ({fmt_bytes(orphan_sz)}), {wt_skipped_dirty} dirty/unmerged protected"
        )

    # 2. Non-worktree ephemeral build scratch inside Claude run-tools/build (>= scratch_age, incl. subuid Podman VFS!)
    rtb = ctx.hp.claude_run_tools_build
    if rtb.is_dir() and not rtb.is_symlink():
        rtb_sz = 0
        rtb_cnt = 0
        for child in sorted(rtb.iterdir()):
            if child.is_symlink() or not child.is_dir() or (child / ".git").exists():
                continue
            if not any(child.name.startswith(p) for p in CLAUDE_BUILD_SCRATCH_PREFIXES):
                continue
            if newest_mtime_age_days(child) < scratch_age:
                continue
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(child, [rtb], allow_subuid=True)
                if ok:
                    rtb_sz += sz
                    reclaimed += sz
                    rtb_cnt += 1
            except (ProtectedPathError, OSError, RuntimeError) as exc:
                ctx.console.debug(f"Skipped {child}: {exc}")
        if rtb_cnt:
            notes.append(f"Claude run-tools/build scratch ({rtb_cnt} dirs): {fmt_bytes(rtb_sz)}")

    # 3. Old Antigravity brain/*/scratch Cargo target dirs ONLY (>= scratch_age, never active conversation!)
    brain_root = ctx.hp.antigravity_brain
    if brain_root.is_dir() and not brain_root.is_symlink():
        brain_sz = 0
        brain_cnt = 0
        deferred_brain_sz = 0
        for conv_dir in sorted(brain_root.iterdir()):
            if conv_dir.is_symlink() or not conv_dir.is_dir():
                continue
            scratch = conv_dir / "scratch"
            if not scratch.is_dir() or scratch.is_symlink():
                continue
            conv_age = newest_mtime_age_days(conv_dir)
            for child in sorted(scratch.iterdir()):
                if child.is_symlink() or not child.is_dir():
                    continue
                if not any(pat.match(child.name) for pat in BRAIN_SCRATCH_BUILD_PATTERNS):
                    continue
                age = newest_mtime_age_days(child)
                if conv_age < min(3.0, scratch_age) or age < scratch_age:
                    sz_defer = apparent_size_bytes(child)
                    if sz_defer >= 1024**3:
                        deferred_brain_sz += sz_defer
                    continue
                try:
                    ok, sz, _ = ctx.cleaner.safe_delete(child, [scratch], allow_subuid=True)
                    if ok:
                        brain_sz += sz
                        reclaimed += sz
                        brain_cnt += 1
                except (ProtectedPathError, OSError, RuntimeError) as exc:
                    ctx.console.debug(f"Skipped {child}: {exc}")
        if brain_cnt:
            notes.append(f"Antigravity brain/*/scratch Cargo targets ({brain_cnt}): {fmt_bytes(brain_sz)}")
        if deferred_brain_sz >= 1024**3:
            notes.append(f"Deferred recent brain/*/scratch Cargo targets (<{scratch_age:.0f}d): {fmt_bytes(deferred_brain_sz)} (override with --scratch-age)")

    # 4. Workspace Rust target/ dirs & JS/Python caches (pruned walk, skips lab-rust-migration)
    min_age = float(ctx.args.target_age)
    tgt_sz = 0
    tgt_cnt = 0
    for cargo_toml in _find_workspace_cargo_tomls(ctx.hp, max_depth=3):
        tdir = cargo_toml.parent / "target"
        if not tdir.is_dir() or tdir.is_symlink():
            continue
        if newest_mtime_age_days(tdir) < min_age:
            continue
        try:
            ok, sz, _ = ctx.cleaner.safe_delete(tdir, [cargo_toml.parent])
            if ok:
                tgt_sz += sz
                reclaimed += sz
                tgt_cnt += 1
        except (ProtectedPathError, OSError) as exc:
            ctx.console.debug(f"Skipped {tdir}: {exc}")
    if tgt_cnt:
        notes.append(f"Workspace Rust target/ ({tgt_cnt} dirs, >={min_age:.0f}d): {fmt_bytes(tgt_sz)}")

    ws_cache_sz = 0
    for cpath in (ctx.hp.sigtunnel / ".pytest_cache", ctx.hp.sigtunnel / ".ruff_cache"):
        if cpath.is_dir() and not cpath.is_symlink():
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(cpath, [ctx.hp.sigtunnel])
                if ok:
                    ws_cache_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped {cpath}: {exc}")
    for nm_cache in ctx.hp.sigtunnel.glob("*/node_modules/.cache"):
        if nm_cache.is_dir() and not nm_cache.is_symlink():
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(nm_cache, [nm_cache.parent])
                if ok:
                    ws_cache_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped {nm_cache}: {exc}")
    if ws_cache_sz:
        notes.append(f"Workspace .pytest_cache/.ruff_cache/node_modules/.cache: {fmt_bytes(ws_cache_sz)}")

    # 5. Deep dev caches & ~/.tmp_op, ~/.tmp_v2, ~/.t-audit (>=3d) + /var/tmp/buildah-cache-<uid>
    deep_dirs: list[tuple[Path, bool]] = [
        (ctx.hp.home / ".cargo" / "registry" / "cache", False),
        (ctx.hp.home / ".cargo" / "registry" / "src", False),
        (ctx.hp.cache / "pre-commit", False),
        (ctx.hp.cache / "sigtunnel-ci", False),
        (ctx.hp.cache / "puppeteer", False),
        (ctx.hp.cache / "dotslash", False),
        (ctx.hp.home / ".tmp_op", True),
        (ctx.hp.home / ".tmp_v2", True),
        (ctx.hp.home / ".t-audit", True),
    ]
    if not is_process_running("/java") and not is_process_running("gradle"):
        deep_dirs.append((ctx.hp.home / ".gradle" / "caches", False))

    bcache = Path(f"/var/tmp/buildah-cache-{os.getuid()}")
    if bcache.is_dir() and not bcache.is_symlink() and newest_mtime_age_days(bcache) >= 1.0 and not is_process_running("buildah") and not is_process_running("podman"):
        deep_dirs.append((bcache, True))

    dev_sz = 0
    for target, allow_subuid in deep_dirs:
        if not target.is_dir() or target.is_symlink():
            continue
        if target.name in (".tmp_op", ".tmp_v2", ".t-audit") and newest_mtime_age_days(target) < 3.0:
            continue
        for child in list(target.iterdir()):
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(child, [target], allow_subuid=allow_subuid)
                if ok:
                    dev_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError, RuntimeError) as exc:
                ctx.console.debug(f"Skipped {child}: {exc}")
    if dev_sz:
        notes.append(f"Deep dev caches & ~/.tmp_* dirs: {fmt_bytes(dev_sz)}")

    npm_bin = ctx.hp.local_bin / "npm"
    if npm_bin.exists() and not ctx.dry_run:
        ctx.run([str(npm_bin), "cache", "clean", "--force"], timeout=120.0)
        notes.append("npm cache clean --force")

    snap = snapshot_disk(ctx.env)
    if (
        snap.btrfs_allocated_bytes is not None
        and snap.btrfs_used_bytes is not None
        and snap.btrfs_total_bytes is not None
        and snap.btrfs_unallocated_bytes is not None
    ):
        gap = snap.btrfs_allocated_bytes - snap.btrfs_used_bytes
        unalloc_ratio = snap.btrfs_unallocated_bytes / max(1, snap.btrfs_total_bytes)
        if unalloc_ratio < 0.15 or gap > 200 * 1024**3:
            if ctx.dry_run:
                notes.append(f"[dry-run] Would run filtered Btrfs balance (-dusage=10 -dlimit=20; gap={fmt_bytes(gap)})")
            elif ctx.sudo.available:
                bal = ctx.run(["sudo", "btrfs", "balance", "start", "-dusage=10", "-dlimit=20", "/"], timeout=600.0)
                if bal.returncode == 0:
                    notes.append("Ran filtered Btrfs balance (-dusage=10 -dlimit=20)")

    return TaskResult(
        id="clean-deep", layer="cleanup-deep", name="Deep dev caches, build dirs & ephemeral worktrees",
        status=(Status.AVAILABLE if ctx.dry_run else Status.CLEANED) if (reclaimed or notes) else Status.UP_TO_DATE,
        reclaimed_bytes=0 if ctx.dry_run else reclaimed,
        estimated_reclaim_bytes=reclaimed if ctx.dry_run else 0,
        notes=notes or ["No deep targets eligible"],
    )


def task_cleanup_aggressive(ctx: RunContext) -> TaskResult:
    """Tier 3 (aggressive — explicit opt-in only): lab-rust-migration hidden scratch, old kernels (keep>=2), installer-only Downloads (>30d)."""
    if _tier_rank(ctx.args.cleanup) < 3:
        return TaskResult(id="clean-aggressive", layer="cleanup-aggressive", name="Aggressive reclamation (opt-in)", status=Status.SKIPPED, notes=[f"Skipped (--cleanup {ctx.args.cleanup})"])

    notes: list[str] = []
    errors: list[str] = []
    reclaimed = 0
    scratch_age = float(getattr(ctx.args, "scratch_age", 7.0))

    # 1. lab-rust-migration HIDDEN scratch dirs ONLY (preserves all durable evidence & prod-release worktrees!)
    lrm = ctx.hp.lab_rust_migration
    if lrm.is_dir() and not lrm.is_symlink():
        lrm_sz = 0
        deferred_lrm_sz = 0
        for hidden_name in (".tmp", ".preflight", ".review_snaps", ".stage_a", ".reviews"):
            cand = lrm / hidden_name
            if not cand.is_dir() or cand.is_symlink():
                continue
            if newest_mtime_age_days(cand) < scratch_age:
                sz_def = apparent_size_bytes(cand)
                if sz_def >= 1024**3:
                    deferred_lrm_sz += sz_def
                continue
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(cand, [lrm], allow_subuid=True)
                if ok:
                    lrm_sz += sz
                    reclaimed += sz
            except (ProtectedPathError, OSError, RuntimeError) as exc:
                notes.append(f"Skipped {hidden_name}: {exc}")
        if lrm_sz:
            notes.append(f"lab-rust-migration hidden scratch (evidence preserved): {fmt_bytes(lrm_sz)}")
        if deferred_lrm_sz >= 1024**3:
            notes.append(f"Deferred recent lab-rust-migration scratch (<{scratch_age:.0f}d): {fmt_bytes(deferred_lrm_sz)} (override with --scratch-age)")

    # 2. Old kernel pruning (keep >= 2 regular kernels + rescue; never remove running uname -r)
    k_p = ctx.run(["rpm", "-q", "kernel-core", "--qf", "%{VERSION}-%{RELEASE}.%{ARCH}\n"], timeout=15.0)
    if k_p.returncode == 0:
        kernels = sorted([l.strip() for l in k_p.stdout.splitlines() if l.strip()], key=parse_version_tuple)
        running_k = os.uname().release
        if len(kernels) > 2 and running_k in kernels[-2:]:
            if ctx.dry_run:
                notes.append(f"[dry-run] Would prune {len(kernels) - 2} old kernel(s) keeping {kernels[-2:]}")
            elif ctx.sudo.available:
                rm_k = ctx.run(
                    ["sudo", "dnf5", "remove", "-y", "--oldinstallonly", "--limit=2"],
                    timeout=300.0,
                )
                if rm_k.returncode != 0:
                    errors.append(f"dnf5 old kernel removal failed: {rm_k.stderr.strip()[:140]}")
                else:
                    notes.append(f"Pruned {len(kernels) - 2} old kernel(s) (kept 2 + rescue)")
            else:
                ctx.sudo.add_manual_command("sudo dnf5 remove -y --oldinstallonly --limit=2")
                notes.append("Old kernel pruning skipped (no sudo)")

    # 3. Installer-only Downloads pruning (>30d, strictly {.rpm, .deb, .AppImage, .iso})
    dl = ctx.hp.downloads
    if dl.is_dir() and not dl.is_symlink():
        dl_sz = 0
        dl_cnt = 0
        for item in sorted(dl.iterdir()):
            if not item.is_file() or item.is_symlink():
                continue
            if item.suffix.lower() not in DOWNLOADS_INSTALLER_EXTS:
                continue
            if path_age_days(item) < 30.0:
                continue
            try:
                ok, sz, _ = ctx.cleaner.safe_delete(item, [dl])
                if ok:
                    dl_sz += sz
                    reclaimed += sz
                    dl_cnt += 1
            except (ProtectedPathError, OSError) as exc:
                ctx.console.debug(f"Skipped download {item}: {exc}")
        if dl_cnt:
            notes.append(f"Downloads installers (>30d, {dl_cnt} files): {fmt_bytes(dl_sz)}")

    if errors:
        return TaskResult(
            id="clean-aggressive", layer="cleanup-aggressive", name="Aggressive reclamation (opt-in)",
            status=Status.FAILED, requires_sudo=True, reclaimed_bytes=reclaimed, notes=notes,
            error="; ".join(errors),
        )
    return TaskResult(
        id="clean-aggressive", layer="cleanup-aggressive", name="Aggressive reclamation (opt-in)",
        status=(Status.AVAILABLE if ctx.dry_run else Status.CLEANED) if (reclaimed or notes) else Status.UP_TO_DATE,
        requires_sudo=True,
        reclaimed_bytes=0 if ctx.dry_run else reclaimed,
        estimated_reclaim_bytes=reclaimed if ctx.dry_run else 0,
        notes=notes or ["No aggressive targets eligible"],
    )


# ---------------------------------------------------------------------------
# Task Registry, DAG Execution & Reporting
# ---------------------------------------------------------------------------

def build_task_registry() -> list[TaskSpec]:
    return [
        # Phase 1: Privileged System, Drivers & Local RPMs (strictly serial)
        TaskSpec("dnf", "system", "Fedora DNF5 packages", 1, True, task_dnf_upgrade),
        TaskSpec("akmods", "drivers", "NVIDIA akmod kernel module", 1, True, task_akmods_nvidia),
        TaskSpec("displaylink", "drivers", "DisplayLink RPM & EVDI DKMS", 1, True, task_displaylink_evdi),
        TaskSpec("claude-desktop", "apps-rpm", "Claude Desktop (repackaged RPM)", 1, True, task_claude_desktop),
        TaskSpec("fwupd", "drivers", "LVFS hardware firmware", 1, True, task_fwupd),
        TaskSpec("flatpak-system", "flatpak", "Flatpak (system)", 1, True, task_flatpak_system),
        TaskSpec("needs-restarting", "system", "Reboot & service restart check", 1, False, task_needs_restarting),
        # Phase 2: User-space (Rust chain serialized, rest bounded concurrent)
        TaskSpec("rustup", "runtimes", "Rustup & toolchains", 2, False, task_rust_toolchain),
        TaskSpec("cargo-deny", "runtimes", "cargo-deny", 2, False, task_cargo_deny),
        TaskSpec("kani", "runtimes", "Kani Rust Verifier", 2, False, task_kani),
        TaskSpec("verus", "runtimes", "Verus verifier", 2, False, task_verus),
        TaskSpec("nodejs", "runtimes", "Node.js LTS & global npm", 2, False, task_node_and_npm),
        TaskSpec("uv-python", "runtimes", "uv & managed Python", 2, False, task_uv_and_python),
        TaskSpec("flatpak-user", "flatpak", "Flatpak (user)", 2, False, task_flatpak_user),
        TaskSpec("gnome-extensions", "desktop", "GNOME Shell extensions (EGO)", 2, False, task_gnome_extensions),
        TaskSpec("aws-cli", "clis", "AWS CLI v2", 2, False, task_aws_cli),
        TaskSpec("gcloud", "clis", "Google Cloud SDK", 2, False, task_gcloud),
        TaskSpec("gh", "clis", "GitHub CLI (gh)", 2, False, task_gh_cli),
        TaskSpec("android-sdk", "clis", "Android SDK & CLI", 2, False, task_android_sdk),
        TaskSpec("claude", "ai-tools", "Claude Code CLI", 2, False, task_claude_cli),
        TaskSpec("codex", "ai-tools", "Codex CLI", 2, False, task_codex_cli),
        TaskSpec("agy", "ai-tools", "Antigravity CLI (agy)", 2, False, task_agy_cli),
        TaskSpec("antigravity-ide", "ai-tools", "Antigravity Desktop IDE", 2, False, task_antigravity_desktop),
        TaskSpec("ai-memory", "ai-tools", "ai-memory", 2, False, task_ai_memory),
        TaskSpec("rex", "ai-tools", "Rex multiplexer", 2, False, task_rex),
        TaskSpec("rex-rune", "ai-tools", "Rex Rune", 2, False, task_rex_rune),
        TaskSpec("signal", "apps-manual", "Signal Desktop (AppImage)", 2, False, task_signal_desktop),
        TaskSpec("postman", "apps-manual", "Postman", 2, False, task_postman),
        TaskSpec("kitty", "apps-manual", "Kitty terminal", 2, False, task_kitty),
        # Phase 3: Git Repos & Post-Pull Sync Hooks (serial after git-repos)
        TaskSpec("git-repos", "code", "Primary Git repositories", 3, False, task_git_repos),
        TaskSpec("ai-skills", "code", "Agent skills sync", 3, False, task_ai_skills),
        TaskSpec("ai-tracker", "code", "AI Tracker (CLI + GNOME ext)", 3, False, task_ai_tracker),
        # Phase 4: NVMe Space Reclamation (strictly serial for clean byte accounting)
        TaskSpec("clean-system", "cleanup-safe", "System caches, journal, Flatpak unused & TRIM", 4, True, task_cleanup_system_caches, is_cleanup=True),
        TaskSpec("clean-podman", "cleanup-safe", "Podman images, containers & volumes", 4, False, task_cleanup_podman, is_cleanup=True),
        TaskSpec("clean-versions", "cleanup-safe", "Superseded tool versions & staging", 4, False, task_cleanup_versioned_tools, is_cleanup=True),
        TaskSpec("clean-safe-caches", "cleanup-safe", "Trash, /var/tmp & safe user caches", 4, False, task_cleanup_safe_caches_and_tmp, is_cleanup=True),
        TaskSpec("clean-deep", "cleanup-deep", "Deep dev caches, build dirs & ephemeral worktrees", 4, True, task_cleanup_deep_builds_and_worktrees, is_cleanup=True),
        TaskSpec("clean-aggressive", "cleanup-aggressive", "Aggressive reclamation (opt-in)", 4, True, task_cleanup_aggressive, is_cleanup=True),
    ]


def _execute_task(ctx: RunContext, spec: TaskSpec) -> TaskResult:
    t0 = time.monotonic()
    ctx.console.info(f"  -> [{spec.layer}] {spec.name}...")
    try:
        res = spec.fn(ctx)
        res.duration_s = time.monotonic() - t0
        return res
    except Exception as exc:
        return TaskResult(
            id=spec.id, layer=spec.layer, name=spec.name,
            status=Status.FAILED, duration_s=time.monotonic() - t0,
            requires_sudo=spec.requires_sudo, error=f"{type(exc).__name__}: {exc}",
        )


def _valid_filter_tokens(registry: list[TaskSpec]) -> set[str]:
    tokens = {"cleanup"}
    for spec in registry:
        tokens.add(spec.id.lower())
        tokens.add(spec.layer.lower())
    return tokens


def select_tasks(registry: list[TaskSpec], args: argparse.Namespace) -> list[TaskSpec]:
    only = {x.strip().lower() for x in (args.only or "").split(",") if x.strip()}
    skip = {x.strip().lower() for x in (args.skip or "").split(",") if x.strip()}
    valid = _valid_filter_tokens(registry)
    unknown = sorted(only - valid)
    if unknown:
        raise ValueError(f"Unknown --only token(s): {', '.join(unknown)} (run --list to view valid IDs/layers)")

    selected: list[TaskSpec] = []
    for spec in registry:
        if args.cleanup_only and not spec.is_cleanup:
            continue
        if (args.no_cleanup or args.cleanup == "none") and spec.is_cleanup:
            continue
        if spec.is_cleanup:
            if spec.id == "clean-deep" and _tier_rank(args.cleanup) < 2 and "clean-deep" not in only:
                continue
            if spec.id == "clean-aggressive" and _tier_rank(args.cleanup) < 3 and "clean-aggressive" not in only:
                continue
        tokens = {spec.id.lower(), spec.layer.lower()}
        if spec.is_cleanup:
            tokens.add("cleanup")
        if only and not (tokens & only):
            continue
        if skip and (tokens & skip):
            continue
        selected.append(spec)
    return selected


def render_summary(
    console: Console,
    results: list[TaskResult],
    ctx: RunContext,
    disk_before: DiskSnapshot,
    disk_after: DiskSnapshot,
) -> None:
    if console.json_mode:
        return
    print()
    print(console.bold("=" * 98))
    mode_lbl = "DRY-RUN / CHECK" if ctx.dry_run else f"LIVE (cleanup={ctx.args.cleanup})"
    print(console.bold(f"  WORKSTATION UPDATE & NVME RECLAMATION SUMMARY  [{mode_lbl}]"))
    print(console.bold("=" * 98))
    hdr = f"  {'Layer':<18} {'Component':<42} {'Status':<11} {'Before -> After':<24} {'Time':>6}"
    print(console.bold(hdr))
    print("  " + "-" * 94)
    for r in results:
        ba = r.before if r.before == r.after else f"{r.before} -> {r.after}"
        if r.reclaimed_bytes > 0:
            ba = f"reclaimed {fmt_bytes(r.reclaimed_bytes)}"
        elif r.estimated_reclaim_bytes > 0:
            ba = f"~{fmt_bytes(r.estimated_reclaim_bytes)} est."
        ba_trim = (ba[:21] + "...") if len(ba) > 24 else ba
        badge = console.status_badge(r.status)
        pad = 11 - len(r.status.value)
        print(f"  {r.layer:<18} {r.name[:42]:<42} {badge}{' ' * max(0, pad)} {ba_trim:<24} {r.duration_s:>5.1f}s")
        for note in r.notes[:4]:
            print(console.dim(f"      - {note}"))
        if r.error:
            print(console.red(f"      ! {r.error}"))

    net_root = disk_after.root_avail_bytes - disk_before.root_avail_bytes
    net_boot = disk_after.boot_avail_bytes - disk_before.boot_avail_bytes
    est_total = sum(r.estimated_reclaim_bytes for r in results)
    app_total = sum(r.reclaimed_bytes for r in results)
    print()
    print(console.bold("  NVMe Storage Accounting:"))
    if ctx.dry_run:
        print(f"    / (Btrfs):     currently {fmt_bytes(disk_before.root_avail_bytes)} available (dry-run: 0 bytes modified)")
        if disk_before.btrfs_used_bytes is not None:
            print(f"    Btrfs phys:    currently {fmt_bytes(disk_before.btrfs_used_bytes)} physical used")
        print(f"    /boot (ext4):  currently {fmt_bytes(disk_before.boot_avail_bytes)} available")
        print(f"    Estimated apparent reclaimable: ~{fmt_bytes(est_total)}")
    else:
        print(
            f"    / (Btrfs):     avail {fmt_bytes(disk_before.root_avail_bytes)} -> "
            f"{fmt_bytes(disk_after.root_avail_bytes)}  (net delta: {fmt_bytes(net_root)})"
        )
        if disk_before.btrfs_used_bytes is not None and disk_after.btrfs_used_bytes is not None:
            b_reclaimed = disk_before.btrfs_used_bytes - disk_after.btrfs_used_bytes
            print(
                f"    Btrfs phys:    used  {fmt_bytes(disk_before.btrfs_used_bytes)} -> "
                f"{fmt_bytes(disk_after.btrfs_used_bytes)}  (freed: {fmt_bytes(b_reclaimed)})"
            )
        print(
            f"    /boot (ext4):  avail {fmt_bytes(disk_before.boot_avail_bytes)} -> "
            f"{fmt_bytes(disk_after.boot_avail_bytes)}  (net delta: {fmt_bytes(net_boot)})"
        )
        print(f"    Reported apparent cleaned:      ~{fmt_bytes(app_total)}")

    if ctx.reboot_required or ctx.services_to_restart or ctx.action_notices or ctx.sudo.manual_commands:
        print()
        print(console.bold(console.yellow("  Action Required / Notices:")))
        if ctx.reboot_required:
            print(console.red("    * REBOOT RECOMMENDED: " + "; ".join(ctx.reboot_reasons)))
        for svc in ctx.services_to_restart:
            print(console.yellow(f"    * Service restart suggested: {svc}"))
        for n in ctx.action_notices:
            print(f"    * {n}")
        if ctx.sudo.manual_commands:
            print(console.cyan("    * Privileged commands skipped (--no-sudo / non-TTY):"))
            for mc in ctx.sudo.manual_commands:
                print(f"        {mc}")
    if console.log_path:
        print(console.dim(f"\n  Full log saved to: {console.log_path}"))
    print(console.bold("=" * 98))


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="update.py",
        description="Ultimate Fedora Workstation Updater & 3-Tier NVMe Space Reclamation Tool.",
    )
    p.add_argument("--check", "--dry-run", dest="dry_run", action="store_true",
                   help="Read-only audit: inspect available updates & reclaimable space with zero mutations.")
    p.add_argument("--cleanup", choices=("none", "safe", "deep", "aggressive"), default="deep",
                   help="NVMe cleanup tier (default: deep — reclaims full regenerable storage & clean+merged workspace worktrees).")
    p.add_argument("--no-cleanup", action="store_true", help="Skip all cleanup tasks (alias for --cleanup none).")
    p.add_argument("--cleanup-only", action="store_true", help="Skip update tasks and run cleanup tasks only.")
    p.add_argument("--confirm-aggressive", action="store_true",
                   help="Required confirmation for --cleanup aggressive in non-interactive mode.")
    p.add_argument("--only", type=str, default="", help="Comma-separated layers or task IDs to include.")
    p.add_argument("--skip", type=str, default="", help="Comma-separated layers or task IDs to exclude.")
    p.add_argument("--list", action="store_true", help="List all task IDs, layers, and sudo requirements, then exit.")
    p.add_argument("--no-sudo", action="store_true", help="Skip privileged steps and print manual sudo commands.")
    p.add_argument("-y", "--yes", action="store_true", help="Non-interactive yes for standard prompts.")
    p.add_argument("--restart-services", action="store_true",
                   help="Restart active claude/agy remote-control user services after upgrades.")
    p.add_argument("--force-gui-replace", action="store_true",
                   help="Replace Antigravity/Postman/Signal binaries even if process appears running.")
    p.add_argument("--force-ai-tracker", action="store_true",
                   help="Rebuild and reinstall ai-tracker-fedora-linux even if git HEAD did not change.")
    p.add_argument("--node-major", type=int, default=None,
                   help="Override Node.js major LTS pin (default: auto from workspace .tool-versions or 24).")
    p.add_argument("--target-age", type=float, default=3.0,
                   help="Minimum age in days before Tier 2 removes Workspace Rust target/ dirs (default: 3).")
    p.add_argument("--scratch-age", type=float, default=7.0,
                   help="Minimum age in days before Tier 2/3 removes scratch/Cargo build caches (default: 7).")
    p.add_argument("--podman-image-age", type=float, default=7.0,
                   help="Minimum age in days for Tier 2 pruning of non-CI unused Podman images (default: 7).")
    p.add_argument("--workers", type=int, default=4, help="Max concurrent workers for user-space & git tasks (default: 4).")
    p.add_argument("--timeout-scale", type=float, default=1.0, help="Multiply command timeouts by factor (default: 1.0).")
    p.add_argument("--json", dest="json_stdout", action="store_true", help="Emit structured JSON report to stdout.")
    p.add_argument("--stream", action="store_true",
                   help="Emit newline-delimited JSON (NDJSON) progress snapshots as each task finishes (for AI Updater UI).")
    p.add_argument("--snapshot-file", type=str, default="",
                   help="Write final JSON snapshot to PATH (default in --stream or live mode: ~/.cache/ai-updater/last-snapshot.json; 'none' disables).")
    p.add_argument("--json-report", type=str, default="", help="Write structured JSON report to file PATH.")
    p.add_argument("--log-file", type=str, default="",
                   help="Log file path (default: ~/.local/state/update-py/runs/<ts>.log in live mode; none in --dry-run).")
    p.add_argument("--exit-code-on-updates", action="store_true",
                   help="In --check mode, exit 10 if updates or reclaimable items are available.")
    p.add_argument("-v", "--verbose", action="store_true", help="Verbose command logging.")
    p.add_argument("-q", "--quiet", action="store_true", help="Minimal output (summary & errors only).")
    p.add_argument("--no-color", action="store_true", help="Disable ANSI colors.")
    p.add_argument("--version", action="version", version=f"update.py {SCRIPT_VERSION}")
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    registry = build_task_registry()
    if args.list:
        print(f"{'ID':<20} {'Layer':<18} {'Phase':<6} {'Sudo':<6} Name")
        print("-" * 82)
        for s in registry:
            print(f"{s.id:<20} {s.layer:<18} {s.phase:<6} {'yes' if s.requires_sudo else 'no':<6} {s.name}")
        return EXIT_OK

    # Gate S4: Never run the whole script as root (prevents root-owned files in $HOME)
    if os.geteuid() == 0:
        print(
            "[ERROR] Do not run update.py directly as root (sudo python3 update.py).\n"
            "        Run as your regular user; update.py elevates only specific system commands via sudo.",
            file=sys.stderr,
        )
        return EXIT_FATAL

    try:
        selected = select_tasks(registry, args)
    except ValueError as exc:
        print(f"[ERROR] {exc}", file=sys.stderr)
        return EXIT_FATAL

    # Enforce Tier 3 aggressive confirmation gate even when targeted via --only clean-aggressive
    selected_ids = {s.id for s in selected}
    needs_aggressive_gate = (
        (args.cleanup == "aggressive" or "clean-aggressive" in selected_ids)
        and not args.dry_run
        and not args.no_cleanup
    )
    if "clean-aggressive" in selected_ids and args.cleanup != "aggressive":
        print(
            "[ERROR] Task 'clean-aggressive' requires --cleanup aggressive (plus --confirm-aggressive non-interactively).",
            file=sys.stderr,
        )
        return EXIT_FATAL
    if needs_aggressive_gate:
        if not args.confirm_aggressive:
            if not sys.stdin.isatty():
                print(
                    "[ERROR] --cleanup aggressive requires --confirm-aggressive in non-interactive mode.",
                    file=sys.stderr,
                )
                return EXIT_FATAL
            resp = input(
                "Type AGGRESSIVE to confirm Tier 3 cleanup "
                "(lab-rust-migration scratch, old kernels keep>=2, >30d Downloads installers): "
            ).strip()
            if resp != "AGGRESSIVE":
                print("Aborted Tier 3 aggressive cleanup.", file=sys.stderr)
                return EXIT_FATAL

    hp = HostPaths.for_home()
    env = build_canonical_env(hp)
    os_rel = parse_os_release()

    # Log file resolution: zero disk writes by default in --dry-run unless --log-file explicitly given
    log_path: Path | None
    if args.log_file.lower() == "none":
        log_path = None
    elif args.log_file:
        log_path = Path(args.log_file).expanduser()
    elif args.dry_run:
        log_path = None
    else:
        ts = datetime.now().strftime("%Y%m%d-%H%M%S")
        log_path = hp.local_state / "update-py" / "runs" / f"{ts}.log"

    stream_mode = bool(getattr(args, "stream", False))
    json_quiet = bool(args.json_stdout or stream_mode)
    use_color = (not args.no_color) and (not os.environ.get("NO_COLOR")) and sys.stdout.isatty()
    console = Console(
        use_color=use_color,
        quiet=args.quiet,
        verbose=args.verbose,
        json_mode=json_quiet,
        log_path=log_path,
    )

    # Gate S6: Single-instance concurrency lock
    lock = InstanceLock()
    if not lock.acquire():
        console.err(f"Another instance of update.py is already running (lock: {lock.path}).")
        console.close()
        return EXIT_LOCKED

    def _sig_handler(signum: int, _frame: Any) -> None:
        lock.release()
        console.close()
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGINT, _sig_handler)
    signal.signal(signal.SIGTERM, _sig_handler)

    try:
        if not selected:
            console.warn("No tasks matched the provided filters.")
            return EXIT_OK

        sudo = SudoSession(console, enabled=(not args.no_sudo and not args.dry_run))
        priv_names = [s.id for s in selected if s.requires_sudo]
        if priv_names and not args.dry_run and not args.no_sudo:
            sudo.acquire(priv_names)

        cleaner = SafeCleaner(
            build_protected_paths(hp),
            env=env,
            console=console,
            dry_run=args.dry_run,
        )
        ctx = RunContext(
            args=args, hp=hp, os_release=os_rel, env=env,
            console=console, sudo=sudo, cleaner=cleaner,
            dry_run=args.dry_run, timeout_scale=max(0.1, float(args.timeout_scale)),
        )

        mode_str = "CHECK / DRY-RUN" if args.dry_run else f"UPDATE + CLEANUP ({args.cleanup})"
        console.info(console.bold(f"==> update.py v{SCRIPT_VERSION} [{mode_str}] ({len(selected)} tasks)"))
        disk_before = snapshot_disk(env)

        stream_lock = threading.Lock()
        completed_by_id: dict[str, TaskResult] = {}
        selected_order = [s.id for s in selected]

        def _build_report_dict(
            cur_results: list[TaskResult],
            cur_disk_after: DiskSnapshot,
            pending_ids: list[str],
        ) -> dict[str, Any]:
            c_counts: dict[str, int] = {}
            for item in cur_results:
                c_counts[item.status.value] = c_counts.get(item.status.value, 0) + 1
            return {
                "schema_version": SCHEMA_VERSION,
                "script_version": SCRIPT_VERSION,
                "timestamp_utc": datetime.now(timezone.utc).isoformat(),
                "generated_at": time.time(),
                "host": os.uname().nodename,
                "os_name": os_rel.get("PRETTY_NAME", "Fedora Linux"),
                "kernel_running": os.uname().release,
                "mode": "dry-run" if args.dry_run else "live",
                "cleanup_tier": args.cleanup if not args.no_cleanup else "none",
                "pending": pending_ids,
                "reboot_required": ctx.reboot_required,
                "reboot_reasons": list(ctx.reboot_reasons),
                "services_to_restart": list(ctx.services_to_restart),
                "action_notices": list(ctx.action_notices),
                "manual_sudo_commands": list(sudo.manual_commands),
                "summary_counts": c_counts,
                "disk_before": disk_before.to_dict(),
                "disk_after": cur_disk_after.to_dict(),
                "net_root_reclaimed_bytes": 0 if args.dry_run else (cur_disk_after.root_avail_bytes - disk_before.root_avail_bytes),
                "net_boot_reclaimed_bytes": 0 if args.dry_run else (cur_disk_after.boot_avail_bytes - disk_before.boot_avail_bytes),
                "results": [item.to_dict() for item in cur_results],
            }

        def _emit_stream_frame(final_disk: DiskSnapshot | None = None) -> None:
            if not stream_mode:
                return
            with stream_lock:
                ordered = [completed_by_id[tid] for tid in selected_order if tid in completed_by_id]
                pending = [tid for tid in selected_order if tid not in completed_by_id]
                frame = _build_report_dict(ordered, final_disk or disk_before, pending)
                try:
                    sys.stdout.write(json.dumps(frame, separators=(",", ":")) + "\n")
                    sys.stdout.flush()
                except BrokenPipeError:
                    pass

        def _record_and_stream(res: TaskResult) -> TaskResult:
            with stream_lock:
                completed_by_id[res.id] = res
            _emit_stream_frame()
            return res

        # Immediate first frame in --stream mode so the GNOME widget renders disk rings & pending state in ~10ms
        _emit_stream_frame()

        results: list[TaskResult] = []

        if args.dry_run and stream_mode and max(1, int(args.workers)) > 1:
            # In read-only --check --stream mode, run all read-only probes concurrently for instant progressive UI updates
            p_workers = max(2, min(int(args.workers) + 2, 8))
            with concurrent.futures.ThreadPoolExecutor(max_workers=p_workers) as pool:
                futs = [pool.submit(_execute_task, ctx, spec) for spec in selected]
                for fut in concurrent.futures.as_completed(futs):
                    _record_and_stream(fut.result())
            results = [completed_by_id[tid] for tid in selected_order if tid in completed_by_id]
        else:
            # Phase 1: Privileged system/drivers (strictly serial)
            for spec in [s for s in selected if s.phase == 1]:
                results.append(_record_and_stream(_execute_task(ctx, spec)))

            # Phase 2: User-space (Rust chain serialized, rest bounded concurrent)
            p2 = [s for s in selected if s.phase == 2]
            rust_ids = {"rustup", "cargo-deny", "kani", "verus"}
            rust_chain = [s for s in p2 if s.id in rust_ids]
            other_p2 = [s for s in p2 if s.id not in rust_ids]

            def _run_chain(chain: list[TaskSpec]) -> list[TaskResult]:
                return [_record_and_stream(_execute_task(ctx, s)) for s in chain]

            p2_workers = max(1, int(args.workers))
            if p2_workers == 1:
                for spec in p2:
                    results.append(_record_and_stream(_execute_task(ctx, spec)))
            else:
                p2_map: dict[str, TaskResult] = {}
                with concurrent.futures.ThreadPoolExecutor(max_workers=p2_workers) as pool:
                    futs_p2: list[concurrent.futures.Future[Any]] = []
                    if rust_chain:
                        futs_p2.append(pool.submit(_run_chain, rust_chain))
                    for spec in other_p2:
                        futs_p2.append(pool.submit(lambda sp=spec: _record_and_stream(_execute_task(ctx, sp))))
                    for fut in concurrent.futures.as_completed(futs_p2):
                        out = fut.result()
                        if isinstance(out, list):
                            for item in out:
                                p2_map[item.id] = item
                        else:
                            p2_map[out.id] = out
                for spec in p2:
                    if spec.id in p2_map:
                        results.append(p2_map[spec.id])

            # Phase 3: Git repos & post-pull sync hooks (serial)
            for spec in [s for s in selected if s.phase == 3]:
                results.append(_record_and_stream(_execute_task(ctx, spec)))

            # Phase 4: NVMe cleanup engine (serial for accurate accounting)
            for spec in [s for s in selected if s.phase == 4]:
                results.append(_record_and_stream(_execute_task(ctx, spec)))

        if not args.dry_run:
            try:
                os.sync()
            except OSError:
                pass
        disk_after = snapshot_disk(env)

        render_summary(console, results, ctx, disk_before, disk_after)

        report = _build_report_dict(results, disk_after, [])
        counts = report["summary_counts"]

        # Persist cached snapshot for AI Updater UI ONLY in --stream mode, explicit --snapshot-file,
        # or live (non-dry-run) runs — keeping plain --dry-run 100% zero-mutation!
        snap_arg = str(getattr(args, "snapshot_file", "") or "")
        snap_path: Path | None = None
        if snap_arg.lower() == "none":
            snap_path = None
        elif snap_arg:
            snap_path = Path(snap_arg).expanduser()
        elif stream_mode or not args.dry_run:
            xdg_cache = Path(os.environ.get("XDG_CACHE_HOME") or (hp.home / ".cache"))
            snap_path = xdg_cache / "ai-updater" / "last-snapshot.json"

        if snap_path is not None:
            try:
                snap_path.parent.mkdir(parents=True, exist_ok=True)
                snap_tmp = snap_path.parent / f".upd-snap.{_tmp_tag()}.tmp"
                snap_tmp.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
                os.replace(snap_tmp, snap_path)
            except OSError as exc:
                console.debug(f"Could not save UI snapshot {snap_path}: {exc}")

        if args.json_report:
            rp = Path(args.json_report).expanduser()
            rp.parent.mkdir(parents=True, exist_ok=True)
            rp.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.json_stdout and not stream_mode:
            print(json.dumps(report, indent=2))

        failed_cnt = counts.get(Status.FAILED.value, 0)
        if failed_cnt > 0:
            return EXIT_PARTIAL
        if args.dry_run and args.exit_code_on_updates and counts.get(Status.AVAILABLE.value, 0) > 0:
            return EXIT_UPDATES_AVAILABLE
        return EXIT_OK
    finally:
        lock.release()
        console.close()


if __name__ == "__main__":
    raise SystemExit(main())
