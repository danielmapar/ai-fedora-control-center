#!/usr/bin/env bash
# Black-box tests for unified app/ai-control CLI, D-Bus launcher, desktop entry, CSS builder & SVG icons.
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

# 1b. --open-tab invokes D-Bus OpenTab
reset
out=$("$APP" --open-tab hardware power-confirm 2>&1); rc=$?
check "$rc" 0 "--open-tab exits 0"
has "$(cat "$FAKE/calls")" "io.github.danielmapar.AiControl.OpenTab hardware power-confirm" "--open-tab invokes D-Bus OpenTab"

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

# 4. Updater subcommands: check, update (no implicit cleanup!), sync, clean
reset
"$APP" check --no-sudo; rc=$?
check "$rc" 0 "check exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --check --cleanup deep --no-sudo" "check forwards args"

reset
"$APP" update --no-sudo; rc=$?
check "$rc" 0 "update exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup none --snapshot-file none --no-sudo" "plain update selects --cleanup none without clobbering dashboard cache"

reset
"$APP" update --cleanup deep --no-sudo; rc=$?
check "$rc" 0 "update with explicit --cleanup exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup deep --no-sudo" "update preserves explicit --cleanup"

reset
"$APP" sync; rc=$?
check "$rc" 0 "sync exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --only git-repos,ai-skills --cleanup none --snapshot-file none" "sync targets repos+skills without clobbering dashboard cache"

reset
"$APP" clean deep; rc=$?
check "$rc" 0 "clean deep exits 0"
check "$(cat "$FAKE/updater")" "UPDATER --cleanup-only --cleanup deep --snapshot-file none" "clean deep forwards cleanup-only without clobbering dashboard cache"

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

# 6. --terminal launches ghostty safely with hardcoded /usr/bin/bash
reset
"$APP" --terminal update --cleanup deep; rc=$?
check "$rc" 0 "--terminal exits 0"
has "$(cat "$FAKE/term")" "GHOSTTY --title=AI Fedora Control Center -e /usr/bin/bash -c" "--terminal invokes ghostty with /usr/bin/bash"

# 7. --help & unknown command
out=$("$APP" --help 2>&1); rc=$?
check "$rc" 0 "--help exits 0"
has "$out" "AI Fedora Control Center" "--help prints banner"
out=$("$APP" bogus-cmd 2>&1); rc=$?
check "$rc" 2 "unknown command exits 2"

# 8. Desktop entry validation (zero warnings + safe Unleash confirmation action!)
sed "s|@BIN@|$T/bin/ai-control|g" "$REPO/app/io.github.danielmapar.AiControl.desktop.in" > "$T/io.github.danielmapar.AiControl.desktop"
check "$(desktop-file-validate "$T/io.github.danielmapar.AiControl.desktop" 2>&1)" "" "desktop entry: zero warnings"
has "$(cat "$T/io.github.danielmapar.AiControl.desktop")" "--open-tab hardware power-confirm" "desktop Unleash action routes through confirmation UI"
has "$(cat "$T/io.github.danielmapar.AiControl.desktop")" "update --cleanup none" "desktop Update All passes --cleanup none"

# 9. Single-source CSS builder produces byte-identical output and never writes into checkout
bash "$REPO/verify/build-css.sh" "$REPO/extension/ai-control@danielmapar" "$T/css-a.css"
bash "$REPO/verify/build-css.sh" "$REPO/extension/ai-control@danielmapar" "$T/css-b.css"
check "$(cmp -s "$T/css-a.css" "$T/css-b.css" && echo same || echo diff)" same "build-css.sh output is deterministic & byte-identical"
check "$([ ! -e "$REPO/extension/ai-control@danielmapar/stylesheet.css" ] && echo clean || echo dirty)" clean "source checkout has no generated stylesheet.css"

# 10. SVG well-formed XML checks (and zero rgba() attributes for strict librsvg compatibility)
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

# 11. R12-11: install.sh syntax, non-root daemon preflight permission enforcement, 0700 staging & rollback contract
bash -n "$REPO/install.sh"; rc=$?
check "$rc" 0 "install.sh passes bash -n syntax check"

INST_T="$T/install-preflight"
mkdir -p "$INST_T/safe-root/target/release" "$INST_T/safe-root/systemd" "$INST_T/stage" "$INST_T/unsafe-dir"
chmod 0755 "$INST_T" "$INST_T/safe-root" "$INST_T/safe-root/target" "$INST_T/safe-root/target/release" "$INST_T/safe-root/systemd"
chmod 0777 "$INST_T/unsafe-dir"
printf '\x7fELF\x02\x01\x01\x00' > "$INST_T/safe-root/target/release/ai-controld"
chmod 0755 "$INST_T/safe-root/target/release/ai-controld"
printf '[Unit]\nDescription=test\n' > "$INST_T/safe-root/systemd/ai-controld.service"
chmod 0644 "$INST_T/safe-root/systemd/ai-controld.service"

