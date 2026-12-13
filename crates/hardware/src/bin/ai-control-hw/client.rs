//! Bounded IPC client, stream consumer, and zero-reparse atomic snapshot cache for `ai-control-hw`.

use ai_control_hardware::engine::ControlEngine;
use ai_control_hardware::hardware::{Hardware, SysfsRoots};
use ai_control_hardware::lights::LightsController;
use ai_control_hardware::protocol::{OptimizeAction, Request, SimpleReply, Snapshot};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn write_stdout_line(s: &str) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if let Err(e) = writeln!(out, "{s}")
        && e.kind() == ErrorKind::BrokenPipe
    {
        std::process::exit(0);
    }
}

/// Read one newline-delimited response line with a strict `max_bytes` upper bound (`AC-SEC-9`).
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take((max_bytes + 1) as u64)
        .read_line(&mut line)
        .map_err(|e| format!("socket read failed: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if n > max_bytes {
        return Err(format!("daemon response exceeds {max_bytes} bytes limit"));
    }
    if !line.ends_with('\n') {
        return Err("truncated daemon response (missing newline delimiter)".into());
    }
    Ok(Some(line))
}

/// Parse a daemon JSON line by inspecting `serde_json::Value` first so `SimpleReply { ok: false, error }`
/// errors (rate limits, max clients, unauthorized peer, etc.) surface clearly instead of failing
/// Snapshot deserialization (`AC-CODE-3` / `AC-SEC-9`).
pub fn parse_daemon_snapshot_line(line: &str) -> Result<Snapshot, String> {
    let val: serde_json::Value =
        serde_json::from_str(line).map_err(|e| format!("invalid daemon JSON: {e}"))?;
    if val.get("ok").and_then(|v| v.as_bool()) == Some(false) && val.get("timestamp_ms").is_none() {
        let msg = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("daemon rejected request");
        return Err(msg.to_string());
    }
    serde_json::from_value::<Snapshot>(val).map_err(|e| format!("invalid daemon response: {e}"))
}

/// Detect a `SimpleReply { ok: false, error }` stream rejection without full Snapshot parsing.
pub fn extract_simple_error_envelope(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.contains("\"ok\":false") || trimmed.contains("\"timestamp_ms\"") {
        return None;
    }
    let reply = serde_json::from_str::<SimpleReply>(trimmed).ok()?;
    if !reply.ok {
        Some(
            reply
                .error
                .unwrap_or_else(|| "daemon rejected stream subscription".to_string()),
        )
    } else {
        None
    }
}

fn write_cache_bytes_atomic(cache_dir: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(cache_dir)
        .map_err(|e| format!("create cache dir {} failed: {e}", cache_dir.display()))?;
    let path = cache_dir.join("hardware-snapshot.json");
    let pid = std::process::id();
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_dir.join(format!(".hardware-snapshot.json.tmp.{pid}.{seq}"));

    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|e| format!("create cache temp {} failed: {e}", tmp.display()))?;
    let write_res = f.write_all(bytes);
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write cache temp failed: {e}"));
    }
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename cache temp failed: {e}")
    })
}

fn resolve_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|b| b.join("ai-control"))
}

/// Write raw JSON bytes received from daemon stream directly to the cache file using a
/// PID+counter unique temp file with ZERO JSON deserialize/re-serialize round-trip (`AC-SPD-4`).
pub fn cache_raw_snapshot_line(line: &str) {
    let trimmed = line.trim();
    if !trimmed.starts_with('{')
        || !trimmed.contains("\"ok\":true")
        || !trimmed.contains("\"timestamp_ms\"")
    {
        return;
    }
    if let Some(cache_dir) = resolve_cache_dir() {
        let _ = write_cache_bytes_atomic(&cache_dir, trimmed.as_bytes());
    }
}

pub fn cache_snapshot(snap: &Snapshot) {
    if !snap.ok {
        return;
    }
    if let Some(cache_dir) = resolve_cache_dir()
        && let Ok(bytes) = serde_json::to_vec(snap)
    {
        let _ = write_cache_bytes_atomic(&cache_dir, &bytes);
    }
}

pub fn send_request(socket: &Path, req: &Request) -> Result<Snapshot, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    let timeout = match req {
        Request::Optimize {
            action: OptimizeAction::Trim | OptimizeAction::Boost,
        } => Duration::from_secs(15),
        _ => Duration::from_secs(6),
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));

    let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("socket write failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let Some(line) = read_bounded_line(&mut reader, MAX_RESPONSE_BYTES)? else {
        return Err("empty response from daemon".into());
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("empty response from daemon".into());
    }
    parse_daemon_snapshot_line(trimmed)
}

pub fn ping_daemon(socket: &Path) -> Result<(), String> {
    let mut s = UnixStream::connect(socket)
        .map_err(|e| format!("daemon unreachable at {}: {e}", socket.display()))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    s.write_all(b"{\"cmd\":\"ping\"}\n")
        .and_then(|_| s.flush())
        .map_err(|e| format!("ping write failed: {e}"))?;
    let mut r = BufReader::new(s);
    let Some(line) = read_bounded_line(&mut r, MAX_RESPONSE_BYTES)? else {
        return Err("daemon did not reply to ping".into());
    };
    let rep: SimpleReply =
        serde_json::from_str(line.trim()).map_err(|e| format!("invalid ping reply: {e}"))?;
    if rep.ok {
        Ok(())
    } else {
        Err(rep
            .error
            .unwrap_or_else(|| "daemon rejected ping".to_string()))
    }
}

