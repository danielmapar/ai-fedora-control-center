use crate::model::{DiskSnapshot, Status, USER_AGENT};
use crate::paths::{which_in_path};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Access, FlockOperation, OFlags, access, fcntl_getfl, fcntl_setfl, flock, statvfs};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn tmp_tag() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}.{seq}", std::process::id())
}

pub fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

pub fn hostname_string() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "localhost".to_string())
}

pub fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

pub fn sync_filesystems() {
    rustix::fs::sync();
}

pub fn stdin_is_tty() -> bool {
    rustix::termios::isatty(io::stdin())
}

pub fn stdout_is_tty() -> bool {
    rustix::termios::isatty(io::stdout())
}

// ---------------------------------------------------------------------------
// Console & Logging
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
    pub fn new(
        use_color: bool,
        quiet: bool,
        verbose: bool,
        json_mode: bool,
        log_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let log_fp = if let Some(ref lp) = log_path {
            if let Some(p) = lp.parent() {
                fs::create_dir_all(p)?;
            }
            Some(OpenOptions::new().create(true).append(true).open(lp)?)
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
            let ts: DateTime<Utc> = Utc::now();
            let _ = writeln!(fp, "[{}] {msg}", ts.format("%Y-%m-%dT%H:%M:%SZ"));
        }
    }

    pub fn info(&self, msg: &str) {
        self.log_only(msg);
        if !self.quiet {
            let _g = self.out_lock.lock();
            println!("{msg}");
        }
    }

    pub fn debug(&self, msg: &str) {
        self.log_only(&format!("DEBUG: {msg}"));
        if self.verbose {
            let _g = self.out_lock.lock();
            println!("{}", self.dim(&format!("  {msg}")));
        }
    }

    pub fn warn(&self, msg: &str) {
        self.log_only(&format!("WARN: {msg}"));
        if !self.json_mode {
            let _g = self.out_lock.lock();
            eprintln!("{}", self.yellow(&format!("[WARN] {msg}")));
        }
    }

    pub fn err(&self, msg: &str) {
        self.log_only(&format!("ERROR: {msg}"));
        if !self.json_mode {
            let _g = self.out_lock.lock();
            eprintln!("{}", self.red(&format!("[ERROR] {msg}")));
        }
    }
}

// ---------------------------------------------------------------------------
// InstanceLock (Gate S6 — safe rustix flock)
// ---------------------------------------------------------------------------

pub struct InstanceLock {
    pub path: PathBuf,
    file: Option<File>,
}

impl InstanceLock {
    pub fn new(custom_path: Option<PathBuf>) -> Self {
        let path = if let Some(p) = custom_path {
            p
        } else {
            let run_dir = PathBuf::from(format!("/run/user/{}", current_uid()));
            if run_dir.is_dir() && is_dir_writable(&run_dir) {
                run_dir.join("update-py.lock")
            } else {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join(".cache")
                    .join("update-py.lock")
            }
        };
        Self { path, file: None }
    }

    pub fn acquire(&mut self) -> io::Result<bool> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.path)?;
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
// SudoSession
// ---------------------------------------------------------------------------

pub struct SudoSession {
    pub requested: bool,
    pub available: AtomicBool,
    stop: Arc<AtomicBool>,
    manual_commands: Mutex<Vec<String>>,
}

