//! M3 candidate models, quality filters, sorting and selection.

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;

use crate::compat::ids::stable_result_id;
use crate::domain::source::SourceOrigin;

use super::config::{IpFamily, Resolution, SpeedTestMode, UpdateConfig};

/// Final status of a candidate in the update pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    NotTested,
    Valid,
    Unreachable,
    Timeout,
    FilteredSpeed,
    FilteredResolution,
    FilteredAd,
    FilteredBlacklist,
    FilteredProtocol,
    FilteredOrigin,
}

impl TestStatus {
    /// Returns the string used in JSONL and text logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotTested => "not_tested",
            Self::Valid => "valid",
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::FilteredSpeed => "filtered_speed",
            Self::FilteredResolution => "filtered_resolution",
            Self::FilteredAd => "filtered_ad",
            Self::FilteredBlacklist => "filtered_blacklist",
            Self::FilteredProtocol => "filtered_protocol",
            Self::FilteredOrigin => "filtered_origin",
        }
    }
}

impl fmt::Display for TestStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One candidate URL tracked through speed testing and output selection.
#[derive(Debug, Clone)]
pub struct UpdateCandidate {
    pub id: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub origin: SourceOrigin,
    pub extra_info: Option<String>,
    pub ipv_type: IpFamily,
    pub resolution: Option<Resolution>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub video_profile: Option<String>,
    pub video_level: Option<String>,
    pub pix_fmt: Option<String>,
    pub bit_depth: Option<u8>,
    pub b_frames: Option<bool>,
    pub gop_frames: Option<u32>,
    pub video_bitrate_kbps: Option<u32>,
    pub audio_bitrate_kbps: Option<u32>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u8>,
    pub delay_ms: i64,
    pub speed_mib_s: f64,
    pub status: TestStatus,
    pub valid: bool,
    pub tested: bool,
    pub selected: bool,
    pub output_order: Option<usize>,
    pub order: usize,
}

impl UpdateCandidate {
    /// Builds a candidate and computes its legacy stable result id.
    pub fn new(
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
        origin: SourceOrigin,
        extra_info: Option<String>,
        order: usize,
    ) -> Self {
        let url = url.into();
        let id = stable_result_id(
            &url,
            headers
                .iter()
                .map(|(key, value)| (key.clone(), Some(value.clone()))),
        );
        let ipv_type = IpFamily::from_url(&url);
        Self {
            id,
            url,
            headers,
            origin,
            extra_info,
            ipv_type,
            resolution: None,
            fps: None,
            video_codec: None,
            audio_codec: None,
            video_profile: None,
            video_level: None,
            pix_fmt: None,
            bit_depth: None,
            b_frames: None,
            gop_frames: None,
            video_bitrate_kbps: None,
            audio_bitrate_kbps: None,
            audio_sample_rate: None,
            audio_channels: None,
            delay_ms: -1,
            speed_mib_s: 0.0,
            status: TestStatus::NotTested,
            valid: false,
            tested: false,
            selected: false,
            output_order: None,
            order,
        }
    }

    /// Returns true for whitelist/HLS candidates that bypass speed testing.
    pub fn is_special(&self) -> bool {
        matches!(self.origin, SourceOrigin::Whitelist | SourceOrigin::Hls)
    }

    /// Returns the display name for the source origin.
    pub fn origin_name(&self) -> &'static str {
        origin_name(self.origin)
    }
}

/// Per-template channel state during one update run.
#[derive(Debug, Clone)]
pub struct ChannelPlan {
    pub key: crate::domain::channel::ChannelKey,
    /// Opaque canonical channel id assigned by the identity registry. `None`
    /// while a new/ambiguous channel awaits owner confirmation.
    pub channel_id: Option<String>,
    pub category: String,
    pub name: String,
    pub primary: String,
    pub normalized: String,
    pub logo: Option<String>,
    pub candidates: Vec<UpdateCandidate>,
}

impl ChannelPlan {
    /// Marks all candidates selected by the quality/sort rules.
    pub fn apply_filters_and_sort(&mut self, config: &UpdateConfig) -> Vec<usize> {
        filter_and_sort(&mut self.candidates, config)
    }
}