# 11a. Valid 0755 ELF + 0644 unit stage into a private 0700 directory
( source "$REPO/install.sh" && stage_daemon_artifacts \
    "$INST_T/safe-root/target/release/ai-controld" \
    "$INST_T/safe-root/systemd/ai-controld.service" \
    "$INST_T/stage" "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
check "$rc" 0 "install.sh stage_daemon_artifacts accepts valid 0755 ELF + 0644 unit"
check "$(stat -c '%a' "$INST_T/stage")" "700" "install.sh stage_daemon_artifacts sets private 0700 staging dir"
check "$([ -x "$INST_T/stage/ai-controld" ] && [ -s "$INST_T/stage/ai-controld.service" ] && echo ok || echo bad)" ok "install.sh stage_daemon_artifacts copies both artifacts"

# 11b. Reject group-writable binary (0775)
cp "$INST_T/safe-root/target/release/ai-controld" "$INST_T/safe-root/target/release/bin-gw"
chmod 0775 "$INST_T/safe-root/target/release/bin-gw"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/safe-root/target/release/bin-gw" 1 1 "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects group-writable binary (0775)"

# 11c. Reject world-writable unit file (0666)
cp "$INST_T/safe-root/systemd/ai-controld.service" "$INST_T/safe-root/systemd/unit-ww.service"
chmod 0666 "$INST_T/safe-root/systemd/unit-ww.service"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/safe-root/systemd/unit-ww.service" 0 0 "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects world-writable unit file (0666)"

# 11d. Reject symlinked binary
ln -s "$INST_T/safe-root/target/release/ai-controld" "$INST_T/safe-root/target/release/bin-sym"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/safe-root/target/release/bin-sym" 1 1 "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects symlinked binary"

# 11e. Reject non-ELF executable
printf '#!/bin/sh\necho nope\n' > "$INST_T/safe-root/target/release/bin-script"
chmod 0755 "$INST_T/safe-root/target/release/bin-script"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/safe-root/target/release/bin-script" 1 1 "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects non-ELF binary"

# 11f. Reject artifact inside world-writable parent directory (0777)
cp "$INST_T/safe-root/target/release/ai-controld" "$INST_T/unsafe-dir/ai-controld"
chmod 0755 "$INST_T/unsafe-dir/ai-controld"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/unsafe-dir/ai-controld" 1 1 ) >/dev/null 2>&1; rc=$?
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects binary in world-writable parent dir (0777)"

# 11g. Reject artifact when intermediate ancestor dir under boundary is group-writable (0775)
chmod 0775 "$INST_T/safe-root/target"
( source "$REPO/install.sh" && validate_daemon_artifact "$INST_T/safe-root/target/release/ai-controld" 1 1 "$INST_T/safe-root" ) >/dev/null 2>&1; rc=$?
chmod 0755 "$INST_T/safe-root/target"
check "$([ "$rc" -ne 0 ] && echo rejected || echo accepted)" rejected "install.sh rejects binary under group-writable ancestor dir (0775)"

# 11h. Contract: install_daemon installs strictly from $_DAEMON_STAGE_DIR and arms EXIT rollback trap before stop
INST_SRC="$(cat "$REPO/install.sh")"
has "$INST_SRC" 'trap _on_daemon_exit EXIT' "install.sh arms EXIT rollback/cleanup trap"
has "$INST_SRC" 'install -m 0755 "$_DAEMON_STAGE_DIR/ai-controld" "$bin_dst"' "install.sh installs daemon from private 0700 stage dir"
has "$INST_SRC" 'install -m 0644 "$_DAEMON_STAGE_DIR/ai-controld.service" "$unit_dst"' "install.sh installs unit from private 0700 stage dir"
has "$INST_SRC" '"/usr/local/bin/ai-controld"' "install_daemon hardcodes /usr/local/bin/ai-controld"

# 12. R13-10 & R14-06: Mocked-command failure-path rollback & identity tests (non-root, temp PATH + mock systemctl)
MOCK_BIN="$INST_T/mock-bin"
mkdir -p "$MOCK_BIN"
cat > "$MOCK_BIN/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$MOCK_SYSCTL_LOG"
cmd="${1:-}"
shift || true
case "$cmd" in
    show)
        prop=""
        unit=""
        while [[ $# -gt 0 ]]; do
            case "$1" in
                -p) prop="${2:-}"; shift 2 ;;
                --value) shift ;;
                *) unit="$1"; shift ;;
            esac
        done
        case "$prop" in
            LoadState)
                if [[ -f "$MOCK_STATE_DIR/${unit}.loaded" || -f "$MOCK_STATE_DIR/${unit}.enabled" || -f "$MOCK_STATE_DIR/${unit}.active" ]]; then
                    echo "loaded"
                elif [[ "$unit" == "awccd.service" && "${MOCK_AWCCD_PRESENT:-0}" == "1" ]]; then
                    echo "loaded"
                else
                    echo "not-found"
                fi
                ;;
            ActiveState)
                if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_INIT_STATE_AI:-0}" == "1" ]]; then
                    exit 1
                fi
                if [[ "$unit" == "awccd.service" && "${MOCK_FAIL_INIT_STATE_AWCCD:-0}" == "1" ]]; then
                    exit 1
                fi
                if [[ -f "$MOCK_STATE_DIR/${unit}.active" ]]; then
                    echo "active"
                else
                    echo "inactive"
                fi
                ;;
            UnitFileState)
                if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_INIT_STATE_AI:-0}" == "1" ]]; then
                    exit 1
                fi
                if [[ "$unit" == "ai-controld.service" && "${MOCK_EMPTY_UNIT_STATE_AI:-0}" == "1" ]]; then
                    echo ""
                    exit 0
                fi
                if [[ "$unit" == "awccd.service" && "${MOCK_FAIL_INIT_STATE_AWCCD:-0}" == "1" ]]; then
                    exit 1
                fi
                if [[ -f "$MOCK_STATE_DIR/${unit}.enabled-runtime" ]]; then
                    echo "enabled-runtime"
                elif [[ -f "$MOCK_STATE_DIR/${unit}.enabled" ]]; then
                    echo "enabled"
                elif [[ -f "$MOCK_STATE_DIR/${unit}.loaded" || -f "$MOCK_STATE_DIR/${unit}.active" ]] || [[ "$unit" == "awccd.service" && "${MOCK_AWCCD_PRESENT:-0}" == "1" ]]; then
                    echo "disabled"
                else
                    echo ""
                fi
                ;;
            MainPID)
                if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_SHOW_STOP:-0}" == "1" && -f "$MOCK_STATE_DIR/stop.called" ]]; then
                    exit 1
                fi
                if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_SHOW_READY:-0}" == "1" && -f "$MOCK_STATE_DIR/enablenow.called" ]]; then
                    exit 1
                fi
                if [[ -f "$MOCK_STATE_DIR/${unit}.pid" ]]; then
                    cat "$MOCK_STATE_DIR/${unit}.pid"
                else
                    echo "0"
                fi
                ;;
            InvocationID)
                if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_SHOW_READY:-0}" == "1" && -f "$MOCK_STATE_DIR/enablenow.called" ]]; then
                    exit 1
                fi
                if [[ -f "$MOCK_STATE_DIR/${unit}.inv" ]]; then
                    cat "$MOCK_STATE_DIR/${unit}.inv"
                else
                    echo ""
                fi
                ;;
        esac
        ;;
    list-unit-files)
        unit="${1:-}"
        [[ "$unit" == "awccd.service" && "${MOCK_AWCCD_PRESENT:-0}" == "1" ]]
        ;;
    is-enabled)
        unit="${2:-${1:-}}"
        [[ -f "$MOCK_STATE_DIR/${unit}.enabled" || -f "$MOCK_STATE_DIR/${unit}.enabled-runtime" ]]
        ;;
    is-active)
        unit="${2:-${1:-}}"
        [[ -f "$MOCK_STATE_DIR/${unit}.active" ]]
        ;;
    enable)
        if [[ "${1:-}" == "--now" ]]; then
            unit="${2:-}"
            touch "$MOCK_STATE_DIR/enablenow.called" "$MOCK_STATE_DIR/${unit}.loaded" "$MOCK_STATE_DIR/${unit}.enabled" "$MOCK_STATE_DIR/${unit}.active"
            if [[ "${MOCK_STALE_PID_INV:-0}" == "1" ]]; then
                echo "${MOCK_OLD_PID:-1001}" > "$MOCK_STATE_DIR/${unit}.pid"
                echo "${MOCK_OLD_INV:-inv-old-001}" > "$MOCK_STATE_DIR/${unit}.inv"
            elif [[ "${MOCK_EMPTY_NEW_INV:-0}" == "1" ]]; then
                echo "${MOCK_NEW_PID:-2002}" > "$MOCK_STATE_DIR/${unit}.pid"
                rm -f "$MOCK_STATE_DIR/${unit}.inv"
            else
                echo "${MOCK_NEW_PID:-2002}" > "$MOCK_STATE_DIR/${unit}.pid"
                echo "${MOCK_NEW_INV:-inv-new-002}" > "$MOCK_STATE_DIR/${unit}.inv"
            fi
            if [[ -n "${MOCK_CREATE_SOCK:-}" ]]; then
                python3 -I -c 'import os, socket, sys; p=sys.argv[1]; os.makedirs(os.path.dirname(p), exist_ok=True); (os.path.exists(p) and os.unlink(p)); s=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(p); s.close()' "$MOCK_CREATE_SOCK"
            fi
        elif [[ "${1:-}" == "--runtime" ]]; then
            unit="${2:-}"
            touch "$MOCK_STATE_DIR/${unit}.loaded" "$MOCK_STATE_DIR/${unit}.enabled-runtime"
        else
            unit="${1:-}"
            touch "$MOCK_STATE_DIR/${unit}.loaded" "$MOCK_STATE_DIR/${unit}.enabled"
        fi
        ;;
    disable)
        if [[ "${1:-}" == "--runtime" && "${2:-}" == "--now" ]]; then
            unit="${3:-}"
            if [[ "$unit" == "awccd.service" && "${MOCK_FAIL_DISABLE_AWCCD:-0}" == "1" ]]; then
                exit 1
            fi
            rm -f "$MOCK_STATE_DIR/${unit}.enabled-runtime" "$MOCK_STATE_DIR/${unit}.active" "$MOCK_STATE_DIR/${unit}.pid"
        elif [[ "${1:-}" == "--now" ]]; then
            unit="${2:-}"
            if [[ "$unit" == "awccd.service" && "${MOCK_FAIL_DISABLE_AWCCD:-0}" == "1" ]]; then
                exit 1
            fi
            rm -f "$MOCK_STATE_DIR/${unit}.enabled" "$MOCK_STATE_DIR/${unit}.active" "$MOCK_STATE_DIR/${unit}.pid"
        else
            unit="${1:-}"
            rm -f "$MOCK_STATE_DIR/${unit}.enabled" "$MOCK_STATE_DIR/${unit}.enabled-runtime"
        fi
        ;;
    start|restart)
        unit="${1:-}"
        touch "$MOCK_STATE_DIR/${unit}.loaded" "$MOCK_STATE_DIR/${unit}.active"
        echo "${MOCK_RESTORE_PID:-1001}" > "$MOCK_STATE_DIR/${unit}.pid"
        echo "${MOCK_RESTORE_INV:-inv-restored}" > "$MOCK_STATE_DIR/${unit}.inv"
        ;;
    stop)
        unit="${1:-}"
        if [[ "$unit" == "ai-controld.service" && "${MOCK_FAIL_STOP_AI:-0}" == "1" ]]; then
            exit 1
        fi
        touch "$MOCK_STATE_DIR/stop.called"
        rm -f "$MOCK_STATE_DIR/${unit}.active" "$MOCK_STATE_DIR/${unit}.pid"
        ;;
    daemon-reload)
        cnt=0
        [[ -f "$MOCK_STATE_DIR/reload.cnt" ]] && cnt="$(cat "$MOCK_STATE_DIR/reload.cnt")"
        cnt=$((cnt + 1))
        echo "$cnt" > "$MOCK_STATE_DIR/reload.cnt"
        if [[ "${MOCK_FAIL_ROLLBACK_RELOAD:-0}" == "1" && "$cnt" -ge 2 ]]; then
            exit 1
        fi
        ;;