impl SudoSession {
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
        let cmd = cmd.into();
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
        let probe = run_cmd(&["sudo", "-n", "true"], 10.0, None, None, None, None, 1.0);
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
        let ok = Command::new("sudo")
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
                    let res = run_cmd(&["sudo", "-n", "-v"], 10.0, None, None, None, None, 1.0);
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

// ---------------------------------------------------------------------------
// Subprocess Runner (argv-only, Stdio::null() stdin, strict timeout kill)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Kill an entire child process group (`SIGTERM` -> up to 200ms -> `SIGKILL`) so
/// timed-out subprocesses can never leak grandchildren or hold stdout/stderr pipes open.
fn kill_child_group(child: &mut Child) {
    let raw_pid = child.id() as i32;
    if let Some(pgid) = Pid::from_raw(raw_pid) {
        let _ = kill_process_group(pgid, Signal::TERM);
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = kill_process_group(pgid, Signal::KILL);
    }
    let _ = child.kill();
}

pub fn run_cmd(
    argv: &[&str],
    timeout_s: f64,
    env_map: Option<&HashMap<String, String>>,
    cwd: Option<&Path>,
    stdin_text: Option<&str>,
    console: Option<&Console>,
    timeout_scale: f64,
) -> CmdOutput {
    if argv.is_empty() {
        return CmdOutput {
            code: -1,
            stdout: String::new(),
            stderr: "empty argv".to_string(),
        };
    }
    let eff = Duration::from_secs_f64((timeout_s * timeout_scale).max(1.0));
    if let Some(c) = console {
        c.debug(&format!("$ {}", argv.join(" ")));
    }
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..]);
    cmd.process_group(0);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    if let Some(e) = env_map {
        cmd.env_clear();
        cmd.envs(e);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            return CmdOutput {
                code: 127,
                stdout: String::new(),
                stderr: format!("spawn {} failed: {e}", argv[0]),
            };
        }
    };

    if let Some(input) = stdin_text
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        let data = input.as_bytes().to_vec();
        let _ = thread::spawn(move || {
            let _ = stdin_pipe.write_all(&data);
        });
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    if let Some(ref p) = out_pipe
        && let Ok(fl) = fcntl_getfl(p)
    {
        let _ = fcntl_setfl(p, fl | OFlags::NONBLOCK);
    }
    if let Some(ref p) = err_pipe
        && let Ok(fl) = fcntl_getfl(p)
    {
        let _ = fcntl_setfl(p, fl | OFlags::NONBLOCK);
    }

    let mut out_buf = Vec::with_capacity(1024);
    let mut err_buf = Vec::with_capacity(256);
    let mut scratch = [0u8; 16384];
    let start = Instant::now();
    let mut timed_out = false;

    // Zero-thread event-driven pipe drain with exact deadline enforcement via rustix::event::poll!
    while out_pipe.is_some() || err_pipe.is_some() {
        let elapsed = start.elapsed();
        if elapsed >= eff {
            timed_out = true;
            kill_child_group(&mut child);
            break;
        }
        let rem = eff.saturating_sub(elapsed);
        let ts = Timespec {
            tv_sec: rem.as_secs() as _,
            tv_nsec: rem.subsec_nanos() as _,
        };

        let mut out_rev = PollFlags::empty();
        let mut err_rev = PollFlags::empty();
        let poll_res = {
            let mut fds = Vec::with_capacity(2);
            let mut has_out = false;
            let mut has_err = false;
            if let Some(ref p) = out_pipe {
                fds.push(PollFd::new(p, PollFlags::IN));
                has_out = true;
            }
            if let Some(ref p) = err_pipe {
                fds.push(PollFd::new(p, PollFlags::IN));
                has_err = true;
            }
            let r = poll(&mut fds, Some(&ts));
            if let Ok(n) = r
                && n > 0
            {
                let mut idx = 0;
                if has_out {
                    out_rev = fds[idx].revents();
                    idx += 1;
                }
                if has_err {
                    err_rev = fds[idx].revents();
                }
            }
            r
        };

        match poll_res {
            Ok(0) => {
                // Deadline hit
                timed_out = true;
                kill_child_group(&mut child);
                break;
            }
            Ok(_) => {
                let mut drain = |r: &mut dyn Read, buf: &mut Vec<u8>| -> bool {
                    loop {
                        match r.read(&mut scratch) {
                            Ok(0) => return true,
                            Ok(n) => buf.extend_from_slice(&scratch[..n]),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => return true,
                        }
                    }
                };
                if !out_rev.is_empty() {
                    let closed = out_pipe.as_mut().is_none_or(|p| drain(p, &mut out_buf));
                    if closed || out_rev.contains(PollFlags::NVAL) {
                        out_pipe = None;
                    }
                }
                if !err_rev.is_empty() {
                    let closed = err_pipe.as_mut().is_none_or(|p| drain(p, &mut err_buf));
                    if closed || err_rev.contains(PollFlags::NVAL) {
                        err_pipe = None;
                    }
                }
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
    }
    drop(out_pipe);
    drop(err_pipe);

    let code = if timed_out {
        let _ = child.wait();
        124
    } else {
        // Pipes already reached EOF, so child exit is nearly instantaneous; enforce remaining deadline.
        let mut poll_us = 100u64;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) => {
                    if start.elapsed() >= eff {
                        timed_out = true;
                        kill_child_group(&mut child);
                        let _ = child.wait();
                        break 124;
                    }
                    thread::sleep(Duration::from_micros(poll_us));
                    poll_us = (poll_us * 2).min(2_000);
                }
                Err(_) => {
                    let _ = child.kill();
                    break -1;
                }
            }
        }
    };

    let stdout = String::from_utf8(out_buf)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let mut stderr = String::from_utf8(err_buf)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    if timed_out && stderr.is_empty() {
        stderr = format!("Command timed out after {:.0}s", eff.as_secs_f64());
    }
    if let Some(c) = console {
        c.log_only(&format!("CMD rc={code}: {}", argv.join(" ")));
        if code != 0 && !stderr.is_empty() {
            let snip: String = stderr.chars().take(1000).collect();
            c.log_only(&format!("STDERR: {snip}"));
        }
    }
    CmdOutput {
        code,
        stdout,
        stderr,
    }
}

