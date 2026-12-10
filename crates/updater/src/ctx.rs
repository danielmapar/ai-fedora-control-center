use crate::cleaner::SafeCleaner;
use crate::model::{CliArgs, DiskSnapshot, parse_version_tuple};
use crate::paths::{HostPaths, discover_primary_git_repos, which_in_path};
use crate::sys::{CmdOutput, Console, HttpClient, SudoSession, kernel_release, run_cmd};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub struct RunContext {
    pub args: CliArgs,
    pub hp: HostPaths,
    pub os_release: HashMap<String, String>,
    pub env: HashMap<String, String>,
    pub console: Arc<Console>,
    pub sudo: Arc<SudoSession>,
    pub cleaner: SafeCleaner,
    pub http: HttpClient,
    pub dry_run: bool,
    pub timeout_scale: f64,
    pub reboot_required: AtomicBool,
    pub ai_tracker_head_changed: AtomicBool,
    reboot_reasons: Mutex<Vec<String>>,
    services_to_restart: Mutex<Vec<String>>,
    action_notices: Mutex<Vec<String>>,
    #[allow(dead_code)]
    #[allow(dead_code)]
    pub cached_disk_before: Option<DiskSnapshot>,
    cached_disk_btrfs: OnceLock<DiskSnapshot>,
    // Read-only caches (only populated/reused when dry_run == true)
    cached_newest_kernel: OnceLock<String>,
    cached_akmod_nvidia: OnceLock<Option<String>>,
    cached_git_repos: OnceLock<Vec<PathBuf>>,
}

