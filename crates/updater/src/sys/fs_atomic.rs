use crate::sys::tmp_tag;
use rustix::fs::OFlags;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Normalize parent directory so bare relative filenames (e.g. `report.json`, where
/// `Path::parent()` returns `Some("")`) resolve cleanly to `.` instead of failing with ENOENT.
pub fn resolve_output_parent(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Create an application-owned private state/cache/log directory with mode `0o700`, refusing symlinks.
/// Do NOT call this on user-selected output directories (use `prepare_user_output_dir` instead).
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Refusing symlink state directory: {}", dir.display()),
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Expected directory at {}", dir.display()),
            ));
        }
    } else {
        fs::create_dir_all(dir)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Prepare a user-selected output parent directory WITHOUT mutating permissions on existing dirs (R2-07).
fn prepare_user_output_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            // Allow symlinked well-known dir only if it resolves to an actual directory,
            // while never chmod'ing it.
            let target_meta = fs::metadata(dir)?;
            if !target_meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Expected directory at {}", dir.display()),
                ));
            }
            return Ok(());
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Expected directory at {}", dir.display()),
            ));
        }
        return Ok(());
    }
    fs::create_dir_all(dir)
}

/// Open a private append-only file (`0o600`, `O_NOFOLLOW`) enforcing permissions even under permissive umasks.
/// When `enforce_private_parent` is true (app-owned dirs), enforces `0o700` on parent;
/// when false (user-selected paths), leaves existing parent permissions untouched (R2-07).
pub fn open_private_append_file_in_dir(
    path: &Path,
    enforce_private_parent: bool,
) -> io::Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing symlink log/state destination: {}", path.display()),
        ));
    }
    let parent = resolve_output_parent(path);
    if enforce_private_parent {
        ensure_private_dir(&parent)?;
    } else {
        prepare_user_output_dir(&parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(test)]
pub fn open_private_append_file(path: &Path) -> io::Result<File> {
    open_private_append_file_in_dir(path, true)
}

fn write_private_atomic_impl(
    path: &Path,
    bytes: &[u8],
    enforce_private_parent: bool,
) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing symlink destination: {}", path.display()),
        ));
    }
    let parent = resolve_output_parent(path);
    if enforce_private_parent {
        ensure_private_dir(&parent)?;
    } else {
        prepare_user_output_dir(&parent)?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("state");
    let tmp = parent.join(format!(".{name}.{}.tmp", tmp_tag()));
    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Atomically write an app-owned private state/cache file (`0o600` file in `0o700` app dir, `O_NOFOLLOW`).
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_atomic_impl(path, bytes, true)
}

/// Atomically write a `0o600` output file into a user-selected directory WITHOUT mutating
/// existing parent directory permissions (`0o755` stays `0o755`) and supporting bare relative names (R2-07).
pub fn write_private_file_in_user_dir(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_atomic_impl(path, bytes, false)
}

#[derive(Debug, Default)]
pub struct YamlManifest {
    pub fields: HashMap<String, String>,
    pub files: Vec<HashMap<String, String>>,
}

pub fn parse_simple_yaml_manifest(text: &str) -> YamlManifest {
    let mut out = YamlManifest::default();
    let mut in_files = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let stripped = line.trim();
        if indent == 0 {
            in_files = false;
            if stripped == "files:" {
                in_files = true;
            } else if let Some((k, v)) = stripped.split_once(':') {
                out.fields.insert(
                    k.trim().to_string(),
                    v.trim().trim_matches('\'').trim_matches('"').to_string(),
                );
            }
        } else if in_files {
            if let Some(rest) = stripped.strip_prefix("- ") {
                let mut cur = HashMap::new();
                if let Some((k, v)) = rest.trim().split_once(':') {
                    cur.insert(
                        k.trim().to_string(),
                        v.trim().trim_matches('\'').trim_matches('"').to_string(),
                    );
                }
                out.files.push(cur);
            } else if let Some((k, v)) = stripped.split_once(':')
                && let Some(last) = out.files.last_mut()
            {
                last.insert(
                    k.trim().to_string(),
                    v.trim().trim_matches('\'').trim_matches('"').to_string(),
                );
            }
        }
    }
    out
}

