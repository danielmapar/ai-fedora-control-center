# AI Fedora Control Center

<p align="center">
  <strong>One ultra-fast, pure-Rust GNOME Shell 50/51 command center for Fedora Workstation.</strong><br/>
  Keep every OS package, driver, AI tool, and Workspace GitHub repo up to date &middot; control all 4 fans, boot-safe Thermal Guard, CPU/GPU watts &amp; AlienFX RGB lights &middot; reclaim NVMe space and tune Linux kernel latency in one click.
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
| **1. Updates** | Fedora DNF5, kernel, NVIDIA `akmods`, DisplayLink/EVDI, LVFS firmware, Flatpak, GNOME extensions, Rust/Verus/Kani/Node/`uv`/Android/Cloud CLIs, AI CLIs & IDEs, **all `Desktop/Workspace` GitHub repos**, and **3-root Agent Skills** | Calm 4-category click-to-expand view, progressive NDJSON streaming (`8.4 ms` TTFF), truthful skipped/deferred/behind reporting, single Reboot banner, stale-cache preservation, safe `/usr/bin/bash` terminal handoff |
| **2. Hardware** | **Boot-safe 60°C–80°C Max Temp Guard**, **4 independent Alienware x17 R2 fans**, **CPU/GPU power limits & thermals**, and **AlienFX RGB keyboard + chassis lighting** | Direct async Unix socket IPC (`AI_CONTROL_SOCK`), stage-captured keyboard-accessible Cairo sliders, independently confirmed CPU/GPU power telemetry, 2-step confirmed **Max Power** override, native Rust HID RGB (`APIv4` + `APIv5`) |
| **3. Optimize** | **3-tier NVMe & app trash reclamation** + **live passwordless OS speed & responsiveness tuning** | Cairo Btrfs ring, `/boot` & RAM/ZRAM bars, live Linux PSI stall pressure, reversible **Low-Latency Mode** + **Quick Boost**, collapsible **Kernel & Maintenance** drawer, persistent inline Confirm/Cancel cleanup with full scope & GiB disclosure |

---

## Automatic daily updates

Open **Updates → More Actions → Daily updates**. Pick a local time with the 15-minute controls and choose **Enable**. The suggested time is 09:00. **Save** changes it and **Pause** keeps the selected time. Installing a new build preserves your schedule.

For minute precision, run `ai-control schedule daily 09:30`. Check the enabled state and next run with `ai-control schedule status`, or pause with `ai-control schedule off`.

