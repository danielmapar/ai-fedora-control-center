use crate::ctx::{RunContext, snip};
use crate::model::{
    ANTHROPIC_ALLOWED_HOSTS, ANTHROPIC_APT_BASE, ANTHROPIC_APT_GPG_FPR, ANTHROPIC_KEY_URL, Status,
    TaskResult, parse_version_tuple, ver_cmp,
};
use crate::paths::{AR_BIN, DNF5_BIN, RPM_BIN, RPMBUILD_BIN, SUDO_BIN, TAR_BIN, system_bin_exists};
use crate::sys::gpg_verify_isolated;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Only these exact paths inside the unpacked Claude Desktop `.deb` may receive SUID root (`4755`).
const ALLOWED_CLAUDE_SANDBOX_PATHS: &[&str] = &[
    "/usr/lib/claude-desktop/chrome-sandbox",
    "/usr/lib64/claude-desktop/chrome-sandbox",
    "/opt/claude-desktop/chrome-sandbox",
    "/opt/Claude/chrome-sandbox",
];

fn parse_deb_packages(text: &str) -> Vec<BTreeMap<String, String>> {
    let mut stanzas = Vec::new();
    let mut cur: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                stanzas.push(cur);
                cur = BTreeMap::new();
                last_key = None;
            }
            continue;
        }
        if (line.starts_with(' ') || line.starts_with('\t'))
            && let Some(ref k) = last_key
            && let Some(v) = cur.get_mut(k)
        {
            v.push('\n');
            v.push_str(line.trim());
        } else if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            cur.insert(key.clone(), v.trim().to_string());
            last_key = Some(key);
        }
    }
    if !cur.is_empty() {
        stanzas.push(cur);
    }
    stanzas
}

fn escape_rpm_spec_path(abs_path: &str) -> Result<String, String> {
    if abs_path.contains('\n') || abs_path.contains('\r') || abs_path.contains('"') {
        return Err(format!(
            "Unsafe character in RPM payload path: {abs_path:?}"
        ));
    }
    Ok(abs_path.replace('%', "%%"))
}

pub fn collect_rpm_file_lines(
    root: &Path,
    cur: &Path,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        let meta = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        let rel = p.strip_prefix(root).map_err(|e| e.to_string())?;
        let raw_abs = format!("/{}", rel.to_string_lossy());
        let abs_str = escape_rpm_spec_path(&raw_abs)?;
        if meta.file_type().is_symlink() {
            out.push(format!("\"{abs_str}\""));
        } else if meta.is_dir() {
            collect_rpm_file_lines(root, &p, out)?;
        } else if ALLOWED_CLAUDE_SANDBOX_PATHS.contains(&raw_abs.as_str()) {
            out.push(format!("%attr(4755,root,root) \"{abs_str}\""));
        } else {
            out.push(format!("\"{abs_str}\""));
        }
    }
    Ok(())
}

