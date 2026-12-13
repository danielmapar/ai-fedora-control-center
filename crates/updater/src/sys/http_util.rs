use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Safety cap for JSON/text API responses (16 MiB) preventing OOM / gzip bombs.
pub const MAX_API_BYTES: usize = 16 * 1024 * 1024;
/// Safety cap for verified binary/archive downloads (2 GiB).
pub const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HttpCacheEntry {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at_secs: u64,
    pub body: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct HttpCacheStore {
    pub entries: HashMap<String, HttpCacheEntry>,
}

pub(crate) fn now_secs_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Extract lowercase hostname from an HTTPS URL; rejects non-HTTPS, credentials (`@`), or malformed authority.
pub fn extract_https_host(url: &str) -> Result<String, String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("Refusing non-HTTPS URL: {url}"))?;
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!("Malformed HTTPS URL: {url}"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(format!(
            "Refusing HTTPS URL with empty or credentialed authority: {url}"
        ));
    }
    let host = if let Some((h, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid port in HTTPS URL: {url}"));
        }
        h
    } else {
        authority
    };
    if host.is_empty() || host.contains('\\') {
        return Err(format!("Invalid host in HTTPS URL: {url}"));
    }
    Ok(host.to_ascii_lowercase())
}

/// Enforce HTTPS scheme and optional host allowlist on a URL (checked before AND after redirects).
pub fn validate_https_url(url: &str, allowed_hosts: Option<&[&str]>) -> Result<String, String> {
    let host = extract_https_host(url)?;
    if let Some(allowed) = allowed_hosts
        && !allowed.iter().any(|h| h.eq_ignore_ascii_case(&host))
    {
        return Err(format!(
            "Refusing disallowed download host '{host}' (allowed: {})",
            allowed.join(", ")
        ));
    }
    Ok(host)
}

pub(crate) fn resolve_redirect_url(current_url: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err("Redirect missing Location header".to_string());
    }
    if loc.starts_with("https://") || loc.starts_with("http://") {
        return Ok(loc.to_string());
    }
    if loc.starts_with("//") {
        return Ok(format!("https:{loc}"));
    }
    let scheme_end = current_url
        .find("://")
        .ok_or_else(|| format!("Malformed base URL: {current_url}"))?;
    let after_scheme = &current_url[scheme_end + 3..];
    let origin_end = after_scheme
        .find(['/', '?', '#'])
        .map(|i| scheme_end + 3 + i)
        .unwrap_or(current_url.len());
    let origin = &current_url[..origin_end];
    if loc.starts_with('/') {
        Ok(format!("{origin}{loc}"))
    } else {
        let base_dir = current_url
            .rsplit_once('/')
            .map(|(b, _)| b)
            .unwrap_or(origin);
        Ok(format!("{base_dir}/{loc}"))
    }
}

pub(crate) fn attach_github_auth(req: ureq::Request, url: &str) -> ureq::Request {
    if extract_https_host(url).ok().as_deref() == Some("api.github.com")
        && let Ok(tok) = env::var("GITHUB_TOKEN").or_else(|_| env::var("GH_TOKEN"))
        && !tok.is_empty()
    {
        return req.set("Authorization", &format!("Bearer {tok}"));
    }
    req
}

pub(crate) fn read_bounded_bytes(
    reader: impl Read,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {url}: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "Response exceeded {max_bytes}-byte safety cap for {url}"
        ));
    }
    Ok(buf)
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

pub fn file_sha256_hex(path: &Path) -> io::Result<String> {
    let mut fp = File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = fp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex_lower(&h.finalize()))
}

pub fn file_sha512_b64(path: &Path) -> io::Result<String> {
    let mut fp = File::open(path)?;
    let mut h = sha2::Sha512::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = fp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(h.finalize()))
}

pub fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
