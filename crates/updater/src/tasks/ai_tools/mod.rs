pub mod cli_tools;
pub mod ide;
pub mod rex;

pub use cli_tools::{task_agy_cli, task_ai_memory, task_claude_cli, task_codex_cli};
pub use ide::task_antigravity_desktop;
pub use rex::{task_rex, task_rex_rune};

use std::fs;
use std::path::{Path, PathBuf};

/// Locate a regular (non-symlink) file with exact name inside `root` without following symlinks.
pub(crate) fn find_file_named(root: &Path, name: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_file() && p.file_name().and_then(|n| n.to_str()) == Some(name) {
                return Some(p);
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    None
}

/// Locate a regular (non-symlink) file ending with `suffix` inside `root` without following symlinks.
pub(crate) fn find_file_suffix(root: &Path, suffix: &Path) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_file() && p.ends_with(suffix) {
                return Some(p);
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    None
}
