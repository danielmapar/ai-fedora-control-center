use crate::cleaner::SafeCleaner;
use crate::model::{CliArgs, DiskSnapshot, PodmanTierBreakdown, RepoCounts, parse_version_tuple};
use crate::paths::{
    GIT_BIN, HostPaths, PODMAN_BIN, RPM_BIN, discover_primary_git_repos, which_in_path,
};
use crate::sys::{
    BtrfsProbe, CancelToken, CmdOutput, ConcurrencyBudget, Console, HttpClient, SudoSession,
    io_join as sys_io_join, kernel_release, redact_secrets, run_cmd_budgeted,
    snapshot_disk_instant,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Unnormalized original process `PATH` captured BEFORE `build_canonical_env()` normalizes it
/// (R25-01). Preserves original directory order, empty components (`""`), and non-UTF-8 state so
/// bare `env` shebang resolution accurately matches the caller's real execution environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InheritedPath {
    Present(String),
    Unset,
    NonUtf8,
}

impl InheritedPath {
    pub fn capture_from_process_env() -> Self {
        match std::env::var_os("PATH") {
            None => Self::Unset,
            Some(v) => match v.into_string() {
                Ok(s) => Self::Present(s),
                Err(_) => Self::NonUtf8,
            },
        }
    }
}

pub struct RunContext {
    pub args: CliArgs,
    pub hp: HostPaths,
    pub os_release: HashMap<String, String>,
    pub env: HashMap<String, String>,
    raw_inherited_path: InheritedPath,
    pub console: Arc<Console>,
    pub sudo: Arc<SudoSession>,
    pub cleaner: SafeCleaner,
    pub http: HttpClient,
    pub cancel: Arc<CancelToken>,
    pub budget: Arc<ConcurrencyBudget>,
    pub btrfs_probe: Arc<BtrfsProbe>,
    pub dry_run: bool,
    pub timeout_scale: f64,
    pub reboot_required: AtomicBool,
    pub ai_tracker_head_changed: AtomicBool,
    sync_calls: AtomicU64,
    reboot_reasons: Mutex<Vec<String>>,
    services_to_restart: Mutex<Vec<String>>,
    action_notices: Mutex<Vec<String>>,
    repo_counts: Mutex<RepoCounts>,
    podman_tiers: Mutex<Option<PodmanTierBreakdown>>,
    // Read-only caches (only populated/reused when dry_run == true)
    cached_newest_kernel: OnceLock<String>,
    cached_akmod_nvidia: OnceLock<Option<String>>,
    cached_git_repos: OnceLock<Vec<PathBuf>>,
    #[cfg(test)]
    test_git_bin: Option<String>,
    #[cfg(test)]
    test_podman_bin: Option<String>,
    #[cfg(test)]
    allow_test_local_git_remotes: bool,
}

