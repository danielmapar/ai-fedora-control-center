use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

// Absolute system binary paths (AC-SEC-4: never allow ~/.local/bin in PATH to shadow root/system tools)
pub const SUDO_BIN: &str = "/usr/bin/sudo";
pub const DNF5_BIN: &str = "/usr/bin/dnf5";
pub const RPM_BIN: &str = "/usr/bin/rpm";
pub const RPMBUILD_BIN: &str = "/usr/bin/rpmbuild";
pub const PODMAN_BIN: &str = "/usr/bin/podman";
pub const GPG_BIN: &str = "/usr/bin/gpg";
pub const TAR_BIN: &str = "/usr/bin/tar";
pub const AR_BIN: &str = "/usr/bin/ar";
pub const GIT_BIN: &str = "/usr/bin/git";
pub const BASH_BIN: &str = "/usr/bin/bash";
pub const SYSTEMCTL_BIN: &str = "/usr/bin/systemctl";
pub const FLATPAK_BIN: &str = "/usr/bin/flatpak";
pub const AKMODS_BIN: &str = "/usr/bin/akmods";
pub const DKMS_BIN: &str = "/usr/bin/dkms";
pub const FWUPDMGR_BIN: &str = "/usr/bin/fwupdmgr";
pub const BTRFS_BIN: &str = "/usr/bin/btrfs";
pub const FSTRIM_BIN: &str = "/usr/bin/fstrim";
pub const JOURNALCTL_BIN: &str = "/usr/bin/journalctl";
pub const PYTHON3_BIN: &str = "/usr/bin/python3";
pub const GNOME_SHELL_BIN: &str = "/usr/bin/gnome-shell";
pub const GNOME_EXTENSIONS_BIN: &str = "/usr/bin/gnome-extensions";
pub const SSH_BIN: &str = "/usr/bin/ssh";

#[derive(Debug, Clone)]
pub struct HostPaths {
    pub home: PathBuf,
    pub workspace: PathBuf,
    pub sigtunnel: PathBuf,
    pub local_bin: PathBuf,
    pub local_opt: PathBuf,
    pub local_lib: PathBuf,
    pub local_share: PathBuf,
    pub local_state: PathBuf,
    pub cache: PathBuf,
    pub cargo_bin: PathBuf,
    pub android_sdk: PathBuf,
    pub claude_desktop_setup: PathBuf,
    pub messaging_setup: PathBuf,
    pub claude_versions: PathBuf,
    pub claude_run_tools_build: PathBuf,
    pub antigravity_opt: PathBuf,
    pub antigravity_brain: PathBuf,
    pub postman_opt: PathBuf,
    pub kitty_app: PathBuf,
    pub verus_extract: PathBuf,
    pub nodejs_share: PathBuf,
    pub uv_python: PathBuf,
    pub rex_rune_state: PathBuf,
    pub gnome_extensions: PathBuf,
    pub oh_my_zsh: PathBuf,
    pub ai_skills_repo: PathBuf,
    pub ai_tracker_repo: PathBuf,
    pub lab_rust_migration: PathBuf,
    pub downloads: PathBuf,
    pub trash: PathBuf,
    pub var_tmp: PathBuf,
}

