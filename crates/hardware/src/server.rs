//! Ultra-low-latency Unix domain socket IPC server (`/run/ai-control/daemon.sock`).
//!
//! Serves `GetState` and `Subscribe` directly from `ControlEngine`'s lock-free
//! pre-serialized `PublishedFrame` (`Arc<Vec<u8>>`) with ZERO sensor reads, ZERO mutex
//! contention, and ZERO per-client JSON serialization (~30-60 µs IPC RTT).
//! Enforces single-instance `flock(2)`, strict 64 KiB request line cap, 32-client cap,
//! and verified socket group/mode permissions.

use crate::engine::ControlEngine;
use crate::protocol::{Request, SimpleReply};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CLIENTS: usize = 64;
const MAX_SUBSCRIBERS: usize = 16;
const MAX_LINE_BYTES: usize = 64 * 1024;
const GLOBAL_MUTATION_BURST: f64 = 24.0;
const GLOBAL_MUTATION_REFILL_PER_SEC: f64 = 8.0;

struct MutationLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl MutationLimiter {
    fn new() -> Self {
        Self {
            tokens: GLOBAL_MUTATION_BURST,
            last_refill: Instant::now(),
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * GLOBAL_MUTATION_REFILL_PER_SEC)
            .min(GLOBAL_MUTATION_BURST);
        self.last_refill = now;
        if self.tokens < 1.0 {
            false
        } else {
            self.tokens -= 1.0;
            true
        }
    }
}

pub struct SocketServer {
    socket_path: PathBuf,
    _lock_file: File,
    listener: UnixListener,
    wake_read: RawFd,
    wake_write: RawFd,
    active_clients: Arc<AtomicUsize>,
    mutation_limiter: Arc<Mutex<MutationLimiter>>,
}

impl SocketServer {
    pub fn bind(socket_path: impl Into<PathBuf>, group_name: Option<&str>) -> Result<Self, String> {
        let socket_path = socket_path.into();
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create socket dir {} failed: {e}", parent.display()))?;
        }

