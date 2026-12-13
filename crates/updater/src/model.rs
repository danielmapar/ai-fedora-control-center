pub use crate::vercmp::{parse_version_tuple, rpmvercmp_evr, ver_cmp};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCRIPT_VERSION: &str = "2.2.0";
pub const SCHEMA_VERSION: u32 = 1;

// Exit codes (deterministic contract)
pub const EXIT_OK: i32 = 0;
pub const EXIT_FATAL: i32 = 1;
pub const EXIT_PARTIAL: i32 = 2;
pub const EXIT_LOCKED: i32 = 3;
pub const EXIT_UPDATES_AVAILABLE: i32 = 10;
pub const EXIT_CANCELLED: i32 = 130;

// Pinned cryptographic fingerprints
pub const ANTHROPIC_APT_GPG_FPR: &str = "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE";
pub const SIGNAL_APPIMAGE_GPG_FPR: &str = "4B16B7232DFAA439AD791002EF9F501F13EED94C";
pub const AWS_CLI_GPG_FPR: &str = "FB5DB77FD5C118B80511ADA8A6310ACC4672475C";

// Official AWS CLI Team <aws-cli@amazon.com> RSA-4096 PGP public key (pinned to AWS_CLI_GPG_FPR)
pub const AWS_CLI_PGP_PUBLIC_KEY: &str = "\
-----BEGIN PGP PUBLIC KEY BLOCK-----

mQINBF2Cr7UBEADJZHcgusOJl7ENSyumXh85z0TRV0xJorM2B/JL0kHOyigQluUG
ZMLhENaG0bYatdrKP+3H91lvK050pXwnO/R7fB/FSTouki4ciIx5OuLlnJZIxSzx
PqGl0mkxImLNbGWoi6Lto0LYxqHN2iQtzlwTVmq9733zd3XfcXrZ3+LblHAgEt5G
TfNxEKJ8soPLyWmwDH6HWCnjZ/aIQRBTIQ05uVeEoYxSh6wOai7ss/KveoSNBbYz
gbdzoqI2Y8cgH2nbfgp3DSasaLZEdCSsIsK1u05CinE7k2qZ7KgKAUIcT/cR/grk
C6VwsnDU0OUCideXcQ8WeHutqvgZH1JgKDbznoIzeQHJD238GEu+eKhRHcz8/jeG
94zkcgJOz3KbZGYMiTh277Fvj9zzvZsbMBCedV1BTg3TqgvdX4bdkhf5cH+7NtWO
lrFj6UwAsGukBTAOxC0l/dnSmZhJ7Z1KmEWilro/gOrjtOxqRQutlIqG22TaqoPG
fYVN+en3Zwbt97kcgZDwqbuykNt64oZWc4XKCa3mprEGC3IbJTBFqglXmZ7l9ywG
EEUJYOlb2XrSuPWml39beWdKM8kzr1OjnlOm6+lpTRCBfo0wa9F8YZRhHPAkwKkX
XDeOGpWRj4ohOx0d2GWkyV5xyN14p2tQOCdOODmz80yUTgRpPVQUtOEhXQARAQAB
tCFBV1MgQ0xJIFRlYW0gPGF3cy1jbGlAYW1hem9uLmNvbT6JAlQEEwEIAD4CGwMF
CwkIBwIGFQoJCAsCBBYCAwECHgECF4AWIQT7Xbd/1cEYuAURraimMQrMRnJHXAUC
akV0ygUJDqP4lQAKCRCmMQrMRnJHXFHjD/9eyZLYcKuQOlLvtqSDtUBiEZf6ZZjM
i3ygYH8rJNtuToUH+HvSpe819urJCquXhDrlK6N+aqW0hCLtNABJG/vsafIgvIYJ
hSGgpgtNnQyMV1jViRWqPjbouw8OkYKBThUfT1i2Y+wn58ifs6ODBCmTexWtXspA
Si+Gt49xDOW0APmbOPnI+a4HJW6tVEo6MWS0WjzpiBayR3d1A4pt4YrPfSdDgpLo
h2SLQqlRqvvVZJaWBjhkErNFpfsBA06sDcPEOb0G8LBUbR4WOcdvhe5LubJbZuxC
AG9kNPCVeQP1ixwjgjXKysaxeQ6rv0VzIQgRp6tLVLWhy6AKDNvLjFSsmXZ1Wl08
Y/RlOHXlzLuQMRE6sR1wOdRxc9TsrNWTGiBK65cvSWOy03JeBkQQ8pesqltiyxI9
U21kkgiXtTSKNGfKK8pO27D81YANhRqPK7iTp6kuFiY2WtOg90KTMNlIT+Ff85Y2
b1rHj6Z0SrCkJujhWk3IBPic/wJgz01LEc/OAdUPlby90RJZcIBhSlWhT7mXnXIO
c0HWlNQrns2s3CTyYwZSiSlYe9ApeLwhjDo8NhbFuCAy61l6O5UsR4AfZxx/rGKv
2wFb1/RN/P4gNe6vmxZAPjR0AQcwD3tc2McimOLr/22kmPz8IH3I0X7WoSFr0Biz
E91G7bb0hOb/cA==
=knv7
-----END PGP PUBLIC KEY BLOCK-----
";

