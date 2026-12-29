//! Parsing for templates, subscriptions, local/whitelist/blacklist inputs.

use std::collections::BTreeMap;

use super::alias::format_name;
use super::model::{insert_header, normalize_header_name};

/// One channel entry parsed from an M3U or TXT subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEntry {
    pub name: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub logo: Option<String>,
    pub group: Option<String>,
}

/// One raw template row preserving category order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateEntry {
    pub category: String,
    pub name: String,
    pub local_url: Option<String>,
}

/// Parsed `user_demo.txt`/`demo.txt` template.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateFile {
    pub entries: Vec<TemplateEntry>,
}

/// One subscription URL plus request headers and source whitelist flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeSource {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub source_whitelist: bool,
}

/// Whitelist matches in the documented priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WhitelistPriority {
    ChannelExact,
    GlobalExact,
    ChannelKeyword,
    GlobalKeyword,
}

/// Parsed `whitelist.txt`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WhitelistRules {
    pub channel_exact: Vec<(String, String)>,
    pub global_exact: Vec<String>,
    pub channel_keyword: Vec<(String, String)>,
    pub global_keyword: Vec<String>,
}

impl WhitelistRules {
    /// Parses `[WHITELIST]` and `[KEYWORDS]` sections.
    pub fn parse(text: &str) -> Self {
        let mut rules = Self::default();
        let mut section = WhitelistSection::Whitelist;
        for raw_line in text.lines() {
            let line = raw_line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let name = line[1..line.len() - 1].trim();
                section = if name.eq_ignore_ascii_case("KEYWORDS") {
                    WhitelistSection::Keywords
                } else {
                    WhitelistSection::Whitelist
                };
                continue;
            }
            let parts = split_first_comma(line);
            let (channel, value) = match parts {
                Some((left, right)) if !left.trim().is_empty() && !right.trim().is_empty() => {
                    (Some(left.trim().to_string()), right.trim().to_string())
                }
                Some(_) => continue,
                None => (None, line.to_string()),
            };
            match (section, channel) {
                (WhitelistSection::Whitelist, Some(channel)) => {
                    rules.channel_exact.push((channel, value));
                }
                (WhitelistSection::Whitelist, None) => rules.global_exact.push(value),
                (WhitelistSection::Keywords, Some(channel)) => {
                    rules.channel_keyword.push((channel, value));
                }
                (WhitelistSection::Keywords, None) => rules.global_keyword.push(value),
            }
        }
        rules
    }

    /// Returns the highest-priority whitelist match for a candidate.
    pub fn match_priority(&self, channel_names: &[&str], url: &str) -> Option<WhitelistPriority> {
        let base_url = strip_extra_info(url);
        if self.channel_exact.iter().any(|(channel, pattern)| {
            channel_matches(channel, channel_names) && strip_extra_info(pattern) == base_url
        }) {
            return Some(WhitelistPriority::ChannelExact);
        }
        if self
            .global_exact
            .iter()
            .any(|pattern| strip_extra_info(pattern) == base_url)
        {
            return Some(WhitelistPriority::GlobalExact);
        }
        if self.channel_keyword.iter().any(|(channel, keyword)| {
            channel_matches(channel, channel_names)
                && !keyword.is_empty()
                && base_url.contains(keyword)
        }) {
            return Some(WhitelistPriority::ChannelKeyword);
        }
        if self
            .global_keyword
            .iter()
            .any(|keyword| !keyword.is_empty() && base_url.contains(keyword))
        {
            return Some(WhitelistPriority::GlobalKeyword);
        }
        None
    }

    /// Returns channel-specific exact URLs in file order for preloading.
    pub fn exact_urls_for_channel(&self, channel_names: &[&str]) -> Vec<String> {
        self.channel_exact
            .iter()
            .filter(|(channel, _)| channel_matches(channel, channel_names))
            .map(|(_, url)| url.clone())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhitelistSection {
    Whitelist,
    Keywords,
}

fn channel_matches(rule_channel: &str, channel_names: &[&str]) -> bool {
    let rule_primary = format_name(rule_channel);
    channel_names.iter().any(|name| {
        name.trim() == rule_channel.trim()
            || (!rule_primary.is_empty() && format_name(name) == rule_primary)
    })
}

/// Parses a template file, preserving category and channel order.
pub fn parse_template(text: &str) -> TemplateFile {
    let mut entries = Vec::new();
    let mut category = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains("#genre#") {
            category = line
                .split_once(',')
                .map_or(line, |(prefix, _)| prefix)
                .trim()
                .to_string();
            continue;
        }
        let (name, local_url) = split_first_comma(line)
            .map(|(name, url)| {
                let url = url.trim();
                (
                    name.trim().to_string(),
                    (!url.is_empty()).then(|| url.to_string()),
                )
            })
            .unwrap_or_else(|| (line.to_string(), None));
        if !name.is_empty() {
            entries.push(TemplateEntry {
                category: category.clone(),
                name,
                local_url,
            });
        }
    }
    TemplateFile { entries }
}

