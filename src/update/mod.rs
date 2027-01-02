//! M3 update pipeline: subscriptions, template matching, speed tests, output
//! artifacts and the reload marker consumed by the running relay.

pub mod alias;
pub mod config;
pub mod model;
pub mod output;
pub mod parse;
pub mod speed;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use tracing::warn;

pub use config::{
    IpFamily, IpTypeFilter, Resolution, SortKey, SpeedTestMode, UpdateCliOverrides, UpdateConfig,
};
pub use model::{ChannelPlan, TestStatus, UnmatchedEntry, UpdateCandidate, selected_candidates};
pub use output::{OutputSummary, RawSubscription};

use crate::compat::ids::stable_result_id;
use crate::domain::channel::ChannelKey;
use crate::domain::source::SourceOrigin;

use alias::{ChannelAlias, format_name};
use model::{insert_header, matches_channel_glob};
use output::write_outputs;
use parse::{
    SubscribeSource, WhitelistRules, blacklist_match, parse_blacklist, parse_local,
    parse_subscribe_sources, parse_subscription, parse_template, resolve_subscription_url,
    split_url_extra,
};

const MAX_SUBSCRIPTION_BYTES: usize = 32 * 1024 * 1024;
static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary returned by one completed `iptv-rs update` run.
#[derive(Debug, Clone)]
pub struct UpdateReport {
    pub run_id: String,
    pub dry_run: bool,
    pub summary: OutputSummary,
    pub unmatched: usize,
    pub subscription_sources: usize,
}

/// Runs one full update cycle and atomically replaces output artifacts.
pub async fn run_update(
    config_dir: &Path,
    output_dir: &Path,
    overrides: UpdateCliOverrides,
) -> Result<UpdateReport> {
    run_update_inner(config_dir, output_dir, overrides, None)
        .await?
        .ok_or_else(|| anyhow::anyhow!("update was cancelled"))
}

/// Runs one update cycle, cancelling cleanly when the scheduler shuts down.
/// `Ok(None)` means the run was cancelled and `run_state.json` was marked
/// `cancelled` (unless this was a dry run).
pub async fn run_update_cancellable(
    config_dir: &Path,
    output_dir: &Path,
    overrides: UpdateCliOverrides,
    cancel: watch::Receiver<bool>,
) -> Result<Option<UpdateReport>> {
    run_update_inner(config_dir, output_dir, overrides, Some(cancel)).await
}

