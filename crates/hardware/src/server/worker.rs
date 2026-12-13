//! Strict newline-delimited request framing, bounded worker pool request loop,
//! and single-thread multiplexed `SubscriberHub` (`AC-SEC-6` / `AC-SEC-9` / `AC-SPD-1`).

use super::{
    ClientConn, ClientPermit, MAX_CONSECUTIVE_EMPTY_LINES, MAX_LINE_BYTES, MAX_SUBSCRIBERS,
    MutationLimiter, SUBSCRIBER_WRITE_TIMEOUT, WORKER_KEEPALIVE_SPIN, WorkerPoolState, drain_pipe,
    wake_pipe, worker_queue_is_empty,
};
use crate::engine::{ControlEngine, SubscriberPermit};
use crate::protocol::{Request, SimpleReply};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) struct NewSubscriber {
    pub stream: UnixStream,
    pub _client_permit: ClientPermit,
    pub _sub_permit: SubscriberPermit,
    pub interval: Duration,
}

struct ActiveSubscriber {
    stream: UnixStream,
    _client_permit: ClientPermit,
    _sub_permit: SubscriberPermit,
    interval: Duration,
    last_ver: u64,
    last_mut_seq: u64,
    next_due: Instant,
    pending_buf: Option<Arc<Vec<u8>>>,
    pending_off: usize,
    write_deadline: Instant,
}

pub(super) struct SubscriberHubHandle {
    pub incoming: Arc<Mutex<Vec<NewSubscriber>>>,
    pub wake_write: RawFd,
    pub stop: Arc<AtomicBool>,
}

impl SubscriberHubHandle {
    pub(super) fn register(&self, sub: NewSubscriber) {
        self.incoming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sub);
        wake_pipe(self.wake_write);
    }

    pub(super) fn stop_hub(&self) {
        self.stop.store(true, Ordering::SeqCst);
        wake_pipe(self.wake_write);
    }
}

enum FrameRead {
    Line(String),
    Eof,
    TruncatedNoNewline,
    TooLong,
    Timeout,
    Stopped,
    IoErr,
}