esac
EOF
chmod +x "$MOCK_BIN/systemctl"
cat > "$MOCK_BIN/modinfo" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "alienware_wmi" && "${MOCK_MODINFO_ALIENWARE:-0}" == "1" ]]; then
    echo "filename: /lib/modules/mock/alienware-wmi.ko"
    exit 0
fi
exit 1
EOF
chmod +x "$MOCK_BIN/modinfo"
cat > "$MOCK_BIN/modprobe" <<'EOF'
#!/usr/bin/env bash
[[ -n "${MOCK_MODPROBE_LOG:-}" ]] && echo "$*" >> "$MOCK_MODPROBE_LOG"
exit 0
EOF
chmod +x "$MOCK_BIN/modprobe"

# 12a. First-install readiness failure -> stops & disables failed replacement, removes installed files, exits non-zero
RB1="$INST_T/rb-first"
mkdir -p "$RB1/state" "$RB1/tmp" "$RB1/dst/bin" "$RB1/dst/unit" "$RB1/dst/var" "$RB1/dst/run"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB1/sysctl.log"
    export MOCK_STATE_DIR="$RB1/state"
    export MOCK_AWCCD_PRESENT=0
    export MOCK_FAIL_ROLLBACK_RELOAD=0
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB1/dst/bin/ai-controld" \
        "$RB1/dst/unit/ai-controld.service" \
        "$RB1/dst/var" "$RB1/dst/run" "$RB1/tmp" \
        "$RB1/dst/run/daemon.sock" "" 2 0.01
) >"$RB1/out.log" 2>"$RB1/err.log"; rc1=$?
check "$([ "$rc1" -ne 0 ] && echo failed || echo ok)" failed "R13-10 first-install readiness failure exits non-zero"
check "$([ ! -e "$RB1/dst/bin/ai-controld" ] && [ ! -e "$RB1/dst/unit/ai-controld.service" ] && echo clean || echo leaked)" clean "R13-10 first-install rollback removes binary & unit"
check "$([ ! -e "$RB1/state/ai-controld.service.enabled" ] && [ ! -e "$RB1/state/ai-controld.service.active" ] && echo off || echo on)" off "R13-10 first-install rollback stops & disables replacement"
has "$(cat "$RB1/sysctl.log")" "stop ai-controld.service" "R13-10 first-install rollback calls systemctl stop"
has "$(cat "$RB1/sysctl.log")" "disable ai-controld.service" "R13-10 first-install rollback calls systemctl disable"

