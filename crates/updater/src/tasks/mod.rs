pub mod ai_tools;
pub mod apps_manual;
pub mod cleanup;
pub mod clis;
pub mod code;
pub mod runtimes;
pub mod system;

use crate::ctx::RunContext;
use crate::model::{CleanupTier, CliArgs, Status, TaskResult};
use std::collections::HashSet;
use std::time::Instant;

pub type TaskFn = fn(&RunContext) -> TaskResult;

#[derive(Clone, Copy)]
pub struct TaskSpec {
    pub id: &'static str,
    pub layer: &'static str,
    pub name: &'static str,
    pub phase: u8,
    pub requires_sudo: bool,
    pub is_cleanup: bool,
    pub func: TaskFn,
}

pub fn build_task_registry() -> Vec<TaskSpec> {
    vec![
        // Phase 1: Privileged System, Drivers & Local RPMs
        TaskSpec {
            id: "dnf",
            layer: "system",
            name: "Fedora DNF5 packages",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_dnf_upgrade,
        },
        TaskSpec {
            id: "akmods",
            layer: "drivers",
            name: "NVIDIA akmod kernel module",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_akmods_nvidia,
        },
        TaskSpec {
            id: "displaylink",
            layer: "drivers",
            name: "DisplayLink RPM & EVDI DKMS",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_displaylink_evdi,
        },
        TaskSpec {
            id: "claude-desktop",
            layer: "apps-rpm",
            name: "Claude Desktop (repackaged RPM)",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_claude_desktop,
        },
        TaskSpec {
            id: "fwupd",
            layer: "drivers",
            name: "LVFS hardware firmware",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_fwupd,
        },
        TaskSpec {
            id: "flatpak-system",
            layer: "flatpak",
            name: "Flatpak (system)",
            phase: 1,
            requires_sudo: true,
            is_cleanup: false,
            func: system::task_flatpak_system,
        },
        TaskSpec {
            id: "needs-restarting",
            layer: "system",
            name: "Reboot & service restart check",
            phase: 1,
            requires_sudo: false,
            is_cleanup: false,
            func: system::task_needs_restarting,
        },
        // Phase 2: User-space (Rust chain serialized in live mode, bounded concurrent in check mode)
        TaskSpec {
            id: "rustup",
            layer: "runtimes",
            name: "Rustup & toolchains",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_rust_toolchain,
        },
        TaskSpec {
            id: "cargo-deny",
            layer: "runtimes",
            name: "cargo-deny",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_cargo_deny,
        },
        TaskSpec {
            id: "kani",
            layer: "runtimes",
            name: "Kani Rust Verifier",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_kani,
        },
        TaskSpec {
            id: "verus",
            layer: "runtimes",
            name: "Verus verifier",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_verus,
        },
        TaskSpec {
            id: "nodejs",
            layer: "runtimes",
            name: "Node.js LTS & global npm",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_node_and_npm,
        },
        TaskSpec {
            id: "uv-python",
            layer: "runtimes",
            name: "uv & managed Python",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: runtimes::task_uv_and_python,
        },
        TaskSpec {
            id: "flatpak-user",
            layer: "flatpak",
            name: "Flatpak (user)",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: system::task_flatpak_user,
        },
        TaskSpec {
            id: "gnome-extensions",
            layer: "desktop",
            name: "GNOME Shell extensions (EGO)",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: system::task_gnome_extensions,
        },
        TaskSpec {
            id: "aws-cli",
            layer: "clis",
            name: "AWS CLI v2",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: clis::task_aws_cli,
        },
        TaskSpec {
            id: "gcloud",
            layer: "clis",
            name: "Google Cloud SDK",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: clis::task_gcloud,
        },
        TaskSpec {
            id: "gh",
            layer: "clis",
            name: "GitHub CLI (gh)",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: clis::task_gh_cli,
        },
        TaskSpec {
            id: "android-sdk",
            layer: "clis",
            name: "Android SDK & CLI",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: clis::task_android_sdk,
        },
        TaskSpec {
            id: "claude",
            layer: "ai-tools",
            name: "Claude Code CLI",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_claude_cli,
        },
        TaskSpec {
            id: "codex",
            layer: "ai-tools",
            name: "Codex CLI",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_codex_cli,
        },
        TaskSpec {
            id: "agy",
            layer: "ai-tools",
            name: "Antigravity CLI (agy)",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_agy_cli,
        },
        TaskSpec {
            id: "antigravity-ide",
            layer: "ai-tools",
            name: "Antigravity Desktop IDE",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_antigravity_desktop,
        },
        TaskSpec {
            id: "ai-memory",
            layer: "ai-tools",
            name: "ai-memory",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_ai_memory,
        },
        TaskSpec {
            id: "rex",
            layer: "ai-tools",
            name: "Rex multiplexer",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_rex,
        },
        TaskSpec {
            id: "rex-rune",
            layer: "ai-tools",
            name: "Rex Rune",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: ai_tools::task_rex_rune,
        },
        TaskSpec {
            id: "signal",
            layer: "apps-manual",
            name: "Signal Desktop (AppImage)",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: apps_manual::task_signal_desktop,
        },
        TaskSpec {
            id: "postman",
            layer: "apps-manual",
            name: "Postman",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: apps_manual::task_postman,
        },
        TaskSpec {
            id: "kitty",
            layer: "apps-manual",
            name: "Kitty terminal",
            phase: 2,
            requires_sudo: false,
            is_cleanup: false,
            func: apps_manual::task_kitty,
        },
        // Phase 3: Git Repos & Post-Pull Sync Hooks
        TaskSpec {
            id: "git-repos",
            layer: "code",
            name: "Primary Git repositories",
            phase: 3,
            requires_sudo: false,
            is_cleanup: false,
            func: code::task_git_repos,
        },
        TaskSpec {
            id: "ai-skills",
            layer: "code",
            name: "Agent skills sync",
            phase: 3,
            requires_sudo: false,
            is_cleanup: false,
            func: code::task_ai_skills,
        },
        TaskSpec {
            id: "ai-tracker",
            layer: "code",
            name: "AI Tracker (CLI + GNOME ext)",
            phase: 3,
            requires_sudo: false,
            is_cleanup: false,
            func: code::task_ai_tracker,
        },
        // Phase 4: NVMe Space Reclamation
        TaskSpec {
            id: "clean-system",
            layer: "cleanup-safe",
            name: "System caches, journal, Flatpak unused & TRIM",
            phase: 4,
            requires_sudo: true,
            is_cleanup: true,
            func: cleanup::task_cleanup_system_caches,
        },
        TaskSpec {
            id: "clean-podman",
            layer: "cleanup-safe",
            name: "Podman images, containers & volumes",
            phase: 4,
            requires_sudo: false,
            is_cleanup: true,
            func: cleanup::task_cleanup_podman,
        },
        TaskSpec {
            id: "clean-versions",
            layer: "cleanup-safe",
            name: "Superseded tool versions & staging",
            phase: 4,
            requires_sudo: false,
            is_cleanup: true,
            func: cleanup::task_cleanup_versioned_tools,
        },
        TaskSpec {
            id: "clean-safe-caches",
            layer: "cleanup-safe",
            name: "Trash, /var/tmp & safe user caches",
            phase: 4,
            requires_sudo: false,
            is_cleanup: true,
            func: cleanup::task_cleanup_safe_caches_and_tmp,
        },
        TaskSpec {
            id: "clean-deep",
            layer: "cleanup-deep",
            name: "Deep dev caches, build dirs & ephemeral worktrees",
            phase: 4,
            requires_sudo: true,
            is_cleanup: true,
            func: cleanup::task_cleanup_deep_builds_and_worktrees,
        },
        TaskSpec {
            id: "clean-aggressive",
            layer: "cleanup-aggressive",
            name: "Aggressive reclamation (opt-in)",
            phase: 4,
            requires_sudo: true,
            is_cleanup: true,
            func: cleanup::task_cleanup_aggressive,
        },
    ]
}

