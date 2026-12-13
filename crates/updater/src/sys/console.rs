use crate::model::Status;
use crate::paths::SUDO_BIN;
use crate::sys::fs_atomic::{ensure_private_dir, open_private_append_file_in_dir};
use crate::sys::proc::run_cmd;
use crate::sys::redact::redact_secrets;
use crate::sys::{current_uid, stdin_is_tty};
use chrono::{DateTime, Utc};
use rustix::fs::{Access, FlockOperation, OFlags, access, flock};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Console & Redacted Private Logging
// ---------------------------------------------------------------------------

pub struct Console {
    pub use_color: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub json_mode: bool,
    pub log_path: Option<PathBuf>,
    log_fp: Mutex<Option<File>>,
    out_lock: Mutex<()>,
}

impl Console {
    #[cfg(test)]
    pub fn new(
        use_color: bool,
        quiet: bool,
        verbose: bool,
        json_mode: bool,
        log_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        Self::new_with_log_policy(use_color, quiet, verbose, json_mode, log_path, true)
    }

    pub fn new_with_log_policy(
        use_color: bool,
        quiet: bool,
        verbose: bool,
        json_mode: bool,
        log_path: Option<PathBuf>,
        enforce_private_parent: bool,
    ) -> io::Result<Self> {
        let log_fp = if let Some(ref lp) = log_path {
            Some(open_private_append_file_in_dir(lp, enforce_private_parent)?)
        } else {
            None
        };
        Ok(Self {
            use_color: use_color && !json_mode,
            quiet: quiet || json_mode,
            verbose: verbose && !json_mode,
            json_mode,
            log_path,
            log_fp: Mutex::new(log_fp),
            out_lock: Mutex::new(()),
        })
    }

    fn c(&self, code: &str, text: &str) -> String {
        if !self.use_color {
            text.to_string()
        } else {
            format!("\x1b[{code}m{text}\x1b[0m")
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.c("1", text)
    }
    pub fn dim(&self, text: &str) -> String {
        self.c("2", text)
    }
    pub fn green(&self, text: &str) -> String {
        self.c("32", text)
    }
    pub fn yellow(&self, text: &str) -> String {
        self.c("33", text)
    }
    pub fn red(&self, text: &str) -> String {
        self.c("31", text)
    }
    pub fn cyan(&self, text: &str) -> String {
        self.c("36", text)
    }

    pub fn status_badge(&self, st: Status) -> String {
        let label = st.as_str();
        match st {
            Status::UpToDate | Status::Updated | Status::Cleaned => self.green(label),
            Status::Available | Status::Deferred | Status::Skipped => self.yellow(label),
            Status::Failed => self.red(label),
        }
    }

    pub fn log_only(&self, msg: &str) {
        if let Ok(mut guard) = self.log_fp.lock()
            && let Some(ref mut fp) = *guard
        {
            let clean = redact_secrets(msg);
            let ts: DateTime<Utc> = Utc::now();
            let _ = writeln!(fp, "[{}] {clean}", ts.format("%Y-%m-%dT%H:%M:%SZ"));
        }
    }

    pub fn info(&self, msg: &str) {
        let clean = redact_secrets(msg);
        self.log_only(&clean);
        if !self.quiet {
            let _g = self.out_lock.lock();
            println!("{clean}");
        }
    }

    pub fn debug(&self, msg: &str) {
        let clean = redact_secrets(msg);
        self.log_only(&format!("DEBUG: {clean}"));
        if self.verbose {
            let _g = self.out_lock.lock();
            println!("{}", self.dim(&format!("  {clean}")));
        }
    }

    pub fn warn(&self, msg: &str) {
        let clean = redact_secrets(msg);
        self.log_only(&format!("WARN: {clean}"));
        if !self.json_mode {
            let _g = self.out_lock.lock();
            eprintln!("{}", self.yellow(&format!("[WARN] {clean}")));
        }
    }

    pub fn err(&self, msg: &str) {
        let clean = redact_secrets(msg);
        self.log_only(&format!("ERROR: {clean}"));
        if !self.json_mode {
            let _g = self.out_lock.lock();
            eprintln!("{}", self.red(&format!("[ERROR] {clean}")));
        }
    }
}

// ---------------------------------------------------------------------------
// InstanceLock (Gate S6 — safe rustix flock, 0o600 + O_NOFOLLOW + UID-scoped /tmp fallback)
// ---------------------------------------------------------------------------

pub struct InstanceLock {
    pub path: PathBuf,
    file: Option<File>,
}

impl InstanceLock {
    pub fn default_lock_path_for(home_env: Option<PathBuf>, uid: u32) -> PathBuf {
        let run_dir = PathBuf::from(format!("/run/user/{uid}"));
        if run_dir.is_dir() && is_dir_writable(&run_dir) {
            run_dir.join("update-py.lock")
        } else if let Some(home) = home_env.filter(|p| !p.as_os_str().is_empty()) {
            home.join(".cache").join("update-py.lock")
        } else {
            PathBuf::from(format!("/tmp/ai-control-updater-{uid}")).join("update-py.lock")
        }
    }