/// Strict newline-delimited frame reader with monotonic per-frame deadline (`AC-SEC-9`).
/// Rejects EOF-truncated JSON without `\n` and stops promptly on daemon shutdown.
fn read_framed_line(conn: &mut ClientConn, engine: &ControlEngine, deadline: Instant) -> FrameRead {
    let fd = conn.stream.as_raw_fd();
    loop {
        if let Some(nl_pos) = conn.read_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = conn.read_buf.drain(..=nl_pos).collect();
            return match String::from_utf8(line_bytes) {
                Ok(s) => FrameRead::Line(s),
                Err(_) => FrameRead::IoErr,
            };
        }
        if conn.read_buf.len() > MAX_LINE_BYTES {
            return FrameRead::TooLong;
        }
        if engine.is_stopped() {
            return FrameRead::Stopped;
        }
        let now = Instant::now();
        if now >= deadline {
            return FrameRead::Timeout;
        }
        let slice_ms = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(100))
            .as_millis()
            .max(1) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Valid single `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return FrameRead::IoErr;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return FrameRead::IoErr;
        }
        let max_more = (MAX_LINE_BYTES + 1).saturating_sub(conn.read_buf.len());
        let mut tmp = [0u8; 4096];
        let to_read = tmp.len().min(max_more.max(1));
        match conn.stream.read(&mut tmp[..to_read]) {
            Ok(0) => {
                return if conn.read_buf.is_empty() {
                    FrameRead::Eof
                } else {
                    FrameRead::TruncatedNoNewline
                };
            }
            Ok(n) => {
                conn.read_buf.extend_from_slice(&tmp[..n]);
                if conn.read_buf.len() > MAX_LINE_BYTES
                    && !conn.read_buf[..MAX_LINE_BYTES].contains(&b'\n')
                {
                    return FrameRead::TooLong;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
            Err(_) => return FrameRead::IoErr,
        }
    }
}

fn wait_briefly_for_next_request(conn: &ClientConn, max_wait: Duration) -> bool {
    if !conn.read_buf.is_empty() {
        return true;
    }
    let timeout_ms = max_wait.as_millis() as libc::c_int;
    let mut pfd = libc::pollfd {
        fd: conn.stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: Single valid `pollfd`.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0
}

fn write_raw_line(stream: &mut UnixStream, bytes: &[u8]) -> bool {
    stream.write_all(bytes).is_ok() && stream.flush().is_ok()
}

fn write_simple_err(stream: &mut UnixStream, buf: &mut Vec<u8>, msg: String) -> bool {
    buf.clear();
    let reply = SimpleReply {
        ok: false,
        pong: None,
        error: Some(msg),
    };
    if serde_json::to_writer(&mut *buf, &reply).is_err() {
        return false;
    }
    buf.push(b'\n');
    write_raw_line(stream, buf)
}

pub(super) fn worker_loop(
    pool_state: Arc<(Mutex<WorkerPoolState>, Condvar)>,
    engine: Arc<ControlEngine>,
    limiter: Arc<Mutex<MutationLimiter>>,
    sub_hub: Arc<SubscriberHubHandle>,
    returned_idle: Arc<Mutex<Vec<ClientConn>>>,
    requeue_write: RawFd,
    frame_deadline_dur: Duration,
) {
    let mut out_buf = Vec::with_capacity(512);
    loop {
        let mut conn = {
            let (lock, cv) = &*pool_state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            while st.queue.is_empty() && !st.stopped {
                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stopped {
                return;
            }
            match st.queue.pop_front() {
                Some(c) => c,
                None => continue,
            }
        };

        loop {
            let deadline = Instant::now() + frame_deadline_dur;
            let line = match read_framed_line(&mut conn, &engine, deadline) {
                FrameRead::Line(l) => l,
                FrameRead::Eof | FrameRead::Stopped | FrameRead::IoErr => break,
                FrameRead::TruncatedNoNewline => {
                    let _ = write_simple_err(
                        &mut conn.stream,
                        &mut out_buf,
                        "incomplete frame: missing newline delimiter".into(),
                    );
                    break;
                }
                FrameRead::TooLong => {
                    let _ = write_simple_err(
                        &mut conn.stream,
                        &mut out_buf,
                        format!("request line exceeds {MAX_LINE_BYTES} bytes limit"),
                    );
                    break;
                }
                FrameRead::Timeout => {
                    let _ = write_simple_err(
                        &mut conn.stream,
                        &mut out_buf,
                        "request frame read deadline exceeded".into(),
                    );
                    break;
                }
            };

            conn.last_activity = Instant::now();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                conn.empty_lines = conn.empty_lines.saturating_add(1);
                if conn.empty_lines > MAX_CONSECUTIVE_EMPTY_LINES {
                    let _ = write_simple_err(
                        &mut conn.stream,
                        &mut out_buf,
                        "too many consecutive empty lines".into(),
                    );
                    break;
                }
            } else {
                conn.empty_lines = 0;
                let req: Request = match serde_json::from_str(trimmed) {
                    Ok(r) => r,
                    Err(e) => {
                        if !write_simple_err(
                            &mut conn.stream,
                            &mut out_buf,
                            format!("invalid JSON request: {e}"),
                        ) {
                            break;
                        }
                        if wait_briefly_for_next_request(&conn, Duration::ZERO) {
                            continue;
                        }
                        returned_idle
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(conn);
                        wake_pipe(requeue_write);
                        break;
                    }
                };

                match req {
                    Request::Ping => {
                        if !write_raw_line(&mut conn.stream, b"{\"ok\":true,\"pong\":true}\n") {
                            break;
                        }
                    }
                    Request::GetState => {
                        let frame = engine.published_frame();
                        if !write_raw_line(&mut conn.stream, &frame.json_line) {
                            break;
                        }
                    }
                    Request::Subscribe { interval_ms } => {
                        let Some(sub_permit) = engine.try_acquire_subscriber(MAX_SUBSCRIBERS)
                        else {
                            let _ = write_simple_err(
                                &mut conn.stream,
                                &mut out_buf,
                                "too many active telemetry subscribers".into(),
                            );
                            break;
                        };
                        let interval =
                            Duration::from_millis(interval_ms.unwrap_or(500).clamp(250, 5000));
                        if conn.stream.set_nonblocking(true).is_ok() {
                            sub_hub.register(NewSubscriber {
                                stream: conn.stream,
                                _client_permit: conn.permit,
                                _sub_permit: sub_permit,
                                interval,
                            });
                        }
                        break;
                    }
                    other => {
                        let allowed = {
                            let mut lim = limiter.lock().unwrap_or_else(|e| e.into_inner());
                            lim.allow()
                        };
                        if !allowed {
                            if !write_simple_err(
                                &mut conn.stream,
                                &mut out_buf,
                                "rate limit exceeded for mutating hardware commands".into(),
                            ) {
                                break;
                            }
                        } else {
                            let frame = engine.handle_request_frame(other);
                            if !write_raw_line(&mut conn.stream, &frame.json_line) {
                                break;
                            }
                        }
                    }
                }
            }

            let spin = if worker_queue_is_empty(&pool_state) {
                WORKER_KEEPALIVE_SPIN
            } else {
                Duration::ZERO
            };
            if !wait_briefly_for_next_request(&conn, spin) {
                returned_idle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(conn);
                wake_pipe(requeue_write);
                break;
            }
        }
    }
}

/// Inspect a `POLLIN`-ready unidirectional telemetry subscriber socket (`R2-15`).
///
/// Any EOF (`rc == 0`), socket error, OR unexpected client-sent input (`rc > 0`) closes the
/// subscriber immediately so permits are reclaimed promptly and unread bytes can NEVER spin
/// `poll(2)`.
fn handle_subscriber_pollin(sub: &mut ActiveSubscriber) -> bool {
    let mut buf = [0u8; 64];
    // SAFETY: Non-blocking read into valid stack buffer on valid socket fd.
    let rc = unsafe {
        libc::recv(
            sub.stream.as_raw_fd(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            libc::MSG_DONTWAIT,
        )
    };
    if rc == 0 {
        return true;
    }
    if rc > 0 {
        if sub.pending_buf.is_none() {
            let _ = sub
                .stream
                .write(b"{\"ok\":false,\"error\":\"unexpected input on telemetry stream\"}\n");
        }
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.kind() != ErrorKind::WouldBlock && err.kind() != ErrorKind::Interrupted
}

fn flush_subscriber_pending(sub: &mut ActiveSubscriber, now: Instant) -> bool {
    while let Some(ref buf) = sub.pending_buf {
        if sub.pending_off >= buf.len() {
            sub.pending_buf = None;
            sub.pending_off = 0;
            return true;
        }
        match sub.stream.write(&buf[sub.pending_off..]) {
            Ok(0) => return false,
            Ok(n) => {
                sub.pending_off += n;
                if sub.pending_off >= buf.len() {
                    sub.pending_buf = None;
                    sub.pending_off = 0;
                    return true;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                return now < sub.write_deadline;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    true
}

pub(super) fn run_subscriber_hub(
    engine: Arc<ControlEngine>,
    incoming: Arc<Mutex<Vec<NewSubscriber>>>,
    wake_read: RawFd,
    stop: Arc<AtomicBool>,
    #[cfg(test)] poll_wakeups: Arc<AtomicUsize>,
) {
    let mut subs: Vec<ActiveSubscriber> = Vec::with_capacity(MAX_SUBSCRIBERS);
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(1 + MAX_SUBSCRIBERS);

    while !engine.is_stopped() && !stop.load(Ordering::SeqCst) {
        let now = Instant::now();

        {
            let mut new_subs = incoming.lock().unwrap_or_else(|e| e.into_inner());
            if !new_subs.is_empty() {
                let initial = engine.published_frame();
                for ns in new_subs.drain(..) {
                    let mut active = ActiveSubscriber {
                        stream: ns.stream,
                        _client_permit: ns._client_permit,
                        _sub_permit: ns._sub_permit,
                        interval: ns.interval,
                        last_ver: initial.ver,
                        last_mut_seq: initial.mutation_seq,
                        next_due: now + ns.interval,
                        pending_buf: Some(Arc::clone(&initial.json_line)),
                        pending_off: 0,
                        write_deadline: now + SUBSCRIBER_WRITE_TIMEOUT,
                    };
                    if flush_subscriber_pending(&mut active, now) {
                        subs.push(active);
                    }
                }
            }
        }

        let latest = engine.published_frame();
        let mut i = 0usize;
        while i < subs.len() {
            if subs[i].pending_buf.is_none()
                && (latest.mutation_seq != subs[i].last_mut_seq
                    || (now >= subs[i].next_due && latest.ver != subs[i].last_ver))
            {
                subs[i].pending_buf = Some(Arc::clone(&latest.json_line));
                subs[i].pending_off = 0;
                subs[i].write_deadline = now + SUBSCRIBER_WRITE_TIMEOUT;
                subs[i].last_ver = latest.ver;
                subs[i].last_mut_seq = latest.mutation_seq;
                subs[i].next_due = now + subs[i].interval;
            }
            if !flush_subscriber_pending(&mut subs[i], now) {
                subs.swap_remove(i);
            } else {
                i += 1;
            }
        }

        // Ignore expired `next_due` deadlines when no newer frame exists (`R2-15`): wait
        // indefinitely on `wake_read` (notified on every new snapshot, subscriber registration, or
        // daemon stop) unless a subscriber has pending write bytes or an unsent newer version.
        let mut timeout_opt: Option<libc::c_int> = None;
        for s in &subs {
            if s.pending_buf.is_some() {
                let wd_rem = s
                    .write_deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
                timeout_opt = Some(timeout_opt.map_or(wd_rem, |cur| cur.min(wd_rem)));
            } else if latest.ver != s.last_ver {
                let due_rem =
                    s.next_due
                        .saturating_duration_since(now)
                        .as_millis()
                        .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
                timeout_opt = Some(timeout_opt.map_or(due_rem, |cur| cur.min(due_rem)));
            }
        }
        let timeout_ms: libc::c_int = timeout_opt.unwrap_or(-1);

        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: wake_read,
            events: libc::POLLIN,
            revents: 0,
        });
        for s in &subs {
            let mut ev = libc::POLLIN;
            if s.pending_buf.is_some() {
                ev |= libc::POLLOUT;
            }
            pollfds.push(libc::pollfd {
                fd: s.stream.as_raw_fd(),
                events: ev,
                revents: 0,
            });
        }

        // SAFETY: Valid slice of `pollfd`.
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        #[cfg(test)]
        poll_wakeups.fetch_add(1, Ordering::SeqCst);

        if (pollfds[0].revents & libc::POLLIN) != 0 {
            drain_pipe(wake_read);
        }

        let mut idx = 0usize;
        while idx < subs.len() {
            let rev = pollfds[1 + idx].revents;
            let dead = (rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                || ((rev & libc::POLLIN) != 0 && handle_subscriber_pollin(&mut subs[idx]));
            if dead {
                subs.swap_remove(idx);
                pollfds.swap_remove(1 + idx);
            } else {
                idx += 1;
            }
        }
    }
}
