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
rm -f "$OUT"/*.png "$OUT/e2e-results.json"
AC_LIVE="$LIVE" AC_OUT_DIR="$OUT" AC_TIMEOUT=200 sh "$V/run.sh" > "$OUT/run.txt" 2>&1
python3 -I - "$OUT" <<'PY'
import collections, json, re, sys
out = sys.argv[1]
try:
    res = json.load(open(f"{out}/e2e-results.json"))
except (OSError, ValueError):
    print(f"widget e2e: no results (see {out}/run.txt and {out}/shell.log)")
    sys.exit(1)
log = open(f"{out}/shell.log", errors="replace").read()
js = [
    l for l in log.splitlines()
    if re.search(r"JS ERROR|JS WARNING|CRITICAL", l)
    and "NM.Object" not in l
    and "The connection is closed" not in l
]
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
print(f"widget e2e: {n['PASS']} passed, {n['FAIL']} failed, {n['SKIP']} skipped")
sys.exit(1 if n["FAIL"] or js else 0)
PY