/// An unmatch record produced while parsing a subscription.
#[derive(Debug, Clone)]
pub struct UnmatchedEntry {
    pub name: String,
    pub url: String,
    pub source: String,
}

/// Returns the Chinese display name for a source origin.
pub fn origin_name(origin: SourceOrigin) -> &'static str {
    match origin {
        SourceOrigin::Hls => "HLS",
        SourceOrigin::Candidates => "候选源",
        SourceOrigin::Local => "本地源",
        SourceOrigin::Whitelist => "白名单",
        SourceOrigin::Subscribe => "订阅源",
    }
}

/// Normalizes a header name while preserving the conventional spelling.
pub fn normalize_header_name(key: &str) -> String {
    let key = key
        .trim()
        .strip_prefix("http-")
        .unwrap_or(key.trim())
        .trim();
    match key.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
        "useragent" | "ua" => "User-Agent".to_string(),
        "referer" | "referrer" => "Referer".to_string(),
        "origin" => "Origin".to_string(),
        other => other.to_string(),
    }
}

/// Inserts a header while replacing any case-insensitive duplicate.
pub fn insert_header(headers: &mut BTreeMap<String, String>, key: &str, value: &str) {
    let key = normalize_header_name(key);
    let value = value.trim().trim_matches('"').to_string();
    if key.is_empty() || value.is_empty() {
        return;
    }
    headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
    headers.insert(key, value);
}

/// Applies speed/resolution filters to every candidate in place.
pub fn apply_quality_filters(candidates: &mut [UpdateCandidate], config: &UpdateConfig) {
    for candidate in candidates {
        candidate.selected = false;
        candidate.output_order = None;
        if candidate.is_special() {
            candidate.valid = true;
            candidate.status = TestStatus::Valid;
            continue;
        }
        if config.mode == SpeedTestMode::Manual {
            candidate.valid = true;
            candidate.status = TestStatus::NotTested;
            continue;
        }
        if !candidate.tested {
            candidate.valid = false;
            if candidate.status == TestStatus::NotTested {
                candidate.status = TestStatus::Unreachable;
            }
            continue;
        }
        if candidate.delay_ms < 0
            || !candidate.speed_mib_s.is_finite()
            || candidate.speed_mib_s <= 0.0
        {
            candidate.valid = false;
            if matches!(candidate.status, TestStatus::Valid | TestStatus::NotTested) {
                candidate.status = TestStatus::Unreachable;
            }
            continue;
        }
        if !config.open_supply && config.open_filter_speed {
            let required = config.required_speed(candidate.resolution);
            if candidate.speed_mib_s + f64::EPSILON < required {
                candidate.valid = false;
                candidate.status = TestStatus::FilteredSpeed;
                continue;
            }
        }
        if !config.open_supply && config.open_filter_resolution {
            if let Some(resolution) = candidate.resolution {
                let pixels = resolution.pixels();
                if pixels < config.min_resolution.pixels()
                    || pixels > config.max_resolution.pixels()
                {
                    candidate.valid = false;
                    candidate.status = TestStatus::FilteredResolution;
                    continue;
                }
            }
        }
        candidate.valid = true;
        candidate.status = TestStatus::Valid;
    }
}

/// Filters, sorts and selects candidates for one channel.
///
/// Selection order is: whitelist/HLS special candidates first in their original
/// order, then valid regular candidates sorted by `sort_by`, optional origin
/// preference, optional IPv4/IPv6 buckets, and finally `output_urls_limit`.
pub fn filter_and_sort(candidates: &mut [UpdateCandidate], config: &UpdateConfig) -> Vec<usize> {
    apply_quality_filters(candidates, config);

    let mut special_indices = Vec::new();
    let mut regular_indices = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if !config.ipv_type.allows(candidate.ipv_type) {
            continue;
        }
        if candidate.is_special() {
            special_indices.push(index);
        } else if candidate.valid {
            regular_indices.push(index);
        }
    }

    regular_indices
        .sort_by(|left, right| compare_candidates(&candidates[*left], &candidates[*right], config));

    let ordered_regular = order_regular(candidates, &regular_indices, config);

    let mut selected_indices = Vec::new();
    for index in special_indices.into_iter().chain(ordered_regular) {
        if selected_indices.len() >= config.output_urls_limit {
            break;
        }
        if !candidates[index].selected {
            candidates[index].selected = true;
            candidates[index].output_order = Some(selected_indices.len());
            selected_indices.push(index);
        }
    }
    selected_indices
}

