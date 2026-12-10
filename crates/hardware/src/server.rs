//! Ultra-low-latency Unix domain socket IPC server (`/run/ai-control/daemon.sock`).
//!
//! Uses a reusable per-client JSON byte buffer (`Vec<u8>`) to eliminate
//! per-frame serialization allocations and a self-pipe `poll(2)` loop for <10 ms
//! SIGTERM shutdown.

use crate::engine::ControlEngine;
use crate::protocol::{Request, SimpleReply};
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub struct SocketServer {
    socket_path: PathBuf,
    listener: UnixListener,
    wake_read: RawFd,
    wake_write: RawFd,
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
        if socket_path.exists() {
            let _ = fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| format!("bind {} failed: {e}", socket_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking failed: {e}"))?;

        set_socket_permissions(&socket_path, group_name);

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err("pipe2 failed".into());
        }

        Ok(Self {
            socket_path,
            listener,
            wake_read: fds[0],
            wake_write: fds[1],
        })
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_write
    }

    pub fn run(&self, engine: Arc<ControlEngine>) {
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
                break;
            }
            if engine.is_stopped() || (pollfds[1].revents & libc::POLLIN) != 0 {
                break;
            }
            if (pollfds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((stream, _)) => {
                            let eng = Arc::clone(&engine);
                            let _ = thread::Builder::new()
                                .name("ac-client".into())
                                .spawn(move || handle_client(stream, eng));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        // SAFETY: Valid pipe fds owned exclusively by `SocketServer`.
        unsafe {
            libc::close(self.wake_read);
            libc::close(self.wake_write);
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn set_socket_permissions(path: &Path, group_name: Option<&str>) {
    if let Some(group) = group_name
        && let Ok(c_group) = CString::new(group)
        && let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes())
    {
        // SAFETY: `c_group` and `c_path` are valid NUL-terminated C strings.
        unsafe {
            let gr = libc::getgrnam(c_group.as_ptr());
            if !gr.is_null() {
                let gid = (*gr).gr_gid;
                let _ = libc::chown(c_path.as_ptr(), libc::uid_t::MAX, gid);
            }
        }
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o660));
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
    stream.write_all(buf).is_ok() && stream.flush().is_ok()
}

fn handle_client(mut stream: UnixStream, engine: Arc<ControlEngine>) {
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
        match reader.read_line(&mut line) {
            Ok(0) => return,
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
                if !write_json_line_buf(
                    &mut stream,
                    &mut out_buf,
                    &SimpleReply {
                        ok: true,
                        pong: Some(true),
                        error: None,
                    },
                ) {
                    return;
                }
            }
            Request::Subscribe { interval_ms } => {
                let interval = Duration::from_millis(interval_ms.unwrap_or(500).clamp(250, 5000));
                engine.add_subscriber();
                struct SubGuard<'a>(&'a ControlEngine);
                impl Drop for SubGuard<'_> {
                    fn drop(&mut self) {
                        self.0.remove_subscriber();
                    }
                }
                let _guard = SubGuard(&engine);

                let (mut ver, snap) = engine.current_snapshot();
                if !write_json_line_buf(&mut stream, &mut out_buf, &snap) {
                    return;
                }
                while !engine.is_stopped() {
                    let (next_ver, next_snap) = engine.wait_for_update(ver, interval);
                    if engine.is_stopped() {
                        return;
                    }
                    ver = next_ver;
                    if !write_json_line_buf(&mut stream, &mut out_buf, &next_snap) {
                        return;
                    }
                }
                return;
            }
            other => {
                let snap = engine.handle_request(other);
                if !write_json_line_buf(&mut stream, &mut out_buf, &snap) {
                    return;
                }
            }
        }
    }
}
