# AI Fedora Control Center

<p align="center">
  <strong>One ultra-fast, pure-Rust GNOME Shell 50/51 command center for Fedora Workstation.</strong><br/>
  Keep every OS package, driver, AI tool, and Workspace GitHub repo up to date &middot; control all 4 fans, uncapped CPU/GPU watts &amp; AlienFX RGB lights &middot; reclaim NVMe space and tune Linux kernel latency in one click.
</p>

<p align="center">
  <img src="docs/images/hero-3-tabs.png" alt="AI Fedora Control Center — 3-Tab Dark-Glass Top-Bar Interface" width="100%" />
</p>

<p align="center">
  <img alt="Rust Edition 2024" src="https://img.shields.io/badge/Rust-Edition%202024%20(Fat%20LTO)-orange?logo=rust" />
  <img alt="GNOME Shell 50/51" src="https://img.shields.io/badge/GNOME%20Shell-50%20%2F%2051-4A86CF?logo=gnome" />
  <img alt="Fedora Workstation" src="https://img.shields.io/badge/Fedora-Workstation%2045-51A2DA?logo=fedora" />
  <img alt="Zero Background Polling" src="https://img.shields.io/badge/Idle%20CPU-0%25%20(Zero%20Polling)-57d98a" />
  <img alt="License MIT" src="https://img.shields.io/badge/License-MIT-blue" />
</p>

---

## Why AI Fedora Control Center?

Built as the visual sibling to **AI Tracker** (`ai-tracker-fedora-linux`), **AI Fedora Control Center** unifies system maintenance, bare-metal hardware control, and storage/speed optimization under **one dark-glass top-bar popover** backed by a single **pure-Rust Cargo workspace** (`ai-control-updater`, `ai-control-hw`, and `ai-controld`):

| Tab | What It Controls | Highlights |
| :--- | :--- | :--- |
| **1. Updates** | Fedora DNF5, kernel, NVIDIA `akmods`, DisplayLink/EVDI, LVFS firmware, Flatpak, GNOME extensions, Rust/Verus/Kani/Node/`uv`/Android/Cloud CLIs, AI CLIs & IDEs, **all `Desktop/Workspace` GitHub repos**, and **3-root Agent Skills** | Progressive NDJSON streaming (`8.4 ms` TTFF), batched GraphQL GitHub checks, zero SSH `MaxStartups` stalls, safe Ghostty/Ptyxis terminal handoff |
| **2. Hardware** | **4 independent Alienware x17 R2 fans**, **uncapped CPU/GPU watts & thermals**, and **AlienFX RGB keyboard + chassis lighting** | Per-fan `Auto \| Boost \| RPM \| MAX` drag bars with live RPM needles, dual MSR + MMIO Intel RAPL (up to 195 W), RTX 3080 Ti NVML (up to 175 W), native Rust HID RGB (`APIv4` + `APIv5`), zero `nvidia-smi` forks |
| **3. Optimize** | **3-tier NVMe & app trash reclamation** + **live passwordless OS speed & responsiveness tuning** | Cairo Btrfs ring, `/boot` & RAM/ZRAM bars, live Linux PSI stall pressure, reversible low-latency VM & NVMe `none` tuning, one-click `Boost + TRIM`, 10-gate `SafeCleaner` with 2-step arm-to-confirm protection |

---

## Visual Tour

### Tab 1 &middot; Updates, Workspace GitHub Sync & Agent Skills

Switch seamlessly between **System & Apps** (OS packages, kernel, drivers, desktop apps, toolchains) and **Workspace & AI** (every repository under `~/Desktop/Workspace` and `~/Desktop/Workspace/sigtunnel` synced with GitHub `origin`, plus 3-root Claude/Codex/Gemini Agent Skills parity).

<table>
  <tr>
    <td width="50%">
      <img src="docs/images/tab-updates-system.png" alt="Updates — System & Apps (Healthy)" />
      <p align="center"><sub><strong>System &amp; Apps:</strong> All 32 software targets verified current with live telemetry ribbon</sub></p>
    </td>
    <td width="50%">
      <img src="docs/images/tab-updates-workspace.png" alt="Updates — Workspace GitHub Repos & Agent Skills" />
      <p align="center"><sub><strong>Workspace &amp; AI:</strong> Dynamic GitHub remote sync &amp; 3-root Agent Skills alignment</sub></p>
    </td>
  </tr>
