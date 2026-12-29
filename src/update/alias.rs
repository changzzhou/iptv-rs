//! Channel name aliases and iptv-api-compatible `format_name` normalization.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use fancy_regex::Regex as FancyRegex;
use ferrous_opencc::{OpenCC, config::BuiltinConfig};
use regex::Regex;

const REGIONS: &[&str] = &[
    "广东",
    "北京",
    "湖南",
    "湖北",
    "浙江",
    "上海",
    "天津",
    "江苏",
    "山东",
    "河南",
    "河北",
    "山西",
    "陕西",
    "安徽",
    "重庆",
    "福建",
    "江西",
    "辽宁",
    "黑龙江",
    "吉林",
    "四川",
    "云南",
    "香港",
    "内蒙古",
    "甘肃",
    "海南",
];

#[derive(Debug, Clone)]
enum AliasPattern {
    Glob(FancyRegex),
    Explicit(FancyRegex),
}

impl AliasPattern {
    fn is_match(&self, value: &str) -> bool {
        match self {
            Self::Glob(regex) | Self::Explicit(regex) => regex.is_match(value).unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone)]
struct PatternAlias {
    pattern: AliasPattern,
    primary: String,
}

/// Alias table loaded from `alias.txt`.
#[derive(Debug, Clone, Default)]
pub struct ChannelAlias {
    primary_to_aliases: HashMap<String, Vec<String>>,
    alias_to_primary: HashMap<String, String>,
    normalized_to_primary: HashMap<String, String>,
    patterns: Vec<PatternAlias>,
}

impl ChannelAlias {
    /// Loads aliases from an existing file, or returns an empty alias table when absent.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read alias file {}", path.display()))?;
        Self::from_text(&text)
    }

    /// Parses alias lines: `primary,alias1,alias2,...`.
    pub fn from_text(text: &str) -> Result<Self> {
        let mut table = Self::default();
        for (line_number, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') || !line.contains(',') {
                continue;
            }
            let mut parts = line.split(',').map(str::trim);
            let primary = parts.next().unwrap_or_default();
            if primary.is_empty() {
                continue;
            }
            let aliases: Vec<String> = parts
                .filter(|alias| !alias.is_empty())
                .map(ToOwned::to_owned)
                .collect();

            table
                .alias_to_primary
                .insert(primary.to_string(), primary.to_string());
            table
                .normalized_to_primary
                .insert(format_name(primary), primary.to_string());
            table
                .primary_to_aliases
                .insert(primary.to_string(), aliases.clone());

            for alias in aliases {
                table
                    .alias_to_primary
                    .insert(alias.clone(), primary.to_string());
                let normalized = format_name(&alias);
                if !normalized.is_empty() {
                    table
                        .normalized_to_primary
                        .insert(normalized, primary.to_string());
                }
                let pattern = if let Some(source) = alias.strip_prefix("re:") {
                    Some(AliasPattern::Explicit(
                        FancyRegex::new(source).with_context(|| {
                            format!(
                                "invalid regular-expression alias on line {}: {source:?}",
                                line_number + 1
                            )
                        })?,
                    ))
                } else if alias.contains('*') {
                    let escaped = regex::escape(&alias).replace("\\*", ".*");
                    Some(AliasPattern::Glob(
                        FancyRegex::new(&format!("^{escaped}$"))
                            .expect("escaped alias glob must compile"),
                    ))
                } else {
                    None
                };
                if let Some(pattern) = pattern {
                    table.patterns.push(PatternAlias {
                        pattern,
                        primary: primary.to_string(),
                    });
                }
            }
        }
        Ok(table)
    }

    /// Returns the primary channel name for an alias, preserving unknown names.
    pub fn get_primary(&self, name: &str) -> String {
        let name = name.trim();
        if let Some(primary) = self.alias_to_primary.get(name) {
            return primary.clone();
        }
        if name.is_empty() {
            return String::new();
        }
        for pattern in &self.patterns {
            if pattern.pattern.is_match(name) {
                return pattern.primary.clone();
            }
        }
        let formatted = format_name(name);
        if !formatted.is_empty() {
            if let Some(primary) = self.normalized_to_primary.get(&formatted) {
                return primary.clone();
            }
        }
        name.to_string()
    }

    /// Compatibility helper for `format_channel_name`: map to the alias primary.
    pub fn format_channel_name(&self, name: &str) -> String {
        self.get_primary(name)
    }

    /// Returns true when two names map to the same primary or normalized form.
    pub fn same_channel(&self, left: &str, right: &str) -> bool {
        self.get_primary(left) == self.get_primary(right)
            || (!format_name(left).is_empty() && format_name(left) == format_name(right))
    }

    /// Returns the primary name for a template channel. Empty template names keep
    /// an empty result instead of being treated as aliases.
    pub fn primary_for_template(&self, name: &str) -> String {
        self.get_primary(name)
    }
}