/// Run two blocking I/O or subprocess closures concurrently on dedicated OS threads (never starves Rayon).
pub fn io_join<A, B, FA, FB>(fa: FA, fb: FB) -> (A, B)
where
    A: Send,
    B: Send,
    FA: FnOnce() -> A + Send,
    FB: FnOnce() -> B + Send,
{
    thread::scope(|s| {
        let hb = s.spawn(fb);
        let a = fa();
        let b = hb.join().expect("io_join thread panicked");
        (a, b)
    })
}

// ---------------------------------------------------------------------------
// Connection-Pooled Rustls HTTP Client + Gzip + Conditional ETag/TTL Cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HttpCacheEntry {
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at_secs: u64,
    body: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HttpCacheStore {
    entries: HashMap<String, HttpCacheEntry>,
}

#[derive(Clone)]
pub struct HttpClient {
    agent: ureq::Agent,
    no_redirect_agent: ureq::Agent,
    check_mode: bool,
    cache_path: Option<PathBuf>,
    allow_cache_write: bool,
    cache: Arc<Mutex<HttpCacheStore>>,
}

fn now_secs_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl HttpClient {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::new_configured(false, None, false)
    }

    pub fn new_configured(
        check_mode: bool,
        cache_path: Option<PathBuf>,
        allow_cache_write: bool,
    ) -> Self {
        let conn_to = if check_mode { 5 } else { 10 };
        let read_to = if check_mode { 10 } else { 30 };
        let agent = ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .timeout_connect(Duration::from_secs(conn_to))
            .timeout_read(Duration::from_secs(read_to))
            .build();
        let no_redirect_agent = ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .redirects(0)
            .timeout_connect(Duration::from_secs(conn_to))
            .timeout_read(Duration::from_secs(read_to))
            .build();
        let store = cache_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<HttpCacheStore>(&raw).ok())
            .unwrap_or_default();
        Self {
            agent,
            no_redirect_agent,
            check_mode,
            cache_path,
            allow_cache_write,
            cache: Arc::new(Mutex::new(store)),
        }
    }

    pub fn flush_cache(&self) {
        if !self.allow_cache_write {
            return;
        }
        let Some(ref path) = self.cache_path else {
            return;
        };
        let Ok(guard) = self.cache.lock() else {
            return;
        };
        if let Ok(json) = serde_json::to_string(&*guard) {
            if let Some(p) = path.parent() {
                let _ = fs::create_dir_all(p);
            }
            let tmp = path.with_file_name(format!(".http-cache.{}.tmp", tmp_tag()));
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    pub fn get_bytes(&self, url: &str, timeout_s: u64, retries: usize) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") {
            return Err(format!("Refusing non-HTTPS URL: {url}"));
        }
        let eff_retries = if self.check_mode { 1 } else { retries.max(1) };
        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let mut last_err = String::new();
        for attempt in 0..eff_retries {
            let mut req = self
                .agent
                .get(url)
                .set("Accept-Encoding", "gzip")
                .timeout(Duration::from_secs(eff_timeout));
            if url.starts_with("https://api.github.com/")
                && let Ok(tok) = env::var("GITHUB_TOKEN").or_else(|_| env::var("GH_TOKEN"))
                && !tok.is_empty()
            {
                req = req.set("Authorization", &format!("Bearer {tok}"));
            }
            match req.call() {
                Ok(resp) => {
                    let mut buf = Vec::new();
                    resp.into_reader()
                        .read_to_end(&mut buf)
                        .map_err(|e| format!("read {url}: {e}"))?;
                    return Ok(buf);
                }
                Err(ureq::Error::Status(code, _)) => {
                    last_err = format!("HTTP {code} for {url}");
                    if (400..500).contains(&code) && code != 429 {
                        return Err(last_err);
                    }
                }
                Err(e) => {
                    last_err = format!("{e}");
                }
            }
            if attempt + 1 < eff_retries {
                thread::sleep(Duration::from_millis(1000 * (attempt as u64 + 1)));
            }
        }
        Err(last_err)
    }

    /// Fetch a prefix byte range (e.g., first 8 KiB of a multi-MB CHANGELOG) for fast version checks.
    pub fn get_range_text(
        &self,
        url: &str,
        max_bytes: usize,
        timeout_s: u64,
    ) -> Result<String, String> {
        if !url.starts_with("https://") {
            return Err(format!("Refusing non-HTTPS URL: {url}"));
        }
        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let range_hdr = format!("bytes=0-{}", max_bytes.saturating_sub(1));
        let resp = self
            .agent
            .get(url)
            .set("Range", &range_hdr)
            .timeout(Duration::from_secs(eff_timeout))
            .call()
            .map_err(|e| format!("range GET {url}: {e}"))?;
        let mut buf = Vec::with_capacity(max_bytes.min(65536));
        resp.into_reader()
            .take(max_bytes as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("read range {url}: {e}"))?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Conditional ETag / Last-Modified + optional fresh-TTL cached text fetch (uses gzip!).
    pub fn get_text_cached(
        &self,
        url: &str,
        timeout_s: u64,
        ttl_secs: u64,
    ) -> Result<String, String> {
        if !url.starts_with("https://") {
            return Err(format!("Refusing non-HTTPS URL: {url}"));
        }
        let now = now_secs_u64();
        let cached = self
            .cache
            .lock()
            .ok()
            .and_then(|g| g.entries.get(url).cloned());
        if let Some(ref entry) = cached
            && ttl_secs > 0
            && now.saturating_sub(entry.fetched_at_secs) < ttl_secs
        {
            return Ok(entry.body.clone());
        }

        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let mut req = self
            .agent
            .get(url)
            .set("Accept-Encoding", "gzip")
            .timeout(Duration::from_secs(eff_timeout));
        if let Some(ref entry) = cached {
            if let Some(ref etag) = entry.etag {
                req = req.set("If-None-Match", etag);
            } else if let Some(ref lm) = entry.last_modified {
                req = req.set("If-Modified-Since", lm);
            }
        }
        match req.call() {
            Ok(resp) => {
                if resp.status() == 304
                    && let Some(entry) = cached
                {
                    if let Ok(mut g) = self.cache.lock() {
                        g.entries.insert(
                            url.to_string(),
                            HttpCacheEntry {
                                fetched_at_secs: now,
                                ..entry.clone()
                            },
                        );
                    }
                    return Ok(entry.body);
                }
                let etag = resp.header("etag").map(String::from);
                let last_modified = resp.header("last-modified").map(String::from);
                let mut buf = Vec::new();
                resp.into_reader()
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("read {url}: {e}"))?;
                let body = String::from_utf8_lossy(&buf).into_owned();
                if let Ok(mut g) = self.cache.lock() {
                    g.entries.insert(
                        url.to_string(),
                        HttpCacheEntry {
                            etag,
                            last_modified,
                            fetched_at_secs: now,
                            body: body.clone(),
                        },
                    );
                }
                Ok(body)
            }
            Err(ureq::Error::Status(304, _)) => {
                if let Some(entry) = cached {
                    if let Ok(mut g) = self.cache.lock() {
                        g.entries.insert(
                            url.to_string(),
                            HttpCacheEntry {
                                fetched_at_secs: now,
                                ..entry.clone()
                            },
                        );
                    }
                    Ok(entry.body)
                } else {
                    Err(format!("HTTP 304 without cache entry for {url}"))
                }
            }
            Err(e) => Err(format!("{e}")),
        }
    }

    pub fn get_text(&self, url: &str, timeout_s: u64) -> Result<String, String> {
        if self.check_mode {
            return self.get_text_cached(url, timeout_s, 180);
        }
        let bytes = self.get_bytes(url, timeout_s, 3)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn get_json(&self, url: &str, timeout_s: u64) -> Result<serde_json::Value, String> {
        let text = self.get_text(url, timeout_s)?;
        serde_json::from_str(&text).map_err(|e| format!("JSON parse {url}: {e}"))
    }

    pub fn github_latest_tag(&self, owner: &str, repo: &str) -> Result<String, String> {
        let url = format!("https://github.com/{owner}/{repo}/releases/latest");
        let cache_key = format!("gh-tag:{owner}/{repo}");
        let now = now_secs_u64();
        if self.check_mode
            && let Ok(g) = self.cache.lock()
            && let Some(entry) = g.entries.get(&cache_key)
            && now.saturating_sub(entry.fetched_at_secs) < 180
        {
            return Ok(entry.body.clone());
        }
        let eff_timeout = if self.check_mode { 8 } else { 20 };
        let resp = self
            .no_redirect_agent
            .head(&url)
            .timeout(Duration::from_secs(eff_timeout))
            .call();
        let location = match resp {
            Ok(r) => r
                .header("location")
                .map(|s| s.to_string())
                .unwrap_or_else(|| r.get_url().to_string()),
            Err(ureq::Error::Status(code, r)) if (300..400).contains(&code) => r
                .header("location")
                .map(|s| s.to_string())
                .ok_or_else(|| format!("GitHub redirect missing Location for {owner}/{repo}"))?,
            Err(e) => return Err(format!("GitHub latest tag {owner}/{repo}: {e}")),
        };
        let Some((_, tag_raw)) = location.rsplit_once("/releases/tag/") else {
            return Err(format!(
                "Unexpected GitHub redirect for {owner}/{repo}: {location}"
            ));
        };
        let tag = percent_decode(tag_raw.trim_matches('/'));
        if let Ok(mut g) = self.cache.lock() {
            g.entries.insert(
                cache_key,
                HttpCacheEntry {
                    etag: None,
                    last_modified: None,
                    fetched_at_secs: now,
                    body: tag.clone(),
                },
            );
        }
        Ok(tag)
    }

    pub fn github_release_asset_sha256(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        asset_name: &str,
    ) -> Option<String> {
        let qtag = percent_encode_segment(tag);
        let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/tags/{qtag}");
        let rel = self.get_json(&url, 15).ok()?;
        for a in rel.get("assets")?.as_array()? {
            if a.get("name").and_then(|v| v.as_str()) == Some(asset_name)
                && let Some(dig) = a.get("digest").and_then(|v| v.as_str())
                && let Some(hex) = dig.strip_prefix("sha256:")
                && hex.len() == 64
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(hex.to_ascii_lowercase());
            }
        }
        None
    }

    pub fn download_verified(
        &self,
        url: &str,
        dest: &Path,
        sha256_hex: Option<&str>,
        sha512_b64: Option<&str>,
        sha1_hex: Option<&str>,
        expected_size: Option<u64>,
        require_hash: bool,
        timeout_s: u64,
    ) -> Result<(), String> {
        if !url.starts_with("https://") {
            return Err(format!("Refusing non-HTTPS download URL: {url}"));
        }
        if require_hash && sha256_hex.is_none() && sha512_b64.is_none() && sha1_hex.is_none() {
            return Err(format!("Mandatory integrity digest missing for download: {url}"));
        }
        if let Some(p) = dest.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let fname = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        let part = dest.with_file_name(format!(".{fname}.part.{}", tmp_tag()));

        let res = (|| -> Result<(), String> {
            let resp = self
                .agent
                .get(url)
                .timeout(Duration::from_secs(timeout_s))
                .call()
                .map_err(|e| format!("download {url}: {e}"))?;
            let mut reader = resp.into_reader();
            let mut fp = File::create(&part).map_err(|e| e.to_string())?;
            let mut h256 = sha256_hex.map(|_| sha2::Sha256::new());
            let mut h512 = sha512_b64.map(|_| sha2::Sha512::new());
            let mut h1 = sha1_hex.map(|_| sha1::Sha1::new());
            let mut buf = vec![0u8; 256 * 1024];
            let mut total: u64 = 0;
            loop {
                let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                let chunk = &buf[..n];
                fp.write_all(chunk).map_err(|e| e.to_string())?;
                total += n as u64;
                if let Some(ref mut h) = h256 {
                    h.update(chunk);
                }
                if let Some(ref mut h) = h512 {
                    h.update(chunk);
                }
                if let Some(ref mut h) = h1 {
                    h.update(chunk);
                }
            }
            fp.sync_all().map_err(|e| e.to_string())?;
            drop(fp);

            if let Some(exp) = expected_size
                && total != exp
            {
                return Err(format!("Size mismatch for {url}: got {total}, expected {exp}"));
            }
            if let (Some(h), Some(exp)) = (h256, sha256_hex) {
                let got = hex_lower(&h.finalize());
                if got != exp.to_ascii_lowercase() {
                    return Err(format!("SHA-256 mismatch for {url}: got {got}, expected {exp}"));
                }
            }
            if let (Some(h), Some(exp)) = (h512, sha512_b64) {
                let got = base64::engine::general_purpose::STANDARD.encode(h.finalize());
                if got != exp {
                    return Err(format!("SHA-512 mismatch for {url}: got {got}, expected {exp}"));
                }
            }
            if let (Some(h), Some(exp)) = (h1, sha1_hex) {
                let got = hex_lower(&h.finalize());
                if got != exp.to_ascii_lowercase() {
                    return Err(format!("SHA-1 mismatch for {url}: got {got}, expected {exp}"));
                }
            }
            fs::rename(&part, dest).map_err(|e| e.to_string())?;
            Ok(())
        })();

        if res.is_err() && part.exists() && !part.is_symlink() {
            let _ = fs::remove_file(&part);
        }
        res
    }
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

