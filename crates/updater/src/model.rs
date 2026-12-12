use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCRIPT_VERSION: &str = "2.2.0";
pub const SCHEMA_VERSION: u32 = 1;

// Exit codes (deterministic contract matching update.py)
pub const EXIT_OK: i32 = 0;
pub const EXIT_FATAL: i32 = 1;
pub const EXIT_PARTIAL: i32 = 2;
pub const EXIT_LOCKED: i32 = 3;
pub const EXIT_UPDATES_AVAILABLE: i32 = 10;

// Pinned cryptographic fingerprints
pub const ANTHROPIC_APT_GPG_FPR: &str = "31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE";
pub const SIGNAL_APPIMAGE_GPG_FPR: &str = "4B16B7232DFAA439AD791002EF9F501F13EED94C";

// Official upstream URLs
pub const ANTHROPIC_APT_BASE: &str = "https://downloads.claude.ai/claude-desktop/apt/stable";
pub const ANTHROPIC_KEY_URL: &str = "https://downloads.claude.ai/claude-desktop/key.asc";
pub const SIGNAL_FEED_URL: &str = "https://updates.signal.org/desktop/latest-linux.yml";
pub const SIGNAL_DESKTOP_BASE: &str = "https://updates.signal.org/desktop";
pub const ANTIGRAVITY_MANIFEST_URL: &str =
    "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/manifest/latest-x64-linux.yml";
pub const POSTMAN_CHANGELOG_URL: &str =
    "https://dl.pstmn.io/changelog?channel=stable&platform=linux_64";
pub const KITTY_VERSION_URL: &str = "https://sw.kovidgoyal.net/kitty/current-version.txt";
pub const NODE_INDEX_URL: &str = "https://nodejs.org/dist/index.json";
pub const REX_RELEASE_API_URL: &str = "https://blob.superlogical.com/api/releases/rex/stable";
pub const REX_RUNE_LATEST_JSON_URL: &str =
    "https://github.com/shuv1337/rex-rune/releases/latest/download/latest.json";
pub const AWS_CLI_ZIP_URL: &str = "https://awscli.amazonaws.com/awscli-exe-linux-x86_64.zip";
pub const EGO_INFO_URL: &str = "https://extensions.gnome.org/extension-info/";

pub const USER_AGENT: &str = "ai-control-updater/2.2.0 (+https://localhost)";

pub const DOWNLOADS_INSTALLER_EXTS: &[&str] = &["rpm", "deb", "appimage", "iso"];
pub const PROTECTED_CONTAINER_NAMES: &[&str] = &["mt-local-pg", "mt-local-cognito"];
pub const EPHEMERAL_CONTAINER_PREFIXES: &[&str] = &["lab-tls-test-", "tmp-", "ci-local-test-"];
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

    /// NVMe cleanup tier (default: deep).
    #[arg(long, value_enum, default_value_t = CleanupTier::Deep)]
    pub cleanup: CleanupTier,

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
        }
    }

    pub fn with_before_after(mut self, before: impl Into<String>, after: impl Into<String>) -> Self {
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

pub fn parse_version_tuple(v: &str) -> Vec<u64> {
    let cleaned = v.trim().trim_start_matches(['v', 'V']);
    let mut out = Vec::new();
    let mut cur: Option<u64> = None;
    for b in cleaned.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = cur.take() {
            out.push(n);
        }
    }
    if let Some(n) = cur {
        out.push(n);
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

pub fn ver_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ta = parse_version_tuple(a);
    let mut tb = parse_version_tuple(b);
    let n = ta.len().max(tb.len());
    ta.resize(n, 0);
    tb.resize(n, 0);
    ta.cmp(&tb)
}

/// Pure-Rust implementation of RPM's `rpmvercmp` (EVR: `[epoch:]version[-release]`,
/// supporting tilde `~` pre-releases, caret `^` post-releases, numeric > alpha segments,
/// and exact leading-zero stripping without spawning `rpmdev-vercmp`).
pub fn rpmvercmp_evr(a: &str, b: &str) -> std::cmp::Ordering {
    fn split_evr(s: &str) -> (u64, &str, &str) {
        let s = s.trim();
        let (epoch, rest) = if let Some((ep, r)) = s.split_once(':')
            && !ep.is_empty()
            && ep.bytes().all(|b| b.is_ascii_digit())
        {
            (ep.parse::<u64>().unwrap_or(0), r)
        } else {
            (0, s)
        };
        let (ver, rel) = rest.split_once('-').unwrap_or((rest, ""));
        (epoch, ver, rel)
    }

    fn cmp_part(a: &str, b: &str) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let mut ia = 0usize;
        let mut ib = 0usize;

        while ia < ab.len() || ib < bb.len() {
            while ia < ab.len() && !ab[ia].is_ascii_alphanumeric() && ab[ia] != b'~' && ab[ia] != b'^' {
                ia += 1;
            }
            while ib < bb.len() && !bb[ib].is_ascii_alphanumeric() && bb[ib] != b'~' && bb[ib] != b'^' {
                ib += 1;
            }

            // Tilde sorts older than everything (even end-of-string)
            let a_tilde = ia < ab.len() && ab[ia] == b'~';
            let b_tilde = ib < bb.len() && bb[ib] == b'~';
            if a_tilde || b_tilde {
                if !a_tilde {
                    return Ordering::Greater;
                }
                if !b_tilde {
                    return Ordering::Less;
                }
                ia += 1;
                ib += 1;
                continue;
            }

            // Caret sorts newer than end-of-string, older than other chars
            let a_caret = ia < ab.len() && ab[ia] == b'^';
            let b_caret = ib < bb.len() && bb[ib] == b'^';
            if a_caret || b_caret {
                if ia >= ab.len() {
                    return Ordering::Less;
                }
                if ib >= bb.len() {
                    return Ordering::Greater;
                }
                if !a_caret {
                    return Ordering::Greater;
                }
                if !b_caret {
                    return Ordering::Less;
                }
                ia += 1;
                ib += 1;
                continue;
            }

            if ia >= ab.len() || ib >= bb.len() {
                break;
            }

            let is_num = ab[ia].is_ascii_digit();
            let a_start = ia;
            let b_start = ib;
            if is_num {
                while ia < ab.len() && ab[ia].is_ascii_digit() {
                    ia += 1;
                }
                while ib < bb.len() && bb[ib].is_ascii_digit() {
                    ib += 1;
                }
            } else {
                while ia < ab.len() && ab[ia].is_ascii_alphabetic() {
                    ia += 1;
                }
                while ib < bb.len() && bb[ib].is_ascii_alphabetic() {
                    ib += 1;
                }
            }

            if ib == b_start {
                // One segment is numeric and the other is alphabetic: numeric wins
                return if is_num { Ordering::Greater } else { Ordering::Less };
            }

            if is_num {
                let mut sa = &ab[a_start..ia];
                let mut sb = &bb[b_start..ib];
                while sa.len() > 1 && sa[0] == b'0' {
                    sa = &sa[1..];
                }
                while sb.len() > 1 && sb[0] == b'0' {
                    sb = &sb[1..];
                }
                match sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb)) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            } else {
                match ab[a_start..ia].cmp(&bb[b_start..ib]) {
                    Ordering::Equal => {}
                    ord => return ord,
                }
            }
        }

        if ia >= ab.len() && ib >= bb.len() {
            Ordering::Equal
        } else if ia < ab.len() {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    }

    let (ea, va, ra) = split_evr(a);
    let (eb, vb, rb) = split_evr(b);
    ea.cmp(&eb)
        .then_with(|| cmp_part(va, vb))
        .then_with(|| cmp_part(ra, rb))
}