// Official upstream URLs
pub const ANTHROPIC_APT_BASE: &str = "https://downloads.claude.ai/claude-desktop/apt/stable";
pub const ANTHROPIC_KEY_URL: &str = "https://downloads.claude.ai/claude-desktop/key.asc";
pub const SIGNAL_FEED_URL: &str = "https://updates.signal.org/desktop/latest-linux.yml";
pub const SIGNAL_DESKTOP_BASE: &str = "https://updates.signal.org/desktop";
pub const ANTIGRAVITY_MANIFEST_URL: &str = "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/manifest/latest-x64-linux.yml";
pub const POSTMAN_CHANGELOG_URL: &str =
    "https://dl.pstmn.io/changelog?channel=stable&platform=linux_64";
pub const KITTY_VERSION_URL: &str = "https://sw.kovidgoyal.net/kitty/current-version.txt";
pub const NODE_INDEX_URL: &str = "https://nodejs.org/dist/index.json";
pub const REX_RELEASE_API_URL: &str = "https://blob.superlogical.com/api/releases/rex/stable";
pub const REX_RUNE_LATEST_JSON_URL: &str =
    "https://github.com/shuv1337/rex-rune/releases/latest/download/latest.json";
pub const AWS_CLI_ZIP_URL: &str = "https://awscli.amazonaws.com/awscli-exe-linux-x86_64.zip";
pub const AWS_CLI_SIG_URL: &str = "https://awscli.amazonaws.com/awscli-exe-linux-x86_64.zip.sig";
pub const EGO_INFO_URL: &str = "https://extensions.gnome.org/extension-info/";

// Strict per-product allowed download HTTPS origins (enforced before AND across redirects)
pub const ANTIGRAVITY_ALLOWED_HOSTS: &[&str] = &[
    "antigravity-hub-auto-updater-974169037036.us-central1.run.app",
    "edgedl.me.gvt1.com",
    "redirector.gvt1.com",
    "dl.google.com",
    "storage.googleapis.com",
];
pub const GITHUB_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];
pub const AWS_ALLOWED_HOSTS: &[&str] = &["awscli.amazonaws.com"];
pub const ANTHROPIC_ALLOWED_HOSTS: &[&str] = &["downloads.claude.ai"];
pub const SIGNAL_ALLOWED_HOSTS: &[&str] = &["updates.signal.org"];
pub const NODEJS_ALLOWED_HOSTS: &[&str] = &["nodejs.org"];
pub const EGO_ALLOWED_HOSTS: &[&str] = &["extensions.gnome.org"];

pub const USER_AGENT: &str = "ai-control-updater/2.2.0 (+https://localhost)";

