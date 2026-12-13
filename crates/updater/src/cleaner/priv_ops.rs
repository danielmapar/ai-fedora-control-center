use crate::cleaner::fd_ops::{
    CleanerErrorKind, InspectedEntry, ProtectedPathError, assert_no_mount_boundary,
    format_recovery_path, format_recovery_path_bytes, verify_fd_matches_path,
};
use crate::model::fmt_bytes;
use crate::paths::{PODMAN_BIN, PYTHON3_BIN, SUDO_BIN, system_bin_exists};
use crate::sys::proc::{kill_child_group, send_pgid_term};
use crate::sys::{CancelToken, Console};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rustix::fd::AsFd;
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Only explicitly allowlisted root-owned system cache roots may cross the `sudo` boundary (R2-02).
const PRIVILEGED_CLEANER_ROOTS: &[&str] =
    &["/var/cache/dnf5daemon-server", "/var/lib/systemd/coredump"];

/// Bounded default execution timeout for the FD-relative privileged/subuid helper (R17-06).
pub(crate) const PRIV_HELPER_TIMEOUT_SECS: f64 = 60.0;
pub(crate) const HELPER_STDIO_CAP_BYTES: u64 = 65_536;
#[cfg(test)]
pub(crate) const FD_REL_DELETE_PY_SRC: &str = FD_REL_DELETE_PY;
/// Cooperative SIGTERM grace window allowing `FD_REL_DELETE_PY` to roll back quarantined entries
/// and emit its structured JSON recovery report before escalating to SIGKILL (R18-04).
const COOP_SIGTERM_GRACE: Duration = Duration::from_millis(500);

/// Descriptor-relative, inventory-preserving, `(st_dev, st_ino, mtime)`-pinned, raw-byte deletion
/// helper executed inside isolated `/usr/bin/python3 -I -S` across privilege (`sudo`) or subuid
/// (`podman unshare`) boundaries (R2-02 / R16-04 / R17-04 / R17-07 / R18-04).
///
/// Receives the complete bounded inspected inventory + integer `max_mtime_secs` age cutoff over
/// private stdin JSON (zero argv-length limits, lossless raw bytes for non-UTF-8 filenames),
/// installs a cooperative `SIGTERM` handler that aborts at safe boundaries, rolls back any
/// verified quarantine entry, and emits a structured JSON recovery report on stderr!
const FD_REL_DELETE_PY: &str = r#"
import base64, ctypes, errno, json, os, signal, stat, sys, time

_LIBC = ctypes.CDLL("libc.so.6", use_errno=True)
_RENAMEAT2 = _LIBC.renameat2
_RENAMEAT2.argtypes = [
    ctypes.c_int,
    ctypes.c_char_p,
    ctypes.c_int,
    ctypes.c_char_p,
    ctypes.c_uint,
]
_RENAMEAT2.restype = ctypes.c_int
RENAME_NOREPLACE = 1

_QSEQ = 0
_CHILD_QCOUNT = 0
_QPREFIX = os.environ.get("AI_CONTROL_TEST_QPREFIX", ".ai-control-rm").encode("ascii")
_CANCEL_REQUESTED = False

class CancelledBySignal(Exception):
    def __init__(self, message, rb_msg=None, qrel_b=None):
        super().__init__(message)
        self.rb_msg = rb_msg
        self.qrel_b = qrel_b

class InnerRollbackError(RuntimeError):
    def __init__(self, message, rb_msg=None, qrel_b=None):
        super().__init__(message)
        self.rb_msg = rb_msg
        self.qrel_b = qrel_b

def _on_sigterm(_signum, _frame):
    global _CANCEL_REQUESTED
    _CANCEL_REQUESTED = True

signal.signal(signal.SIGTERM, _on_sigterm)

def check_cancelled():
    if _CANCEL_REQUESTED:
        raise CancelledBySignal("FD-relative helper cancelled by SIGTERM")

_REPORT_BUDGET_BYTES = 60000

def sanitize_text(s):
    if not isinstance(s, str):
        s = str(s)
    return s.encode("utf-8", "surrogateescape").decode("utf-8", "backslashreplace")

def build_bounded_recovery_report(status, msg, rolled_back=None, removed_entries=0, quarantine_paths_bytes=None):
    s_status = sanitize_text(status)
    s_msg = sanitize_text(msg)
    if len(s_msg) > 2048:
        s_msg = s_msg[:2032] + " ...[truncated]"
    b64_paths = [base64.b64encode(pb).decode("ascii") for pb in (quarantine_paths_bytes or [])]
    omitted = 0
    while True:
        report = {
            "status": s_status,
            "rolled_back": rolled_back,
            "removed_entries": removed_entries,
            "quarantine_paths_b64": b64_paths,
            "recovery_paths_omitted": omitted,
            "message": s_msg,
        }
        encoded = json.dumps(report, ensure_ascii=True, separators=(",", ":"))
        if len(encoded) <= _REPORT_BUDGET_BYTES:
            return encoded
        if b64_paths:
            b64_paths.pop()
            omitted += 1
        elif len(s_msg) > 256:
            s_msg = s_msg[:240] + " ...[truncated]"
        else:
            return encoded

def emit_report_and_exit(status, msg, rolled_back=None, removed_entries=0, quarantine_paths_bytes=None, code=2):
    encoded = build_bounded_recovery_report(
        status,
        msg,
        rolled_back=rolled_back,
        removed_entries=removed_entries,
        quarantine_paths_bytes=quarantine_paths_bytes,
    )
    sys.stderr.write(encoded + "\n")
    sys.stderr.flush()
    sys.exit(code)

def fail(msg):
    sys.stderr.write(sanitize_text(msg) + "\n")
    sys.stderr.flush()
    sys.exit(2)

def next_qname():
    global _QSEQ
    _QSEQ += 1
    return _QPREFIX + ("-%d-%x" % (os.getpid(), _QSEQ)).encode("ascii")

def renameat_noreplace(src_dfd, src_b, dst_dfd, dst_b):
    rc = _RENAMEAT2(src_dfd, src_b, dst_dfd, dst_b, RENAME_NOREPLACE)
    if rc != 0:
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))

def safe_rollback_rename(dfd, qname, orig_name, exp_kind, exp_dev, exp_ino):
    try:
        rb_st = os.lstat(qname, dir_fd=dfd)
    except OSError as rb_err:
        return f"quarantine rollback failed — quarantined entry {qname!r} missing ({rb_err})"
    if stat_kind(rb_st) != exp_kind or rb_st.st_dev != exp_dev or rb_st.st_ino != exp_ino:
        return f"quarantine rollback refused — {qname!r} identity mismatch (not renaming unrelated entry)"
    try:
        renameat_noreplace(dfd, qname, dfd, orig_name)
        return None
    except OSError as rb_err:
        return f"quarantine rollback failed — remaining data quarantined as {qname!r} ({rb_err})"