    pub fn new(custom_path: Option<PathBuf>) -> Self {
        let path = custom_path.unwrap_or_else(|| {
            Self::default_lock_path_for(env::var_os("HOME").map(PathBuf::from), current_uid())
        });
        Self { path, file: None }
    }

    pub fn acquire(&mut self) -> io::Result<bool> {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Refusing symlink lock file: {}", self.path.display()),
            ));
        }
        if let Some(parent) = self.path.parent()
            && (!parent.exists()
                || parent
                    .to_string_lossy()
                    .starts_with("/tmp/ai-control-updater-"))
        {
            ensure_private_dir(parent)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&self.path)?;
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        match flock(&f, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                let _ = f.set_len(0);
                let _ = writeln!(
                    f,
                    "pid={} started={}",
                    std::process::id(),
                    Utc::now().to_rfc3339()
                );
                let _ = f.flush();
                self.file = Some(f);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    pub fn release(&mut self) {
        if let Some(f) = self.file.take() {
            let _ = flock(&f, FlockOperation::Unlock);
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn is_dir_writable(p: &Path) -> bool {
    access(p, Access::WRITE_OK).is_ok()
}

// ---------------------------------------------------------------------------
// SudoSession (always invokes absolute /usr/bin/sudo — immune to PATH shadowing)
// ---------------------------------------------------------------------------

pub struct SudoSession {
    pub requested: bool,
    pub available: AtomicBool,
    stop: Arc<AtomicBool>,
    manual_commands: Mutex<Vec<String>>,
}

impl SudoSession {
    #[cfg(test)]
    pub fn sudo_bin() -> &'static str {
        SUDO_BIN
    }

    pub fn new(requested: bool) -> Self {
        Self {
            requested,
            available: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
            manual_commands: Mutex::new(Vec::new()),
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    pub fn add_manual_command(&self, cmd: impl Into<String>) {
        let cmd = redact_secrets(&cmd.into());
        if let Ok(mut list) = self.manual_commands.lock()
            && !list.contains(&cmd)
        {
            list.push(cmd);
        }
    }

    pub fn manual_commands(&self) -> Vec<String> {
        self.manual_commands
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    pub fn acquire(&self, console: &Console, privileged_names: &[&str]) -> bool {
        if !self.requested || privileged_names.is_empty() {
            self.available.store(false, Ordering::Relaxed);
            return false;
        }
        let probe = run_cmd(&[SUDO_BIN, "-n", "true"], 10.0, None, None, None, None, 1.0);
        if probe.code == 0 {
            self.available.store(true, Ordering::Relaxed);
            self.start_keepalive();
            return true;
        }
        if !stdin_is_tty() {
            console.warn(
                "No interactive TTY and sudo credentials not cached — degrading gracefully to --no-sudo for privileged steps.",
            );
            self.available.store(false, Ordering::Relaxed);
            return false;
        }
        console.info(&console.bold(&format!(
            "Privileged steps selected: {}",
            privileged_names.join(", ")
        )));
        console.info("Requesting sudo authentication once (kept alive for this run)...");
        let ok = Command::new(SUDO_BIN)
            .arg("-v")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            self.available.store(true, Ordering::Relaxed);
            self.start_keepalive();
            return true;
        }
        console.warn("sudo authentication cancelled/failed — skipping privileged steps.");
        self.available.store(false, Ordering::Relaxed);
        false
    }

    fn start_keepalive(&self) {
        let stop = Arc::clone(&self.stop);
        let _ = thread::Builder::new()
            .name("sudo-keepalive".to_string())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..50 {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(Duration::from_secs(1));
                    }
                    let res = run_cmd(&[SUDO_BIN, "-n", "-v"], 10.0, None, None, None, None, 1.0);
                    if res.code != 0 {
                        break;
                    }
                }
            });
    }

    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for SudoSession {
    fn drop(&mut self) {
        self.close();
    }
}