/// Converts Traditional Chinese to Simplified Chinese.
pub fn to_simplified(value: &str) -> String {
    static OPENCC: OnceLock<Option<OpenCC>> = OnceLock::new();
    match OPENCC.get_or_init(|| OpenCC::from_config(BuiltinConfig::T2s).ok()) {
        Some(converter) => converter.convert(value),
        None => value.to_string(),
    }
}

/// Normalizes a channel name using iptv-api 3.1.0's effective formatting rules.
pub fn format_name(name: &str) -> String {
    static SUB_PATTERN: OnceLock<Regex> = OnceLock::new();
    static PLUS_PATTERN: OnceLock<Regex> = OnceLock::new();

    let mut normalized = to_simplified(name);
    for region in REGIONS {
        normalized = normalized.replace(&format!("{region}｜"), "");
    }

    let sub_pattern = SUB_PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\([^)]*\)|（[^）]*）|\[[^\]]*\]|「[^」]*」|超高清|高清|超清|超高|频道|电视台|普清|标清|中央|央视|电信|联通|移动|台|hd|-|_|[[:space:]]|｜)",
        )
        .expect("the channel-name normalization regex must compile")
    });
    normalized = sub_pattern.replace_all(&normalized, "").into_owned();

    let plus_pattern = PLUS_PATTERN.get_or_init(|| {
        Regex::new(r"(?i)plus").expect("the plus normalization regex must compile")
    });
    normalized = plus_pattern.replace_all(&normalized, "+").into_owned();
    normalized = normalized.replace('＋', "+");
    normalized.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{ChannelAlias, format_name};

    #[test]
    fn format_name_matches_typical_upstream_rules() {
        assert_eq!(format_name("CCTV-1 高清"), "cctv1");
        assert_eq!(format_name("CCTV-5PLUS"), "cctv5+");
        assert_eq!(format_name("CCTV-5＋"), "cctv5+");
        assert_eq!(format_name("CCTV-1（高清）"), "cctv1");
        assert_eq!(format_name("广东｜珠江频道"), "珠江");
        assert_eq!(format_name("無綫新聞台"), "无线新闻");
    }

    #[test]
    fn alias_primary_maps_normalized_and_pattern_names() {
        let alias = ChannelAlias::from_text(
            "CCTV-1,CCTV1,CCTV1综合,CCTV-1*\n\
             CCTV-5+,CCTV5+,CCTV-5*\n\
             凤凰中文,re:^凤凰.*中文$\n\
             HOY TV,*HOY TV\n",
        )
        .expect("alias fixture must parse");

        assert_eq!(alias.get_primary("CCTV1高清"), "CCTV-1");
        assert_eq!(alias.get_primary("CCTV-1 综合"), "CCTV-1");
        assert_eq!(alias.get_primary("CCTV5PLUS"), "CCTV-5+");

        let lookahead =
            ChannelAlias::from_text("CCTV-1,re:(?i)^\\s*CCTV[-\\s_]*0?1(?![0-9Kk+])[\\s\\S]*$\n")
                .expect("lookahead alias must compile");
        assert_eq!(lookahead.get_primary("CCTV-1 高清"), "CCTV-1");
        assert_eq!(lookahead.get_primary("CCTV-10"), "CCTV-10");
        assert_eq!(alias.get_primary("凤凰卫视中文"), "凤凰中文");
        assert_eq!(alias.get_primary("香港HOY TV"), "HOY TV");
        assert_eq!(alias.get_primary("未知频道"), "未知频道");
    }
}