def unescape_mi(raw_b):
    out = bytearray()
    i = 0
    n = len(raw_b)
    while i < n:
        if raw_b[i] == 92 and i + 3 < n and all(48 <= raw_b[i+j] <= 55 for j in (1, 2, 3)):
            out.append(((raw_b[i+1]-48)<<6) | ((raw_b[i+2]-48)<<3) | (raw_b[i+3]-48))
            i += 4
        else:
            out.append(raw_b[i])
            i += 1
    return bytes(out)

def path_within(p, anc):
    if p == anc:
        return True
    if anc == b"/":
        return p.startswith(b"/")
    return p.startswith(anc + b"/")

def check_mountinfo(root_b, target_b, mi_path):
    try:
        with open(mi_path, "rb") as f:
            raw = f.read()
    except OSError as e:
        fail(f"cannot read mountinfo (failing closed): {e}")
    points = []
    for line in raw.splitlines():
        line = line.strip()
        if not line:
            continue
        fields = line.split()
        if len(fields) < 5:
            fail("malformed mountinfo entry (failing closed)")
        points.append(unescape_mi(fields[4]))
    if not points:
        fail("empty mountinfo (failing closed)")
    def owning(p):
        cand = [mp for mp in points if path_within(p, mp)]
        return max(cand, key=len) if cand else None
    r_mp = owning(root_b)
    t_mp = owning(target_b)
    if r_mp is None or t_mp is None or r_mp != t_mp:
        fail("mount boundary between root and target")
    for mp in points:
        if mp == target_b or (path_within(mp, target_b) and mp != r_mp):
            fail("mount point at or beneath target")

def open_dir_nofollow(parent_fd, name_b):
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    return os.open(name_b, flags, dir_fd=parent_fd)

def split_rel_parts(p_b):
    parts = [c for c in p_b.split(b"/") if c]
    if not parts or any(c in (b".", b"..") or b"\x00" in c for c in parts):
        fail("invalid path component")
    return parts

def stat_kind(st):
    if stat.S_ISDIR(st.st_mode):
        return "dir"
    if stat.S_ISLNK(st.st_mode):
        return "link"
    if stat.S_ISREG(st.st_mode):
        return "file"
    return "other"