async fn run_update_inner(
    config_dir: &Path,
    output_dir: &Path,
    overrides: UpdateCliOverrides,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<Option<UpdateReport>> {
    let config = UpdateConfig::load(config_dir, output_dir, overrides)?;
    let run_id = make_run_id();
    if !config.dry_run {
        output::clear_run_logs(&config.output_dir).await?;
        output::write_run_state(&config.output_dir, "running", &run_id, None).await?;
    }

    let result = if let Some(mut cancel) = cancel {
        let execute = execute_update(&config, &run_id);
        tokio::pin!(execute);
        tokio::select! {
            biased;
            _ = wait_for_cancellation(&mut cancel) => {
                if !config.dry_run {
                    output::write_run_state(&config.output_dir, "cancelled", &run_id, None).await?;
                }
                return Ok(None);
            }
            result = &mut execute => result,
        }
    } else {
        execute_update(&config, &run_id).await
    };

    match result {
        Ok(report) => Ok(Some(report)),
        Err(error) => {
            if !config.dry_run {
                let _ = output::write_run_state(&config.output_dir, "failed", &run_id, None).await;
            }
            Err(error)
        }
    }
}

async fn wait_for_cancellation(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
}

async fn execute_update(config: &UpdateConfig, run_id: &str) -> Result<UpdateReport> {
    let alias = ChannelAlias::load(&config.alias_file)?;
    let template_text = std::fs::read_to_string(&config.source_file).with_context(|| {
        format!(
            "failed to read channel template {}",
            config.source_file.display()
        )
    })?;
    let template = parse_template(&template_text);
    if template.entries.is_empty() {
        return Err(anyhow::anyhow!(
            "channel template {} contains no channels",
            config.source_file.display()
        ));
    }

    let mut template_index = build_template_index(config, &alias, template.entries);
    if template_index.channels.is_empty() {
        if let Some(glob) = config.channel_glob.as_deref() {
            return Err(anyhow::anyhow!(
                "--channels glob {glob:?} matched no template channels"
            ));
        }
        return Err(anyhow::anyhow!("template produced no channels"));
    }

    let whitelist = WhitelistRules::parse(&read_optional(&config.whitelist_file)?);
    let blacklist = parse_blacklist(&read_optional(&config.blacklist_file)?);
    let aggregator = Aggregator {
        config,
        whitelist: &whitelist,
        blacklist: &blacklist,
    };

    // Exact channel whitelist entries are preloaded ahead of local and
    // subscription candidates, as required by feature-matrix §4.4.
    for channel in &mut template_index.channels {
        let names = channel_names(channel);
        for url in whitelist.exact_urls_for_channel(&names) {
            let empty_headers = BTreeMap::new();
            aggregator.add_candidate(
                channel,
                CandidateInput {
                    raw_url: &url,
                    inline_headers: &empty_headers,
                    origin: SourceOrigin::Whitelist,
                    source_headers: None,
                    source_whitelist: true,
                },
            );
        }
    }

    if config.open_local {
        for (channel_index, local_url) in &template_index.local_urls {
            let channel = &mut template_index.channels[*channel_index];
            let empty_headers = BTreeMap::new();
            aggregator.add_candidate(
                channel,
                CandidateInput {
                    raw_url: local_url,
                    inline_headers: &empty_headers,
                    origin: SourceOrigin::Local,
                    source_headers: None,
                    source_whitelist: false,
                },
            );
        }

        let local_text = read_optional(&config.local_file)?;
        for entry in parse_local(&local_text) {
            if let Some(channel_index) = template_index.find_channel(&alias, &entry.name, None) {
                aggregator.add_candidate(
                    &mut template_index.channels[channel_index],
                    CandidateInput {
                        raw_url: &entry.url,
                        inline_headers: &entry.headers,
                        origin: SourceOrigin::Local,
                        source_headers: None,
                        source_whitelist: false,
                    },
                );
            }
        }
    }

    let mut unmatched = Vec::new();
    let mut raw_subscriptions = Vec::new();
    let mut subscription_sources = 0usize;

    if config.open_subscribe {
        let subscribe_text = read_optional(&config.subscribe_file)?;
        let sources = parse_subscribe_sources(&subscribe_text);
        subscription_sources = sources.len();
        let fetched = fetch_subscriptions(&sources, config).await;
        for fetched_source in fetched {
            raw_subscriptions.push(RawSubscription {
                url: fetched_source.url.clone(),
                body: fetched_source.body.clone(),
            });
            for entry in parse_subscription(&fetched_source.body) {
                let resolved_url = resolve_entry_url(&fetched_source.url, &entry.url);
                let Some(channel_index) =
                    template_index.find_channel(&alias, &entry.name, entry.group.as_deref())
                else {
                    unmatched.push(UnmatchedEntry {
                        name: entry.name,
                        url: resolved_url,
                        source: fetched_source.url.clone(),
                    });
                    continue;
                };
                let channel = &mut template_index.channels[channel_index];
                if channel.logo.is_none() {
                    channel.logo = entry.logo.clone();
                }
                aggregator.add_candidate(
                    channel,
                    CandidateInput {
                        raw_url: &resolved_url,
                        inline_headers: &entry.headers,
                        origin: SourceOrigin::Subscribe,
                        source_headers: Some(&fetched_source.headers),
                        source_whitelist: fetched_source.source_whitelist,
                    },
                );
            }
        }
    }

    // EPG fetch/parse is deliberately non-fatal: a failing or unavailable EPG
    // source records status but never blocks result generation.
    let _ =
        crate::epg::refresh_epg(config, &alias, &template_index.channels, &raw_subscriptions).await;

    speed::run_speed_tests(&mut template_index.channels, config).await?;
    for channel in &mut template_index.channels {
        channel.apply_filters_and_sort(config);
    }

    let summary = output::summarize_outputs(&template_index.channels, config);
    if !config.dry_run {
        let timestamp_display = Utc::now()
            .with_timezone(&config.time_zone)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let written = write_outputs(
            config,
            run_id,
            &timestamp_display,
            &mut template_index.channels,
            &unmatched,
            &raw_subscriptions,
        )
        .await?;
        let status = if written.urls == 0 {
            "completed_empty"
        } else {
            "completed"
        };
        output::write_run_state(&config.output_dir, status, run_id, None).await?;
        return Ok(UpdateReport {
            run_id: run_id.to_string(),
            dry_run: false,
            summary: written,
            unmatched: unmatched.len(),
            subscription_sources,
        });
    }

    Ok(UpdateReport {
        run_id: run_id.to_string(),
        dry_run: true,
        summary,
        unmatched: unmatched.len(),
        subscription_sources,
    })
}

struct TemplateIndex {
    channels: Vec<ChannelPlan>,
    local_urls: Vec<(usize, String)>,
    lookup: HashMap<String, Vec<usize>>,
    category_lookup: HashMap<(String, String), usize>,
}

impl TemplateIndex {
    fn find_channel(
        &self,
        alias: &ChannelAlias,
        raw_name: &str,
        group: Option<&str>,
    ) -> Option<usize> {
        let primary = alias.get_primary(raw_name);
        let primary_normalized = format_name(&primary);
        let raw_normalized = format_name(raw_name);
        // Prefer an exact template-name match before falling back to the
        // display alias primary. When a template keeps two channels that the
        // user alias table would otherwise merge (for example 凤凰卫视 and
        // 凤凰中文), an entry named after 凤凰卫视 must stay with its own
        // channel instead of being routed into the alias target.
        let keys = [
            raw_name.trim(),
            raw_normalized.as_str(),
            primary.as_str(),
            primary_normalized.as_str(),
        ];

        if let Some(group) = group {
            let group = format_name(group);
            for key in &keys {
                if let Some(index) = self
                    .category_lookup
                    .get(&(group.clone(), (*key).to_string()))
                {
                    return Some(*index);
                }
            }
        }
        for key in &keys {
            if let Some(indices) = self.lookup.get(*key) {
                if let Some(index) = indices.first() {
                    return Some(*index);
                }
            }
        }
        None
    }
}

fn build_template_index(
    config: &UpdateConfig,
    alias: &ChannelAlias,
    entries: Vec<parse::TemplateEntry>,
) -> TemplateIndex {
    let mut channels = Vec::new();
    let mut local_urls = Vec::new();
    let mut lookup: HashMap<String, Vec<usize>> = HashMap::new();
    let mut category_lookup: HashMap<(String, String), usize> = HashMap::new();
    let mut seen_keys = HashSet::new();

    for entry in entries {
        let primary = alias.primary_for_template(&entry.name);
        let normalized = format_name(&primary);
        let key = ChannelKey::from_names(&entry.category, &entry.name);
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        let channel = ChannelPlan {
            key,
            channel_id: None,
            category: entry.category.clone(),
            name: entry.name.clone(),
            primary: primary.clone(),
            normalized: normalized.clone(),
            logo: None,
            candidates: Vec::new(),
        };
        if let Some(glob) = config.channel_glob.as_deref() {
            if !matches_channel_glob(&channel, glob) {
                continue;
            }
        }
        let index = channels.len();
        let keys = [
            entry.name.trim().to_string(),
            primary.clone(),
            normalized,
            format_name(&entry.name),
        ];
        for candidate_key in keys {
            if candidate_key.is_empty() {
                continue;
            }
            lookup.entry(candidate_key.clone()).or_default().push(index);
            category_lookup
                .entry((format_name(&entry.category), candidate_key))
                .or_insert(index);
        }
        if let Some(local_url) = entry.local_url {
            local_urls.push((index, local_url));
        }
        channels.push(channel);
    }

    TemplateIndex {
        channels,
        local_urls,
        lookup,
        category_lookup,
    }
}

struct CandidateInput<'a> {
    raw_url: &'a str,
    inline_headers: &'a BTreeMap<String, String>,
    origin: SourceOrigin,
    source_headers: Option<&'a BTreeMap<String, String>>,
    source_whitelist: bool,
}

