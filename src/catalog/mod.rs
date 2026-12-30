//! M2 candidate catalog loading from legacy `result.txt` / `hls.txt` or JSON.

pub mod probe;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tracing::warn;

use crate::compat::ids::stable_result_id;
use crate::domain::channel::{ChannelDefinition, ChannelKey};
use crate::domain::source::{CandidateSource, SourceMetadata, SourceOrigin};

/// Ordered, indexed channel catalog loaded once at startup.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    channels: Vec<ChannelDefinition>,
    by_key: HashMap<ChannelKey, usize>,
    by_legacy_id: HashMap<String, ChannelKey>,
}

impl Catalog {
    /// Builds an indexed catalog, merging entries that share a channel key.
    pub fn from_channels(channels: Vec<ChannelDefinition>) -> Self {
        let mut merged: Vec<ChannelDefinition> = Vec::new();
        let mut by_key: HashMap<ChannelKey, usize> = HashMap::new();
        let mut by_legacy_id: HashMap<String, ChannelKey> = HashMap::new();

        for channel in channels {
            let target = if let Some(index) = by_key.get(&channel.key).copied() {
                index
            } else {
                let index = merged.len();
                by_key.insert(channel.key.clone(), index);
                merged.push(ChannelDefinition {
                    key: channel.key.clone(),
                    name: channel.name,
                    category: channel.category,
                    candidates: Vec::new(),
                });
                index
            };
            for candidate in channel.candidates {
                if let Some(previous) = by_legacy_id.get(&candidate.id) {
                    if previous != &channel.key {
                        warn!(
                            legacy_id = %candidate.id,
                            existing_channel = %previous,
                            new_channel = %channel.key,
                            "legacy id already maps to another channel; keeping the first mapping"
                        );
                        continue;
                    }
                }
                let duplicate = merged[target]
                    .candidates
                    .iter()
                    .any(|existing| existing.id == candidate.id);
                if duplicate {
                    continue;
                }
                by_legacy_id.insert(candidate.id.clone(), channel.key.clone());
                merged[target].candidates.push(candidate);
            }
        }

        Self {
            channels: merged,
            by_key,
            by_legacy_id,
        }
    }

    /// Loads from legacy files unless an explicit candidates JSON was given.
    pub fn load(output_dir: &Path, candidates_file: Option<&Path>) -> Result<Self> {
        if let Some(path) = candidates_file {
            return load_candidates_json(path);
        }

        let result_path = output_dir.join("result.txt");
        let hls_path = output_dir.join("hls.txt");
        let result_groups = if result_path.exists() {
            parse_result_txt(&result_path)?
        } else {
            warn!(path = %result_path.display(), "result.txt not found; catalog starts empty");
            Vec::new()
        };
        let hls_groups = if hls_path.exists() {
            parse_hls_txt(&hls_path)?
        } else if !result_groups.is_empty() {
            warn!(path = %hls_path.display(), "hls.txt not found; no legacy HLS ids can be loaded");
            Vec::new()
        } else {
            Vec::new()
        };
        let m3u_path = output_dir.join("result.m3u");
        let result_headers = if m3u_path.exists() {
            parse_result_m3u_headers(&m3u_path)?
        } else {
            HashMap::new()
        };
        let metadata =
            load_candidate_metadata(&output_dir.join("data").join("candidate-metadata.json"));

        Ok(zip_groups(
            result_groups,
            hls_groups,
            &result_headers,
            &metadata,
        ))
    }

    /// Returns all loaded channels in output order.
    pub fn channels(&self) -> &[ChannelDefinition] {
        &self.channels
    }

    /// Looks up a channel by its stable key.
    pub fn channel(&self, key: &ChannelKey) -> Option<&ChannelDefinition> {
        self.by_key.get(key).map(|index| &self.channels[*index])
    }

    /// Resolves a legacy source id to its owning channel key.
    pub fn channel_key_for_legacy_id(&self, legacy_id: &str) -> Option<&ChannelKey> {
        self.by_legacy_id.get(legacy_id)
    }

    /// Returns the total number of valid candidates.
    pub fn candidate_count(&self) -> usize {
        self.channels
            .iter()
            .map(|channel| channel.candidates.len())
            .sum()
    }

    /// Returns true when no channels were loaded.
    pub fn is_empty(&self) -> bool {
        self.channels.is_empty()
    }

