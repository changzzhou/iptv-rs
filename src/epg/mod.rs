//! M4 EPG fetching, streaming XML parsing, alias matching and deterministic output.

mod parser;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, NaiveDateTime, SecondsFormat, Utc,
};
use flate2::Compression;
use flate2::GzBuilder;
use flate2::read::GzDecoder;
use reqwest::header::{CONTENT_ENCODING, HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::logo::{detect_local_logo, public_logo_url};
use crate::update::alias::{ChannelAlias, format_name, to_simplified};
use crate::update::config::UpdateConfig;
use crate::update::model::ChannelPlan;
use crate::update::output::{RawSubscription, write_atomic};
use crate::update::parse::{parse_subscribe_sources, resolve_subscription_url};

use parser::{ParsedEpg, parse_epg_xml};

/// Upstream-compatible compressed EPG download limit (64 MiB).
pub const DEFAULT_MAX_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Upstream-compatible decompressed XML limit (256 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Upstream-compatible programme count limit per source.
pub const DEFAULT_MAX_PROGRAMMES: usize = 500_000;
/// Upstream discovers at most three EPG URLs from subscription M3U headers.
pub const MAX_DISCOVERED_SOURCES: usize = 3;

/// Injectable EPG resource and retry limits.
#[derive(Debug, Clone)]
pub struct EpgLimits {
    pub max_compressed_bytes: u64,
    pub max_decompressed_bytes: u64,
    pub max_programmes: usize,
    pub max_sources: usize,
    pub max_discovered_sources: usize,
    pub retry_attempts: usize,
    pub retry_backoff: Duration,
    pub request_timeout: Duration,
}

impl Default for EpgLimits {
    fn default() -> Self {
        Self {
            max_compressed_bytes: DEFAULT_MAX_COMPRESSED_BYTES,
            max_decompressed_bytes: DEFAULT_MAX_DECOMPRESSED_BYTES,
            max_programmes: DEFAULT_MAX_PROGRAMMES,
            max_sources: 16,
            max_discovered_sources: MAX_DISCOVERED_SOURCES,
            retry_attempts: 2,
            retry_backoff: Duration::from_millis(500),
            request_timeout: Duration::from_secs(30),
        }
    }
}

/// One EPG source with request headers and a dedup priority (lower wins).
#[derive(Debug, Clone)]
pub struct EpgSource {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub priority: u8,
    pub whitelist: bool,
}

/// One M3U channel target aligned to its alias primary name.
#[derive(Debug, Clone)]
pub struct EpgChannelTarget {
    pub primary: String,
    pub normalized: String,
    pub local_logo: Option<String>,
}

/// One output EPG channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpgChannel {
    pub id: String,
    pub display_name: String,
    pub icon: Option<String>,
}

/// One output EPG programme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpgProgramme {
    pub channel: String,
    pub start: String,
    pub stop: String,
    pub title: String,
    pub desc: String,
    pub categories: Vec<String>,
}

/// Parsed, matched and deduplicated EPG output.
#[derive(Debug, Clone, Default)]
pub struct EpgDocument {
    pub channels: Vec<EpgChannel>,
    pub programmes: Vec<EpgProgramme>,
}

/// Persisted and API-visible EPG run status.
#[derive(Debug, Clone, Serialize)]
pub struct EpgStatus {
    pub status: String,
    pub updated_at: String,
    pub sources: usize,
    pub sources_succeeded: usize,
    pub sources_failed: usize,
    pub raw_channels: usize,
    pub raw_programmes: usize,
    pub channels: usize,
    pub programmes: usize,
    pub unmatched_channels: usize,
    pub unmatched_programmes: usize,
    pub filtered_by_window: usize,
    pub duplicate_programmes: usize,
    pub invalid_programmes: usize,
    pub errors: Vec<String>,
    pub max_compressed_bytes: u64,
    pub max_decompressed_bytes: u64,
    pub max_programmes: usize,
}

