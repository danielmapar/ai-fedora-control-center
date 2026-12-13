use crate::sys::cancel::{CancelToken, ConcurrencyBudget};
use crate::sys::console::Console;
use crate::sys::redact::{redact_argv, redact_secrets};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Cap captured stdout/stderr per subprocess to 4 MiB (2 MiB head + 2 MiB tail) to prevent OOM.
pub const MAX_CMD_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const HEAD_CAPTURE_BYTES: usize = MAX_CMD_CAPTURE_BYTES / 2;
const TAIL_CAPTURE_BYTES: usize = MAX_CMD_CAPTURE_BYTES / 2;

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Bounded head+tail byte accumulator so noisy subprocesses cannot exhaust memory.
struct BoundedCapture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    truncated: usize,
    head_cap: usize,
    tail_cap: usize,
}

impl BoundedCapture {
    fn new(head_cap: usize, tail_cap: usize) -> Self {
        Self {
            head: Vec::with_capacity(head_cap.min(4096)),
            tail: VecDeque::new(),
            truncated: 0,
            head_cap,
            tail_cap,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let mut slice = data;
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(slice.len());
            self.head.extend_from_slice(&slice[..take]);
            slice = &slice[take..];
        }
        if slice.is_empty() {
            return;
        }
        if self.tail_cap == 0 {
            self.truncated = self.truncated.saturating_add(slice.len());
            return;
        }
        if slice.len() >= self.tail_cap {
            self.truncated = self
                .truncated
                .saturating_add(self.tail.len())
                .saturating_add(slice.len() - self.tail_cap);
            self.tail.clear();
            self.tail.extend(&slice[slice.len() - self.tail_cap..]);
            return;
        }
        let excess = (self.tail.len() + slice.len()).saturating_sub(self.tail_cap);
        if excess > 0 {
            self.tail.drain(..excess);
            self.truncated = self.truncated.saturating_add(excess);
        }
        self.tail.extend(slice);
    }

    fn into_string(mut self) -> (String, bool) {
        if self.truncated == 0 {
            if !self.tail.is_empty() {
                let (a, b) = self.tail.as_slices();
                self.head.extend_from_slice(a);
                self.head.extend_from_slice(b);
            }
            let s = String::from_utf8(self.head)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            return (s, false);
        }
        let marker = format!(
            "\n...[output truncated: {} byte(s) omitted]...\n",
            self.truncated
        );
        self.head.extend_from_slice(marker.as_bytes());
        let (a, b) = self.tail.as_slices();
        self.head.extend_from_slice(a);
        self.head.extend_from_slice(b);
        let s = String::from_utf8(self.head)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        (s, true)
    }
}

/// Send cooperative `SIGTERM` to a child process group using safe `rustix` (R18-04).
pub(crate) fn send_pgid_term(raw_pid: u32) {
    if let Some(pgid) = Pid::from_raw(raw_pid as i32) {
        let _ = kill_process_group(pgid, Signal::TERM);
    }
}