pub const DOWNLOADS_INSTALLER_EXTS: &[&str] = &["rpm", "deb", "appimage", "iso"];
pub const PROTECTED_CONTAINER_NAMES: &[&str] = &["mt-local-pg", "mt-local-cognito"];
/// Affirmative Podman container labels required before a stopped container is eligible for cleanup (R2-06).
pub const MANAGED_EPHEMERAL_LABELS: &[(&str, &str)] = &[
    ("ai-control.ephemeral", "true"),
    ("sigtunnel.ephemeral", "true"),
];
pub const VAR_TMP_SAFE_PREFIXES: &[&str] = &[
    "sigtunnel-api-rust-release-build.",
    "consumer-suites",
    "serve-",
    "thermal-",
    "site-",
    "claude-",
    "codex-",
    "update-py-",
];
pub const CLAUDE_BUILD_SCRATCH_PREFIXES: &[&str] = &[
    "framework-",
    "scratch-",
    "tmp-codex-build-",
    "tmp-",
    "review-",
    "verify-",
];
pub const DISABLED_SKILLS: &[&str] = &["mytakes-e2e-ios"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupTier {
    None,
    Safe,
    Deep,
    Aggressive,
}

impl CleanupTier {
    pub fn rank(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Safe => 1,
            Self::Deep => 2,
            Self::Aggressive => 3,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Safe => "safe",
            Self::Deep => "deep",
            Self::Aggressive => "aggressive",
        }
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "ai-control-updater",
    version = SCRIPT_VERSION,
    about = "Ultra-fast Rust Fedora Workstation Updater & 3-Tier NVMe Space Reclamation Engine."
)]
pub struct CliArgs {
    /// Read-only audit: inspect available updates & reclaimable space with zero mutations.
    #[arg(long = "check", alias = "dry-run")]
    pub dry_run: bool,

    /// NVMe cleanup tier (default: none for live updates, deep for read-only --check).
    #[arg(long = "cleanup", value_enum)]
    pub cleanup_arg: Option<CleanupTier>,

    /// Skip all cleanup tasks (alias for --cleanup none).
    #[arg(long)]
    pub no_cleanup: bool,

    /// Skip update tasks and run cleanup tasks only.
    #[arg(long)]
    pub cleanup_only: bool,

    /// Required confirmation for --cleanup aggressive in non-interactive mode.
    #[arg(long)]
    pub confirm_aggressive: bool,

    /// Comma-separated layers or task IDs to include.
    #[arg(long, default_value = "")]
    pub only: String,

    /// Comma-separated layers or task IDs to exclude.
    #[arg(long, default_value = "")]
    pub skip: String,

    /// List all task IDs, layers, and sudo requirements, then exit.
    #[arg(long)]
    pub list: bool,

    /// Skip privileged steps and print manual sudo commands.
    #[arg(long)]
    pub no_sudo: bool,

    /// Non-interactive yes for standard prompts.
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,

    /// Restart active claude/agy remote-control user services after upgrades.
    #[arg(long)]
    pub restart_services: bool,

    /// Replace Antigravity/Postman/Signal binaries even if process appears running.
    #[arg(long)]
    pub force_gui_replace: bool,

    /// Rebuild and reinstall ai-tracker-fedora-linux even if git HEAD did not change.
    #[arg(long)]
    pub force_ai_tracker: bool,

    /// Override Node.js major LTS pin (default: auto from workspace .tool-versions or 24).
    #[arg(long)]
    pub node_major: Option<u32>,

    /// Minimum age in days before Tier 2 removes Workspace Rust target/ dirs (default: 3).
    #[arg(long, default_value_t = 3.0)]
    pub target_age: f64,

    /// Minimum age in days before Tier 2/3 removes scratch/Cargo build caches (default: 7).
    #[arg(long, default_value_t = 7.0)]
    pub scratch_age: f64,

    /// Minimum age in days for Tier 2 pruning of non-CI unused Podman images (default: 7).
    #[arg(long, default_value_t = 7.0)]
    pub podman_image_age: f64,

    /// Max concurrent workers for user-space & git tasks (default: 16).
    #[arg(long, default_value_t = 16)]
    pub workers: usize,

    /// Multiply command timeouts by factor (default: 1.0).
    #[arg(long, default_value_t = 1.0)]
    pub timeout_scale: f64,

    /// Emit structured JSON report to stdout.
    #[arg(long = "json")]
    pub json_stdout: bool,

    /// Emit newline-delimited JSON (NDJSON) progress snapshots as each task finishes.
    #[arg(long)]
    pub stream: bool,