impl RunContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        args: CliArgs,
        hp: HostPaths,
        os_release: HashMap<String, String>,
        env: HashMap<String, String>,
        raw_inherited_path: InheritedPath,
        console: Arc<Console>,
        sudo: Arc<SudoSession>,
        cleaner: SafeCleaner,
        http: HttpClient,
        cancel: Arc<CancelToken>,
        budget: Arc<ConcurrencyBudget>,
        btrfs_probe: Arc<BtrfsProbe>,
    ) -> Self {
        let dry_run = args.dry_run;
        let timeout_scale = args.timeout_scale.max(0.1);
        Self {
            args,
            hp,
            os_release,
            env,
            raw_inherited_path,
            console,
            sudo,
            cleaner,
            http,
            cancel,
            budget,
            btrfs_probe,
            dry_run,
            timeout_scale,
            reboot_required: AtomicBool::new(false),
            ai_tracker_head_changed: AtomicBool::new(false),
            sync_calls: AtomicU64::new(0),
            reboot_reasons: Mutex::new(Vec::new()),
            services_to_restart: Mutex::new(Vec::new()),
            action_notices: Mutex::new(Vec::new()),
            repo_counts: Mutex::new(RepoCounts::default()),
            podman_tiers: Mutex::new(None),
            cached_newest_kernel: OnceLock::new(),
            cached_akmod_nvidia: OnceLock::new(),
            cached_git_repos: OnceLock::new(),
            #[cfg(test)]
            test_git_bin: None,
            #[cfg(test)]
            test_podman_bin: None,
            #[cfg(test)]
            allow_test_local_git_remotes: false,
        }
    }

    pub fn allow_local_git_remotes(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_test_local_git_remotes
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    #[cfg(test)]
    pub fn enable_test_local_git_remotes(&mut self) {
        self.allow_test_local_git_remotes = true;
    }

    pub fn git_bin(&self) -> &str {
        #[cfg(test)]
        if let Some(ref b) = self.test_git_bin {
            return b.as_str();
        }
        GIT_BIN
    }

    #[cfg(test)]
    pub fn set_test_git_bin(&mut self, bin: PathBuf) {
        self.test_git_bin = Some(bin.to_string_lossy().into_owned());
    }

    pub fn podman_bin(&self) -> &str {
        #[cfg(test)]
        if let Some(ref b) = self.test_podman_bin {
            return b.as_str();
        }
        PODMAN_BIN
    }

    #[cfg(test)]
    pub fn set_test_podman_bin(&mut self, bin: PathBuf) {
        self.test_podman_bin = Some(bin.to_string_lossy().into_owned());
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Invoke global filesystem sync and record the call on this context (R18-11).
    pub fn sync_filesystems(&self) {
        self.sync_calls.fetch_add(1, Ordering::Relaxed);
        crate::sys::sync_filesystems();
    }

    #[cfg(test)]
    pub fn sync_call_count(&self) -> u64 {
        self.sync_calls.load(Ordering::Relaxed)
    }

    /// Run two blocking operations concurrently ONLY when the global concurrency budget > 1;
    /// runs serially on the calling thread when `--workers 1` (R2-13).
    pub fn io_join<A, B, FA, FB>(&self, fa: FA, fb: FB) -> (A, B)
    where
        A: Send,
        B: Send,
        FA: FnOnce() -> A + Send,
        FB: FnOnce() -> B + Send,
    {
        if self.budget.max_permits() <= 1 {
            let a = fa();
            let b = fb();
            (a, b)
        } else {
            sys_io_join(fa, fb)
        }
    }

    /// Share a single in-flight Btrfs usage probe across `main.rs` and `cleanup` (R2-13/R2-14).
    pub fn disk_snapshot_with_btrfs(&self) -> DiskSnapshot {
        self.btrfs_probe.get_or_probe(
            snapshot_disk_instant(),
            &self.env,
            Some(&self.cancel),
            Some(&self.budget),
        )
    }

    pub fn path_var(&self) -> &str {
        self.env.get("PATH").map(|s| s.as_str()).unwrap_or("")
    }

    /// Original unnormalized `PATH` captured BEFORE `build_canonical_env()` (R25-01).
    pub fn raw_inherited_path(&self) -> &InheritedPath {
        &self.raw_inherited_path
    }

    #[cfg(test)]
    pub fn set_raw_inherited_path(&mut self, path: InheritedPath) {
        self.raw_inherited_path = path;
    }

    pub fn which(&self, bin: &str) -> Option<PathBuf> {
        which_in_path(bin, self.path_var())
    }

    pub fn set_repo_counts(&self, counts: RepoCounts) {
        if let Ok(mut g) = self.repo_counts.lock() {
            *g = counts;
        }
    }

    pub fn repo_counts(&self) -> RepoCounts {
        self.repo_counts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_podman_tier_breakdown(&self, tiers: PodmanTierBreakdown) {
        if let Ok(mut g) = self.podman_tiers.lock() {
            *g = Some(tiers);
        }
    }

    pub fn podman_tier_breakdown(&self) -> Option<PodmanTierBreakdown> {
        self.podman_tiers.lock().ok().and_then(|g| g.clone())
    }

    pub fn add_reboot_reason(&self, reason: impl Into<String>) {
        self.reboot_required.store(true, Ordering::Relaxed);
        let r = redact_secrets(&reason.into());
        if let Ok(mut list) = self.reboot_reasons.lock()
            && !list.contains(&r)
        {
            list.push(r);
        }
    }

    pub fn add_service_restart(&self, svc: impl Into<String>) {
        let s = redact_secrets(&svc.into());
        if let Ok(mut list) = self.services_to_restart.lock()
            && !list.contains(&s)
        {
            list.push(s);
        }
    }

    pub fn add_notice(&self, note: impl Into<String>) {
        let n = redact_secrets(&note.into());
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
        run_cmd_budgeted(
            argv,
            timeout_s,
            Some(&self.env),
            None,
            None,
            Some(&self.console),
            self.timeout_scale,
            Some(&self.cancel),
            Some(&self.budget),
        )
    }

    pub fn run_in(&self, argv: &[&str], cwd: &Path, timeout_s: f64) -> CmdOutput {
        run_cmd_budgeted(
            argv,
            timeout_s,
            Some(&self.env),
            Some(cwd),
            None,
            Some(&self.console),
            self.timeout_scale,
            Some(&self.cancel),
            Some(&self.budget),
        )
    }

    pub fn run_with_stdin(&self, argv: &[&str], stdin_text: &str, timeout_s: f64) -> CmdOutput {
        run_cmd_budgeted(
            argv,
            timeout_s,
            Some(&self.env),
            None,
            Some(stdin_text),
            Some(&self.console),
            self.timeout_scale,
            Some(&self.cancel),
            Some(&self.budget),
        )
    }

    pub fn run_with_env(
        &self,
        argv: &[&str],
        env_override: &HashMap<String, String>,
        cwd: Option<&Path>,
        timeout_s: f64,
    ) -> CmdOutput {
        run_cmd_budgeted(
            argv,
            timeout_s,
            Some(env_override),
            cwd,
            None,
            Some(&self.console),
            self.timeout_scale,
            Some(&self.cancel),
            Some(&self.budget),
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
            &[
                RPM_BIN,
                "-q",
                "kernel-core",
                "--qf",
                "%{VERSION}-%{RELEASE}.%{ARCH}\n",
            ],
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
        let p = self.run(&[RPM_BIN, "-q", "--qf", "%{VERSION}", "akmod-nvidia"], 15.0);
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
    redact_secrets(s).trim().chars().take(max_chars).collect()
}