pub fn file_sha256_hex(path: &Path) -> io::Result<String> {
    let mut fp = File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = fp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex_lower(&h.finalize()))
}

pub fn file_sha512_b64(path: &Path) -> io::Result<String> {
    let mut fp = File::open(path)?;
    let mut h = sha2::Sha512::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = fp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(h.finalize()))
}

pub fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Gate S5: Isolated GPG Verification with Pinned VALIDSIG Fingerprint
// ---------------------------------------------------------------------------

pub fn verify_gpg_validsig_stdout(stdout: &str, expected_fpr: &str) -> Result<(), String> {
    let exp_upper = expected_fpr.to_ascii_uppercase();
    let mut has_goodsig = false;
    let mut has_pinned_validsig = false;
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[0] == "[GNUPG:]" {
            if parts[1] == "GOODSIG" {
                has_goodsig = true;
            } else if parts[1] == "VALIDSIG" && parts.len() >= 3 {
                let sig_fpr = parts[2].to_ascii_uppercase();
                let primary_fpr = parts
                    .get(11)
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default();
                if exp_upper == sig_fpr || exp_upper == primary_fpr {
                    has_pinned_validsig = true;
                }
            }
        }
    }
    if !(has_goodsig && has_pinned_validsig) {
        return Err(format!(
            "GPG signature did not match pinned fingerprint {exp_upper} in VALIDSIG"
        ));
    }
    Ok(())
}