def stat_mtime(st):
    ns = st.st_mtime_ns
    return (ns // 1_000_000_000, ns % 1_000_000_000)

def check_age_policy(ms, max_mtime_secs, min_age_days, now_s):
    if max_mtime_secs is not None and ms > max_mtime_secs:
        raise RuntimeError("entry newer than max_mtime_secs age cutoff")
    if min_age_days is not None and max(0.0, (now_s - float(ms)) / 86400.0) < min_age_days:
        raise RuntimeError("entry newer than min_age_days policy")

def decode_entry_list(raw_entries):
    out = []
    if not isinstance(raw_entries, list):
        fail("malformed inventory entries")
    for item in raw_entries:
        nb = bytes(item["name_bytes"])
        if not nb or b"/" in nb or b"\x00" in nb or nb in (b".", b".."):
            fail("invalid inventory entry name")
        kind = item["kind"]
        if kind not in ("dir", "file", "link", "other"):
            fail("invalid inventory entry kind")
        children = None
        if kind == "dir":
            children = decode_entry_list(item.get("children") or [])
        out.append({
            "name_b": nb,
            "kind": kind,
            "dev": int(item["dev"]),
            "ino": int(item["ino"]),
            "mtime_secs": int(item["mtime_secs"]),
            "mtime_nsec": int(item["mtime_nsec"]),
            "children": children,
        })
    return out

def open_parent_from_root(root_parts, rel_parts, exp_dev):
    cur_fd = os.open(b"/", os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        for comp in root_parts:
            nxt = open_dir_nofollow(cur_fd, comp)
            os.close(cur_fd)
            cur_fd = nxt
        if os.fstat(cur_fd).st_dev != exp_dev:
            raise RuntimeError("root device mismatch")
        for comp in rel_parts[:-1]:
            nxt = open_dir_nofollow(cur_fd, comp)
            os.close(cur_fd)
            cur_fd = nxt
            if os.fstat(cur_fd).st_dev != exp_dev:
                raise RuntimeError("ancestor mount boundary crossing")
        return cur_fd
    except Exception:
        os.close(cur_fd)
        raise

def verify_non_dir_stat(st, exp_kind, exp_dev, exp_ino, exp_ms, exp_mns, max_mtime_secs, min_age_days):
    ms, mns = stat_mtime(st)
    if (
        stat_kind(st) != exp_kind
        or st.st_dev != exp_dev
        or st.st_ino != exp_ino
        or ms != exp_ms
        or mns != exp_mns
    ):
        raise RuntimeError("non-directory identity, type, or mtime changed after inspection")
    check_age_policy(ms, max_mtime_secs, min_age_days, time.time())

def maybe_test_pause(is_child=False):
    ms_s = os.environ.get("AI_CONTROL_TEST_PAUSE_AFTER_QUARANTINE_MS")
    if not ms_s:
        return
    child_idx_s = os.environ.get("AI_CONTROL_TEST_PAUSE_CHILD_INDEX")
    if child_idx_s:
        if not is_child:
            return
        try:
            want_idx = int(child_idx_s)
        except ValueError:
            return
        if _CHILD_QCOUNT != want_idx:
            return
    elif is_child:
        return
    try:
        rem = max(0, int(ms_s)) / 1000.0
    except ValueError:
        return
    end = time.monotonic() + rem
    while time.monotonic() < end:
        check_cancelled()
        time.sleep(0.01)

def quarantine_unlink_non_dir(dfd, name_b, exp_kind, exp_dev, exp_ino, exp_ms, exp_mns, max_mtime_secs, min_age_days, root_ctx, rel_prefix_b=b"", is_child=False):
    global _CHILD_QCOUNT
    check_cancelled()
    st = os.lstat(name_b, dir_fd=dfd)
    verify_non_dir_stat(st, exp_kind, exp_dev, exp_ino, exp_ms, exp_mns, max_mtime_secs, min_age_days)
    q_cand = next_qname()
    renameat_noreplace(dfd, name_b, dfd, q_cand)
    qname = q_cand
    if is_child:
        _CHILD_QCOUNT += 1
    try:
        maybe_test_pause(is_child=is_child)
        check_cancelled()
        if root_ctx is not None:
            root_parts, rel_parts, parent_dev, parent_ino = root_ctx
            p2 = open_parent_from_root(root_parts, rel_parts, parent_dev)
            try:
                p2_st = os.fstat(p2)
                if p2_st.st_dev != parent_dev or p2_st.st_ino != parent_ino:
                    raise RuntimeError("authorized parent relocated during quarantine")
            finally:
                os.close(p2)
        qst = os.lstat(qname, dir_fd=dfd)
        verify_non_dir_stat(qst, exp_kind, exp_dev, exp_ino, exp_ms, exp_mns, max_mtime_secs, min_age_days)
        check_cancelled()
        os.unlink(qname, dir_fd=dfd)
    except Exception as err:
        rb_msg = safe_rollback_rename(dfd, qname, name_b, exp_kind, exp_dev, exp_ino)
        qrel_b = (rel_prefix_b + b"/" + qname) if rel_prefix_b else qname
        # R19-02 / Neon R19-01 / R21-02: NEVER call `sys.exit()` inside nested child quarantine,
        # AND carry structured `(rb_msg, qrel_b)` on BOTH `CancelledBySignal` AND non-cancel
        # `InnerRollbackError` so `main()` uniformly resolves exact outer + inner recovery paths!
        if isinstance(err, CancelledBySignal):
            err.rb_msg = rb_msg
            err.qrel_b = qrel_b
            raise
        if rb_msg is not None:
            raise InnerRollbackError(str(err), rb_msg=rb_msg, qrel_b=qrel_b)
        raise

def listdir_bytes(dfd):
    raw = os.listdir(dfd)
    return [os.fsencode(n) if isinstance(n, str) else n for n in raw]

def preflight_tree(dfd, exp_dev, entries, forbid_git, max_mtime_secs, min_age_days, now_s):
    check_cancelled()
    live_names = listdir_bytes(dfd)
    live_set = set(live_names)
    expected_set = {e["name_b"] for e in entries}
    if len(expected_set) != len(entries) or live_set != expected_set:
        raise RuntimeError("directory contents changed after inspection (new or missing entry)")
    for e in entries:
        check_cancelled()
        nb = e["name_b"]
        if forbid_git and nb == b".git":
            raise RuntimeError("forbidden .git entry encountered")
        st = os.lstat(nb, dir_fd=dfd)
        ms, mns = stat_mtime(st)
        if (
            stat_kind(st) != e["kind"]
            or st.st_dev != exp_dev
            or st.st_dev != e["dev"]
            or st.st_ino != e["ino"]
            or ms != e["mtime_secs"]
            or mns != e["mtime_nsec"]
        ):
            raise RuntimeError("child identity, type, or mtime changed after inspection")
        check_age_policy(ms, max_mtime_secs, min_age_days, now_s)
        if e["kind"] == "dir":
            cfd = open_dir_nofollow(dfd, nb)
            try:
                cst = os.fstat(cfd)
                cms, cmns = stat_mtime(cst)
                if (
                    cst.st_dev != exp_dev
                    or cst.st_ino != e["ino"]
                    or cms != e["mtime_secs"]
                    or cmns != e["mtime_nsec"]
                ):
                    raise RuntimeError("subdirectory changed on open during preflight")
                preflight_tree(cfd, exp_dev, e["children"], forbid_git, max_mtime_secs, min_age_days, now_s)
            finally:
                os.close(cfd)

def remove_verified_tree(dfd, exp_dev, entries, forbid_git, max_mtime_secs, min_age_days, progress, rel_prefix_b=b""):
    for e in entries:
        check_cancelled()
        nb = e["name_b"]
        if forbid_git and nb == b".git":
            raise RuntimeError("forbidden .git entry encountered")
        if e["kind"] == "dir":
            st = os.lstat(nb, dir_fd=dfd)
            ms, mns = stat_mtime(st)
            if (
                stat_kind(st) != "dir"
                or st.st_dev != exp_dev
                or st.st_dev != e["dev"]
                or st.st_ino != e["ino"]
                or ms != e["mtime_secs"]
                or mns != e["mtime_nsec"]
            ):
                raise RuntimeError("subdirectory identity or mtime changed before descent")
            cfd = open_dir_nofollow(dfd, nb)
            child_prefix_b = (rel_prefix_b + b"/" + nb) if rel_prefix_b else nb
            try:
                cst = os.fstat(cfd)
                if cst.st_dev != exp_dev or cst.st_ino != e["ino"]:
                    raise RuntimeError("subdirectory replaced on open")
                remove_verified_tree(cfd, exp_dev, e["children"], forbid_git, max_mtime_secs, min_age_days, progress, child_prefix_b)
                check_cancelled()
                if listdir_bytes(cfd):
                    raise RuntimeError("uninspected entry raced into subdirectory before rmdir")
            finally:
                os.close(cfd)
            post = os.lstat(nb, dir_fd=dfd)
            if stat_kind(post) != "dir" or post.st_dev != exp_dev or post.st_ino != e["ino"]:
                raise RuntimeError("subdirectory replaced before rmdir")
            check_cancelled()
            os.rmdir(nb, dir_fd=dfd)
            progress[0] += 1
        else:
            quarantine_unlink_non_dir(
                dfd,
                nb,
                e["kind"],
                e["dev"],
                e["ino"],
                e["mtime_secs"],
                e["mtime_nsec"],
                max_mtime_secs,
                min_age_days,
                None,
                rel_prefix_b=rel_prefix_b,
                is_child=True,
            )
            progress[0] += 1

def main():
    raw_in = sys.stdin.buffer.read()
    if not raw_in:
        fail("missing helper JSON payload on stdin")
    try:
        payload = json.loads(raw_in.decode("utf-8"))
    except Exception as e:
        fail(f"malformed helper JSON payload: {e}")

    root_b = bytes(payload["root_bytes"])
    rel_b = bytes(payload["rel_bytes"])
    mi_path = bytes(payload["mountinfo_bytes"])
    exp_dev = int(payload["expected_dev"])
    exp_ino = int(payload["expected_ino"])
    exp_ms = int(payload["expected_mtime_secs"])
    exp_mns = int(payload["expected_mtime_nsec"])
    exp_kind = payload["expected_kind"]
    forbid_git = bool(payload.get("forbid_git", False))
    max_mtime_secs = payload.get("max_mtime_secs")
    if max_mtime_secs is not None:
        max_mtime_secs = int(max_mtime_secs)
    min_age_days = payload.get("min_age_days")
    if min_age_days is not None:
        min_age_days = float(min_age_days)
    entries = decode_entry_list(payload.get("entries", []))

    if not root_b.startswith(b"/") or root_b == b"/" or rel_b.startswith(b"/"):
        fail("invalid root or relative path")
    root_parts = split_rel_parts(root_b)
    rel_parts = split_rel_parts(rel_b)
    target_b = root_b.rstrip(b"/") + b"/" + b"/".join(rel_parts)
    parent_b = root_b.rstrip(b"/") + (b"/" + b"/".join(rel_parts[:-1]) if len(rel_parts) > 1 else b"")
    check_mountinfo(root_b.rstrip(b"/"), target_b, mi_path)
    try:
        check_cancelled()
    except CancelledBySignal as err:
        emit_report_and_exit("cancelled", str(err), rolled_back=True, removed_entries=0, quarantine_paths_bytes=[], code=130)

    parent_fd = open_parent_from_root(root_parts, rel_parts, exp_dev)
    try:
        parent_st = os.fstat(parent_fd)
        root_ctx = (root_parts, rel_parts, parent_st.st_dev, parent_st.st_ino)
        leaf = rel_parts[-1]
        if forbid_git and leaf == b".git":
            fail("forbidden .git leaf target")
        st = os.lstat(leaf, dir_fd=parent_fd)
        ms, mns = stat_mtime(st)
        if st.st_dev != exp_dev or st.st_ino != exp_ino or ms != exp_ms or mns != exp_mns:
            fail("target inode, device, or mtime mismatch (concurrent modification)")
        try:
            check_age_policy(ms, max_mtime_secs, min_age_days, time.time())
        except Exception as err:
            fail(str(err))

        if exp_kind == "dir":
            if stat_kind(st) != "dir":
                fail("expected directory")
            tfd = open_dir_nofollow(parent_fd, leaf)
            outer_qname = None
            progress = [0]
            try:
                check_cancelled()
                tst = os.fstat(tfd)
                tms, tmns = stat_mtime(tst)
                if tst.st_dev != exp_dev or tst.st_ino != exp_ino or tms != exp_ms or tmns != exp_mns:
                    fail("target directory replaced or modified on open")
                q_cand = next_qname()
                renameat_noreplace(parent_fd, leaf, parent_fd, q_cand)
                outer_qname = q_cand
                maybe_test_pause()
                check_cancelled()
                p2 = open_parent_from_root(root_parts, rel_parts, parent_st.st_dev)
                try:
                    p2_st = os.fstat(p2)
                    if p2_st.st_dev != parent_st.st_dev or p2_st.st_ino != parent_st.st_ino:
                        raise RuntimeError("authorized parent relocated during outer quarantine")
                finally:
                    os.close(p2)
                qst = os.lstat(outer_qname, dir_fd=parent_fd)
                qms, qmns = stat_mtime(qst)
                tst2 = os.fstat(tfd)
                t2ms, t2mns = stat_mtime(tst2)
                if (
                    stat_kind(qst) != "dir"
                    or qst.st_dev != exp_dev
                    or qst.st_ino != exp_ino
                    or qms != exp_ms
                    or qmns != exp_mns
                    or tst2.st_dev != exp_dev
                    or tst2.st_ino != exp_ino
                    or t2ms != exp_ms
                    or t2mns != exp_mns
                ):
                    raise RuntimeError("target directory replaced during outer quarantine")
                now_s = time.time()
                check_age_policy(qms, max_mtime_secs, min_age_days, now_s)
                preflight_tree(tfd, exp_dev, entries, forbid_git, max_mtime_secs, min_age_days, now_s)
                remove_verified_tree(tfd, exp_dev, entries, forbid_git, max_mtime_secs, min_age_days, progress, b"")
                check_cancelled()
                if listdir_bytes(tfd):
                    raise RuntimeError("uninspected entry raced into outer directory before rmdir")
                os.close(tfd)
                tfd = -1
                post = os.lstat(outer_qname, dir_fd=parent_fd)
                if stat_kind(post) != "dir" or post.st_dev != exp_dev or post.st_ino != exp_ino:
                    raise RuntimeError("target directory replaced before final rmdir")
                check_cancelled()
                os.rmdir(outer_qname, dir_fd=parent_fd)
                outer_qname = None
            except Exception as err:
                if tfd >= 0:
                    try:
                        os.close(tfd)
                    except OSError:
                        pass
                msg = str(err)
                is_cancel = isinstance(err, CancelledBySignal)
                inner_rb = getattr(err, "rb_msg", None)
                inner_qrel = getattr(err, "qrel_b", None)
                if progress[0] > 0:
                    msg = f"Partial cleanup failure (removed {progress[0]} item(s) before abort): {msg}"
                if inner_rb is not None:
                    msg = f"{msg}; {inner_rb}"
                outer_rb = None
                if outer_qname is not None:
                    outer_rb = safe_rollback_rename(parent_fd, outer_qname, leaf, "dir", exp_dev, exp_ino)
                    if outer_rb is not None:
                        msg = f"{msg}; {outer_rb}"
                rolled_back = (outer_rb is None and inner_rb is None)
                # R20-02 + R22-03 + R23-04: Preserve ALL failed rollback locations as lossless raw
                # bytes encoded via compact ASCII Base64 (`quarantine_paths_b64`) so non-UTF-8
                # path bytes NEVER produce JSON lone surrogates or blow the 64 KiB pipe budget!
                q_paths_bytes = []
                if outer_rb is not None and outer_qname is not None:
                    q_paths_bytes.append(parent_b + b"/" + outer_qname)
                if inner_rb is not None and inner_qrel is not None:
                    if outer_rb is not None and outer_qname is not None:
                        q_paths_bytes.append(parent_b + b"/" + outer_qname + b"/" + inner_qrel)
                    else:
                        q_paths_bytes.append(target_b + b"/" + inner_qrel)
                if is_cancel:
                    st_lbl = "cancelled" if rolled_back else "rollback_failed"
                    emit_report_and_exit(
                        st_lbl,
                        msg,
                        rolled_back=rolled_back,
                        removed_entries=progress[0],
                        quarantine_paths_bytes=q_paths_bytes,
                        code=130,
                    )
                if not rolled_back:
                    emit_report_and_exit(
                        "rollback_failed",
                        msg,
                        rolled_back=False,
                        removed_entries=progress[0],
                        quarantine_paths_bytes=q_paths_bytes,
                        code=2,
                    )
                fail(msg)
        elif exp_kind in ("link", "file"):
            try:
                quarantine_unlink_non_dir(
                    parent_fd,
                    leaf,
                    exp_kind,
                    exp_dev,
                    exp_ino,
                    exp_ms,
                    exp_mns,
                    max_mtime_secs,
                    min_age_days,
                    root_ctx,
                )
            except CancelledBySignal as err:
                inner_rb = getattr(err, "rb_msg", None)
                inner_qrel = getattr(err, "qrel_b", None)
                if inner_rb is None:
                    emit_report_and_exit("cancelled", str(err), rolled_back=True, removed_entries=0, quarantine_paths_bytes=[], code=130)
                q_bytes = [parent_b + b"/" + inner_qrel] if inner_qrel is not None else []
                emit_report_and_exit("rollback_failed", f"{err}; {inner_rb}", rolled_back=False, removed_entries=0, quarantine_paths_bytes=q_bytes, code=130)
            except Exception as err:
                inner_rb = getattr(err, "rb_msg", None)
                inner_qrel = getattr(err, "qrel_b", None)
                if inner_rb is not None:
                    q_bytes = [parent_b + b"/" + inner_qrel] if inner_qrel is not None else []
                    emit_report_and_exit("rollback_failed", f"{err}; {inner_rb}", rolled_back=False, removed_entries=0, quarantine_paths_bytes=q_bytes, code=2)
                fail(str(err))
        else:
            fail("unknown target kind")
    finally:
        os.close(parent_fd)

main()
"#;

#[derive(Debug, Clone, Copy)]
pub(crate) enum FallbackKind {
    Dir,
    File,
    Link,
}

impl FallbackKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::File => "file",
            Self::Link => "link",
        }
    }
}

