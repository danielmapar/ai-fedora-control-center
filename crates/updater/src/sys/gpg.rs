use crate::paths::GPG_BIN;
use crate::sys::http::HttpClient;
use crate::sys::proc::run_cmd;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Gate S5: Require both GOODSIG and VALIDSIG matching the pinned fingerprint (signing key or primary key).
pub fn verify_gpg_validsig_stdout(stdout: &str, expected_fpr: &str) -> Result<(), String> {
    let exp_upper = expected_fpr.to_ascii_uppercase();
    let mut has_goodsig = false;
    let mut has_pinned_validsig = false;
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[0] == "[GNUPG:]" {
            if parts[1] == "GOODSIG" {
                has_goodsig = true;
            } else if parts[1] == "VALIDSIG" && parts.len() >= 3 {
                let sig_fpr = parts[2].to_ascii_uppercase();
                let primary_fpr = parts
                    .get(11)
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_default();
                if exp_upper == sig_fpr || exp_upper == primary_fpr {
                    has_pinned_validsig = true;
                }
            }
        }
    }
    if !(has_goodsig && has_pinned_validsig) {
        return Err(format!(
            "GPG signature did not match pinned fingerprint {exp_upper} in VALIDSIG"
        ));
    }
    Ok(())
}

/// Isolated detached GPG verification using an ephemeral `0o700` GNUPGHOME and `/usr/bin/gpg`.
/// Supports a pre-installed keyring file, an embedded inline ASCII-armored key block, or a key URL.
#[allow(clippy::too_many_arguments)]
pub fn gpg_verify_isolated(
    http: &HttpClient,
    sig_path: &Path,
    data_path: &Path,
    keyring_path: Option<&Path>,
    key_asc_url: Option<&str>,
    inline_key_asc: Option<&str>,
    expected_fpr: &str,
    env_map: &HashMap<String, String>,
) -> Result<(), String> {
    let exp_upper = expected_fpr.to_ascii_uppercase();
    let tmp = tempfile::Builder::new()
        .prefix("upd-gpg-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    let mut gpg_env = env_map.clone();
    gpg_env.insert(
        "GNUPGHOME".to_string(),
        tmp.path().to_string_lossy().to_string(),
    );
    let kr = tmp.path().join("trusted.gpg");
    let kr_s = kr.to_string_lossy().to_string();

    if let Some(kp) = keyring_path
        && kp.is_file()
    {
        fs::copy(kp, &kr).map_err(|e| e.to_string())?;
    } else if let Some(key_block) = inline_key_asc {
        let asc = tmp.path().join("pinned-key.asc");
        fs::write(&asc, key_block.as_bytes()).map_err(|e| e.to_string())?;
        let asc_s = asc.to_string_lossy().to_string();
        let imp = run_cmd(
            &[
                GPG_BIN,
                "--batch",
                "--no-default-keyring",
                "--keyring",
                &kr_s,
                "--import",
                &asc_s,
            ],
            30.0,
            Some(&gpg_env),
            None,
            None,
            None,
            1.0,
        );
        if imp.code != 0 {
            return Err(format!(
                "Pinned GPG key import failed: {}",
                imp.stderr.trim()
            ));
        }
    } else if let Some(url) = key_asc_url {
        let asc = tmp.path().join("key.asc");
        http.download_verified(url, &asc, None, None, None, None, false, 30)?;
        let asc_s = asc.to_string_lossy().to_string();
        let imp = run_cmd(
            &[
                GPG_BIN,
                "--batch",
                "--no-default-keyring",
                "--keyring",
                &kr_s,
                "--import",
                &asc_s,
            ],
            30.0,
            Some(&gpg_env),
            None,
            None,
            None,
            1.0,
        );
        if imp.code != 0 {
            return Err(format!("GPG key import failed: {}", imp.stderr.trim()));
        }
    } else {
        return Err(
            "No keyring, inline key, or key URL available for GPG verification".to_string(),
        );
    }

    let fpr_cmd = run_cmd(
        &[
            GPG_BIN,
            "--batch",
            "--no-default-keyring",
            "--keyring",
            &kr_s,
            "--with-colons",
            "--fingerprint",
        ],
        20.0,
        Some(&gpg_env),
        None,
        None,
        None,
        1.0,
    );
    let has_fpr = fpr_cmd.stdout.lines().any(|line| {
        if !line.starts_with("fpr:") {
            return false;
        }
        line.split(':')
            .nth(9)
            .map(|f| f.eq_ignore_ascii_case(&exp_upper))
            .unwrap_or(false)
    });
    if !has_fpr {
        return Err(format!(
            "Pinned GPG fingerprint {exp_upper} not found in keyring"
        ));
    }

    let sig_s = sig_path.to_string_lossy().to_string();
    let data_s = data_path.to_string_lossy().to_string();
    let ver = run_cmd(
        &[
            GPG_BIN,
            "--batch",
            "--no-default-keyring",
            "--keyring",
            &kr_s,
            "--status-fd",
            "1",
            "--verify",
            &sig_s,
            &data_s,
        ],
        30.0,
        Some(&gpg_env),
        None,
        None,
        None,
        1.0,
    );
    if ver.code != 0 {
        return Err(format!(
            "GPG signature verification failed (rc={}): {}",
            ver.code,
            ver.stderr.trim()
        ));
    }
    verify_gpg_validsig_stdout(&ver.stdout, &exp_upper)
}