pub fn gpg_verify_isolated(
    http: &HttpClient,
    sig_path: &Path,
    data_path: &Path,
    keyring_path: Option<&Path>,
    key_asc_url: Option<&str>,
    expected_fpr: &str,
    env_map: &HashMap<String, String>,
) -> Result<(), String> {
    let exp_upper = expected_fpr.to_ascii_uppercase();
    let tmp = tempfile::Builder::new()
        .prefix("upd-gpg-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    let mut gpg_env = env_map.clone();
    gpg_env.insert(
        "GNUPGHOME".to_string(),
        tmp.path().to_string_lossy().to_string(),
    );
    let kr = tmp.path().join("trusted.gpg");
    let kr_s = kr.to_string_lossy().to_string();

    if let Some(kp) = keyring_path
        && kp.is_file()
    {
        fs::copy(kp, &kr).map_err(|e| e.to_string())?;
    } else if let Some(url) = key_asc_url {
        let asc = tmp.path().join("key.asc");
        http.download_verified(url, &asc, None, None, None, None, false, 30)?;
        let asc_s = asc.to_string_lossy().to_string();
        let imp = run_cmd(
            &[
                "gpg",
                "--batch",
                "--no-default-keyring",
                "--keyring",
                &kr_s,
                "--import",
                &asc_s,
            ],
            30.0,
            Some(&gpg_env),
            None,
            None,
            None,
            1.0,
        );
        if imp.code != 0 {
            return Err(format!("GPG key import failed: {}", imp.stderr.trim()));
        }
    } else {
        return Err("No keyring or key URL available for GPG verification".to_string());
    }

    let fpr_cmd = run_cmd(
        &[
            "gpg",
            "--batch",
            "--no-default-keyring",
            "--keyring",
            &kr_s,
            "--with-colons",
            "--fingerprint",
        ],
        20.0,
        Some(&gpg_env),
        None,
        None,
        None,
        1.0,
    );
    let has_fpr = fpr_cmd.stdout.lines().any(|line| {
        if !line.starts_with("fpr:") {
            return false;
        }
        line.split(':')
            .nth(9)
            .map(|f| f.eq_ignore_ascii_case(&exp_upper))
            .unwrap_or(false)
    });
    if !has_fpr {
        return Err(format!(
            "Pinned GPG fingerprint {exp_upper} not found in keyring"
        ));
    }

    let sig_s = sig_path.to_string_lossy().to_string();
    let data_s = data_path.to_string_lossy().to_string();
    let ver = run_cmd(
        &[
            "gpg",
            "--batch",
            "--no-default-keyring",
            "--keyring",
            &kr_s,
            "--status-fd",
            "1",
            "--verify",
            &sig_s,
            &data_s,
        ],
        30.0,
        Some(&gpg_env),
        None,
        None,
        None,
        1.0,
    );
    if ver.code != 0 {
        return Err(format!(
            "GPG signature verification failed (rc={}): {}",
            ver.code,
            ver.stderr.trim()
        ));
    }
    verify_gpg_validsig_stdout(&ver.stdout, &exp_upper)
}

// ---------------------------------------------------------------------------
// Manifest, ASAR, Atomic Swaps & Process/Disk Inspection
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct YamlManifest {
    pub fields: HashMap<String, String>,
    pub files: Vec<HashMap<String, String>>,
}

pub fn parse_simple_yaml_manifest(text: &str) -> YamlManifest {
    let mut out = YamlManifest::default();
    let mut in_files = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let stripped = line.trim();
        if indent == 0 {
            in_files = false;
            if stripped == "files:" {
                in_files = true;
            } else if let Some((k, v)) = stripped.split_once(':') {
                out.fields.insert(
                    k.trim().to_string(),
                    v.trim().trim_matches('\'').trim_matches('"').to_string(),
                );
            }
        } else if in_files {
            if let Some(rest) = stripped.strip_prefix("- ") {
                let mut cur = HashMap::new();
                if let Some((k, v)) = rest.trim().split_once(':') {
                    cur.insert(
                        k.trim().to_string(),
                        v.trim().trim_matches('\'').trim_matches('"').to_string(),
                    );
                }
                out.files.push(cur);
            } else if let Some(cur) = out.files.last_mut()
                && let Some((k, v)) = stripped.split_once(':')
            {
                cur.insert(
                    k.trim().to_string(),
                    v.trim().trim_matches('\'').trim_matches('"').to_string(),
                );
            }
        }
    }
    out
}