    /// Returns all legacy ids in load order.
    pub fn legacy_ids(&self) -> Vec<(ChannelKey, String)> {
        let mut result = Vec::with_capacity(self.candidate_count());
        for channel in &self.channels {
            for candidate in &channel.candidates {
                result.push((channel.key.clone(), candidate.id.clone()));
            }
        }
        result
    }
}

#[derive(Debug, Clone)]
struct ResultGroup {
    category: String,
    name: String,
    urls: Vec<String>,
}

#[derive(Debug, Clone)]
struct HlsGroup {
    category: String,
    name: String,
    ids: Vec<String>,
}

fn parse_result_txt(path: &Path) -> Result<Vec<ResultGroup>> {
    let text = read_text_file(path)?;
    let mut groups: Vec<ResultGroup> = Vec::new();
    let mut group_index: HashMap<(String, String), usize> = HashMap::new();
    let mut category = String::new();
    let mut skip_category = false;

    for (line_number, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        if let Some((category_part, marker)) = line.rsplit_once(',') {
            if marker.trim() == "#genre#" {
                category = category_part.trim().to_string();
                skip_category = category.contains("更新时间");
                continue;
            }
        }
        if skip_category || line.starts_with('#') {
            continue;
        }
        let Some((name, url)) = line.split_once(',') else {
            warn!(file = %path.display(), line = line_number + 1, "ignoring malformed result line");
            continue;
        };
        let name = name.trim();
        let url = url.trim();
        if name.is_empty() || url.is_empty() {
            continue;
        }
        let key = (category.clone(), name.to_string());
        let index = if let Some(index) = group_index.get(&key).copied() {
            index
        } else {
            let index = groups.len();
            groups.push(ResultGroup {
                category: category.clone(),
                name: name.to_string(),
                urls: Vec::new(),
            });
            group_index.insert(key, index);
            index
        };
        groups[index].urls.push(url.to_string());
    }
    Ok(groups)
}

fn parse_hls_txt(path: &Path) -> Result<Vec<HlsGroup>> {
    let text = read_text_file(path)?;
    let mut groups: Vec<HlsGroup> = Vec::new();
    let mut group_index: HashMap<(String, String), usize> = HashMap::new();
    let mut category = String::new();
    let mut skip_category = false;

    for (line_number, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        if let Some((category_part, marker)) = line.rsplit_once(',') {
            if marker.trim() == "#genre#" {
                category = category_part.trim().to_string();
                skip_category = category.contains("更新时间");
                continue;
            }
        }
        if skip_category || line.starts_with('#') {
            continue;
        }
        if line
            .rsplit_once(',')
            .is_some_and(|(_, marker)| marker.trim() == "#genre#")
        {
            continue;
        }
        let Some((name, url)) = line.split_once(',') else {
            warn!(file = %path.display(), line = line_number + 1, "ignoring malformed hls line");
            continue;
        };
        let name = name.trim();
        let url = url.trim();
        let Some(id) = extract_hls_id(url) else {
            warn!(file = %path.display(), line = line_number + 1, url = %url, "ignoring HLS URL without /hls/<id>.m3u8");
            continue;
        };
        let key = (category.clone(), name.to_string());
        let index = if let Some(index) = group_index.get(&key).copied() {
            index
        } else {
            let index = groups.len();
            groups.push(HlsGroup {
                category: category.clone(),
                name: name.to_string(),
                ids: Vec::new(),
            });
            group_index.insert(key, index);
            index
        };
        groups[index].ids.push(id);
    }
    Ok(groups)
}

fn parse_result_m3u_headers(path: &Path) -> Result<HashMap<String, Vec<BTreeMap<String, String>>>> {
    let text = read_text_file(path)?;
    let mut headers_by_url: HashMap<String, Vec<BTreeMap<String, String>>> = HashMap::new();
    let mut pending_headers = BTreeMap::new();
    let mut expect_url = false;

    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXTINF:") {
            pending_headers.clear();
            expect_url = true;
            continue;
        }
        if let Some(option) = line.strip_prefix("#EXTVLCOPT:") {
            if !expect_url {
                continue;
            }
            if let Some((key, value)) = option.split_once('=') {
                let key = key.trim();
                if !key.to_ascii_lowercase().starts_with("http-") {
                    continue;
                }
                let normalized = normalize_m3u_header(key);
                if !normalized.is_empty() && !value.trim().is_empty() {
                    pending_headers.insert(normalized, value.trim().to_string());
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if expect_url {
            let playback_url = strip_extra_info(line).to_string();
            // A URL may appear more than once with different headers (for
            // example a plain URL plus an `#EXTVLCOPT` variant), so keep every
            // header variant in file order instead of overwriting the entry.
            headers_by_url
                .entry(playback_url)
                .or_default()
                .push(std::mem::take(&mut pending_headers));
            expect_url = false;
        }
    }
    Ok(headers_by_url)
}

fn normalize_m3u_header(key: &str) -> String {
    let key = key.trim().strip_prefix("http-").unwrap_or(key.trim());
    match key.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
        "useragent" | "ua" => "User-Agent".to_string(),
        "referer" | "referrer" => "Referer".to_string(),
        "origin" => "Origin".to_string(),
        other => other.to_string(),
    }
}