impl HostPaths {
    pub fn for_home(home: Option<PathBuf>) -> Self {
        let is_custom_home = home.is_some();
        let raw_home = home
            .or_else(|| env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/root"));
        let h = fs::canonicalize(&raw_home).unwrap_or(raw_home);
        let var_tmp = if is_custom_home {
            h.join("var_tmp")
        } else {
            PathBuf::from("/var/tmp")
        };
        let ws = h.join("Desktop").join("Workspace");
        let st = ws.join("sigtunnel");
        let local = h.join(".local");
        let st_str = st.to_string_lossy();
        let st_slug = format!("-{}", st_str.trim_start_matches('/').replace('/', "-"));
        Self {
            workspace: ws.clone(),
            sigtunnel: st.clone(),
            local_bin: local.join("bin"),
            local_opt: local.join("opt"),
            local_lib: local.join("lib"),
            local_share: local.join("share"),
            local_state: local.join("state"),
            cache: h.join(".cache"),
            cargo_bin: h.join(".cargo").join("bin"),
            android_sdk: h.join("Android").join("Sdk"),
            claude_desktop_setup: local.join("share").join("claude-desktop-setup"),
            messaging_setup: local.join("share").join("messaging-app-setup"),
            claude_versions: local.join("share").join("claude").join("versions"),
            claude_run_tools_build: h
                .join(".claude")
                .join("projects")
                .join(st_slug)
                .join("run-tools")
                .join("build"),
            antigravity_opt: local.join("opt").join("Antigravity"),
            antigravity_brain: h.join(".gemini").join("antigravity-cli").join("brain"),
            postman_opt: local.join("opt").join("Postman"),
            kitty_app: local.join("kitty.app"),
            verus_extract: local.join("opt").join("verus").join("extract"),
            nodejs_share: local.join("share").join("nodejs"),
            uv_python: local.join("share").join("uv").join("python"),
            rex_rune_state: local.join("share").join("rex-rune"),
            gnome_extensions: local.join("share").join("gnome-shell").join("extensions"),
            oh_my_zsh: h.join(".oh-my-zsh"),
            ai_skills_repo: st.join("ai-skills"),
            ai_tracker_repo: ws.join("ai-tracker-fedora-linux"),
            lab_rust_migration: st.join("lab-rust-migration"),
            downloads: h.join("Downloads"),
            trash: local.join("share").join("Trash"),
            var_tmp,
            home: h,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProtectedRegistry {
    pub ancestors: Vec<PathBuf>,
    pub subtrees: Vec<PathBuf>,
}

pub fn build_protected_paths(hp: &HostPaths) -> ProtectedRegistry {
    let ancestors = vec![
        PathBuf::from("/"),
        PathBuf::from("/var"),
        PathBuf::from("/var/tmp"),
        hp.var_tmp.clone(),
        hp.home.clone(),
        hp.home.join("Desktop"),
        hp.workspace.clone(),
        hp.sigtunnel.clone(),
        hp.home.join(".local"),
        hp.local_share.clone(),
        hp.local_bin.clone(),
        hp.local_opt.clone(),
        hp.local_lib.clone(),
        hp.cache.clone(),
        hp.downloads.clone(),
        hp.trash.clone(),
        hp.lab_rust_migration.clone(),
    ];
    let mut subtrees = vec![
        // System immutable roots
        PathBuf::from("/boot"),
        PathBuf::from("/etc"),
        PathBuf::from("/usr"),
        PathBuf::from("/var/lib/libvirt/images"),
        // VM images & personal backups
        hp.local_share.join("mytakes-macos"),
        hp.workspace.join("iphone-backup"),
        hp.workspace.join("pi-backups"),
        // Security guards, credentials, keys & agent configs
        hp.local_share.join("sigtunnel-secret-guards"),
        hp.home.join(".ssh"),
        hp.home.join(".gnupg"),
        hp.home.join(".aws"),
        hp.home.join(".pki"),
        hp.home.join(".config").join("1Password"),
        hp.home.join(".config").join("one-password-service-account"),
        hp.local_share.join("keyrings"),
        hp.local_share.join("uv").join("credentials"),
        hp.home.join(".android").join("avd"),
        hp.home.join(".android").join("adbkey"),
        hp.home.join(".android").join("adbkey.pub"),
        hp.android_sdk.clone(),
        hp.home.join(".rustup").join("toolchains"),
        // Knowledge bases, browser profiles & active user state
        hp.local_share.join("ai-memory"),
        hp.local_share.join("whatsapp-web"),
        hp.local_share.join("sigtunnel-login"),
        hp.home.join(".config").join("google-chrome"),
        hp.home.join(".mozilla"),
        hp.home.join(".codex").join("sessions"),
        hp.home.join(".codex").join("outputs"),
        hp.home.join(".codex").join("packages"),
        hp.home
            .join(".gemini")
            .join("antigravity-cli")
            .join("conversations"),
        hp.home.join(".gemini").join("config"),
        hp.home.join(".claude").join("skills"),
        hp.home.join(".agents").join("skills"),
        // Active SDK/E2E/tool caches
        hp.cache.join("ms-playwright"),
        hp.cache
            .join("codex-runtimes")
            .join("codex-primary-runtime"),
        hp.cache.join("guia-gt-2027"),
        // Personal directories
        hp.home.join("Documents"),
        hp.home.join("Pictures"),
        hp.home.join("Videos"),
        hp.home.join("Music"),
        // Durable lab-rust-migration evidence
        hp.lab_rust_migration.join("attestations"),
        hp.lab_rust_migration.join("bundles"),
        hp.lab_rust_migration.join("prod-release"),
        hp.lab_rust_migration.join("org-audit"),
        hp.lab_rust_migration.join("coordinator"),
        hp.lab_rust_migration.join("parity"),
        hp.lab_rust_migration.join("baseline"),
        hp.lab_rust_migration.join("candidate"),
        hp.lab_rust_migration.join("xrepo"),
    ];
    if let Ok(conv) = env::var("ANTIGRAVITY_CONVERSATION_ID") {
        let conv = conv.trim();
        if !conv.is_empty() && conv.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            subtrees.push(hp.antigravity_brain.join(conv));
        }
    }
    ProtectedRegistry {
        ancestors,
        subtrees,
    }
}

pub fn is_executable_file(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn system_bin_exists(abs_path: &str) -> bool {
    is_executable_file(Path::new(abs_path))
}

#[cfg(test)]
pub fn resolve_system_bin(abs_path: &'static str) -> &'static str {
    debug_assert!(abs_path.starts_with('/'));
    abs_path
}

pub fn which_in_path(bin: &str, path_var: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        return is_executable_file(&p).then_some(p);
    }
    for dir in path_var.split(':').filter(|s| !s.is_empty()) {
        let cand = Path::new(dir).join(bin);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn parse_os_release() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string("/etc/os-release") else {
        return map;
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(k.to_string(), val);
        }
    }
    map
}

pub fn discover_uv_bin(hp: &HostPaths) -> Option<PathBuf> {
    let path_var = env::var("PATH").unwrap_or_default();
    discover_uv_bin_with_path(hp, &path_var)
}

pub fn discover_uv_bin_in_env(
    hp: &HostPaths,
    env_map: &HashMap<String, String>,
) -> Option<PathBuf> {
    let path_var = env_map.get("PATH").map(String::as_str).unwrap_or("");
    discover_uv_bin_with_path(hp, path_var)
}

fn discover_uv_bin_with_path(hp: &HostPaths, path_var: &str) -> Option<PathBuf> {
    let receipt = hp.home.join(".config").join("uv").join("uv-receipt.json");
    if let Ok(raw) = fs::read_to_string(&receipt)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(prefix) = val.get("install_prefix").and_then(|v| v.as_str())
    {
        for cand in [
            Path::new(prefix).join("uv"),
            Path::new(prefix).join("bin").join("uv"),
        ] {
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    for cand in [
        hp.local_bin.join("uv"),
        hp.cargo_bin.join("uv"),
        hp.cache.join("guia-gt-2027").join("bin").join("uv"),
    ] {
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    which_in_path("uv", path_var)
}

pub fn discover_android_cmdline_bin(hp: &HostPaths) -> Option<PathBuf> {
    let root = hp.android_sdk.join("cmdline-tools");
    if !root.is_dir() {
        return None;
    }
    let latest = root.join("latest").join("bin");
    if latest.is_dir() {
        return Some(latest);
    }
    let mut cands: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for e in entries.flatten() {
            let p = e.path();
            let b = p.join("bin");
            if p.is_dir() && b.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                cands.push((crate::model::parse_version_tuple(&name), b));
            }
        }
    }
    cands.sort_by(|a, b| b.0.cmp(&a.0));
    cands.into_iter().next().map(|(_, p)| p)
}

pub fn build_canonical_env(hp: &HostPaths) -> HashMap<String, String> {
    // R26-02: Never call `env::vars()` which panics (aborting release builds) on any non-UTF-8
    // environment variable (e.g. raw `0xff` bytes in `PATH`!). Skip non-UTF-8 entries safely
    // while `InheritedPath::capture_from_process_env()` separately records `NonUtf8` for fail-closed
    // launcher discovery.
    let raw_env: HashMap<String, String> = env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    build_canonical_env_from_raw(hp, raw_env)
}

/// Normalize a raw process environment for deterministic child tool execution (R25-01: exposed
/// separately so tests can exercise the exact production normalization path without mutating
/// process-global `PATH`).
pub fn build_canonical_env_from_raw(
    hp: &HostPaths,
    mut env_map: HashMap<String, String>,
) -> HashMap<String, String> {
    let mut extra: Vec<PathBuf> = vec![hp.local_bin.clone(), hp.cargo_bin.clone()];
    if let Some(ab) = discover_android_cmdline_bin(hp) {
        extra.push(ab);
    }
    if let Some(uv) = discover_uv_bin(hp)
        && let Some(p) = uv.parent()
    {
        extra.push(p.to_path_buf());
    }
    extra.push(PathBuf::from("/usr/local/bin"));
    extra.push(PathBuf::from("/usr/bin"));
    extra.push(PathBuf::from("/usr/sbin"));

    let existing = env_map.get("PATH").cloned().unwrap_or_default();
    let mut merged: Vec<String> = Vec::new();
    for p in extra.into_iter().filter(|d| d.is_dir()) {
        let s = p.to_string_lossy().to_string();
        if !merged.contains(&s) {
            merged.push(s);
        }
    }
    for s in existing.split(':').filter(|x| !x.is_empty()) {
        if !merged.iter().any(|m| m == s) {
            merged.push(s.to_string());
        }
    }
    env_map.retain(|k, _| !k.starts_with("GIT_"));
    env_map.insert("PATH".to_string(), merged.join(":"));
    env_map.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    env_map.insert("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string());
    env_map.insert("GIT_ALLOW_PROTOCOL".to_string(), "https:ssh".to_string());
    env_map.insert("SSH_ASKPASS".to_string(), "/bin/false".to_string());
    env_map.insert("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string());
    env_map
}

pub fn discover_primary_git_repos(hp: &HostPaths) -> Vec<PathBuf> {
    let mut repos = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_if_git = |p: PathBuf| {
        if p.is_symlink() || !p.is_dir() || !p.join(".git").is_dir() {
            return;
        }
        let has_origin = fs::read_to_string(p.join(".git").join("config"))
            .map(|txt| txt.contains("[remote \"origin\"]"))
            .unwrap_or(false);
        if !has_origin {
            return;
        }
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            repos.push(p);
        }
    };

    // 1. All sigtunnel/* and sigtunnel/community-repositories/* repos
    if let Ok(entries) = fs::read_dir(&hp.sigtunnel) {
        let mut kids: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        kids.sort();
        for entry in kids {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || entry.is_symlink() || !entry.is_dir() {
                continue;
            }
            if name == "community-repositories" {
                if let Ok(sub_entries) = fs::read_dir(&entry) {
                    let mut subs: Vec<PathBuf> = sub_entries.flatten().map(|e| e.path()).collect();
                    subs.sort();
                    for sub in subs {
                        push_if_git(sub);
                    }
                }
            } else {
                push_if_git(entry);
            }
        }
    }

    // 2. Dynamically discover ALL git repos directly under ~/Desktop/Workspace/
    if let Ok(entries) = fs::read_dir(&hp.workspace) {
        let mut kids: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        kids.sort();
        for entry in kids {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name == "sigtunnel" {
                continue;
            }
            push_if_git(entry);
        }
    }

    // 3. Shell framework repo
    push_if_git(hp.oh_my_zsh.clone());

    repos
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}
