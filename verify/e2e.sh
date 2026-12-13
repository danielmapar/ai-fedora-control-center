#!/bin/sh
# End-to-end UI + behavioral tests for AI Fedora Control Center inside a real sandboxed headless GNOME Shell 51.
# Usage:
#   sh verify/e2e.sh              # full mocked 3-tab UI/UX + D-Bus + HW + Optimize + Ghostty E2E suite
#   sh verify/e2e.sh --live       # streams real Rust updater & hardware binaries into headless GNOME Shell 51
set -u
V=$(cd "$(dirname "$0")" && pwd)
LIVE=0
if [ "${1:-}" = "--live" ]; then
    LIVE=1
    OUT=${AC_OUT_DIR:-$V/out-live}
else
    OUT=${AC_OUT_DIR:-$V/out-e2e}
fi
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
rm -f "$OUT"/*.png "$OUT/e2e-results.json"
AC_LIVE="$LIVE" AC_OUT_DIR="$OUT" AC_TIMEOUT=200 sh "$V/run.sh" > "$OUT/run.txt" 2>&1
python3 -I - "$OUT" "$LIVE" <<'PY'
import collections, json, os, re, sys
out = sys.argv[1]
live = sys.argv[2] == "1"

try:
    res = json.load(open(f"{out}/e2e-results.json"))
except (OSError, ValueError):
    print(f"widget e2e: no results (see {out}/run.txt and {out}/shell.log)")
    sys.exit(1)

if not isinstance(res, list) or len(res) == 0:
    print(f"widget e2e: FAIL — empty e2e-results.json (see {out}/run.txt)")
    sys.exit(1)

required_tests = (
    [
        ("Live Integration", "Real Rust updater + direct Unix socket hardware stream into GNOME Shell 51"),
    ]
    if live else
    [
        ("Startup & Lifecycle", "Cached snapshots populate badge with zero engine runs"),
        ("Tab 1: Updates", "Streams NDJSON into calm 4-category view, expands inline, and verifies overflow indicator"),
        ("Tab 1: Updates", "Accurate repo counts, single Reboot banner, truthful skipped/deferred/partial & stale-cache preservation"),
        ("Tab 2: Hardware", "Safe 60–80°C Guard, 0 hidden-pane ticks, 4-fan keyboard+Atk.Value accessibility, power/fault truthfulness & Lighting spacing"),
        ("Tab 3: Optimize", "Zero mid-number ellipsis, zero-byte cleanup truthfulness, Safe/Deep/Aggressive confirmations scrolled into viewport"),
        ("D-Bus, Real Daemon Socket & Hot-Reload", "OpenTab confirms Unleash, real compiled ai-controld --dry-run IPC, and ?v=2 loads fresh single graph"),
    ]
)

required_shots = (
    ["live-01-updates", "live-02-hardware-cooling", "live-03-hardware-perf", "live-04-hardware-lights", "live-05-optimize"]
    if live else
    [
        "00-panel-badge",
        "01-updates-healthy",
        "02-updates-expanded",
        "03-updates-available",
        "04-updates-reboot",
        "05-hardware-cooling",
        "06-hardware-fans-open",
        "06b-hardware-fans-bottom",
        "07-hardware-performance",
        "08-hardware-lighting",
        "09-optimize-overview",
        "10-optimize-confirm-deep",
        "10a-optimize-confirm-safe",
        "10b-optimize-confirm-aggressive",
    ]
)

seen_tests = {(r.get("group"), r.get("name")): r.get("status") for r in res if isinstance(r, dict)}
missing_tests = [f"{g} › {t}" for (g, t) in required_tests if seen_tests.get((g, t)) != "PASS"]

missing_shots = []
for name in required_shots:
    p = os.path.join(out, f"{name}.png")
    if not os.path.isfile(p) or os.path.getsize(p) < 200:
        missing_shots.append(name)

log = open(f"{out}/shell.log", errors="replace").read()
js = [
    l for l in log.splitlines()
    if re.search(r"JS ERROR|JS WARNING|CRITICAL", l)
    and "NM.Object" not in l
    and "The connection is closed" not in l
]
a11y_errs = [l for l in log.splitlines() if "AT-SPI: Error retrieving accessibility bus address" in l]
group = None
for r in res:
    if r["group"] != group:
        group = r["group"]
        print(f"\n{group}")
    mark = {"PASS": "✓", "FAIL": "✗", "SKIP": "–"}[r["status"]]
    print(f"  {mark} {r['name']}  ({r['ms'] / 1000:.1f}s)")
    if r["error"]:
        print("      " + r["error"].splitlines()[0])

n = collections.Counter(r["status"] for r in res)
print(f"\nJS errors/warnings in shell.log: {len(js)}")
for l in js[:10]:
    print("  " + l[:200])
if a11y_errs:
    print(f"AT-SPI accessibility bus errors: {len(a11y_errs)}")
if missing_tests:
    print("MISSING/UNPASSED required scenarios:")
    for m in missing_tests:
        print(f"  - {m}")
if missing_shots:
    print(f"MISSING/EMPTY required screenshots: {', '.join(missing_shots)}")
print(f"widget e2e: {n['PASS']} passed, {n['FAIL']} failed, {n['SKIP']} skipped ({len(required_tests) - len(missing_tests)}/{len(required_tests)} manifest, {len(required_shots) - len(missing_shots)}/{len(required_shots)} screenshots)")
sys.exit(1 if n["FAIL"] or n["SKIP"] or js or a11y_errs or missing_tests or missing_shots else 0)
PY