pub fn read_asar_package_version(asar_path: &Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut fp = File::open(asar_path).ok()?;
    let mut hdr = [0u8; 16];
    fp.read_exact(&mut hdr).ok()?;
    let hdr_size = u32::from_le_bytes(hdr[4..8].try_into().ok()?) as u64;
    let json_size = u32::from_le_bytes(hdr[12..16].try_into().ok()?) as usize;
    if json_size > 32 * 1024 * 1024 {
        return None;
    }
    let mut jbuf = vec![0u8; json_size];
    fp.read_exact(&mut jbuf).ok()?;
    let header_json: serde_json::Value = serde_json::from_slice(&jbuf).ok()?;
    let pkg = header_json.get("files")?.get("package.json")?;
    let offset: u64 = pkg.get("offset")?.as_str()?.parse().ok()?;
    let size: usize = pkg.get("size")?.as_u64()? as usize;
    if size > 10 * 1024 * 1024 {
        return None;
    }
    fp.seek(SeekFrom::Start(8 + hdr_size + offset)).ok()?;
    let mut pbuf = vec![0u8; size];
    fp.read_exact(&mut pbuf).ok()?;
    let pkg_data: serde_json::Value = serde_json::from_slice(&pbuf).ok()?;
    pkg_data
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

pub fn atomic_replace_file(src_tmp: &Path, dest: &Path, mode: u32) -> io::Result<()> {
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let sibling = dest.with_file_name(format!(".upd-{name}.new.{}", tmp_tag()));
    fs::copy(src_tmp, &sibling)?;
    fs::set_permissions(&sibling, fs::Permissions::from_mode(mode))?;
    if let Ok(fp) = File::open(&sibling) {
        let _ = fp.sync_all();
    }
    fs::rename(&sibling, dest)?;
    Ok(())
}

pub fn atomic_symlink(target: &Path, link_path: &Path) -> io::Result<()> {
    if let Some(p) = link_path.parent() {
        fs::create_dir_all(p)?;
    }
    let name = link_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("link");
    let tmp_link = link_path.with_file_name(format!(".upd-{name}.lnk.{}", tmp_tag()));
    let _ = fs::remove_file(&tmp_link);
    symlink(target, &tmp_link)?;
    if let Err(e) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(e);
    }
    Ok(())
}