#[derive(Serialize)]
struct HelperEntry {
    name_bytes: Vec<u8>,
    kind: &'static str,
    dev: u64,
    ino: u64,
    mtime_secs: i64,
    mtime_nsec: u64,
    children: Option<Vec<HelperEntry>>,
}

#[derive(Serialize)]
struct HelperPayload {
    root_bytes: Vec<u8>,
    rel_bytes: Vec<u8>,
    mountinfo_bytes: Vec<u8>,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    expected_kind: &'static str,
    forbid_git: bool,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    entries: Vec<HelperEntry>,
}

/// Compact helper recovery report transported as bounded ASCII JSON with Base64-encoded raw
/// Unix path bytes (`quarantine_paths_b64`) so deep 52-level paths stay well under the 65,536-byte
/// capture cap and never emit lone JSON surrogates (R22-03 / R23-03 / R23-04).
#[derive(Deserialize)]
pub(crate) struct HelperRecoveryReport {
    pub(crate) status: String,
    pub(crate) rolled_back: Option<bool>,
    pub(crate) removed_entries: Option<usize>,
    #[serde(default)]
    pub(crate) quarantine_path: Option<String>,
    #[serde(default)]
    pub(crate) quarantine_paths: Vec<String>,
    #[serde(default)]
    pub(crate) quarantine_paths_b64: Vec<String>,
    #[serde(default)]
    pub(crate) quarantine_paths_bytes: Vec<Vec<u8>>,
    #[serde(default)]
    pub(crate) recovery_paths_omitted: usize,
    pub(crate) message: String,
}

