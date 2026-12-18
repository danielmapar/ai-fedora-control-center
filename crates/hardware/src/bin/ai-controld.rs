//! `ai-controld`: pure Rust privileged hardware, AlienFX RGB, and kernel speed daemon.

use ai_control_hardware::engine::ControlEngine;
use ai_control_hardware::hardware::{Hardware, SysfsRoots};
use ai_control_hardware::protocol::{DEFAULT_CONFIG_PATH, DEFAULT_SOCKET_PATH, VERSION};
use ai_control_hardware::server::SocketServer;
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;

static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_signal(_sig: libc::c_int) {
    let fd = WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is a valid non-blocking pipe fd.
        unsafe {
            let _ = libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "ai-controld",
    version = VERSION,
    about = "Ultra-fast pure Rust fan RPM/boost, uncapped watt, AlienFX RGB, and kernel speed daemon"
)]
struct Args {
    #[arg(long, env = "AI_CONTROL_SOCK", default_value = DEFAULT_SOCKET_PATH)]
    socket: PathBuf,

    #[arg(long, env = "AI_CONTROL_CONFIG", default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    #[arg(long, default_value = "wheel")]
    group: String,

    #[arg(long)]
    dry_run: bool,

    /// Restore boot-captured hardware defaults from `/run/ai-control/boot-defaults.json` and exit.
    /// Invoked by systemd `ExecStopPost` so even SIGKILL/crash stops never leave clamps active.
    #[arg(long)]
    restore_defaults: bool,

    /// Force GPU factory power restoration during `--restore-defaults` even if no daemon GPU
    /// modification obligation was recorded for this boot (`R10-01`).
    #[arg(long)]
    force_gpu: bool,
}

fn install_signal_handlers() {
    // SAFETY: `handle_signal` only performs an atomic load and async-signal-safe `write(2)`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn main() {
    let args = Args::parse();

    if args.restore_defaults {
        let roots = SysfsRoots::default();
        match Hardware::restore_boot_defaults_from_disk_opts(roots, args.dry_run, args.force_gpu) {
            Ok(true) => eprintln!("[ai-controld] restored boot-captured hardware defaults"),
            Ok(false) => {}
            Err(e) => {
                eprintln!("[ai-controld] error restoring boot defaults: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let server = match SocketServer::bind(
        &args.socket,
        if args.group.is_empty() {
            None
        } else {
            Some(args.group.as_str())
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[ai-controld] failed to bind socket: {e}");
            std::process::exit(1);
        }
    };

    WAKE_WRITE_FD.store(server.wake_fd(), Ordering::SeqCst);
    install_signal_handlers();

    // The simulator must never read or replace the live daemon's recovery
    // evidence. Keep its verified baseline for the lifetime of this process.
    let mut roots = SysfsRoots::default();
    let _sandbox = if args.dry_run {
        let dir = tempfile::tempdir().unwrap_or_else(|e| {
            eprintln!("[ai-controld] could not isolate dry-run state: {e}");
            std::process::exit(1);
        });
        roots.boot_defaults_path = dir.path().join("boot-defaults.json");
        Some(dir)
    } else {
        None
    };
    let engine = ControlEngine::new(roots, &args.config, args.dry_run);
    let eng_loop = Arc::clone(&engine);
    let control_thread = thread::Builder::new()
        .name("ac-control".into())
        .spawn(move || eng_loop.run_loop())
        .expect("spawn control thread");

    eprintln!(
        "[ai-controld] v{VERSION} listening on {} (dry_run={})",
        args.socket.display(),
        args.dry_run
    );

    let run_res = server.run(Arc::clone(&engine));

    WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
    engine.stop();
    let _ = control_thread.join();
    engine.restore_on_shutdown();

    if let Err(e) = run_res {
        eprintln!("[ai-controld] fatal server loop error: {e}");
        std::process::exit(1);
    }
    eprintln!("[ai-controld] shutting down cleanly");
}