/// Parses an M3U or TXT subscription body.
pub fn parse_subscription(text: &str) -> Vec<ParsedEntry> {
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with("#EXTM3U")
        || trimmed
            .lines()
            .any(|line| line.trim().starts_with("#EXTM3U"))
    {
        parse_m3u(text)
    } else {
        parse_txt_subscription(text)
    }
}

/// Parses a local source list (`local.txt`). Lines are `channel,url`.
pub fn parse_local(text: &str) -> Vec<ParsedEntry> {
    parse_txt_subscription(text)
}

/// Parses `subscribe.txt`/`user_subscribe.txt`, including `[WHITELIST]` and
/// per-source `User-Agent`/`Referer`/`Origin` key-value metadata.
pub fn parse_subscribe_sources(text: &str) -> Vec<SubscribeSource> {
    let mut sources = Vec::new();
    let mut in_whitelist = false;
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_whitelist = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("WHITELIST");
            continue;
        }
        let Some(url_start) = find_url_start(line) else {
            continue;
        };
        let url_end = line[url_start..]
            .find(|character: char| character.is_whitespace() || character == '|')
            .map_or(line.len(), |offset| url_start + offset);
        let url = line[url_start..url_end].trim().to_string();
        if url.is_empty() {
            continue;
        }
        let mut headers = BTreeMap::new();
        for token in split_tokens(&line[url_end..]) {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            let normalized = normalize_metadata_header(key);
            if let Some(normalized) = normalized {
                insert_header(&mut headers, &normalized, value);
            }
        }
        sources.push(SubscribeSource {
            url,
            headers,
            source_whitelist: in_whitelist,
        });
    }
    sources
}

/// Parses `blacklist.txt` into case-sensitive URL substrings.
pub fn parse_blacklist(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}'))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect()
}

/// Returns the first blacklist keyword contained in `url`.
pub fn blacklist_match(url: &str, keywords: &[String]) -> Option<String> {
    let url = strip_extra_info(url);
    keywords
        .iter()
        .find(|keyword| !keyword.is_empty() && url.contains(keyword.as_str()))
        .cloned()
}

/// Splits `$extra_info` from a URL without interpreting `$` in query values.
pub fn split_url_extra(url: &str) -> (&str, Option<&str>) {
    match url.split_once('$') {
        Some((base, extra)) => (base.trim(), Some(extra.trim())),
        None => (url.trim(), None),
    }
}

fn strip_extra_info(url: &str) -> &str {
    split_url_extra(url).0
}