</table>

---

### Tab 2 &middot; Bare-Metal Hardware Control (Fans &middot; Power &middot; AlienFX RGB)

<p align="center">
  <img src="docs/images/hardware-showcase.png" alt="Hardware Control — 4 Independent Fans, Uncapped 195W/175W Power, and AlienFX RGB Lights" width="100%" />
</p>

- **4 Independent Fans (`Fans`):** Individual per-fan control over `CPU Fan 1`, `GPU Fan 2`, `CPU Fan 3`, and `GPU Fan 4` via `alienware_wmi` (`fanN_boost` 0–255). Drag or scroll any Cairo bar for direct boost or closed-loop RPM targeting, with live actual-RPM overlay needles and auto-learned physical peak RPM (up to ~7,600 RPM). Zero forced fan grouping or vendor auto-balancers.
- **Uncapped Power & Thermals (`Power`):** One-click **Unleash Max Watts** unlocks dual Intel MSR + MMIO RAPL limits (`intel-rapl:0` + `intel-rapl-mmio:0` up to 195 W), NVIDIA RTX 3080 Ti NVML power cap (up to 175 W), ACPI `platform_profile`, `intel_pstate` Governor/EPP/Turbo/HWP Dynamic Boost, and `proc_thermal` TCC throttle ceiling (85–100 °C). Instant **Reset Stock** reverts every override cleanly.
- **AlienFX RGB Lighting (`Lights`):** Native pure-Rust Linux HID control over both the Darfon per-key RGB keyboard (`VID 0x0d62:0xcabc`, `HIDIOCSFEATURE` APIv5) and the Alienware AW-ELC chassis/Tron controller (`VID 0x187c:0x0550`, APIv4). Includes 8 color presets, smooth brightness drag bar, independent `Keyboard | Chassis | Power Btn` zone toggles, 6 firmware animations (`Static`, `Breathe`, `Wave`, `Pulse`, `Rider`, `Laser`) + speed, and one-click **Stealth Off**.

---

### Tab 3 &middot; NVMe Reclamation & OS Speed Optimizer

<table>
  <tr>
    <td width="50%">
      <img src="docs/images/tab-optimize-speed.png" alt="Optimize — NVMe Ring, RAM/ZRAM, PSI & Speed Tuning" />
      <p align="center"><sub><strong>Live Telemetry &amp; Speed Tuning:</strong> Btrfs NVMe ring, <code>/boot</code>, RAM/ZRAM ratio, Linux PSI pressure &amp; passwordless VM/NVMe tuning</sub></p>
    </td>
    <td width="50%">
      <img src="docs/images/tab-optimize-armed.png" alt="Optimize — 2-Step Arm-to-Confirm Deep Cleanup" />
      <p align="center"><sub><strong>Safe 2-Step Cleanup:</strong> 4-second arm-to-confirm guard protects Deep &amp; Aggressive reclamation while VMs, dirty repos, and hooks stay untouched</sub></p>
    </td>
  </tr>
</table>

- **Passwordless Kernel Speed Tuning (`ai-controld`):** One-click **Optimize Speed** applies reversible low-latency desktop VM sysctls (`swappiness=10`, `vfs_cache_pressure=50`, `dirty_background_bytes=64 MiB`, `dirty_bytes=256 MiB`, `compaction_proactiveness=0`, `THP=madvise`) and sets NVMe I/O schedulers to `none`. **Boost + TRIM** additionally flushes dirty pages, drops clean page cache, vacuums systemd journals to ≤500 MiB, and runs `fstrim -av`. **Stock** restores exact boot-captured defaults.
- **3-Tier Safe NVMe & App Trash Cleaner (`ai-control-updater`):** Reclaims lossless browser/Electron/Mesa/NVIDIA shader caches, Trash, `/var/tmp` ephemeral scratch, DNF5 & Flatpak unused runtimes, Podman dangling layers/volumes, superseded tool versions (always keeping active + rollback), merged Git worktrees (verified by a 5-gate Git safety matrix), and stale build artifacts — protected by 10 hard safety gates (`#![forbid(unsafe_code)]`, symlink-escape checks, open-FD checks, protected VM & dirty-repo allowlists).