    /// Write final JSON snapshot to PATH ('none' disables).
    #[arg(long, default_value = "")]
    pub snapshot_file: String,

    /// Write structured JSON report to file PATH.
    #[arg(long, default_value = "")]
    pub json_report: String,

    /// Log file path ('none' disables; defaults to none in --dry-run).
    #[arg(long, default_value = "")]
    pub log_file: String,

    /// In --check mode, exit 10 if updates or reclaimable items are available.
    #[arg(long)]
    pub exit_code_on_updates: bool,

    /// Verbose command logging.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Minimal output (summary & errors only).
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Disable ANSI colors.
    #[arg(long)]
    pub no_color: bool,
}

impl CliArgs {
    /// Resolve effective cleanup tier:
    /// - `--no-cleanup` always forces `None`.
    /// - Explicit `--cleanup <tier>` is always honored.
    /// - Plain live `update` defaults to `CleanupTier::None` (consistent with GNOME UI).
    /// - Read-only `--check` defaults to `CleanupTier::Deep` so storage audit is populated.
    /// - `--cleanup-only` without `--cleanup` defaults to `CleanupTier::Safe`.
    pub fn effective_cleanup(&self) -> CleanupTier {
        if self.no_cleanup {
            return CleanupTier::None;
        }
        if let Some(tier) = self.cleanup_arg {
            return tier;
        }
        if self.dry_run && !self.cleanup_only {
            CleanupTier::Deep
        } else if self.cleanup_only {
            CleanupTier::Safe
        } else {
            CleanupTier::None
        }
    }

    pub fn is_subset_run(&self) -> bool {
        !self.only.trim().is_empty()
            || !self.skip.trim().is_empty()
            || self.cleanup_only
            || self.no_cleanup
            || self.effective_cleanup().rank() < CleanupTier::Deep.rank()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    UpToDate,
    Updated,
    Available,
    Cleaned,
    Skipped,
    Deferred,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "UP_TO_DATE",
            Self::Updated => "UPDATED",
            Self::Available => "AVAILABLE",
            Self::Cleaned => "CLEANED",
            Self::Skipped => "SKIPPED",
            Self::Deferred => "DEFERRED",
            Self::Failed => "FAILED",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub id: String,
    pub layer: String,
    pub name: String,
    pub status: Status,
    pub before: String,
    pub after: String,
    pub duration_s: f64,
    pub requires_sudo: bool,
    pub reclaimed_bytes: u64,
    pub estimated_reclaim_bytes: u64,
    pub notes: Vec<String>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub item_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub unknown_size_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub skipped_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub failed_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub defer_reason: Option<String>,
}

impl TaskResult {
    pub fn new(id: &str, layer: &str, name: &str, status: Status) -> Self {
        Self {
            id: id.to_string(),
            layer: layer.to_string(),
            name: name.to_string(),
            status,
            before: "-".to_string(),
            after: "-".to_string(),
            duration_s: 0.0,
            requires_sudo: false,
            reclaimed_bytes: 0,
            estimated_reclaim_bytes: 0,
            notes: Vec::new(),
            error: None,
            item_count: None,
            unknown_size_items: None,
            skipped_count: None,
            failed_count: None,
            defer_reason: None,
        }
    }

    pub fn with_before_after(
        mut self,
        before: impl Into<String>,
        after: impl Into<String>,
    ) -> Self {
        self.before = before.into();
        self.after = after.into();
        self
    }

    pub fn with_sudo(mut self, sudo: bool) -> Self {
        self.requires_sudo = sudo;
        self
    }

