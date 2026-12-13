use crate::model::USER_AGENT;
use crate::sys::cancel::{BudgetPermit, CancelToken, ConcurrencyBudget};
use crate::sys::fs_atomic::{ensure_private_dir, write_private_atomic};
use crate::sys::http_util::{
    HttpCacheEntry, HttpCacheStore, MAX_API_BYTES, MAX_DOWNLOAD_BYTES, attach_github_auth,
    hex_lower, now_secs_u64, percent_decode, percent_encode_segment, read_bounded_bytes,
    resolve_redirect_url, validate_https_url,
};
use crate::sys::tmp_tag;
use base64::Engine as _;
use rustix::fs::OFlags;
use sha1::Digest as _;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const MAX_REDIRECTS: usize = 10;

enum HttpCallError {
    Status(u16),
    Policy(String),
    Transport(String),
}

impl HttpCallError {
    fn into_message(self, url: &str) -> String {
        match self {
            Self::Status(code) => format!("HTTP {code} for {url}"),
            Self::Policy(msg) => msg,
            Self::Transport(msg) => msg,
        }
    }
}

#[derive(Clone)]
pub struct HttpClient {
    no_redirect_agent: ureq::Agent,
    check_mode: bool,
    cache_path: Option<PathBuf>,
    allow_cache_write: bool,
    cache: Arc<Mutex<HttpCacheStore>>,
    budget: Option<Arc<ConcurrencyBudget>>,
    cancel: Option<Arc<CancelToken>>,
    #[cfg(test)]
    test_loopback_origin: Option<String>,
}