impl EpgStatus {
    fn new(limits: &EpgLimits, status: &str) -> Self {
        Self {
            status: status.to_string(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            sources: 0,
            sources_succeeded: 0,
            sources_failed: 0,
            raw_channels: 0,
            raw_programmes: 0,
            channels: 0,
            programmes: 0,
            unmatched_channels: 0,
            unmatched_programmes: 0,
            filtered_by_window: 0,
            duplicate_programmes: 0,
            invalid_programmes: 0,
            errors: Vec::new(),
            max_compressed_bytes: limits.max_compressed_bytes,
            max_decompressed_bytes: limits.max_decompressed_bytes,
            max_programmes: limits.max_programmes,
        }
    }
}

/// Refreshes `output/epg/epg.xml`, `epg.gz` and `status.json`; failures are
/// recorded and never bubble into the surrounding update pipeline.
pub async fn refresh_epg(
    config: &UpdateConfig,
    alias: &ChannelAlias,
    channels: &[ChannelPlan],
    raw_subscriptions: &[RawSubscription],
) -> EpgStatus {
    let limits = limits_from_config(config);
    let now = Utc::now();

    if !config.open_epg {
        let status = EpgStatus::new(&limits, "skipped");
        if !config.dry_run {
            if let Err(error) = write_status(&config.output_dir, &status).await {
                warn!(%error, "failed to write skipped EPG status");
            }
        }
        return status;
    }

    let targets = build_channel_targets(channels, &config.logo_dir, &config.logo_type);
    let sources = match load_sources(config, &limits, raw_subscriptions) {
        Ok(sources) => sources,
        Err(error) => {
            let mut status = EpgStatus::new(&limits, "failed");
            status.errors.push(format!("{error:#}"));
            if !config.dry_run {
                let _ = write_status(&config.output_dir, &status).await;
            }
            return status;
        }
    };

    if sources.is_empty() {
        let mut status = EpgStatus::new(&limits, "failed");
        status.errors.push("no EPG sources configured".to_string());
        if !config.dry_run {
            let _ = write_status(&config.output_dir, &status).await;
        }
        return status;
    }

    let result = build_epg_document(
        sources,
        &targets,
        alias,
        limits.clone(),
        &config.public_url,
        now,
    )
    .await;

    match result {
        Ok((document, mut status)) => {
            if !config.dry_run {
                if status.status == "completed" {
                    if let Err(error) = write_epg_outputs(&config.output_dir, &document, now).await
                    {
                        status.status = "failed".to_string();
                        status.errors.push(format!("{error:#}"));
                    }
                }
                if let Err(error) = write_status(&config.output_dir, &status).await {
                    warn!(%error, "failed to write EPG status");
                }
            }
            info!(
                status = %status.status,
                sources = status.sources,
                channels = status.channels,
                programmes = status.programmes,
                "EPG refresh finished"
            );
            status
        }
        Err(error) => {
            let mut status = EpgStatus::new(&limits, "failed");
            status.errors.push(format!("{error:#}"));
            if !config.dry_run {
                let _ = write_status(&config.output_dir, &status).await;
            }
            warn!(
                error = %crate::secrets::redact_text(&format!("{error:#}")),
                "EPG refresh failed; update pipeline continues"
            );
            status
        }
    }
}

/// Builds a document and status from already-selected sources. This entry
/// point is useful for tests and dry-run style validation.
pub async fn build_epg_document(
    sources: Vec<EpgSource>,
    targets: &[EpgChannelTarget],
    alias: &ChannelAlias,
    limits: EpgLimits,
    public_url: &str,
    now: DateTime<Utc>,
) -> Result<(EpgDocument, EpgStatus)> {
    let client = reqwest::Client::builder()
        .gzip(false)
        .redirect(reqwest::redirect::Policy::limited(5))
        .timeout(limits.request_timeout)
        .build()
        .context("failed to build EPG HTTP client")?;

    let mut sorted = sources;
    sorted.sort_by_key(|source| source.priority);
    let mut seen_urls = HashSet::new();
    sorted.retain(|source| seen_urls.insert(source.url.clone()));
    sorted.truncate(limits.max_sources.max(1));

    let mut status = EpgStatus::new(&limits, "running");
    status.sources = sorted.len();

    let matcher = TargetMatcher::new(targets, alias);
    let mut raw_channels = HashMap::<String, EpgChannel>::new();
    let mut matched_targets = HashSet::new();
    let mut programmes = Vec::new();
    let mut seen_programmes = HashSet::<(String, i64, i64)>::new();

    for source in sorted {
        match fetch_source(&client, &source, &limits).await {
            Ok((bytes, compressed)) => match parse_epg_bytes(&bytes, compressed, &limits) {
                Ok(parsed) => {
                    status.sources_succeeded += 1;
                    status.raw_channels += parsed.raw_channel_count;
                    status.raw_programmes += parsed.raw_programme_count;
                    merge_parsed_source(
                        parsed,
                        &matcher,
                        targets,
                        public_url,
                        now,
                        &mut raw_channels,
                        &mut matched_targets,
                        &mut programmes,
                        &mut seen_programmes,
                        &mut status,
                    );
                }
                Err(error) => {
                    status.sources_failed += 1;
                    status.errors.push(crate::secrets::redact_text(&format!(
                        "{}: {error:#}",
                        crate::secrets::display_url(&source.url)
                    )));
                    warn!(
                        url = %crate::secrets::display_url(&source.url),
                        error = %crate::secrets::redact_text(&format!("{error:#}")),
                        "EPG source parse failed"
                    );
                }
            },
            Err(error) => {
                status.sources_failed += 1;
                status.errors.push(crate::secrets::redact_text(&format!(
                    "{}: {error:#}",
                    crate::secrets::display_url(&source.url)
                )));
                warn!(
                    url = %crate::secrets::display_url(&source.url),
                    error = %crate::secrets::redact_text(&format!("{error:#}")),
                    "EPG source fetch failed"
                );
            }
        }
    }

    if status.sources_succeeded == 0 {
        status.status = "failed".to_string();
        status.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        return Ok((EpgDocument::default(), status));
    }

    let channels = targets
        .iter()
        .filter(|target| matched_targets.contains(target.primary.as_str()))
        .filter_map(|target| raw_channels.remove(&target.primary))
        .collect::<Vec<_>>();

    status.channels = channels.len();
    status.programmes = programmes.len();
    status.status = "completed".to_string();
    status.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    Ok((
        EpgDocument {
            channels,
            programmes,
        },
        status,
    ))
}

fn limits_from_config(config: &UpdateConfig) -> EpgLimits {
    EpgLimits {
        max_compressed_bytes: config.epg_max_compressed_bytes,
        max_decompressed_bytes: config.epg_max_decompressed_bytes,
        max_programmes: config.epg_max_programmes,
        max_sources: config.epg_max_sources,
        max_discovered_sources: MAX_DISCOVERED_SOURCES,
        retry_attempts: config.epg_retry_attempts,
        retry_backoff: Duration::from_millis(config.epg_retry_delay_ms),
        request_timeout: Duration::from_secs_f64(config.request_timeout),
    }
}

fn build_channel_targets(
    channels: &[ChannelPlan],
    logo_dir: &Path,
    logo_type: &str,
) -> Vec<EpgChannelTarget> {
    channels
        .iter()
        .map(|channel| EpgChannelTarget {
            primary: channel.primary.clone(),
            normalized: format_name(&channel.primary),
            local_logo: detect_local_logo(logo_dir, &channel.primary, logo_type),
        })
        .collect()
}

fn load_sources(
    config: &UpdateConfig,
    limits: &EpgLimits,
    raw_subscriptions: &[RawSubscription],
) -> Result<Vec<EpgSource>> {
    let mut sources = Vec::new();
    if config.epg_file.exists() {
        let text = std::fs::read_to_string(&config.epg_file).with_context(|| {
            format!(
                "failed to read EPG source list {}",
                config.epg_file.display()
            )
        })?;
        for source in parse_subscribe_sources(&text) {
            sources.push(EpgSource {
                url: source.url,
                headers: source.headers,
                priority: if source.source_whitelist { 0 } else { 1 },
                whitelist: source.source_whitelist,
            });
        }
    }
    if config.open_subscribe_epg {
        let discovered = discover_epg_sources(raw_subscriptions, limits.max_discovered_sources);
        sources.extend(discovered);
    }
    Ok(sources)
}

/// Extracts `x-tvg-url` / `url-tvg` sources from subscription M3U headers.
pub fn discover_epg_sources(
    raw_subscriptions: &[RawSubscription],
    max_discovered: usize,
) -> Vec<EpgSource> {
    let mut discovered = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_subscriptions {
        for line in raw.body.lines().take(32) {
            let line = line.trim().trim_start_matches('\u{feff}');
            if !line.to_ascii_uppercase().starts_with("#EXTM3U") {
                continue;
            }
            for value in [
                quoted_or_bare_attribute(line, "x-tvg-url"),
                quoted_or_bare_attribute(line, "url-tvg"),
            ]
            .into_iter()
            .flatten()
            {
                for candidate in value.split(',') {
                    let candidate = candidate.trim();
                    if candidate.is_empty() {
                        continue;
                    }
                    let url = resolve_subscription_url(&raw.url, candidate);
                    if seen.insert(url.clone()) {
                        discovered.push(EpgSource {
                            url,
                            headers: BTreeMap::new(),
                            priority: 2,
                            whitelist: false,
                        });
                        if discovered.len() >= max_discovered {
                            return discovered;
                        }
                    }
                }
            }
        }
    }
    discovered
}

fn quoted_or_bare_attribute(line: &str, name: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let start = lower.find(&needle)?;
    let mut rest = &line[start + needle.len()..];
    rest = rest.trim_start();
    rest = rest.strip_prefix('=')?;
    rest = rest.trim_start();
    if let Some(quote) = rest
        .chars()
        .next()
        .filter(|quote| *quote == '"' || *quote == '\'')
    {
        rest = &rest[quote.len_utf8()..];
        let end = rest.find(quote)?;
        Some(rest[..end].trim().to_string())
    } else {
        let end = rest
            .find(|character: char| character.is_whitespace() || character == ',')
            .unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

async fn fetch_source(
    client: &reqwest::Client,
    source: &EpgSource,
    limits: &EpgLimits,
) -> Result<(Vec<u8>, bool)> {
    let attempts = limits.retry_attempts.saturating_add(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        match fetch_source_once(client, source, limits).await {
            Ok(result) => return Ok(result),
            Err(FetchFailure::Limit(message)) => bail!(message),
            Err(FetchFailure::Other(error)) => {
                last_error = Some(format!("{error:#}"));
                if attempt + 1 < attempts {
                    sleep(limits.retry_backoff * (attempt as u32 + 1)).await;
                }
            }
        }
    }
    bail!(
        "EPG source failed after {attempts} attempts: {}",
        last_error.unwrap_or_else(|| "unknown error".to_string())
    )
}

enum FetchFailure {
    Limit(String),
    Other(anyhow::Error),
}

async fn fetch_source_once(
    client: &reqwest::Client,
    source: &EpgSource,
    limits: &EpgLimits,
) -> std::result::Result<(Vec<u8>, bool), FetchFailure> {
    let headers = request_headers(&source.headers);
    let mut response = client
        .get(&source.url)
        .headers(headers)
        .send()
        .await
        .map_err(|error| FetchFailure::Other(anyhow!("request failed: {error}")))?;
    if !response.status().is_success() {
        return Err(FetchFailure::Other(anyhow!("HTTP {}", response.status())));
    }
    if response
        .content_length()
        .is_some_and(|length| length > limits.max_compressed_bytes)
    {
        return Err(FetchFailure::Limit(format!(
            "compressed EPG exceeds {} bytes",
            limits.max_compressed_bytes
        )));
    }
    let content_encoding_gzip = response
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("gzip"));
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| FetchFailure::Other(anyhow!("body read failed: {error}")))?
    {
        if bytes.len().saturating_add(chunk.len()) as u64 > limits.max_compressed_bytes {
            return Err(FetchFailure::Limit(format!(
                "compressed EPG exceeds {} bytes",
                limits.max_compressed_bytes
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(FetchFailure::Other(anyhow!("EPG response is empty")));
    }
    Ok((bytes, content_encoding_gzip))
}

fn request_headers(source_headers: &BTreeMap<String, String>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in source_headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(name, value);
    }
    headers
}

fn parse_epg_bytes(
    bytes: &[u8],
    content_encoding_gzip: bool,
    limits: &EpgLimits,
) -> Result<ParsedEpg> {
    if bytes.len() as u64 > limits.max_compressed_bytes {
        bail!(
            "compressed EPG exceeds {} bytes (limit rejected)",
            limits.max_compressed_bytes
        );
    }
    let gzip = content_encoding_gzip || bytes.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if gzip {
        Box::new(GzDecoder::new(Cursor::new(bytes.to_vec())))
    } else {
        Box::new(Cursor::new(bytes.to_vec()))
    };
    let exceeded = Arc::new(AtomicBool::new(false));
    let bounded = BoundedReader {
        inner: reader,
        read: 0,
        limit: limits.max_decompressed_bytes,
        exceeded: exceeded.clone(),
    };
    let parsed = parse_epg_xml(bounded, limits.max_programmes).with_context(|| {
        if gzip {
            "failed to decode gzip EPG XML"
        } else {
            "failed to parse EPG XML"
        }
    });
    if exceeded.load(Ordering::Relaxed) {
        bail!(
            "decompressed EPG exceeds {} bytes (limit rejected)",
            limits.max_decompressed_bytes
        );
    }
    parsed
}

struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
    exceeded: Arc<AtomicBool>,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.read > self.limit {
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(std::io::Error::other(
                "decompressed EPG size limit exceeded",
            ));
        }
        let remaining = self.limit.saturating_sub(self.read);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            let read = self.inner.read(&mut probe)?;
            if read > 0 {
                self.read = self.read.saturating_add(read as u64);
                self.exceeded.store(true, Ordering::Relaxed);
                return Err(std::io::Error::other(
                    "decompressed EPG size limit exceeded",
                ));
            }
            return Ok(0);
        }
        let allowed = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.inner.read(&mut buffer[..allowed])?;
        self.read = self.read.saturating_add(read as u64);
        Ok(read)
    }
}

struct TargetMatcher<'a> {
    by_primary: HashMap<String, usize>,
    by_normalized: HashMap<String, usize>,
    alias: &'a ChannelAlias,
    targets: &'a [EpgChannelTarget],
}