pub fn cleanup_owned_staging_dir(path: &Path) -> Result<(), String> {
    if !path.exists() || path.is_symlink() || !path.is_dir() {
        return Ok(());
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !(name.starts_with(".upd-")
        || name.contains(".bak.")
        || name.contains(".new.")
        || name.contains(".stage."))
    {
        return Err(format!(
            "Refusing non-staging directory removal: {}",
            path.display()
        ));
    }
    fs::remove_dir_all(path).map_err(|e| e.to_string())
}

pub fn atomic_swap_dir<F>(staged_dir: &Path, target_dir: &Path, verify_fn: Option<F>) -> Result<(), String>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    if staged_dir.is_symlink() || target_dir.is_symlink() {
        return Err("atomic_swap_dir refuses symlink staged_dir or target_dir".to_string());
    }
    let sp = staged_dir
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .ok_or_else(|| "invalid staged_dir parent".to_string())?;
    let tp = target_dir
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .ok_or_else(|| "invalid target_dir parent".to_string())?;
    if sp != tp {
        return Err("staged_dir and target_dir must share the same parent directory".to_string());
    }
    let tag = tmp_tag();
    let tname = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("target");
    let backup = tp.join(format!(".upd-{tname}.bak.{tag}"));
    let failed_staging = tp.join(format!(".upd-{tname}.failed.{tag}"));
    if backup.exists() {
        return Err(format!("Backup path already exists: {}", backup.display()));
    }
    let had_target = target_dir.exists();
    if had_target {
        fs::rename(target_dir, &backup).map_err(|e| e.to_string())?;
    }
    let res = (|| -> Result<(), String> {
        fs::rename(staged_dir, target_dir).map_err(|e| e.to_string())?;
        if let Some(vf) = verify_fn {
            vf(target_dir)?;
        }
        Ok(())
    })();
    if let Err(err) = res {
        if target_dir.exists() && !target_dir.is_symlink() {
            let _ = fs::rename(target_dir, &failed_staging);
            let _ = cleanup_owned_staging_dir(&failed_staging);
        }
        if had_target && backup.exists() {
            let _ = fs::rename(&backup, target_dir);
        }
        return Err(err);
    }
    if had_target && backup.exists() {
        let _ = cleanup_owned_staging_dir(&backup);
    }
    Ok(())
}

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