---

## Architecture

```mermaid
flowchart LR
    UI["GNOME Shell 50/51 Extension\nai-control@danielmapar\n(Zero background polling)"]
    CLI["Unified CLI & Activities App\n~/.local/bin/ai-control\nD-Bus Open / Quit"]
    UPD["ai-control-updater (Rust)\nPure-safe #![forbid(unsafe_code)]\n37-task parallel engine + SafeCleaner"]
    HWCLI["ai-control-hw (Rust)\nNDJSON 1 Hz stream & CLI client"]
    DAEMON["ai-controld (Root Rust Daemon)\n/run/ai-control/daemon.sock (0660 wheel)"]
    SYS["Hardware & Kernel\nWMI Fans · MSR+MMIO RAPL · NVML\nAlienFX HID · VM sysctls · fstrim"]
    TERM["Ghostty / Ptyxis Terminal\nSafe fixed-argv runner (sudo prompts once)"]

    CLI -- "D-Bus Open" --> UI
    CLI --> UPD
    CLI --> HWCLI
    UI -- "--check --stream (NDJSON)" --> UPD
    UI -- "Interactive updates & cleanups" --> TERM
    TERM --> UPD
    UI -- "stream / fan / power / light / optimize" --> HWCLI
    HWCLI -- "Allowlisted JSON-RPC" --> DAEMON
    DAEMON --> SYS
```

- **Zero Idle CPU:** When the top-bar popover is closed, **zero subprocesses or polling timers run**. At GNOME login, cached snapshots in `~/.cache/ai-control/` render the top-bar badge and instant first-open state. Opening the menu streams `ai-control-hw stream` at 1 Hz (immediately terminated on close) and runs `ai-control-updater --check --stream` only if stale (> 5 min) or on manual **Refresh**.
- **Single-Pass Hot Reload:** `extension.js` reads `ui-current` and passes a cache-busting `?v=<buildTag>` to `ui.js`, `widgets.js`, `tab-updates.js`, `tab-hardware.js`, and `tab-optimize.js`, with unique per-load GType suffixes so `./install.sh` hot-reloads in place without logging out.

---

## Performance Benchmarks

Measured on **Fedora Workstation 45** (`7.3.8-300.fc45.x86_64`, Alienware x17 R2, Intel Core i9-12900HK, RTX 3080 Ti, 64 GiB RAM, 2 TB Btrfs/LUKS Samsung 9100 PRO NVMe):

| Component / Metric | Result | Notes |
| :--- | :--- | :--- |
| **`ai-controld` release binary** | **1.1 MiB** | Fat LTO, stripped, direct `libnvidia-ml.so.1` FFI (zero `nvidia-smi` forks), `< 10 ms` `SIGTERM` shutdown |
| **`ai-control-hw` release binary** | **1.2 MiB** | `VmRSS 29.8 MiB` during benchmark |
| **`ai-control-updater` release binary** | **5.4 MiB** | `#![forbid(unsafe_code)]`, fat LTO, stripped |
| **Updater startup (`--version`)** | **1.13 ms** | **110× faster** than legacy Python (`123.92 ms`) |
| **Updater UI Time-To-First-Frame** | **8.4 ms** | Instant NVMe gauges & pending chips |
| **Full 37-task parallel audit (`--check --stream`)** | **3.35 s** | **5.7× faster** than Python (`19.04 s`), batched GraphQL GitHub checks |
| **Kernel `sys_metrics` (`/proc` + `/sys`)** | **102 µs P50** | RAM, ZRAM, PSI, NVMe schedulers, VM sysctls (`151 µs` P99) |
| **Full hardware + NVML + `/proc` snapshot** | **20.7–29.8 ms P50** | Bounded solely by Dell ACPI WMI/EC firmware reads |

---

## Quick Start & Installation

### 1. Build & Install User Binaries, GNOME Extension & Activities App

```bash
git clone git@github.com:danielmapar/ai-fedora-control-center.git
cd ai-fedora-control-center
./install.sh
```