# 12b. Upgrade failure when prior ai-controld was disabled/inactive (and conflicting awccd was enabled/active)
RB2="$INST_T/rb-upgrade-disabled"
mkdir -p "$RB2/state" "$RB2/tmp" "$RB2/dst/bin" "$RB2/dst/unit" "$RB2/dst/var" "$RB2/dst/run"
printf '\x7fELF-PREV-BIN' > "$RB2/dst/bin/ai-controld"
chmod 0755 "$RB2/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-UNIT\n' > "$RB2/dst/unit/ai-controld.service"
chmod 0644 "$RB2/dst/unit/ai-controld.service"
touch "$RB2/state/ai-controld.service.loaded" "$RB2/state/awccd.service.loaded" "$RB2/state/awccd.service.enabled" "$RB2/state/awccd.service.active"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB2/sysctl.log"
    export MOCK_STATE_DIR="$RB2/state"
    export MOCK_AWCCD_PRESENT=1
    export MOCK_FAIL_ROLLBACK_RELOAD=0
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB2/dst/bin/ai-controld" \
        "$RB2/dst/unit/ai-controld.service" \
        "$RB2/dst/var" "$RB2/dst/run" "$RB2/tmp" \
        "$RB2/dst/run/daemon.sock" "" 2 0.01
) >"$RB2/out.log" 2>"$RB2/err.log"; rc2=$?
check "$([ "$rc2" -ne 0 ] && echo failed || echo ok)" failed "R13-10 disabled-upgrade readiness failure exits non-zero"
has "$(cat "$RB2/dst/unit/ai-controld.service")" "PREV-UNIT" "R13-10 disabled-upgrade restores previous unit file"
check "$(cmp -s <(printf '\x7fELF-PREV-BIN') "$RB2/dst/bin/ai-controld" && echo restored || echo wrong)" restored "R13-10 disabled-upgrade restores previous binary"
check "$([ ! -e "$RB2/state/ai-controld.service.enabled" ] && [ ! -e "$RB2/state/ai-controld.service.active" ] && echo off || echo on)" off "R13-10 disabled-upgrade does NOT start/enable previously disabled unit"
check "$([ -e "$RB2/state/awccd.service.enabled" ] && [ -e "$RB2/state/awccd.service.active" ] && echo restored || echo missing)" restored "R13-10 disabled-upgrade restores previously active conflicting awccd.service"

# 12c. Rollback failure -> retains backup directory on disk and prints backup path to stderr!
RB3="$INST_T/rb-fail-retain"
mkdir -p "$RB3/state" "$RB3/tmp" "$RB3/dst/bin" "$RB3/dst/unit" "$RB3/dst/var" "$RB3/dst/run"
printf '\x7fELF-PREV-KEEP' > "$RB3/dst/bin/ai-controld"
chmod 0755 "$RB3/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-KEEP\n' > "$RB3/dst/unit/ai-controld.service"
chmod 0644 "$RB3/dst/unit/ai-controld.service"
touch "$RB3/state/ai-controld.service.loaded" "$RB3/state/ai-controld.service.enabled" "$RB3/state/ai-controld.service.active"
echo "1001" > "$RB3/state/ai-controld.service.pid"
echo "inv-old-rb3" > "$RB3/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB3/sysctl.log"
    export MOCK_STATE_DIR="$RB3/state"
    export MOCK_AWCCD_PRESENT=0
    export MOCK_FAIL_ROLLBACK_RELOAD=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB3/dst/bin/ai-controld" \
        "$RB3/dst/unit/ai-controld.service" \
        "$RB3/dst/var" "$RB3/dst/run" "$RB3/tmp" \
        "$RB3/dst/run/daemon.sock" "" 2 0.01
) >"$RB3/out.log" 2>"$RB3/err.log"; rc3=$?
PRESERVED_DIR="$(find "$RB3/tmp" -maxdepth 1 -type d -name 'ai-control-upgrade.*' | head -n 1)"
check "$([ "$rc3" -ne 0 ] && echo failed || echo ok)" failed "R13-10 rollback failure exits non-zero"
check "$([ -n "$PRESERVED_DIR" ] && [ -f "$PRESERVED_DIR/ai-controld" ] && [ -f "$PRESERVED_DIR/ai-controld.service" ] && echo preserved || echo deleted)" preserved "R13-10 rollback failure retains backup dir on disk"
has "$(cat "$RB3/err.log")" "$PRESERVED_DIR" "R13-10 rollback failure prints preserved backup path to stderr"

# 12d. R14-06: Failed systemctl stop of previously active ai-controld.service -> aborts non-zero & preserves untouched files
RB4="$INST_T/rb-fail-stop"
mkdir -p "$RB4/state" "$RB4/tmp" "$RB4/dst/bin" "$RB4/dst/unit" "$RB4/dst/var" "$RB4/dst/run"
printf '\x7fELF-ORIG-STOP' > "$RB4/dst/bin/ai-controld"
chmod 0755 "$RB4/dst/bin/ai-controld"
printf '[Unit]\nDescription=ORIG-STOP\n' > "$RB4/dst/unit/ai-controld.service"
chmod 0644 "$RB4/dst/unit/ai-controld.service"
touch "$RB4/state/ai-controld.service.loaded" "$RB4/state/ai-controld.service.enabled" "$RB4/state/ai-controld.service.active"
echo "1001" > "$RB4/state/ai-controld.service.pid"
echo "inv-old-001" > "$RB4/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB4/sysctl.log"
    export MOCK_STATE_DIR="$RB4/state"
    export MOCK_FAIL_STOP_AI=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB4/dst/bin/ai-controld" \
        "$RB4/dst/unit/ai-controld.service" \
        "$RB4/dst/var" "$RB4/dst/run" "$RB4/tmp" \
        "$RB4/dst/run/daemon.sock" "" 2 0.01
) >"$RB4/out.log" 2>"$RB4/err.log"; rc4=$?
check "$([ "$rc4" -ne 0 ] && echo failed || echo ok)" failed "R14-06 failed stop of active ai-controld exits non-zero"
has "$(cat "$RB4/dst/unit/ai-controld.service")" "ORIG-STOP" "R14-06 failed stop preserves original unit untouched"
check "$(grep -q 'enable --now' "$RB4/sysctl.log" && echo ran || echo skipped)" skipped "R14-06 failed stop never invokes enable --now"

# 12e. R14-06: Failed disable --now of active conflicting awccd.service -> aborts non-zero & restarts prior ai-controld
RB5="$INST_T/rb-fail-conflict"
mkdir -p "$RB5/state" "$RB5/tmp" "$RB5/dst/bin" "$RB5/dst/unit" "$RB5/dst/var" "$RB5/dst/run"
printf '\x7fELF-ORIG-CONF' > "$RB5/dst/bin/ai-controld"
chmod 0755 "$RB5/dst/bin/ai-controld"
printf '[Unit]\nDescription=ORIG-CONF\n' > "$RB5/dst/unit/ai-controld.service"
chmod 0644 "$RB5/dst/unit/ai-controld.service"
touch "$RB5/state/ai-controld.service.loaded" "$RB5/state/ai-controld.service.enabled" "$RB5/state/ai-controld.service.active"
echo "1001" > "$RB5/state/ai-controld.service.pid"
echo "inv-old-001" > "$RB5/state/ai-controld.service.inv"
touch "$RB5/state/awccd.service.loaded" "$RB5/state/awccd.service.enabled" "$RB5/state/awccd.service.active"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB5/sysctl.log"
    export MOCK_STATE_DIR="$RB5/state"
    export MOCK_AWCCD_PRESENT=1
    export MOCK_FAIL_DISABLE_AWCCD=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB5/dst/bin/ai-controld" \
        "$RB5/dst/unit/ai-controld.service" \
        "$RB5/dst/var" "$RB5/dst/run" "$RB5/tmp" \
        "$RB5/dst/run/daemon.sock" "" 2 0.01
) >"$RB5/out.log" 2>"$RB5/err.log"; rc5=$?
check "$([ "$rc5" -ne 0 ] && echo failed || echo ok)" failed "R14-06 failed disable of active awccd exits non-zero"
has "$(cat "$RB5/dst/unit/ai-controld.service")" "ORIG-CONF" "R14-06 failed conflict stop preserves original unit"
check "$([ -e "$RB5/state/ai-controld.service.active" ] && echo active || echo down)" active "R14-06 failed conflict stop restores previously active ai-controld"