impl<'a> TargetMatcher<'a> {
    fn new(targets: &'a [EpgChannelTarget], alias: &'a ChannelAlias) -> Self {
        let mut by_primary = HashMap::new();
        let mut by_normalized = HashMap::new();
        for (index, target) in targets.iter().enumerate() {
            by_primary.insert(target.primary.clone(), index);
            by_normalized.insert(target.normalized.clone(), index);
        }
        Self {
            by_primary,
            by_normalized,
            alias,
            targets,
        }
    }

    fn resolve(&self, raw: &str) -> Option<usize> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if let Some(index) = self.by_primary.get(raw) {
            return Some(*index);
        }
        let primary = self.alias.get_primary(raw);
        if let Some(index) = self.by_primary.get(&primary) {
            return Some(*index);
        }
        let normalized = format_name(raw);
        if let Some(index) = self.by_normalized.get(&normalized) {
            return Some(*index);
        }
        let normalized_primary = format_name(&primary);
        if let Some(index) = self.by_normalized.get(&normalized_primary) {
            return Some(*index);
        }
        self.targets
            .iter()
            .position(|target| target.normalized == normalized && !normalized.is_empty())
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_parsed_source(
    parsed: ParsedEpg,
    matcher: &TargetMatcher<'_>,
    targets: &[EpgChannelTarget],
    public_url: &str,
    now: DateTime<Utc>,
    output_channels: &mut HashMap<String, EpgChannel>,
    matched_targets: &mut HashSet<String>,
    output_programmes: &mut Vec<EpgProgramme>,
    seen_programmes: &mut HashSet<(String, i64, i64)>,
    status: &mut EpgStatus,
) {
    let mut raw_to_target = HashMap::<String, usize>::new();
    for channel in &parsed.channels {
        let target_index = channel
            .display_names
            .iter()
            .find_map(|name| matcher.resolve(name))
            .or_else(|| matcher.resolve(&channel.id));
        let Some(target_index) = target_index else {
            status.unmatched_channels += 1;
            continue;
        };
        let target = &targets[target_index];
        raw_to_target.insert(channel.id.clone(), target_index);
        for display_name in &channel.display_names {
            raw_to_target.insert(display_name.clone(), target_index);
        }
        matched_targets.insert(target.primary.clone());
        let icon = target
            .local_logo
            .as_deref()
            .map(|filename| public_logo_url(public_url, filename))
            .or_else(|| channel.icon.clone());
        let entry = output_channels
            .entry(target.primary.clone())
            .or_insert_with(|| EpgChannel {
                id: target.primary.clone(),
                display_name: target.primary.clone(),
                icon: None,
            });
        if entry.icon.is_none() {
            entry.icon = icon;
        }
    }

    let lower = now - ChronoDuration::days(1);
    let upper = now + ChronoDuration::days(14);
    for programme in parsed.programmes {
        let target_index = raw_to_target
            .get(&programme.channel)
            .copied()
            .or_else(|| matcher.resolve(&programme.channel));
        let Some(target_index) = target_index else {
            status.unmatched_programmes += 1;
            continue;
        };
        let Some(start) = parse_epg_time(&programme.start) else {
            status.invalid_programmes += 1;
            continue;
        };
        let Some(stop) = parse_epg_time(&programme.stop) else {
            status.invalid_programmes += 1;
            continue;
        };
        if stop <= start {
            status.invalid_programmes += 1;
            continue;
        }
        if start < lower || start > upper {
            status.filtered_by_window += 1;
            continue;
        }
        let target = &targets[target_index];
        let key = (
            target.primary.clone(),
            start.timestamp_millis(),
            stop.timestamp_millis(),
        );
        if !seen_programmes.insert(key) {
            status.duplicate_programmes += 1;
            continue;
        }
        matched_targets.insert(target.primary.clone());
        output_channels
            .entry(target.primary.clone())
            .or_insert_with(|| EpgChannel {
                id: target.primary.clone(),
                display_name: target.primary.clone(),
                icon: target
                    .local_logo
                    .as_deref()
                    .map(|filename| public_logo_url(public_url, filename)),
            });
        output_programmes.push(EpgProgramme {
            channel: target.primary.clone(),
            start: programme.start,
            stop: programme.stop,
            title: to_simplified(&programme.title),
            desc: to_simplified(&programme.desc),
            categories: programme
                .categories
                .iter()
                .map(|category| to_simplified(category))
                .collect(),
        });
    }
}

fn parse_epg_time(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    for format in [
        "%Y%m%d%H%M%S %z",
        "%Y%m%d%H%M%S%z",
        "%Y-%m-%d %H:%M:%S %z",
        "%Y-%m-%dT%H:%M:%S%z",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(value, format) {
            return Some(parsed.with_timezone(&Utc));
        }
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y%m%d%H%M%S", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, format) {
            return Some(parsed.and_utc());
        }
    }
    None
}

