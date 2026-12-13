use crate::model::DiskSnapshot;
use crate::paths::{BTRFS_BIN, system_bin_exists};
use crate::sys::cancel::{CancelToken, ConcurrencyBudget};
use crate::sys::proc::run_cmd_budgeted;
use rustix::fs::statvfs;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Condvar, Mutex};

/// Ultra-fast (~15 us) native statvfs disk snapshot with zero subprocess spawns (for sub-ms Frame 0 TTFF).
pub fn snapshot_disk_instant() -> DiskSnapshot {
    let mut snap = DiskSnapshot::default();
    if let Ok(st) = statvfs("/") {
        let fr = st.f_frsize;
        snap.root_avail_bytes = st.f_bavail.saturating_mul(fr);
        snap.root_used_bytes = st.f_blocks.saturating_sub(st.f_bfree).saturating_mul(fr);
        snap.root_total_bytes = st.f_blocks.saturating_mul(fr);
    }
    if Path::new("/boot").exists()
        && let Ok(st) = statvfs("/boot")
    {
        let fr = st.f_frsize;
        snap.boot_avail_bytes = st.f_bavail.saturating_mul(fr);
        snap.boot_used_bytes = st.f_blocks.saturating_sub(st.f_bfree).saturating_mul(fr);
        snap.boot_total_bytes = st.f_blocks.saturating_mul(fr);
    }
    snap
}

/// Enrich a DiskSnapshot with exact Btrfs allocation/usage figures using `/usr/bin/btrfs`,
/// registered with cooperative cancellation (R2-14) and the shared concurrency budget (R2-13).
pub fn enrich_btrfs_usage_with(
    mut snap: DiskSnapshot,
    env_map: &HashMap<String, String>,
    cancel: Option<&CancelToken>,
    budget: Option<&ConcurrencyBudget>,
) -> DiskSnapshot {
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return snap;
    }
    if system_bin_exists(BTRFS_BIN) {
        let p = run_cmd_budgeted(
            &[BTRFS_BIN, "filesystem", "usage", "-b", "/"],
            15.0,
            Some(env_map),
            None,
            None,
            None,
            1.0,
            cancel,
            budget,
        );
        if p.code == 0 {
            for line in p.stdout.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("Device size:") {
                    snap.btrfs_total_bytes = parse_first_u64(rest);
                } else if let Some(rest) = t.strip_prefix("Device allocated:") {
                    snap.btrfs_allocated_bytes = parse_first_u64(rest);
                } else if let Some(rest) = t.strip_prefix("Device unallocated:") {
                    snap.btrfs_unallocated_bytes = parse_first_u64(rest);
                } else if let Some(rest) = t.strip_prefix("Used:") {
                    snap.btrfs_used_bytes = parse_first_u64(rest);
                }
            }
        }
    }
    snap
}

pub fn snapshot_disk_with(
    env_map: &HashMap<String, String>,
    cancel: Option<&CancelToken>,
    budget: Option<&ConcurrencyBudget>,
) -> DiskSnapshot {
    enrich_btrfs_usage_with(snapshot_disk_instant(), env_map, cancel, budget)
}

fn parse_first_u64(s: &str) -> Option<u64> {
    s.split_whitespace().next()?.parse::<u64>().ok()
}

/// Shared single-flight Btrfs usage probe (`Mutex + Condvar`) so `cleanup` awaits
/// an in-flight background probe instead of spawning a duplicate `btrfs` process.
enum ProbeState {
    NotStarted,
    InFlight,
    Ready(DiskSnapshot),
}

pub struct BtrfsProbe {
    state: Mutex<ProbeState>,
    cvar: Condvar,
}

impl Default for BtrfsProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl BtrfsProbe {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ProbeState::NotStarted),
            cvar: Condvar::new(),
        }
    }

    pub fn get_or_probe(
        &self,
        base: DiskSnapshot,
        env_map: &HashMap<String, String>,
        cancel: Option<&CancelToken>,
        budget: Option<&ConcurrencyBudget>,
    ) -> DiskSnapshot {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*g {
                ProbeState::Ready(snap) => return snap.clone(),
                ProbeState::InFlight => {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return base;
                    }
                    g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                ProbeState::NotStarted => {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        return base;
                    }
                    *g = ProbeState::InFlight;
                    drop(g);
                    let full = enrich_btrfs_usage_with(base, env_map, cancel, budget);
                    let mut g2 = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    *g2 = ProbeState::Ready(full.clone());
                    self.cvar.notify_all();
                    return full;
                }
            }
        }
    }
}
