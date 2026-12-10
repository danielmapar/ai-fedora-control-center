//! Atomic JSON configuration persistence for `ai-controld`.

use crate::protocol::DaemonConfig;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct ConfigStore {
    path: PathBuf,
    pub data: DaemonConfig,
}

impl ConfigStore {
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let data = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<DaemonConfig>(&s).ok())
            .unwrap_or_default();
        Self { path, data }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create_dir_all {} failed: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&self.data)
            .map_err(|e| format!("serialize config failed: {e}"))?;
        let tmp = self.path.with_extension("json.tmp");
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
            format!(
                "rename {} -> {} failed: {e}",
                tmp.display(),
                self.path.display()
            )
        })?;
        Ok(())
    }
}