struct Aggregator<'a> {
    config: &'a UpdateConfig,
    whitelist: &'a WhitelistRules,
    blacklist: &'a [String],
}

impl Aggregator<'_> {
    fn add_candidate(&self, channel: &mut ChannelPlan, input: CandidateInput<'_>) -> bool {
        let (base_url, extra) = split_url_extra(input.raw_url);
        let base_url = base_url.trim();
        if base_url.is_empty() {
            return false;
        }
        if !self.config.ipv_type.allows(IpFamily::from_url(base_url)) {
            return false;
        }
        let extra_info = extra
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let mut origin = input.origin;
        if extra_info.as_deref() == Some("!") || input.source_whitelist {
            origin = SourceOrigin::Whitelist;
        }
        if origin != SourceOrigin::Whitelist && origin != SourceOrigin::Hls {
            let names = channel_names(channel);
            if self.whitelist.match_priority(&names, base_url).is_some() {
                origin = SourceOrigin::Whitelist;
            } else if blacklist_match(base_url, self.blacklist).is_some() {
                return false;
            }
        }

        let headers = self.merged_headers(input.inline_headers, input.source_headers);
        let id = stable_result_id(
            base_url,
            headers
                .iter()
                .map(|(key, value)| (key.clone(), Some(value.clone()))),
        );
        if channel
            .candidates
            .iter()
            .any(|candidate| candidate.id == id)
        {
            return false;
        }
        let order = channel.candidates.len();
        channel.candidates.push(UpdateCandidate::new(
            base_url, headers, origin, extra_info, order,
        ));
        true
    }

    fn merged_headers(
        &self,
        inline: &BTreeMap<String, String>,
        source: Option<&BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        if !self.config.open_headers {
            return headers;
        }
        if !self.config.user_agent.trim().is_empty() {
            insert_header(&mut headers, "User-Agent", &self.config.user_agent);
        }
        if let Some(source) = source {
            for (key, value) in source {
                insert_header(&mut headers, key, value);
            }
        }
        for (key, value) in inline {
            insert_header(&mut headers, key, value);
        }
        headers
    }
}

