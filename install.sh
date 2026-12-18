#!/usr/bin/env bash
# AI Fedora Control Center — Unified Installer
#
# Usage:
#   ./install.sh                  Build Rust workspace & install user binaries, extension, app & Desktop shim
#   sudo ./install.sh --daemon    Install /usr/local/bin/ai-controld + systemd ai-controld.service (disables awccd)
#   ./install.sh --all            Build & install user side, then invoke /usr/bin/sudo for --daemon
#   ./install.sh --skip-build     Reuse existing target/release binaries
#   ./install.sh --no-desktop-link Skip ~/Desktop/update.py symlink
#   ./install.sh --enable-gmode    (with --daemon, G-Series ONLY) Enable alienware_wmi force_gmode=1

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
UUID="ai-control@danielmapar"
APP_ID="io.github.danielmapar.AiControl"

MODE="user"
SKIP_BUILD=0
DESKTOP_LINK=1
ENABLE_GMODE=0

parse_args() {
    for arg in "$@"; do
        case "$arg" in
            --user) MODE="user" ;;
            --daemon) MODE="daemon" ;;
            --all) MODE="all" ;;
            --skip-build) SKIP_BUILD=1 ;;
            --no-desktop-link) DESKTOP_LINK=0 ;;
            --enable-gmode) ENABLE_GMODE=1 ;;
            --no-gmode) ENABLE_GMODE=0 ;;
            -h|--help)
                sed -n '2,12p' "${BASH_SOURCE[0]}" | sed 's/^# \?//'
                exit 0
                ;;
            *)
                echo "Unknown option: $arg" >&2
                exit 2
                ;;
        esac
    done
}

export PATH="$HOME/.cargo/bin:$PATH"

build_workspace() {
    if [[ "$SKIP_BUILD" -eq 1 ]]; then
        echo "==> Reusing prebuilt target/release binaries (--skip-build)"
        return 0
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        echo "Error: cargo not found in PATH (install Rust via rustup)." >&2
        exit 1
    fi
    echo "==> Building unified pure-Rust workspace (release, fat LTO)..."
    (cd "$ROOT" && cargo build --release --workspace)
}

