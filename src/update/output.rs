//! Atomic result output, compatibility M3U generation and run logs.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use tracing::warn;

use crate::domain::source::{
    CANDIDATE_POOL_SCHEMA, CandidatePool, CandidateRecord, ChannelCandidatePool, SourceMetadata,
    SourceOrigin,
};
use crate::generation::{
    GenerationArtifacts, GenerationDraft, GenerationFile, acquire_update_lock, commit_generation,
};
use crate::identity::{ChannelObservation, IdentityRegistry};
use crate::logo::detect_local_logo;
use crate::secrets::{SecretEntry, SecretStore, display_url, source_fingerprint, url_hash};

use super::config::{IpFamily, UpdateConfig};
use super::model::{
    ChannelPlan, UnmatchedEntry, UpdateCandidate, origin_name, selected_candidates,
};

const LOG_LIMIT: usize = 10_000;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Raw subscription body retained for the diagnostic `log/subscribe` tree.
#[derive(Debug, Clone)]
pub struct RawSubscription {
    pub url: String,
    pub body: String,
}

/// Summary returned after writing all M3 artifacts.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutputSummary {
    pub channels: usize,
    pub urls: usize,
    pub hls_urls: usize,
}

/// Writes every generation artifact, mirrors legacy outputs and then writes
/// redacted run logs.
///
/// Ordering:
/// 1. resolve channel identities (identity registry, outside the generation);
/// 2. write raw URLs/headers to the restricted secret store (mode 0600,
///    outside the generation);
/// 3. render generation files (`result.*` carry `{{secret:...}}` placeholders);
/// 4. commit the immutable generation: fsync -> rename -> pointer -> mirror
///    (expanding secrets) -> `catalog.reload` -> self-check -> prune;
/// 5. write redacted diagnostics under `log/`.
pub async fn write_outputs(
    config: &UpdateConfig,
    run_id: &str,
    timestamp_display: &str,
    channels: &mut [ChannelPlan],
    unmatched: &[UnmatchedEntry],
    raw_subscriptions: &[RawSubscription],
) -> Result<OutputSummary> {
    tokio::fs::create_dir_all(&config.output_dir)
        .await
        .with_context(|| {
            format!(
                "failed to create output dir {}",
                config.output_dir.display()
            )
        })?;

    // Serialize the whole read-modify-write critical section across update
    // processes/runs: identity registry, restricted secret store and the
    // generation commit. Acquiring the lock on the blocking pool keeps the
    // async runtime responsive while another update holds it.
    let lock_dir = config.output_dir.clone();
    let _update_lock = tokio::task::spawn_blocking(move || acquire_update_lock(&lock_dir))
        .await
        .context("update lock task failed")??;

    // 0. Load the restricted secret store before mutating anything. A missing
    //    file is the normal first-run case; an existing but unreadable or
    //    corrupt store must fail closed — replacing it with an empty store
    //    would silently strip secrets needed to roll back older generations.
    let runtime_dir = config.effective_runtime_dir();
    let secret_path = SecretStore::path(&runtime_dir);
    let mut secrets = SecretStore::load(&secret_path).with_context(|| {
        format!(
            "existing secret store {} is unreadable or corrupt; refusing to overwrite it (restore the file or a valid backup and retry)",
            secret_path.display()
        )
    })?;

    // 1. Identity registry: opaque, persistent channel ids independent of the
    //    output generation. Never recomputed per update.
    let observations = build_channel_observations(channels);
    let identity_result = IdentityRegistry::apply_update(&config.output_dir, &observations)?;
    for warning in &identity_result.warnings {
        warn!(%warning, "identity registry requires owner confirmation");
    }
    for channel in channels.iter_mut() {
        channel.channel_id = identity_result
            .channel_id_for(channel.key.as_str())
            .map(ToOwned::to_owned);
    }

    // 2. Restricted secret store: raw URLs and headers never enter the
    //    generation, mirrors, logs or public metadata. The store loaded above
    //    already validated; upsert this run's candidates while keeping all
    //    prior entries so rollback of older generations still resolves.
    for channel in channels.iter() {
        for candidate in &channel.candidates {
            let secret_ref = SecretStore::secret_ref(&candidate.id);
            secrets.upsert(
                &secret_ref,
                SecretEntry {
                    channel_key: channel.key.as_str().to_string(),
                    candidate_id: candidate.id.clone(),
                    url: candidate.url.clone(),
                    headers: candidate.headers.clone(),
                    created_at: String::new(),
                    updated_at: String::new(),
                },
            );
        }
    }
    // Validate every candidate secret_ref before writing or committing: a
    // generation must never be published while any referenced secret is
    // missing. Then reload what was actually persisted and validate again.
    let candidate_secret_refs = collect_candidate_secret_refs(channels);
    secrets
        .validate_refs(candidate_secret_refs.iter().map(String::as_str))
        .context("candidate secret store is missing referenced entries before save")?;
    let secret_hint = crate::generation::relative_path(&config.output_dir, &secret_path);
    let secret_meta = secrets.save_atomic(&secret_path, &secret_hint)?;
    let persisted_secrets = SecretStore::load(&secret_path).with_context(|| {
        format!(
            "failed to reload secret store {} after save",
            secret_path.display()
        )
    })?;
    persisted_secrets
        .validate_refs(candidate_secret_refs.iter().map(String::as_str))
        .context("persisted secret store is missing referenced candidate secrets")?;

    // 3. Render generation files. Result playlists contain placeholders so
    //    the immutable generation never carries plaintext tokens; hls.* only
    //    lists relay URLs.
    let mut files: Vec<GenerationFile> = Vec::new();
    let mut artifacts = GenerationArtifacts::default();

    let result_txt = render_result_txt_mode(
        channels,
        config,
        Some(timestamp_display),
        false,
        None,
        RenderMode::Placeholders,
    );
    files.push(GenerationFile::new("result.txt", result_txt.into_bytes()));
    artifacts.result_txt = Some("result.txt".to_string());

    if config.open_m3u_result {
        let result_m3u = render_m3u_mode(channels, config, false, None, RenderMode::Placeholders);
        files.push(GenerationFile::new("result.m3u", result_m3u.into_bytes()));
        artifacts.result_m3u = Some("result.m3u".to_string());
    }
    if config.open_rtmp {
        let hls_txt = render_result_txt(channels, config, Some(timestamp_display), true, None);
        files.push(GenerationFile::new("hls.txt", hls_txt.into_bytes()));
        artifacts.hls_txt = Some("hls.txt".to_string());
        if config.open_m3u_result {
            let hls_m3u = render_m3u(channels, config, true, None);
            files.push(GenerationFile::new("hls.m3u", hls_m3u.into_bytes()));
            artifacts.hls_m3u = Some("hls.m3u".to_string());
        }
    }

    for family in [IpFamily::Ipv4, IpFamily::Ipv6] {
        let family_channels = channels_with_family(channels, Some(family));
        if family_channels
            .iter()
            .all(|(_, candidates)| candidates.is_empty())
        {
            continue;
        }
        let family_name = family.as_str();
        let result_path = format!("{family_name}/result.txt");
        let result_txt = render_result_txt_mode(
            channels,
            config,
            Some(timestamp_display),
            false,
            Some(family),
            RenderMode::Placeholders,
        );
        files.push(GenerationFile::new(
            result_path.clone(),
            result_txt.into_bytes(),
        ));
        artifacts.family_files.push(result_path);
        if config.open_m3u_result {
            let result_m3u_path = format!("{family_name}/result.m3u");
            let result_m3u = render_m3u_mode(
                channels,
                config,
                false,
                Some(family),
                RenderMode::Placeholders,
            );
            files.push(GenerationFile::new(
                result_m3u_path.clone(),
                result_m3u.into_bytes(),
            ));
            artifacts.family_files.push(result_m3u_path);
        }
        if config.open_rtmp {
            let hls_txt_path = format!("{family_name}/hls.txt");
            let hls_txt = render_result_txt(
                channels,
                config,
                Some(timestamp_display),
                true,
                Some(family),
            );
            files.push(GenerationFile::new(
                hls_txt_path.clone(),
                hls_txt.into_bytes(),
            ));
            artifacts.family_files.push(hls_txt_path);
            if config.open_m3u_result {
                let hls_m3u_path = format!("{family_name}/hls.m3u");
                let hls_m3u = render_m3u(channels, config, true, Some(family));
                files.push(GenerationFile::new(
                    hls_m3u_path.clone(),
                    hls_m3u.into_bytes(),
                ));
                artifacts.family_files.push(hls_m3u_path);
            }
        }
    }

    // 4. Public candidate pool + metadata (no raw URLs, headers or tokens).
    let summary = summarize_outputs(channels, config);
    let pool = build_candidate_pool(run_id, channels, config);
    let pool_bytes = serde_json::to_vec_pretty(&pool)?;
    files.push(GenerationFile::new(
        "data/candidate-pool.v1.json",
        pool_bytes,
    ));
    artifacts.candidate_pool = Some("data/candidate-pool.v1.json".to_string());

    let metadata = build_candidate_metadata(channels);
    let metadata_bytes = serde_json::to_vec_pretty(&metadata)?;
    files.push(GenerationFile::new(
        "data/candidate-metadata.json",
        metadata_bytes,
    ));
    artifacts.candidate_metadata = Some("data/candidate-metadata.json".to_string());

    // 5. Commit the immutable generation, mirror legacy files and write
    //    `data/catalog.reload` atomically.
    let mut draft = GenerationDraft::new(
        run_id,
        timestamp_display,
        identity_result.snapshot_meta(),
        secret_meta,
    );
    draft.files = files;
    draft.artifacts = artifacts;
    draft.channels = summary.channels;
    draft.candidates = channels
        .iter()
        .map(|channel| channel.candidates.len())
        .sum();
    draft.selected_candidates = summary.urls;
    let outcome = commit_generation(&config.output_dir, draft, &secrets)?;
    tracing::info!(
        run_id = %outcome.run_id,
        sequence = outcome.sequence,
        generation = %outcome.generation_dir.display(),
        mirrored = outcome.mirrored_files.len(),
        "generation committed"
    );

    // 6. Redacted diagnostics stay top-level (not part of the generation).
    write_logs(
        config,
        run_id,
        channels,
        unmatched,
        raw_subscriptions,
        summary,
    )
    .await?;
    Ok(summary)
}

