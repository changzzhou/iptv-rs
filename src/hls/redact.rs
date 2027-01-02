//! Credential-safe URL, header and log redaction helpers.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

/// Redacts a URL for display: strips userinfo, query string and fragment while
/// keeping scheme/host/path so operators can still identify the source.
pub fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut url) = reqwest::Url::parse(trimmed) {
        let _ = url.set_password(None);
        let _ = url.set_username("");
        url.set_query(None);
        url.set_fragment(None);
        return url.to_string();
    }
    // Best-effort fallback for non-standard spellings.
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    if let Some(scheme_end) = without_query.find("://") {
        let prefix_end = scheme_end + 3;
        let rest = &without_query[prefix_end..];
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at) = authority.rfind('@') {
            let host = &authority[at + 1..];
            return format!(
                "{}{}{}",
                &without_query[..prefix_end],
                host,
                &rest[authority_end..]
            );
        }
    }
    without_query.to_string()
}

/// Returns a stable short SHA-256 fingerprint of the raw URL + header pairs.
/// Raw credentials never leave this function.
pub fn hash_source(url: &str, headers: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    for (key, value) in headers {
        hasher.update(b"\0");
        hasher.update(key.to_ascii_lowercase().as_bytes());
        hasher.update(b"\0");
        hasher.update(value.as_bytes());
    }
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

/// Masks every header value while keeping header names visible for diagnostics.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .keys()
        .map(|key| (key.clone(), "***".to_string()))
        .collect()
}

/// Redacts URLs and credential-like header lines embedded in free-form text
/// such as ffmpeg stderr or error messages.
pub fn redact_text(text: &str) -> String {
    let mut redacted = redact_urls_in_text(text);
    redacted = redact_header_lines(&redacted);
    redacted
}

fn redact_urls_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let rest = &text[index..];
        let lower = rest.to_ascii_lowercase();
        let starts_http = lower.starts_with("http://") || lower.starts_with("https://");
        if starts_http {
            let mut end = index;
            while end < bytes.len() {
                let ch = bytes[end] as char;
                if ch.is_ascii_whitespace()
                    || matches!(ch, '"' | '\'' | '<' | '>' | ')' | ']' | ',' | ';')
                {
                    break;
                }
                end += 1;
            }
            // Trim a trailing colon some ffmpeg diagnostics attach to URLs.
            let mut token_end = end;
            while token_end > index && bytes[token_end - 1] == b':' {
                token_end -= 1;
            }
            let token = &text[index..token_end];
            output.push_str(&redact_url(token));
            if token_end < end {
                output.push_str(&text[token_end..end]);
            }
            index = end;
        } else {
            let ch = rest.chars().next().unwrap_or('\0');
            output.push(ch);
            index += ch.len_utf8();
        }
    }
    output
}

fn redact_header_lines(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        if let Some((name, _)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "authorization"
                || lower == "proxy-authorization"
                || lower == "cookie"
                || lower == "set-cookie"
                || lower.starts_with("x-auth")
                || lower == "x-api-key"
                || lower == "x-token"
            {
                lines.push(format!("{}: ***", name.trim()));
                continue;
            }
        }
        lines.push(line.to_string());
    }
    let had_trailing_newline = text.ends_with('\n');
    let mut joined = lines.join("\n");
    if had_trailing_newline && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{hash_source, redact_headers, redact_text, redact_url};

    #[test]
    fn url_redaction_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url("http://user:secret@example.com:8080/live/index.m3u8?token=abc#frag"),
            "http://example.com:8080/live/index.m3u8"
        );
        assert_eq!(
            redact_url("https://example.com/live.m3u8?key=123"),
            "https://example.com/live.m3u8"
        );
        assert_eq!(redact_url("not a url?x=1#y"), "not a url");
        assert_eq!(
            redact_url("rtmp://user:pass@host/app/stream?token=1"),
            "rtmp://host/app/stream"
        );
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
        assert!(out.contains("Authorization: ***"));
        assert!(out.contains("Server returned 503"));
    }

    #[test]
    fn headers_are_masked_and_hash_is_stable_and_sensitive_to_credentials() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret".to_string());
        headers.insert("X-Custom".to_string(), "value".to_string());
        let redacted = redact_headers(&headers);
        assert_eq!(redacted["Authorization"], "***");
        assert_eq!(redacted["X-Custom"], "***");
        let first = hash_source("http://example.com/a?token=1", &headers);
        let second = hash_source("http://example.com/a?token=1", &headers);
        let changed = hash_source("http://example.com/a?token=2", &headers);
        assert_eq!(first, second);
        assert_ne!(first, changed);
        assert_eq!(first.len(), 16);
    }
}