pub(crate) fn parse_helper_recovery_report(stderr_txt: &str) -> Option<HelperRecoveryReport> {
    stderr_txt
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<HelperRecoveryReport>(line.trim()).ok())
}

pub(crate) fn decode_helper_recovery_paths(rep: &HelperRecoveryReport) -> Vec<String> {
    if !rep.quarantine_paths_b64.is_empty() {
        return rep
            .quarantine_paths_b64
            .iter()
            .map(|b64| match BASE64_STANDARD.decode(b64) {
                Ok(raw) => format_recovery_path_bytes(&raw),
                Err(_) => format!("<invalid-base64-recovery-path:{b64}>"),
            })
            .collect();
    }
    if !rep.quarantine_paths_bytes.is_empty() {
        return rep
            .quarantine_paths_bytes
            .iter()
            .map(|b| format_recovery_path_bytes(b))
            .collect();
    }
    if !rep.quarantine_paths.is_empty() {
        return rep.quarantine_paths.clone();
    }
    rep.quarantine_path.iter().cloned().collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PipeDrainOutcome {
    Eof {
        bytes: Vec<u8>,
        truncated: bool,
    },
    ReadError {
        err: String,
        bytes: Vec<u8>,
        truncated: bool,
    },
    TimedOutOrCancelled {
        bytes: Vec<u8>,
        truncated: bool,
    },
}

/// Incrementally populated bounded pipe buffer shared between reader thread and caller (R25-04).
pub(crate) type SharedPipeCapture = Arc<Mutex<(Vec<u8>, bool)>>;

fn empty_pipe_capture() -> SharedPipeCapture {
    Arc::new(Mutex::new((Vec::new(), false)))
}

fn snapshot_pipe_capture(shared: &SharedPipeCapture) -> (Vec<u8>, bool) {
    shared
        .lock()
        .map(|g| (g.0.clone(), g.1))
        .unwrap_or_else(|e| {
            let g = e.into_inner();
            (g.0.clone(), g.1)
        })
}

/// Spawn a bounded pipe reader thread that drains until TRUE pipe EOF (`Ok(0)`), appending each
/// chunk immediately into the shared `Arc<Mutex<(Vec<u8>, bool)>>` capped at
/// `HELPER_STDIO_CAP_BYTES` so already-written recovery reports and truncation flags survive even
/// if a grandchild holds the pipe open past the deadline (R19-06 / R20-04 / R23-04 / R25-04).
pub(crate) fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    tx: mpsc::Sender<Result<(), String>>,
) -> SharedPipeCapture {
    let shared = empty_pipe_capture();
    let shared_bg = Arc::clone(&shared);
    let _ = thread::spawn(move || {
        let cap = HELPER_STDIO_CAP_BYTES as usize;
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    let _ = tx.send(Ok(()));
                    return;
                }
                Ok(n) => {
                    if let Ok(mut guard) = shared_bg.lock() {
                        let rem = cap.saturating_sub(guard.0.len());
                        if rem > 0 {
                            guard.0.extend_from_slice(&chunk[..n.min(rem)]);
                        }
                        if n > rem {
                            guard.1 = true;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.send(Err(format!("pipe read error: {e}")));
                    return;
                }
            }
        }
    });
    shared
}