# 12f. R14-06: Stale socket + unchanged MainPID & InvocationID -> rejected by readiness & triggers rollback!
RB6="$INST_T/rb-stale-ident"
mkdir -p "$RB6/state" "$RB6/tmp" "$RB6/dst/bin" "$RB6/dst/unit" "$RB6/dst/var" "$RB6/dst/run"
printf '\x7fELF-PREV-STALE' > "$RB6/dst/bin/ai-controld"
chmod 0755 "$RB6/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-STALE\n' > "$RB6/dst/unit/ai-controld.service"
chmod 0644 "$RB6/dst/unit/ai-controld.service"
touch "$RB6/state/ai-controld.service.loaded" "$RB6/state/ai-controld.service.enabled" "$RB6/state/ai-controld.service.active"
echo "1001" > "$RB6/state/ai-controld.service.pid"
echo "inv-old-001" > "$RB6/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB6/sysctl.log"
    export MOCK_STATE_DIR="$RB6/state"
    export MOCK_STALE_PID_INV=1
    export MOCK_OLD_PID=1001
    export MOCK_OLD_INV=inv-old-001
    export MOCK_CREATE_SOCK="$RB6/dst/run/daemon.sock"
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB6/dst/bin/ai-controld" \
        "$RB6/dst/unit/ai-controld.service" \
        "$RB6/dst/var" "$RB6/dst/run" "$RB6/tmp" \
        "$RB6/dst/run/daemon.sock" "" 2 0.01
) >"$RB6/out.log" 2>"$RB6/err.log"; rc6=$?
check "$([ "$rc6" -ne 0 ] && echo rejected || echo accepted)" rejected "R14-06 stale socket + unchanged MainPID/InvocationID rejected"
has "$(cat "$RB6/dst/unit/ai-controld.service")" "PREV-STALE" "R14-06 stale replacement identity rolls back to previous unit"
check "$(cmp -s <(printf '\x7fELF-PREV-STALE') "$RB6/dst/bin/ai-controld" && echo restored || echo wrong)" restored "R14-06 stale replacement identity rolls back to previous binary"

# 12g. R14-06 positive control: fresh MainPID + fresh InvocationID + socket succeeds cleanly
RB7="$INST_T/rb-fresh-ok"
mkdir -p "$RB7/state" "$RB7/tmp" "$RB7/dst/bin" "$RB7/dst/unit" "$RB7/dst/var" "$RB7/dst/run"
printf '\x7fELF-PREV-OK' > "$RB7/dst/bin/ai-controld"
chmod 0755 "$RB7/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-OK\n' > "$RB7/dst/unit/ai-controld.service"
chmod 0644 "$RB7/dst/unit/ai-controld.service"
touch "$RB7/state/ai-controld.service.loaded" "$RB7/state/ai-controld.service.enabled" "$RB7/state/ai-controld.service.active"
echo "1001" > "$RB7/state/ai-controld.service.pid"
echo "inv-old-001" > "$RB7/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB7/sysctl.log"
    export MOCK_STATE_DIR="$RB7/state"
    export MOCK_STALE_PID_INV=0
    export MOCK_NEW_PID=2002
    export MOCK_NEW_INV=inv-new-002
    export MOCK_CREATE_SOCK="$RB7/dst/run/daemon.sock"
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB7/dst/bin/ai-controld" \
        "$RB7/dst/unit/ai-controld.service" \
        "$RB7/dst/var" "$RB7/dst/run" "$RB7/tmp" \
        "$RB7/dst/run/daemon.sock" "" 2 0.01
) >"$RB7/out.log" 2>"$RB7/err.log"; rc7=$?
check "$rc7" 0 "R14-06 fresh MainPID + fresh InvocationID + socket succeeds cleanly"
has "$(cat "$RB7/dst/unit/ai-controld.service")" "Description=test" "R14-06 successful upgrade installs new unit"
check "$([ -z "$(find "$RB7/tmp" -mindepth 1 -maxdepth 1)" ] && echo clean || echo leaked)" clean "R14-06 successful upgrade cleans up stage & backup dirs"

# 12h. R15-08: Failed systemctl show property query during shutdown verification -> aborts non-zero & rolls back!
RB8="$INST_T/rb-show-stop-fail"
mkdir -p "$RB8/state" "$RB8/tmp" "$RB8/dst/bin" "$RB8/dst/unit" "$RB8/dst/var" "$RB8/dst/run"
printf '\x7fELF-PREV-SHOWSTOP' > "$RB8/dst/bin/ai-controld"
chmod 0755 "$RB8/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-SHOWSTOP\n' > "$RB8/dst/unit/ai-controld.service"
chmod 0644 "$RB8/dst/unit/ai-controld.service"
touch "$RB8/state/ai-controld.service.loaded" "$RB8/state/ai-controld.service.enabled" "$RB8/state/ai-controld.service.active"
echo "1001" > "$RB8/state/ai-controld.service.pid"
echo "inv-old-008" > "$RB8/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB8/sysctl.log"
    export MOCK_STATE_DIR="$RB8/state"
    export MOCK_FAIL_SHOW_STOP=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB8/dst/bin/ai-controld" \
        "$RB8/dst/unit/ai-controld.service" \
        "$RB8/dst/var" "$RB8/dst/run" "$RB8/tmp" \
        "$RB8/dst/run/daemon.sock" "" 2 0.01
) >"$RB8/out.log" 2>"$RB8/err.log"; rc8=$?
check "$([ "$rc8" -ne 0 ] && echo failed || echo ok)" failed "R15-08 failed systemctl show during shutdown exits non-zero"
has "$(cat "$RB8/dst/unit/ai-controld.service")" "PREV-SHOWSTOP" "R15-08 failed shutdown query preserves original unit"
check "$([ -e "$RB8/state/ai-controld.service.active" ] && echo active || echo down)" active "R15-08 failed shutdown query rolls back & restarts prior ai-controld"