This builds the entire release Cargo workspace once and installs:
- `~/.local/bin/ai-control` (unified CLI & launcher)
- `~/.local/bin/ai-control-updater` (pure-safe Rust updater & cleaner)
- `~/.local/bin/ai-control-hw` (hardware, lights & optimizer client)
- `~/.local/share/gnome-shell/extensions/ai-control@danielmapar` (3-tab GNOME Shell extension, automatically disabling superseded standalone extensions so only one icon appears)
- `~/.local/share/applications/io.github.danielmapar.AiControl.desktop` (Activities app + right-click quick actions)
- `~/Desktop/update.py` symlink pointing to the Rust shim (skip with `--no-desktop-link`)

> **First-time install note:** GNOME Shell discovers brand-new extensions at session start — log out and back in once to load `ai-control@danielmapar`. Subsequent `./install.sh` updates hot-reload in place without logging out.

### 2. Enable Live Root Hardware, Lights & Kernel Optimization Daemon

```bash
sudo ./install.sh --daemon
```

Installs `/usr/local/bin/ai-controld` and `systemd/ai-controld.service` (cleanly stopping conflicting `awccd.service`), exposing `/run/ai-control/daemon.sock` (`root:wheel 0660`) for passwordless fan, power, AlienFX RGB, and kernel speed control. Pass `--enable-gmode` to also write `/etc/modprobe.d/alienware-wmi-gmode.conf`.

Or run both in one command:
```bash
./install.sh --all
```

---

## Unified CLI Cheatsheet (`ai-control`)

```bash
# Desktop UI
ai-control                          # Open top-bar popover (enables extension if off)
ai-control --quit                   # Disable top-bar extension cleanly

# Updates, Workspace GitHub Sync & Storage Cleanup
ai-control check                    # Read-only 37-task audit + NVMe estimate
ai-control update                   # Full system, driver, app & repo update + safe clean
ai-control sync                     # Sync ALL Desktop/Workspace GitHub repos & 3-root Skills
ai-control clean safe               # Clean app/browser/shader/DNF5/Podman/version caches
ai-control clean deep               # + merged worktrees & stale Rust/Python build dirs

# Bare-Metal Hardware, Fans, Power & AlienFX RGB Lights
ai-control status                   # Live temps, 4 fans, CPU/GPU watts, RGB & kernel metrics
ai-control fan 1 boost 65           # Set CPU Fan 1 to 65% boost independently
ai-control fan 3 rpm 4800           # Closed-loop RPM target on CPU Fan 3
ai-control auto-all | max-all       # Release all fans to EC Auto or Physical MAX (255)
ai-control uncap | stock            # Unleash 195W CPU + 175W GPU or restore stock defaults
ai-control light set cyan           # Set AlienFX RGB (#hex or preset: cyan/violet/crimson/...)
ai-control light mode breathing     # Hardware effect: static|breathing|wave|pulse|nightrider|laser
ai-control light brightness 75      # Set RGB brightness (0–100%)
ai-control light off | on           # Instant Stealth Off or Lights On

# OS & NVMe Speed Optimizer (Passwordless via ai-controld)
ai-control optimize apply           # Low-latency VM sysctls + NVMe none + THP madvise
ai-control optimize boost           # Apply tuning + drop clean caches + journal vacuum + fstrim
ai-control optimize trim            # Run fstrim -av on mounted filesystems
ai-control optimize reset           # Restore boot-captured kernel defaults
ai-control bench                    # Microbenchmark live hwmon/NVML/proc latency & RSS
```

---

## Testing & Verification

Every layer is verified end to end — including a real sandboxed headless **GNOME Shell 51** Wayland session (`verify/e2e.sh`) that never touches your live desktop or dconf:

```bash
# 1. All Rust unit & integration tests (22 tests across hardware + updater crates)
cargo test --workspace

# 2. Unified CLI, desktop-file-validate (0 warnings) & SVG XML checks (40 checks)
bash verify/app-test.sh

# 3. Compiled Rust binary security & streaming contract tests (20 checks)
bash verify/rust-cli-test.sh

# 4. Full 3-tab headless GNOME Shell 51 E2E suite (7 groups, 0 JS errors/warnings)
sh verify/e2e.sh

# 5. Live Rust binaries streaming directly into headless GNOME Shell 51
sh verify/e2e.sh --live
```

---

## License

MIT &mdash; see [LICENSE](LICENSE).