fn zip_groups(
    result_groups: Vec<ResultGroup>,
    hls_groups: Vec<HlsGroup>,
    result_headers: &HashMap<String, Vec<BTreeMap<String, String>>>,
    candidate_metadata: &HashMap<String, SourceMetadata>,
) -> Catalog {
    let mut hls_by_exact: HashMap<(String, String), VecDeque<String>> = HashMap::new();
    let mut hls_by_name: HashMap<String, VecDeque<String>> = HashMap::new();
    for group in hls_groups {
        if group.category.is_empty() {
            hls_by_name.entry(group.name).or_default().extend(group.ids);
        } else {
            hls_by_exact
                .entry((group.category, group.name))
                .or_default()
                .extend(group.ids);
        }
    }

    let mut channels = Vec::with_capacity(result_groups.len());
    for group in result_groups {
        let mut ids = hls_by_exact
            .remove(&(group.category.clone(), group.name.clone()))
            .unwrap_or_default();
        if ids.is_empty() {
            ids = hls_by_name.remove(&group.name).unwrap_or_default();
        }
        if ids.len() != group.urls.len() {
            warn!(
                channel = %group.name,
                result_urls = group.urls.len(),
                hls_ids = ids.len(),
                "result.txt and hls.txt counts differ; zip stops at the shorter list"
            );
        }
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for (url, expected_id) in group.urls.into_iter().zip(ids.drain(..)) {
            let playback_url = strip_extra_info(&url).to_string();
            // The same URL can be listed with different headers, so pick the
            // header variant whose stable_result_id matches the hls.txt id.
            let header_variants = result_headers
                .get(&playback_url)
                .cloned()
                .unwrap_or_default();
            let matched = header_variants
                .iter()
                .find_map(|headers| {
                    let computed_id = stable_result_id(
                        &playback_url,
                        headers
                            .iter()
                            .map(|(key, value)| (key.clone(), Some(value.clone()))),
                    );
                    (computed_id == expected_id).then(|| (computed_id, headers.clone()))
                })
                .or_else(|| {
                    // No result.m3u entry (or no header variant matched): fall
                    // back to a header-less candidate so catalogs without
                    // result.m3u keep loading as before.
                    let computed_id =
                        stable_result_id(&playback_url, Vec::<(String, Option<String>)>::new());
                    (computed_id == expected_id).then(|| (computed_id, BTreeMap::new()))
                });
            let Some((computed_id, headers)) = matched else {
                let headers = header_variants.into_iter().next().unwrap_or_default();
                let computed_id = stable_result_id(
                    &playback_url,
                    headers
                        .iter()
                        .map(|(key, value)| (key.clone(), Some(value.clone()))),
                );
                warn!(
                    channel = %group.name,
                    expected_id = %expected_id,
                    computed_id = %computed_id,
                    url = %playback_url,
                    "skipping candidate whose stable_result_id does not match hls.txt"
                );
                continue;
            };
            if seen.insert(computed_id.clone()) {
                candidates.push(CandidateSource {
                    id: computed_id.clone(),
                    url: playback_url,
                    headers,
                    origin: SourceOrigin::Hls,
                    metadata: candidate_metadata
                        .get(&computed_id)
                        .cloned()
                        .unwrap_or_default(),
                });
            }
        }
        if candidates.is_empty() {
            continue;
        }
        channels.push(ChannelDefinition {
            key: ChannelKey::from_names(&group.category, &group.name),
            name: group.name,
            category: group.category,
            candidates,
        });
    }
    Catalog::from_channels(channels)
}