fn collect_candidate_secret_refs(channels: &[ChannelPlan]) -> Vec<String> {
    let mut refs = Vec::new();
    for channel in channels {
        for candidate in &channel.candidates {
            let secret_ref = SecretStore::secret_ref(&candidate.id);
            if !refs.contains(&secret_ref) {
                refs.push(secret_ref);
            }
        }
    }
    refs
}

fn build_channel_observations(channels: &[ChannelPlan]) -> Vec<ChannelObservation> {
    channels
        .iter()
        .map(|channel| {
            let mut candidate_ids = Vec::new();
            let mut url_hashes = Vec::new();
            for candidate in &channel.candidates {
                if !candidate_ids.contains(&candidate.id) {
                    candidate_ids.push(candidate.id.clone());
                }
                url_hashes.push(url_hash(&candidate.url));
            }
            ChannelObservation::new(
                channel.key.as_str(),
                channel.name.clone(),
                channel.category.clone(),
                channel.primary.clone(),
                candidate_ids,
                url_hashes,
            )
        })
        .collect()
}

fn build_candidate_pool(
    run_id: &str,
    channels: &[ChannelPlan],
    config: &UpdateConfig,
) -> CandidatePool {
    let public_base = config.public_url.trim_end_matches('/');
    let pool_channels = channels
        .iter()
        .map(|channel| {
            let canonical_url = channel
                .channel_id
                .as_deref()
                .map(|channel_id| format!("{public_base}/hls/{channel_id}.m3u8"));
            let mut selected: Vec<(usize, &UpdateCandidate)> = channel
                .candidates
                .iter()
                .filter(|candidate| candidate.selected && candidate.output_order.is_some())
                .map(|candidate| (candidate.output_order.unwrap_or(usize::MAX), candidate))
                .collect();
            selected.sort_by_key(|(order, _)| *order);
            let selected_candidate_ids = selected
                .iter()
                .map(|(_, candidate)| candidate.id.clone())
                .collect();
            let candidates = channel
                .candidates
                .iter()
                .map(|candidate| {
                    let public_url = canonical_url
                        .clone()
                        .unwrap_or_else(|| format!("{public_base}/hls/{}.m3u8", candidate.id));
                    let legacy_url = format!("{public_base}/hls/{}.m3u8", candidate.id);
                    let literal_family = candidate.ipv_type.as_str().to_string();
                    let is_published = candidate.selected && candidate.output_order.is_some();
                    let selectable = candidate.valid || is_published;
                    let filter_reason = if is_published {
                        None
                    } else if candidate.valid {
                        Some("not_selected".to_string())
                    } else {
                        Some(candidate.status.as_str().to_string())
                    };
                    let metadata = candidate_source_metadata(candidate);
                    CandidateRecord {
                        candidate_id: candidate.id.clone(),
                        legacy_id: candidate.id.clone(),
                        public_url,
                        legacy_url,
                        url_hash: url_hash(&candidate.url),
                        url_display: display_url(&candidate.url),
                        secret_ref: SecretStore::secret_ref(&candidate.id),
                        origin: candidate.origin,
                        literal_family: literal_family.clone(),
                        transport_families: vec![literal_family],
                        fingerprint: source_fingerprint(&candidate.url, &candidate.headers),
                        header_names: candidate.headers.keys().cloned().collect(),
                        selectable,
                        filter_reason,
                        published_rank: candidate.output_order,
                        status: candidate.status.as_str().to_string(),
                        metadata,
                        delay_ms: candidate.delay_ms,
                        speed_mib_s: candidate.speed_mib_s,
                        extra_info: candidate.extra_info.clone(),
                    }
                })
                .collect();
            ChannelCandidatePool {
                channel_key: channel.key.as_str().to_string(),
                channel_id: channel.channel_id.clone(),
                name: channel.name.clone(),
                category: channel.category.clone(),
                primary: channel.primary.clone(),
                normalized: channel.normalized.clone(),
                logo: channel.logo.clone(),
                candidates,
                selected_candidate_ids,
            }
        })
        .collect();
    CandidatePool {
        schema: CANDIDATE_POOL_SCHEMA.to_string(),
        run_id: run_id.to_string(),
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        channels: pool_channels,
    }
}

