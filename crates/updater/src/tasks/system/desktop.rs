use crate::ctx::{RunContext, snip};
use crate::model::{EGO_ALLOWED_HOSTS, EGO_INFO_URL, Status, TaskResult};
use crate::paths::{
    FLATPAK_BIN, GNOME_EXTENSIONS_BIN, GNOME_SHELL_BIN, SUDO_BIN, system_bin_exists,
};
use crate::sys::{percent_encode_segment, run_bounded_pool};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Strict EGO extension UUID validation: `^[A-Za-z0-9._@-]+$`, rejecting `/`, `\`, `..`, and leading `.`.
pub fn is_valid_ego_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid.len() <= 128
        && !uuid.starts_with('.')
        && !uuid.contains("..")
        && uuid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
}

fn flatpak_scope_dir(ctx: &RunContext, is_sys: bool) -> PathBuf {
    if is_sys {
        PathBuf::from("/var/lib/flatpak")
    } else {
        ctx.hp.local_share.join("flatpak")
    }
}

fn flatpak_scope_has_refs(base: &Path) -> bool {
    for sub in ["app", "runtime"] {
        if let Ok(mut rd) = fs::read_dir(base.join(sub))
            && rd.next().is_some()
        {
            return true;
        }
    }
    false
}

fn flatpak_summary_is_fresh(base: &Path, max_age_secs: u64) -> bool {
    let now = std::time::SystemTime::now();
    for cand in [base.join("repo/summaries"), base.join("repo/tmp")] {
        if let Ok(rd) = fs::read_dir(&cand) {
            for e in rd.flatten() {
                if let Ok(meta) = e.metadata()
                    && let Ok(mt) = meta.modified()
                    && let Ok(age) = now.duration_since(mt)
                    && age.as_secs() < max_age_secs
                {
                    return true;
                }
            }
        }
    }
    false
}

fn flatpak_scope(ctx: &RunContext, scope: &str) -> TaskResult {
    let is_sys = scope == "system";
    let tid = if is_sys {
        "flatpak-system"
    } else {
        "flatpak-user"
    };
    let name = if is_sys {
        "Flatpak (system)"
    } else {
        "Flatpak (user)"
    };
    if !system_bin_exists(FLATPAK_BIN) {
        return TaskResult::new(tid, "flatpak", name, Status::Skipped)
            .with_note("flatpak not installed");
    }
    let scope_dir = flatpak_scope_dir(ctx, is_sys);
    if !flatpak_scope_has_refs(&scope_dir) {
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_sudo(is_sys)
            .with_note(format!("No {scope} Flatpaks installed"));
    }

    let scope_flag = format!("--{scope}");
    let use_cached = ctx.dry_run && flatpak_summary_is_fresh(&scope_dir, 1800);
    let (lst, upd_chk) = ctx.io_join(
        || {
            ctx.run(
                &[FLATPAK_BIN, "list", &scope_flag, "--columns=application"],
                30.0,
            )
        },
        || {
            if use_cached {
                ctx.run(
                    &[
                        FLATPAK_BIN,
                        "remote-ls",
                        "--updates",
                        "--cached",
                        &scope_flag,
                        "--columns=application,version,branch",
                    ],
                    30.0,
                )
            } else {
                ctx.run(
                    &[
                        FLATPAK_BIN,
                        "remote-ls",
                        "--updates",
                        &scope_flag,
                        "--columns=application,version,branch",
                    ],
                    120.0,
                )
            }
        },
    );
    if lst.code != 0 {
        return TaskResult::new(tid, "flatpak", name, Status::Failed)
            .with_sudo(is_sys)
            .with_error(format!(
                "flatpak list failed (rc={}): {}",
                lst.code,
                snip(&lst.stderr, 160)
            ));
    }
    if upd_chk.code != 0 {
        return TaskResult::new(tid, "flatpak", name, Status::Failed)
            .with_sudo(is_sys)
            .with_error(format!(
                "flatpak remote-ls --updates failed (rc={}): {}",
                upd_chk.code,
                snip(&upd_chk.stderr, 160)
            ));
    }
    let installed_refs: HashSet<String> = lst
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if installed_refs.is_empty() {
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_sudo(is_sys)
            .with_note(format!("No {scope} Flatpaks installed"));
    }

    let mut nv_ref_needed: Option<String> = None;
    if let Some(ak) = ctx.akmod_nvidia_version() {
        let dashed = ak.replace('.', "-");
        let nv_app = format!("org.freedesktop.Platform.GL.nvidia-{dashed}");
        if !installed_refs.contains(&nv_app) {
            nv_ref_needed = Some(format!("{nv_app}/x86_64/1.4"));
        }
    }
    let pending: Vec<String> = upd_chk
        .stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();

    if pending.is_empty() && nv_ref_needed.is_none() {
        let refs_s = format!("{} refs", installed_refs.len());
        return TaskResult::new(tid, "flatpak", name, Status::UpToDate)
            .with_before_after(&refs_s, &refs_s)
            .with_sudo(is_sys)
            .with_note("0 updates pending");
    }

    if ctx.dry_run {
        let mut notes = Vec::new();
        if !pending.is_empty() {
            notes.push(format!("{} update(s) available", pending.len()));
        }
        if let Some(ref nv) = nv_ref_needed {
            notes.push(format!("Would install matching NVIDIA GL runtime {nv}"));
        }
        return TaskResult::new(tid, "flatpak", name, Status::Available)
            .with_before_after(
                format!("{} refs", installed_refs.len()),
                format!("{} update(s)", pending.len()),
            )
            .with_sudo(is_sys)
            .with_item_count(pending.len() + usize::from(nv_ref_needed.is_some()))
            .with_notes(notes);
    }

    if is_sys && !ctx.sudo.is_available() {
        ctx.sudo
            .add_manual_command("sudo flatpak update --system -y --noninteractive");
        let p_s = format!("{} pending", pending.len());
        return TaskResult::new(tid, "flatpak", name, Status::Skipped)
            .with_before_after(&p_s, &p_s)
            .with_sudo(true)
            .with_note("Skipped (no sudo available)");
    }

    let mut notes = Vec::new();
    if let Some(ref nv) = nv_ref_needed {
        let r_nv = if is_sys {
            ctx.run(
                &[
                    SUDO_BIN,
                    FLATPAK_BIN,
                    "install",
                    &scope_flag,
                    "-y",
                    "--noninteractive",
                    "flathub",
                    nv,
                ],
                600.0,
            )
        } else {
            ctx.run(
                &[
                    FLATPAK_BIN,
                    "install",
                    &scope_flag,
                    "-y",
                    "--noninteractive",
                    "flathub",
                    nv,
                ],
                600.0,
            )
        };
        if r_nv.code == 0 {
            notes.push(format!("Installed NVIDIA runtime {nv}"));
        } else {
            notes.push(format!("NVIDIA runtime {nv} not yet on Flathub"));
        }
    }

    if !pending.is_empty() {
        let r_up = if is_sys {
            ctx.run(
                &[
                    SUDO_BIN,
                    FLATPAK_BIN,
                    "update",
                    &scope_flag,
                    "-y",
                    "--noninteractive",
                ],
                600.0,
            )
        } else {
            ctx.run(
                &[FLATPAK_BIN, "update", &scope_flag, "-y", "--noninteractive"],
                600.0,
            )
        };
        if r_up.code != 0 {
            return TaskResult::new(tid, "flatpak", name, Status::Failed)
                .with_sudo(is_sys)
                .with_error(format!(
                    "flatpak update failed: {}",
                    snip(&r_up.stderr, 200)
                ));
        }
        notes.push(format!("Updated {} ref(s)", pending.len()));
    }
    TaskResult::new(tid, "flatpak", name, Status::Updated)
        .with_before_after(format!("{} pending", pending.len()), "current")
        .with_sudo(is_sys)
        .with_notes(notes)
}

pub fn task_flatpak_system(ctx: &RunContext) -> TaskResult {
    flatpak_scope(ctx, "system")
}

pub fn task_flatpak_user(ctx: &RunContext) -> TaskResult {
    flatpak_scope(ctx, "user")
}

enum EgoLookup {
    Current,
    Upgrade(String, i64, i64, String),
    Failed(String, String),
}

pub fn task_gnome_extensions(ctx: &RunContext) -> TaskResult {
    let ext_dir = &ctx.hp.gnome_extensions;
    if !ext_dir.is_dir()
        || !system_bin_exists(GNOME_SHELL_BIN)
        || !system_bin_exists(GNOME_EXTENSIONS_BIN)
    {
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Skipped,
        )
        .with_note("GNOME Shell or user extensions directory not present");
    }
    let gs = ctx.run(&[GNOME_SHELL_BIN, "--version"], 10.0);
    static GS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)").unwrap());
    let shell_ver = GS_RE
        .captures(&gs.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "51".to_string());
    let shell_major = shell_ver.split('.').next().unwrap_or("51").to_string();

    let mut local_exts: Vec<(String, i64)> = Vec::new();
    let mut invalid_uuids: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(ext_dir) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for entry in dirs {
            let name = entry.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !entry.is_dir()
                || name == "ai-tracker@danielmapar"
                || name == "ai-updater@danielmapar"
                || name == "ai-fan-control@danielmapar"
                || name == "ai-control@danielmapar"
            {
                continue;
            }
            let meta_path = entry.join("metadata.json");
            let Ok(raw) = fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let Some(local_v) = meta.get("version").and_then(|v| v.as_i64()) else {
                continue;
            };
            let uuid = meta
                .get("uuid")
                .and_then(|v| v.as_str())
                .unwrap_or(name)
                .to_string();
            if !is_valid_ego_uuid(&uuid) {
                invalid_uuids.push(format!("{name}: invalid EGO UUID {uuid:?}"));
                continue;
            }
            local_exts.push((uuid, local_v));
        }
    }
    let checked = local_exts.len();

    // Bounded concurrent EGO lookups (respecting --workers and cooperative cancellation!)
    let pool_limit = ctx.args.workers.clamp(1, 6);
    let lookups = run_bounded_pool(
        local_exts,
        pool_limit,
        Some(&ctx.cancel),
        |(uuid, local_v)| {
            let url = format!(
                "{EGO_INFO_URL}?uuid={}&shell_version={}",
                percent_encode_segment(uuid),
                percent_encode_segment(&shell_ver)
            );
            let info = match ctx.http.get_json(&url, 20) {
                Ok(v) => v,
                Err(e) => return EgoLookup::Failed(uuid.clone(), snip(&e, 120)),
            };
            let Some(remote_v) = info.get("version").and_then(|v| v.as_i64()) else {
                return EgoLookup::Failed(
                    uuid.clone(),
                    "missing version in EGO response".to_string(),
                );
            };
            let Some(dl_url) = info.get("download_url").and_then(|v| v.as_str()) else {
                return EgoLookup::Failed(
                    uuid.clone(),
                    "missing download_url in EGO response".to_string(),
                );
            };
            if remote_v <= *local_v || !dl_url.starts_with('/') {
                return EgoLookup::Current;
            }
            let svm = info.get("shell_version_map").and_then(|v| v.as_object());
            let compat = match svm {
                Some(m) if !m.is_empty() => {
                    m.contains_key(&shell_major) || m.contains_key(&shell_ver)
                }
                _ => true,
            };
            if compat {
                EgoLookup::Upgrade(
                    uuid.clone(),
                    *local_v,
                    remote_v,
                    format!("https://extensions.gnome.org{dl_url}"),
                )
            } else {
                EgoLookup::Current
            }
        },
    );

    let mut upgradable: Vec<(String, i64, i64, String)> = Vec::new();
    let mut lookup_failed: Vec<String> = invalid_uuids;
    for item in lookups {
        match item {
            EgoLookup::Current => {}
            EgoLookup::Upgrade(u, lv, rv, url) => upgradable.push((u, lv, rv, url)),
            EgoLookup::Failed(u, err) => lookup_failed.push(format!("{u}: {err}")),
        }
    }

    // Never falsely report "all current" when any EGO lookup or UUID validation failed!
    if !lookup_failed.is_empty() {
        let mut notes: Vec<String> = upgradable
            .iter()
            .map(|(u, a, b, _)| format!("{u}: v{a} -> v{b}"))
            .collect();
        notes.extend(lookup_failed.iter().take(6).cloned());
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Failed,
        )
        .with_before_after(
            format!("{checked} ext(s)"),
            format!("{} lookup failed", lookup_failed.len()),
        )
        .with_failed_count(lookup_failed.len())
        .with_notes(notes)
        .with_error(format!(
            "{} EGO extension lookup(s) failed",
            lookup_failed.len()
        ));
    }

    if upgradable.is_empty() {
        let s = format!("{checked} ext(s)");
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::UpToDate,
        )
        .with_before_after(&s, &s)
        .with_note(format!(
            "All {checked} EGO extension(s) match GNOME Shell {shell_ver}"
        ));
    }

    if ctx.dry_run {
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Available,
        )
        .with_before_after(
            format!("{checked} ext(s)"),
            format!("{} update(s)", upgradable.len()),
        )
        .with_item_count(upgradable.len())
        .with_notes(
            upgradable
                .iter()
                .map(|(u, a, b, _)| format!("{u}: v{a} -> v{b}"))
                .collect(),
        );
    }

    let Ok(tmp) = tempfile::Builder::new().prefix("upd-ego-").tempdir() else {
        return TaskResult::new(
            "gnome-extensions",
            "desktop",
            "GNOME Shell extensions (EGO)",
            Status::Failed,
        )
        .with_error("tempdir failed");
    };
    let mut updated_notes = Vec::new();
    for (uuid, old_v, new_v, url) in &upgradable {
        if !is_valid_ego_uuid(uuid) {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(format!("Refusing invalid EGO UUID: {uuid:?}"));
        }
        let zpath = tmp.path().join(format!("{uuid}.zip"));
        if let Err(e) = ctx.http.download_verified_with_hosts(
            url,
            &zpath,
            None,
            None,
            None,
            None,
            false,
            60,
            Some(EGO_ALLOWED_HOSTS),
        ) {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(e);
        }
        let Ok(file) = fs::File::open(&zpath) else {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(format!("open {uuid}.zip failed"));
        };
        let Ok(mut zf) = zip::ZipArchive::new(file) else {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(format!("invalid zip for {uuid}"));
        };
        let mut meta_str = String::new();
        if let Ok(mut entry) = zf.by_name("metadata.json") {
            let _ = std::io::Read::read_to_string(&mut entry, &mut meta_str);
        }
        let zip_uuid = serde_json::from_str::<serde_json::Value>(&meta_str)
            .ok()
            .and_then(|v| v.get("uuid").and_then(|u| u.as_str()).map(String::from));
        if zip_uuid.as_deref() != Some(uuid.as_str()) {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(format!("Extension ZIP UUID mismatch for {uuid}"));
        }
        let zp_s = zpath.to_string_lossy().to_string();
        let ins = ctx.run(&[GNOME_EXTENSIONS_BIN, "install", "--force", &zp_s], 60.0);
        if ins.code != 0 {
            return TaskResult::new(
                "gnome-extensions",
                "desktop",
                "GNOME Shell extensions (EGO)",
                Status::Failed,
            )
            .with_error(format!(
                "gnome-extensions install {uuid} failed: {}",
                snip(&ins.stderr, 160)
            ));
        }
        updated_notes.push(format!("{uuid}: v{old_v} -> v{new_v}"));
    }
    ctx.add_notice("GNOME Shell extension(s) updated — log out and back in to reload JS modules.");
    TaskResult::new(
        "gnome-extensions",
        "desktop",
        "GNOME Shell extensions (EGO)",
        Status::Updated,
    )
    .with_before_after(format!("{} outdated", upgradable.len()), "current")
    .with_notes(updated_notes)
}