fn load_candidate_metadata(path: &Path) -> HashMap<String, SourceMetadata> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(error) => {
            warn!(path = %path.display(), %error, "failed to read candidate metadata; auto copy will stay disabled");
            return HashMap::new();
        }
    };
    match serde_json::from_str::<HashMap<String, SourceMetadata>>(&text) {
        Ok(metadata) => metadata,
        Err(error) => {
            warn!(path = %path.display(), %error, "invalid candidate metadata; auto copy will stay disabled");
            HashMap::new()
        }
    }
}

fn load_candidates_json(path: &Path) -> Result<Catalog> {
    let text = read_text_file(path)?;
    let raw = parse_raw_candidates(&text)
        .with_context(|| format!("failed to parse candidates JSON {}", path.display()))?;

    let mut channels = Vec::new();
    for raw_channel in raw {
        let name = raw_channel
            .channel
            .or(raw_channel.name)
            .filter(|name| !name.trim().is_empty())
            .context("each candidates channel must have a non-empty channel/name")?;
        let category = raw_channel
            .category
            .unwrap_or_else(|| "candidates".to_string());
        let key = raw_channel
            .key
            .map(ChannelKey::from_trusted)
            .unwrap_or_else(|| ChannelKey::from_names(&category, &name));

        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let mut raw_candidates = raw_channel.sources;
        if raw_candidates.is_empty() {
            if let Some(url) = raw_channel.url {
                raw_candidates.push(RawCandidate::Url(url));
            }
            for url in raw_channel.urls {
                raw_candidates.push(RawCandidate::Url(url));
            }
        }
        for raw_candidate in raw_candidates {
            let (url, supplied_id, headers, origin, metadata) = raw_candidate.into_parts();
            let playback_url = strip_extra_info(&url).to_string();
            if playback_url.is_empty() {
                continue;
            }
            let computed_id = stable_result_id(
                &playback_url,
                headers
                    .iter()
                    .map(|(key, value)| (key.clone(), Some(value.clone()))),
            );
            if let Some(supplied_id) = supplied_id {
                if supplied_id != computed_id {
                    warn!(
                        channel = %name,
                        supplied_id = %supplied_id,
                        computed_id = %computed_id,
                        url = %playback_url,
                        "skipping candidate whose supplied id does not match stable_result_id"
                    );
                    continue;
                }
            }
            if seen.insert(computed_id.clone()) {
                candidates.push(CandidateSource {
                    id: computed_id,
                    url: playback_url,
                    headers,
                    origin,
                    metadata,
                });
            }
        }
        if !candidates.is_empty() {
            channels.push(ChannelDefinition {
                key,
                name: name.trim().to_string(),
                category: category.trim().to_string(),
                candidates,
            });
        }
    }
    Ok(Catalog::from_channels(channels))
}

fn parse_raw_candidates(text: &str) -> Result<Vec<RawChannel>> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    if let Some(channels) = value.get("channels") {
        return Ok(serde_json::from_value(channels.clone())?);
    }
    if value.is_array() {
        return Ok(serde_json::from_value(value)?);
    }
    if let Some(map) = value.as_object() {
        if map.contains_key("channel")
            || map.contains_key("name")
            || map.contains_key("sources")
            || map.contains_key("candidates")
        {
            return Ok(vec![serde_json::from_value(value)?]);
        }
        let mut channels = Vec::with_capacity(map.len());
        for (name, sources) in map {
            let sources = if let Some(url) = sources.as_str() {
                vec![RawCandidate::Url(url.to_string())]
            } else {
                serde_json::from_value::<Vec<RawCandidate>>(sources.clone())?
            };
            channels.push(RawChannel {
                channel: Some(name.clone()),
                name: None,
                category: Some("candidates".to_string()),
                key: None,
                url: None,
                urls: Vec::new(),
                sources,
            });
        }
        return Ok(channels);
    }
    bail!("candidates JSON must be an array, an object with `channels`, or a channel map")
}

#[derive(Debug, Deserialize)]
struct RawChannel {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default, alias = "candidates")]
    sources: Vec<RawCandidate>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    urls: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawCandidate {
    Url(String),
    Object {
        url: String,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        origin: Option<String>,
        #[serde(default)]
        video_codec: Option<String>,
        #[serde(default)]
        audio_codec: Option<String>,
        #[serde(default)]
        resolution: Option<String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        fps: Option<f64>,
    },
}

