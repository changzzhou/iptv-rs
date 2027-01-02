//! Shared display/redaction helpers for public URLs and log lines.
//!
//! Raw candidate URLs may carry credentials in the userinfo component, tokens
//! in the query string, or fragments. Public metadata (candidate pools,
//! generation manifests, logs, runtime snapshots) must only expose the
//! redacted `display` form produced here. HTTP handlers and the actor
//! snapshot layer are expected to call these helpers instead of printing a
//! raw `url` field.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

/// Returns a public display form of `raw` with userinfo, query and fragment
/// stripped. Plain `scheme://host[:port]/path` URLs are returned unchanged.
///
/// URLs that cannot be parsed into a safe `scheme://host/path` shape are
/// replaced by an opaque `url:sha256:<prefix>` token so that no credential can
/// leak into a log line through malformed input.
pub fn display_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_extra = trimmed
        .split_once('$')
        .map_or(trimmed, |(before, _)| before)
        .trim();
    let before_fragment = without_extra
        .split_once('#')
        .map_or(without_extra, |(before, _)| before);
    let before_query = before_fragment
        .split_once('?')
        .map_or(before_fragment, |(before, _)| before);
    let Some((scheme, rest)) = before_query.split_once("://") else {
        return opaque_url_token(trimmed);
    };
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    {
        return opaque_url_token(trimmed);
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return opaque_url_token(trimmed);
    }
    format!("{scheme}://{host}{path}")
}

/// Returns a stable opaque token for values that cannot be displayed safely.
pub fn opaque_url_token(raw: &str) -> String {
    let digest = Sha256::digest(raw.trim().as_bytes());
    format!("url:sha256:{}", &hex::encode(digest)[..16])
}

/// Returns the SHA-256 hash of the raw URL, prefixed with `sha256:`.
///
/// The hash is computed over the trimmed raw URL (including query and
/// userinfo) so that two URLs that differ only by credentials remain
/// distinguishable to operators without exposing the credential itself.
pub fn url_hash(raw: &str) -> String {
    let digest = Sha256::digest(raw.trim().as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

/// Returns a stable fingerprint over the raw URL and header map.
///
/// This is stronger than `stable_result_id` (which is truncated to 24 hex
/// characters for legacy URL compatibility) and is only used as public
/// metadata, never as the raw credential itself.
pub fn source_fingerprint(url: &str, headers: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.trim().as_bytes());
    hasher.update([0x1f]);
    for (key, value) in headers {
        hasher.update(key.trim().to_ascii_lowercase().as_bytes());
        hasher.update([0x1e]);
        hasher.update(value.trim().as_bytes());
        hasher.update([0x1f]);
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Replaces header values with a redaction marker while keeping header names.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .keys()
        .map(|key| (key.clone(), REDACTED.to_string()))
        .collect()
}

/// Placeholder used when a secret value is redacted.
pub const REDACTED: &str = "<redacted>";

/// Redacts every URL embedded in free-form text (log lines, error messages
/// and stored subscription bodies), plus credential-like header lines
/// (`Authorization: ...`, `Cookie: ...`, ...).
///
/// The scanner recognises standard `scheme://` URLs and replaces each one
/// with [`display_url`]. Non-URL, non-header text is preserved unchanged.
pub fn redact_text(text: &str) -> String {
    let urls_redacted = redact_urls_in_text(text);
    redact_header_lines(&urls_redacted)
}

fn redact_urls_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    let mut copied_until = 0usize;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphabetic() {
            let mut cursor = index;
            while cursor < bytes.len()
                && (bytes[cursor].is_ascii_alphanumeric()
                    || matches!(bytes[cursor], b'+' | b'-' | b'.'))
            {
                cursor += 1;
            }
            let scheme_len = cursor - index;
            if (2..=10).contains(&scheme_len)
                && cursor + 3 <= bytes.len()
                && &bytes[cursor..cursor + 3] == b"://"
            {
                let start = index;
                let mut end = cursor + 3;
                while end < bytes.len() && !is_url_delimiter(bytes[end]) {
                    end += 1;
                }
                let mut trimmed_end = end;
                while trimmed_end > start + 1
                    && matches!(
                        bytes[trimmed_end - 1],
                        b'.' | b',' | b';' | b':' | b')' | b']' | b'}'
                    )
                {
                    trimmed_end -= 1;
                }
                output.push_str(&text[copied_until..start]);
                output.push_str(&display_url(&text[start..trimmed_end]));
                copied_until = trimmed_end;
                index = trimmed_end;
                continue;
            }
        }
        index += 1;
    }
    output.push_str(&text[copied_until..]);
    output
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-token"
            | "x-auth-token"
            | "x-access-token"
    ) || lower.starts_with("x-auth")
        || lower.starts_with("x-api-key")
        || lower.starts_with("x-token")
        || lower.starts_with("x-secret")
}

