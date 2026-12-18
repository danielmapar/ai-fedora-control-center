//! Configure one persistent systemd user timer. No polling process or elevated access.
#![forbid(unsafe_code)]
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};
use tempfile::NamedTempFile;

const TIMER: &str = "ai-control-update.timer";
const DEFAULT: &str = "09:00";
const HEADER: &str = "# Managed by ai-control-schedule";
const HELP: &str = "Usage: ai-control-schedule [status | daily HH:MM | off]";

fn valid_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit)
        && &b[..2] < b"24"
        && &b[3..] < b"60"
}

fn timer_text(time: &str) -> String {
    format!(
        "{HEADER}\n[Unit]\nDescription=AI Control Center daily updates\n\n[Timer]\nOnCalendar=*-*-* {time}:00\nPersistent=true\nAccuracySec=1s\n\n[Install]\nWantedBy=timers.target\n"
    )
}

fn read_timer(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_file() || meta.len() > 4096 => {
            return Err(io::Error::other("Unexpected timer file"));
        }
        _ => {}
    }
    let text = fs::read_to_string(path)?;
    let time = text
        .lines()
        .find_map(|line| line.strip_prefix("OnCalendar=*-*-* "))
        .and_then(|s| s.strip_suffix(":00"))
        .filter(|s| valid_time(s));
    match time {
        Some(s) if text == timer_text(s) => Ok(Some(s.to_owned())),
        _ => Err(io::Error::other("Refusing to replace a customized timer")),
    }
}

fn save(path: &Path, time: &str) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(timer_text(time).as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn ctl(args: &[&str]) -> io::Result<String> {
    let output = Command::new("systemctl")
        .args(["--user", "--no-pager"])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "systemctl --user {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn state(time: Option<&str>) -> io::Result<Value> {
    let properties = if time.is_some() {
        ctl(&[
            "show",
            TIMER,
            "--property=ActiveState,UnitFileState,NextElapseUSecRealtime",
        ])?
    } else {
        String::new()
    };
    let enabled = properties.lines().any(|s| s == "UnitFileState=enabled");
    let active = properties.lines().any(|s| s == "ActiveState=active");
    let next = properties
        .lines()
        .find_map(|s| s.strip_prefix("NextElapseUSecRealtime="));
    Ok(json!({"time": time.unwrap_or(DEFAULT), "enabled": enabled, "active": active, "next": next}))
}

fn arm(path: &Path, time: &str) -> io::Result<Value> {
    save(path, time)?;
    ctl(&["daemon-reload"])?;
    ctl(&["enable", TIMER])?;
    ctl(&["restart", TIMER])?;
    let current = state(Some(time))?;
    if current["active"] != true || current["enabled"] != true {
        return Err(io::Error::other("Timer did not activate"));
    }
    Ok(current)
}

fn configure(args: &[&str]) -> io::Result<Value> {
    let desired = match args {
        [] | ["status"] | ["off"] => None,
        ["daily", time] if valid_time(time) => Some(*time),
        _ => return Err(io::Error::other(HELP)),
    };
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("HOME unavailable"))?;
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let dir = config.join("systemd/user");
    fs::create_dir_all(&dir)?;
    let lock = fs::File::open(&dir)?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| io::Error::other("Schedule is busy"))?;
    let path = dir.join(TIMER);
    let previous = read_timer(&path)?;
    let old = state(previous.as_deref())?;
    if args == ["off"] {
        if previous.is_some() {
            ctl(&["disable", "--now", TIMER])?;
            let after = state(previous.as_deref())?;
            if after["active"] != false || after["enabled"] != false {
                return Err(io::Error::other("Timer is still active"));
            }
            return Ok(after);
        }
        return Ok(old);
    }
    let Some(time) = desired else { return Ok(old) };
    if old["active"] == true && old["enabled"] == true && old["time"] == time {
        return Ok(old);
    }
    if !home.join(".local/bin/ai-control-updater").is_file() {
        return Err(io::Error::other(
            "Install AI Control Center before enabling automatic updates",
        ));
    }
    match arm(&path, time) {
        Ok(current) => Ok(current),
        Err(e) => {
            // Leave the previous schedule in place on a failed edit.
            if let Some(prev) = previous {
                save(&path, &prev)?;
            } else {
                let _ = ctl(&["disable", "--now", TIMER]);
                fs::remove_file(&path)?;
            }
            ctl(&["daemon-reload"])?;
            if old["enabled"] == true {
                ctl(&["enable", TIMER])?;
                if old["active"] == true {
                    ctl(&["restart", TIMER])?;
                }
            } else if path.exists() {
                ctl(&["disable", "--now", TIMER])?;
            }
            Err(e)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    if matches!(args.as_slice(), ["--help" | "-h"]) {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match configure(&args) {
        Ok(state) => {
            println!("{state}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_minute_and_boundaries() {
        for h in 0..=25 {
            for m in 0..=61 {
                assert_eq!(valid_time(&format!("{h:02}:{m:02}")), h < 24 && m < 60);
            }
        }
        for invalid in [
            "",
            "9:15",
            "-1:10",
            "00:60",
            "00:00:00",
            "daily",
            "07:00\n",
            "00:00\nExecStart=bad",
            "é:00",
        ] {
            assert!(!valid_time(invalid));
        }
    }
    #[test]
    fn refuse_foreign_units_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(TIMER);
        assert_eq!(read_timer(&file).unwrap(), None);
        save(&file, "23:59").unwrap();
        assert_eq!(read_timer(&file).unwrap().as_deref(), Some("23:59"));
        fs::write(&file, timer_text("12:30") + "Other=override\n").unwrap();
        assert!(read_timer(&file).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_timer(&link).is_err());
    }
}