# 12i. R15-08: Empty/unavailable InvocationID during post-start readiness -> rejected & rolls back!
RB9="$INST_T/rb-empty-inv"
mkdir -p "$RB9/state" "$RB9/tmp" "$RB9/dst/bin" "$RB9/dst/unit" "$RB9/dst/var" "$RB9/dst/run"
printf '\x7fELF-PREV-EMPTYINV' > "$RB9/dst/bin/ai-controld"
chmod 0755 "$RB9/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-EMPTYINV\n' > "$RB9/dst/unit/ai-controld.service"
chmod 0644 "$RB9/dst/unit/ai-controld.service"
touch "$RB9/state/ai-controld.service.loaded" "$RB9/state/ai-controld.service.enabled" "$RB9/state/ai-controld.service.active"
echo "1001" > "$RB9/state/ai-controld.service.pid"
echo "inv-old-009" > "$RB9/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB9/sysctl.log"
    export MOCK_STATE_DIR="$RB9/state"
    export MOCK_EMPTY_NEW_INV=1
    export MOCK_NEW_PID=2009
    export MOCK_CREATE_SOCK="$RB9/dst/run/daemon.sock"
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB9/dst/bin/ai-controld" \
        "$RB9/dst/unit/ai-controld.service" \
        "$RB9/dst/var" "$RB9/dst/run" "$RB9/tmp" \
        "$RB9/dst/run/daemon.sock" "" 2 0.01
) >"$RB9/out.log" 2>"$RB9/err.log"; rc9=$?
check "$([ "$rc9" -ne 0 ] && echo rejected || echo accepted)" rejected "R15-08 empty replacement InvocationID rejected by readiness"
has "$(cat "$RB9/dst/unit/ai-controld.service")" "PREV-EMPTYINV" "R15-08 empty InvocationID rolls back to previous unit"

# 12j. R15-08: Failed systemctl show property query during post-start readiness -> rejected & rolls back!
RB10="$INST_T/rb-show-ready-fail"
mkdir -p "$RB10/state" "$RB10/tmp" "$RB10/dst/bin" "$RB10/dst/unit" "$RB10/dst/var" "$RB10/dst/run"
printf '\x7fELF-PREV-SHOWRDY' > "$RB10/dst/bin/ai-controld"
chmod 0755 "$RB10/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-SHOWRDY\n' > "$RB10/dst/unit/ai-controld.service"
chmod 0644 "$RB10/dst/unit/ai-controld.service"
touch "$RB10/state/ai-controld.service.loaded" "$RB10/state/ai-controld.service.enabled" "$RB10/state/ai-controld.service.active"
echo "1001" > "$RB10/state/ai-controld.service.pid"
echo "inv-old-010" > "$RB10/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB10/sysctl.log"
    export MOCK_STATE_DIR="$RB10/state"
    export MOCK_FAIL_SHOW_READY=1
    export MOCK_CREATE_SOCK="$RB10/dst/run/daemon.sock"
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB10/dst/bin/ai-controld" \
        "$RB10/dst/unit/ai-controld.service" \
        "$RB10/dst/var" "$RB10/dst/run" "$RB10/tmp" \
        "$RB10/dst/run/daemon.sock" "" 2 0.01
) >"$RB10/out.log" 2>"$RB10/err.log"; rc10=$?
check "$([ "$rc10" -ne 0 ] && echo rejected || echo accepted)" rejected "R15-08 failed systemctl show during readiness rejected"
has "$(cat "$RB10/dst/unit/ai-controld.service")" "PREV-SHOWRDY" "R15-08 failed readiness query rolls back to previous unit"

# 12k. R16-07: Failed initial ActiveState/UnitFileState query on ai-controld.service aborts BEFORE stopping/replacing!
RB11="$INST_T/rb-init-state-ai"
mkdir -p "$RB11/state" "$RB11/tmp" "$RB11/dst/bin" "$RB11/dst/unit" "$RB11/dst/var" "$RB11/dst/run"
printf '\x7fELF-PREV-INITAI' > "$RB11/dst/bin/ai-controld"
chmod 0755 "$RB11/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-INITAI\n' > "$RB11/dst/unit/ai-controld.service"
chmod 0644 "$RB11/dst/unit/ai-controld.service"
touch "$RB11/state/ai-controld.service.loaded" "$RB11/state/ai-controld.service.enabled" "$RB11/state/ai-controld.service.active"
echo "1001" > "$RB11/state/ai-controld.service.pid"
echo "inv-old-011" > "$RB11/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB11/sysctl.log"
    export MOCK_STATE_DIR="$RB11/state"
    export MOCK_FAIL_INIT_STATE_AI=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB11/dst/bin/ai-controld" \
        "$RB11/dst/unit/ai-controld.service" \
        "$RB11/dst/var" "$RB11/dst/run" "$RB11/tmp" \
        "$RB11/dst/run/daemon.sock" "" 2 0.01
) >"$RB11/out.log" 2>"$RB11/err.log"; rc11=$?
check "$([ "$rc11" -ne 0 ] && echo failed || echo ok)" failed "R16-07 failed initial state query on ai-controld exits non-zero"
check "$(grep -q '^stop ' "$RB11/sysctl.log" && echo stopped || echo untouched)" untouched "R16-07 failed initial ai-controld state query aborts before stopping"
has "$(cat "$RB11/dst/unit/ai-controld.service")" "PREV-INITAI" "R16-07 failed initial ai-controld state query preserves unit"

# 12l. R16-07: Failed initial state query on loaded conflicting awccd.service aborts cleanly WITHOUT stopping ai-controld!
RB12="$INST_T/rb-init-state-awccd"
mkdir -p "$RB12/state" "$RB12/tmp" "$RB12/dst/bin" "$RB12/dst/unit" "$RB12/dst/var" "$RB12/dst/run"
printf '\x7fELF-PREV-INITAW' > "$RB12/dst/bin/ai-controld"
chmod 0755 "$RB12/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-INITAW\n' > "$RB12/dst/unit/ai-controld.service"
chmod 0644 "$RB12/dst/unit/ai-controld.service"
touch "$RB12/state/ai-controld.service.loaded" "$RB12/state/ai-controld.service.enabled" "$RB12/state/ai-controld.service.active"
echo "1001" > "$RB12/state/ai-controld.service.pid"
echo "inv-old-012" > "$RB12/state/ai-controld.service.inv"
touch "$RB12/state/awccd.service.loaded" "$RB12/state/awccd.service.enabled" "$RB12/state/awccd.service.active"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB12/sysctl.log"
    export MOCK_STATE_DIR="$RB12/state"
    export MOCK_AWCCD_PRESENT=1
    export MOCK_FAIL_INIT_STATE_AWCCD=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB12/dst/bin/ai-controld" \
        "$RB12/dst/unit/ai-controld.service" \
        "$RB12/dst/var" "$RB12/dst/run" "$RB12/tmp" \
        "$RB12/dst/run/daemon.sock" "" 2 0.01
) >"$RB12/out.log" 2>"$RB12/err.log"; rc12=$?
check "$([ "$rc12" -ne 0 ] && echo failed || echo ok)" failed "R16-07 failed initial state query on loaded awccd exits non-zero"
check "$([ -e "$RB12/state/ai-controld.service.active" ] && ! grep -q '^stop ' "$RB12/sysctl.log" && echo active || echo stopped)" active "R16-07 failed initial awccd state query leaves ai-controld active & untouched"