/// Maps update-pipeline metadata onto the public candidate metadata schema.
fn candidate_source_metadata(candidate: &UpdateCandidate) -> SourceMetadata {
    SourceMetadata {
        video_codec: candidate.video_codec.clone(),
        audio_codec: candidate.audio_codec.clone(),
        width: candidate
            .resolution
            .and_then(|resolution| u32::try_from(resolution.width).ok()),
        height: candidate
            .resolution
            .and_then(|resolution| u32::try_from(resolution.height).ok()),
        fps: candidate.fps.filter(|fps| fps.is_finite()),
        video_profile: candidate.video_profile.clone(),
        video_level: candidate.video_level.clone(),
        pix_fmt: candidate.pix_fmt.clone(),
        bit_depth: candidate.bit_depth,
        b_frames: candidate.b_frames,
        gop_frames: candidate.gop_frames,
        video_bitrate_kbps: candidate.video_bitrate_kbps,
        audio_bitrate_kbps: candidate.audio_bitrate_kbps,
        audio_sample_rate: candidate.audio_sample_rate,
        audio_channels: candidate.audio_channels,
    }
}

fn build_candidate_metadata(channels: &[ChannelPlan]) -> BTreeMap<String, SourceMetadata> {
    let mut metadata: BTreeMap<String, SourceMetadata> = BTreeMap::new();
    for channel in channels {
        for candidate in &channel.candidates {
            let value = candidate_source_metadata(candidate);
            if value != SourceMetadata::default() {
                metadata.insert(candidate.id.clone(), value);
            }
        }
    }
    metadata
}

/// One legacy id claimed by more than one channel in the same update run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HlsLegacyConflict {
    pub legacy_id: String,
    pub channels: Vec<String>,
    pub channel_ids: Vec<Option<String>>,
}

