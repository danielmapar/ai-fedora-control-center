use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{FileType, fstat};
use rustix::process::{Pid, Signal, kill_process_group};
use std::collections::HashSet;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Shared global concurrency budget (counting semaphore) covering ALL leaf subprocesses
/// and network operations across top-level AND nested tasks (`io_join`, Podman, Git, Btrfs, HTTP)
/// so actual peak concurrency NEVER exceeds `--workers` (R2-13).
/// Only leaf operations hold a `BudgetPermit` (never parent orchestrators), guaranteeing zero deadlock.
pub struct ConcurrencyBudget {
    max_permits: usize,
    in_use: Mutex<usize>,
    cvar: Condvar,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl ConcurrencyBudget {
    pub fn new(max_permits: usize) -> Arc<Self> {
        Arc::new(Self {
            max_permits: max_permits.max(1),
            in_use: Mutex::new(0),
            cvar: Condvar::new(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        })
    }

    pub fn max_permits(&self) -> usize {
        self.max_permits
    }

    #[cfg(test)]
    pub fn peak_concurrent(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// Acquire a leaf permit, waking promptly if `cancel` is triggered.
    /// Returns `None` iff `cancel` became true before a permit was acquired.
    pub fn acquire(&self, cancel: Option<&CancelToken>) -> Option<BudgetPermit<'_>> {
        let mut g = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while *g >= self.max_permits {
            if cancel.is_some_and(|c| c.is_cancelled()) {
                return None;
            }
            if cancel.is_some() {
                let (next_g, _) = self
                    .cvar
                    .wait_timeout(g, Duration::from_millis(25))
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
            } else {
                g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        }
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return None;
        }
        *g += 1;
        drop(g);
        let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(cur, Ordering::SeqCst);
        Some(BudgetPermit { budget: self })
    }
}

pub struct BudgetPermit<'a> {
    budget: &'a ConcurrencyBudget,
}

impl Drop for BudgetPermit<'_> {
    fn drop(&mut self) {
        self.budget.active.fetch_sub(1, Ordering::SeqCst);
        let mut g = self.budget.in_use.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.saturating_sub(1);
        self.budget.cvar.notify_one();
    }
}

/// Cooperative cancellation token + active child PGID registry.
/// When triggered by SIGTERM, SIGINT, or stdout BrokenPipe, immediately signals all active
/// child process groups so closing the GNOME popover leaves zero orphan subprocesses.
pub struct CancelToken {
    cancelled: AtomicBool,
    broken_pipe: AtomicBool,
    active_pgids: Mutex<HashSet<i32>>,
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            broken_pipe: AtomicBool::new(false),
            active_pgids: Mutex::new(HashSet::new()),
        })
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn is_broken_pipe(&self) -> bool {
        self.broken_pipe.load(Ordering::Acquire)
    }

    pub fn trigger(&self) {
        let was_set = self.cancelled.swap(true, Ordering::SeqCst);
        if !was_set {
            self.signal_active_groups(Signal::TERM);
        }
    }

    pub fn trigger_broken_pipe(&self) {
        self.broken_pipe.store(true, Ordering::SeqCst);
        self.trigger();
    }

    #[cfg(test)]
    pub fn active_pgid_count(&self) -> usize {
        self.active_pgids.lock().map(|g| g.len()).unwrap_or(0)
    }

    fn signal_active_groups(&self, sig: Signal) {
        let pgids: Vec<i32> = self
            .active_pgids
            .lock()
            .map(|g| g.iter().copied().collect())
            .unwrap_or_default();
        for raw in pgids {
            if let Some(pgid) = Pid::from_raw(raw) {
                let _ = kill_process_group(pgid, sig);
            }
        }
    }

    pub fn register_pgid(&self, pgid: i32) -> PgidGuard<'_> {
        if let Ok(mut g) = self.active_pgids.lock() {
            g.insert(pgid);
        }
        if self.is_cancelled()
            && let Some(p) = Pid::from_raw(pgid)
        {
            let _ = kill_process_group(p, Signal::TERM);
        }
        PgidGuard { token: self, pgid }
    }
}

pub struct PgidGuard<'a> {
    token: &'a CancelToken,
    pgid: i32,
}

impl Drop for PgidGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.token.active_pgids.lock() {
            g.remove(&self.pgid);
        }
    }
}

/// RAII watcher thread that listens for SIGTERM/SIGINT (via safe signal-hook pipe)
/// and optional stdout pipe hangup (`POLLERR`), triggering `CancelToken` with 0% idle CPU.
pub struct CancelWatcherGuard {
    stop_tx: Option<UnixStream>,
    sig_ids: Vec<signal_hook::SigId>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for CancelWatcherGuard {
    fn drop(&mut self) {
        for id in self.sig_ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
        if let Some(mut tx) = self.stop_tx.take() {
            let _ = tx.write_all(&[1]);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn install_cancel_watcher(
    cancel: Arc<CancelToken>,
    watch_stdout_pipe: bool,
) -> CancelWatcherGuard {
    let Ok((sig_rx, sig_tx)) = UnixStream::pair() else {
        return CancelWatcherGuard {
            stop_tx: None,
            sig_ids: Vec::new(),
            handle: None,
        };
    };
    let Ok((stop_rx, stop_tx)) = UnixStream::pair() else {
        return CancelWatcherGuard {
            stop_tx: None,
            sig_ids: Vec::new(),
            handle: None,
        };
    };
    let _ = sig_rx.set_nonblocking(true);
    let _ = sig_tx.set_nonblocking(true);
    let _ = stop_rx.set_nonblocking(true);
    let _ = stop_tx.set_nonblocking(true);

    let mut sig_ids = Vec::new();
    if let Ok(tx_term) = sig_tx.try_clone()
        && let Ok(id) =
            signal_hook::low_level::pipe::register(signal_hook::consts::SIGTERM, tx_term)
    {
        sig_ids.push(id);
    }
    if let Ok(id) = signal_hook::low_level::pipe::register(signal_hook::consts::SIGINT, sig_tx) {
        sig_ids.push(id);
    }

    let stdout_is_fifo = watch_stdout_pipe
        && fstat(io::stdout())
            .map(|st| FileType::from_raw_mode(st.st_mode) == FileType::Fifo)
            .unwrap_or(false);

    let handle = thread::Builder::new()
        .name("ac-cancel-watch".to_string())
        .spawn(move || {
            let stdout_handle = io::stdout();
            loop {
                let mut fds = Vec::with_capacity(3);
                fds.push(PollFd::new(&sig_rx, PollFlags::IN));
                fds.push(PollFd::new(&stop_rx, PollFlags::IN));
                if stdout_is_fifo {
                    fds.push(PollFd::new(&stdout_handle, PollFlags::empty()));
                }
                match poll(&mut fds, None) {
                    Ok(_) => {
                        if !fds[1].revents().is_empty() {
                            break;
                        }
                        if !fds[0].revents().is_empty() {
                            cancel.trigger();
                            break;
                        }
                        if stdout_is_fifo && !fds[2].revents().is_empty() {
                            cancel.trigger_broken_pipe();
                            break;
                        }
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => break,
                }
            }
        })
        .ok();

    CancelWatcherGuard {
        stop_tx: Some(stop_tx),
        sig_ids,
        handle,
    }
}
