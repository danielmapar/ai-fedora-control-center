#!/usr/bin/env bash
# Black-box integration & security contract tests for compiled Rust binaries:
#   - target/release/ai-control-updater
#   - target/release/ai-control-hw (if built)
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
UPD="${AI_CONTROL_UPDATER_BIN:-$REPO/target/release/ai-control-updater}"
HW="${AI_CONTROL_HW_BIN:-$REPO/target/release/ai-control-hw}"

[ -x "$UPD" ] || { echo "FAIL: Rust updater binary not found at $UPD"; exit 1; }

T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
pass=0 fail=0
check() { if [ "$1" = "$2" ]; then pass=$((pass + 1)); echo "PASS $3"; else fail=$((fail + 1)); echo "FAIL $3: got [$1], want [$2]"; fi; }
has() { case "$1" in *"$2"*) pass=$((pass + 1)); echo "PASS $3" ;; *) fail=$((fail + 1)); echo "FAIL $3: [$2] not in [$1]" ;; esac; }

# --- Updater binary contracts ---
out=$("$UPD" --version 2>&1); rc=$?
check "$rc" 0 "updater --version exits 0"
has "$out" "ai-control-updater 2.2.0" "updater --version prints 2.2.0"

out=$("$UPD" --list 2>&1); rc=$?
check "$rc" 0 "updater --list exits 0"
has "$out" "clean-aggressive" "updater --list includes clean-aggressive"

out=$("$UPD" --dry-run --only nonexistent-xyz --log-file none 2>&1 </dev/null); rc=$?
check "$rc" 1 "updater unknown --only exits 1"
has "$out" "Unknown --only" "updater unknown --only explains"

out=$("$UPD" --cleanup aggressive --cleanup-only --log-file none 2>&1 </dev/null); rc=$?
check "$rc" 1 "updater aggressive non-TTY without confirm exits 1"
has "$out" "--confirm-aggressive" "updater aggressive non-TTY message"

out=$("$UPD" --only clean-aggressive --log-file none 2>&1 </dev/null); rc=$?
check "$rc" 1 "updater --only clean-aggressive without tier exits 1"
has "$out" "--cleanup aggressive" "updater --only clean-aggressive message"

# Gate S8: plain --dry-run writes ZERO snapshot files
mkdir -p "$T/cache-dry"
XDG_CACHE_HOME="$T/cache-dry" "$UPD" --dry-run --only akmods --no-sudo --log-file none >/dev/null 2>&1 </dev/null; rc=$?
check "$rc" 0 "updater plain --dry-run exits 0"
check "$([ ! -e "$T/cache-dry/ai-control/updater-snapshot.json" ] && echo clean || echo mutated)" clean "updater plain --dry-run writes zero snapshot"

# Scheduled checks must not prompt for sudo or mistake protected Fedora
# metadata for a successful package check.
if [[ -e /usr/lib/sysimage/libdnf5/packages.toml && ! -r /usr/lib/sysimage/libdnf5/packages.toml ]]; then
    "$UPD" --check --stream --only dnf,needs-restarting --no-sudo --log-file none --snapshot-file none \
        >"$T/private.ndjson" 2>"$T/private.err" </dev/null
    check "$?" 0 "scheduled DNF check completes without privileges"
    check "$(python3 -I - "$T/private.ndjson" <<'PY'
import json, sys
frame = json.loads(open(sys.argv[1]).readlines()[-1])
results = {task["id"]: task for task in frame["results"]}
assert results["dnf"]["status"] == "SKIPPED"
assert results["dnf"]["requires_sudo"]
assert "administrator" in " ".join(results["dnf"]["notes"])
assert results["needs-restarting"]["status"] != "FAILED"
assert not frame["pending"]
print("ok")
PY
)" ok "private DNF metadata yields an explicit skip instead of a false update or reboot"
fi