# 12m. R16-07: Empty/unknown UnitFileState on loaded ai-controld.service aborts BEFORE stopping/replacing!
RB13="$INST_T/rb-empty-unitstate"
mkdir -p "$RB13/state" "$RB13/tmp" "$RB13/dst/bin" "$RB13/dst/unit" "$RB13/dst/var" "$RB13/dst/run"
printf '\x7fELF-PREV-EMPTYUS' > "$RB13/dst/bin/ai-controld"
chmod 0755 "$RB13/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-EMPTYUS\n' > "$RB13/dst/unit/ai-controld.service"
chmod 0644 "$RB13/dst/unit/ai-controld.service"
touch "$RB13/state/ai-controld.service.loaded" "$RB13/state/ai-controld.service.active"
echo "1001" > "$RB13/state/ai-controld.service.pid"
echo "inv-old-013" > "$RB13/state/ai-controld.service.inv"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB13/sysctl.log"
    export MOCK_STATE_DIR="$RB13/state"
    export MOCK_EMPTY_UNIT_STATE_AI=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB13/dst/bin/ai-controld" \
        "$RB13/dst/unit/ai-controld.service" \
        "$RB13/dst/var" "$RB13/dst/run" "$RB13/tmp" \
        "$RB13/dst/run/daemon.sock" "" 2 0.01
) >"$RB13/out.log" 2>"$RB13/err.log"; rc13=$?
check "$([ "$rc13" -ne 0 ] && echo failed || echo ok)" failed "R16-07 empty UnitFileState on loaded ai-controld exits non-zero"
check "$(grep -q '^stop ' "$RB13/sysctl.log" && echo stopped || echo untouched)" untouched "R16-07 empty UnitFileState aborts before stopping"

# 12n. R17-08: enabled-runtime scope on ai-controld & conflicting awccd is restored via `enable --runtime` (NEVER persistent `enable`)!
RB14="$INST_T/rb-enabled-runtime"
mkdir -p "$RB14/state" "$RB14/tmp" "$RB14/dst/bin" "$RB14/dst/unit" "$RB14/dst/var" "$RB14/dst/run"
printf '\x7fELF-PREV-RT' > "$RB14/dst/bin/ai-controld"
chmod 0755 "$RB14/dst/bin/ai-controld"
printf '[Unit]\nDescription=PREV-RT\n' > "$RB14/dst/unit/ai-controld.service"
chmod 0644 "$RB14/dst/unit/ai-controld.service"
touch "$RB14/state/ai-controld.service.loaded" "$RB14/state/ai-controld.service.enabled-runtime" "$RB14/state/ai-controld.service.active"
echo "1001" > "$RB14/state/ai-controld.service.pid"
echo "inv-old-014" > "$RB14/state/ai-controld.service.inv"
touch "$RB14/state/awccd.service.loaded" "$RB14/state/awccd.service.enabled-runtime" "$RB14/state/awccd.service.active"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB14/sysctl.log"
    export MOCK_STATE_DIR="$RB14/state"
    export MOCK_AWCCD_PRESENT=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB14/dst/bin/ai-controld" \
        "$RB14/dst/unit/ai-controld.service" \
        "$RB14/dst/var" "$RB14/dst/run" "$RB14/tmp" \
        "$RB14/dst/run/daemon.sock" "" 2 0.01
) >"$RB14/out.log" 2>"$RB14/err.log"; rc14=$?
check "$([ "$rc14" -ne 0 ] && echo failed || echo ok)" failed "R17-08 enabled-runtime readiness failure exits non-zero"
has "$(cat "$RB14/sysctl.log")" "enable --runtime ai-controld.service" "R17-08 rollback restores ai-controld via enable --runtime"
has "$(cat "$RB14/sysctl.log")" "enable --runtime awccd.service" "R17-08 rollback restores awccd via enable --runtime"
check "$(grep -qE '^enable (ai-controld|awccd)\.service$' "$RB14/sysctl.log" && echo persisted || echo runtime-only)" runtime-only "R17-08 rollback NEVER calls persistent enable on enabled-runtime units"
check "$([ -e "$RB14/state/ai-controld.service.enabled-runtime" ] && [ ! -e "$RB14/state/ai-controld.service.enabled" ] && echo ok || echo bad)" ok "R17-08 ai-controld stays runtime-enabled only"
check "$([ -e "$RB14/state/awccd.service.enabled-runtime" ] && [ ! -e "$RB14/state/awccd.service.enabled" ] && echo ok || echo bad)" ok "R17-08 awccd stays runtime-enabled only"

# 12o. R17-08: Active vendor-provided units (NO local /etc/systemd/system unit file backup!) are restarted on rollback!
RB15="$INST_T/rb-vendor-unit"
mkdir -p "$RB15/state" "$RB15/tmp" "$RB15/dst/bin" "$RB15/dst/unit" "$RB15/dst/var" "$RB15/dst/run"
# Deliberately NO $RB15/dst/unit/ai-controld.service file (simulating /usr/lib/systemd/system vendor unit!)
touch "$RB15/state/ai-controld.service.loaded" "$RB15/state/ai-controld.service.enabled-runtime" "$RB15/state/ai-controld.service.active"
echo "1001" > "$RB15/state/ai-controld.service.pid"
echo "inv-old-015" > "$RB15/state/ai-controld.service.inv"
touch "$RB15/state/awccd.service.loaded" "$RB15/state/awccd.service.active"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB15/sysctl.log"
    export MOCK_STATE_DIR="$RB15/state"
    export MOCK_AWCCD_PRESENT=1
    source "$REPO/install.sh"
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB15/dst/bin/ai-controld" \
        "$RB15/dst/unit/ai-controld.service" \
        "$RB15/dst/var" "$RB15/dst/run" "$RB15/tmp" \
        "$RB15/dst/run/daemon.sock" "" 2 0.01
) >"$RB15/out.log" 2>"$RB15/err.log"; rc15=$?
check "$([ "$rc15" -ne 0 ] && echo failed || echo ok)" failed "R17-08 vendor-unit readiness failure exits non-zero"
check "$([ ! -e "$RB15/dst/unit/ai-controld.service" ] && echo clean || echo leaked)" clean "R17-08 vendor-unit rollback removes newly written local /etc unit"
has "$(cat "$RB15/sysctl.log")" "start ai-controld.service" "R17-08 vendor-unit rollback restarts active vendor ai-controld without local backup"
has "$(cat "$RB15/sysctl.log")" "start awccd.service" "R17-08 vendor-unit rollback restarts active vendor awccd"
check "$([ -e "$RB15/state/ai-controld.service.active" ] && [ -e "$RB15/state/awccd.service.active" ] && echo active || echo down)" active "R17-08 both active vendor units are active again after rollback"