impl RunContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        args: CliArgs,
        hp: HostPaths,
        os_release: HashMap<String, String>,
        env: HashMap<String, String>,
        console: Arc<Console>,
        sudo: Arc<SudoSession>,
        cleaner: SafeCleaner,
        http: HttpClient,
        cached_disk_before: Option<DiskSnapshot>,
    ) -> Self {
        let dry_run = args.dry_run;
        let timeout_scale = args.timeout_scale.max(0.1);
        Self {
            args,
            hp,
            os_release,
            env,
            console,
            sudo,
            cleaner,
            http,
            dry_run,
            timeout_scale,
            reboot_required: AtomicBool::new(false),
            ai_tracker_head_changed: AtomicBool::new(false),
            reboot_reasons: Mutex::new(Vec::new()),
            services_to_restart: Mutex::new(Vec::new()),
            action_notices: Mutex::new(Vec::new()),
            cached_disk_before,
            cached_disk_btrfs: OnceLock::new(),
            cached_newest_kernel: OnceLock::new(),
            cached_akmod_nvidia: OnceLock::new(),
            cached_git_repos: OnceLock::new(),
        }
    }

    pub fn set_btrfs_disk_snapshot(&self, snap: DiskSnapshot) {
        let _ = self.cached_disk_btrfs.set(snap);
    }

    pub fn disk_snapshot_with_btrfs(&self) -> DiskSnapshot {
        if let Some(full) = self.cached_disk_btrfs.get() {
            return full.clone();
        }
        crate::sys::snapshot_disk(&self.env)
    }

    pub fn path_var(&self) -> &str {
        self.env.get("PATH").map(|s| s.as_str()).unwrap_or("")
    }

    pub fn which(&self, bin: &str) -> Option<PathBuf> {
        which_in_path(bin, self.path_var())
    }

    pub fn add_reboot_reason(&self, reason: impl Into<String>) {
        self.reboot_required.store(true, Ordering::Relaxed);
        let r = reason.into();
        if let Ok(mut list) = self.reboot_reasons.lock()
            && !list.contains(&r)
        {
            list.push(r);
        }
    }

    pub fn add_service_restart(&self, svc: impl Into<String>) {
        let s = svc.into();
        if let Ok(mut list) = self.services_to_restart.lock()
            && !list.contains(&s)
        {
            list.push(s);
        }
    }

    pub fn add_notice(&self, note: impl Into<String>) {
        let n = note.into();
        if let Ok(mut list) = self.action_notices.lock()
            && !list.contains(&n)
        {
            list.push(n);
        }
    }

    pub fn reboot_reasons(&self) -> Vec<String> {
        self.reboot_reasons
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    pub fn services_to_restart(&self) -> Vec<String> {
        self.services_to_restart
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    pub fn action_notices(&self) -> Vec<String> {
        self.action_notices
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    pub fn run(&self, argv: &[&str], timeout_s: f64) -> CmdOutput {
        run_cmd(
            argv,
            timeout_s,
            Some(&self.env),
            None,
            None,
            Some(&self.console),
            self.timeout_scale,
        )
    }

    pub fn run_in(&self, argv: &[&str], cwd: &Path, timeout_s: f64) -> CmdOutput {
        run_cmd(
            argv,
            timeout_s,
            Some(&self.env),
            Some(cwd),
            None,
            Some(&self.console),
            self.timeout_scale,
        )
    }

    pub fn run_with_stdin(&self, argv: &[&str], stdin_text: &str, timeout_s: f64) -> CmdOutput {
        run_cmd(
            argv,
            timeout_s,
            Some(&self.env),
            None,
            Some(stdin_text),
            Some(&self.console),
            self.timeout_scale,
        )
    }

    pub fn run_with_env(
        &self,
        argv: &[&str],
        env_override: &HashMap<String, String>,
        cwd: Option<&Path>,
        timeout_s: f64,
    ) -> CmdOutput {
        run_cmd(
            argv,
            timeout_s,
            Some(env_override),
            cwd,
            None,
            Some(&self.console),
            self.timeout_scale,
        )
    }

    pub fn newest_installed_kernel(&self) -> String {
        if self.dry_run {
            return self
                .cached_newest_kernel
                .get_or_init(|| self.query_newest_kernel())
                .clone();
        }
        self.query_newest_kernel()
    }

    fn query_newest_kernel(&self) -> String {
        let p = self.run(
            &["rpm", "-q", "kernel-core", "--qf", "%{VERSION}-%{RELEASE}.%{ARCH}\n"],
            15.0,
        );
        if p.code != 0 {
            return kernel_release();
        }
        let mut kernels: Vec<String> = p
            .stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if kernels.is_empty() {
            return kernel_release();
        }
        kernels.sort_by_key(|k| parse_version_tuple(k));
        kernels.pop().unwrap_or_else(kernel_release)
    }

    pub fn akmod_nvidia_version(&self) -> Option<String> {
        if self.dry_run {
            return self
                .cached_akmod_nvidia
                .get_or_init(|| self.query_akmod_nvidia())
                .clone();
        }
        self.query_akmod_nvidia()
    }

    fn query_akmod_nvidia(&self) -> Option<String> {
        let p = self.run(&["rpm", "-q", "--qf", "%{VERSION}", "akmod-nvidia"], 15.0);
        if p.code == 0 {
            let v = p.stdout.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
        None
    }

    pub fn primary_git_repos(&self) -> Vec<PathBuf> {
        if self.dry_run {
            return self
                .cached_git_repos
                .get_or_init(|| discover_primary_git_repos(&self.hp))
                .clone();
        }
        discover_primary_git_repos(&self.hp)
    }
}

pub fn assert_exec(binary: &Path, argv_tail: &[&str], ctx: &RunContext) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !binary.is_file() {
        return Err(format!("Expected binary missing: {}", binary.display()));
    }
    if let Ok(meta) = std::fs::metadata(binary) {
        let mode = meta.permissions().mode() | 0o111;
        let _ = std::fs::set_permissions(binary, std::fs::Permissions::from_mode(mode));
    }
    let bin_s = binary.to_string_lossy().to_string();
    let mut cmd: Vec<&str> = Vec::with_capacity(1 + argv_tail.len());
    cmd.push(&bin_s);
    cmd.extend_from_slice(argv_tail);
    let p = ctx.run(&cmd, 30.0);
    if p.code != 0 {
        return Err(format!(
            "Verification failed for {}: {}",
            binary.display(),
            snip(&p.stderr, 160)
        ));
    }
    Ok(())
}

pub fn snip(s: &str, max_chars: usize) -> String {
    s.trim().chars().take(max_chars).collect()
}