/// True when a VLC `#EXTVLCOPT:<name>=<value>` option can carry a credential
/// or a request header value (`http-authorization`, `http-cookie`,
/// `http-user-agent`, proxy credentials, ...).
fn is_sensitive_extvlcopt_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.starts_with("http-")
        || is_sensitive_header_name(&lower)
        || [
            "authorization",
            "cookie",
            "token",
            "secret",
            "password",
            "passwd",
            "user-agent",
            "referer",
            "referrer",
            "proxy",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Redacts the value of a sensitive `#EXTVLCOPT:` line while keeping the
/// option name visible for diagnostics. Matching is case-insensitive and
/// tolerates leading whitespace, which real subscription bodies contain.
fn redact_extvlcopt_line(line: &str) -> Option<String> {
    const PREFIX: &str = "#EXTVLCOPT:";
    let trimmed = line.trim_start();
    if trimmed.len() < PREFIX.len()
        || !trimmed.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let rest = &trimmed[PREFIX.len()..];
    let (name, _) = rest.split_once('=')?;
    if !is_sensitive_extvlcopt_name(name) {
        return None;
    }
    let leading = &line[..line.len() - trimmed.len()];
    let mut output = String::with_capacity(line.len());
    output.push_str(leading);
    output.push_str(&trimmed[..PREFIX.len()]);
    output.push_str(name.trim());
    output.push('=');
    output.push_str(REDACTED);
    Some(output)
}

/// Masks the value of credential-like `Name: value` lines while keeping the
/// header name visible for diagnostics.
fn redact_header_lines(text: &str) -> String {
    if !text.contains(':') {
        return text.to_string();
    }
    let had_trailing_newline = text.ends_with('\n');
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for line in text.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        if let Some(redacted) = redact_extvlcopt_line(line) {
            out.push_str(&redacted);
            continue;
        }
        if let Some((name, _)) = line.split_once(':')
            && is_sensitive_header_name(name)
        {
            out.push_str(name.trim());
            out.push_str(": ");
            out.push_str(REDACTED);
            continue;
        }
        out.push_str(line);
    }
    if had_trailing_newline && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Replaces any explicit secret values inside `text` with a redaction marker.
pub fn redact_values(text: &str, secrets: &[&str]) -> String {
    let mut output = text.to_string();
    for secret in secrets {
        let secret = secret.trim();
        if secret.len() >= 4 && output.contains(secret) {
            output = output.replace(secret, REDACTED);
        }
    }
    output
}

/// Recursively redacts a JSON value destined for an API response or report.
///
/// * keys named `url` / `urls` have their string values passed through
///   [`display_url`];
/// * keys named `headers` have every value replaced by `<redacted>`;
/// * other strings containing URLs are passed through [`redact_text`].
pub fn redact_json(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                let lower = key.to_ascii_lowercase();
                if lower == "headers" {
                    if let Value::Object(headers) = item {
                        let redacted = headers
                            .keys()
                            .map(|name| (name.clone(), Value::String(REDACTED.to_string())))
                            .collect();
                        out.insert(key.clone(), Value::Object(redacted));
                    } else {
                        out.insert(key.clone(), Value::String(REDACTED.to_string()));
                    }
                } else if lower == "url" {
                    let redacted = match item {
                        Value::String(url) => Value::String(display_url(url)),
                        other => redact_json(other),
                    };
                    out.insert(key.clone(), redacted);
                } else if lower == "urls" {
                    let redacted = match item {
                        Value::Array(urls) => Value::Array(
                            urls.iter()
                                .map(|item| match item {
                                    Value::String(url) => Value::String(display_url(url)),
                                    other => redact_json(other),
                                })
                                .collect(),
                        ),
                        other => redact_json(other),
                    };
                    out.insert(key.clone(), redacted);
                } else {
                    out.insert(key.clone(), redact_json(item));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        other => other.clone(),
    }
}

fn is_url_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b'`' | b'<' | b'>' | b'\\' | b'\n' | b'\r' | b'\t'
        )
}

