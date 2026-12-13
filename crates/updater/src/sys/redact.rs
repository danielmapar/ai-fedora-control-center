use crate::model::TaskResult;
use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

const SENSITIVE_FLAGS: &[&str] = &[
    "--token",
    "--access-token",
    "--id-token",
    "--refresh-token",
    "--api-key",
    "--apikey",
    "--password",
    "--passwd",
    "--secret",
    "--auth-token",
    "--client-secret",
    "--private-key",
    "--bearer",
    "--auth",
    "--user",
    "-u",
    "--proxy-user",
];

const SENSITIVE_HEADER_PREFIXES: &[&str] = &[
    "authorization:",
    "proxy-authorization:",
    "x-api-key:",
    "x-auth-token:",
    "cookie:",
    "set-cookie:",
];

fn is_sensitive_env_key(key: &str) -> bool {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return false;
    }
    let up = key.to_ascii_uppercase();
    up.ends_with("_TOKEN")
        || up.ends_with("_KEY")
        || up.ends_with("_SECRET")
        || up.ends_with("_PASSWORD")
        || up.ends_with("_PASSWD")
        || matches!(
            up.as_str(),
            "TOKEN" | "PASSWORD" | "PASSWD" | "SECRET" | "API_KEY" | "AUTH_TOKEN" | "ACCESS_TOKEN"
        )
}

/// Centralized secret redaction applied before ANY debug log, console output, snapshot, or JSON report.
/// Strips bearer/basic/token auth headers (including quoted multiword values), API keys,
/// URL user:pass@ credentials, query-string secret parameters, and sensitive CLI/env values.
pub fn redact_secrets(input: &str) -> String {
    static AUTH_HDR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(authorization\s*[:=]\s*(?:bearer|basic|token)\s+)(?:"[^"]*"|'[^']*'|[^\s"',;]+)"#,
        )
        .unwrap()
    });
    static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(\bbearer\s+)(?:"[^"]*"|'[^']*'|[A-Za-z0-9._~+/=-]{8,})"#).unwrap()
    });
    static TOKEN_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:gh[pousr]_[A-Za-z0-9_]{8,}|github_pat_[A-Za-z0-9_]{10,}|sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{12,}|AIza[0-9A-Za-z_-]{16,}|(?:AKIA|ASIA)[0-9A-Z]{16})\b",
        )
        .unwrap()
    });
    static URL_CREDS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"((?:https?|ssh|ftp|git)://)([^/\s:@]+:[^/\s@]+)@").unwrap());
    static QUERY_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)([?&](?:token|access_token|id_token|refresh_token|api_key|apikey|key|secret|password|passwd|auth|sig|signature|x-amz-signature|x-amz-security-token)=)([^&\s"'<>]+)"#,
        )
        .unwrap()
    });
    static FLAG_OR_ENV_SECRET_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)((?:--(?:token|access-token|id-token|refresh-token|api-key|apikey|password|passwd|secret|auth-token|client-secret|private-key|bearer)|(?:GITHUB_TOKEN|GH_TOKEN|API_KEY|AUTH_TOKEN|ACCESS_TOKEN|PASSWORD|SECRET)[A-Z0-9_]*)(?:=|\s+))(?:"[^"]*"|'[^']*'|[^\s"']+)"#,
        )
        .unwrap()
    });

    if input.is_empty() {
        return String::new();
    }
    let s1 = AUTH_HDR_RE.replace_all(input, "${1}[REDACTED]");
    let s2 = BEARER_RE.replace_all(s1.as_ref(), "${1}[REDACTED]");
    let s3 = URL_CREDS_RE.replace_all(s2.as_ref(), "${1}[REDACTED]@");
    let s4 = QUERY_SECRET_RE.replace_all(s3.as_ref(), "${1}[REDACTED]");
    let s5 = FLAG_OR_ENV_SECRET_RE.replace_all(s4.as_ref(), "${1}[REDACTED]");
    let s6: Cow<'_, str> = TOKEN_PREFIX_RE.replace_all(s5.as_ref(), "[REDACTED]");
    s6.into_owned()
}

/// Redact each CLI argument BEFORE joining (R2-16) so multiword and quoted secret values
/// passed via `--flag <val>`, `--flag=<val>`, `-H "Authorization: ..."`, or `KEY=<val>`
/// never leak trailing words across argument boundaries.
pub fn redact_argv(argv: &[&str]) -> String {
    let mut out = Vec::with_capacity(argv.len());
    let mut redact_next_value = false;
    let mut redact_next_header = false;

    for &arg in argv {
        if redact_next_value {
            out.push("[REDACTED]".to_string());
            redact_next_value = false;
            continue;
        }
        if redact_next_header {
            redact_next_header = false;
            let trimmed_start = arg.trim_start();
            let low = trimmed_start.to_ascii_lowercase();
            if let Some(prefix) = SENSITIVE_HEADER_PREFIXES
                .iter()
                .find(|p| low.starts_with(**p))
            {
                let colon_idx = prefix.len();
                out.push(format!("{} [REDACTED]", &trimmed_start[..colon_idx]));
            } else {
                out.push(redact_secrets(arg));
            }
            continue;
        }

        let low = arg.to_ascii_lowercase();
        if low == "-h" || low == "--header" {
            out.push(arg.to_string());
            redact_next_header = true;
            continue;
        }
        if SENSITIVE_FLAGS.iter().any(|f| *f == low) {
            out.push(arg.to_string());
            redact_next_value = true;
            continue;
        }
        if let Some((lhs, _rhs)) = arg.split_once('=') {
            let lhs_low = lhs.to_ascii_lowercase();
            if SENSITIVE_FLAGS.iter().any(|f| *f == lhs_low) || is_sensitive_env_key(lhs) {
                out.push(format!("{lhs}=[REDACTED]"));
                continue;
            }
        }
        // Also catch inline sensitive HTTP header passed without preceding `-H` flag
        let trimmed_start = arg.trim_start();
        let trimmed_low = trimmed_start.to_ascii_lowercase();
        if let Some(prefix) = SENSITIVE_HEADER_PREFIXES
            .iter()
            .find(|p| trimmed_low.starts_with(**p))
        {
            out.push(format!("{} [REDACTED]", &trimmed_start[..prefix.len()]));
            continue;
        }

        out.push(redact_secrets(arg));
    }

    out.join(" ")
}

pub fn sanitize_task_result(r: &TaskResult) -> TaskResult {
    let mut out = r.clone();
    out.before = redact_secrets(&out.before);
    out.after = redact_secrets(&out.after);
    out.notes = out.notes.iter().map(|n| redact_secrets(n)).collect();
    out.error = out.error.as_deref().map(redact_secrets);
    out.defer_reason = out.defer_reason.as_deref().map(redact_secrets);
    out
}