impl RawCandidate {
    fn into_parts(
        self,
    ) -> (
        String,
        Option<String>,
        BTreeMap<String, String>,
        SourceOrigin,
        SourceMetadata,
    ) {
        match self {
            Self::Url(url) => (
                url,
                None,
                BTreeMap::new(),
                SourceOrigin::Candidates,
                SourceMetadata::default(),
            ),
            Self::Object {
                url,
                id,
                headers,
                origin,
                video_codec,
                audio_codec,
                resolution,
                width,
                height,
                fps,
            } => {
                let headers = headers
                    .into_iter()
                    .filter_map(|(key, value)| match value {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(value) => Some((key, value)),
                        other => Some((key, other.to_string())),
                    })
                    .collect();
                let origin = match origin.as_deref() {
                    Some("hls") => SourceOrigin::Hls,
                    Some("local") => SourceOrigin::Local,
                    Some("whitelist") => SourceOrigin::Whitelist,
                    Some("subscribe") => SourceOrigin::Subscribe,
                    _ => SourceOrigin::Candidates,
                };
                let (parsed_width, parsed_height) = resolution
                    .as_deref()
                    .and_then(parse_resolution_pair)
                    .unwrap_or((None, None));
                let metadata = SourceMetadata {
                    video_codec,
                    audio_codec,
                    width: width.or(parsed_width),
                    height: height.or(parsed_height),
                    fps,
                };
                (url, id, headers, origin, metadata)
            }
        }
    }
}

fn parse_resolution_pair(value: &str) -> Option<(Option<u32>, Option<u32>)> {
    let normalized = value.trim().replace(['X', '*'], "x");
    let (width, height) = normalized.split_once('x')?;
    Some((width.trim().parse().ok(), height.trim().parse().ok()))
}

fn extract_hls_id(url: &str) -> Option<String> {
    let before_fragment = url.split_once('#').map_or(url, |(before, _)| before);
    let before_query = before_fragment
        .split_once('?')
        .map_or(before_fragment, |(before, _)| before);
    let path = before_query
        .split_once("://")
        .map_or(before_query, |(_, rest)| rest);
    let (_, after_hls) = path.split_once("/hls/")?;
    let id = after_hls.strip_suffix(".m3u8")?;
    if id.is_empty() || id.contains('/') {
        None
    } else {
        Some(id.to_string())
    }
}

fn strip_extra_info(url: &str) -> &str {
    url.split_once('$').map_or(url, |(before, _)| before).trim()
}