pub fn read_asar_package_version(asar_path: &Path) -> Option<String> {
    let mut f = File::open(asar_path).ok()?;
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr).ok()?;
    let json_size = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    if json_size == 0 || json_size > 32 * 1024 * 1024 {
        return None;
    }
    let mut json_buf = vec![0u8; json_size];
    f.read_exact(&mut json_buf).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&json_buf).ok()?;
    let pkg = val.get("files")?.get("package.json")?;
    let offset: u64 = pkg.get("offset")?.as_str()?.parse().ok()?;
    let size = pkg.get("size")?.as_u64()? as usize;
    if size > 1024 * 1024 {
        return None;
    }
    let header_base = 8u64 + u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    f.seek(SeekFrom::Start(header_base + offset)).ok()?;
    let mut pbuf = vec![0u8; size];
    f.read_exact(&mut pbuf).ok()?;
    let pj: serde_json::Value = serde_json::from_slice(&pbuf).ok()?;
    pj.get("version")?.as_str().map(String::from)
}

pub fn atomic_symlink(target: &Path, link_path: &Path) -> io::Result<()> {
    if let Some(p) = link_path.parent() {
        fs::create_dir_all(p)?;
    }
    let name = link_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("link");
    let tmp = link_path.with_file_name(format!(".{name}.link.{}", tmp_tag()));
    if fs::symlink_metadata(&tmp).is_ok() {
        let _ = fs::remove_file(&tmp);
    }
    symlink(target, &tmp)?;
    fs::rename(&tmp, link_path)?;
    Ok(())
}

pub fn atomic_replace_file(src: &Path, dest: &Path, mode: u32) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing symlink destination: {}", dest.display()),
        ));
    }
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("bin");
    let tmp = dest.with_file_name(format!(".{name}.new.{}", tmp_tag()));
    let res = (|| -> io::Result<()> {
        let mut src_f = File::open(src)?;
        let mut dst_f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&tmp)?;
        io::copy(&mut src_f, &mut dst_f)?;
        dst_f.set_permissions(fs::Permissions::from_mode(mode))?;
        dst_f.sync_all()?;
        drop(dst_f);
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn cleanup_owned_staging_dir(path: &Path) -> Result<(), String> {
    if !path.exists() || path.is_symlink() || !path.is_dir() {
        return Ok(());
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !(name.starts_with(".upd-")
        || name.contains(".bak.")
        || name.contains(".new.")
        || name.contains(".stage."))
    {
        return Err(format!(
            "Refusing non-staging directory removal: {}",
            path.display()
        ));
    }
    fs::remove_dir_all(path).map_err(|e| e.to_string())
}

pub fn atomic_swap_dir<F>(
    staged_dir: &Path,
    target_dir: &Path,
    verify_fn: Option<F>,
) -> Result<(), String>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    if staged_dir.is_symlink() || target_dir.is_symlink() {
        return Err("atomic_swap_dir refuses symlink staged_dir or target_dir".to_string());
    }
    let sp = staged_dir
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .ok_or_else(|| "invalid staged_dir parent".to_string())?;
    let tp = target_dir
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .ok_or_else(|| "invalid target_dir parent".to_string())?;
    if sp != tp {
        return Err("staged_dir and target_dir must share the same parent directory".to_string());
    }
    let tag = tmp_tag();
    let tname = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("target");
    let backup = tp.join(format!(".upd-{tname}.bak.{tag}"));
    let failed_staging = tp.join(format!(".upd-{tname}.failed.{tag}"));
    if backup.exists() {
        return Err(format!("Backup path already exists: {}", backup.display()));
    }
    let had_target = target_dir.exists();
    if had_target {
        fs::rename(target_dir, &backup).map_err(|e| e.to_string())?;
    }
    let res = (|| -> Result<(), String> {
        fs::rename(staged_dir, target_dir).map_err(|e| e.to_string())?;
        if let Some(vf) = verify_fn {
            vf(target_dir)?;
        }
        Ok(())
    })();
    if let Err(err) = res {
        if target_dir.exists() && !target_dir.is_symlink() {
            let _ = fs::rename(target_dir, &failed_staging);
            let _ = cleanup_owned_staging_dir(&failed_staging);
        }
        if had_target && backup.exists() {
            let _ = fs::rename(&backup, target_dir);
        }
        return Err(err);
    }
    if had_target && backup.exists() {
        let _ = cleanup_owned_staging_dir(&backup);
    }
    Ok(())
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&sp)?;
            symlink(target, &dp)?;
        } else if meta.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}