impl HttpClient {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::new_configured(false, None, false)
    }

    #[cfg(test)]
    pub fn new_with_test_loopback_origin(origin: String) -> Self {
        let mut c = Self::new_configured(false, None, false);
        c.test_loopback_origin = Some(origin);
        c
    }

    pub fn new_configured(
        check_mode: bool,
        cache_path: Option<PathBuf>,
        allow_cache_write: bool,
    ) -> Self {
        let conn_to = if check_mode { 5 } else { 10 };
        let read_to = if check_mode { 10 } else { 30 };
        let no_redirect_agent = ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .redirects(0)
            .timeout_connect(Duration::from_secs(conn_to))
            .timeout_read(Duration::from_secs(read_to))
            .build();
        let store = cache_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<HttpCacheStore>(&raw).ok())
            .unwrap_or_default();
        Self {
            no_redirect_agent,
            check_mode,
            cache_path,
            allow_cache_write,
            cache: Arc::new(Mutex::new(store)),
            budget: None,
            cancel: None,
            #[cfg(test)]
            test_loopback_origin: None,
        }
    }

    pub fn with_concurrency(
        mut self,
        budget: Arc<ConcurrencyBudget>,
        cancel: Arc<CancelToken>,
    ) -> Self {
        self.budget = Some(budget);
        self.cancel = Some(cancel);
        self
    }

    fn validate_hop_url(
        &self,
        url: &str,
        hop: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(), String> {
        #[cfg(test)]
        if hop == 0
            && let Some(ref origin) = self.test_loopback_origin
            && url.starts_with(origin.as_str())
        {
            return Ok(());
        }
        let _ = hop;
        validate_https_url(url, allowed_hosts).map(|_| ())
    }

    /// Execute a GET request following up to `MAX_REDIRECTS` hops manually, validating
    /// HTTPS and allowed origins BEFORE every hop (blocking HTTPS->HTTP downgrades & token leaks),
    /// and returning the active `BudgetPermit` so callers hold it through full response-body consumption (R2-13).
    fn get_with_safe_redirects<'a>(
        &'a self,
        initial_url: &str,
        timeout_s: u64,
        allowed_hosts: Option<&[&str]>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(ureq::Response, Option<BudgetPermit<'a>>), HttpCallError> {
        let cancel_ref = self.cancel.as_deref();
        if cancel_ref.is_some_and(|c| c.is_cancelled()) {
            return Err(HttpCallError::Transport("cancelled".to_string()));
        }
        let permit = match self.budget.as_deref() {
            Some(b) => match b.acquire(cancel_ref) {
                Some(p) => Some(p),
                None => return Err(HttpCallError::Transport("cancelled".to_string())),
            },
            None => None,
        };
        let mut cur_url = initial_url.to_string();
        for hop in 0..=MAX_REDIRECTS {
            if let Err(msg) = self.validate_hop_url(&cur_url, hop, allowed_hosts) {
                return Err(HttpCallError::Policy(msg));
            }
            let mut req = self
                .no_redirect_agent
                .get(&cur_url)
                .timeout(Duration::from_secs(timeout_s));
            for (k, v) in extra_headers {
                req = req.set(k, v);
            }
            req = attach_github_auth(req, &cur_url);

            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(301 | 302 | 303 | 307 | 308, r)) => r,
                Err(ureq::Error::Status(code, _)) => return Err(HttpCallError::Status(code)),
                Err(e) => return Err(HttpCallError::Transport(e.to_string())),
            };

            let status = resp.status();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err(HttpCallError::Policy(format!(
                        "Too many redirects for {initial_url}"
                    )));
                }
                let loc = resp.header("location").unwrap_or("");
                let next = resolve_redirect_url(&cur_url, loc).map_err(HttpCallError::Policy)?;
                // Explicitly enforce HTTPS on EVERY redirect target (never downgrade!)
                validate_https_url(&next, allowed_hosts).map_err(|msg| {
                    HttpCallError::Policy(format!("Unsafe redirect blocked: {msg}"))
                })?;
                cur_url = next;
                continue;
            }

            // Post-response final URL verification
            if let Err(msg) = self.validate_hop_url(resp.get_url(), hop, allowed_hosts) {
                return Err(HttpCallError::Policy(format!(
                    "Post-redirect URL rejected: {msg}"
                )));
            }
            return Ok((resp, permit));
        }
        Err(HttpCallError::Policy(format!(
            "Too many redirects for {initial_url}"
        )))
    }

    pub fn flush_cache(&self) {
        if !self.allow_cache_write {
            return;
        }
        let Some(ref path) = self.cache_path else {
            return;
        };
        let Ok(guard) = self.cache.lock() else {
            return;
        };
        if let Ok(json) = serde_json::to_string(&*guard) {
            let _ = write_private_atomic(path, json.as_bytes());
        }
    }

    #[cfg(test)]
    pub fn get_bytes(&self, url: &str, timeout_s: u64, retries: usize) -> Result<Vec<u8>, String> {
        self.get_bytes_with_hosts(url, timeout_s, retries, None)
    }

    pub fn get_bytes_with_hosts(
        &self,
        url: &str,
        timeout_s: u64,
        retries: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<Vec<u8>, String> {
        self.validate_hop_url(url, 0, allowed_hosts)?;
        let eff_retries = if self.check_mode { 1 } else { retries.max(1) };
        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let mut last_err = String::new();
        for attempt in 0..eff_retries {
            match self.get_with_safe_redirects(
                url,
                eff_timeout,
                allowed_hosts,
                &[("Accept-Encoding", "gzip")],
            ) {
                Ok((resp, _permit)) => {
                    return read_bounded_bytes(resp.into_reader(), url, MAX_API_BYTES);
                }
                Err(HttpCallError::Status(code)) => {
                    last_err = format!("HTTP {code} for {url}");
                    if (400..500).contains(&code) && code != 429 {
                        return Err(last_err);
                    }
                }
                Err(HttpCallError::Policy(msg)) => return Err(msg),
                Err(HttpCallError::Transport(msg)) => {
                    last_err = msg;
                }
            }
            if attempt + 1 < eff_retries {
                thread::sleep(Duration::from_millis(1000 * (attempt as u64 + 1)));
            }
        }
        Err(last_err)
    }

    /// Fetch a prefix byte range (e.g., first 8 KiB of a multi-MB CHANGELOG) for fast version checks.
    pub fn get_range_text(
        &self,
        url: &str,
        max_bytes: usize,
        timeout_s: u64,
    ) -> Result<String, String> {
        self.validate_hop_url(url, 0, None)?;
        let capped = max_bytes.min(MAX_API_BYTES);
        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let range_hdr = format!("bytes=0-{}", capped.saturating_sub(1));
        let (resp, _permit) = self
            .get_with_safe_redirects(url, eff_timeout, None, &[("Range", &range_hdr)])
            .map_err(|e| format!("range GET {url}: {}", e.into_message(url)))?;
        let mut buf = Vec::with_capacity(capped.min(65536));
        resp.into_reader()
            .take(capped as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("read range {url}: {e}"))?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Conditional ETag / Last-Modified + optional fresh-TTL cached text fetch (gzip, capped, GitHub auth unified).
    pub fn get_text_cached(
        &self,
        url: &str,
        timeout_s: u64,
        ttl_secs: u64,
    ) -> Result<String, String> {
        self.get_text_cached_with_hosts(url, timeout_s, ttl_secs, None)
    }

    pub fn get_text_cached_with_hosts(
        &self,
        url: &str,
        timeout_s: u64,
        ttl_secs: u64,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<String, String> {
        self.validate_hop_url(url, 0, allowed_hosts)?;
        let now = now_secs_u64();
        let cached = self
            .cache
            .lock()
            .ok()
            .and_then(|g| g.entries.get(url).cloned());
        if let Some(ref entry) = cached
            && ttl_secs > 0
            && now.saturating_sub(entry.fetched_at_secs) < ttl_secs
        {
            return Ok(entry.body.clone());
        }

        let eff_timeout = if self.check_mode {
            timeout_s.min(8)
        } else {
            timeout_s
        };
        let mut hdrs: Vec<(&str, &str)> = vec![("Accept-Encoding", "gzip")];
        if let Some(ref entry) = cached {
            if let Some(ref etag) = entry.etag {
                hdrs.push(("If-None-Match", etag.as_str()));
            } else if let Some(ref lm) = entry.last_modified {
                hdrs.push(("If-Modified-Since", lm.as_str()));
            }
        }
        match self.get_with_safe_redirects(url, eff_timeout, allowed_hosts, &hdrs) {
            Ok((resp, _permit)) => {
                if resp.status() == 304
                    && let Some(entry) = cached
                {
                    if let Ok(mut g) = self.cache.lock() {
                        g.entries.insert(
                            url.to_string(),
                            HttpCacheEntry {
                                fetched_at_secs: now,
                                ..entry.clone()
                            },
                        );
                    }
                    return Ok(entry.body);
                }
                let etag = resp.header("etag").map(String::from);
                let last_modified = resp.header("last-modified").map(String::from);
                let buf = read_bounded_bytes(resp.into_reader(), url, MAX_API_BYTES)?;
                drop(_permit);
                let body = String::from_utf8_lossy(&buf).into_owned();
                if let Ok(mut g) = self.cache.lock() {
                    g.entries.insert(
                        url.to_string(),
                        HttpCacheEntry {
                            etag,
                            last_modified,
                            fetched_at_secs: now,
                            body: body.clone(),
                        },
                    );
                }
                Ok(body)
            }
            Err(HttpCallError::Status(304)) => {
                if let Some(entry) = cached {
                    if let Ok(mut g) = self.cache.lock() {
                        g.entries.insert(
                            url.to_string(),
                            HttpCacheEntry {
                                fetched_at_secs: now,
                                ..entry.clone()
                            },
                        );
                    }
                    Ok(entry.body)
                } else {
                    Err(format!("HTTP 304 without cache entry for {url}"))
                }
            }
            Err(e) => Err(e.into_message(url)),
        }
    }

    pub fn get_text(&self, url: &str, timeout_s: u64) -> Result<String, String> {
        self.get_text_with_hosts(url, timeout_s, None)
    }

    pub fn get_text_with_hosts(
        &self,
        url: &str,
        timeout_s: u64,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<String, String> {
        if self.check_mode {
            return self.get_text_cached_with_hosts(url, timeout_s, 180, allowed_hosts);
        }
        let bytes = self.get_bytes_with_hosts(url, timeout_s, 3, allowed_hosts)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn get_json(&self, url: &str, timeout_s: u64) -> Result<serde_json::Value, String> {
        let text = self.get_text(url, timeout_s)?;
        serde_json::from_str(&text).map_err(|e| format!("JSON parse {url}: {e}"))
    }

    pub fn github_latest_tag(&self, owner: &str, repo: &str) -> Result<String, String> {
        let url = format!("https://github.com/{owner}/{repo}/releases/latest");
        let cache_key = format!("gh-tag:{owner}/{repo}");
        let now = now_secs_u64();
        if self.check_mode
            && let Ok(g) = self.cache.lock()
            && let Some(entry) = g.entries.get(&cache_key)
            && now.saturating_sub(entry.fetched_at_secs) < 180
        {
            return Ok(entry.body.clone());
        }
        let cancel_ref = self.cancel.as_deref();
        let _permit = match self.budget.as_deref() {
            Some(b) => match b.acquire(cancel_ref) {
                Some(p) => Some(p),
                None => return Err("cancelled".to_string()),
            },
            None => None,
        };
        let eff_timeout = if self.check_mode { 8 } else { 20 };
        let resp = self
            .no_redirect_agent
            .head(&url)
            .timeout(Duration::from_secs(eff_timeout))
            .call();
        let location = match resp {
            Ok(r) => r
                .header("location")
                .map(|s| s.to_string())
                .unwrap_or_else(|| r.get_url().to_string()),
            Err(ureq::Error::Status(code, r)) if (300..400).contains(&code) => r
                .header("location")
                .map(|s| s.to_string())
                .ok_or_else(|| format!("GitHub redirect missing Location for {owner}/{repo}"))?,
            Err(e) => return Err(format!("GitHub latest tag {owner}/{repo}: {e}")),
        };
        validate_https_url(&location, Some(&["github.com"]))?;
        let Some((_, tag_raw)) = location.rsplit_once("/releases/tag/") else {
            return Err(format!(
                "Unexpected GitHub redirect for {owner}/{repo}: {location}"
            ));
        };
        let tag = percent_decode(tag_raw.trim_matches('/'));
        if let Ok(mut g) = self.cache.lock() {
            g.entries.insert(
                cache_key,
                HttpCacheEntry {
                    etag: None,
                    last_modified: None,
                    fetched_at_secs: now,
                    body: tag.clone(),
                },
            );
        }
        Ok(tag)
    }

    pub fn github_release_asset_sha256(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        asset_name: &str,
    ) -> Option<String> {
        let qtag = percent_encode_segment(tag);
        let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/tags/{qtag}");
        let rel = self.get_json(&url, 15).ok()?;
        for a in rel.get("assets")?.as_array()? {
            if a.get("name").and_then(|v| v.as_str()) == Some(asset_name)
                && let Some(dig) = a.get("digest").and_then(|v| v.as_str())
                && let Some(hex) = dig.strip_prefix("sha256:")
                && hex.len() == 64
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(hex.to_ascii_lowercase());
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn download_verified(
        &self,
        url: &str,
        dest: &Path,
        sha256_hex: Option<&str>,
        sha512_b64: Option<&str>,
        sha1_hex: Option<&str>,
        expected_size: Option<u64>,
        require_hash: bool,
        timeout_s: u64,
    ) -> Result<(), String> {
        self.download_verified_with_hosts(
            url,
            dest,
            sha256_hex,
            sha512_b64,
            sha1_hex,
            expected_size,
            require_hash,
            timeout_s,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn download_verified_with_hosts(
        &self,
        url: &str,
        dest: &Path,
        sha256_hex: Option<&str>,
        sha512_b64: Option<&str>,
        sha1_hex: Option<&str>,
        expected_size: Option<u64>,
        require_hash: bool,
        timeout_s: u64,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(), String> {
        self.validate_hop_url(url, 0, allowed_hosts)?;
        if require_hash && sha256_hex.is_none() && sha512_b64.is_none() && sha1_hex.is_none() {
            return Err(format!(
                "Mandatory integrity digest missing for download: {url}"
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(dest)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "Refusing symlink download destination: {}",
                dest.display()
            ));
        }
        if let Some(p) = dest.parent()
            && !p.exists()
        {
            ensure_private_dir(p).map_err(|e| e.to_string())?;
        }
        let fname = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        let part = dest.with_file_name(format!(".{fname}.part.{}", tmp_tag()));

        let res = (|| -> Result<(), String> {
            let (resp, _permit) = self
                .get_with_safe_redirects(url, timeout_s, allowed_hosts, &[])
                .map_err(|e| format!("download {url}: {}", e.into_message(url)))?;
            let mut reader = resp.into_reader();
            let mut fp = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(OFlags::NOFOLLOW.bits() as i32)
                .open(&part)
                .map_err(|e| e.to_string())?;
            let _ = fp.set_permissions(fs::Permissions::from_mode(0o600));
            let mut h256 = sha256_hex.map(|_| sha2::Sha256::new());
            let mut h512 = sha512_b64.map(|_| sha2::Sha512::new());
            let mut h1 = sha1_hex.map(|_| sha1::Sha1::new());
            let mut buf = vec![0u8; 256 * 1024];
            let mut total: u64 = 0;
            let hard_cap = expected_size
                .unwrap_or(MAX_DOWNLOAD_BYTES)
                .min(MAX_DOWNLOAD_BYTES);
            loop {
                let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > hard_cap {
                    return Err(format!(
                        "Download exceeded size limit ({hard_cap} bytes) for {url}"
                    ));
                }
                let chunk = &buf[..n];
                fp.write_all(chunk).map_err(|e| e.to_string())?;
                if let Some(ref mut h) = h256 {
                    h.update(chunk);
                }
                if let Some(ref mut h) = h512 {
                    h.update(chunk);
                }
                if let Some(ref mut h) = h1 {
                    h.update(chunk);
                }
            }
            fp.sync_all().map_err(|e| e.to_string())?;
            drop(fp);

            if let Some(exp) = expected_size
                && total != exp
            {
                return Err(format!(
                    "Size mismatch for {url}: got {total}, expected {exp}"
                ));
            }
            if let (Some(h), Some(exp)) = (h256, sha256_hex) {
                let got = hex_lower(&h.finalize());
                if got != exp.to_ascii_lowercase() {
                    return Err(format!(
                        "SHA-256 mismatch for {url}: got {got}, expected {exp}"
                    ));
                }
            }
            if let (Some(h), Some(exp)) = (h512, sha512_b64) {
                let got = base64::engine::general_purpose::STANDARD.encode(h.finalize());
                if got != exp {
                    return Err(format!(
                        "SHA-512 mismatch for {url}: got {got}, expected {exp}"
                    ));
                }
            }
            if let (Some(h), Some(exp)) = (h1, sha1_hex) {
                let got = hex_lower(&h.finalize());
                if got != exp.to_ascii_lowercase() {
                    return Err(format!(
                        "SHA-1 mismatch for {url}: got {got}, expected {exp}"
                    ));
                }
            }
            fs::rename(&part, dest).map_err(|e| e.to_string())?;
            Ok(())
        })();

        if res.is_err() && fs::symlink_metadata(&part).is_ok() {
            let _ = fs::remove_file(&part);
        }
        res
    }
}
