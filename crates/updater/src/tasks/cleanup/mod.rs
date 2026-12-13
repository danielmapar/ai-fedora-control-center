pub mod aggressive;
pub(crate) mod builds;
pub mod caches;
pub mod deep;
pub mod podman;
pub mod system;
pub mod versions;
pub mod worktrees;

pub use aggressive::task_cleanup_aggressive;
pub use caches::task_cleanup_safe_caches_and_tmp;
pub use deep::task_cleanup_deep_builds_and_worktrees;
pub use podman::task_cleanup_podman;
pub use system::task_cleanup_system_caches;
pub use versions::task_cleanup_versioned_tools;

use crate::model::{CleanupTierPlan, PodmanTierBreakdown, Status, TaskResult};
use std::collections::{BTreeMap, HashMap};

/// Single canonical kernel retention description shared across unscanned labels, tier plans,
/// and the interactive CLI confirmation prompt (R11-06).
pub const KERNEL_RETENTION_DESC: &str = "keeps 2 newest incl. active + rescue";

/// Single canonical cumulative cleanup scope per tier shared by BOTH `build_cleanup_tier_plan()`
/// (JSON consumed by the GNOME extension) AND the interactive Rust CLI confirmation prompt (R11-06).
pub fn tier_scope_items(tier: &str) -> Vec<String> {
    match tier {
        "safe" => vec![
            "Trash (files & info)".to_string(),
            "Browser, Electron & app caches".to_string(),
            "Aged /var/tmp scratch (>7d) & merged temp worktrees".to_string(),
            "System DNF5 caches, systemd journal (<=500M/14d), aged system core dumps (>=7d), unused Flatpaks & TRIM".to_string(),
            "Stopped/created ephemeral Podman containers, dangling layers & unused anonymous volumes".to_string(),
            "Superseded Claude, AWS CLI & uv Python versions".to_string(),
        ],
        "deep" => vec![
            "Everything in Safe Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp scratch & merged temp worktrees, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions)".to_string(),
            "Unused CI/aged tagged Podman images & dangling layers".to_string(),
            "Stale Workspace Rust target/, Cargo/Gradle caches, home/build scratch, verified clean+merged ephemeral Git worktrees & conditional root Btrfs balance".to_string(),
        ],
        _ => vec![
            "Everything in Safe & Deep Clean (Trash, caches, systemd journal <=500M/14d, aged system core dumps >=7d, aged /var/tmp & home/build scratch, unused Flatpaks, TRIM, stopped/created ephemeral Podman containers & anonymous volumes, old tool versions, dev builds, merged Git worktrees & conditional root Btrfs balance)".to_string(),
            "All unused Podman images (any age; podman image prune -af; protected container images kept)".to_string(),
            "Downloads installers older than 30 days (.rpm, .deb, .AppImage, .iso)".to_string(),
            format!("Old Linux kernels ({KERNEL_RETENTION_DESC})"),
            "Hidden lab-rust-migration scratch dirs (evidence preserved)".to_string(),
        ],
    }
}

/// Interactive CLI confirmation prompt for Tier 3 Aggressive cleanup, derived directly from the
/// same cumulative `tier_scope_items("aggressive")` source of truth as the JSON tier plans (R11-06).
pub fn format_aggressive_cli_confirmation() -> String {
    let items = tier_scope_items("aggressive");
    let mut out = String::from("Tier 3 AGGRESSIVE cleanup will remove:\n");
    for item in &items {
        out.push_str("  - ");
        out.push_str(item);
        out.push('\n');
    }
    out.push_str("Type AGGRESSIVE to confirm Tier 3 cleanup: ");
    out
}

fn is_successful_cleanup_scan(status: Status) -> bool {
    matches!(
        status,
        Status::UpToDate | Status::Updated | Status::Available | Status::Cleaned
    )
}

fn unscanned_reason_label(
    by_id: &HashMap<&str, &TaskResult>,
    id: &str,
    base: &str,
) -> Option<String> {
    match by_id.get(id) {
        None => Some(base.to_string()),
        Some(r) if is_successful_cleanup_scan(r.status) => r
            .defer_reason
            .as_deref()
            .map(|reason| format!("{base} (partial: {reason})")),
        Some(r) => {
            let suffix = match r.status {
                Status::Failed => "scan failed",
                Status::Deferred => "deferred",
                Status::Skipped => "skipped",
                _ => "incomplete",
            };
            Some(format!("{base} ({suffix})"))
        }
    }
}