fn compare_candidates(
    left: &UpdateCandidate,
    right: &UpdateCandidate,
    config: &UpdateConfig,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    for key in &config.sort_by {
        let ordering = match key {
            super::config::SortKey::Speed => right.speed_mib_s.total_cmp(&left.speed_mib_s),
            super::config::SortKey::Delay => left.delay_ms.cmp(&right.delay_ms),
            super::config::SortKey::Resolution => {
                resolution_pixels(right.resolution).cmp(&resolution_pixels(left.resolution))
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.order.cmp(&right.order)
}

fn resolution_pixels(resolution: Option<Resolution>) -> u128 {
    resolution.map_or(0, Resolution::pixels)
}

fn order_regular(
    candidates: &[UpdateCandidate],
    sorted: &[usize],
    config: &UpdateConfig,
) -> Vec<usize> {
    let families: Vec<IpFamily> = if config.ipv_type_prefer.is_empty() {
        vec![IpFamily::Ipv4, IpFamily::Ipv6]
    } else {
        config.ipv_type_prefer.clone()
    };
    let filter_families = !config.ipv_type_prefer.is_empty();

    if !config.origin_type_prefer.is_empty() {
        let mut ordered = Vec::new();
        for origin in &config.origin_type_prefer {
            for family in &families {
                for index in sorted {
                    let candidate = &candidates[*index];
                    if candidate.origin == *origin && candidate.ipv_type == *family {
                        ordered.push(*index);
                    }
                }
            }
        }
        return ordered;
    }

    if !filter_families {
        return sorted.to_vec();
    }

    let mut ordered = Vec::new();
    for family in families {
        for index in sorted {
            if candidates[*index].ipv_type == family {
                ordered.push(*index);
            }
        }
    }
    ordered
}

/// Returns selected candidates in final output order.
pub fn selected_candidates(channel: &ChannelPlan) -> Vec<&UpdateCandidate> {
    let mut selected: Vec<&UpdateCandidate> = channel
        .candidates
        .iter()
        .filter(|candidate| candidate.selected)
        .collect();
    selected.sort_by_key(|candidate| candidate.output_order.unwrap_or(usize::MAX));
    selected
}

/// Returns selected candidates belonging to one protocol family for the
/// optional `ipv4/` and `ipv6/` output trees.
pub fn selected_by_family(
    candidates: &[UpdateCandidate],
    family: IpFamily,
) -> Vec<UpdateCandidate> {
    candidates
        .iter()
        .filter(|candidate| candidate.selected && candidate.ipv_type == family)
        .cloned()
        .collect()
}

/// Matches `<glob>` against a channel display name, primary name or
/// `category/name` composite. `*` and `?` are supported.
pub fn matches_channel_glob(channel: &ChannelPlan, glob: &str) -> bool {
    let glob = glob.trim();
    if glob.is_empty() {
        return true;
    }
    ["name", "primary", "category/name"].iter().any(|field| {
        let value = match *field {
            "name" => channel.name.as_str(),
            "primary" => channel.primary.as_str(),
            _ => return false,
        };
        glob_matches(value, glob)
    }) || glob_matches(&format!("{}/{}", channel.category, channel.name), glob)
}

/// Small glob matcher used by `--channels`; comma-separated alternatives are
/// accepted as a convenience.
pub fn glob_matches(value: &str, pattern: &str) -> bool {
    pattern
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .any(|part| glob_matches_one(value, part))
}

fn glob_matches_one(value: &str, pattern: &str) -> bool {
    let value: Vec<char> = value.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let mut memo = vec![vec![None; pattern.len() + 1]; value.len() + 1];

    fn go(
        value: &[char],
        pattern: &[char],
        vi: usize,
        pi: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(result) = memo[vi][pi] {
            return result;
        }
        let result = if pi == pattern.len() {
            vi == value.len()
        } else if pattern[pi] == '*' {
            go(value, pattern, vi, pi + 1, memo)
                || (vi < value.len() && go(value, pattern, vi + 1, pi, memo))
        } else if vi < value.len()
            && (pattern[pi] == '?' || pattern[pi].eq_ignore_ascii_case(&value[vi]))
        {
            go(value, pattern, vi + 1, pi + 1, memo)
        } else {
            false
        };
        memo[vi][pi] = Some(result);
        result
    }

    go(&value, &pattern, 0, 0, &mut memo)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]

    use super::{
        TestStatus, UpdateCandidate, apply_quality_filters, filter_and_sort, glob_matches,
    };
    use crate::domain::source::SourceOrigin;
    use crate::update::config::{IpFamily, Resolution, SortKey, SpeedTestMode, UpdateConfig};
    use std::collections::BTreeMap;

    fn candidate(
        url: &str,
        origin: SourceOrigin,
        speed: f64,
        delay: i64,
        resolution: Option<(u64, u64)>,
        family: IpFamily,
        order: usize,
    ) -> UpdateCandidate {
        let mut candidate = UpdateCandidate::new(url, BTreeMap::new(), origin, None, order);
        candidate.ipv_type = family;
        candidate.speed_mib_s = speed;
        candidate.delay_ms = delay;
        candidate.tested = origin != SourceOrigin::Whitelist;
        candidate.status = if candidate.tested {
            TestStatus::Valid
        } else {
            TestStatus::NotTested
        };
        candidate.resolution = resolution.map(|(width, height)| Resolution { width, height });
        candidate
    }

    #[test]
    fn filters_by_resolution_speed_map_and_sorts_speed_then_delay() {
        let mut config = UpdateConfig::default();
        config.output_urls_limit = 10;
        config.ipv_type_prefer = vec![IpFamily::Ipv4, IpFamily::Ipv6];

        let mut candidates = vec![
            candidate(
                "http://example.com/w.m3u8",
                SourceOrigin::Whitelist,
                0.0,
                -1,
                None,
                IpFamily::Ipv4,
                0,
            ),
            candidate(
                "http://example.com/slow720.m3u8",
                SourceOrigin::Subscribe,
                0.55,
                10,
                Some((1280, 720)),
                IpFamily::Ipv4,
                1,
            ),
            candidate(
                "http://example.com/fast720.m3u8",
                SourceOrigin::Subscribe,
                2.0,
                80,
                Some((1280, 720)),
                IpFamily::Ipv4,
                2,
            ),
            candidate(
                "http://example.com/1080a.m3u8",
                SourceOrigin::Subscribe,
                1.5,
                50,
                Some((1920, 1080)),
                IpFamily::Ipv4,
                3,
            ),
            candidate(
                "http://example.com/1080b.m3u8",
                SourceOrigin::Subscribe,
                1.5,
                20,
                Some((1920, 1080)),
                IpFamily::Ipv4,
                4,
            ),
            candidate(
                "http://example.com/low.m3u8",
                SourceOrigin::Local,
                4.0,
                5,
                Some((640, 360)),
                IpFamily::Ipv4,
                5,
            ),
        ];

        apply_quality_filters(&mut candidates, &config);
        assert_eq!(candidates[1].status, TestStatus::FilteredSpeed);
        assert_eq!(candidates[5].status, TestStatus::FilteredResolution);
        assert!(
            candidates[0].valid,
            "whitelist entries bypass speed filtering"
        );

        let mut candidates_copy = candidates.clone();
        let selected = filter_and_sort(&mut candidates_copy, &config);
        assert_eq!(selected.len(), 4);
        assert_eq!(candidates_copy[selected[0]].origin, SourceOrigin::Whitelist);
        assert_eq!(
            candidates_copy[selected[1]].url,
            "http://example.com/fast720.m3u8"
        );
        assert_eq!(candidates_copy[selected[2]].delay_ms, 20);
        assert_eq!(candidates_copy[selected[3]].delay_ms, 50);

        config.output_urls_limit = 2;
        let selected = filter_and_sort(&mut candidates_copy, &config);
        assert_eq!(
            selected.len(),
            2,
            "output_urls_limit includes whitelist slots"
        );
        assert_eq!(candidates_copy[selected[0]].origin, SourceOrigin::Whitelist);
        assert_eq!(
            candidates_copy[selected[1]].url,
            "http://example.com/fast720.m3u8"
        );
    }

    #[test]
    fn applies_output_limit_and_ipv_buckets() {
        let mut config = UpdateConfig::default();
        config.output_urls_limit = 3;
        config.ipv_type_prefer = vec![IpFamily::Ipv6, IpFamily::Ipv4];

        let mut candidates = vec![
            candidate(
                "http://[2001:db8::1]/slow.m3u8",
                SourceOrigin::Subscribe,
                1.0,
                10,
                Some((1280, 720)),
                IpFamily::Ipv6,
                0,
            ),
            candidate(
                "http://1.2.3.4/fast.m3u8",
                SourceOrigin::Subscribe,
                9.0,
                100,
                Some((1280, 720)),
                IpFamily::Ipv4,
                1,
            ),
            candidate(
                "http://1.2.3.5/medium.m3u8",
                SourceOrigin::Subscribe,
                5.0,
                50,
                Some((1280, 720)),
                IpFamily::Ipv4,
                2,
            ),
        ];

        let selected = filter_and_sort(&mut candidates, &config);
        assert_eq!(selected.len(), 3);
        assert_eq!(candidates[selected[0]].ipv_type, IpFamily::Ipv6);
        assert_eq!(candidates[selected[1]].url, "http://1.2.3.4/fast.m3u8");
        assert_eq!(candidates[selected[2]].url, "http://1.2.3.5/medium.m3u8");

        config.output_urls_limit = 1;
        for item in &mut candidates {
            item.selected = false;
        }
        let selected = filter_and_sort(&mut candidates, &config);
        assert_eq!(selected.len(), 1);
        assert_eq!(candidates[selected[0]].ipv_type, IpFamily::Ipv6);
    }

    #[test]
    fn manual_mode_retains_unmeasured_candidates() {
        let mut config = UpdateConfig::default();
        config.mode = SpeedTestMode::Manual;
        let mut candidates = vec![candidate(
            "http://example.com/manual.m3u8",
            SourceOrigin::Subscribe,
            0.0,
            -1,
            None,
            IpFamily::Ipv4,
            0,
        )];
        let selected = filter_and_sort(&mut candidates, &config);
        assert_eq!(selected, vec![0]);
        assert!(candidates[0].valid);
        assert_eq!(candidates[0].status, TestStatus::NotTested);
    }

    #[test]
    fn sort_key_resolution_is_supported() {
        let mut config = UpdateConfig::default();
        config.sort_by = vec![SortKey::Resolution, SortKey::Speed];
        let mut candidates = vec![
            candidate(
                "http://example.com/720.m3u8",
                SourceOrigin::Subscribe,
                5.0,
                1,
                Some((1280, 720)),
                IpFamily::Ipv4,
                0,
            ),
            candidate(
                "http://example.com/1080.m3u8",
                SourceOrigin::Subscribe,
                1.0,
                1,
                Some((1920, 1080)),
                IpFamily::Ipv4,
                1,
            ),
        ];
        let selected = filter_and_sort(&mut candidates, &config);
        assert_eq!(candidates[selected[0]].url, "http://example.com/1080.m3u8");
    }

    #[test]
    fn origin_preference_filters_and_reorders_regular_candidates() {
        let mut config = UpdateConfig::default();
        config.origin_type_prefer = vec![SourceOrigin::Local];
        let mut candidates = vec![
            candidate(
                "http://example.com/sub.m3u8",
                SourceOrigin::Subscribe,
                9.0,
                1,
                Some((1280, 720)),
                IpFamily::Ipv4,
                0,
            ),
            candidate(
                "http://example.com/local.m3u8",
                SourceOrigin::Local,
                0.8,
                100,
                Some((1280, 720)),
                IpFamily::Ipv4,
                1,
            ),
        ];
        let selected = filter_and_sort(&mut candidates, &config);
        assert_eq!(selected.len(), 1);
        assert_eq!(
            candidates[selected[0]].origin,
            SourceOrigin::Local,
            "unlisted origins are discarded when origin_type_prefer is set"
        );
    }

    #[test]
    fn matches_update_channel_globs() {
        assert!(glob_matches("CCTV-1", "CCTV-*"));
        assert!(glob_matches("CCTV-5+", "CCTV-?+"));
        assert!(!glob_matches("CCTV-1", "CCTV-2"));
        assert!(glob_matches("foo", "foo,bar"));
    }
}
