//! Hardened, low-latency Unix domain socket IPC server (`/run/ai-control/daemon.sock`).
//!
//! Organized into focused submodules:
//! - `mod.rs`: `SocketServer`, exclusive `0o600` `O_NOFOLLOW` `flock(2)`, accept/idle reactor
//! - `auth`: TOCTOU-free socket bind, thread-safe `getgrnam_r`, `SO_PEERCRED` peer authorization
//! - `worker`: strict newline framing, bounded 8-worker pool, multiplexed `SubscriberHub`

mod auth;
mod worker;

#[cfg(test)]
pub(crate) use self::auth::{is_peer_authorized, resolve_group_gid};

use self::auth::{authorize_peer_stream, bind_socket_without_toctou};
use self::worker::{SubscriberHubHandle, run_subscriber_hub, worker_loop};
use crate::engine::ControlEngine;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_CLIENTS: usize = 64;
pub const MAX_SUBSCRIBERS: usize = 16;
const WORKER_POOL_SIZE: usize = 8;
const WORKER_STACK_BYTES: usize = 256 * 1024;
pub(super) const MAX_LINE_BYTES: usize = 64 * 1024;
pub(super) const MAX_CONSECUTIVE_EMPTY_LINES: u8 = 4;
const DEFAULT_FRAME_READ_DEADLINE: Duration = Duration::from_secs(5);
pub(super) const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_millis(1500);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(1500);
const IDLE_CONN_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const WORKER_KEEPALIVE_SPIN: Duration = Duration::from_millis(2);
const GLOBAL_MUTATION_BURST: f64 = 24.0;
const GLOBAL_MUTATION_REFILL_PER_SEC: f64 = 8.0;

pub(super) struct MutationLimiter {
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

    pub(super) fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens =
            (self.tokens + elapsed * GLOBAL_MUTATION_REFILL_PER_SEC).min(GLOBAL_MUTATION_BURST);
        self.last_refill = now;
        if self.tokens < 1.0 {
            false
        } else {
            self.tokens -= 1.0;
            true
        }
    }
}

pub(super) struct ClientPermit {
    active_clients: Arc<AtomicUsize>,
}

impl Drop for ClientPermit {
    fn drop(&mut self) {
        self.active_clients.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire_client_permit(counter: &Arc<AtomicUsize>) -> Option<ClientPermit> {
    let mut cur = counter.load(Ordering::SeqCst);
    loop {
        if cur >= MAX_CLIENTS {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                return Some(ClientPermit {
                    active_clients: Arc::clone(counter),
                });
            }
            Err(actual) => cur = actual,
        }
    }
}

pub(super) struct ClientConn {
    pub stream: UnixStream,
    pub read_buf: Vec<u8>,
    pub empty_lines: u8,
    pub last_activity: Instant,
    pub permit: ClientPermit,
}

pub(super) struct WorkerPoolState {
    pub queue: VecDeque<ClientConn>,
    pub stopped: bool,
}

pub struct SocketServer {
    socket_path: PathBuf,
    _lock_file: File,
    listener: UnixListener,
    wake_read: RawFd,
    wake_write: RawFd,
    allowed_gid: Option<libc::gid_t>,
    server_euid: libc::uid_t,
    frame_read_deadline: Duration,
    active_clients: Arc<AtomicUsize>,
    mutation_limiter: Arc<Mutex<MutationLimiter>>,
    #[cfg(test)]
    spawned_threads: AtomicUsize,
    #[cfg(test)]
    hub_poll_wakeups: Arc<AtomicUsize>,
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

        let allowed_gid = match group_name {
            Some(g) if !g.is_empty() => Some(auth::resolve_group_gid(g)?),
            _ => None,
        };
        // SAFETY: `geteuid` has no preconditions.
        let server_euid = unsafe { libc::geteuid() };