/// Kill an entire child process group (`SIGTERM` -> up to 200ms -> `SIGKILL`) and wait
/// until BOTH the leader is reaped AND zero descendants remain alive in `pgid`.
pub(crate) fn kill_child_group(child: &mut Child) {
    let raw_pid = child.id() as i32;
    let mut leader_reaped = false;
    if let Some(pgid) = Pid::from_raw(raw_pid) {
        let _ = kill_process_group(pgid, Signal::TERM);
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if !leader_reaped && matches!(child.try_wait(), Ok(Some(_))) {
                leader_reaped = true;
            }
            if leader_reaped && test_kill_process_group(pgid).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(12));
        }
        let _ = kill_process_group(pgid, Signal::KILL);
        if !leader_reaped {
            let _ = child.kill();
            let _ = child.wait();
        }
        let kill_wait = Instant::now() + Duration::from_millis(150);
        while Instant::now() < kill_wait {
            if test_kill_process_group(pgid).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        return;
    }
    let _ = child.kill();
    let _ = child.wait();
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
    run_cmd_cancelable(
        argv,
        timeout_s,
        env_map,
        cwd,
        stdin_text,
        console,
        timeout_scale,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_cmd_cancelable(
    argv: &[&str],
    timeout_s: f64,
    env_map: Option<&HashMap<String, String>>,
    cwd: Option<&Path>,
    stdin_text: Option<&str>,
    console: Option<&Console>,
    timeout_scale: f64,
    cancel: Option<&CancelToken>,
) -> CmdOutput {
    run_cmd_budgeted(
        argv,
        timeout_s,
        env_map,
        cwd,
        stdin_text,
        console,
        timeout_scale,
        cancel,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_cmd_budgeted(
    argv: &[&str],
    timeout_s: f64,
    env_map: Option<&HashMap<String, String>>,
    cwd: Option<&Path>,
    stdin_text: Option<&str>,
    console: Option<&Console>,
    timeout_scale: f64,
    cancel: Option<&CancelToken>,
    budget: Option<&ConcurrencyBudget>,
) -> CmdOutput {
    if argv.is_empty() {
        return CmdOutput {
            code: -1,
            stdout: String::new(),
            stderr: "empty argv".to_string(),
            truncated: false,
        };
    }
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return CmdOutput {
            code: 130,
            stdout: String::new(),
            stderr: "cancelled".to_string(),
            truncated: false,
        };
    }
    let _budget_permit = match budget {
        Some(b) => match b.acquire(cancel) {
            Some(p) => Some(p),
            None => {
                return CmdOutput {
                    code: 130,
                    stdout: String::new(),
                    stderr: "cancelled".to_string(),
                    truncated: false,
                };
            }
        },
        None => None,
    };
    let eff = Duration::from_secs_f64((timeout_s * timeout_scale).max(1.0));
    let safe_argv_log = redact_argv(argv);
    if let Some(c) = console {
        c.debug(&format!("$ {safe_argv_log}"));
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

    let mut child = {
        let mut attempt = 0u8;
        loop {
            match cmd.spawn() {
                Ok(ch) => break ch,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 5 => {
                    attempt += 1;
                    thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
                }
                Err(e) => {
                    return CmdOutput {
                        code: 127,
                        stdout: String::new(),
                        stderr: format!("spawn {} failed: {e}", argv[0]),
                        truncated: false,
                    };
                }
            }
        }
    };
    let _pgid_guard = cancel.map(|c| c.register_pgid(child.id() as i32));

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

    let mut out_buf = BoundedCapture::new(HEAD_CAPTURE_BYTES, TAIL_CAPTURE_BYTES);
    let mut err_buf = BoundedCapture::new(HEAD_CAPTURE_BYTES, TAIL_CAPTURE_BYTES);
    let mut scratch = [0u8; 16384];
    let start = Instant::now();
    let mut timed_out = false;
    let mut was_cancelled = false;

    while out_pipe.is_some() || err_pipe.is_some() {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            was_cancelled = true;
            kill_child_group(&mut child);
            break;
        }
        let elapsed = start.elapsed();
        if elapsed >= eff {
            timed_out = true;
            kill_child_group(&mut child);
            break;
        }
        let mut rem = eff.saturating_sub(elapsed);
        if cancel.is_some() {
            rem = rem.min(Duration::from_millis(50));
        }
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
                if cancel.is_some_and(|c| c.is_cancelled()) {
                    was_cancelled = true;
                    kill_child_group(&mut child);
                    break;
                }
                if start.elapsed() >= eff {
                    timed_out = true;
                    kill_child_group(&mut child);
                    break;
                }
            }
            Ok(_) => {
                let mut drain = |r: &mut dyn Read, buf: &mut BoundedCapture| -> bool {
                    loop {
                        match r.read(&mut scratch) {
                            Ok(0) => return true,
                            Ok(n) => buf.push(&scratch[..n]),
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

    let code = if was_cancelled {
        let _ = child.wait();
        130
    } else if timed_out {
        let _ = child.wait();
        124
    } else {
        let mut poll_us = 100u64;
        loop {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                was_cancelled = true;
                kill_child_group(&mut child);
                break 130;
            }
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) => {
                    if start.elapsed() >= eff {
                        timed_out = true;
                        kill_child_group(&mut child);
                        break 124;
                    }
                    thread::sleep(Duration::from_micros(poll_us));
                    poll_us = (poll_us * 2).min(2_000);
                }
                Err(_) => {
                    kill_child_group(&mut child);
                    break -1;
                }
            }
        }
    };

    let (stdout, stdout_truncated) = out_buf.into_string();
    let (mut stderr, stderr_truncated) = err_buf.into_string();
    let truncated = stdout_truncated || stderr_truncated;
    if was_cancelled && stderr.is_empty() {
        stderr = "Command cancelled".to_string();
    } else if timed_out && stderr.is_empty() {
        stderr = format!("Command timed out after {:.0}s", eff.as_secs_f64());
    }
    if let Some(c) = console {
        c.log_only(&format!("CMD rc={code}: {safe_argv_log}"));
        if code != 0 && !stderr.is_empty() {
            let snip: String = redact_secrets(&stderr).chars().take(1000).collect();
            c.log_only(&format!("STDERR: {snip}"));
        }
    }
    CmdOutput {
        code,
        stdout,
        stderr,
        truncated,
    }
}

/// True bounded OS-thread worker pool that strictly enforces `max_workers` and stops
/// scheduling new items as soon as `cancel` is triggered.
pub fn run_bounded_pool<T, R, F>(
    items: Vec<T>,
    max_workers: usize,
    cancel: Option<&CancelToken>,
    f: F,
) -> Vec<R>
where
    T: Send + Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let n_workers = max_workers.max(1).min(items.len());
    if n_workers == 1 {
        let mut out = Vec::with_capacity(items.len());
        for item in &items {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                break;
            }
            out.push(f(item));
        }
        return out;
    }

    let next_idx = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    let items_ref = &items;
    let f_ref = &f;
    let idx_ref = &next_idx;
    let res_ref = &results;

    thread::scope(|s| {
        for _ in 0..n_workers {
            s.spawn(move || {
                loop {
                    if cancel.is_some_and(|c| c.is_cancelled()) {
                        break;
                    }
                    let i = idx_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= items_ref.len() {
                        break;
                    }
                    let r = f_ref(&items_ref[i]);
                    res_ref
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((i, r));
                }
            });
        }
    });

    let mut pairs = results.into_inner().unwrap_or_default();
    pairs.sort_by_key(|(i, _)| *i);
    pairs.into_iter().map(|(_, r)| r).collect()
}

/// Run two blocking I/O or subprocess closures concurrently on dedicated OS threads.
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
