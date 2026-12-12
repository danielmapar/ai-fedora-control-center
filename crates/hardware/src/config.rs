//! Atomic JSON configuration persistence for `ai-controld`.

use crate::protocol::DaemonConfig;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct ConfigStore {
    path: PathBuf,
    pub data: DaemonConfig,
    pub load_error: Option<String>,
    pub last_error: Option<String>,
}

impl ConfigStore {
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut load_error = None;
        let data = match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<DaemonConfig>(&raw) {
                Ok(cfg) => cfg,
                Err(e) => {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let quarantine = PathBuf::from(format!("{}.corrupt.{ts}", path.display()));
                    let q_note = match fs::rename(&path, &quarantine) {
                        Ok(()) => format!(" (quarantined to {})", quarantine.display()),
                        Err(re) => format!(" (quarantine rename failed: {re})"),
                    };
                    let msg = format!(
                        "corrupt config at {}: {e}{q_note}; using defaults",
                        path.display()
                    );
                    eprintln!("[ai-controld] warning: {msg}");
                    load_error = Some(msg);
                    DaemonConfig::default()
                }
            },
            Err(e) if e.kind() == ErrorKind::NotFound => DaemonConfig::default(),
            Err(e) => {
                let msg = format!("read config {} failed: {e}; using defaults", path.display());
                eprintln!("[ai-controld] warning: {msg}");
                load_error = Some(msg);
                DaemonConfig::default()
            }
        };
        Self {
            path,
            data,
            load_error,
            last_error: None,
        }
    }

    /// Create an in-memory default store without reading or modifying any config on disk.
    /// Used when safe mode (`ai_control.safe=1` or `/etc/ai-control-safe`) is active.
    pub fn new_safe_default(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            data: DaemonConfig::default(),
            load_error: None,
            last_error: None,
        }
    }

    pub fn active_error(&self) -> Option<&str> {
        self.last_error.as_deref().or(self.load_error.as_deref())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save(&mut self) -> Result<(), String> {
        let res = self.save_inner();
        match &res {
            Ok(()) => self.last_error = None,
            Err(e) => {
                eprintln!("[ai-controld] error saving config: {e}");
                self.last_error = Some(e.clone());
            }
        }
        res
    }

    fn save_inner(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create_dir_all {} failed: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&self.data)
            .map_err(|e| format!("serialize config failed: {e}"))?;
        let tmp = PathBuf::from(format!("{}.tmp.{}", self.path.display(), std::process::id()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("open {} failed: {e}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("write {} failed: {e}", tmp.display()))?;
        drop(f);
        fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!(
                "rename {} -> {} failed: {e}",
                tmp.display(),
                self.path.display()
            )
        })?;
        // Best-effort parent directory fsync for crash-safe atomic rename.
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
            && let Ok(dir) = fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}
