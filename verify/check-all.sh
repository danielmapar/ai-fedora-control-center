#!/usr/bin/env bash
# Unified quality, security, lint, unit, CLI, systemd & dual-resolution GNOME Shell E2E gate.
# Usage:
#   bash verify/check-all.sh             # run every gate including 1600x1200 + 1366x768 E2E
#   bash verify/check-all.sh --skip-e2e  # run all non-GNOME gates (Rust, lint, unit, app, CLI, systemd)
set -euo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO"

SKIP_E2E=0
for arg in "$@"; do
    case "$arg" in
        --skip-e2e) SKIP_E2E=1 ;;
        *) echo "Unknown flag: $arg" >&2; exit 2 ;;
    esac
done

step() {
    printf '\n=== %s ===\n' "$1"
}

step "1. Rust formatting (cargo fmt --check)"
cargo fmt --all -- --check

step "2. Rust Clippy (-D warnings, all targets)"
if cargo clippy --offline --locked --workspace --all-targets -- -D warnings 2>/dev/null; then
    true
else
    cargo clippy --locked --workspace --all-targets -- -D warnings
fi

step "3. Rust workspace tests (release profile)"
if cargo test --release --offline --locked --workspace 2>/dev/null; then
    true
else
    cargo test --release --locked --workspace
fi

step "3b. Rust locked release build (fresh binaries for CLI & E2E gates)"
if cargo build --release --offline --locked --workspace 2>/dev/null; then
    true
else
    cargo build --release --locked --workspace
fi

step "4. GJS static linter & module hygiene (verify/lint-js.mjs)"
gjs -m verify/lint-js.mjs

step "5. Shell & Python syntax checks (verified per file)"
for sh_file in \
    install.sh \
    app/ai-control \
    verify/build-css.sh \
    verify/app-test.sh \
    verify/e2e.sh \
    verify/run.sh \
    verify/fake-updater.sh \
    verify/rust-cli-test.sh \
    verify/check-all.sh; do
    bash -n "$sh_file"
done
for py_file in verify/scenarios.py verify/fake-hw.sh verify/contrast-check.py; do
    python3 -I -m py_compile "$py_file"
done

step "5b. WCAG 2.1 AA stylesheet contrast gate & negative-control self-test (verify/contrast-check.py)"
python3 verify/contrast-check.py --self-test
python3 verify/contrast-check.py

step "6. Standalone GJS unit tests (verify/unit/ac-unit.mjs)"
gjs -m verify/unit/ac-unit.mjs

step "7. App launcher, desktop entry & CSS staging tests (verify/app-test.sh)"
bash verify/app-test.sh

step "8. Rust CLI contract tests (verify/rust-cli-test.sh)"
bash verify/rust-cli-test.sh

step "8b. Daily schedule and systemd user timer"
python3 -I verify/schedule-test.py

if command -v systemd-analyze >/dev/null 2>&1; then
    step "9. Systemd unit verification (systemd/ai-controld.service)"
    systemd-analyze verify systemd/ai-controld.service
fi

if [[ "$SKIP_E2E" -eq 0 ]]; then
    step "10a. Headless GNOME Shell E2E (1600x1200)"
    sh verify/e2e.sh

    step "10b. Headless GNOME Shell E2E (1366x768)"
    AC_MONITOR=1366x768 AC_OUT_DIR=verify/out-e2e-768 sh verify/e2e.sh
fi

printf '\ncheck-all: ALL GATES PASSED\n'