fn channel_names(channel: &ChannelPlan) -> Vec<&str> {
    vec![
        channel.name.as_str(),
        channel.primary.as_str(),
        channel.normalized.as_str(),
    ]
}

fn resolve_entry_url(source_url: &str, raw_url: &str) -> String {
    let (base, extra) = split_url_extra(raw_url);
    let resolved = resolve_subscription_url(source_url, base);
    match extra {
        Some(extra) if !extra.is_empty() => format!("{resolved}${extra}"),
        _ => resolved,
    }
}

struct FetchedSubscription {
    index: usize,
    url: String,
    headers: BTreeMap<String, String>,
    source_whitelist: bool,
    body: String,
}

async fn fetch_subscriptions(
    sources: &[SubscribeSource],
    config: &UpdateConfig,
) -> Vec<FetchedSubscription> {
    if sources.is_empty() {
        return Vec::new();
    }
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "failed to build subscription HTTP client");
            return Vec::new();
        }
    };
    let semaphore = Arc::new(Semaphore::new(config.concurrency.max(1)));
    let timeout = Duration::from_secs_f64(config.request_timeout);
    let mut tasks = JoinSet::new();
    for (index, source) in sources.iter().cloned().enumerate() {
        let client = client.clone();
        let semaphore = semaphore.clone();
        let user_agent = config.user_agent.clone();
        tasks.spawn(async move {
            let _permit = semaphore
                .acquire_owned()
                .await
                .expect("subscription fetch semaphore must stay open");
            let headers = subscription_fetch_headers(&source, &user_agent);
            let result = fetch_subscription_text(&client, &source.url, &headers, timeout).await;
            (index, source, result)
        });
    }

    let mut fetched = Vec::new();
    while let Some(result) = tasks.join_next().await {
        let Ok((index, source, result)) = result else {
            continue;
        };
        match result {
            Ok(body) => fetched.push(FetchedSubscription {
                index,
                url: source.url,
                headers: source.headers,
                source_whitelist: source.source_whitelist,
                body,
            }),
            Err(error) => {
                warn!(url = %crate::secrets::display_url(&source.url), error = %crate::secrets::redact_text(&format!("{error:#}")), "subscription fetch failed");
            }
        }
    }
    fetched.sort_by_key(|source| source.index);
    fetched
}

fn subscription_fetch_headers(source: &SubscribeSource, user_agent: &str) -> HeaderMap {
    let mut map = BTreeMap::new();
    if !user_agent.trim().is_empty() {
        insert_header(&mut map, "User-Agent", user_agent);
    }
    for (key, value) in &source.headers {
        insert_header(&mut map, key, value);
    }
    let mut headers = HeaderMap::new();
    for (key, value) in map {
        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(&value) else {
            continue;
        };
        headers.insert(name, value);
    }
    headers
}

async fn fetch_subscription_text(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let response = timeout_at(deadline, client.get(url).headers(headers.clone()).send())
        .await
        .context("subscription request timed out")?
        .context("subscription request failed")?;
    if !response.status().is_success() {
        anyhow::bail!("subscription returned HTTP {}", response.status());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_SUBSCRIPTION_BYTES as u64)
    {
        anyhow::bail!("subscription exceeds {MAX_SUBSCRIPTION_BYTES} bytes");
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while bytes.len() <= MAX_SUBSCRIPTION_BYTES {
        match timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > MAX_SUBSCRIPTION_BYTES {
                    anyhow::bail!("subscription exceeds {MAX_SUBSCRIPTION_BYTES} bytes");
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error).context("failed reading subscription body"),
            Err(_) => anyhow::bail!("subscription body timed out"),
        }
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();
    if body.trim().is_empty() {
        anyhow::bail!("subscription body is empty");
    }
    Ok(body)
}

fn read_optional(path: &Path) -> Result<String> {
    if !path.exists() {
        return Ok(String::new());
    }
    std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

fn make_run_id() -> String {
    let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{}-{counter}",
        Utc::now().timestamp_millis(),
        std::process::id()
    )
}

#[cfg(test)]
mod tests {
    use super::make_run_id;

    #[test]
    fn run_ids_are_unique_within_a_process() {
        assert_ne!(make_run_id(), make_run_id());
    }
}