fn read_text_file(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{Catalog, extract_hls_id};
    use crate::compat::ids::stable_result_id;

    #[test]
    fn extracts_ids_only_from_hls_playlist_paths() {
        assert_eq!(
            extract_hls_id("http://home.lan:28000/hls/2db641b54bb7f1bef9abc43f.m3u8"),
            Some("2db641b54bb7f1bef9abc43f".to_string())
        );
        assert_eq!(
            extract_hls_id("http://home.lan:28000/hls/abc.m3u8?key=1"),
            Some("abc".to_string())
        );
        assert_eq!(extract_hls_id("http://home.lan:28000/live/abc.ts"), None);
        assert_eq!(extract_hls_id("http://home.lan:28000/live/abc.m3u8"), None);
    }

    #[test]
    fn zips_result_and_hls_files_and_rejects_mismatched_ids() {
        let directory = tempdir().expect("temp dir must be created");
        let first_url = "http://example.com/live/one.m3u8";
        let second_url = "http://example.com/live/two.m3u8";
        let valid_id = stable_result_id(first_url, Vec::<(String, Option<String>)>::new());
        fs::write(
            directory.path().join("result.txt"),
            format!("📺央视频道,#genre#\nCCTV-1,{first_url}\nCCTV-1,{second_url}\n"),
        )
        .expect("result fixture must be written");
        fs::write(
            directory.path().join("hls.txt"),
            format!(
                "📺央视频道,#genre#\nCCTV-1,http://home.lan:28000/hls/{valid_id}.m3u8\nCCTV-1,http://home.lan:28000/hls/wrong-id.m3u8\n"
            ),
        )
        .expect("hls fixture must be written");

        let catalog = Catalog::load(directory.path(), None).expect("catalog must load");
        assert_eq!(catalog.channels().len(), 1);
        let channel = &catalog.channels()[0];
        assert_eq!(channel.category, "📺央视频道");
        assert_eq!(channel.candidates.len(), 1);
        assert_eq!(channel.candidates[0].id, valid_id);
        assert_eq!(
            catalog.channel_key_for_legacy_id(&valid_id),
            Some(&channel.key)
        );
    }

    #[test]
    fn zips_same_channel_name_across_categories() {
        let directory = tempdir().expect("temp dir must be created");
        let first_url = "http://example.com/cctv1.m3u8";
        let second_url = "http://example.com/cctv1-backup.m3u8";
        let first_id = stable_result_id(first_url, Vec::<(String, Option<String>)>::new());
        let second_id = stable_result_id(second_url, Vec::<(String, Option<String>)>::new());
        fs::write(
            directory.path().join("result.txt"),
            format!("央视,#genre#\nCCTV-1,{first_url}\n\n卫视,#genre#\nCCTV-1,{second_url}\n"),
        )
        .expect("result fixture must be written");
        fs::write(
            directory.path().join("hls.txt"),
            format!(
                "央视,#genre#\nCCTV-1,http://home.lan:28000/hls/{first_id}.m3u8\n\n卫视,#genre#\nCCTV-1,http://home.lan:28000/hls/{second_id}.m3u8\n"
            ),
        )
        .expect("hls fixture must be written");

        let catalog = Catalog::load(directory.path(), None).expect("catalog must load");
        assert_eq!(catalog.channels().len(), 2);
        assert_eq!(catalog.channels()[0].category, "央视");
        assert_eq!(catalog.channels()[0].candidates[0].id, first_id);
        assert_eq!(catalog.channels()[1].category, "卫视");
        assert_eq!(catalog.channels()[1].candidates[0].id, second_id);
    }

    #[test]
    fn reconstructs_header_based_hls_ids_from_result_m3u() {
        let directory = tempdir().expect("temp dir must be created");
        let url = "http://example.com/live/header.m3u8";
        let id = stable_result_id(
            url,
            vec![("User-Agent".to_string(), Some("okhttp/4.12".to_string()))],
        );
        fs::write(
            directory.path().join("result.txt"),
            format!("央视,#genre#\nCCTV-1,{url}\n"),
        )
        .expect("result fixture must be written");
        fs::write(
            directory.path().join("hls.txt"),
            format!("CCTV-1,http://home.lan:28000/hls/{id}.m3u8\n"),
        )
        .expect("hls fixture must be written");
        fs::write(
            directory.path().join("result.m3u"),
            format!(
                "#EXTM3U\n#EXTINF:-1 group-title=\"央视\",CCTV-1\n#EXTVLCOPT:http-user-agent=okhttp/4.12\n{url}\n"
            ),
        )
        .expect("m3u fixture must be written");

        let catalog = Catalog::load(directory.path(), None).expect("catalog must load");
        assert_eq!(catalog.candidate_count(), 1);
        let candidate = &catalog.channels()[0].candidates[0];
        assert_eq!(candidate.id, id);
        assert_eq!(
            candidate.headers.get("User-Agent").map(String::as_str),
            Some("okhttp/4.12")
        );
    }

    #[test]
    fn loads_candidates_json_and_calculates_ids() {
        let directory = tempdir().expect("temp dir must be created");
        let path = directory.path().join("candidates.json");
        fs::write(
            &path,
            r#"[
              {
                "channel": "CCTV-1",
                "category": "央视",
                "sources": [
                  {
                    "url": "http://example.com/a.m3u8",
                    "headers": {"User-Agent": "test"},
                    "video_codec": "avc1.64001f",
                    "audio_codec": "mp4a.40.2",
                    "resolution": "1920x1080",
                    "fps": 25.0
                  },
                  "http://example.com/b.m3u8"
                ]
              }
            ]"#,
        )
        .expect("candidate fixture must be written");
        let catalog = Catalog::load(directory.path(), Some(&path)).expect("catalog must load");
        assert_eq!(catalog.channels().len(), 1);
        assert_eq!(catalog.candidate_count(), 2);
        let expected = stable_result_id(
            "http://example.com/a.m3u8",
            vec![("User-Agent".to_string(), Some("test".to_string()))],
        );
        assert_eq!(catalog.channels()[0].candidates[0].id, expected);
        let metadata = &catalog.channels()[0].candidates[0].metadata;
        assert_eq!(metadata.video_codec.as_deref(), Some("avc1.64001f"));
        assert_eq!(metadata.audio_codec.as_deref(), Some("mp4a.40.2"));
        assert_eq!(metadata.width, Some(1920));
        assert_eq!(metadata.height, Some(1080));
        assert_eq!(metadata.fps, Some(25.0));
        assert_eq!(metadata.canonical_video_codec().as_deref(), Some("h264"));
    }

    #[test]
    fn loads_update_candidate_metadata_by_stable_id() {
        let directory = tempdir().expect("temp dir must be created");
        let url = "http://example.com/live.m3u8";
        let id = stable_result_id(url, Vec::<(String, Option<String>)>::new());
        fs::write(
            directory.path().join("result.txt"),
            format!("央视,#genre#\nCCTV-1,{url}\n"),
        )
        .expect("result fixture must be written");
        fs::write(
            directory.path().join("hls.txt"),
            format!("央视,#genre#\nCCTV-1,http://home.lan:28000/hls/{id}.m3u8\n"),
        )
        .expect("hls fixture must be written");
        fs::create_dir_all(directory.path().join("data")).expect("data dir");
        fs::write(
            directory.path().join("data").join("candidate-metadata.json"),
            format!(
                r#"{{"{id}":{{"video_codec":"h264","audio_codec":"aac","width":1920,"height":1080,"fps":25.0}}}}"#
            ),
        )
        .expect("metadata fixture must be written");

        let catalog = Catalog::load(directory.path(), None).expect("catalog must load");
        let metadata = &catalog.channels()[0].candidates[0].metadata;
        assert_eq!(metadata.video_codec.as_deref(), Some("h264"));
        assert_eq!(metadata.width, Some(1920));
        assert_eq!(metadata.height, Some(1080));
        assert_eq!(metadata.fps, Some(25.0));
    }

    #[test]
    fn accepts_channel_level_url_and_map_shorthand() {
        let directory = tempdir().expect("temp dir must be created");
        let path = directory.path().join("candidates.json");
        fs::write(
            &path,
            r#"[{"channel":"CCTV-1","url":"http://example.com/one.m3u8"}]"#,
        )
        .expect("candidate fixture must be written");
        let catalog = Catalog::load(directory.path(), Some(&path)).expect("catalog must load");
        assert_eq!(catalog.candidate_count(), 1);

        fs::write(&path, r#"{"CCTV-2":"http://example.com/two.m3u8"}"#)
            .expect("map fixture must be written");
        let catalog = Catalog::load(directory.path(), Some(&path)).expect("catalog must load");
        assert_eq!(catalog.candidate_count(), 1);
        assert_eq!(catalog.channels()[0].name, "CCTV-2");
    }

    #[test]
    fn restores_ids_for_duplicate_urls_with_different_headers() {
        let directory = tempdir().expect("temp dir must be created");
        let url = "http://example.com/live/dup.m3u8";
        let plain_id = stable_result_id(url, Vec::<(String, Option<String>)>::new());
        let header_id = stable_result_id(
            url,
            vec![("User-Agent".to_string(), Some("AptvPlayer-UA".to_string()))],
        );
        assert_ne!(plain_id, header_id);
        fs::write(
            directory.path().join("result.txt"),
            format!("卫视,#genre#\n东方卫视,{url}\n东方卫视,{url}\n"),
        )
        .expect("result fixture must be written");
        fs::write(
            directory.path().join("hls.txt"),
            format!(
                "卫视,#genre#\n东方卫视,http://home.lan:28000/hls/{plain_id}.m3u8\n东方卫视,http://home.lan:28000/hls/{header_id}.m3u8\n"
            ),
        )
        .expect("hls fixture must be written");
        fs::write(
            directory.path().join("result.m3u"),
            format!(
                "#EXTM3U\n#EXTINF:-1 group-title=\"卫视\",东方卫视\n{url}\n#EXTINF:-1 group-title=\"卫视\",东方卫视\n#EXTVLCOPT:http-user-agent=AptvPlayer-UA\n{url}\n"
            ),
        )
        .expect("m3u fixture must be written");

        let catalog = Catalog::load(directory.path(), None).expect("catalog must load");
        assert_eq!(catalog.channels().len(), 1);
        let channel = &catalog.channels()[0];
        assert_eq!(channel.candidates.len(), 2);
        assert_eq!(channel.candidates[0].id, plain_id);
        assert!(channel.candidates[0].headers.is_empty());
        assert_eq!(channel.candidates[1].id, header_id);
        assert_eq!(
            channel.candidates[1]
                .headers
                .get("User-Agent")
                .map(String::as_str),
            Some("AptvPlayer-UA")
        );
    }
}