#[cfg(test)]
mod tests {
    use super::{display_url, redact_json, redact_text, url_hash};

    #[test]
    fn display_url_strips_userinfo_query_and_fragment() {
        assert_eq!(
            display_url("http://alice:s3cret@example.com:8080/live/one.m3u8?token=abc#frag"),
            "http://example.com:8080/live/one.m3u8"
        );
        assert_eq!(
            display_url("https://example.com/a/b.m3u8"),
            "https://example.com/a/b.m3u8"
        );
        assert_eq!(
            display_url("http://alice:pass@[2001:db8::1]:8080/live.m3u8?key=1"),
            "http://[2001:db8::1]:8080/live.m3u8"
        );
        assert_eq!(display_url("http://example.com"), "http://example.com");
    }

    #[test]
    fn display_url_hashes_unparseable_values() {
        let shown = display_url("not-a-url token=abc");
        assert!(shown.starts_with("url:sha256:"));
        assert!(!shown.contains("token"));
    }

    #[test]
    fn redact_text_rewrites_embedded_urls() {
        let line = "Name: CCTV-1, URL: http://u:p@host/live.m3u8?token=secret, From: subscribe";
        let redacted = redact_text(line);
        assert_eq!(
            redacted,
            "Name: CCTV-1, URL: http://host/live.m3u8, From: subscribe"
        );
        assert!(!redacted.contains("secret"));
    }

    #[test]
    fn redact_json_removes_header_values_and_query_tokens() {
        let value = serde_json::json!({
            "url": "http://user:pass@host/live.m3u8?token=abc",
            "headers": {"Authorization": "Bearer abc"},
            "nested": {"text": "see http://host/a?x=1"},
        });
        let redacted = redact_json(&value);
        assert_eq!(redacted["url"], "http://host/live.m3u8");
        assert_eq!(redacted["headers"]["Authorization"], "<redacted>");
        assert_eq!(redacted["nested"]["text"], "see http://host/a");
    }

    #[test]
    fn rtmp_and_malformed_urls_never_expose_credentials() {
        assert_eq!(
            display_url("rtmp://user:pass@host/app/stream?token=1"),
            "rtmp://host/app/stream"
        );
        let unparseable = display_url("not a url?x=1#y");
        assert!(unparseable.starts_with("url:sha256:"));
        assert!(!unparseable.contains("x=1"));
    }

    #[test]
    fn text_redaction_handles_ffmpeg_stderr_urls_and_auth_headers() {
        let line = "http://user:pw@example.com/live.m3u8?token=secret: Server returned 503\nAuthorization: Bearer abc.def\nCookie: sid=123\n";
        let out = redact_text(line);
        assert!(!out.contains("secret"), "{out}");
        assert!(!out.contains("pw"), "{out}");
        assert!(!out.contains("abc.def"), "{out}");
        assert!(!out.contains("sid=123"), "{out}");
        assert!(out.contains("http://example.com/live.m3u8"));
        assert!(out.contains("Authorization: <redacted>"));
        assert!(out.contains("Server returned 503"));
    }