pub fn task_claude_desktop(ctx: &RunContext) -> TaskResult {
    let inst = ctx.run(
        &[RPM_BIN, "-q", "--qf", "%{VERSION}", "claude-desktop"],
        15.0,
    );
    if inst.code != 0 {
        return TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Skipped,
        )
        .with_note("claude-desktop not installed");
    }
    let installed_ver = inst.stdout.trim().to_string();
    let fedora_ver: String = ctx
        .os_release
        .get("VERSION_ID")
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "45".to_string());

    let run_inner = || -> Result<TaskResult, String> {
        let tmp = tempfile::Builder::new()
            .prefix("upd-claude-desktop-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let rel_path = tmp.path().join("Release");
        let sig_path = tmp.path().join("Release.gpg");

        let (r1, r2) = ctx.io_join(
            || {
                ctx.http.download_verified_with_hosts(
                    &format!("{ANTHROPIC_APT_BASE}/dists/stable/Release"),
                    &rel_path,
                    None,
                    None,
                    None,
                    None,
                    false,
                    30,
                    Some(ANTHROPIC_ALLOWED_HOSTS),
                )
            },
            || {
                ctx.http.download_verified_with_hosts(
                    &format!("{ANTHROPIC_APT_BASE}/dists/stable/Release.gpg"),
                    &sig_path,
                    None,
                    None,
                    None,
                    None,
                    false,
                    30,
                    Some(ANTHROPIC_ALLOWED_HOSTS),
                )
            },
        );
        r1?;
        r2?;

        let cached_kr = ctx.hp.claude_desktop_setup.join("archive-keyring.gpg");
        gpg_verify_isolated(
            &ctx.http,
            &sig_path,
            &rel_path,
            cached_kr.is_file().then_some(cached_kr.as_path()),
            Some(ANTHROPIC_KEY_URL),
            None,
            ANTHROPIC_APT_GPG_FPR,
            &ctx.env,
        )?;

        let rel_text = fs::read_to_string(&rel_path).map_err(|e| e.to_string())?;
        let mut pkg_sha256: Option<String> = None;
        let mut in_sha256 = false;
        for line in rel_text.lines() {
            if line.starts_with("SHA256:") {
                in_sha256 = true;
                continue;
            }
            if in_sha256 {
                if !line.starts_with(' ') {
                    break;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 && parts[2] == "main/binary-amd64/Packages" {
                    pkg_sha256 = Some(parts[0].to_string());
                    break;
                }
            }
        }
        let Some(pkg_sha) = pkg_sha256 else {
            return Err("Could not locate SHA256 for Packages in Anthropic Release".to_string());
        };
        let pkgs_path = tmp.path().join("Packages");
        ctx.http.download_verified_with_hosts(
            &format!("{ANTHROPIC_APT_BASE}/dists/stable/main/binary-amd64/Packages"),
            &pkgs_path,
            Some(&pkg_sha),
            None,
            None,
            None,
            true,
            60,
            Some(ANTHROPIC_ALLOWED_HOSTS),
        )?;

        let pkgs_text = fs::read_to_string(&pkgs_path).map_err(|e| e.to_string())?;
        let stanzas: Vec<BTreeMap<String, String>> = parse_deb_packages(&pkgs_text)
            .into_iter()
            .filter(|s| {
                s.get("Package").map(String::as_str) == Some("claude-desktop")
                    && s.get("Architecture").map(String::as_str) == Some("amd64")
            })
            .collect();
        let Some(latest) = stanzas.into_iter().max_by_key(|s| {
            parse_version_tuple(s.get("Version").map(String::as_str).unwrap_or("0"))
        }) else {
            return Err("No amd64 claude-desktop stanza found in Packages".to_string());
        };
        let latest_ver = latest.get("Version").cloned().unwrap_or_default();
        if latest_ver.is_empty()
            || !latest_ver
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'~' | b'-'))
        {
            return Err(format!(
                "Invalid claude-desktop version string: {latest_ver:?}"
            ));
        }
        if !ver_cmp(&installed_ver, &latest_ver).is_lt() {
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::UpToDate,
            )
            .with_before_after(&installed_ver, &installed_ver)
            .with_sudo(true)
            .with_note("Verified against GPG-signed Anthropic APT repo"));
        }

        let filename = latest
            .get("Filename")
            .cloned()
            .ok_or_else(|| "Anthropic Packages stanza missing Filename".to_string())?;
        if ctx.dry_run {
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::Available,
            )
            .with_before_after(&installed_ver, &latest_ver)
            .with_sudo(true)
            .with_note(format!("Would repackage {filename} -> RPM & dnf5 upgrade")));
        }
        if !ctx.sudo.is_available() {
            ctx.sudo.add_manual_command(format!(
                "# Repackage & install claude-desktop {latest_ver}: ai-control update --only claude-desktop"
            ));
            return Ok(TaskResult::new(
                "claude-desktop",
                "apps-rpm",
                "Claude Desktop (repackaged RPM)",
                Status::Skipped,
            )
            .with_before_after(&installed_ver, &latest_ver)
            .with_sudo(true)
            .with_note("Skipped (no sudo available)"));
        }

        for req_bin in [AR_BIN, RPMBUILD_BIN, TAR_BIN] {
            if !system_bin_exists(req_bin) {
                return Err(format!("Required build tool missing: {req_bin}"));
            }
        }
        let deb_sha = latest
            .get("SHA256")
            .ok_or_else(|| "Anthropic Packages stanza missing SHA256 for .deb".to_string())?;
        let exp_size = latest.get("Size").and_then(|s| s.parse::<u64>().ok());
        let deb_name = Path::new(&filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("claude-desktop.deb");
        let deb_path = tmp.path().join(deb_name);
        ctx.http.download_verified_with_hosts(
            &format!("{ANTHROPIC_APT_BASE}/{filename}"),
            &deb_path,
            Some(deb_sha),
            None,
            None,
            exp_size,
            true,
            300,
            Some(ANTHROPIC_ALLOWED_HOSTS),
        )?;

        let ar_dir = tmp.path().join("deb");
        fs::create_dir(&ar_dir).map_err(|e| e.to_string())?;
        let deb_s = deb_path.to_string_lossy().to_string();
        let ar_res = ctx.run_in(&[AR_BIN, "x", &deb_s], &ar_dir, 120.0);
        if ar_res.code != 0 {
            return Err(format!("ar x failed: {}", ar_res.stderr.trim()));
        }
        let mut data_tars: Vec<PathBuf> = fs::read_dir(&ar_dir)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("data.tar."))
                    .unwrap_or(false)
            })
            .collect();
        data_tars.sort();
        let Some(data_tar) = data_tars.first() else {
            return Err("No data.tar.* found in claude-desktop .deb".to_string());
        };

        let stage_root = tmp.path().join("stage");
        fs::create_dir(&stage_root).map_err(|e| e.to_string())?;
        let dt_s = data_tar.to_string_lossy().to_string();
        let sr_s = stage_root.to_string_lossy().to_string();
        let tar_res = ctx.run(&[TAR_BIN, "-xf", &dt_s, "-C", &sr_s], 180.0);
        if tar_res.code != 0 {
            return Err(format!("tar extract failed: {}", tar_res.stderr.trim()));
        }

        let mut file_lines = vec!["%defattr(-,root,root,-)".to_string()];
        collect_rpm_file_lines(&stage_root, &stage_root, &mut file_lines)?;

        let rpm_top = tmp.path().join("rpmbuild");
        for sub in ["BUILD", "RPMS", "SOURCES", "SPECS", "SRPMS"] {
            fs::create_dir_all(rpm_top.join(sub)).map_err(|e| e.to_string())?;
        }
        let spec_path = rpm_top.join("SPECS").join("claude-desktop.spec");
        let escaped_stage = escape_rpm_spec_path(&sr_s)?;
        let spec_content = format!(
            "%define _build_id_links none\n\
             %global debug_package %{{nil}}\n\
             %global __strip /bin/true\n\
             AutoReqProv: no\n\
             Name: claude-desktop\n\
             Version: {latest_ver}\n\
             Release: 1.local.fc{fedora_ver}\n\
             Summary: Claude Desktop (locally repackaged from official Anthropic DEB)\n\
             License: Proprietary\n\
             URL: https://claude.ai\n\n\
             %description\n\
             Desktop application for Claude.ai repackaged from Anthropic's signed APT package.\n\n\
             %install\n\
             cp -a \"{escaped_stage}/.\" \"%{{buildroot}}/\"\n\n\
             %files\n{}\n",
            file_lines.join("\n")
        );
        fs::write(&spec_path, spec_content).map_err(|e| e.to_string())?;

        let topdef = format!("_topdir {}", rpm_top.display());
        let sp_s = spec_path.to_string_lossy().to_string();
        let bld = ctx.run(&[RPMBUILD_BIN, "--define", &topdef, "-bb", &sp_s], 900.0);
        if bld.code != 0 {
            return Err(format!("rpmbuild failed: {}", snip(&bld.stderr, 240)));
        }
        let rpm_out = fs::read_dir(rpm_top.join("RPMS").join("x86_64"))
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("claude-desktop-") && s.ends_with(".rpm"))
                    .unwrap_or(false)
            })
            .ok_or_else(|| "rpmbuild succeeded but produced no x86_64 RPM".to_string())?;

        let rpm_s = rpm_out.to_string_lossy().to_string();
        let up = ctx.run(&[SUDO_BIN, DNF5_BIN, "upgrade", "-y", &rpm_s], 600.0);
        if up.code != 0 {
            return Err(format!(
                "dnf5 upgrade claude-desktop failed: {}",
                snip(&up.stderr, 240)
            ));
        }

        Ok(TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Updated,
        )
        .with_before_after(&installed_ver, &latest_ver)
        .with_sudo(true)
        .with_note("Repackaged in ephemeral temp dir & installed cleanly"))
    };

    match run_inner() {
        Ok(res) => res,
        Err(err) => TaskResult::new(
            "claude-desktop",
            "apps-rpm",
            "Claude Desktop (repackaged RPM)",
            Status::Failed,
        )
        .with_before_after(&installed_ver, &installed_ver)
        .with_sudo(true)
        .with_error(err),
    }
}
