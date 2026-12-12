#!/usr/bin/env bash
# Black-box tests for unified app/ai-control CLI, D-Bus launcher, desktop entry & SVG icons.
set -u
REPO=$(cd "$(dirname "$0")/.." && pwd)
APP="$REPO/app/ai-control"
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT

export FAKE="$T/state"
export PATH="$T/bin:$PATH"
export AI_CONTROL_UPDATER_BIN="$T/bin/ai-control-updater"
export AI_CONTROL_HW_BIN="$T/bin/ai-control-hw"
mkdir -p "$FAKE" "$T/bin"

cat > "$T/bin/gnome-extensions" <<'EOF'
#!/bin/sh
echo "gnome-extensions $*" >> "$FAKE/calls"
exit 0
EOF

cat > "$T/bin/gdbus" <<'EOF'
#!/bin/sh
[ -e "$FAKE/down" ] && exit 1
echo "gdbus $*" >> "$FAKE/calls"
exit 0
EOF

printf '#!/bin/sh\nprintf "UPDATER %%s\\n" "$*" >> "$FAKE/updater"\n' > "$T/bin/ai-control-updater"
printf '#!/bin/sh\nprintf "HW %%s\\n" "$*" >> "$FAKE/hw"\n' > "$T/bin/ai-control-hw"
printf '#!/bin/sh\nprintf "GHOSTTY %%s\\n" "$*" >> "$FAKE/term"\n' > "$T/bin/ghostty"
chmod +x "$T/bin/gnome-extensions" "$T/bin/gdbus" "$T/bin/ai-control-updater" "$T/bin/ai-control-hw" "$T/bin/ghostty"

pass=0 fail=0
check() { if [ "$1" = "$2" ]; then pass=$((pass + 1)); echo "PASS $3"; else fail=$((fail + 1)); echo "FAIL $3: got [$1], want [$2]"; fi; }
has() { case "$1" in *"$2"*) pass=$((pass + 1)); echo "PASS $3" ;; *) fail=$((fail + 1)); echo "FAIL $3: [$2] not in [$1]" ;; esac; }
reset() { rm -f "$FAKE"/*; }

# 1. Default --open enables extension & calls D-Bus Open
reset
out=$("$APP" 2>&1); rc=$?
check "$rc" 0 "default open exits 0"
has "$(cat "$FAKE/calls")" "gnome-extensions enable ai-control@danielmapar" "open enables extension"
has "$(cat "$FAKE/calls")" "io.github.danielmapar.AiControl.Open" "open invokes D-Bus Open"

# 2. --quit disables cleanly
reset
out=$("$APP" --quit 2>&1); rc=$?
check "$rc" 0 "--quit exits 0"
has "$(cat "$FAKE/calls")" "gnome-extensions disable ai-control@danielmapar" "--quit disables extension"

# 3. D-Bus down returns 1 with helpful hint
reset; touch "$FAKE/down"
out=$("$APP" --open 2>&1); rc=$?
check "$rc" 1 "dbus down exits 1"
has "$out" "log out and log back in" "dbus down explains logout"

# 4. Updater subcommands: check, update, sync, clean
reset
"$APP" check --no-sudo; rc=$?
check "$rc" 0 "check exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --check --cleanup deep --no-sudo" "check forwards args"

reset
"$APP" update --no-sudo; rc=$?
check "$rc" 0 "update exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup safe --no-sudo" "update forwards args"

reset
"$APP" update --cleanup deep --no-sudo; rc=$?
check "$rc" 0 "update with explicit --cleanup exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup deep --no-sudo" "update does not duplicate --cleanup"

reset
"$APP" sync; rc=$?
check "$rc" 0 "sync exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --only git-repos,ai-skills --cleanup none" "sync targets repos+skills"

reset
"$APP" clean deep; rc=$?
check "$rc" 0 "clean deep exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup-only --cleanup deep" "clean deep forwards cleanup-only"

# 5. Hardware subcommands: status, fan, temp-cap, power, uncap, light, optimize
for sub in "status --json" "fan 1 max" "temp-cap 70" "uncap" "light cyan" "optimize boost" "auto-all" "max-all" "ping"; do
    reset
    # shellcheck disable=SC2086
    "$APP" $sub; rc=$?
    check "$rc" 0 "hw '$sub' exits 0"
    check "$(cat "$FAKE/hw")" "HW $sub" "hw '$sub' forwarded to ai-control-hw"
done

reset
"$APP" lights cyan; rc=$?
check "$rc" 0 "hw 'lights cyan' alias exits 0"
check "$(cat "$FAKE/hw")" "HW light cyan" "hw 'lights' normalized to 'light'"

# 6. --terminal launches ghostty safely
reset
"$APP" --terminal update --cleanup deep; rc=$?
check "$rc" 0 "--terminal exits 0"
has "$(cat "$FAKE/term")" "GHOSTTY --title=AI Fedora Control Center -e bash -c" "--terminal invokes ghostty"

# 7. --help & unknown command
out=$("$APP" --help 2>&1); rc=$?
check "$rc" 0 "--help exits 0"
has "$out" "AI Fedora Control Center" "--help prints banner"
out=$("$APP" bogus-cmd 2>&1); rc=$?
check "$rc" 2 "unknown command exits 2"

# 8. Desktop entry validation (zero warnings!)
sed "s|@BIN@|$T/bin/ai-control|g" "$REPO/app/io.github.danielmapar.AiControl.desktop.in" > "$T/io.github.danielmapar.AiControl.desktop"
check "$(desktop-file-validate "$T/io.github.danielmapar.AiControl.desktop" 2>&1)" "" "desktop entry: zero warnings"

# 9. SVG well-formed XML checks (and zero rgba() attributes for strict librsvg compatibility)
for svg in \
    "$REPO/app/io.github.danielmapar.AiControl.svg" \
    "$REPO/app/io.github.danielmapar.AiControl-symbolic.svg" \
    "$REPO/extension/ai-control@danielmapar/icons/ai-control-symbolic.svg" \
    "$REPO/extension/ai-control@danielmapar/icons/updates-tab-symbolic.svg" \
    "$REPO/extension/ai-control@danielmapar/icons/hardware-tab-symbolic.svg" \
    "$REPO/extension/ai-control@danielmapar/icons/optimize-tab-symbolic.svg"
do
    check "$(python3 -I -c 'import sys, xml.dom.minidom as m; p=sys.argv[1]; m.parse(p); assert "rgba(" not in open(p).read(); print("ok")' "$svg")" ok "SVG valid & rgba-free: $(basename "$svg")"
done

echo "app: $pass passed, $fail failed"
[ "$fail" = 0 ]