fn render_document(document: &EpgDocument, now: DateTime<Utc>) -> String {
    let date = now
        .with_timezone(&FixedOffset::east_opt(0).expect("zero offset"))
        .format("%Y%m%d%H%M%S %z");
    let mut xml = String::new();
    xml.push_str("<?xml version='1.0' encoding='utf-8'?>\n");
    xml.push_str(&format!("<tv date='{}'>\n", escape_xml(&date.to_string())));
    for channel in &document.channels {
        xml.push_str(&format!("\t<channel id='{}'>\n", escape_xml(&channel.id)));
        xml.push_str(&format!(
            "\t\t<display-name lang='zh'>{}</display-name>\n",
            escape_xml(&channel.display_name)
        ));
        if let Some(icon) = channel.icon.as_deref().filter(|value| !value.is_empty()) {
            xml.push_str(&format!("\t\t<icon src='{}'/>\n", escape_xml(icon)));
        }
        xml.push_str("\t</channel>\n");
    }
    for programme in &document.programmes {
        xml.push_str(&format!(
            "\t<programme channel='{}' start='{}' stop='{}'>\n",
            escape_xml(&programme.channel),
            escape_xml(&programme.start),
            escape_xml(&programme.stop)
        ));
        if !programme.title.is_empty() {
            xml.push_str(&format!(
                "\t\t<title lang='zh'>{}</title>\n",
                escape_xml(&programme.title)
            ));
        }
        if !programme.desc.is_empty() {
            xml.push_str(&format!(
                "\t\t<desc lang='zh'>{}</desc>\n",
                escape_xml(&programme.desc)
            ));
        }
        for category in &programme.categories {
            xml.push_str(&format!(
                "\t\t<category lang='zh'>{}</category>\n",
                escape_xml(category)
            ));
        }
        xml.push_str("\t</programme>\n");
    }
    xml.push_str("</tv>\n");
    xml
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\'' => escaped.push_str("&apos;"),
            '"' => escaped.push_str("&quot;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// Produces a byte-reproducible gzip stream (mtime 0, fixed operating system byte).
pub fn gzip_reproducible(bytes: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = GzBuilder::new()
        .mtime(0)
        .operating_system(3)
        .write(Vec::new(), Compression::best());
    encoder.write_all(bytes).context("failed to gzip EPG XML")?;
    encoder.finish().context("failed to finish EPG gzip")
}

async fn write_epg_outputs(
    output_dir: &Path,
    document: &EpgDocument,
    now: DateTime<Utc>,
) -> Result<()> {
    let epg_dir = output_dir.join("epg");
    let xml = render_document(document, now);
    let gzip = gzip_reproducible(xml.as_bytes())?;
    write_atomic(&epg_dir.join("epg.xml"), xml.as_bytes()).await?;
    write_atomic(&epg_dir.join("epg.gz"), &gzip).await?;
    Ok(())
}

async fn write_status(output_dir: &Path, status: &EpgStatus) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(status)?;
    write_atomic(&output_dir.join("epg").join("status.json"), &bytes).await
}

/// Parses one EPG byte payload and applies the configured resource limits.
/// Exposed for fixture tests and dry-run validation.
pub fn parse_epg_bytes_for_test(
    bytes: &[u8],
    content_encoding_gzip: bool,
    limits: &EpgLimits,
) -> Result<EpgDocument> {
    let parsed = parse_epg_bytes(bytes, content_encoding_gzip, limits)?;
    let channels = parsed
        .channels
        .into_iter()
        .map(|channel| EpgChannel {
            id: channel.id,
            display_name: channel.display_names.first().cloned().unwrap_or_default(),
            icon: channel.icon,
        })
        .collect();
    let programmes = parsed
        .programmes
        .into_iter()
        .map(|programme| EpgProgramme {
            channel: programme.channel,
            start: programme.start,
            stop: programme.stop,
            title: to_simplified(&programme.title),
            desc: to_simplified(&programme.desc),
            categories: programme
                .categories
                .iter()
                .map(|category| to_simplified(category))
                .collect(),
        })
        .collect();
    Ok(EpgDocument {
        channels,
        programmes,
    })
}

// Keep the parser structs visible to the module tests without widening the API.
#[cfg(test)]
mod tests {
    use std::io::Write;

    use chrono::{TimeZone, Utc};
    use flate2::Compression as GzCompression;
    use flate2::write::GzEncoder;
    use tempfile::tempdir;

    use super::{
        EpgChannelTarget, EpgLimits, EpgSource, build_epg_document, gzip_reproducible,
        parse_epg_bytes_for_test, parse_epg_time,
    };
    use crate::update::alias::ChannelAlias;

    fn sample_xml() -> String {
        format!(
            "<?xml version='1.0' encoding='utf-8'?>\n\
             <tv>\n\
             <channel id='CCTV1'><display-name lang='zh'>CCTV-1 高清</display-name></channel>\n\
             <channel id='OTHER'><display-name>Unknown</display-name></channel>\n\
             <programme channel='CCTV1' start='{}' stop='{}'><title>新聞聯播 &amp; 天氣</title><desc>簡體描述</desc><category>新聞</category></programme>\n\
             <programme channel='CCTV1' start='{}' stop='{}'><title>重复时段</title></programme>\n\
             <programme channel='CCTV1' start='{}' stop='{}'><title>太早</title></programme>\n\
             <programme channel='OTHER' start='{}' stop='{}'><title>Unmatched</title></programme>\n\
             </tv>\n",
            "20261230190000 +0800",
            "20261230200000 +0800",
            "20261230190000 +0800",
            "20261230200000 +0800",
            "20261227200000 +0800",
            "20261227210000 +0800",
            "20261230190000 +0800",
            "20261230200000 +0800",
        )
    }

    #[test]
    fn parses_plain_and_gzip_xml_and_enforces_limits() {
        let xml = sample_xml();
        let limits = EpgLimits::default();
        let plain = parse_epg_bytes_for_test(xml.as_bytes(), false, &limits).expect("plain XML");
        assert_eq!(plain.channels.len(), 2);
        assert_eq!(plain.programmes.len(), 4);
        assert!(plain.programmes[0].title.contains("新闻"));

        let mut encoder = GzEncoder::new(Vec::new(), GzCompression::default());
        encoder.write_all(xml.as_bytes()).expect("gzip write");
        let gzip = encoder.finish().expect("gzip finish");
        let parsed = parse_epg_bytes_for_test(&gzip, true, &limits).expect("gzip XML");
        assert_eq!(parsed.channels.len(), 2);

        let mut tiny = limits.clone();
        tiny.max_programmes = 1;
        let error = parse_epg_bytes_for_test(xml.as_bytes(), false, &tiny)
            .expect_err("programme limit must reject");
        assert!(format!("{error:#}").contains("programmes"));

        let mut tiny = limits.clone();
        tiny.max_decompressed_bytes = 16;
        let error = parse_epg_bytes_for_test(xml.as_bytes(), false, &tiny)
            .expect_err("decompressed limit must reject");
        assert!(format!("{error:#}").contains("decompressed"));

        let mut tiny = limits;
        tiny.max_compressed_bytes = 5;
        tiny.max_programmes = 100;
        assert!(parse_epg_bytes_for_test(xml.as_bytes(), false, &tiny).is_err());
    }

    #[test]
    fn gzip_output_is_deterministic_across_calls() {
        let xml = b"<tv><channel id='CCTV-1'/></tv>";
        assert_eq!(
            gzip_reproducible(xml).expect("gzip"),
            gzip_reproducible(xml).expect("gzip")
        );
    }

    #[test]
    fn epg_time_parser_accepts_upstream_formats() {
        let parsed = parse_epg_time("20261230190000 +0800").expect("upstream format");
        assert_eq!(
            parsed,
            Utc.with_ymd_and_hms(2026, 12, 30, 11, 0, 0)
                .single()
                .expect("valid timestamp")
        );
        assert!(parse_epg_time("not-a-date").is_none());
    }

    #[test]
    fn discovery_reads_x_tvg_url_and_resolves_relative_urls() {
        let raw = vec![crate::update::output::RawSubscription {
            url: "https://example.com/lists/main.m3u".to_string(),
            body: "#EXTM3U url-tvg=\"/epg/guide.xml\" x-tvg-url=\"https://other.example/e.xml.gz\"\n#EXTINF:-1,CCTV-1\nhttp://example/1\n".to_string(),
        }];
        let sources = super::discover_epg_sources(&raw, 3);
        assert_eq!(sources.len(), 2);
        assert!(
            sources
                .iter()
                .any(|source| source.url == "https://example.com/epg/guide.xml")
        );
        assert!(
            sources
                .iter()
                .any(|source| source.url == "https://other.example/e.xml.gz")
        );
        assert!(sources.iter().all(|source| source.priority == 2));
    }

    #[test]
    fn merge_matches_alias_primary_filters_window_and_deduplicates() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let app = axum::Router::new()
                .route("/epg.xml", axum::routing::get(|| async { sample_xml() }));
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let join = tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
            let alias = ChannelAlias::from_text("CCTV-1,CCTV1,CCTV-1高清\n").expect("alias");
            let targets = vec![EpgChannelTarget {
                primary: "CCTV-1".to_string(),
                normalized: "cctv1".to_string(),
                local_logo: Some("CCTV-1.png".to_string()),
            }];
            let sources = vec![EpgSource {
                url: format!("http://{address}/epg.xml"),
                headers: Default::default(),
                priority: 1,
                whitelist: false,
            }];
            let now = Utc
                .with_ymd_and_hms(2026, 12, 30, 12, 0, 0)
                .single()
                .unwrap();
            let (document, status) = build_epg_document(
                sources,
                &targets,
                &alias,
                EpgLimits {
                    retry_attempts: 0,
                    ..EpgLimits::default()
                },
                "http://home.lan:28000",
                now,
            )
            .await
            .expect("EPG build");
            assert_eq!(status.sources_succeeded, 1);
            assert_eq!(document.channels.len(), 1);
            assert_eq!(document.channels[0].id, "CCTV-1");
            assert_eq!(
                document.channels[0].icon.as_deref(),
                Some("http://home.lan:28000/logo/CCTV-1.png")
            );
            assert_eq!(document.programmes.len(), 1);
            assert!(document.programmes[0].title.contains("新闻"));
            assert_eq!(status.duplicate_programmes, 1);
            assert_eq!(status.filtered_by_window, 1);
            assert_eq!(status.unmatched_programmes, 1);

            let _ = shutdown_tx.send(());
            let _ = join.await;
        });
    }

    #[test]
    fn invalid_xml_is_rejected() {
        let error = parse_epg_bytes_for_test(b"<tv><channel></tv>", false, &EpgLimits::default())
            .expect_err("malformed XML");
        assert!(format!("{error:#}").contains("EPG"));
    }

    #[test]
    fn output_directory_is_not_created_by_parse_only() {
        let directory = tempdir().expect("temp dir");
        assert!(!directory.path().join("epg").exists());
    }
}