    pub fn with_notes(mut self, notes: Vec<String>) -> Self {
        self.notes = notes;
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn with_error(mut self, err: impl Into<String>) -> Self {
        self.error = Some(err.into());
        self
    }

    pub fn with_reclaimed(mut self, bytes: u64) -> Self {
        self.reclaimed_bytes = bytes;
        self
    }

    pub fn with_estimated(mut self, bytes: u64) -> Self {
        self.estimated_reclaim_bytes = bytes;
        self
    }

    pub fn with_item_count(mut self, count: usize) -> Self {
        self.item_count = Some(count);
        self
    }

    pub fn with_unknown_size_items(mut self, count: usize) -> Self {
        self.unknown_size_items = Some(count);
        self
    }

    pub fn with_skipped_count(mut self, count: usize) -> Self {
        self.skipped_count = Some(count);
        self
    }

    pub fn with_failed_count(mut self, count: usize) -> Self {
        self.failed_count = Some(count);
        self
    }

    pub fn with_defer_reason(mut self, reason: impl Into<String>) -> Self {
        self.defer_reason = Some(reason.into());
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub root_avail_bytes: u64,
    pub root_used_bytes: u64,
    pub boot_avail_bytes: u64,
    pub btrfs_used_bytes: Option<u64>,
    pub btrfs_allocated_bytes: Option<u64>,
    pub btrfs_unallocated_bytes: Option<u64>,
    pub btrfs_total_bytes: Option<u64>,
    pub root_total_bytes: u64,
    pub boot_used_bytes: u64,
    pub boot_total_bytes: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanupTierPlan {
    pub tier: String,
    pub task_ids: Vec<String>,
    pub estimated_reclaim_bytes: u64,
    #[serde(default)]
    pub item_count: usize,
    #[serde(default)]
    pub unknown_size_items: usize,
    #[serde(default)]
    pub unknown_size_count: usize,
    #[serde(default = "default_true")]
    pub estimate_complete: bool,
    #[serde(default)]
    pub unscanned_categories: Vec<String>,
    pub scope_items: Vec<String>,
    #[serde(default)]
    pub destructive_categories: Vec<String>,
}

/// True per-tier Podman estimate breakdown computed in-memory from a single Podman query pass (R2-11).
#[derive(Debug, Clone, Default)]
pub struct PodmanTierBreakdown {
    pub safe_est_bytes: u64,
    pub safe_items: usize,
    pub safe_unknown_size_items: usize,
    pub deep_est_bytes: u64,
    pub deep_items: usize,
    pub deep_unknown_size_items: usize,
    pub aggressive_est_bytes: u64,
    pub aggressive_items: usize,
    pub aggressive_unknown_size_items: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoCounts {
    pub total: usize,
    #[serde(default)]
    pub updated: usize,
    pub behind: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    pub script_version: String,
    pub timestamp_utc: String,
    pub generated_at: f64,
    pub host: String,
    pub os_name: String,
    pub kernel_running: String,
    pub mode: String,
    pub cleanup_tier: String,
    pub pending: Vec<String>,
    pub reboot_required: bool,
    pub reboot_reasons: Vec<String>,
    pub services_to_restart: Vec<String>,
    pub action_notices: Vec<String>,
    pub manual_sudo_commands: Vec<String>,
    pub summary_counts: BTreeMap<String, usize>,
    pub disk_before: DiskSnapshot,
    pub disk_after: DiskSnapshot,
    pub net_root_reclaimed_bytes: i128,
    pub net_boot_reclaimed_bytes: i128,
    #[serde(default)]
    pub is_subset_run: bool,
    #[serde(default)]
    pub requested_task_ids: Vec<String>,
    #[serde(default)]
    pub repos_total: usize,
    #[serde(default)]
    pub repos_behind: usize,
    #[serde(default)]
    pub repos_skipped: usize,
    #[serde(default)]
    pub repos_failed: usize,
    #[serde(default)]
    pub cleanup_tier_plan: BTreeMap<String, CleanupTierPlan>,
    pub results: Vec<TaskResult>,
}

pub fn fmt_bytes(n: u64) -> String {
    fmt_signed_bytes(n as i128)
}

pub fn fmt_signed_bytes(n: i128) -> String {
    let sign = if n < 0 { "-" } else { "" };
    let mut v = n.unsigned_abs() as f64;
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    for (idx, unit) in units.iter().enumerate() {
        if v < 1024.0 || idx == units.len() - 1 {
            if idx == 0 {
                return format!("{sign}{} B", v as u64);
            }
            return format!("{sign}{v:.2} {unit}");
        }
        v /= 1024.0;
    }
    format!("{sign}{v:.2} TiB")
}