/// Returns legacy candidate ids that appear under more than one channel.
pub fn legacy_hls_conflicts(channels: &[ChannelPlan]) -> Vec<HlsLegacyConflict> {
    let mut owners: BTreeMap<&str, Vec<(&ChannelPlan, &UpdateCandidate)>> = BTreeMap::new();
    for channel in channels {
        for candidate in &channel.candidates {
            owners
                .entry(candidate.id.as_str())
                .or_default()
                .push((channel, candidate));
        }
    }
    owners
        .into_iter()
        .filter_map(|(legacy_id, entries)| {
            let mut channel_keys: Vec<&str> = Vec::new();
            for (channel, _) in &entries {
                if !channel_keys.contains(&channel.key.as_str()) {
                    channel_keys.push(channel.key.as_str());
                }
            }
            if channel_keys.len() < 2 {
                return None;
            }
            let mut names = Vec::new();
            let mut channel_ids = Vec::new();
            for channel_key in channel_keys {
                if let Some((channel, _)) = entries
                    .iter()
                    .find(|(channel, _)| channel.key.as_str() == channel_key)
                {
                    names.push(channel.name.clone());
                    channel_ids.push(channel.channel_id.clone());
                }
            }
            Some(HlsLegacyConflict {
                legacy_id: legacy_id.to_string(),
                channels: names,
                channel_ids,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    /// Raw upstream URLs (legacy direct API use in tests).
    Raw,
    /// `{{secret:...}}` placeholders for immutable generation files.
    Placeholders,
}

/// Renders `result.txt` or `hls.txt`, optionally restricted to one protocol.
pub fn render_result_txt(
    channels: &[ChannelPlan],
    config: &UpdateConfig,
    timestamp: Option<&str>,
    hls: bool,
    family: Option<IpFamily>,
) -> String {
    render_result_txt_mode(channels, config, timestamp, hls, family, RenderMode::Raw)
}

fn render_result_txt_mode(
    channels: &[ChannelPlan],
    config: &UpdateConfig,
    timestamp: Option<&str>,
    hls: bool,
    family: Option<IpFamily>,
    mode: RenderMode,
) -> String {
    let conflicts = legacy_conflict_set(channels, hls);
    let groups = grouped_channels(channels, family);
    let first_url = groups
        .iter()
        .flat_map(|(_, group_channels)| group_channels.iter())
        .flat_map(|(channel, candidates)| {
            listing_entries(channel, candidates, config, hls, mode, &conflicts)
        })
        .map(|(url, _)| url)
        .next()
        .unwrap_or_default();

    let update_group = (config.open_update_time && family.is_none()).then(|| TxtGroup {
        category: "🕘️更新时间".to_string(),
        lines: vec![(timestamp.unwrap_or_default().to_string(), first_url)],
    });
    let update_at_top = config.update_time_position != "bottom";
    let mut output = String::new();
    if update_at_top {
        if let Some(group) = update_group.as_ref() {
            append_txt_group(&mut output, group);
        }
    }

    for (category, group_channels) in &groups {
        let mut lines = Vec::new();
        for (channel, candidates) in group_channels {
            for (url, _) in listing_entries(channel, candidates, config, hls, mode, &conflicts) {
                lines.push((channel.name.clone(), url));
            }
        }
        let group = TxtGroup {
            category: category.clone(),
            lines,
        };
        append_txt_group(&mut output, &group);
    }

    if config.open_empty_category && family.is_none() {
        let empty: Vec<(String, String)> = channels
            .iter()
            .filter(|channel| selected_candidates(channel).is_empty())
            .map(|channel| (channel.name.clone(), "url".to_string()))
            .collect();
        if !empty.is_empty() {
            append_txt_group(
                &mut output,
                &TxtGroup {
                    category: "🈳无结果频道".to_string(),
                    lines: empty,
                },
            );
        }
    }

    if !update_at_top {
        if let Some(group) = update_group.as_ref() {
            append_txt_group(&mut output, group);
        }
    }

    // Keep exactly one final newline while preserving blank lines between sections.
    while output.ends_with("\n\n") {
        output.pop();
    }
    output
}

/// Renders `result.m3u` or `hls.m3u`, optionally restricted to one protocol.
pub fn render_m3u(
    channels: &[ChannelPlan],
    config: &UpdateConfig,
    hls: bool,
    family: Option<IpFamily>,
) -> String {
    render_m3u_mode(channels, config, hls, family, RenderMode::Raw)
}

fn render_m3u_mode(
    channels: &[ChannelPlan],
    config: &UpdateConfig,
    hls: bool,
    family: Option<IpFamily>,
    mode: RenderMode,
) -> String {
    let conflicts = legacy_conflict_set(channels, hls);
    let mut output = String::new();
    output.push_str("#EXTM3U");
    if config.open_epg {
        output.push_str(&format!(
            " x-tvg-url=\"{}/epg/epg.gz\"",
            config.public_url.trim_end_matches('/')
        ));
    }
    output.push('\n');

    for (channel, candidates) in channels_with_family(channels, family) {
        let logo = logo_url(channel, config);
        let entries = listing_entries(channel, &candidates, config, hls, mode, &conflicts);
        for (url, source) in entries {
            output.push_str("#EXTINF:-1 ");
            output.push_str(&format!(
                "tvg-id=\"{}\" ",
                escape_m3u_attribute(&channel.primary)
            ));
            output.push_str(&format!(
                "tvg-name=\"{}\" ",
                escape_m3u_attribute(&channel.normalized)
            ));
            output.push_str(&format!("tvg-logo=\"{}\" ", escape_m3u_attribute(&logo)));
            output.push_str(&format!(
                "group-title=\"{}\",{}\n",
                escape_m3u_attribute(&channel.category),
                channel.name
            ));
            // Upstream request headers are only emitted for upstream
            // `result.m3u` URLs, never for relay `hls.m3u` URLs.
            if !hls && config.open_headers {
                if let Some(candidate) = source {
                    for key in candidate.headers.keys() {
                        let value = match mode {
                            RenderMode::Raw => {
                                candidate.headers.get(key).cloned().unwrap_or_default()
                            }
                            RenderMode::Placeholders => format!(
                                "{{{{secret_header:{}:{}}}}}",
                                SecretStore::secret_ref(&candidate.id),
                                key
                            ),
                        };
                        output.push_str(&format!(
                            "#EXTVLCOPT:http-{}={}\n",
                            key.to_ascii_lowercase(),
                            value
                        ));
                    }
                }
            }
            output.push_str(&url);
            output.push('\n');
        }
    }
    output
}

fn legacy_conflict_set(channels: &[ChannelPlan], hls: bool) -> HashSet<String> {
    if !hls {
        return HashSet::new();
    }
    let conflicts = legacy_hls_conflicts(channels);
    for conflict in &conflicts {
        warn!(
            legacy_id = %conflict.legacy_id,
            channels = %conflict.channels.join(", "),
            channel_ids = ?conflict.channel_ids,
            "legacy id maps to multiple channels; refusing to emit the ambiguous legacy URL and emitting canonical channel URLs instead"
        );
    }
    conflicts
        .into_iter()
        .map(|conflict| conflict.legacy_id)
        .collect()
}

fn listing_entries<'a>(
    channel: &ChannelPlan,
    candidates: &[&'a UpdateCandidate],
    config: &UpdateConfig,
    hls: bool,
    mode: RenderMode,
    conflicts: &HashSet<String>,
) -> Vec<(String, Option<&'a UpdateCandidate>)> {
    if !hls {
        return candidates
            .iter()
            .map(|candidate| {
                (
                    display_source_url(candidate, config, mode),
                    Some(*candidate),
                )
            })
            .collect();
    }
    let public_base = config.public_url.trim_end_matches('/');
    if !config.legacy_hls_listing {
        // Canonical mode: exactly one canonical URL per channel.
        if let Some(channel_id) = channel.channel_id.as_deref() {
            return vec![(format!("{public_base}/hls/{channel_id}.m3u8"), None)];
        }
        return candidates
            .first()
            .map(|candidate| (format!("{public_base}/hls/{}.m3u8", candidate.id), None))
            .into_iter()
            .collect();
    }
    // Legacy compatibility mode: unique legacy ids keep their historical
    // URLs. Conflicting legacy ids never emit a URL that would route to the
    // wrong channel; they fall back to the canonical channel URL, deduped.
    let mut entries = Vec::new();
    let mut emitted_canonical = false;
    for candidate in candidates {
        if conflicts.contains(&candidate.id) {
            if emitted_canonical {
                continue;
            }
            if let Some(channel_id) = channel.channel_id.as_deref() {
                entries.push((format!("{public_base}/hls/{channel_id}.m3u8"), None));
                emitted_canonical = true;
            } else {
                warn!(
                    channel = %channel.name,
                    legacy_id = %candidate.id,
                    "ambiguous legacy id and no canonical channel id; skipping unsafe legacy URL"
                );
            }
            continue;
        }
        entries.push((format!("{public_base}/hls/{}.m3u8", candidate.id), None));
    }
    entries
}

fn display_source_url(
    candidate: &UpdateCandidate,
    config: &UpdateConfig,
    mode: RenderMode,
) -> String {
    let base = match mode {
        RenderMode::Raw => candidate.url.clone(),
        RenderMode::Placeholders => {
            format!("{{{{secret:{}}}}}", SecretStore::secret_ref(&candidate.id))
        }
    };
    if !config.open_url_info {
        return base;
    }
    let extra = candidate
        .extra_info
        .as_deref()
        .filter(|value| !value.is_empty() && *value != "!")
        .unwrap_or_else(|| candidate.origin_name());
    let separator = if candidate.url.contains('$') {
        "-"
    } else {
        "$"
    };
    format!("{base}{separator}{extra}")
}

type CandidateRefs<'a> = Vec<&'a UpdateCandidate>;
type ChannelEntry<'a> = (&'a ChannelPlan, CandidateRefs<'a>);
type CategoryGroup<'a> = (String, Vec<ChannelEntry<'a>>);

fn grouped_channels<'a>(
    channels: &'a [ChannelPlan],
    family: Option<IpFamily>,
) -> Vec<CategoryGroup<'a>> {
    let mut groups: Vec<CategoryGroup<'a>> = Vec::new();
    for channel in channels {
        let candidates = candidates_for_family(channel, family);
        if candidates.is_empty() {
            continue;
        }
        if let Some((_, group)) = groups
            .iter_mut()
            .find(|(category, _)| *category == channel.category)
        {
            group.push((channel, candidates));
        } else {
            groups.push((channel.category.clone(), vec![(channel, candidates)]));
        }
    }
    groups
}

fn channels_with_family(
    channels: &[ChannelPlan],
    family: Option<IpFamily>,
) -> Vec<(&ChannelPlan, Vec<&UpdateCandidate>)> {
    channels
        .iter()
        .filter_map(|channel| {
            let candidates = candidates_for_family(channel, family);
            (!candidates.is_empty()).then_some((channel, candidates))
        })
        .collect()
}

fn candidates_for_family(channel: &ChannelPlan, family: Option<IpFamily>) -> Vec<&UpdateCandidate> {
    match family {
        None => selected_candidates(channel),
        Some(family) => {
            let mut candidates: Vec<&UpdateCandidate> = channel
                .candidates
                .iter()
                .filter(|candidate| candidate.selected && candidate.ipv_type == family)
                .collect();
            candidates.sort_by_key(|candidate| candidate.output_order.unwrap_or(usize::MAX));
            candidates
        }
    }
}

struct TxtGroup {
    category: String,
    lines: Vec<(String, String)>,
}

fn append_txt_group(output: &mut String, group: &TxtGroup) {
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(&group.category);
    output.push_str(",#genre#\n");
    for (name, url) in &group.lines {
        output.push_str(name);
        output.push(',');
        output.push_str(url);
        output.push('\n');
    }
}

fn logo_url(channel: &ChannelPlan, config: &UpdateConfig) -> String {
    if !config.logo_legacy_external {
        if let Some(filename) =
            detect_local_logo(&config.logo_dir, &channel.primary, &config.logo_type)
        {
            return crate::logo::public_logo_url(&config.public_url, &filename);
        }
    }
    if config.open_subscribe_logo {
        if let Some(logo) = channel.logo.as_deref().filter(|logo| !logo.is_empty()) {
            return logo.to_string();
        }
    }
    if !config.logo_url.trim().is_empty() {
        let name = if config.logo_legacy_external {
            legacy_external_logo_name(&channel.primary)
        } else {
            channel.primary.clone()
        };
        let filename = format!("{}.{}", name, config.logo_type.trim_start_matches('.'));
        return format!(
            "{}/{}",
            config.logo_url.trim_end_matches('/'),
            percent_encode_logo_component(&filename)
        );
    }
    if let Some(logo) = channel.logo.as_deref().filter(|logo| !logo.is_empty()) {
        return logo.to_string();
    }
    String::new()
}

/// Old Python `/hls/m3u` rewritten the logo host to the fanmingming CDN, whose
/// files drop the hyphen for CCTV/CETV channels (`CCTV-1` -> `CCTV1.png`).
fn legacy_external_logo_name(primary: &str) -> String {
    for prefix in ["CCTV-", "CETV-"] {
        if let Some(rest) = primary.strip_prefix(prefix) {
            let digits = rest.strip_suffix('+').unwrap_or(rest);
            if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) {
                return format!("{}{}", prefix.trim_end_matches('-'), rest);
            }
        }
    }
    primary.to_string()
}