fn parse_m3u(text: &str) -> Vec<ParsedEntry> {
    let mut entries = Vec::new();
    let mut pending: Option<PendingM3u> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending = Some(parse_extinf(rest));
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTVLCOPT:") {
            if let Some((key, value)) = rest.split_once('=') {
                if let Some(headers) = pending.as_mut().map(|pending| &mut pending.headers) {
                    insert_header(headers, key, value);
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(pending) = pending.take() {
            let url = line.trim().to_string();
            if !url.is_empty() {
                entries.push(ParsedEntry {
                    name: pending.name,
                    url,
                    headers: pending.headers,
                    logo: pending.logo,
                    group: pending.group,
                });
            }
        }
    }
    entries
}

#[derive(Debug, Default)]
struct PendingM3u {
    name: String,
    headers: BTreeMap<String, String>,
    logo: Option<String>,
    group: Option<String>,
}

fn parse_extinf(rest: &str) -> PendingM3u {
    let Some(comma_index) = find_unquoted_comma(rest) else {
        return PendingM3u {
            name: rest.trim().to_string(),
            ..PendingM3u::default()
        };
    };
    let attributes = &rest[..comma_index];
    let name = rest[comma_index + 1..].trim().to_string();
    let attrs = parse_m3u_attributes(attributes);
    let mut headers = BTreeMap::new();
    for (key, value) in &attrs {
        match key.as_str() {
            "http-user-agent" | "user-agent" | "user_agent" | "ua" => {
                insert_header(&mut headers, "User-Agent", value);
            }
            "http-referer" | "referer" | "referrer" => {
                insert_header(&mut headers, "Referer", value);
            }
            "http-origin" | "origin" => {
                insert_header(&mut headers, "Origin", value);
            }
            _ => {}
        }
    }
    PendingM3u {
        name,
        headers,
        logo: attrs.get("tvg-logo").cloned(),
        group: attrs.get("group-title").cloned(),
    }
}

fn parse_m3u_attributes(input: &str) -> BTreeMap<String, String> {
    let characters: Vec<char> = input.chars().collect();
    let mut attributes = BTreeMap::new();
    let mut index = 0;
    while index < characters.len() {
        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        let key_start = index;
        while index < characters.len()
            && !characters[index].is_whitespace()
            && characters[index] != '='
        {
            index += 1;
        }
        if index >= characters.len() || characters[index] != '=' {
            while index < characters.len() && !characters[index].is_whitespace() {
                index += 1;
            }
            continue;
        }
        let key: String = characters[key_start..index]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        index += 1;
        let value = if index < characters.len() && characters[index] == '"' {
            index += 1;
            let value_start = index;
            while index < characters.len() && characters[index] != '"' {
                index += 1;
            }
            let value: String = characters[value_start..index].iter().collect();
            if index < characters.len() {
                index += 1;
            }
            value
        } else {
            let value_start = index;
            while index < characters.len() && !characters[index].is_whitespace() {
                index += 1;
            }
            characters[value_start..index].iter().collect()
        };
        if !key.is_empty() {
            attributes.insert(key, value);
        }
    }
    attributes
}

fn parse_txt_subscription(text: &str) -> Vec<ParsedEntry> {
    let mut entries = Vec::new();
    let mut current_group: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains("#genre#") {
            current_group = line
                .split_once(',')
                .map(|(prefix, _)| prefix.trim().to_string())
                .or_else(|| {
                    line.split_once('，')
                        .map(|(prefix, _)| prefix.trim().to_string())
                });
            continue;
        }
        let Some((name, url)) = split_first_comma(line) else {
            continue;
        };
        let name = name.trim();
        let url = url.trim();
        if name.is_empty() || url.is_empty() {
            continue;
        }
        entries.push(ParsedEntry {
            name: name.to_string(),
            url: url.to_string(),
            headers: BTreeMap::new(),
            logo: None,
            group: current_group.clone(),
        });
    }
    entries
}

fn split_first_comma(line: &str) -> Option<(&str, &str)> {
    let index = match (line.find(','), line.find('，')) {
        (Some(left), Some(right)) => left.min(right),
        (Some(index), None) | (None, Some(index)) => index,
        (None, None) => return None,
    };
    let delimiter_len = line[index..].chars().next()?.len_utf8();
    Some((&line[..index], &line[index + delimiter_len..]))
}

fn find_unquoted_comma(input: &str) -> Option<usize> {
    let mut quoted = false;
    for (index, character) in input.char_indices() {
        if character == '"' {
            quoted = !quoted;
        } else if character == ',' && !quoted {
            return Some(index);
        }
    }
    None
}

fn find_url_start(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    ["http://", "https://"]
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min()
}