/// Snapshot of open file descriptors and working directories across /proc for O(log N) dry-run checks.
pub struct OpenHandlesSnapshot {
    entries: Vec<(String, u32)>, // sorted by path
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

        // Sequential /proc walk (~2ms) so calling capture() inside OnceLock::get_or_init
        // from Rayon par_iter() workers can NEVER deadlock the global Rayon thread pool!
        let mut entries: Vec<(String, u32)> = pids
            .iter()
            .flat_map(|(pid, entry)| {
                let mut local = Vec::new();
                if let Ok(cwd) = fs::read_link(entry.join("cwd")) {
                    local.push((cwd.to_string_lossy().into_owned(), *pid));
                }
                if let Ok(fds) = fs::read_dir(entry.join("fd")) {
                    for fd in fds.flatten() {
                        if let Ok(dest) = fs::read_link(fd.path()) {
                            let s = dest.to_string_lossy();
                            if s.starts_with('/') {
                                local.push((s.into_owned(), *pid));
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

    pub fn find_pids_in(&self, target_real: &str) -> Vec<u32> {
        let trimmed = target_real.trim_end_matches('/');
        let prefix = format!("{trimmed}/");
        let idx = self.entries.partition_point(|(p, _)| p.as_str() < trimmed);
        let mut pids = Vec::new();
        for (p, pid) in &self.entries[idx..] {
            if p == trimmed || p.starts_with(&prefix) {
                if !pids.contains(pid) {
                    pids.push(*pid);
                    if pids.len() >= 5 {
                        break;
                    }
                }
            } else if p.as_str() > prefix.as_str() {
                // Since '/' (47) is smaller than most filename chars, continue slightly if needed
                // Actually paths starting with `trimmed` + char < '/' could sit between `trimmed` and `prefix`,
                // so break only once `!p.starts_with(trimmed)`.
                if !p.starts_with(trimmed) {
                    break;
                }
            }
        }
        pids
    }
}

pub fn find_open_handles_live(target: &Path) -> Vec<u32> {
    let Ok(real) = fs::canonicalize(target) else {
        return Vec::new();
    };
    let t_real = real.to_string_lossy();
    let trimmed = t_real.trim_end_matches('/');
    let prefix = format!("{trimmed}/");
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

    pids.par_iter()
        .filter_map(|(pid, entry)| {
            if let Ok(cwd) = fs::read_link(entry.join("cwd")) {
                let s = cwd.to_string_lossy();
                if s == trimmed || s.starts_with(&prefix) {
                    return Some(*pid);
                }
            }
            if let Ok(fds) = fs::read_dir(entry.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(dest) = fs::read_link(fd.path()) {
                        let s = dest.to_string_lossy();
                        if s == trimmed || s.starts_with(&prefix) {
                            return Some(*pid);
                        }
                    }
                }
            }
            None
        })
        .collect()
}

/// Ultra-fast (~15 µs) native statvfs disk snapshot with zero subprocess spawns (for sub-ms Frame 0 TTFF).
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

/// Enrich a DiskSnapshot with exact Btrfs allocation/usage figures.
pub fn enrich_btrfs_usage(mut snap: DiskSnapshot, env_map: &HashMap<String, String>) -> DiskSnapshot {
    let path_var = env_map.get("PATH").map(|s| s.as_str()).unwrap_or("");
    if which_in_path("btrfs", path_var).is_some() {
        let p = run_cmd(
            &["btrfs", "filesystem", "usage", "-b", "/"],
            15.0,
            Some(env_map),
            None,
            None,
            None,
            1.0,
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

pub fn snapshot_disk(env_map: &HashMap<String, String>) -> DiskSnapshot {
    enrich_btrfs_usage(snapshot_disk_instant(), env_map)
}

fn parse_first_u64(s: &str) -> Option<u64> {
    s.split_whitespace().next()?.parse::<u64>().ok()
}

pub fn rpm_ver_cmp(
    installed: &str,
    candidate: &str,
    _env_map: &HashMap<String, String>,
) -> std::cmp::Ordering {
    // Returns Ordering::Greater iff candidate > installed (matches existing callers & rpmdev-vercmp)
    crate::model::rpmvercmp_evr(candidate, installed)
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&sp)?;
            symlink(&link_target, &dp)?;
        } else if meta.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp)?;
            let _ = fs::set_permissions(&dp, meta.permissions());
        }
    }
    Ok(())
}