/// Receive from a pipe reader channel strictly within the unified deadline and cancellation token
/// (R18-05 / R19-06 / R20-04 / R23-04 / R25-04): returns `PipeDrainOutcome::Eof` ONLY on true pipe
/// EOF, `PipeDrainOutcome::ReadError` on non-`Interrupted` I/O errors, or `TimedOutOrCancelled`
/// when deadline expires or cancelled — preserving incrementally captured `(bytes, truncated)` on
/// ALL three outcomes!
pub(crate) fn drain_rx_bounded(
    rx: &Receiver<Result<(), String>>,
    shared: &SharedPipeCapture,
    deadline: Instant,
    cancel: Option<&CancelToken>,
) -> PipeDrainOutcome {
    let map_recv = |res: Result<(), String>| {
        let (bytes, truncated) = snapshot_pipe_capture(shared);
        match res {
            Ok(()) => PipeDrainOutcome::Eof { bytes, truncated },
            Err(err) => PipeDrainOutcome::ReadError {
                err,
                bytes,
                truncated,
            },
        }
    };
    loop {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return match rx.try_recv() {
                Ok(res) => map_recv(res),
                Err(mpsc::TryRecvError::Disconnected) => {
                    let (bytes, truncated) = snapshot_pipe_capture(shared);
                    PipeDrainOutcome::Eof { bytes, truncated }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    let (bytes, truncated) = snapshot_pipe_capture(shared);
                    PipeDrainOutcome::TimedOutOrCancelled { bytes, truncated }
                }
            };
        }
        let now = Instant::now();
        if now >= deadline {
            return match rx.try_recv() {
                Ok(res) => map_recv(res),
                Err(mpsc::TryRecvError::Disconnected) => {
                    let (bytes, truncated) = snapshot_pipe_capture(shared);
                    PipeDrainOutcome::Eof { bytes, truncated }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    let (bytes, truncated) = snapshot_pipe_capture(shared);
                    PipeDrainOutcome::TimedOutOrCancelled { bytes, truncated }
                }
            };
        }
        let slice = (deadline - now).min(Duration::from_millis(20));
        match rx.recv_timeout(slice) {
            Ok(res) => return map_recv(res),
            Err(RecvTimeoutError::Disconnected) => {
                let (bytes, truncated) = snapshot_pipe_capture(shared);
                return PipeDrainOutcome::Eof { bytes, truncated };
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn file_type_to_helper_kind(ft: FileType) -> &'static str {
    match ft {
        FileType::Directory => "dir",
        FileType::Symlink => "link",
        FileType::RegularFile => "file",
        _ => "other",
    }
}

fn serialize_inspected_entries(entries: &[InspectedEntry]) -> Vec<HelperEntry> {
    entries
        .iter()
        .map(|e| HelperEntry {
            name_bytes: e.name.as_bytes().to_vec(),
            kind: file_type_to_helper_kind(e.file_type),
            dev: e.dev,
            ino: e.ino,
            mtime_secs: e.mtime_secs,
            mtime_nsec: e.mtime_nsec,
            children: e.children.as_deref().map(serialize_inspected_entries),
        })
        .collect()
}

/// Run the inventory-preserving, raw-byte FD-relative Python helper directly with cooperative
/// `SIGTERM` rollback, unified pipe-drain deadline, process-group supervision, and structured
/// recovery reporting (R2-02 / R16-04 / R17-04 / R17-06 / R17-07 / R18-04 / R18-05).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_fd_relative_helper(
    wrapper: &[&str],
    root_path: &Path,
    rel_path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    kind: FallbackKind,
    inspected_entries: &[InspectedEntry],
    forbid_git: bool,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    mountinfo_path: &Path,
    env: &HashMap<String, String>,
    console: Option<&Console>,
    cancel: Option<&CancelToken>,
) -> Result<(), ProtectedPathError> {
    run_fd_relative_helper_with_timeout(
        wrapper,
        root_path,
        rel_path,
        expected_dev,
        expected_ino,
        expected_mtime_secs,
        expected_mtime_nsec,
        kind,
        inspected_entries,
        forbid_git,
        max_mtime_secs,
        min_age_days,
        mountinfo_path,
        env,
        console,
        cancel,
        PRIV_HELPER_TIMEOUT_SECS,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_fd_relative_helper_with_timeout(
    wrapper: &[&str],
    root_path: &Path,
    rel_path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    kind: FallbackKind,
    inspected_entries: &[InspectedEntry],
    forbid_git: bool,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    mountinfo_path: &Path,
    env: &HashMap<String, String>,
    console: Option<&Console>,
    cancel: Option<&CancelToken>,
    timeout_s: f64,
) -> Result<(), ProtectedPathError> {
    let target_display = root_path.join(rel_path);
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return Err(ProtectedPathError::cancelled(format!(
            "Cleanup cancelled before launching FD-relative helper for {}",
            target_display.display()
        )));
    }
    if !system_bin_exists(PYTHON3_BIN) {
        return Err(ProtectedPathError::io(
            "Refusing fallback deletion: /usr/bin/python3 unavailable for FD-relative helper",
        ));
    }
    if root_path.as_os_str().as_bytes().contains(&0)
        || rel_path.as_os_str().as_bytes().contains(&0)
        || mountinfo_path.as_os_str().as_bytes().contains(&0)
    {
        return Err(ProtectedPathError::policy(
            "Refusing path containing NUL byte",
        ));
    }
    let payload = HelperPayload {
        root_bytes: root_path.as_os_str().as_bytes().to_vec(),
        rel_bytes: rel_path.as_os_str().as_bytes().to_vec(),
        mountinfo_bytes: mountinfo_path.as_os_str().as_bytes().to_vec(),
        expected_dev,
        expected_ino,
        expected_mtime_secs,
        expected_mtime_nsec,
        expected_kind: kind.as_str(),
        forbid_git,
        max_mtime_secs,
        min_age_days,
        entries: serialize_inspected_entries(inspected_entries),
    };
    let payload_json = serde_json::to_vec(&payload).map_err(|e| {
        ProtectedPathError::io(format!("Failed to serialize helper inventory payload: {e}"))
    })?;

    let mut args: Vec<OsString> = Vec::with_capacity(wrapper.len() + 5);
    for w in wrapper {
        args.push(OsString::from(w));
    }
    args.push(OsString::from(PYTHON3_BIN));
    args.push(OsString::from("-I"));
    args.push(OsString::from("-S"));
    args.push(OsString::from("-c"));
    args.push(OsString::from(FD_REL_DELETE_PY));

    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    cmd.process_group(0);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.env_clear();
    cmd.envs(env);

    let mut child = cmd.spawn().map_err(|e| {
        ProtectedPathError::io(format!(
            "Failed to spawn FD-relative fallback helper ({}): {e}",
            Path::new(&args[0]).display()
        ))
    })?;
    let _pgid_guard = cancel.map(|c| c.register_pgid(child.id() as i32));

    // Write JSON stdin on a helper thread and drain stdout/stderr concurrently over bounded mpsc
    // channels so pipe reads NEVER block past the unified deadline even if a grandchild inherits
    // stdout/stderr after the leader exits (R17-06 / R18-05).
    if let Some(mut stdin) = child.stdin.take() {
        let _ = thread::spawn(move || {
            let _ = stdin.write_all(&payload_json);
            let _ = stdin.flush();
        });
    }
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_buf = if let Some(stdout) = child.stdout.take() {
        spawn_bounded_pipe_reader(stdout, stdout_tx)
    } else {
        drop(stdout_tx);
        empty_pipe_capture()
    };
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_buf = if let Some(stderr) = child.stderr.take() {
        spawn_bounded_pipe_reader(stderr, stderr_tx)
    } else {
        drop(stderr_tx);
        empty_pipe_capture()
    };

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.05));
    let mut poll_ms = 2u64;
    let mut cancelled = false;
    let mut timed_out = false;
    let mut forced_sigkill = false;

    let status = loop {
        let now_cancelled = cancel.is_some_and(|c| c.is_cancelled());
        let now_timed_out = Instant::now() >= deadline;
        if now_cancelled || now_timed_out {
            cancelled = now_cancelled;
            timed_out = !now_cancelled && now_timed_out;
            // R18-04: Send cooperative SIGTERM first and allow a bounded grace window so
            // `FD_REL_DELETE_PY` can roll back quarantined entries cleanly and emit its JSON
            // recovery report BEFORE escalating to SIGKILL!
            send_pgid_term(child.id());
            let grace_end = Instant::now() + COOP_SIGTERM_GRACE;
            let mut coop_status = None;
            while Instant::now() < grace_end {
                if let Ok(Some(st)) = child.try_wait() {
                    coop_status = Some(st);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if coop_status.is_none() {
                forced_sigkill = true;
                kill_child_group(&mut child);
            }
            break coop_status;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(20);
            }
            Err(e) => {
                kill_child_group(&mut child);
                return Err(ProtectedPathError::io(format!(
                    "Failed awaiting FD-relative fallback helper ({}): {e}",
                    Path::new(&args[0]).display()
                )));
            }
        }
    };

    // R18-05 / R24-04: Drain stdout/stderr strictly within the unified deadline (or brief
    // post-SIGTERM capture window for cooperative JSON reports), killing any grandchild holding
    // pipes open — and ALWAYS decode any captured stderr recovery report or truncation notice
    // BEFORE reporting a stdout timeout or stdout read error!
    let pipe_deadline = if cancelled || timed_out {
        Instant::now() + Duration::from_millis(100)
    } else {
        deadline
    };
    let pipe_cancel = if cancelled || timed_out { None } else { cancel };
    let stderr_drain = drain_rx_bounded(&stderr_rx, &stderr_buf, pipe_deadline, pipe_cancel);
    let stdout_drain = drain_rx_bounded(&stdout_rx, &stdout_buf, pipe_deadline, pipe_cancel);
    if !matches!(stderr_drain, PipeDrainOutcome::Eof { .. })
        || !matches!(stdout_drain, PipeDrainOutcome::Eof { .. })
    {
        kill_child_group(&mut child);
    }
    finalize_helper_outcome(
        stderr_drain,
        stdout_drain,
        status.is_some_and(|st| st.success()),
        cancelled,
        timed_out,
        forced_sigkill,
        &target_display,
        root_path,
        timeout_s,
        cancel,
        console,
    )
}

/// Finalize the FD-relative helper result after draining stderr and stdout (R18-04 / R23-04 / R24-04):
/// ALWAYS decodes any captured stderr recovery report or truncation notice BEFORE returning a
/// stdout pipe timeout or stdout read error, combining both diagnostics so recovery locations are
/// never discarded!
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_helper_outcome(
    stderr_drain: PipeDrainOutcome,
    stdout_drain: PipeDrainOutcome,
    status_ok: bool,
    cancelled: bool,
    timed_out: bool,
    forced_sigkill: bool,
    target_display: &Path,
    root_path: &Path,
    timeout_s: f64,
    cancel: Option<&CancelToken>,
    console: Option<&Console>,
) -> Result<(), ProtectedPathError> {
    let target_fmt = format_recovery_path(target_display);
    let parent_hint = format_recovery_path(target_display.parent().unwrap_or(root_path));
    let pipe_cancelled = cancel.is_some_and(|c| c.is_cancelled());

    let stdout_issue: Option<String> = match &stdout_drain {
        PipeDrainOutcome::Eof { .. } => None,
        PipeDrainOutcome::TimedOutOrCancelled { .. } => Some(if pipe_cancelled {
            "stdout pipe cancelled while draining".to_string()
        } else {
            format!("stdout pipe timed out after {timeout_s:.1}s waiting for inherited stdio pipe")
        }),
        PipeDrainOutcome::ReadError { err, .. } => Some(format!("stdout read failed: {err}")),
    };
    let stderr_issue: Option<String> = match &stderr_drain {
        PipeDrainOutcome::Eof { .. } => None,
        PipeDrainOutcome::TimedOutOrCancelled { .. } => Some(if pipe_cancelled {
            "stderr pipe cancelled while draining".to_string()
        } else {
            format!("stderr pipe timed out after {timeout_s:.1}s waiting for inherited stdio pipe")
        }),
        PipeDrainOutcome::ReadError { err, .. } => Some(format!("stderr read failed: {err}")),
    };

    // R25-04: Preserve incrementally captured stderr bytes and truncation flag across ALL pipe
    // outcomes (`Eof`, `TimedOutOrCancelled`, `ReadError`) so a grandchild holding stderr open
    // past the deadline NEVER discards an already-written recovery report or truncation notice!
    let (stderr_bytes, stderr_truncated) = match stderr_drain {
        PipeDrainOutcome::Eof { bytes, truncated }
        | PipeDrainOutcome::TimedOutOrCancelled { bytes, truncated }
        | PipeDrainOutcome::ReadError {
            bytes, truncated, ..
        } => (bytes, truncated),
    };
    let stderr_txt = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    let mut pipe_issues: Vec<&str> = Vec::new();
    if let Some(ref e) = stderr_issue {
        pipe_issues.push(e.as_str());
    }
    if let Some(ref e) = stdout_issue {
        pipe_issues.push(e.as_str());
    }
    let extra_pipe_note = if pipe_issues.is_empty() {
        String::new()
    } else {
        format!("; additionally {}", pipe_issues.join("; "))
    };

    if let Some(rep) = parse_helper_recovery_report(&stderr_txt) {
        let decoded_paths = decode_helper_recovery_paths(&rep);
        let q_note = if !decoded_paths.is_empty() {
            format!(" (quarantine recovery path: {})", decoded_paths.join(", "))
        } else {
            String::new()
        };
        let omitted_note = if rep.recovery_paths_omitted > 0 {
            format!(
                " ({} additional recovery path(s) omitted due to report size budget; inspect {parent_hint} for .ai-control-rm-* entries)",
                rep.recovery_paths_omitted
            )
        } else {
            String::new()
        };
        let rb_note = match rep.rolled_back {
            Some(true) => " [quarantine rolled back cleanly]",
            Some(false) => " [quarantine rollback incomplete]",
            None => "",
        };
        let removed_note = rep
            .removed_entries
            .filter(|&n| n > 0)
            .map(|n| format!(" (removed {n} item(s) before abort)"))
            .unwrap_or_default();
        let msg = format!(
            "FD-relative fallback helper {} for {target_fmt}: {}{removed_note}{rb_note}{q_note}{omitted_note}{extra_pipe_note}",
            rep.status, rep.message
        );
        if rep.status == "rollback_failed" || rep.rolled_back == Some(false) {
            return Err(ProtectedPathError::rollback_failed(msg));
        }
        if rep.status == "cancelled" || cancelled || pipe_cancelled {
            return Err(ProtectedPathError::cancelled(msg));
        }
        return Err(ProtectedPathError::io(msg));
    }

    if stderr_truncated && (cancelled || timed_out || !pipe_issues.is_empty() || !status_ok) {
        let trunc_msg = format!(
            "FD-relative fallback helper stderr output truncated at {HELPER_STDIO_CAP_BYTES} bytes for {target_fmt}; inspect {parent_hint} for any .ai-control-rm-* staging entry{extra_pipe_note}"
        );
        if cancelled || pipe_cancelled {
            return Err(ProtectedPathError::cancelled(trunc_msg));
        }
        return Err(ProtectedPathError::rollback_failed(trunc_msg));
    }

    if !cancelled && !timed_out && !pipe_issues.is_empty() {
        let detail = pipe_issues.join("; ");
        let stderr_suffix = if !stderr_txt.is_empty() {
            format!(" (stderr: {stderr_txt})")
        } else {
            String::new()
        };
        if stderr_txt.contains("quarantine rollback failed")
            || stderr_txt.contains("quarantine rollback refused")
        {
            return Err(ProtectedPathError::rollback_failed(format!(
                "FD-relative fallback helper stdio error for {target_fmt}: {detail}{stderr_suffix}"
            )));
        }
        if pipe_cancelled {
            return Err(ProtectedPathError::cancelled(format!(
                "FD-relative fallback helper cancelled while draining stdio for {target_fmt}: {detail}{stderr_suffix}"
            )));
        }
        return Err(ProtectedPathError::io(format!(
            "FD-relative fallback helper stdio error for {target_fmt}: {detail}{stderr_suffix}"
        )));
    }

    if cancelled {
        let suffix = if forced_sigkill {
            format!(
                " (SIGKILL required after cooperative SIGTERM grace; inspect {parent_hint} for any .ai-control-rm-* staging entry)"
            )
        } else {
            String::new()
        };
        return Err(ProtectedPathError::cancelled(format!(
            "FD-relative fallback helper cancelled for {target_fmt}{suffix}"
        )));
    }
    if timed_out {
        let suffix = if forced_sigkill {
            format!(
                " (SIGKILL required after cooperative SIGTERM grace; inspect {parent_hint} for any .ai-control-rm-* staging entry)"
            )
        } else {
            String::new()
        };
        return Err(ProtectedPathError::io(format!(
            "FD-relative fallback helper timed out after {:.1}s for {target_fmt}{suffix}",
            timeout_s
        )));
    }

    if !status_ok {
        if let Some(c) = console {
            c.log_only(&format!(
                "FD-relative helper refused {target_fmt}: {stderr_txt}"
            ));
        }
        let msg = format!("FD-relative fallback deletion refused for {target_fmt}: {stderr_txt}");
        if stderr_txt.contains("quarantine rollback failed")
            || stderr_txt.contains("quarantine rollback refused")
        {
            return Err(ProtectedPathError::rollback_failed(msg));
        }
        if stderr_txt.contains("Partial cleanup failure") {
            return Err(ProtectedPathError::with_kind(
                CleanerErrorKind::PartialRemoval,
                msg,
            ));
        }
        return Err(ProtectedPathError::io(msg));
    }
    Ok(())
}

fn assert_allowed_privileged_root(root_path: &Path) -> Result<(), ProtectedPathError> {
    let ok = PRIVILEGED_CLEANER_ROOTS
        .iter()
        .any(|r| root_path == Path::new(r));
    if !ok {
        return Err(ProtectedPathError::policy(format!(
            "Refusing privileged deletion outside allowlisted system cache roots: {}",
            root_path.display()
        )));
    }
    Ok(())
}

/// Privileged single-file/symlink removal preserving FD-relative `(dev, ino, mtime)` pinning,
/// integer `max_mtime_secs` age cutoff, parent-FD quarantine, cancellation, and raw bytes
/// (R2-02 / R16-04 / R17-04 / R17-06 / R18-04).
#[allow(clippy::too_many_arguments)]
pub(crate) fn remove_privileged_file<Fd: AsFd>(
    parent_fd: Fd,
    root_path: &Path,
    rel_path: &Path,
    verified_path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    is_link: bool,
    est: u64,
    env: &HashMap<String, String>,
    console: &Console,
    cancel: &CancelToken,
) -> Result<(bool, u64, String), ProtectedPathError> {
    assert_allowed_privileged_root(root_path)?;
    let parent_expected = verified_path.parent().unwrap_or(root_path);
    verify_fd_matches_path(parent_fd, parent_expected)?;
    assert_no_mount_boundary(root_path, verified_path)?;
    let kind = if is_link {
        FallbackKind::Link
    } else {
        FallbackKind::File
    };
    run_fd_relative_helper(
        &[SUDO_BIN, "-n", "--"],
        root_path,
        rel_path,
        expected_dev,
        expected_ino,
        expected_mtime_secs,
        expected_mtime_nsec,
        kind,
        &[],
        false,
        max_mtime_secs,
        min_age_days,
        Path::new("/proc/self/mountinfo"),
        env,
        Some(console),
        Some(cancel),
    )?;
    Ok((
        true,
        est,
        format!("removed {} ({})", verified_path.display(), fmt_bytes(est)),
    ))
}

/// Privileged directory removal preserving the complete inspected inventory, integer
/// `max_mtime_secs` age cutoff, whole-tree preflight, parent-FD quarantine, cancellation, and raw
/// bytes (R2-02 / R16-04 / R17-04 / R17-06 / R18-04).
#[allow(clippy::too_many_arguments)]
pub(crate) fn remove_privileged_dir<Fd: AsFd>(
    target_fd: Fd,
    root_path: &Path,
    rel_path: &Path,
    verified_path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    inspected_entries: &[InspectedEntry],
    forbid_git: bool,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    est: u64,
    env: &HashMap<String, String>,
    console: &Console,
    cancel: &CancelToken,
) -> Result<(bool, u64, String), ProtectedPathError> {
    assert_allowed_privileged_root(root_path)?;
    verify_fd_matches_path(target_fd, verified_path)?;
    assert_no_mount_boundary(root_path, verified_path)?;
    run_fd_relative_helper(
        &[SUDO_BIN, "-n", "--"],
        root_path,
        rel_path,
        expected_dev,
        expected_ino,
        expected_mtime_secs,
        expected_mtime_nsec,
        FallbackKind::Dir,
        inspected_entries,
        forbid_git,
        max_mtime_secs,
        min_age_days,
        Path::new("/proc/self/mountinfo"),
        env,
        Some(console),
        Some(cancel),
    )?;
    Ok((
        true,
        est,
        format!("removed {} ({})", verified_path.display(), fmt_bytes(est)),
    ))
}

/// Podman rootless subuid fallback removal preserving the complete inspected inventory, whole-tree
/// preflight, parent-FD quarantine, cancellation, and raw bytes (R2-02 / R16-04 / R17-06 / R18-04).
#[allow(clippy::too_many_arguments)]
pub(crate) fn remove_via_podman_unshare(
    root_path: &Path,
    rel_path: &Path,
    verified_path: &Path,
    expected_dev: u64,
    expected_ino: u64,
    expected_mtime_secs: i64,
    expected_mtime_nsec: u64,
    inspected_entries: &[InspectedEntry],
    forbid_git: bool,
    max_mtime_secs: Option<i64>,
    min_age_days: Option<f64>,
    est: u64,
    env: &HashMap<String, String>,
    console: &Console,
    cancel: &CancelToken,
) -> Result<(bool, u64, String), ProtectedPathError> {
    let _ = OsStr::new(PODMAN_BIN);
    run_fd_relative_helper(
        &[PODMAN_BIN, "unshare", "--"],
        root_path,
        rel_path,
        expected_dev,
        expected_ino,
        expected_mtime_secs,
        expected_mtime_nsec,
        FallbackKind::Dir,
        inspected_entries,
        forbid_git,
        max_mtime_secs,
        min_age_days,
        Path::new("/proc/self/mountinfo"),
        env,
        Some(console),
        Some(cancel),
    )?;
    Ok((
        true,
        est,
        format!(
            "removed via podman unshare {} ({})",
            verified_path.display(),
            fmt_bytes(est)
        ),
    ))
}