fn split_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for character in input.chars() {
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character.is_whitespace() || character == '|' {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn normalize_metadata_header(key: &str) -> Option<String> {
    let normalized = normalize_header_name(key);
    if normalized.is_empty() {
        return None;
    }
    Some(normalized)
}

/// Resolves an absolute or relative parsed URL against a subscription URL.
pub fn resolve_subscription_url(base: &str, candidate: &str) -> String {
    let candidate = candidate.trim();
    if reqwest::Url::parse(candidate).is_ok() {
        return candidate.to_string();
    }
    reqwest::Url::parse(base)
        .ok()
        .and_then(|base| base.join(candidate).ok())
        .map_or_else(|| candidate.to_string(), |url| url.to_string())
}

/// Validates whitespace around a submitted subscribe source line by trimming
/// accidental surrounding punctuation from copied config lines.
pub fn normalize_subscribe_url(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '"' || character == '\'')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        WhitelistPriority, WhitelistRules, blacklist_match, parse_blacklist, parse_local,
        parse_subscribe_sources, parse_subscription, parse_template, resolve_subscription_url,
        split_url_extra,
    };

    #[test]
    fn parses_m3u_names_attributes_headers_and_relative_urls() {
        let entries = parse_subscription(
            "#EXTM3U\n\
             #EXTINF:-1 tvg-logo=\"http://logo/cctv1.png\" group-title=\"央视\",CCTV-1 高清\n\
             #EXTVLCOPT:http-user-agent=okhttp/4.12\n\
             #EXTVLCOPT:http-referer=https://ref.example/\n\
             /live/cctv1.m3u8\n\
             #EXTINF:-1,Unknown\n\
             http://example.com/unknown.m3u8\n",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "CCTV-1 高清");
        assert_eq!(entries[0].url, "/live/cctv1.m3u8");
        assert_eq!(entries[0].logo.as_deref(), Some("http://logo/cctv1.png"));
        assert_eq!(entries[0].group.as_deref(), Some("央视"));
        assert_eq!(
            entries[0].headers.get("User-Agent").map(String::as_str),
            Some("okhttp/4.12")
        );
        assert_eq!(
            entries[0].headers.get("Referer").map(String::as_str),
            Some("https://ref.example/")
        );
        assert_eq!(
            resolve_subscription_url("http://source.example/list.m3u", &entries[0].url),
            "http://source.example/live/cctv1.m3u8"
        );
    }

    #[test]
    fn parses_txt_subscriptions_and_templates() {
        let entries = parse_subscription(
            "央视,#genre#\n\
             CCTV-1,http://example.com/1.m3u8\n\
             # comment\n\
             CCTV-2,http://example.com/2.m3u8\n",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].group.as_deref(), Some("央视"));

        let template = parse_template(
            "央视,#genre#\n\
             CCTV-1\n\
             CCTV-5+,http://local/5.m3u8\n\
             卫视,#genre#\n\
             广东卫视\n",
        );
        assert_eq!(template.entries.len(), 3);
        assert_eq!(
            template.entries[1].local_url.as_deref(),
            Some("http://local/5.m3u8")
        );
        assert_eq!(template.entries[2].category, "卫视");
    }

    #[test]
    fn parses_local_entries_and_dollar_extra_info() {
        let entries = parse_local("CCTV-1,http://local/1.m3u8$!\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            split_url_extra(&entries[0].url),
            ("http://local/1.m3u8", Some("!"))
        );
    }

    #[test]
    fn parses_subscribe_sections_and_metadata() {
        let sources = parse_subscribe_sources(
            "http://example.com/a.m3u UA=\"okhttp/4.12\" Referer=https://ref.example/\n\
             [WHITELIST]\n\
             http://example.com/white.m3u|User-Agent=custom\n\
             [SUBSCRIBE]\n\
             http://example.com/b.m3u\n",
        );
        assert_eq!(sources.len(), 3);
        assert_eq!(
            sources[0].headers.get("User-Agent").map(String::as_str),
            Some("okhttp/4.12")
        );
        assert!(sources[1].source_whitelist);
        assert!(!sources[2].source_whitelist);
    }

    #[test]
    fn whitelist_priority_and_channel_semantics_match_feature_matrix() {
        let rules = WhitelistRules::parse(
            "[WHITELIST]\n\
             CCTV-1,http://exact.local/a\n\
             http://global.local/a\n\
             [KEYWORDS]\n\
             CCTV-1,channel-keyword\n\
             global-keyword\n",
        );

        assert_eq!(
            rules.match_priority(&["CCTV-1", "cctv1"], "http://exact.local/a"),
            Some(WhitelistPriority::ChannelExact)
        );
        assert_eq!(
            rules.match_priority(&["CCTV-2", "cctv2"], "http://global.local/a"),
            Some(WhitelistPriority::GlobalExact)
        );
        assert_eq!(
            rules.match_priority(&["CCTV-1"], "http://other/channel-keyword/x"),
            Some(WhitelistPriority::ChannelKeyword)
        );
        assert_eq!(
            rules.match_priority(&["CCTV-2"], "http://other/global-keyword/x"),
            Some(WhitelistPriority::GlobalKeyword)
        );
        assert_eq!(rules.match_priority(&["CCTV-1"], "http://other/none"), None);
    }

    #[test]
    fn blacklist_is_case_sensitive_substring_matching() {
        let keywords = parse_blacklist("# comment\n/audio/\nBlocked\n");
        assert_eq!(
            blacklist_match("http://example.com/audio/live.m3u8", &keywords).as_deref(),
            Some("/audio/")
        );
        assert_eq!(
            blacklist_match("http://example.com/blocked/x", &keywords),
            None
        );
        assert_eq!(
            blacklist_match("http://example.com/Blocked/x", &keywords).as_deref(),
            Some("Blocked")
        );
    }
}