        // Hold an exclusive non-blocking advisory lock (mode 0600, O_NOFOLLOW) before unlinking
        // any stale socket so non-root users can neither flock-DoS nor symlink-hijack the lock.
        let lock_path = PathBuf::from(format!("{}.lock", socket_path.display()));
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|e| format!("open lock {} failed: {e}", lock_path.display()))?;
        // SAFETY: `lock_file` is a valid owned file descriptor.
        unsafe {
            let _ = libc::fchmod(lock_file.as_raw_fd(), 0o600);
        }
        // SAFETY: `lock_file` is an open file descriptor owned by this process.
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "another ai-controld instance already holds {} ({err})",
                lock_path.display()
            ));
        }

        // Remove stale socket or dangling symlink safely WITHOUT following symlinks (`AC-SEC-2`).
        match fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if meta.is_dir() {
                    return Err(format!(
                        "socket path {} is a directory",
                        socket_path.display()
                    ));
                }
                fs::remove_file(&socket_path).map_err(|e| {
                    format!("remove stale socket {} failed: {e}", socket_path.display())
                })?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "stat socket path {} failed: {e}",
                    socket_path.display()
                ));
            }
        }

        let listener = bind_socket_without_toctou(&socket_path, allowed_gid)?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking failed: {e}"))?;

        let (wake_read, wake_write) = make_nonblocking_pipe()?;

        Ok(Self {
            socket_path,
            _lock_file: lock_file,
            listener,
            wake_read,
            wake_write,
            allowed_gid,
            server_euid,
            frame_read_deadline: DEFAULT_FRAME_READ_DEADLINE,
            active_clients: Arc::new(AtomicUsize::new(0)),
            mutation_limiter: Arc::new(Mutex::new(MutationLimiter::new())),
            #[cfg(test)]
            spawned_threads: AtomicUsize::new(0),
            #[cfg(test)]
            hub_poll_wakeups: Arc::new(AtomicUsize::new(0)),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_frame_deadline_for_test(&mut self, d: Duration) {
        self.frame_read_deadline = d;
    }

    #[cfg(test)]
    pub(crate) fn spawned_threads_for_test(&self) -> usize {
        self.spawned_threads.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn hub_wakeups_for_test(&self) -> usize {
        self.hub_poll_wakeups.load(Ordering::SeqCst)
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_write
    }

    pub fn run(&self, engine: Arc<ControlEngine>) -> Result<(), String> {
        let (requeue_read, requeue_write) = make_nonblocking_pipe()?;
        let (sub_wake_read, sub_wake_write) = make_nonblocking_pipe()?;

        let returned_idle: Arc<Mutex<Vec<ClientConn>>> = Arc::new(Mutex::new(Vec::new()));
        let pool_state = Arc::new((
            Mutex::new(WorkerPoolState {
                queue: VecDeque::with_capacity(MAX_CLIENTS),
                stopped: false,
            }),
            Condvar::new(),
        ));

        let sub_hub = Arc::new(SubscriberHubHandle {
            incoming: Arc::new(Mutex::new(Vec::new())),
            wake_write: sub_wake_write,
            stop: Arc::new(AtomicBool::new(false)),
        });

        engine.register_publish_wake_fd(sub_wake_write);

        let hub_engine = Arc::clone(&engine);
        let hub_incoming = Arc::clone(&sub_hub.incoming);
        let hub_stop = Arc::clone(&sub_hub.stop);
        #[cfg(test)]
        let hub_wakeups = Arc::clone(&self.hub_poll_wakeups);
        let hub_thread = thread::Builder::new()
            .name("ac-sub-hub".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                run_subscriber_hub(
                    hub_engine,
                    hub_incoming,
                    sub_wake_read,
                    hub_stop,
                    #[cfg(test)]
                    hub_wakeups,
                );
            })
            .map_err(|e| format!("spawn subscriber hub failed: {e}"))?;
        #[cfg(test)]
        self.spawned_threads.fetch_add(1, Ordering::SeqCst);

        let mut workers = Vec::with_capacity(WORKER_POOL_SIZE);
        for idx in 0..WORKER_POOL_SIZE {
            let ps = Arc::clone(&pool_state);
            let eng = Arc::clone(&engine);
            let lim = Arc::clone(&self.mutation_limiter);
            let hub = Arc::clone(&sub_hub);
            let ret_idle = Arc::clone(&returned_idle);
            let frame_deadline = self.frame_read_deadline;
            let w = thread::Builder::new()
                .name(format!("ac-ipc-w{idx}"))
                .stack_size(WORKER_STACK_BYTES)
                .spawn(move || {
                    worker_loop(ps, eng, lim, hub, ret_idle, requeue_write, frame_deadline);
                })
                .map_err(|e| format!("spawn ipc worker {idx} failed: {e}"))?;
            #[cfg(test)]
            self.spawned_threads.fetch_add(1, Ordering::SeqCst);
            workers.push(w);
        }

        let run_res = self.accept_reactor_loop(&engine, &pool_state, &returned_idle, requeue_read);

        engine.register_publish_wake_fd(-1);
        {
            let (lock, cv) = &*pool_state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            st.queue.clear();
            cv.notify_all();
        }
        sub_hub.stop_hub();

        for w in workers {
            let _ = w.join();
        }
        let _ = hub_thread.join();

        // SAFETY: Valid pipe fds created by `make_nonblocking_pipe` in this function.
        unsafe {
            libc::close(requeue_read);
            libc::close(requeue_write);
            libc::close(sub_wake_read);
            libc::close(sub_wake_write);
        }

        run_res
    }

    fn accept_reactor_loop(
        &self,
        engine: &Arc<ControlEngine>,
        pool_state: &Arc<(Mutex<WorkerPoolState>, Condvar)>,
        returned_idle: &Arc<Mutex<Vec<ClientConn>>>,
        requeue_read: RawFd,
    ) -> Result<(), String> {
        let lfd = self.listener.as_raw_fd();
        let mut idle_conns: Vec<ClientConn> = Vec::with_capacity(MAX_CLIENTS);
        let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(3 + MAX_CLIENTS);

        while !engine.is_stopped() {
            {
                let mut ret = returned_idle.lock().unwrap_or_else(|e| e.into_inner());
                idle_conns.append(&mut *ret);
            }

            let now = Instant::now();
            idle_conns.retain(|c| now.duration_since(c.last_activity) < IDLE_CONN_TIMEOUT);

            pollfds.clear();
            pollfds.push(libc::pollfd {
                fd: lfd,
                events: libc::POLLIN,
                revents: 0,
            });
            pollfds.push(libc::pollfd {
                fd: self.wake_read,
                events: libc::POLLIN,
                revents: 0,
            });
            pollfds.push(libc::pollfd {
                fd: requeue_read,
                events: libc::POLLIN,
                revents: 0,
            });
            for c in &idle_conns {
                pollfds.push(libc::pollfd {
                    fd: c.stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            // SAFETY: `pollfds` is a valid slice of `pollfd` structs.
            let rc =
                unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 250) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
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
            if (pollfds[2].revents & libc::POLLIN) != 0 {
                drain_pipe(requeue_read);
            }

            let mut idx = 0usize;
            while idx < idle_conns.len() {
                let rev = pollfds[3 + idx].revents;
                if rev != 0 {
                    let conn = idle_conns.swap_remove(idx);
                    pollfds.swap_remove(3 + idx);
                    if (rev & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                        continue;
                    }
                    enqueue_for_worker(pool_state, conn);
                } else {
                    idx += 1;
                }
            }

            if (pollfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((mut stream, _)) => {
                            let Some(permit) = try_acquire_client_permit(&self.active_clients)
                            else {
                                reject_nonblocking(
                                    &mut stream,
                                    b"{\"ok\":false,\"error\":\"too many concurrent clients\"}\n",
                                );
                                continue;
                            };

                            if !authorize_peer_stream(&stream, self.server_euid, self.allowed_gid) {
                                reject_nonblocking(
                                    &mut stream,
                                    b"{\"ok\":false,\"error\":\"unauthorized peer credentials\"}\n",
                                );
                                drop(permit);
                                continue;
                            }

                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));

                            let conn = ClientConn {
                                stream,
                                read_buf: Vec::with_capacity(512),
                                empty_lines: 0,
                                last_activity: Instant::now(),
                                permit,
                            };

                            if fd_has_readable_data(conn.stream.as_raw_fd()) {
                                enqueue_for_worker(pool_state, conn);
                            } else {
                                idle_conns.push(conn);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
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

fn make_nonblocking_pipe() -> Result<(RawFd, RawFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
    }
    Ok((fds[0], fds[1]))
}

pub(super) fn wake_pipe(fd: RawFd) {
    let b: u8 = 1;
    // SAFETY: Non-blocking pipe fd; EAGAIN is benign.
    unsafe {
        let _ = libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
    }
}

pub(super) fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: Non-blocking pipe read into valid stack buffer.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn fd_has_readable_data(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Single valid `pollfd` with 0ms non-blocking timeout.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0
}

fn reject_nonblocking(stream: &mut UnixStream, msg: &[u8]) {
    let _ = stream.set_nonblocking(true);
    let _ = stream.write(msg);
}

fn enqueue_for_worker(pool_state: &Arc<(Mutex<WorkerPoolState>, Condvar)>, conn: ClientConn) {
    let (lock, cv) = &**pool_state;
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !st.stopped {
        st.queue.push_back(conn);
        cv.notify_one();
    }
}

pub(super) fn worker_queue_is_empty(pool_state: &Arc<(Mutex<WorkerPoolState>, Condvar)>) -> bool {
    let (lock, _) = &**pool_state;
    lock.lock()
        .unwrap_or_else(|e| e.into_inner())
        .queue
        .is_empty()
}