install_user() {
    if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
        echo "Do not run user install as root; run ./install.sh as your regular user (and sudo ./install.sh --daemon for the root daemon)." >&2
        exit 1
    fi

    build_workspace

    local bin_dir="$HOME/.local/bin"
    local ext_dir="$HOME/.local/share/gnome-shell/extensions/$UUID"
    local app_dir="$HOME/.local/share/applications"
    local icon_dir="$HOME/.local/share/icons/hicolor/scalable/apps"
    local sym_icon_dir="$HOME/.local/share/icons/hicolor/symbolic/apps"

    mkdir -p "$bin_dir" "$ext_dir/icons" "$ext_dir/model" "$ext_dir/services" "$ext_dir/hardware" \
        "$app_dir" "$icon_dir" "$sym_icon_dir" "$HOME/.cache/ai-control"
    chmod 0700 "$HOME/.cache/ai-control"

    echo "==> Installing Rust binaries & unified CLI into $bin_dir..."
    install -m 0755 "$ROOT/target/release/ai-control-updater" "$bin_dir/ai-control-updater"
    install -m 0755 "$ROOT/target/release/ai-control-schedule" "$bin_dir/ai-control-schedule"
    local units="${XDG_DATA_HOME:-$HOME/.local/share}/systemd/user"
    install -Dm0644 "$ROOT/systemd/ai-control-update.service" "$units/ai-control-update.service"
    if systemctl --user is-active --quiet ai-control-update.timer 2>/dev/null; then
        systemctl --user daemon-reload
    fi
    install -m 0755 "$ROOT/target/release/ai-control-hw" "$bin_dir/ai-control-hw"
    install -m 0755 "$ROOT/app/ai-control" "$bin_dir/ai-control"

    if [[ "$DESKTOP_LINK" -eq 1 && -d "$HOME/Desktop" && -f "$ROOT/updater/rust-shim.py" ]]; then
        chmod +x "$ROOT/updater/rust-shim.py"
        ln -sfn "$ROOT/updater/rust-shim.py" "$HOME/Desktop/update.py"
        echo "    Linked ~/Desktop/update.py -> $ROOT/updater/rust-shim.py"
    fi

    echo "==> Installing GNOME Shell extension ($UUID) into $ext_dir..."
    local tag
    tag="$(date +%Y%m%d%H%M%S)"
    rm -f "$ext_dir"/ui-*.js

    local ext_src="$ROOT/extension/$UUID"
    install -m 0644 "$ext_src/metadata.json" "$ext_dir/metadata.json"
    install -m 0644 "$ext_src/extension.js" "$ext_dir/extension.js"
    install -m 0644 "$ext_src/widgets.js" "$ext_dir/widgets.js"
    install -m 0644 "$ext_src/gauges.js" "$ext_dir/gauges.js"
    install -m 0644 "$ext_src/shell-chrome.js" "$ext_dir/shell-chrome.js"
    install -m 0644 "$ext_src/tab-updates.js" "$ext_dir/tab-updates.js"
    install -m 0644 "$ext_src/tab-optimize.js" "$ext_dir/tab-optimize.js"
    install -m 0644 "$ext_src/tab-hardware.js" "$ext_dir/tab-hardware.js"
    install -m 0644 "$ext_src/ui.js" "$ext_dir/ui.js"
    install -m 0644 "$ext_src/ui.js" "$ext_dir/ui-${tag}.js"

    for sub in model services hardware; do
        rm -f "$ext_dir/$sub"/*.js
        for jsf in "$ext_src/$sub"/*.js; do
            [[ -f "$jsf" ]] && install -m 0644 "$jsf" "$ext_dir/$sub/$(basename "$jsf")"
        done
    done

    printf 'ui-%s.js\n' "$tag" > "$ext_dir/ui-current"
    printf '%s\n' "$ROOT" > "$ext_dir/repo-root"
    chmod 0644 "$ext_dir/ui-current" "$ext_dir/repo-root"

    # Assemble stylesheet.css directly into the install destination (never dirtying the git checkout)
    /usr/bin/bash "$ROOT/verify/build-css.sh" "$ext_src" "$ext_dir/stylesheet.css"

    for svg in "$ext_src"/icons/*.svg; do
        [[ -f "$svg" ]] && install -m 0644 "$svg" "$ext_dir/icons/$(basename "$svg")"
    done

    echo "==> Installing Activities desktop app & icon..."
    install -m 0644 "$ROOT/app/${APP_ID}.svg" "$icon_dir/${APP_ID}.svg"
    if [[ -f "$ROOT/app/${APP_ID}-symbolic.svg" ]]; then
        install -m 0644 "$ROOT/app/${APP_ID}-symbolic.svg" "$sym_icon_dir/${APP_ID}-symbolic.svg"
    fi
    sed "s|@BIN@|$bin_dir/ai-control|g" "$ROOT/app/${APP_ID}.desktop.in" > "$app_dir/${APP_ID}.desktop"
    chmod 0644 "$app_dir/${APP_ID}.desktop"
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$app_dir" >/dev/null 2>&1 || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true

    if command -v gnome-extensions >/dev/null 2>&1; then
        # Disable superseded standalone extensions so there is strictly ONE unified top-bar icon!
        for legacy in "ai-updater@danielmapar" "ai-fan-control@danielmapar" "ai-system@danielmapar"; do
            gnome-extensions disable "$legacy" >/dev/null 2>&1 || true
        done
        # Hot-reload if GNOME Shell already knows our UUID
        if gnome-extensions info "$UUID" >/dev/null 2>&1; then
            gnome-extensions disable "$UUID" >/dev/null 2>&1 || true
            sleep 0.2
            gnome-extensions enable "$UUID" >/dev/null 2>&1 || true
            echo "    Hot-reloaded $UUID (ui-${tag}.js)"
        else
            if command -v gsettings >/dev/null 2>&1; then
                local cur
                cur="$(gsettings get org.gnome.shell enabled-extensions 2>/dev/null || echo "[]")"
                if [[ "$cur" != *"$UUID"* ]]; then
                    if [[ "$cur" == "@as []" || "$cur" == "[]" ]]; then
                        gsettings set org.gnome.shell enabled-extensions "['$UUID']" >/dev/null 2>&1 || true
                    else
                        gsettings set org.gnome.shell enabled-extensions "${cur%]}, '$UUID']" >/dev/null 2>&1 || true
                    fi
                fi
            fi
            echo "    Registered $UUID in GNOME Shell enabled-extensions (log out & back in once to load the new extension)."
        fi
    fi

    echo "==> User install complete!"
}

# Preflight mode guard: rejects group/world-writable (0022) and setuid/setgid (06000) modes.
check_not_group_or_world_writable() {
    local target="$1"
    local label="$2"
    local mode
    mode="$(stat -c '%a' "$target" 2>/dev/null || true)"
    if [[ ! "$mode" =~ ^[0-7]{3,4}$ ]]; then
        echo "Error: cannot inspect permissions of $label ($target)." >&2
        return 1
    fi
    if (( (8#$mode & 0022) != 0 )); then
        echo "Error: $label ($target) is group- or world-writable (mode $mode); aborting." >&2
        return 1
    fi
    if (( (8#$mode & 06000) != 0 )); then
        echo "Error: $label ($target) has setuid/setgid bits set (mode $mode); aborting." >&2
        return 1
    fi
    return 0
}

check_dir_safe() {
    local dir="$1"
    if [[ -L "$dir" || ! -d "$dir" ]]; then
        echo "Error: directory $dir is missing or a symlink." >&2
        return 1
    fi
    check_not_group_or_world_writable "$dir" "directory" || return 1
    return 0
}

validate_daemon_artifact() {
    local target="$1"
    local require_exec="${2:-0}"
    local require_elf="${3:-0}"
    local boundary_dir="${4:-}"

    if [[ -L "$target" || ! -f "$target" || ! -s "$target" ]]; then
        echo "Error: $target is missing, empty, symlinked, or not a regular file." >&2
        return 1
    fi
    if [[ "$require_exec" -eq 1 && ! -x "$target" ]]; then
        echo "Error: $target is not executable. Run './install.sh' first." >&2
        return 1
    fi
    check_not_group_or_world_writable "$target" "artifact" || return 1

    local parent
    parent="$(dirname "$target")"
    check_dir_safe "$parent" || return 1

    if [[ -n "$boundary_dir" ]]; then
        local cur="$parent"
        while [[ "$cur" == "$boundary_dir" || "$cur" == "$boundary_dir/"* ]]; do
            check_dir_safe "$cur" || return 1
            [[ "$cur" == "$boundary_dir" ]] && break
            cur="$(dirname "$cur")"
        done
    fi

    if [[ "$require_elf" -eq 1 ]]; then
        local elf_magic
        elf_magic="$(od -An -tx1 -N4 "$target" | tr -d ' \n')"
        if [[ "$elf_magic" != "7f454c46" ]]; then
            echo "Error: $target is not a valid ELF executable; aborting before replacing running daemon." >&2
            return 1
        fi
    fi
    return 0
}

stage_daemon_artifacts() {
    local daemon_bin="$1"
    local unit_src="$2"
    local stage_dir="$3"
    local boundary_dir="${4:-}"

    validate_daemon_artifact "$daemon_bin" 1 1 "$boundary_dir" || return 1
    validate_daemon_artifact "$unit_src" 0 0 "$boundary_dir" || return 1

    if [[ -L "$stage_dir" || ! -d "$stage_dir" ]]; then
        echo "Error: staging directory $stage_dir is invalid." >&2
        return 1
    fi
    chmod 0700 "$stage_dir"
    install -m 0755 "$daemon_bin" "$stage_dir/ai-controld"
    install -m 0644 "$unit_src" "$stage_dir/ai-controld.service"

    local staged_magic
    staged_magic="$(od -An -tx1 -N4 "$stage_dir/ai-controld" | tr -d ' \n')"
    if [[ "$staged_magic" != "7f454c46" || ! -s "$stage_dir/ai-controld.service" ]]; then
        echo "Error: staged daemon artifacts failed integrity re-check; aborting." >&2
        return 1
    fi
    return 0
}

_unit_prop() {
    local unit="$1"
    local prop="$2"
    systemctl show -p "$prop" --value "$unit" 2>/dev/null
}

# R16-07 & R17-08: Single-capture checked systemd unit state (fail-closed on query error or unknown value).
# Sets: _U_PRESENT (0|1), _U_ACTIVE (0|1), _U_ENABLE_MODE (persistent|runtime|none), _U_NEEDS_STOP (0|1).
_capture_unit_state() {
    local unit="$1"
    local load_state="" active_state="" unit_file_state=""
    _U_PRESENT=0
    _U_ACTIVE=0
    _U_ENABLE_MODE="none"
    _U_NEEDS_STOP=0

    if ! load_state="$(_unit_prop "$unit" LoadState)" || [[ -z "$load_state" ]]; then
        echo "Error: failed to query LoadState for $unit; aborting." >&2
        return 1
    fi
    if ! active_state="$(_unit_prop "$unit" ActiveState)" || [[ -z "$active_state" ]]; then
        echo "Error: failed to query ActiveState for $unit; aborting." >&2
        return 1
    fi
    if ! unit_file_state="$(_unit_prop "$unit" UnitFileState)"; then
        echo "Error: failed to query UnitFileState for $unit; aborting." >&2
        return 1
    fi

    case "$active_state" in
        active|reloading|activating)
            _U_ACTIVE=1
            _U_NEEDS_STOP=1
            ;;
        deactivating)
            _U_ACTIVE=0
            _U_NEEDS_STOP=1
            ;;
        inactive|failed|maintenance)
            _U_ACTIVE=0
            _U_NEEDS_STOP=0
            ;;
        *)
            echo "Error: unrecognized ActiveState '$active_state' for $unit; aborting." >&2
            return 1
            ;;
    esac

    if [[ "$load_state" == "not-found" && "$_U_NEEDS_STOP" -eq 0 ]]; then
        case "$unit_file_state" in
            ""|not-found|disabled)
                _U_PRESENT=0
                _U_ENABLE_MODE="none"
                return 0
                ;;
            enabled|alias)
                _U_PRESENT=1
                _U_ENABLE_MODE="persistent"
                return 0
                ;;
            enabled-runtime)
                _U_PRESENT=1
                _U_ENABLE_MODE="runtime"
                return 0
                ;;
            *)
                echo "Error: unexpected UnitFileState '$unit_file_state' for not-found unit $unit; aborting." >&2
                return 1
                ;;
        esac
    fi

    _U_PRESENT=1
    case "$unit_file_state" in
        enabled|alias)
            _U_ENABLE_MODE="persistent"
            ;;
        enabled-runtime)
            _U_ENABLE_MODE="runtime"
            ;;
        disabled|static|indirect|generated|transient|masked|masked-runtime|bad)
            _U_ENABLE_MODE="none"
            ;;
        *)
            echo "Error: missing or unrecognized UnitFileState '$unit_file_state' for loaded unit $unit; aborting." >&2
            return 1
            ;;
    esac
    return 0
}

_restore_unit_enablement() {
    local unit="$1"
    local mode="$2"
    case "$mode" in
        persistent) systemctl enable "$unit" >/dev/null 2>&1 ;;
        runtime)    systemctl enable --runtime "$unit" >/dev/null 2>&1 ;;
        none|"")    return 0 ;;
        *)          return 1 ;;
    esac
}

_disable_unit_now() {
    local unit="$1"
    local mode="$2"
    if [[ "$mode" == "runtime" ]]; then
        systemctl disable --runtime --now "$unit" >/dev/null 2>&1
    else
        systemctl disable --now "$unit" >/dev/null 2>&1
    fi
}

_DAEMON_STAGE_DIR=""
_DAEMON_BACKUP_DIR=""
_DAEMON_BIN_DST="/usr/local/bin/ai-controld"
_DAEMON_UNIT_DST="/etc/systemd/system/ai-controld.service"
_DAEMON_HAD_PREV_BIN=0
_DAEMON_HAD_PREV_UNIT=0
_DAEMON_GMODE_CONF=""
_DAEMON_GMODE_PREV_PRESENT=0
_DAEMON_GMODE_TOUCHED=0
_DAEMON_PREV_PRESENT=0
_DAEMON_PREV_ENABLE_MODE="none"
_DAEMON_PREV_ACTIVE=0
_DAEMON_REPLACED_ARTIFACTS=0
_DAEMON_CONFLICT_UNITS=()
_DAEMON_CONFLICT_ENABLE_MODE=()
_DAEMON_CONFLICT_ACTIVE=()
_DAEMON_ROLLBACK_ARMED=0
_DAEMON_ROLLED_BACK=0
_DAEMON_RETAIN_BACKUP=0

_cleanup_daemon_temps() {
    [[ -n "$_DAEMON_STAGE_DIR" ]] && rm -rf "$_DAEMON_STAGE_DIR" || true
    _DAEMON_STAGE_DIR=""
    if [[ "$_DAEMON_RETAIN_BACKUP" -ne 1 && -n "$_DAEMON_BACKUP_DIR" ]]; then
        rm -rf "$_DAEMON_BACKUP_DIR" || true
        _DAEMON_BACKUP_DIR=""
    fi
}

_rollback_daemon() {
    if [[ "$_DAEMON_ROLLED_BACK" -eq 1 ]]; then
        return 0
    fi
    _DAEMON_ROLLED_BACK=1
    _DAEMON_ROLLBACK_ARMED=0
    local rollback_ok=1
    echo "Warning: rolling back previous ai-controld installation..." >&2

    if [[ "$_DAEMON_REPLACED_ARTIFACTS" -eq 1 ]]; then
        # Explicitly stop and disable the failed replacement unit before restoring/cleaning files.
        if [[ -f "$_DAEMON_UNIT_DST" ]] || systemctl is-active --quiet ai-controld.service 2>/dev/null; then
            systemctl stop ai-controld.service >/dev/null 2>&1 || rollback_ok=0
        fi
        if [[ -f "$_DAEMON_UNIT_DST" ]] || systemctl is-enabled --quiet ai-controld.service 2>/dev/null; then
            systemctl disable ai-controld.service >/dev/null 2>&1 || rollback_ok=0
        fi

        if [[ "$_DAEMON_HAD_PREV_BIN" -eq 1 ]]; then
            if [[ -f "$_DAEMON_BACKUP_DIR/ai-controld" ]]; then
                install -m 0755 "$_DAEMON_BACKUP_DIR/ai-controld" "$_DAEMON_BIN_DST" || rollback_ok=0
            else
                rollback_ok=0
            fi
        else
            rm -f "$_DAEMON_BIN_DST" || rollback_ok=0
        fi

        if [[ "$_DAEMON_HAD_PREV_UNIT" -eq 1 ]]; then
            if [[ -f "$_DAEMON_BACKUP_DIR/ai-controld.service" ]]; then
                install -m 0644 "$_DAEMON_BACKUP_DIR/ai-controld.service" "$_DAEMON_UNIT_DST" || rollback_ok=0
            else
                rollback_ok=0
            fi
        else
            rm -f "$_DAEMON_UNIT_DST" || rollback_ok=0
        fi
        systemctl daemon-reload >/dev/null 2>&1 || rollback_ok=0
    fi

    # R18-07: Restore exact backed-up GMode modprobe config (contents + mode) or remove newly created file.
    if [[ "$_DAEMON_GMODE_TOUCHED" -eq 1 && -n "$_DAEMON_GMODE_CONF" ]]; then
        if [[ "$_DAEMON_GMODE_PREV_PRESENT" -eq 1 ]]; then
            if [[ -f "$_DAEMON_BACKUP_DIR/alienware-wmi-gmode.conf" ]]; then
                install -d -m 0755 "$(dirname "$_DAEMON_GMODE_CONF")" >/dev/null 2>&1 || rollback_ok=0
                cp -p "$_DAEMON_BACKUP_DIR/alienware-wmi-gmode.conf" "$_DAEMON_GMODE_CONF" || rollback_ok=0
            else
                rollback_ok=0
            fi
        else
            rm -f "$_DAEMON_GMODE_CONF" || rollback_ok=0
        fi
    fi

    # R17-08: Restore exact recorded enablement scope (persistent vs --runtime) & active state
    # INDEPENDENTLY of whether a local /etc/systemd/system unit backup existed (covers vendor units too!).
    if [[ "$_DAEMON_PREV_PRESENT" -eq 1 ]]; then
        _restore_unit_enablement ai-controld.service "$_DAEMON_PREV_ENABLE_MODE" || rollback_ok=0
        if [[ "$_DAEMON_PREV_ACTIVE" -eq 1 ]]; then
            systemctl start ai-controld.service >/dev/null 2>&1 || rollback_ok=0
        fi
    fi

    if (( ${#_DAEMON_CONFLICT_UNITS[@]} > 0 )); then
        local idx
        for idx in "${!_DAEMON_CONFLICT_UNITS[@]}"; do
            local cunit="${_DAEMON_CONFLICT_UNITS[$idx]}"
            _restore_unit_enablement "$cunit" "${_DAEMON_CONFLICT_ENABLE_MODE[$idx]}" || rollback_ok=0
            if [[ "${_DAEMON_CONFLICT_ACTIVE[$idx]}" -eq 1 ]]; then
                systemctl start "$cunit" >/dev/null 2>&1 || rollback_ok=0
            fi
        done
    fi

    if [[ "$rollback_ok" -ne 1 ]]; then
        _DAEMON_RETAIN_BACKUP=1
        echo "Error: rollback encountered errors; preserved backup directory for manual recovery: $_DAEMON_BACKUP_DIR" >&2
    fi
    _cleanup_daemon_temps
}

_on_daemon_exit() {
    local rc=$?
    if [[ "$_DAEMON_ROLLBACK_ARMED" -eq 1 ]]; then
        _rollback_daemon
    else
        _cleanup_daemon_temps
    fi
    return "$rc"
}

_install_daemon_tx() {
    local daemon_bin="$1"
    local unit_src="$2"
    local boundary_dir="$3"
    local bin_dst="$4"
    local unit_dst="$5"
    local state_dir="$6"
    local run_dir="$7"
    local tmp_parent="$8"
    local sock_path="$9"
    local modprobe_conf="${10:-}"
    local ready_iters="${11:-50}"
    local ready_sleep="${12:-0.1}"

    _DAEMON_STAGE_DIR=""
    _DAEMON_BACKUP_DIR=""
    _DAEMON_BIN_DST="$bin_dst"
    _DAEMON_UNIT_DST="$unit_dst"
    _DAEMON_HAD_PREV_BIN=0
    _DAEMON_HAD_PREV_UNIT=0
    _DAEMON_GMODE_CONF=""
    _DAEMON_GMODE_PREV_PRESENT=0
    _DAEMON_GMODE_TOUCHED=0
    _DAEMON_PREV_PRESENT=0
    _DAEMON_PREV_ENABLE_MODE="none"
    _DAEMON_PREV_ACTIVE=0
    _DAEMON_REPLACED_ARTIFACTS=0
    _DAEMON_CONFLICT_UNITS=()
    _DAEMON_CONFLICT_ENABLE_MODE=()
    _DAEMON_CONFLICT_ACTIVE=()
    _DAEMON_ROLLBACK_ARMED=0
    _DAEMON_ROLLED_BACK=0
    _DAEMON_RETAIN_BACKUP=0
    trap _on_daemon_exit EXIT

    # Preflight (regular non-symlink files, rejects group/world-writable 0022 and setuid/setgid 06000
    # modes, parent dir safety, ELF magic) and stage copies into a private 0700 dir BEFORE stopping services.
    _DAEMON_STAGE_DIR="$(mktemp -d "${tmp_parent}/ai-control-stage.XXXXXX")"
    chmod 0700 "$_DAEMON_STAGE_DIR"
    stage_daemon_artifacts "$daemon_bin" "$unit_src" "$_DAEMON_STAGE_DIR" "$boundary_dir"

    # Back up existing installation & record exact prior service state + instance identity BEFORE stopping units.
    _DAEMON_BACKUP_DIR="$(mktemp -d "${tmp_parent}/ai-control-upgrade.XXXXXX")"
    chmod 0700 "$_DAEMON_BACKUP_DIR"
    if [[ -f "$bin_dst" ]]; then
        cp -p "$bin_dst" "$_DAEMON_BACKUP_DIR/ai-controld"
        _DAEMON_HAD_PREV_BIN=1
    fi
    if [[ -f "$unit_dst" ]]; then
        cp -p "$unit_dst" "$_DAEMON_BACKUP_DIR/ai-controld.service"
        _DAEMON_HAD_PREV_UNIT=1
    fi
    if [[ -n "$modprobe_conf" ]]; then
        _DAEMON_GMODE_CONF="$modprobe_conf"
        if [[ -f "$modprobe_conf" && ! -L "$modprobe_conf" ]]; then
            cp -p "$modprobe_conf" "$_DAEMON_BACKUP_DIR/alienware-wmi-gmode.conf"
            _DAEMON_GMODE_PREV_PRESENT=1
        elif [[ -e "$modprobe_conf" || -L "$modprobe_conf" ]]; then
            echo "Error: refusing to modify non-regular GMode modprobe config: $modprobe_conf" >&2
            exit 1
        fi
    fi

    # R16-07 & R17-08: Capture checked ActiveState & UnitFileState ONCE up front for ai-controld.service
    # AND every conflicting unit BEFORE stopping or touching any service (preserving vendor units & runtime scope).
    if ! _capture_unit_state ai-controld.service; then
        exit 1
    fi
    local prev_unit_present="$_U_PRESENT"
    local prev_was_active="$_U_ACTIVE"
    local prev_needs_stop="$_U_NEEDS_STOP"
    if [[ "$prev_unit_present" -eq 1 ]]; then
        _DAEMON_PREV_PRESENT=1
        _DAEMON_PREV_ENABLE_MODE="$_U_ENABLE_MODE"
        _DAEMON_PREV_ACTIVE="$_U_ACTIVE"
    fi

    local prev_main_pid="0" prev_inv_id=""
    if [[ "$prev_unit_present" -eq 1 ]]; then
        if ! prev_main_pid="$(_unit_prop ai-controld.service MainPID)" \
            || [[ ! "$prev_main_pid" =~ ^[0-9]+$ ]]; then
            echo "Error: failed to query numeric MainPID for existing ai-controld.service; aborting." >&2
            exit 1
        fi
        if ! prev_inv_id="$(_unit_prop ai-controld.service InvocationID)"; then
            echo "Error: failed to query InvocationID for existing ai-controld.service; aborting." >&2
            exit 1
        fi
        if [[ "$prev_was_active" -eq 1 && ( "$prev_main_pid" == "0" || -z "$prev_inv_id" ) ]]; then
            echo "Error: active ai-controld.service lacks valid MainPID/InvocationID metadata; aborting." >&2
            exit 1
        fi
    fi

    local pre_conflict_units=() pre_conflict_mode=() pre_conflict_act=()
    local conflict
    for conflict in awccd.service ai-fan-controld.service ai-fan-control.service ai-system-hwmond.service; do
        if ! _capture_unit_state "$conflict"; then
            exit 1
        fi
        if [[ "$_U_PRESENT" -eq 1 && ( "$_U_ENABLE_MODE" != "none" || "$_U_ACTIVE" -eq 1 || "$_U_NEEDS_STOP" -eq 1 ) ]]; then
            pre_conflict_units+=("$conflict")
            pre_conflict_mode+=("$_U_ENABLE_MODE")
            pre_conflict_act+=("$_U_ACTIVE")
        fi
    done

    echo "==> Installing root hardware & optimization daemon ($bin_dst)..."
    # Arm rollback BEFORE stopping/modifying any unit so even set -e failures trigger _rollback_daemon.
    _DAEMON_ROLLBACK_ARMED=1
    if [[ "$prev_unit_present" -eq 1 && ( "$prev_needs_stop" -eq 1 || "$_DAEMON_PREV_ACTIVE" -eq 1 ) ]]; then
        if ! systemctl stop ai-controld.service >/dev/null 2>&1; then
            echo "Error: failed to stop existing ai-controld.service; aborting." >&2
            _rollback_daemon
            exit 1
        fi
        local stopped=0
        for _ in $(seq 1 "$ready_iters"); do
            local cur_pid="" cur_active=""
            if cur_pid="$(_unit_prop ai-controld.service MainPID)" \
                && cur_active="$(_unit_prop ai-controld.service ActiveState)" \
                && [[ "$cur_pid" == "0" ]] \
                && [[ "$cur_active" == "inactive" || "$cur_active" == "failed" ]]; then
                stopped=1
                break
            fi
            sleep "$ready_sleep"
        done
        if [[ "$stopped" -ne 1 ]]; then
            echo "Error: existing ai-controld.service failed shutdown verification (still active, non-zero MainPID, or property query failed)." >&2
            _rollback_daemon
            exit 1
        fi
    fi
    # Remove any stale socket left by the now-stopped daemon before starting the replacement.
    rm -f "$sock_path"

    if (( ${#pre_conflict_units[@]} > 0 )); then
        local cidx
        for cidx in "${!pre_conflict_units[@]}"; do
            conflict="${pre_conflict_units[$cidx]}"
            local cmode="${pre_conflict_mode[$cidx]}"
            _DAEMON_CONFLICT_UNITS+=("$conflict")
            _DAEMON_CONFLICT_ENABLE_MODE+=("$cmode")
            _DAEMON_CONFLICT_ACTIVE+=("${pre_conflict_act[$cidx]}")
            if ! _disable_unit_now "$conflict" "$cmode"; then
                echo "Error: failed to stop/disable conflicting service $conflict; aborting." >&2
                _rollback_daemon
                exit 1
            fi
            local c_post_active=""
            if ! c_post_active="$(_unit_prop "$conflict" ActiveState)" \
                || [[ "$c_post_active" != "inactive" && "$c_post_active" != "failed" ]]; then
                echo "Error: conflicting service $conflict remained active ('$c_post_active') after disable --now; aborting." >&2
                _rollback_daemon
                exit 1
            fi
        done
    fi

    if [[ -n "$modprobe_conf" ]] && command -v modinfo >/dev/null 2>&1 && modinfo alienware_wmi >/dev/null 2>&1; then
        if [[ "$ENABLE_GMODE" -eq 1 ]]; then
            _DAEMON_GMODE_TOUCHED=1
            if ! install -d -m 0755 "$(dirname "$modprobe_conf")" \
                || ! printf '%s\n' 'options alienware_wmi force_gmode=1' > "$modprobe_conf" \
                || ! chmod 0644 "$modprobe_conf"; then
                echo "Error: failed to write $modprobe_conf." >&2
                _rollback_daemon
                exit 1
            fi
            echo "    Wrote $modprobe_conf (force_gmode=1)"
            if [[ -d /sys/module/alienware_wmi ]]; then
                if modprobe -r alienware_wmi && modprobe alienware_wmi force_gmode=1; then
                    sleep 0.5
                    echo "    Live-reloaded alienware_wmi with force_gmode=1"
                else
                    echo "    Warning: could not live-reload alienware_wmi now; takes effect on next reboot." >&2
                fi
            else
                modprobe alienware_wmi force_gmode=1 || true
                sleep 0.5
            fi
        elif [[ -f "$modprobe_conf" ]]; then
            _DAEMON_GMODE_TOUCHED=1
            if ! rm -f "$modprobe_conf"; then
                echo "Error: failed to remove $modprobe_conf." >&2
                _rollback_daemon
                exit 1
            fi
            echo "    Removed $modprobe_conf (restoring native WMAX fan boost)"
            if [[ -d /sys/module/alienware_wmi ]]; then
                if modprobe -r alienware_wmi && modprobe alienware_wmi; then
                    sleep 0.5
                    echo "    Live-reloaded alienware_wmi in native WMAX boost mode (zero reboot!)"
                fi
            fi
        fi
    fi

    # Align state/run dirs to 0750 (matching StateDirectoryMode=0750) and install strictly from private 0700 stage.
    _DAEMON_REPLACED_ARTIFACTS=1
    if ! install -d -m 0755 "$(dirname "$bin_dst")" \
        || ! install -d -m 0755 "$(dirname "$unit_dst")" \
        || ! install -d -m 0750 "$state_dir" "$run_dir" \
        || ! install -m 0755 "$_DAEMON_STAGE_DIR/ai-controld" "$bin_dst" \
        || ! install -m 0644 "$_DAEMON_STAGE_DIR/ai-controld.service" "$unit_dst"; then
        echo "Error: failed to install staged ai-controld artifacts." >&2
        _rollback_daemon
        exit 1
    fi
    chgrp wheel "$run_dir" 2>/dev/null || true

    if ! systemctl daemon-reload || ! systemctl enable --now ai-controld.service; then
        _rollback_daemon
        exit 1
    fi
    local ready=0
    for _ in $(seq 1 "$ready_iters"); do
        if [[ -S "$sock_path" ]] && systemctl is-active --quiet ai-controld.service 2>/dev/null; then
            local new_pid="" new_inv=""
            if new_pid="$(_unit_prop ai-controld.service MainPID)" \
                && new_inv="$(_unit_prop ai-controld.service InvocationID)" \
                && [[ "$new_pid" =~ ^[1-9][0-9]*$ ]] \
                && [[ -n "$new_inv" ]] \
                && [[ "$prev_main_pid" == "0" || "$new_pid" != "$prev_main_pid" ]] \
                && [[ -z "$prev_inv_id" || "$new_inv" != "$prev_inv_id" ]]; then
                ready=1
                break
            fi
        fi
        sleep "$ready_sleep"
    done
    if [[ "$ready" -ne 1 ]]; then
        echo "Error: ai-controld.service failed readiness or did not start a fresh replacement instance on $sock_path" >&2
        command -v journalctl >/dev/null 2>&1 && journalctl -u ai-controld.service -n 25 --no-pager >&2 || true
        _rollback_daemon
        exit 1
    fi
    _DAEMON_ROLLBACK_ARMED=0
    trap - EXIT
    _cleanup_daemon_temps
    echo "==> ai-controld.service is active!"
}

install_daemon() {
    export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
        echo "Daemon install requires root: run 'sudo $0 --daemon'" >&2
        exit 1
    fi
    _install_daemon_tx \
        "$ROOT/target/release/ai-controld" \
        "$ROOT/systemd/ai-controld.service" \
        "$ROOT" \
        "/usr/local/bin/ai-controld" \
        "/etc/systemd/system/ai-controld.service" \
        "/var/lib/ai-control" \
        "/run/ai-control" \
        "/run" \
        "/run/ai-control/daemon.sock" \
        "/etc/modprobe.d/alienware-wmi-gmode.conf" \
        50 0.1
}

main() {
    parse_args "$@"
    case "$MODE" in
        user)
            install_user
            ;;
        daemon)
            install_daemon
            ;;
        all)
            install_user
            echo "==> Elevating for root hardware daemon installation..."
            if [[ "$ENABLE_GMODE" -eq 1 ]]; then
                /usr/bin/sudo "$0" --daemon --enable-gmode
            else
                /usr/bin/sudo "$0" --daemon
            fi
            ;;
    esac
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