pub fn select_tasks(registry: &[TaskSpec], args: &CliArgs) -> Result<Vec<TaskSpec>, String> {
    let cleanup = args.effective_cleanup();
    let only: HashSet<String> = args
        .only
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let skip: HashSet<String> = args
        .skip
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut valid: HashSet<String> = HashSet::from(["cleanup".to_string()]);
    for s in registry {
        valid.insert(s.id.to_ascii_lowercase());
        valid.insert(s.layer.to_ascii_lowercase());
    }
    let mut unknown: Vec<String> = only.difference(&valid).cloned().collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(format!(
            "Unknown --only token(s): {} (run --list to view valid IDs/layers)",
            unknown.join(", ")
        ));
    }

    let mut selected = Vec::new();
    for &spec in registry {
        if args.cleanup_only && !spec.is_cleanup {
            continue;
        }
        if spec.is_cleanup {
            if args.no_cleanup {
                continue;
            }
            if cleanup == CleanupTier::None && !only.contains(spec.id) {
                continue;
            }
            if spec.id == "clean-deep" && cleanup.rank() < 2 && !only.contains("clean-deep") {
                continue;
            }
            if spec.id == "clean-aggressive"
                && cleanup.rank() < 3
                && !only.contains("clean-aggressive")
            {
                continue;
            }
        }
        let mut tokens = HashSet::from([
            spec.id.to_ascii_lowercase(),
            spec.layer.to_ascii_lowercase(),
        ]);
        if spec.is_cleanup {
            tokens.insert("cleanup".to_string());
        }
        if !only.is_empty() && tokens.is_disjoint(&only) {
            continue;
        }
        if !skip.is_empty() && !tokens.is_disjoint(&skip) {
            continue;
        }
        selected.push(spec);
    }
    Ok(selected)
}

pub fn execute_task(ctx: &RunContext, spec: TaskSpec) -> TaskResult {
    let t0 = Instant::now();
    ctx.console
        .info(&format!("  -> [{}] {}...", spec.layer, spec.name));
    let mut res = (spec.func)(ctx);
    res.duration_s = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    if res.id.is_empty() {
        res.id = spec.id.to_string();
    }
    if res.layer.is_empty() {
        res.layer = spec.layer.to_string();
    }
    if res.name.is_empty() {
        res.name = spec.name.to_string();
    }
    if res.status == Status::Failed && res.error.is_none() {
        res.error = Some("task failed".to_string());
    }
    res
}