/// Build backend-authoritative, tier-specific cleanup plans matching actual selection behavior (R2-11/R2-12/R4-07).
/// Uses true per-tier Podman estimates when available, discloses aged system core dumps (>=7d),
/// surfaces `unknown_size_items`/`item_count`, and derives `estimate_complete` strictly from
/// successful scan outcomes — marking `estimate_complete = false` with explicit `unscanned_categories`
/// whenever any required cleanup task for a tier was missing, skipped, deferred, or failed!
pub fn build_cleanup_tier_plan(
    results: &[TaskResult],
    podman_tiers: Option<&PodmanTierBreakdown>,
) -> BTreeMap<String, CleanupTierPlan> {
    let by_id: HashMap<&str, &TaskResult> = results.iter().map(|r| (r.id.as_str(), r)).collect();

    let sum_non_podman = |ids: &[&str]| -> (u64, usize, usize) {
        let mut bytes = 0u64;
        let mut items = 0usize;
        let mut unknown = 0usize;
        for id in ids {
            if *id == "clean-podman" {
                continue;
            }
            if let Some(r) = by_id.get(id)
                && is_successful_cleanup_scan(r.status)
            {
                bytes = bytes.saturating_add(r.estimated_reclaim_bytes);
                items = items.saturating_add(r.item_count.unwrap_or(0));
                let explicit_unknown = r.unknown_size_items.unwrap_or(0);
                // R15-13: Count eligible cleanup tasks with unmeasured reclaimable size (Available
                // with 0 measured bytes and no explicit unknown_size_items) so mixed known+unknown
                // tier plans NEVER falsely mark `estimate_complete = true`!
                let implicit_unknown = usize::from(
                    r.status == Status::Available
                        && r.estimated_reclaim_bytes == 0
                        && explicit_unknown == 0,
                );
                unknown = unknown.saturating_add(explicit_unknown.saturating_add(implicit_unknown));
            }
        }
        (bytes, items, unknown)
    };

    let podman_ok = by_id
        .get("clean-podman")
        .is_some_and(|r| is_successful_cleanup_scan(r.status));

    let podman_fallback = |tier_rank: u8| -> (u64, usize, usize) {
        if !podman_ok {
            return (0, 0, 0);
        }
        if let Some(pt) = podman_tiers {
            return match tier_rank {
                1 => (pt.safe_est_bytes, pt.safe_items, pt.safe_unknown_size_items),
                2 => (pt.deep_est_bytes, pt.deep_items, pt.deep_unknown_size_items),
                _ => (
                    pt.aggressive_est_bytes,
                    pt.aggressive_items,
                    pt.aggressive_unknown_size_items,
                ),
            };
        }
        by_id
            .get("clean-podman")
            .map(|r| {
                (
                    r.estimated_reclaim_bytes,
                    r.item_count.unwrap_or(0),
                    r.unknown_size_items.unwrap_or(0),
                )
            })
            .unwrap_or((0, 0, 0))
    };

    let safe_ids = [
        "clean-system",
        "clean-podman",
        "clean-versions",
        "clean-safe-caches",
    ];
    let deep_ids = [
        "clean-system",
        "clean-podman",
        "clean-versions",
        "clean-safe-caches",
        "clean-deep",
    ];
    let aggr_ids = [
        "clean-system",
        "clean-podman",
        "clean-versions",
        "clean-safe-caches",
        "clean-deep",
        "clean-aggressive",
    ];

    let mut safe_unscanned = Vec::new();
    for (id, label) in [
        (
            "clean-system",
            "System caches, journal & aged core dumps (>=7d)",
        ),
        (
            "clean-podman",
            "Podman containers, images & anonymous volumes",
        ),
        ("clean-versions", "Superseded tool versions"),
        (
            "clean-safe-caches",
            "Trash, browser/app caches & /var/tmp scratch",
        ),
    ] {
        if let Some(msg) = unscanned_reason_label(&by_id, id, label) {
            safe_unscanned.push(msg);
        }
    }

    let mut deep_unscanned = safe_unscanned.clone();
    if let Some(msg) = unscanned_reason_label(
        &by_id,
        "clean-deep",
        "Workspace Rust target/, dev caches & merged worktrees",
    ) {
        deep_unscanned.push(msg);
    }

    let mut aggr_unscanned = deep_unscanned.clone();
    match by_id.get("clean-aggressive") {
        Some(r) if is_successful_cleanup_scan(r.status) => {
            if let Some(reason) = r.defer_reason.as_deref() {
                aggr_unscanned.push(format!(
                    "Superseded kernels ({KERNEL_RETENTION_DESC}) (partial: {reason})"
                ));
            }
        }
        Some(r) if r.status == Status::Failed => {
            aggr_unscanned.push("Downloads installers (>30d) (scan failed)".to_string());
            aggr_unscanned.push(format!(
                "Superseded kernels ({KERNEL_RETENTION_DESC}) (scan failed)"
            ));
            aggr_unscanned.push("Migration scratch (scan failed)".to_string());
        }
        Some(r) if r.status == Status::Deferred => {
            if let Some(reason) = r.defer_reason.as_deref() {
                aggr_unscanned.push(format!(
                    "Superseded kernels ({KERNEL_RETENTION_DESC}) (deferred: {reason})"
                ));
            } else {
                aggr_unscanned.push("Downloads installers (>30d) (deferred)".to_string());
                aggr_unscanned.push(format!(
                    "Superseded kernels ({KERNEL_RETENTION_DESC}) (deferred)"
                ));
                aggr_unscanned.push("Migration scratch (deferred)".to_string());
            }
        }
        _ => {
            aggr_unscanned.push("Downloads installers (>30d)".to_string());
            aggr_unscanned.push(format!("Superseded kernels ({KERNEL_RETENTION_DESC})"));
            aggr_unscanned.push("Migration scratch".to_string());
        }
    }

    let (s_np_b, s_np_i, s_np_u) = sum_non_podman(&safe_ids);
    let (s_pm_b, s_pm_i, s_pm_u) = podman_fallback(1);

    let (d_np_b, d_np_i, d_np_u) = sum_non_podman(&deep_ids);
    let (d_pm_b, d_pm_i, d_pm_u) = podman_fallback(2);

    let (a_np_b, a_np_i, a_np_u) = sum_non_podman(&aggr_ids);
    let (a_pm_b, a_pm_i, a_pm_u) = podman_fallback(3);

    let safe_unknown = s_np_u.saturating_add(s_pm_u);
    let deep_unknown = d_np_u.saturating_add(d_pm_u);
    let aggr_unknown = a_np_u.saturating_add(a_pm_u);

    let mut plan = BTreeMap::new();
    plan.insert(
        "safe".to_string(),
        CleanupTierPlan {
            tier: "safe".to_string(),
            task_ids: safe_ids.iter().map(|s| (*s).to_string()).collect(),
            estimated_reclaim_bytes: s_np_b.saturating_add(s_pm_b),
            item_count: s_np_i.saturating_add(s_pm_i),
            unknown_size_items: safe_unknown,
            unknown_size_count: safe_unknown,
            estimate_complete: safe_unscanned.is_empty() && safe_unknown == 0,
            unscanned_categories: safe_unscanned,
            scope_items: tier_scope_items("safe"),
            destructive_categories: vec![
                "Trash contents".to_string(),
                "Systemd journal (<=500M/14d) & aged system core dumps (>= 7 days)".to_string(),
                "Unused anonymous Podman volumes (unreferenced 64-hex)".to_string(),
                "Stopped/created ephemeral Podman containers & dangling layers".to_string(),
                "Aged /var/tmp scratch (>7d) & merged temp worktrees".to_string(),
                "Superseded tool versions, unused Flatpaks & TRIM".to_string(),
            ],
        },
    );
    plan.insert(
        "deep".to_string(),
        CleanupTierPlan {
            tier: "deep".to_string(),
            task_ids: deep_ids.iter().map(|s| (*s).to_string()).collect(),
            estimated_reclaim_bytes: d_np_b.saturating_add(d_pm_b),
            item_count: d_np_i.saturating_add(d_pm_i),
            unknown_size_items: deep_unknown,
            unknown_size_count: deep_unknown,
            estimate_complete: deep_unscanned.is_empty() && deep_unknown == 0,
            unscanned_categories: deep_unscanned,
            scope_items: tier_scope_items("deep"),
            destructive_categories: vec![
                "All Safe Clean categories (Trash, caches, systemd journal <=500M/14d, aged system core dumps >= 7 days, aged /var/tmp scratch & merged temp worktrees, unused Flatpaks, TRIM, stopped/created ephemeral containers & anonymous volumes, old tool versions)"
                    .to_string(),
                "Unused CI/aged tagged Podman images & dangling layers".to_string(),
                "Verified clean+merged ephemeral Git worktrees".to_string(),
                "Stale Workspace Rust target/, Cargo/Gradle caches, home/build scratch & conditional root Btrfs balance".to_string(),
            ],
        },
    );
    plan.insert(
        "aggressive".to_string(),
        CleanupTierPlan {
            tier: "aggressive".to_string(),
            task_ids: aggr_ids.iter().map(|s| (*s).to_string()).collect(),
            estimated_reclaim_bytes: a_np_b.saturating_add(a_pm_b),
            item_count: a_np_i.saturating_add(a_pm_i),
            unknown_size_items: aggr_unknown,
            unknown_size_count: aggr_unknown,
            estimate_complete: aggr_unscanned.is_empty() && aggr_unknown == 0,
            unscanned_categories: aggr_unscanned,
            scope_items: tier_scope_items("aggressive"),
            destructive_categories: vec![
                "All Safe & Deep Clean categories (Trash, caches, systemd journal <=500M/14d, aged system core dumps >= 7 days, aged /var/tmp & home/build scratch, unused Flatpaks, TRIM, stopped/created ephemeral containers & anonymous volumes, old tool versions, dev builds, merged Git worktrees & conditional root Btrfs balance)"
                    .to_string(),
                "ALL unused tagged Podman images (any age; podman image prune -af; protected container images kept)"
                    .to_string(),
                "Downloads installers older than 30 days (.rpm, .deb, .AppImage, .iso)"
                    .to_string(),
                format!("Old Linux kernels ({KERNEL_RETENTION_DESC})"),
                "Hidden lab-rust-migration scratch dirs (evidence preserved)".to_string(),
            ],
        },
    );
    plan
}