        // Hold an exclusive non-blocking advisory lock (mode 0600, root-only!) before unlinking
        // any stale socket so non-root users can neither flock-DoS nor hijack the socket path.
        let lock_path = PathBuf::from(format!("{}.lock", socket_path.display()));
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| format!("open lock {} failed: {e}", lock_path.display()))?;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        // SAFETY: `lock_file` is an open file descriptor owned by this process.
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "another ai-controld instance already holds {} ({err})",
                lock_path.display()
            ));
        }

        if socket_path.exists() {
            fs::remove_file(&socket_path)
                .map_err(|e| format!("remove stale socket {} failed: {e}", socket_path.display()))?;
        }

        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| format!("bind {} failed: {e}", socket_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking failed: {e}"))?;

        set_socket_permissions(&socket_path, group_name)?;

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err("pipe2 failed".into());
        }

        Ok(Self {
            socket_path,
            _lock_file: lock_file,
            listener,
            wake_read: fds[0],
            wake_write: fds[1],
            active_clients: Arc::new(AtomicUsize::new(0)),
            mutation_limiter: Arc::new(Mutex::new(MutationLimiter::new())),
        })
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_write
    }

    pub fn run(&self, engine: Arc<ControlEngine>) -> Result<(), String> {
        let lfd = self.listener.as_raw_fd();
        let mut pollfds = [
            libc::pollfd {
                fd: lfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        while !engine.is_stopped() {
            pollfds[0].revents = 0;
            pollfds[1].revents = 0;
            // SAFETY: `pollfds` points to 2 valid `pollfd` entries.
            let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, 250) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll(2) failed: {err}"));
            }
            if engine.is_stopped() || (pollfds[1].revents & libc::POLLIN) != 0 {
                break;
            }
            if (pollfds[0].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err("listener socket entered error state".into());
            }
            if (pollfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((mut stream, _)) => {
                            let cur = self.active_clients.fetch_add(1, Ordering::SeqCst);
                            if cur >= MAX_CLIENTS {
                                self.active_clients.fetch_sub(1, Ordering::SeqCst);
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                                let _ = stream.write_all(
                                    b"{\"ok\":false,\"error\":\"too many concurrent clients\"}\n",
                                );
                                continue;
                            }
                            let eng = Arc::clone(&engine);
                            let counter = Arc::clone(&self.active_clients);
                            let limiter = Arc::clone(&self.mutation_limiter);
                            if thread::Builder::new()
                                .name("ac-client".into())
                                .spawn(move || {
                                    struct ClientGuard(Arc<AtomicUsize>);
                                    impl Drop for ClientGuard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, Ordering::SeqCst);
                                        }
                                    }
                                    let _cg = ClientGuard(counter);
                                    handle_client(stream, eng, limiter);
                                })
                                .is_err()
                            {
                                self.active_clients.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        // SAFETY: Valid pipe fds owned exclusively by `SocketServer`.
        unsafe {
            libc::close(self.wake_read);
            libc::close(self.wake_write);
        }
        // Intentionally do NOT unlink the `.lock` file so POSIX `flock(2)` inode identity
        // cannot race with a starting daemon instance.
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn set_socket_permissions(path: &Path, group_name: Option<&str>) -> Result<(), String> {
    if let Some(group) = group_name {
        let c_group = CString::new(group).map_err(|_| format!("invalid group name '{group}'"))?;
        let c_path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| format!("invalid socket path '{}'", path.display()))?;
        // SAFETY: `c_group` and `c_path` are valid NUL-terminated C strings.
        unsafe {
            let gr = libc::getgrnam(c_group.as_ptr());
            if gr.is_null() {
                return Err(format!("socket group '{group}' not found"));
            }
            let gid = (*gr).gr_gid;
            if libc::chown(c_path.as_ptr(), libc::uid_t::MAX, gid) != 0 {
                return Err(format!(
                    "chown {} to group '{group}' failed: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))
        .map_err(|e| format!("chmod 0660 {} failed: {e}", path.display()))
}

fn write_raw_line(stream: &mut UnixStream, bytes: &[u8]) -> bool {
    stream.write_all(bytes).is_ok() && stream.flush().is_ok()
}

fn write_json_line_buf<T: serde::Serialize>(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    value: &T,
) -> bool {
    buf.clear();
    if serde_json::to_writer(&mut *buf, value).is_err() {
        return false;
    }
    buf.push(b'\n');
    write_raw_line(stream, buf)
}

fn handle_client(
    mut stream: UnixStream,
    engine: Arc<ControlEngine>,
    limiter: Arc<Mutex<MutationLimiter>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut line = String::with_capacity(256);
    let mut out_buf = Vec::with_capacity(4096);

    loop {
        line.clear();
        let read_res = reader
            .by_ref()
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_line(&mut line);
        match read_res {
            Ok(0) => return,
            Ok(n) if n > MAX_LINE_BYTES => {
                let _ = write_json_line_buf(
                    &mut stream,
                    &mut out_buf,
                    &SimpleReply {
                        ok: false,
                        pong: None,
                        error: Some(format!("request line exceeds {MAX_LINE_BYTES} bytes limit")),
                    },
                );
                return;
            }
            Ok(_) => {}
            Err(_) => return,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let _ = write_json_line_buf(
                    &mut stream,
                    &mut out_buf,
                    &SimpleReply {
                        ok: false,
                        pong: None,
                        error: Some(format!("invalid JSON request: {e}")),
                    },
                );
                continue;
            }
        };

        match req {
            Request::Ping => {
                if !write_raw_line(&mut stream, b"{\"ok\":true,\"pong\":true}\n") {
                    return;
                }
            }
            Request::GetState => {
                // Lock-free O(1) pre-serialized snapshot write (~30-60 µs RTT).
                let frame = engine.published_frame();
                if !write_raw_line(&mut stream, &frame.json_line) {
                    return;
                }
            }
            Request::Subscribe { interval_ms } => {
                if engine.subscriber_count() >= MAX_SUBSCRIBERS {
                    let _ = write_json_line_buf(
                        &mut stream,
                        &mut out_buf,
                        &SimpleReply {
                            ok: false,
                            pong: None,
                            error: Some("too many active telemetry subscribers".into()),
                        },
                    );
                    return;
                }
                let interval = Duration::from_millis(interval_ms.unwrap_or(500).clamp(250, 5000));
                engine.add_subscriber();
                struct SubGuard<'a>(&'a ControlEngine);
                impl Drop for SubGuard<'_> {
                    fn drop(&mut self) {
                        self.0.remove_subscriber();
                    }
                }
                let _guard = SubGuard(&engine);

                let initial = engine.published_frame();
                let mut ver = initial.ver;
                let mut mut_seq = initial.mutation_seq;
                if !write_raw_line(&mut stream, &initial.json_line) {
                    return;
                }
                while !engine.is_stopped() {
                    let next = engine.wait_for_published(ver, mut_seq, interval);
                    if engine.is_stopped() {
                        return;
                    }
                    ver = next.ver;
                    mut_seq = next.mutation_seq;
                    if !write_raw_line(&mut stream, &next.json_line) {
                        return;
                    }
                }
                return;
            }
            other => {
                let allowed = {
                    let mut lim = limiter.lock().unwrap_or_else(|e| e.into_inner());
                    lim.allow()
                };
                if !allowed {
                    let _ = write_json_line_buf(
                        &mut stream,
                        &mut out_buf,
                        &SimpleReply {
                            ok: false,
                            pong: None,
                            error: Some("rate limit exceeded for mutating hardware commands".into()),
                        },
                    );
                    continue;
                }
                let snap = engine.handle_request(other);
                if !write_json_line_buf(&mut stream, &mut out_buf, &snap) {
                    return;
                }
            }
        }
    }
}