# --check --stream NDJSON framing + snapshot persistence
SNAP="$T/snap.json"
"$UPD" --check --stream --only akmods,needs-restarting --no-sudo --log-file none --snapshot-file "$SNAP" >"$T/stream.ndjson" 2>"$T/stream.err" </dev/null; rc=$?
check "$rc" 0 "updater --check --stream exits 0"
check "$(python3 -I - "$T/stream.ndjson" "$SNAP" <<'PY'
import json, sys
lines = [l for l in open(sys.argv[1]).read().splitlines() if l.strip()]
frames = [json.loads(l) for l in lines]
assert len(frames) == 3, f"got {len(frames)} frames"
assert set(frames[0]["pending"]) == {"akmods", "needs-restarting"}
assert len(frames[1]["pending"]) == 1
assert frames[2]["pending"] == []
snap = json.load(open(sys.argv[2]))
assert snap["schema_version"] == 1
assert snap["pending"] == []
assert {r["id"] for r in snap["results"]} == {"akmods", "needs-restarting"}
print("ok")
PY
)" ok "updater --check --stream frames & snapshot schema valid"

# BrokenPipe closes cleanly without panic (real exit-status + stderr verification)
bp_check=$(python3 -I - "$UPD" <<'PY'
import signal, subprocess, sys
p = subprocess.Popen(
    [sys.argv[1], "--check", "--stream", "--only", "akmods,needs-restarting,ai-skills", "--no-sudo", "--log-file", "none", "--snapshot-file", "none"],
    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
)
first = p.stdout.readline()
p.stdout.close()
stderr = p.stderr.read()
rc = p.wait(timeout=15)
assert first.strip().startswith("{"), f"missing first JSON frame: {first!r}"
assert "panicked at" not in stderr and "RUST_BACKTRACE" not in stderr, f"panic on BrokenPipe: {stderr[:200]}"
assert rc in (0, -signal.SIGPIPE, 128 + signal.SIGPIPE), f"unexpected BrokenPipe exit status: {rc} stderr={stderr[:200]}"
print("ok")
PY
)
check "$bp_check" ok "updater BrokenPipe exits cleanly with zero panic"

# Single-instance flock returns EXIT_LOCKED (3)
lock_rc=$(python3 -I - "$UPD" <<'PY'
import fcntl, os, subprocess, sys
from pathlib import Path
run_dir = Path(f"/run/user/{os.getuid()}")
lp = (run_dir / "update-py.lock") if (run_dir.is_dir() and os.access(run_dir, os.W_OK)) else (Path.home() / ".cache" / "update-py.lock")
lp.parent.mkdir(parents=True, exist_ok=True)
with open(lp, "a+") as fp:
    fcntl.flock(fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    p = subprocess.run([sys.argv[1], "--dry-run", "--only", "akmods", "--no-sudo", "--log-file", "none"], capture_output=True)
    fcntl.flock(fp.fileno(), fcntl.LOCK_UN)
    print(p.returncode)
PY
)
check "$lock_rc" 3 "updater concurrent flock exits 3 (EXIT_LOCKED)"

# --- Hardware binary contracts (when compiled) ---
if [ -x "$HW" ]; then
    out=$("$HW" --help 2>&1); rc=$?
    check "$rc" 0 "hw --help exits 0"
    has "$out" "optimize" "hw --help advertises optimize"

    # Local read-only status probe must return valid JSON even if root daemon is absent
    out=$("$HW" status --local --json 2>"$T/hw.err" || "$HW" --json status --local 2>>"$T/hw.err"); rc=$?
    check "$rc" 0 "hw local status exits 0"
    check "$(python3 -I -c 'import json,sys; d=json.loads(sys.argv[1]); assert isinstance(d, dict) and ("fans" in d or "sys_metrics" in d); print("ok")' "$out")" ok "hw local status emits valid JSON snapshot"

    # Boot-safety contract: CLI rejects unsafe sub-60°C thermal caps with exit code 2
    for bad_cap in 35 40 45 55; do
        out=$("$HW" temp-cap "$bad_cap" 2>&1); rc=$?
        check "$rc" 2 "hw temp-cap $bad_cap rejected with exit 2"
        has "$out" "unsafe temp-cap" "hw temp-cap $bad_cap explains safety floor"
    done
fi

echo "rust-cli: $pass passed, $fail failed"
[ "$fail" = 0 ]