pub fn stream_from_daemon(mut stream: UnixStream, interval_ms: u64, write_cache: bool) -> i32 {
    let req = Request::Subscribe {
        interval_ms: Some(interval_ms),
    };
    let mut payload = match serde_json::to_string(&req) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    payload.push('\n');
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        eprintln!("error: failed to send subscribe request to daemon");
        return 1;
    }

    let mut reader = BufReader::new(stream);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut cached_once = false;
    let mut frame_count: u64 = 0;

    loop {
        match read_bounded_line(&mut reader, MAX_RESPONSE_BYTES) {
            Ok(None) => {
                if frame_count == 0 {
                    eprintln!("error: daemon closed stream before sending any snapshot");
                    return 1;
                }
                return 0;
            }
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(err_msg) = extract_simple_error_envelope(trimmed) {
                    eprintln!("error: {err_msg}");
                    return 1;
                }
                if let Err(e) = writeln!(out, "{trimmed}").and_then(|_| out.flush()) {
                    return if e.kind() == ErrorKind::BrokenPipe {
                        0
                    } else {
                        1
                    };
                }
                frame_count += 1;
                if write_cache && (!cached_once || frame_count.is_multiple_of(4)) {
                    cache_raw_snapshot_line(trimmed);
                    cached_once = true;
                }
            }
        }
    }
}

pub fn stream_loop(socket: &Path, interval_ms: u64, write_cache: bool) -> i32 {
    if let Ok(stream) = UnixStream::connect(socket) {
        return stream_from_daemon(stream, interval_ms, write_cache);
    }

    let roots = SysfsRoots::default();
    let mut hw = Hardware::new(roots.clone(), true);
    let lights_ctrl = LightsController::new(roots.hid_roots, true);
    let tick = Duration::from_millis(interval_ms.clamp(250, 5000));
    let stdout = std::io::stdout();
    let mut frame_count: u64 = 0;

    loop {
        if frame_count > 0
            && frame_count.is_multiple_of(3)
            && let Ok(stream) = UnixStream::connect(socket)
        {
            return stream_from_daemon(stream, interval_ms, write_cache);
        }
        let t0 = Instant::now();
        hw.begin_tick();
        let snap = ControlEngine::local_readonly_snapshot_with(&mut hw, &lights_ctrl);
        let line = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
        {
            let mut out = stdout.lock();
            if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                return 0;
            }
        }
        if write_cache && (frame_count == 0 || frame_count.is_multiple_of(4)) {
            cache_raw_snapshot_line(&line);
        }
        frame_count += 1;
        if let Some(rem) = tick.checked_sub(t0.elapsed()) {
            std::thread::sleep(rem);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn simple_reply_error_surfaces_clearly_instead_of_snapshot_parse_error() {
        let raw = r#"{"ok":false,"error":"rate limit exceeded for mutating hardware commands"}"#;
        let err = parse_daemon_snapshot_line(raw).unwrap_err();
        assert_eq!(err, "rate limit exceeded for mutating hardware commands");
        assert_eq!(
            extract_simple_error_envelope(raw).as_deref(),
            Some("rate limit exceeded for mutating hardware commands")
        );
    }

    #[test]
    fn bounded_line_rejects_oversized_and_truncated_responses() {
        let oversized = format!("{}\n", "x".repeat(256));
        let mut r = Cursor::new(oversized.as_bytes());
        let err = read_bounded_line(&mut r, 128).unwrap_err();
        assert!(err.contains("exceeds 128 bytes"));

        let truncated = r#"{"ok":true}"#;
        let mut r2 = Cursor::new(truncated.as_bytes());
        let err2 = read_bounded_line(&mut r2, 1024).unwrap_err();
        assert!(err2.contains("missing newline"));
    }

    #[test]
    fn stream_from_daemon_exits_nonzero_on_subscription_error() {
        let (mut server_side, client_side) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let mut r = BufReader::new(server_side.try_clone().unwrap());
            let mut req = String::new();
            let _ = r.read_line(&mut req);
            let _ = server_side
                .write_all(b"{\"ok\":false,\"error\":\"too many active telemetry subscribers\"}\n");
            let _ = server_side.flush();
        });
        let rc = stream_from_daemon(client_side, 500, false);
        t.join().unwrap();
        assert_eq!(rc, 1);
    }

    #[test]
    fn atomic_raw_cache_writes_exact_bytes_with_0600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ai-hw-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let line = r#"{"ok":true,"timestamp_ms":12345,"version":"1.3.0"}"#;
        write_cache_bytes_atomic(&dir, line.as_bytes()).unwrap();
        let target = dir.join("hardware-snapshot.json");
        assert_eq!(fs::read_to_string(&target).unwrap(), line);
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // No stale `.tmp.*` file left behind
        let leftover = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover);
        let _ = fs::remove_dir_all(&dir);
    }
}