The [systemd user timer](https://www.freedesktop.org/software/systemd/man/latest/systemd.timer.html) follows local time once a day, including daylight saving changes. It catches up once when the user manager starts after a missed run. The menu can stay closed. The updater runs with `--no-sudo --cleanup none`, including supported user applications, command-line tools, repository sync and skills. System packages that need administrator approval stay pending for **Update All**. The timer never performs storage cleanup or reboots.

The updater shares its lock with manual checks. When the updater is busy the service retries after ten minutes, with at most four starts per hour. It follows the update with a read-only dashboard scan. Inspect the last result with `systemctl --user status ai-control-update.service`. The updater saves private run logs under `~/.local/state/update-py/runs/`.

## Visual Tour

### Tab 1 &middot; Updates, Workspace GitHub Sync & Agent Skills

One unified 4-category overview (**System & Drivers**, **Apps & Runtimes**, **Git Repositories**, **AI Tools & Skills**) with inline click-to-expand details, overflow indicators, and a collapsed **More Actions** drawer for repo/skill sync or user-only updates. Plain **Update All** always passes `--cleanup none` so updates never trigger unexpected storage deletion.

<table>
  <tr>
    <td width="50%">
      <img src="docs/images/tab-updates-system.png" alt="Updates — 4-Category Healthy Overview" />
      <p align="center"><sub><strong>Healthy Overview:</strong> All 4 update families verified current with zero visual clutter</sub></p>
    </td>
    <td width="50%">
      <img src="docs/images/tab-updates-available.png" alt="Updates — Available Updates & Accurate Repo Behind Counts" />
      <p align="center"><sub><strong>Updates Ready:</strong> Exact package &amp; Git repository behind counts with prominent <strong>Update All</strong></sub></p>
    </td>
  </tr>
</table>

---

### Tab 2 &middot; Bare-Metal Hardware Control (Cooling &middot; Performance &middot; Lighting)

<p align="center">
  <img src="docs/images/hardware-showcase.png" alt="Hardware Control — Boot-Safe 60–80°C Cooling, Confirmed Performance Limits, and AlienFX RGB Lighting" width="100%" />
</p>

- **Cooling (`Max Temp Guard` + `Individual Fans`):** Boot-safe **60°C–80°C** Max Temp Guard presets (disarms automatically on reboot, ≥30 W PL1 / ≥45% P-State non-starvation floors, 90 s boot grace, 120 s watchdog, three safe-mode escape hatches) plus quick **All Auto / All MAX** and a collapsible **Individual Fans** drawer for per-fan `Auto | Boost | RPM | MAX` stage-captured sliders with keyboard arrow/PageUp/PageDown support and consistent comma-formatted RPM readouts.
- **Performance (`Power Mode` + `Full Power Override`):** ACPI `platform_profile` presets, telemetry-confirmed CPU & GPU power limits (never claiming unconfirmed GPU wattage when locked or asleep), 2-step persistent **Max Power → Confirm Max Power** inline confirmation (also used by the desktop action so armed Thermal Guards are never silently cleared), instant **Restore Stock**, and a collapsible **Advanced Power Tuning** drawer (`PL1`/`PL2`/`GPU` watts, Governor, EPP, Turbo, Dynamic Boost, TCC ceiling, and board sensors).
- **Lighting (`AlienFX RGB`):** Native pure-Rust Linux HID control over both the Darfon per-key RGB keyboard (`VID 0x0d62:0xcabc`, `HIDIOCSFEATURE` APIv5) and Alienware AW-ELC chassis controller (`VID 0x187c:0x0550`, APIv4). Includes an equal-width 4×2 color preset grid, keyboard-accessible brightness slider, header availability status (`No AlienFX HID` surfaced immediately when absent), and a collapsible **Effects & Zones** drawer (`Keyboard | Chassis | Power Btn`, 6 firmware animations, speed, and Stealth Off).

---

### Tab 3 &middot; NVMe Reclamation & OS Speed Optimizer

<table>
  <tr>
    <td width="50%">
      <img src="docs/images/tab-optimize-speed.png" alt="Optimize — NVMe Ring, Low-Latency Mode & Storage Cleanup" />
      <p align="center"><sub><strong>Storage &amp; Speed Tuning:</strong> Btrfs NVMe ring, <code>/boot</code> &amp; RAM bars, <strong>Low-Latency Mode</strong>, and unclipped cleanup breakdown</sub></p>
    </td>
    <td width="50%">
      <img src="docs/images/tab-optimize-confirm.png" alt="Optimize — Persistent Inline Deep Clean Confirmation" />
      <p align="center"><sub><strong>Persistent Confirm/Cancel Cleanup:</strong> Inline confirmation discloses the full 5-task Deep Clean scope &amp; combined GiB estimate and scrolls cleanly into view</sub></p>
    </td>
  </tr>
</table>

- **Passwordless Kernel Speed Tuning (`ai-controld`):** **Enable Speed Tuning** applies reversible low-latency desktop VM sysctls (`swappiness=10`, `vfs_cache_pressure=50`, `dirty_background_bytes=64 MiB`, `dirty_bytes=256 MiB`, `compaction_proactiveness=0`, `THP=madvise`) and sets NVMe I/O schedulers to `none`. **Quick Boost** additionally flushes dirty pages, drops clean page cache, and runs `fstrim -av` — strictly non-destructive and reversible (systemd journal vacuuming lives exclusively inside confirmed Storage Cleanup). **Restore Defaults** restores exact boot-captured defaults.
- **3-Tier Safe NVMe & App Trash Cleaner (`ai-control-updater`):** Reclaims browser/Electron/Mesa/NVIDIA shader caches, Trash, `/var/tmp` ephemeral scratch, DNF5 & Flatpak unused runtimes, systemd journal (`≤500M/14d`), aged core dumps (`≥7d`), Podman dangling layers/volumes, superseded tool versions (always keeping active + rollback), merged Git worktrees, stale build artifacts, and conditional root Btrfs balance. **Safe Clean**, **Deep Clean**, and **Aggressive Clean** each require explicit persistent inline confirmation disclosing every included destructive category with distinct per-tier estimates: Safe/Deep Clean show the combined scanned GiB estimate (`Frees ~X total`), while **Aggressive Clean** includes every category already scanned for that tier (such as any-age unused Podman images when Podman scanning succeeded) in its lower-bound figure (`At least ~X (+ unscanned: ...)`) and dynamically lists remaining unscanned categories (e.g. `Downloads >30d`, `old kernels`, `migration scratch`, plus any unavailable scanner).

---

## Architecture

```mermaid
flowchart LR
    UI["GNOME Shell 50/51 Extension\nai-control@danielmapar\n(Modular ES Graph · Zero Idle CPU)"]
    CLI["Unified CLI & Activities App\n~/.local/bin/ai-control\nD-Bus Open / OpenTab / Quit"]
    UPD["ai-control-updater (Rust)\nPure-safe #![forbid(unsafe_code)]\n37-task bounded engine + SafeCleaner"]
    HWCLI["ai-control-hw (Rust)\nNDJSON stream & CLI client"]
    DAEMON["ai-controld (Root Rust Daemon)\n/run/ai-control/daemon.sock (0660 wheel)"]
    SYS["Hardware & Kernel\nWMI Fans · MSR+MMIO RAPL · NVML\nAlienFX HID · VM sysctls · fstrim"]
    TERM["Ghostty / Ptyxis Terminal\nHardcoded /usr/bin/bash fixed-argv runner"]

    CLI -- "D-Bus Open / OpenTab" --> UI
    CLI --> UPD
    CLI --> HWCLI
    UI -- "--check --stream (NDJSON)" --> UPD
    UI -- "Interactive updates & cleanups" --> TERM
    TERM --> UPD
    UI -- "Direct Unix Socket (AI_CONTROL_SOCK)" --> DAEMON
    UI -. "Pre-send CLI fallback only" .-> HWCLI
    HWCLI -- "Bounded JSON-RPC" --> DAEMON
    DAEMON --> SYS
```

- **Zero Idle CPU & Zero-Waste Rendering:** When the popover is closed, **zero subprocesses or polling timers run**. On 1 Hz live ticks, zero-waste DOM helpers (`setClass`/`setText`/`setVisible`/`setBtnEnabled`) skip unchanged properties, hidden hardware sub-tabs and collapsed drawers do zero work until opened, and derived updater badges are cached independently from hardware ticks.
- **Single-Pass Modular Hot Reload & Single-Source CSS:** `extension.js` loads `ui-<tag>.js`, which dynamically imports one versioned ES module graph (`widgets.js`, `gauges.js`, `shell-chrome.js`, `model/`, `services/`, `hardware/`, `tab-*.js`) with `?v=<tag>` and zero static sibling imports. Both `install.sh` and `verify/run.sh` assemble `stylesheet.css` directly into the target directory via `verify/build-css.sh` without modifying the git checkout.

---

## Performance Benchmarks

Measured on **Fedora Workstation 45** (`7.3.8-300.fc45.x86_64`, Alienware x17 R2, Intel Core i9-12900HK, RTX 3080 Ti, 64 GiB RAM, 2 TB Btrfs/LUKS Samsung 9100 PRO NVMe):

| Component / Metric | Result | Notes |
| :--- | :--- | :--- |
| **`ai-controld` release binary** | **1.1 MiB** | Fat LTO, stripped, direct `libnvidia-ml.so.1` FFI (zero `nvidia-smi` forks), `< 10 ms` `SIGTERM` shutdown |
| **`ai-control-hw` release binary** | **1.2 MiB** | `VmRSS 29.8 MiB` during benchmark |
| **`ai-control-updater` release binary** | **5.4 MiB** | `#![forbid(unsafe_code)]`, fat LTO, stripped |
| **Updater startup (`--version`)** | **< 1 ms** | Zero Python runtime overhead |
| **Updater UI Time-To-First-Frame** | **8.4 ms** | Instant NVMe gauges & pending chips |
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

This builds the release Cargo workspace and installs:
- `~/.local/bin/ai-control` (unified CLI & D-Bus launcher)
- `~/.local/bin/ai-control-updater` (pure-safe Rust updater & cleaner)
- `~/.local/bin/ai-control-hw` (hardware, lights & optimizer client)
- `~/.local/share/gnome-shell/extensions/ai-control@danielmapar` (modular 3-tab GNOME Shell extension + assembled `stylesheet.css`, disabling superseded standalone extensions so only one icon appears)
- `~/.local/share/applications/io.github.danielmapar.AiControl.desktop` (Activities app + safe right-click quick actions)

> **First-time install note:** GNOME Shell discovers brand-new extensions at session start — log out and back in once to load `ai-control@danielmapar`. Subsequent `./install.sh` updates hot-reload in place without logging out.

### 2. Enable Live Root Hardware, Lights & Kernel Optimization Daemon

```bash
sudo ./install.sh --daemon
```

Preflights the compiled `/usr/local/bin/ai-controld` binary and unit before stopping the previous daemon (rolling back automatically if startup fails), aligns `/var/lib/ai-control` and `/run/ai-control` to `0750`, and exposes `/run/ai-control/daemon.sock` (`root:wheel 0660`) for passwordless fan, power, AlienFX RGB, and kernel speed control. Pass `--enable-gmode` on G-Series machines to also write `/etc/modprobe.d/alienware-wmi-gmode.conf`.

Or run both in one command:
```bash
./install.sh --all
```

---

## Unified CLI Cheatsheet (`ai-control`)

```bash
# Desktop UI
ai-control                          # Open top-bar popover (enables extension if off)
ai-control --open-tab hardware power-confirm  # Open Hardware Performance Max Power confirmation
ai-control --quit                   # Disable top-bar extension cleanly

# Updates, Workspace GitHub Sync & Storage Cleanup
ai-control check                    # Read-only 37-task audit + NVMe estimate
ai-control update                   # Full system, driver, app & repo update (--cleanup none by default)
ai-control update --cleanup safe    # Full update + explicit safe cleanup
ai-control sync                     # Sync ALL Desktop/Workspace GitHub repos & 3-root Skills
ai-control clean safe               # Clean Trash, browser/system caches, Podman & old tool versions
ai-control clean deep               # + merged worktrees & stale Rust/Python build dirs

# Bare-Metal Hardware, Fans, Power & AlienFX RGB Lights
ai-control status                   # Live temps, 4 fans, CPU/GPU watts, RGB & kernel metrics
ai-control temp-cap 70              # Arm boot-safe 70°C Max Temp Guard (60–95°C; disarms on reboot)
ai-control fan 1 boost 65           # Set CPU Fan 1 to 65% boost independently
ai-control fan 3 rpm 4800           # Closed-loop RPM target on CPU Fan 3
ai-control auto-all | max-all       # Release all fans to EC Auto or Physical MAX (255)
ai-control uncap | stock            # Unleash hardware max watts or restore stock defaults
ai-control light set cyan           # Set AlienFX RGB (#hex or preset: cyan/violet/crimson/...)
ai-control light mode breathing     # Hardware effect: static|breathing|wave|pulse|nightrider|laser
ai-control light brightness 75      # Set RGB brightness (0–100%)
ai-control light off | on           # Instant Stealth Off or Lights On

# OS & NVMe Speed Optimizer (Passwordless via ai-controld)
ai-control optimize apply           # Low-latency VM sysctls + NVMe none + THP madvise
ai-control optimize boost           # Apply tuning + drop clean caches + fstrim (non-destructive)
ai-control optimize trim            # Run fstrim -av on mounted filesystems
ai-control optimize reset           # Restore boot-captured kernel defaults
ai-control bench                    # Microbenchmark live hwmon/NVML/proc latency & RSS
```

---

## Testing & Verification

Every layer is verified end to end — including standalone GJS unit tests, CLI/desktop/SVG contract checks, Rust workspace unit/integration tests, and a real sandboxed headless **GNOME Shell 51** Wayland E2E suite (`verify/e2e.sh`) at both `1600x1200` and `1366x768` that never touches your live desktop or dconf:

```bash
# 1. All Rust unit & integration tests across hardware + updater crates
cargo test --workspace

# 2. Standalone GJS extension unit tests (24 tests: truth table, thermal guard, optimize feedback, dragbar, pkexec path guard, socket post-send, updater stream, 0-churn DOM)
gjs -m verify/unit/ac-unit.mjs

# 3. Unified CLI, desktop-file-validate (0 warnings), install preflight & rollback, CSS & SVG checks (132 checks)
bash verify/app-test.sh

# 4. Compiled Rust binary security, BrokenPipe & streaming contract tests
bash verify/rust-cli-test.sh

# 5. Full 3-tab headless GNOME Shell 51 E2E suite (6 groups, 14 required screenshots, 0 JS errors/warnings)
sh verify/e2e.sh

# 6. 1366x768 laptop viewport verification
AC_MONITOR=1366x768 AC_OUT_DIR=verify/out-e2e-768 sh verify/e2e.sh

# 7. Live Rust binaries streaming directly into headless GNOME Shell 51
sh verify/e2e.sh --live
```

---

## License

MIT &mdash; see [LICENSE](LICENSE).
