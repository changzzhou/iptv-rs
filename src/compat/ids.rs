//! Stable identifiers compatible with iptv-api 3.1.0.
//!
//! `stable_result_id` deliberately formats the JSON payload without relying on
//! a serializer's defaults: Python's `json.dumps(..., ensure_ascii=False,
//! sort_keys=True, separators=(",", ":"))` has a precise byte-level contract.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

const ID_HEX_LEN: usize = 24;

/// Returns the legacy 24-hex result id for a source URL and headers.
///
/// The URL is trimmed and `$extra_info` is removed before hashing. Header names
/// are stripped and lowercased; values are stripped and `None` values are
/// omitted. The output matches iptv-api's Python implementation byte for byte.
pub fn stable_result_id(
    url: &str,
    headers: impl IntoIterator<Item = (String, Option<String>)>,
) -> String {
    let normalized_url = url.split_once('$').map_or(url, |(before, _)| before).trim();

    let mut raw_headers: Vec<(String, Option<String>)> = headers.into_iter().collect();
    raw_headers.sort_by_cached_key(|(left, _)| left.to_lowercase());

    let mut normalized_headers: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in raw_headers {
        let Some(value) = value else {
            continue;
        };
        normalized_headers.insert(
            python_strip(&key).to_lowercase(),
            python_strip(&value).to_string(),
        );
    }

    let mut payload = String::with_capacity(64 + normalized_url.len());
    payload.push_str("{\"headers\":{");
    for (index, (key, value)) in normalized_headers.iter().enumerate() {
        if index > 0 {
            payload.push(',');
        }
        payload.push_str(&python_json_string(key));
        payload.push(':');
        payload.push_str(&python_json_string(value));
    }
    payload.push_str("},\"url\":");
    payload.push_str(&python_json_string(normalized_url));
    payload.push('}');

    let digest = Sha256::digest(payload.as_bytes());
    hex::encode(digest)[..ID_HEX_LEN].to_string()
}

/// Returns the internal channel id from a category and primary channel name.
pub fn stable_channel_id(category: &str, name: &str) -> String {
    let payload = format!("{}\u{1f}{}", category.trim(), name.trim());
    let digest = Sha256::digest(payload.as_bytes());
    hex::encode(digest)[..ID_HEX_LEN].to_string()
}

/// Matches Python `str.isspace()`: Rust already covers Unicode whitespace, and
/// Python additionally treats the ASCII information separators as whitespace.
fn python_strip(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character.is_whitespace() || ('\u{001c}'..='\u{001f}').contains(&character)
    })
}

/// Encodes a string exactly like Python `json.dumps(s, ensure_ascii=False)`.
fn python_json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\u{0008}' => escaped.push_str("\\b"),
            '\u{000c}' => escaped.push_str("\\f"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(escaped, "\\u{:04x}", control as u32);
            }
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests {
    use super::{stable_channel_id, stable_result_id};

    fn id(url: &str) -> String {
        stable_result_id(url, Vec::<(String, Option<String>)>::new())
    }

    #[test]
    fn matches_production_vectors() {
        assert_eq!(
            id("http://122.136.195.178:8085/hls/1/index.m3u8"),
            "2db641b54bb7f1bef9abc43f"
        );
        assert_eq!(
            id(
                "http://218.104.239.114:9901/tsfile/live/0001_1.m3u8?key=txiptv&playlive=1&authid=0"
            ),
            "db67217cdcb6ca70baade04e"
        );
        assert_eq!(
            id("https://shangyan-livod-cdn.cmsrict.com/gitv_live/G_CCTV-1-HQ/G_CCTV-1-HQ.m3u8"),
            "08c98505e72cc5d944d93aa5"
        );
    }

    #[test]
    fn normalizes_headers_unicode_and_spaces() {
        let headers = vec![
            (" X-Token ".to_string(), Some("  值\t ".to_string())),
            ("Accept".to_string(), Some(" application/json ".to_string())),
            ("X-Empty".to_string(), Some("   ".to_string())),
            ("X-None".to_string(), None),
        ];
        let got = stable_result_id("  https://example.com/直播/频道 1.m3u8  $hdr=1", headers);
        // Generated with Python:
        // payload = '{"headers":{"accept":"application/json","x-empty":"","x-token":"值"},"url":"https://example.com/直播/频道 1.m3u8"}'
        // sha256(payload.encode("utf-8")).hexdigest()[:24]
        assert_eq!(got, "5895997b7ab597afd2352a90");
    }

    #[test]
    fn matches_python_escaping_for_control_quotes_backslashes_and_emoji() {
        let headers = vec![
            (
                "X-Control".to_string(),
                Some("  a\"b\\c\n\t😀\u{2028}\u{0001}  ".to_string()),
            ),
            ("A".to_string(), Some(" 值 ".to_string())),
        ];
        let got = stable_result_id("https://example.com/直播/频道 1.m3u8", headers);
        // Python:
        // json.dumps({"url": "https://example.com/直播/频道 1.m3u8",
        //             "headers": {"a": "值",
        //                         "x-control": "a\"b\\c\n\t😀\u2028\u0001"}},
        //            ensure_ascii=False, sort_keys=True, separators=(",", ":"))
        assert_eq!(got, "4dd62507014398169341b72b");
    }

    #[test]
    fn strips_extra_info_and_normalizes_referer_and_user_agent() {
        let got = stable_result_id(
            "  http://example.com/live.m3u8  $foo=bar",
            vec![
                ("User-Agent".to_string(), Some("okhttp/4.12".to_string())),
                (
                    "Referer".to_string(),
                    Some("https://example.com/a?x=1&y=2".to_string()),
                ),
            ],
        );
        assert_eq!(got, "17b9cb02e4606f880be5ef43");
    }

    #[test]
    fn header_order_is_not_significant() {
        let first = stable_result_id(
            "https://example.com/a.m3u8",
            vec![
                ("User-Agent".to_string(), Some("okhttp".to_string())),
                (
                    "Referer".to_string(),
                    Some("https://example.com/".to_string()),
                ),
            ],
        );
        let second = stable_result_id(
            "https://example.com/a.m3u8",
            vec![
                (
                    "referer".to_string(),
                    Some(" https://example.com/ ".to_string()),
                ),
                ("user-agent".to_string(), Some("okhttp".to_string())),
            ],
        );
        assert_eq!(first, second);
    }

    #[test]
    fn channel_id_matches_definition() {
        assert_eq!(
            stable_channel_id(" 央视 ", " CCTV-1 "),
            "a8685905e17da21644ff35a7"
        );
    }
}
