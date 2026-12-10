#!/bin/sh
# Sandboxed headless GNOME Shell (50/51) E2E runner for AI Fedora Control Center.
# Never touches real ~/.local/share/gnome-shell, ~/.local/bin, dconf, or user data.
# Usage:
#   sh verify/run.sh                # full 3-tab mocked UI/UX + D-Bus + Ghostty + HW E2E suite
#   AC_LIVE=1 sh verify/run.sh      # streams the real Rust updater + hardware binaries into GNOME Shell 51
set -eu
V=$(cd "$(dirname "$0")" && pwd)
REPO=$(dirname "$V")
UI="$REPO/extension/ai-control@danielmapar"
FONT=${1:-14}
OUT=${AC_OUT_DIR:-$V/out-e2e}
LIVE=${AC_LIVE:-0}
BOX=$(mktemp -d "${TMPDIR:-/tmp}/ac-ui-verify.XXXXXX")
RUN=/run/user/$(id -u)/ac-$$
EXT=$BOX/home/.local/share/gnome-shell/extensions/ai-control-test@local

cleanup() {
    set +e
    [ -n "${PID:-}" ] && kill -TERM -"$PID" 2>/dev/null
    for _ in 1 2 3 4 5 6; do
        for p in /proc/[0-9]*; do
            grep -qz "^XDG_RUNTIME_DIR=$RUN\$" "$p/environ" 2>/dev/null && kill -TERM "${p#/proc/}" 2>/dev/null
        done
        fusermount3 -u -z "$RUN/doc" 2>/dev/null || fusermount -u -z "$RUN/doc" 2>/dev/null
        rm -rf "$BOX" "$RUN" 2>/dev/null
        sleep 1
        [ -e "$BOX" ] || [ -e "$RUN" ] || break
    done
}
trap cleanup EXIT

mkdir -p "$OUT" "$EXT/icons" "$BOX/home/.local/bin" "$BOX/home/scenarios" "$BOX/home/.config/glib-2.0/settings" "$BOX/home/.cache/ai-control" "$RUN"
chmod 700 "$RUN"
rm -f "$OUT"/*.png "$OUT/DONE" "$OUT/e2e-results.json"

# Assemble combined stylesheet.css from styles-core.css + styles-hardware.css
{
    echo "/* assembled for E2E verification */"
    cat "$UI/styles-core.css"
    if [ -f "$UI/styles-hardware.css" ]; then
        echo ""
        cat "$UI/styles-hardware.css"
    fi
} > "$EXT/stylesheet.css"

cp "$UI/widgets.js" "$UI/tab-updates.js" "$UI/tab-optimize.js" "$UI/ui.js" "$EXT/"
[ -f "$UI/tab-hardware.js" ] && cp "$UI/tab-hardware.js" "$EXT/"
cp "$UI"/icons/*.svg "$EXT/icons/" 2>/dev/null || true
cp "${AC_HARNESS:-$V/harness-extension.js}" "$EXT/extension.js"
printf '{"uuid":"ai-control-test@local","name":"AI Control harness","description":"test","shell-version":["50","51"]}\n' > "$EXT/metadata.json"

if [ "$LIVE" = "1" ]; then
    UPD_SRC="${AC_REAL_UPDATER:-$REPO/target/release/ai-control-updater}"
    HW_SRC="${AC_REAL_HW:-$REPO/target/release/ai-control-hw}"
    cat > "$BOX/home/.local/bin/ai-control-updater" <<EOF
#!/bin/sh
exec "$UPD_SRC" "\$@"
EOF
    cat > "$BOX/home/.local/bin/ai-control-hw" <<EOF
#!/bin/sh
exec "$HW_SRC" "\$@"
EOF
    chmod 755 "$BOX/home/.local/bin/ai-control-updater" "$BOX/home/.local/bin/ai-control-hw"
else
    install -m 755 "$V/fake-updater.sh" "$BOX/home/.local/bin/ai-control-updater"
    install -m 755 "$V/fake-hw.sh" "$BOX/home/.local/bin/ai-control-hw"
    python3 -I "$V/scenarios.py" "$BOX/home/scenarios"
    cp "$BOX/home/scenarios/updates-dirty.json" "$BOX/home/.cache/ai-control/updater-snapshot.json"
    AC_HW_STATE="$BOX/home/scenarios/hw-state.json" AC_HW_LOG="$BOX/home/scenarios/hw-init.log" \
        "$BOX/home/.local/bin/ai-control-hw" --json status > "$BOX/home/.cache/ai-control/hardware-snapshot.json" 2>/dev/null || true
fi

install -m 755 "$REPO/app/ai-control" "$BOX/home/.local/bin/ai-control"
mkdir -p "$BOX/home/fakebin"
install -m 755 "$V"/fakebin/* "$BOX/home/fakebin/"

cat > "$BOX/home/.config/glib-2.0/settings/keyfile" <<KEY
[org/gnome/shell]
enabled-extensions=['ai-control-test@local']
disable-user-extensions=false
welcome-dialog-last-shown-version='999'
[org/gnome/desktop/interface]
color-scheme='prefer-dark'
font-name='Adwaita Sans $FONT'
enable-hot-corners=false
KEY

B=$BOX/home
if [ "$LIVE" = "1" ]; then
    RUN_PATH="$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
    RUN_HOME="$B"
else
    RUN_PATH="$BOX/home/fakebin:/usr/bin:/bin"
    RUN_HOME="$B"
fi

setsid env -i PATH="$RUN_PATH" HOME="$RUN_HOME" USER="$(id -un)" LOGNAME="$(id -un)" LANG=C.UTF-8 \
  XDG_RUNTIME_DIR="$RUN" XDG_CONFIG_HOME="$B/.config" XDG_DATA_HOME="$B/.local/share" \
  XDG_CACHE_HOME="$B/.cache" XDG_STATE_HOME="$B/.local/state" GSETTINGS_BACKEND=keyfile \
  AC_OUT="$OUT" AC_LIVE="$LIVE" AC_HW_STATE="$B/scenarios/hw-state.json" AC_HW_LOG="$B/scenarios/hw-actions.log" \
  timeout "${AC_TIMEOUT:-180}" dbus-run-session -- gnome-shell --headless --wayland --no-x11 --virtual-monitor "${AC_MONITOR:-1600x1200}" \
  > "$OUT/shell.log" 2>&1 &
PID=$!

i=0
while [ ! -f "$OUT/DONE" ] && [ $i -lt "${AC_TIMEOUT:-180}" ] && kill -0 $PID 2>/dev/null; do
    i=$((i + 1))
    sleep 1
done
kill -TERM -"$PID" 2>/dev/null || true
sleep 2
kill -KILL -"$PID" 2>/dev/null || true

echo "result: $(cat "$OUT/DONE" 2>/dev/null || echo 'no DONE marker')  (${i}s)"
echo "updater runs: $(grep -c '^start' "$B/scenarios/updater-runs.log" 2>/dev/null || echo 0)"
echo "hw actions:"; sed 's/^/  /' "$B/scenarios/hw-actions.log" 2>/dev/null || echo "  none"
echo "terminal actions (fake ghostty):"; sed 's/^/  /' "$B/scenarios/actions.log" 2>/dev/null || echo "  none"
echo "JS errors/criticals:"; grep -E 'JS ERROR|JS WARNING|CRITICAL' "$OUT/shell.log" | grep -v 'NM.Object' || echo "  none"
ls "$OUT"/*.png 2>/dev/null | wc -l | xargs echo "screenshots:"