fn percent_encode_logo_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn escape_m3u_attribute(value: &str) -> String {
    value.replace('"', "&quot;")
}

pub fn summarize_outputs(channels: &[ChannelPlan], config: &UpdateConfig) -> OutputSummary {
    let mut result_channels = 0usize;
    let mut urls = 0usize;
    let mut hls_urls = 0usize;
    for channel in channels {
        let selected = selected_candidates(channel);
        if !selected.is_empty() {
            result_channels += 1;
            urls += selected.len();
            if config.open_rtmp {
                hls_urls += selected.len();
            }
        }
    }
    OutputSummary {
        channels: result_channels,
        urls,
        hls_urls,
    }
}

async fn write_logs(
    config: &UpdateConfig,
    run_id: &str,
    channels: &[ChannelPlan],
    unmatched: &[UnmatchedEntry],
    raw_subscriptions: &[RawSubscription],
    summary: OutputSummary,
) -> Result<()> {
    let log_dir = config.output_dir.join("log");
    tokio::fs::create_dir_all(&log_dir)
        .await
        .with_context(|| format!("failed to create {}", log_dir.display()))?;

    let mut speed_records = Vec::new();
    let mut result_records = Vec::new();
    let mut speed_log_lines = Vec::new();
    let mut result_log_lines = Vec::new();
    for channel in channels {
        for candidate in &channel.candidates {
            if !candidate.tested {
                continue;
            }
            speed_records.push(candidate_json(
                run_id,
                &channel.category,
                &channel.name,
                candidate,
                "speed_test.result",
            ));
            speed_log_lines.push(speed_log_line(channel, candidate));
            if candidate.valid {
                result_records.push(candidate_json(
                    run_id,
                    &channel.category,
                    &channel.name,
                    candidate,
                    "speed_test.valid_result",
                ));
                result_log_lines.push(speed_log_line(channel, candidate));
            }
        }
    }

    write_atomic(
        &log_dir.join("speed_test.jsonl"),
        jsonl_from_values(&speed_records).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("speed_test.log"),
        capped_lines(&speed_log_lines).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("result.jsonl"),
        jsonl_from_values(&result_records).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("result.log"),
        capped_lines(&result_log_lines).as_bytes(),
    )
    .await?;

    let mut statistics_json = Vec::new();
    let mut statistics_lines = Vec::new();
    for channel in channels {
        let (statistic, line) = channel_statistic(run_id, channel);
        statistics_json.push(statistic);
        statistics_lines.push(line);
    }
    write_atomic(
        &log_dir.join("statistic.jsonl"),
        jsonl_from_values(&statistics_json).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("statistic.log"),
        capped_lines(&statistics_lines).as_bytes(),
    )
    .await?;

    let unmatched_json: Vec<Value> = unmatched
        .iter()
        .take(LOG_LIMIT)
        .map(|entry| {
            json!({
                "event": "subscribe.unmatch",
                "run_id": run_id,
                "name": entry.name,
                "url": display_url(&entry.url),
                "source": display_url(&entry.source),
            })
        })
        .collect();
    let unmatched_log: Vec<String> = unmatched
        .iter()
        .take(LOG_LIMIT)
        .map(|entry| {
            format!(
                "{}\t{}\t{}",
                entry.name,
                display_url(&entry.url),
                display_url(&entry.source)
            )
        })
        .collect();
    write_atomic(
        &log_dir.join("unmatch.jsonl"),
        jsonl_from_values(&unmatched_json).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("unmatch.log"),
        capped_lines(&unmatched_log).as_bytes(),
    )
    .await?;

    let status = if summary.urls == 0 {
        "completed_empty"
    } else {
        "completed"
    };
    let runtime_record = json!({
        "event": "update.completed",
        "run_id": run_id,
        "status": status,
        "channels": summary.channels,
        "urls": summary.urls,
        "hls_urls": summary.hls_urls,
        "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    write_atomic(
        &log_dir.join("runtime.jsonl"),
        format!("{}\n", serde_json::to_string(&runtime_record)?).as_bytes(),
    )
    .await?;
    write_atomic(
        &log_dir.join("log.log"),
        format!(
            "run_id={run_id} status={status} channels={} urls={} hls_urls={}\n",
            summary.channels, summary.urls, summary.hls_urls
        )
        .as_bytes(),
    )
    .await?;

    let subscribe_dir = log_dir.join("subscribe");
    if !raw_subscriptions.is_empty() {
        tokio::fs::create_dir_all(&subscribe_dir).await?;
        for raw in raw_subscriptions {
            // Subscription bodies can contain credentialed URLs; the log copy
            // is redacted so tokens never land in `output/log`.
            let filename = format!("{}.txt", sanitize_url(&display_url(&raw.url)));
            let redacted_body = crate::secrets::redact_text(&raw.body);
            write_atomic(&subscribe_dir.join(filename), redacted_body.as_bytes()).await?;
        }
    }
    Ok(())
}

fn candidate_json(
    run_id: &str,
    category: &str,
    name: &str,
    candidate: &UpdateCandidate,
    event: &str,
) -> Value {
    json!({
        "event": event,
        "run_id": run_id,
        "category": category,
        "id": candidate.id.as_str(),
        "name": name,
        "url": display_url(&candidate.url),
        "url_display": display_url(&candidate.url),
        "url_hash": url_hash(&candidate.url),
        "secret_ref": SecretStore::secret_ref(&candidate.id),
        "origin": origin_key(candidate.origin),
        "origin_name": origin_name(candidate.origin),
        "ipv_type": candidate.ipv_type.as_str(),
        "location": "",
        "isp": "",
        "delay_ms": candidate.delay_ms,
        "speed_mib_s": candidate.speed_mib_s,
        "resolution": candidate.resolution.map(|value| value.to_string()),
        "fps": candidate.fps,
        "video_codec": candidate.video_codec.as_deref(),
        "audio_codec": candidate.audio_codec.as_deref(),
        "status": candidate.status.as_str(),
        "valid": candidate.valid,
    })
}

fn speed_log_line(channel: &ChannelPlan, candidate: &UpdateCandidate) -> String {
    format!(
        "Name: {}, URL: {}, From: {}, IPv_Type: {}, Delay: {} ms, Speed: {:.2} M/s, Resolution: {}, Status: {}",
        channel.name,
        display_url(&candidate.url),
        candidate.origin_name(),
        candidate.ipv_type.as_str(),
        candidate.delay_ms,
        candidate.speed_mib_s,
        candidate
            .resolution
            .map_or_else(|| "-".to_string(), |resolution| resolution.to_string()),
        candidate.status.as_str()
    )
}

fn channel_statistic(run_id: &str, channel: &ChannelPlan) -> (Value, String) {
    let tested: Vec<&UpdateCandidate> = channel
        .candidates
        .iter()
        .filter(|candidate| candidate.tested && !candidate.is_special())
        .collect();
    let valid: Vec<&UpdateCandidate> = tested
        .iter()
        .copied()
        .filter(|candidate| candidate.valid)
        .collect();
    let ipv4 = valid
        .iter()
        .filter(|candidate| candidate.ipv_type == IpFamily::Ipv4)
        .count();
    let ipv6 = valid.len().saturating_sub(ipv4);
    let min_delay_ms = valid
        .iter()
        .map(|candidate| candidate.delay_ms)
        .min()
        .unwrap_or(-1);
    let max_speed_mib_s = valid
        .iter()
        .map(|candidate| candidate.speed_mib_s)
        .fold(0.0, f64::max);
    let avg_valid_speed_mib_s = if valid.is_empty() {
        0.0
    } else {
        valid
            .iter()
            .map(|candidate| candidate.speed_mib_s)
            .sum::<f64>()
            / valid.len() as f64
    };
    let max_resolution = valid
        .iter()
        .filter_map(|candidate| candidate.resolution)
        .max_by_key(|resolution| resolution.pixels())
        .map(|resolution| resolution.to_string());
    let fps_values: Vec<f64> = valid.iter().filter_map(|candidate| candidate.fps).collect();
    let avg_fps =
        (!fps_values.is_empty()).then(|| fps_values.iter().sum::<f64>() / fps_values.len() as f64);
    let video_codec = most_common(
        valid
            .iter()
            .filter_map(|candidate| candidate.video_codec.as_deref()),
    );
    let audio_codec = most_common(
        valid
            .iter()
            .filter_map(|candidate| candidate.audio_codec.as_deref()),
    );

    let valid_percent = if tested.is_empty() {
        0.0
    } else {
        valid.len() as f64 / tested.len() as f64 * 100.0
    };
    let line = format!(
        "频道: {}, 有效: {}, 最低延迟: {} ms, 最高速度: {:.2} M/s, 最大分辨率: {}",
        channel.name,
        valid.len(),
        min_delay_ms,
        max_speed_mib_s,
        max_resolution.as_deref().unwrap_or("-")
    );
    let json = json!({
        "event": "channel.statistic",
        "run_id": run_id,
        "category": channel.category.as_str(),
        "name": channel.name.as_str(),
        "tested": tested.len(),
        "valid": valid.len(),
        "valid_percent": valid_percent,
        "ipv4": ipv4,
        "ipv6": ipv6,
        "min_delay_ms": min_delay_ms,
        "max_speed_mib_s": max_speed_mib_s,
        "avg_valid_speed_mib_s": avg_valid_speed_mib_s,
        "max_resolution": max_resolution,
        "avg_fps": avg_fps,
        "video_codec": video_codec,
        "audio_codec": audio_codec,
    });
    (json, line)
}

fn most_common<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(left.0)))
        .map(|(value, _)| value.to_string())
}

