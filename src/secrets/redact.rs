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
/// and stored subscription bodies).
///
/// The scanner recognises standard `scheme://` URLs and replaces each one
/// with [`display_url`]. Non-URL text is preserved unchanged.
pub fn redact_text(text: &str) -> String {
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
    fn url_hash_is_stable_and_prefixed() {
        let first = url_hash("http://host/a?token=1");
        assert_eq!(first, url_hash("http://host/a?token=1"));
        assert!(first.starts_with("sha256:"));
        assert_ne!(first, url_hash("http://host/a?token=2"));
    }
}