    #[test]
    fn extvlcopt_credentials_are_redacted_from_subscription_logs() {
        let body = "#EXTM3U\n\
#EXTINF:-1,凤凰中文\n\
#EXTVLCOPT:http-user-agent=SuperSecretUA\n\
#EXTVLCOPT:http-cookie=Cookie=session=SuperSecretCookie\n\
#EXTVLCOPT:http-authorization=Bearer SuperSecretAuth\n\
#EXTVLCOPT:http-referer=https://user:pass@example.com/live?token=QuerySecret\n\
#EXTVLCOPT:network-caching=1000\n\
http://example.com/live.m3u8?token=UrlSecret\n";
        let redacted = redact_text(body);
        assert!(!redacted.contains("SuperSecretUA"), "{redacted}");
        assert!(!redacted.contains("SuperSecretCookie"), "{redacted}");
        assert!(!redacted.contains("SuperSecretAuth"), "{redacted}");
        assert!(!redacted.contains("QuerySecret"), "{redacted}");
        assert!(!redacted.contains("UrlSecret"), "{redacted}");
        assert!(redacted.contains("#EXTVLCOPT:http-user-agent=<redacted>"));
        assert!(redacted.contains("#EXTVLCOPT:http-cookie=<redacted>"));
        assert!(redacted.contains("#EXTVLCOPT:http-authorization=<redacted>"));
        assert!(redacted.contains("#EXTVLCOPT:http-referer=<redacted>"));
        assert!(redacted.contains("#EXTVLCOPT:network-caching=1000"));
        assert!(redacted.contains("http://example.com/live.m3u8"));
    }

    #[test]
    fn extvlcopt_redaction_is_case_and_whitespace_tolerant() {
        let body = "  #extvlcopt:HTTP-AUTHORIZATION = Bearer SpacedSecret\n\
\t#EXTVLCOPT:http-cookie = sid=CookieSecret\n\
#EXTVLCOPT:http-user-agent=AgentSecret\n";
        let redacted = redact_text(body);
        assert!(!redacted.contains("SpacedSecret"), "{redacted}");
        assert!(!redacted.contains("CookieSecret"), "{redacted}");
        assert!(!redacted.contains("AgentSecret"), "{redacted}");
        assert!(
            redacted.contains("HTTP-AUTHORIZATION=<redacted>"),
            "{redacted}"
        );
        assert!(redacted.contains("http-cookie=<redacted>"), "{redacted}");
        assert!(
            redacted.contains("http-user-agent=<redacted>"),
            "{redacted}"
        );
    }

    #[test]
    fn headers_are_masked_and_fingerprint_is_sensitive_to_credentials() {
        use std::collections::BTreeMap;

        use super::{redact_headers, source_fingerprint};

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret".to_string());
        headers.insert("X-Custom".to_string(), "value".to_string());
        let redacted = redact_headers(&headers);
        assert_eq!(redacted["Authorization"], "<redacted>");
        assert_eq!(redacted["X-Custom"], "<redacted>");
        let first = source_fingerprint("http://example.com/a?token=1", &headers);
        let second = source_fingerprint("http://example.com/a?token=1", &headers);
        let changed = source_fingerprint("http://example.com/a?token=2", &headers);
        assert_eq!(first, second);
        assert_ne!(first, changed);
        assert!(first.starts_with("sha256:"));
    }

    #[test]
    fn url_hash_is_stable_and_prefixed() {
        let first = url_hash("http://host/a?token=1");
        assert_eq!(first, url_hash("http://host/a?token=1"));
        assert!(first.starts_with("sha256:"));
        assert_ne!(first, url_hash("http://host/a?token=2"));
    }
}