# 12p. R18-07: GMode config absent before install + ENABLE_GMODE=1 -> written then removed on rollback!
RB16="$INST_T/rb-gmode-absent"
mkdir -p "$RB16/state" "$RB16/tmp" "$RB16/dst/bin" "$RB16/dst/unit" "$RB16/dst/var" "$RB16/dst/run" "$RB16/etc/modprobe.d"
GMODE16="$RB16/etc/modprobe.d/alienware-wmi-gmode.conf"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB16/sysctl.log"
    export MOCK_STATE_DIR="$RB16/state"
    export MOCK_MODINFO_ALIENWARE=1
    export MOCK_MODPROBE_LOG="$RB16/modprobe.log"
    source "$REPO/install.sh"
    ENABLE_GMODE=1
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB16/dst/bin/ai-controld" \
        "$RB16/dst/unit/ai-controld.service" \
        "$RB16/dst/var" "$RB16/dst/run" "$RB16/tmp" \
        "$RB16/dst/run/daemon.sock" "$GMODE16" 2 0.01
) >"$RB16/out.log" 2>"$RB16/err.log"; rc16=$?
check "$([ "$rc16" -ne 0 ] && echo failed || echo ok)" failed "R18-07 absent-GMode readiness failure exits non-zero"
has "$(cat "$RB16/out.log")" "Wrote $GMODE16" "R18-07 install wrote GMode conf before failing"
check "$([ ! -e "$GMODE16" ] && echo removed || echo leaked)" removed "R18-07 rollback removes newly created GMode conf"

# 12q. R18-07: GMode config existing custom contents & mode 0640 + ENABLE_GMODE=1 -> overwritten then exact original restored on rollback!
RB17="$INST_T/rb-gmode-existing"
mkdir -p "$RB17/state" "$RB17/tmp" "$RB17/dst/bin" "$RB17/dst/unit" "$RB17/dst/var" "$RB17/dst/run" "$RB17/etc/modprobe.d"
GMODE17="$RB17/etc/modprobe.d/alienware-wmi-gmode.conf"
printf 'options alienware_wmi custom_opt=42\n' > "$GMODE17"
chmod 0640 "$GMODE17"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB17/sysctl.log"
    export MOCK_STATE_DIR="$RB17/state"
    export MOCK_MODINFO_ALIENWARE=1
    export MOCK_MODPROBE_LOG="$RB17/modprobe.log"
    source "$REPO/install.sh"
    ENABLE_GMODE=1
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB17/dst/bin/ai-controld" \
        "$RB17/dst/unit/ai-controld.service" \
        "$RB17/dst/var" "$RB17/dst/run" "$RB17/tmp" \
        "$RB17/dst/run/daemon.sock" "$GMODE17" 2 0.01
) >"$RB17/out.log" 2>"$RB17/err.log"; rc17=$?
check "$([ "$rc17" -ne 0 ] && echo failed || echo ok)" failed "R18-07 existing-GMode overwrite readiness failure exits non-zero"
has "$(cat "$RB17/out.log")" "Wrote $GMODE17" "R18-07 install overwrote existing GMode conf before failing"
check "$(cat "$GMODE17")" "options alienware_wmi custom_opt=42" "R18-07 rollback restores exact original custom GMode contents"
check "$(stat -c '%a' "$GMODE17")" "640" "R18-07 rollback restores exact original GMode permissions"

# 12r. R18-07: GMode config existing custom contents + ENABLE_GMODE=0 -> removed during install then restored on rollback!
RB18="$INST_T/rb-gmode-remove"
mkdir -p "$RB18/state" "$RB18/tmp" "$RB18/dst/bin" "$RB18/dst/unit" "$RB18/dst/var" "$RB18/dst/run" "$RB18/etc/modprobe.d"
GMODE18="$RB18/etc/modprobe.d/alienware-wmi-gmode.conf"
printf 'options alienware_wmi keep_me=1\n' > "$GMODE18"
chmod 0640 "$GMODE18"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB18/sysctl.log"
    export MOCK_STATE_DIR="$RB18/state"
    export MOCK_MODINFO_ALIENWARE=1
    export MOCK_MODPROBE_LOG="$RB18/modprobe.log"
    source "$REPO/install.sh"
    ENABLE_GMODE=0
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB18/dst/bin/ai-controld" \
        "$RB18/dst/unit/ai-controld.service" \
        "$RB18/dst/var" "$RB18/dst/run" "$RB18/tmp" \
        "$RB18/dst/run/daemon.sock" "$GMODE18" 2 0.01
) >"$RB18/out.log" 2>"$RB18/err.log"; rc18=$?
check "$([ "$rc18" -ne 0 ] && echo failed || echo ok)" failed "R18-07 existing-GMode removal readiness failure exits non-zero"
has "$(cat "$RB18/out.log")" "Removed $GMODE18" "R18-07 install removed existing GMode conf before failing"
check "$(cat "$GMODE18")" "options alienware_wmi keep_me=1" "R18-07 rollback restores removed GMode conf contents"
check "$(stat -c '%a' "$GMODE18")" "640" "R18-07 rollback restores removed GMode conf permissions"

# 12s. R18-07: Symlink at GMode config path rejected cleanly before touching units
RB19="$INST_T/rb-gmode-symlink"
mkdir -p "$RB19/state" "$RB19/tmp" "$RB19/dst/bin" "$RB19/dst/unit" "$RB19/dst/var" "$RB19/dst/run" "$RB19/etc/modprobe.d"
printf 'victim\n' > "$RB19/victim.conf"
ln -s "$RB19/victim.conf" "$RB19/etc/modprobe.d/alienware-wmi-gmode.conf"
(
    export PATH="$MOCK_BIN:$PATH"
    export MOCK_SYSCTL_LOG="$RB19/sysctl.log"
    export MOCK_STATE_DIR="$RB19/state"
    export MOCK_MODINFO_ALIENWARE=1
    source "$REPO/install.sh"
    ENABLE_GMODE=1
    _install_daemon_tx \
        "$INST_T/safe-root/target/release/ai-controld" \
        "$INST_T/safe-root/systemd/ai-controld.service" \
        "$INST_T/safe-root" \
        "$RB19/dst/bin/ai-controld" \
        "$RB19/dst/unit/ai-controld.service" \
        "$RB19/dst/var" "$RB19/dst/run" "$RB19/tmp" \
        "$RB19/dst/run/daemon.sock" "$RB19/etc/modprobe.d/alienware-wmi-gmode.conf" 2 0.01
) >"$RB19/out.log" 2>"$RB19/err.log"; rc19=$?
check "$([ "$rc19" -ne 0 ] && echo rejected || echo accepted)" rejected "R18-07 symlink GMode config path rejected"
check "$(cat "$RB19/victim.conf")" "victim" "R18-07 symlink target left untouched"

echo "app: $pass passed, $fail failed"
[ "$fail" = 0 ]