fn origin_key(origin: SourceOrigin) -> &'static str {
    match origin {
        SourceOrigin::Hls => "hls",
        SourceOrigin::Candidates => "candidates",
        SourceOrigin::Local => "local",
        SourceOrigin::Whitelist => "whitelist",
        SourceOrigin::Subscribe => "subscribe",
    }
}

fn jsonl_from_values(values: &[Value]) -> String {
    let mut output = String::new();
    for value in values.iter().take(LOG_LIMIT) {
        if let Ok(line) = serde_json::to_string(value) {
            output.push_str(&line);
            output.push('\n');
        }
    }
    output
}

fn capped_lines(lines: &[String]) -> String {
    let mut output = String::new();
    for line in lines.iter().take(LOG_LIMIT) {
        output.push_str(line);
        output.push('\n');
    }
    output
}

fn sanitize_url(url: &str) -> String {
    let mut sanitized = String::new();
    for character in url.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            sanitized.push(character);
        } else {
            sanitized.push('_');
        }
    }
    sanitized.truncate(180);
    if sanitized.is_empty() {
        "subscribe".to_string()
    } else {
        sanitized
    }
}

/// Writes the compatibility run-state JSON atomically.
pub async fn write_run_state(
    output_dir: &Path,
    status: &str,
    run_id: &str,
    updated_at: Option<&str>,
) -> Result<()> {
    let updated_at = updated_at
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
    let content = serde_json::to_vec(&json!({
        "status": status,
        "run_id": run_id,
        "updated_at": updated_at,
    }))?;
    write_atomic(&output_dir.join("data").join("run_state.json"), &content).await
}

