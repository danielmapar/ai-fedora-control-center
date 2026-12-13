use rayon::prelude::*;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub fn matching_running_processes(needles: &[&str]) -> Vec<bool> {
    let lower_needles: Vec<String> = needles.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut found = vec![false; lower_needles.len()];
    if lower_needles.is_empty() {
        return found;
    }
    let my_pid = std::process::id().to_string();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    let pids: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s != my_pid && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(false)
        })
        .collect();
    let hits: Vec<usize> = pids
        .par_iter()
        .flat_map_iter(|entry| {
            let Ok(exe) = fs::read_link(entry.join("exe")) else {
                return Vec::new();
            };
            let exe_low = exe.to_string_lossy().to_ascii_lowercase();
            lower_needles
                .iter()
                .enumerate()
                .filter_map(|(i, n)| exe_low.contains(n.as_str()).then_some(i))
                .collect()
        })
        .collect();
    for idx in hits {
        found[idx] = true;
    }
    found
}

pub fn is_process_running(exe_substr: &str) -> bool {
    matching_running_processes(&[exe_substr])[0]
}

fn trim_trailing_slashes(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    &bytes[..end]
}

fn path_bytes_matches(candidate: &[u8], trimmed: &[u8], prefix: &[u8]) -> bool {
    candidate == trimmed || candidate.starts_with(prefix)
}

/// Snapshot of open file descriptors and working directories across /proc for O(log N) lookup,
/// storing raw path bytes so non-UTF-8 filenames are never corrupted (R2-02).
pub struct OpenHandlesSnapshot {
    entries: Vec<(Vec<u8>, u32)>,
}

impl OpenHandlesSnapshot {
    pub fn capture() -> Self {
        let my_pid = std::process::id().to_string();
        let pids: Vec<(u32, PathBuf)> = fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name == my_pid || !name.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let pid: u32 = name.parse().ok()?;
                Some((pid, e.path()))
            })
            .collect();

        // Sequential /proc walk (~2ms) avoids nested Rayon global pool contention.
        let mut entries: Vec<(Vec<u8>, u32)> = pids
            .iter()
            .flat_map(|(pid, entry)| {
                let mut local = Vec::new();
                if let Ok(cwd) = fs::read_link(entry.join("cwd")) {
                    local.push((cwd.as_os_str().as_bytes().to_vec(), *pid));
                }
                if let Ok(fds) = fs::read_dir(entry.join("fd")) {
                    for fd in fds.flatten() {
                        if let Ok(dest) = fs::read_link(fd.path()) {
                            let bytes = dest.as_os_str().as_bytes();
                            if bytes.starts_with(b"/") {
                                local.push((bytes.to_vec(), *pid));
                            }
                        }
                    }
                }
                local
            })
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Self { entries }
    }

    pub fn find_pids_in(&self, target_real: &Path) -> Vec<u32> {
        let trimmed = trim_trailing_slashes(target_real.as_os_str().as_bytes());
        let mut prefix = Vec::with_capacity(trimmed.len() + 1);
        prefix.extend_from_slice(trimmed);
        prefix.push(b'/');
        let idx = self
            .entries
            .partition_point(|(p, _)| p.as_slice() < trimmed);
        let mut pids = Vec::new();
        for (p, pid) in &self.entries[idx..] {
            if path_bytes_matches(p.as_slice(), trimmed, &prefix) {
                if !pids.contains(pid) {
                    pids.push(*pid);
                    if pids.len() >= 5 {
                        break;
                    }
                }
            } else if p.as_slice() > prefix.as_slice() && !p.starts_with(trimmed) {
                break;
            }
        }
        pids
    }

    /// Cheap targeted re-check of ONLY the specific PIDs returned from a cached hit
    /// (~20 us, zero full `/proc` rescan) so recently exited processes never stall deletion.
    pub fn verify_pids_still_open(pids: &[u32], target_real: &Path) -> Vec<u32> {
        let trimmed = trim_trailing_slashes(target_real.as_os_str().as_bytes());
        let mut prefix = Vec::with_capacity(trimmed.len() + 1);
        prefix.extend_from_slice(trimmed);
        prefix.push(b'/');
        let mut live = Vec::new();
        for &pid in pids {
            let entry = PathBuf::from(format!("/proc/{pid}"));
            if !entry.is_dir() {
                continue;
            }
            let mut matched = false;
            if let Ok(cwd) = fs::read_link(entry.join("cwd"))
                && path_bytes_matches(cwd.as_os_str().as_bytes(), trimmed, &prefix)
            {
                matched = true;
            }
            if !matched && let Ok(fds) = fs::read_dir(entry.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(dest) = fs::read_link(fd.path())
                        && path_bytes_matches(dest.as_os_str().as_bytes(), trimmed, &prefix)
                    {
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                live.push(pid);
            }
        }
        live
    }
}