/// Writes the marker watched by the running relay to reload result/hls files.
pub async fn write_reload_marker(output_dir: &Path, run_id: &str) -> Result<()> {
    write_atomic(
        &output_dir.join("data").join("catalog.reload"),
        format!("{run_id}\n").as_bytes(),
    )
    .await
}

/// Clears the previous run's log artifacts so `/log/*` reflects the current
/// `running` state until this run writes its result.
pub async fn clear_run_logs(output_dir: &Path) -> Result<()> {
    let log_dir = output_dir.join("log");
    tokio::fs::create_dir_all(&log_dir)
        .await
        .with_context(|| format!("failed to create {}", log_dir.display()))?;
    for filename in [
        "result.log",
        "result.jsonl",
        "speed_test.log",
        "speed_test.jsonl",
        "statistic.log",
        "statistic.jsonl",
        "unmatch.log",
        "unmatch.jsonl",
        "runtime.jsonl",
        "log.log",
    ] {
        write_atomic(&log_dir.join(filename), b"").await?;
    }
    Ok(())
}

/// Atomically replaces a file by writing a sibling temporary file and renaming.
pub async fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("cannot determine parent directory for {}", path.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        ".{}.tmp-{}-{counter}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("iptv-rs"),
        std::process::id()
    );
    let temp_path = parent.join(temp_name);
    if let Err(error) = tokio::fs::write(&temp_path, content).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(error)
            .with_context(|| format!("failed to write temp file {}", temp_path.display()));
    }
    if let Err(error) = tokio::fs::rename(&temp_path, path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(error)
            .with_context(|| format!("failed to atomically replace {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]

    use std::collections::BTreeMap;

    use super::{render_m3u, render_result_txt, write_outputs};
    use crate::domain::channel::ChannelKey;
    use crate::domain::source::SourceOrigin;
    use crate::update::config::{IpFamily, UpdateConfig};
    use crate::update::model::{ChannelPlan, TestStatus, UpdateCandidate, filter_and_sort};

    fn golden_channel() -> (UpdateConfig, ChannelPlan) {
        let mut config = UpdateConfig::default();
        config.public_url = "http://home.lan:28000".to_string();
        config.logo_url = "http://home.lan:28000/logo".to_string();
        config.open_epg = true;
        config.open_update_time = false;

        let mut candidate = UpdateCandidate::new(
            "http://example.com/live.m3u8",
            BTreeMap::new(),
            SourceOrigin::Subscribe,
            None,
            0,
        );
        candidate.tested = true;
        candidate.delay_ms = 10;
        candidate.speed_mib_s = 2.0;
        candidate.status = TestStatus::Valid;
        let mut channel = ChannelPlan {
            key: ChannelKey::from_names("📺央视频道", "CCTV-1"),
            channel_id: None,
            category: "📺央视频道".to_string(),
            name: "CCTV-1".to_string(),
            primary: "CCTV-1".to_string(),
            normalized: "cctv1".to_string(),
            logo: None,
            candidates: vec![candidate],
        };
        filter_and_sort(&mut channel.candidates, &config);
        (config, channel)
    }

    #[test]
    fn renders_result_txt_golden_structure() {
        let (config, channel) = golden_channel();
        let got = render_result_txt(
            &[channel],
            &config,
            Some("2026-12-30 12:00:00"),
            false,
            None,
        );
        assert_eq!(
            got,
            "📺央视频道,#genre#\nCCTV-1,http://example.com/live.m3u8\n"
        );
    }

    #[test]
    fn renders_update_time_at_top_or_bottom() {
        let (mut config, channel) = golden_channel();
        config.open_update_time = true;
        config.update_time_position = "top".to_string();
        let top = render_result_txt(
            std::slice::from_ref(&channel),
            &config,
            Some("2026-12-30 12:00:00"),
            false,
            None,
        );
        assert!(top.starts_with(
            "🕘️更新时间,#genre#\n2026-12-30 12:00:00,http://example.com/live.m3u8\n\n📺央视频道,#genre#"
        ));

        config.update_time_position = "bottom".to_string();
        let bottom = render_result_txt(
            std::slice::from_ref(&channel),
            &config,
            Some("2026-12-30 12:00:00"),
            false,
            None,
        );
        assert!(bottom.ends_with(
            "\n\n🕘️更新时间,#genre#\n2026-12-30 12:00:00,http://example.com/live.m3u8\n"
        ));
    }

    #[test]
    fn renders_m3u_and_hls_with_alias_primary_logo_and_stable_id() {
        let (config, channel) = golden_channel();
        let result_m3u = render_m3u(std::slice::from_ref(&channel), &config, false, None);
        assert_eq!(
            result_m3u,
            "#EXTM3U x-tvg-url=\"http://home.lan:28000/epg/epg.gz\"\n\
             #EXTINF:-1 tvg-id=\"CCTV-1\" tvg-name=\"cctv1\" tvg-logo=\"http://home.lan:28000/logo/CCTV-1.png\" group-title=\"📺央视频道\",CCTV-1\n\
             http://example.com/live.m3u8\n"
        );

        let hls_m3u = render_m3u(std::slice::from_ref(&channel), &config, true, None);
        assert!(hls_m3u.contains(&format!(
            "http://home.lan:28000/hls/{}.m3u8",
            channel.candidates[0].id
        )));
        let hls_txt = render_result_txt(std::slice::from_ref(&channel), &config, None, true, None);
        assert!(hls_txt.contains(&format!("/hls/{}.m3u8", channel.candidates[0].id)));

        let ipv4 = render_m3u(
            std::slice::from_ref(&channel),
            &config,
            false,
            Some(IpFamily::Ipv4),
        );
        assert!(ipv4.starts_with("#EXTM3U"));
    }

    #[test]
    fn legacy_external_logo_urls_match_fanmingming_cdn_naming() {
        let (mut config, mut channel) = golden_channel();
        config.logo_legacy_external = true;
        config.logo_url = "https://live.fanmingming.cn/tv".to_string();
        channel.primary = "CCTV-1".to_string();
        let result_m3u = render_m3u(std::slice::from_ref(&channel), &config, false, None);
        assert!(result_m3u.contains("tvg-logo=\"https://live.fanmingming.cn/tv/CCTV1.png\""));

        channel.primary = "CCTV-5+".to_string();
        let result_m3u = render_m3u(std::slice::from_ref(&channel), &config, false, None);
        assert!(result_m3u.contains("tvg-logo=\"https://live.fanmingming.cn/tv/CCTV5%2B.png\""));

        channel.primary = "浙江卫视".to_string();
        let result_m3u = render_m3u(std::slice::from_ref(&channel), &config, false, None);
        assert!(result_m3u.contains(
            "tvg-logo=\"https://live.fanmingming.cn/tv/%E6%B5%99%E6%B1%9F%E5%8D%AB%E8%A7%86.png\""
        ));
    }

    #[test]
    fn includes_headers_and_optional_url_info() {
        let mut config = UpdateConfig::default();
        config.open_url_info = true;
        let mut headers = BTreeMap::new();
        headers.insert("User-Agent".to_string(), "okhttp/4.12".to_string());
        let mut candidate = UpdateCandidate::new(
            "http://example.com/a.m3u8",
            headers,
            SourceOrigin::Subscribe,
            None,
            0,
        );
        candidate.tested = true;
        candidate.delay_ms = 5;
        candidate.speed_mib_s = 2.0;
        let mut channel = ChannelPlan {
            key: ChannelKey::from_names("测试", "测试台"),
            channel_id: None,
            category: "测试".to_string(),
            name: "测试台".to_string(),
            primary: "测试台".to_string(),
            normalized: "测试台".to_string(),
            logo: None,
            candidates: vec![candidate],
        };
        filter_and_sort(&mut channel.candidates, &config);
        let txt = render_result_txt(&[channel.clone()], &config, None, false, None);
        assert!(txt.contains("测试台,http://example.com/a.m3u8$订阅源"));
        let m3u = render_m3u(&[channel], &config, false, None);
        assert!(m3u.contains("#EXTVLCOPT:http-user-agent=okhttp/4.12"));
    }

    #[tokio::test]
    async fn write_outputs_removes_stale_empty_family_files() {
        let (mut config, channel) = golden_channel();
        let directory = tempfile::tempdir().expect("temp dir must be created");
        config.output_dir = directory.path().join("output");
        let stale_dir = config.output_dir.join("ipv6");
        std::fs::create_dir_all(&stale_dir).expect("stale family dir");
        for filename in ["result.txt", "result.m3u", "hls.txt", "hls.m3u"] {
            std::fs::write(stale_dir.join(filename), "stale").expect("stale family file");
        }

        let mut channels = vec![channel];
        let summary = write_outputs(
            &config,
            "run-1",
            "2026-12-30 08:00:00",
            &mut channels,
            &[],
            &[],
        )
        .await
        .expect("outputs must be written");

        assert_eq!(summary.urls, 1);
        assert!(config.output_dir.join("ipv4/result.txt").is_file());
        assert!(
            !stale_dir.exists(),
            "stale family directory must be removed when the family has no results"
        );
    }
}
