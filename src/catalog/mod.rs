//! M2 candidate catalog loading from legacy `result.txt` / `hls.txt` or JSON.

pub mod probe;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::compat::ids::stable_result_id;
use crate::domain::channel::{ChannelDefinition, ChannelKey};
use crate::domain::source::{CandidatePool, CandidateSource, SourceMetadata, SourceOrigin};
use crate::identity::AmbiguousLegacyPolicy;

/// How an identifier resolved to a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentifierKind {
    /// Opaque immutable channel id (`/hls/<channel_id>.m3u8`).
    CanonicalChannelId,
    /// Legacy `stable_result_id` candidate id.
    LegacyCandidateId,
    /// Legacy `stable_channel_id(category, name)` channel key.
    LegacyChannelKey,
    /// Channel name/alias recorded by the identity registry.
    Alias,
}

/// Resolution of one canonical or legacy identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentifierResolution {
    pub channel_key: ChannelKey,
    pub canonical_channel_id: Option<String>,
    pub matched_via: IdentifierKind,
    /// True when a legacy identifier maps to more than one channel.
    pub ambiguous: bool,
    /// True when the ambiguity policy is `reject` (callers must not route).
    pub rejected: bool,
    /// All canonical channel ids affected by an ambiguous legacy id.
    pub affected_channel_ids: Vec<String>,
}

/// A candidate whose restricted secret is absent. The candidate is never
/// exposed to the runtime as a `CandidateSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingSecretCandidate {
    pub channel_key: String,
    pub channel_id: Option<String>,
    pub candidate_id: String,
    pub secret_ref: String,
    pub url_display: String,
    pub url_hash: String,
    pub published_rank: Option<usize>,
    pub reason: String,
}

/// Public metadata about the generation a catalog was loaded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoadedGenerationInfo {
    pub run_id: String,
    pub sequence: u64,
    pub manifest_checksum: String,
    /// Failed pointer target when a previous committed generation was loaded.
    pub fallback_from: Option<String>,
}

/// Options for [`Catalog::load_with_options`].
#[derive(Debug, Clone, Default)]
pub struct CatalogLoadOptions {
    pub ambiguous_legacy_policy: AmbiguousLegacyPolicy,
    /// Explicit path to the restricted secret store (defaults to the
    /// generation's `path_hint` / runtime directory).
    pub secret_store_path: Option<PathBuf>,
}

/// Ordered, indexed channel catalog loaded from a committed generation (or,
/// for legacy fixtures, from `result.txt` / `hls.txt`).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    channels: Vec<ChannelDefinition>,
    by_key: HashMap<ChannelKey, usize>,
    by_legacy_id: HashMap<String, ChannelKey>,
    ambiguous_legacy_ids: HashMap<String, Vec<ChannelKey>>,
    by_channel_id: HashMap<String, ChannelKey>,
    channel_id_by_key: HashMap<ChannelKey, String>,
    /// Legacy keys / names recorded in the identity registry mapped to the
    /// current channel key.
    alias_keys: HashMap<String, Vec<ChannelKey>>,
    full_pool: Option<CandidatePool>,
    secret_missing: Vec<MissingSecretCandidate>,
    loaded_generation: Option<LoadedGenerationInfo>,
    ambiguous_policy: AmbiguousLegacyPolicy,
}

impl Catalog {
    /// Builds an indexed catalog, merging entries that share a channel key.
    pub fn from_channels(channels: Vec<ChannelDefinition>) -> Self {
        let mut merged: Vec<ChannelDefinition> = Vec::new();
        let mut by_key: HashMap<ChannelKey, usize> = HashMap::new();
        let mut by_legacy_id: HashMap<String, ChannelKey> = HashMap::new();
        let mut ambiguous_legacy_ids: HashMap<String, Vec<ChannelKey>> = HashMap::new();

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
                // Candidate de-duplication is channel-scoped only. Two
                // channels that share a URL+headers (and therefore the same
                // legacy candidate id) must both keep their own candidate
                // pool; the shared legacy URL can still only map to one
                // channel, which is recorded as an ambiguity below.
                if merged[target]
                    .candidates
                    .iter()
                    .any(|existing| existing.id == candidate.id)
                {
                    continue;
                }
                if let Some(previous) = by_legacy_id.get(&candidate.id)
                    && previous != &channel.key
                {
                    let owners = ambiguous_legacy_ids
                        .entry(candidate.id.clone())
                        .or_default();
                    if !owners.contains(previous) {
                        owners.push(previous.clone());
                    }
                    if !owners.contains(&channel.key) {
                        owners.push(channel.key.clone());
                    }
                    warn!(
                        legacy_id = %candidate.id,
                        existing_channel = %previous,
                        new_channel = %channel.key,
                        "legacy id is shared across channels; keeping each channel's candidate and the first legacy mapping"
                    );
                } else if !by_legacy_id.contains_key(&candidate.id) {
                    by_legacy_id.insert(candidate.id.clone(), channel.key.clone());
                }
                merged[target].candidates.push(candidate);
            }
        }

        Self {
            channels: merged,
            by_key,
            by_legacy_id,
            ambiguous_legacy_ids,
            by_channel_id: HashMap::new(),
            channel_id_by_key: HashMap::new(),
            alias_keys: HashMap::new(),
            full_pool: None,
            secret_missing: Vec::new(),
            loaded_generation: None,
            ambiguous_policy: AmbiguousLegacyPolicy::default(),
        }
    }

    /// Loads from the committed generation pointer when present, otherwise
    /// from legacy `result.txt` / `hls.txt`, unless an explicit candidates
    /// JSON was given.
    pub fn load(output_dir: &Path, candidates_file: Option<&Path>) -> Result<Self> {
        let secret_store_path = std::env::var_os("IPTV_RS_SECRET_STORE_PATH")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let options = CatalogLoadOptions {
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::from_env(),
            secret_store_path,
        };
        Self::load_with_options(output_dir, candidates_file, options)
    }

    /// Loads a catalog with explicit options (ambiguity policy and secret
    /// store override).
    pub fn load_with_options(
        output_dir: &Path,
        candidates_file: Option<&Path>,
        options: CatalogLoadOptions,
    ) -> Result<Self> {
        if let Some(path) = candidates_file {
            let catalog = load_candidates_json(path)?;
            return Ok(catalog.with_policy(options.ambiguous_legacy_policy));
        }

        match crate::generation::try_load_current(output_dir)? {
            Some(loaded) => load_catalog_from_generation(output_dir, loaded, options),
            None => {
                let mut catalog = load_legacy_catalog(output_dir)?;
                catalog.ambiguous_policy = options.ambiguous_legacy_policy;
                attach_identity_registry(&mut catalog, output_dir);
                Ok(catalog)
            }
        }
    }

    /// Returns all loaded channels in output order.
    pub fn channels(&self) -> &[ChannelDefinition] {
        &self.channels
    }

    /// Looks up a channel by its legacy stable key.
    pub fn channel(&self, key: &ChannelKey) -> Option<&ChannelDefinition> {
        self.by_key.get(key).map(|index| &self.channels[*index])
    }

    /// Resolves a legacy source id to its owning channel key (first mapping).
    pub fn channel_key_for_legacy_id(&self, legacy_id: &str) -> Option<&ChannelKey> {
        self.by_legacy_id.get(legacy_id)
    }

    /// Resolves an opaque canonical channel id to its current channel key.
    pub fn channel_key_for_channel_id(&self, channel_id: &str) -> Option<&ChannelKey> {
        self.by_channel_id.get(channel_id)
    }

    /// Returns the canonical channel id for a channel key.
    pub fn channel_id_for_key(&self, key: &ChannelKey) -> Option<&str> {
        self.channel_id_by_key.get(key).map(String::as_str)
    }

    /// Returns all channel keys claiming a legacy id when it is ambiguous.
    pub fn ambiguous_legacy_owners(&self, legacy_id: &str) -> &[ChannelKey] {
        self.ambiguous_legacy_ids
            .get(legacy_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Returns true when a legacy id is claimed by more than one channel.
    pub fn is_legacy_id_ambiguous(&self, legacy_id: &str) -> bool {
        self.ambiguous_legacy_ids.contains_key(legacy_id)
    }

    /// Returns all ambiguous legacy identifiers with their claiming channels,
    /// sorted by identifier for stable API output.
    pub fn ambiguous_legacy_entries(&self) -> Vec<(String, Vec<ChannelKey>)> {
        let mut entries: Vec<(String, Vec<ChannelKey>)> = self
            .ambiguous_legacy_ids
            .iter()
            .map(|(legacy_id, owners)| (legacy_id.clone(), owners.clone()))
            .collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    /// Returns the policy used for ambiguous legacy identifiers.
    pub fn ambiguous_legacy_policy(&self) -> AmbiguousLegacyPolicy {
        self.ambiguous_policy
    }

    /// Replaces the ambiguity policy.
    pub fn set_ambiguous_legacy_policy(&mut self, policy: AmbiguousLegacyPolicy) {
        self.ambiguous_policy = policy;
    }

    /// Returns the full candidate pool loaded from a generation, if any.
    pub fn full_pool(&self) -> Option<&CandidatePool> {
        self.full_pool.as_ref()
    }

    /// Returns candidates whose secret was missing at load time.
    pub fn secret_missing(&self) -> &[MissingSecretCandidate] {
        &self.secret_missing
    }

    /// Returns metadata about the committed generation that was loaded.
    pub fn loaded_generation(&self) -> Option<&LoadedGenerationInfo> {
        self.loaded_generation.as_ref()
    }

    /// Resolves a canonical channel id, a legacy candidate id, a legacy
    /// channel key or a recorded alias.
    ///
    /// Ambiguous legacy ids follow [`AmbiguousLegacyPolicy`]: `first` returns
    /// the first mapping flagged `ambiguous = true` with the canonical channel
    /// id and all affected channels; `reject` returns `rejected = true` so
    /// callers can return 404/410 instead of guessing.
    pub fn resolve_channel(&self, identifier: &str) -> Option<IdentifierResolution> {
        let identifier = identifier.trim();
        if identifier.is_empty() {
            return None;
        }
        if let Some(key) = self.by_channel_id.get(identifier) {
            return self.direct_resolution(key, IdentifierKind::CanonicalChannelId);
        }
        if let Some(owners) = self.ambiguous_legacy_ids.get(identifier) {
            return self.resolve_owner_list(owners, IdentifierKind::LegacyCandidateId, true);
        }
        if let Some(key) = self.by_legacy_id.get(identifier) {
            return self.direct_resolution(key, IdentifierKind::LegacyCandidateId);
        }
        if let Some(owners) = self.alias_keys.get(identifier) {
            return self.resolve_owner_list(
                owners,
                IdentifierKind::LegacyChannelKey,
                owners.len() > 1,
            );
        }
        let direct_key = ChannelKey::from_trusted(identifier);
        if self.by_key.contains_key(&direct_key) {
            return self.direct_resolution(&direct_key, IdentifierKind::LegacyChannelKey);
        }
        None
    }

    fn direct_resolution(
        &self,
        key: &ChannelKey,
        matched_via: IdentifierKind,
    ) -> Option<IdentifierResolution> {
        if !self.by_key.contains_key(key) {
            return None;
        }
        let canonical_channel_id = self.channel_id_by_key.get(key).cloned();
        Some(IdentifierResolution {
            channel_key: key.clone(),
            canonical_channel_id: canonical_channel_id.clone(),
            matched_via,
            ambiguous: false,
            rejected: false,
            affected_channel_ids: canonical_channel_id.into_iter().collect(),
        })
    }

    fn resolve_owner_list(
        &self,
        owners: &[ChannelKey],
        matched_via: IdentifierKind,
        ambiguous: bool,
    ) -> Option<IdentifierResolution> {
        let mut effective: Vec<ChannelKey> = Vec::new();
        for owner in owners {
            if self.by_key.contains_key(owner) && !effective.contains(owner) {
                effective.push(owner.clone());
            }
        }
        let first = effective.first().cloned()?;
        let ambiguous = ambiguous && effective.len() > 1;
        let rejected = ambiguous && self.ambiguous_policy == AmbiguousLegacyPolicy::Reject;
        let canonical_channel_id = self.channel_id_by_key.get(&first).cloned();
        let affected_channel_ids = effective
            .iter()
            .map(|key| {
                self.channel_id_by_key
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| key.as_str().to_string())
            })
            .collect();
        Some(IdentifierResolution {
            channel_key: first,
            canonical_channel_id,
            matched_via,
            ambiguous,
            rejected,
            affected_channel_ids,
        })
    }

    fn with_policy(mut self, policy: AmbiguousLegacyPolicy) -> Self {
        self.ambiguous_policy = policy;
        self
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

fn load_legacy_catalog(output_dir: &Path) -> Result<Catalog> {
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

fn load_catalog_from_generation(
    output_dir: &Path,
    loaded: crate::generation::LoadedGeneration,
    options: CatalogLoadOptions,
) -> Result<Catalog> {
    use crate::secrets::SecretStore;

    let manifest = &loaded.manifest;
    let pool_path = manifest
        .artifacts
        .candidate_pool
        .as_deref()
        .unwrap_or("data/candidate-pool.v1.json");
    let pool_bytes = match crate::generation::read_generation_file(&loaded.dir, pool_path)? {
        Some(bytes) => bytes,
        None => {
            // Some legacy-style/hand-written generations only carry
            // result.txt/hls.txt (no candidate-pool artifact). Parse those
            // files from the generation directory itself — never from the
            // top-level mirror — so the catalog still follows current.json.
            return load_legacy_generation_catalog(output_dir, loaded, options);
        }
    };
    let pool: CandidatePool = serde_json::from_slice(&pool_bytes)
        .with_context(|| format!("invalid candidate pool {pool_path}"))?;
    if pool.schema != crate::domain::source::CANDIDATE_POOL_SCHEMA {
        bail!(
            "candidate pool schema {:?} is not {:?}",
            pool.schema,
            crate::domain::source::CANDIDATE_POOL_SCHEMA
        );
    }
    if pool.run_id != manifest.run_id {
        bail!(
            "candidate pool run_id {:?} does not match generation {:?}",
            pool.run_id,
            manifest.run_id
        );
    }

    let secret_path = options.secret_store_path.clone().unwrap_or_else(|| {
        crate::generation::resolve_secret_store_path(
            output_dir,
            Some(&manifest.secret_store.path_hint),
        )
    });
    let (secrets, secret_error) = SecretStore::load_lossy(&secret_path);
    if let Some(error) = &secret_error {
        warn!(
            path = %secret_path.display(),
            error = %error,
            "candidate secret store is unavailable; candidates will be marked secret_missing"
        );
    }

    let mut channels: Vec<ChannelDefinition> = Vec::with_capacity(pool.channels.len());
    let mut secret_missing: Vec<MissingSecretCandidate> = Vec::new();
    for pool_channel in &pool.channels {
        let key = if pool_channel.channel_key.trim().is_empty() {
            ChannelKey::from_names(&pool_channel.category, &pool_channel.name)
        } else {
            ChannelKey::from_trusted(pool_channel.channel_key.clone())
        };
        let mut indexed: Vec<(usize, &crate::domain::source::CandidateRecord)> =
            pool_channel.candidates.iter().enumerate().collect();
        indexed.sort_by_key(|(index, candidate)| {
            (candidate.published_rank.unwrap_or(usize::MAX), *index)
        });
        let mut candidates = Vec::new();
        let mut seen_ids = HashSet::new();
        for (_, record) in indexed {
            let secret = secrets.get(&record.secret_ref);
            if secret.is_none() {
                secret_missing.push(MissingSecretCandidate {
                    channel_key: key.as_str().to_string(),
                    channel_id: pool_channel.channel_id.clone(),
                    candidate_id: record.candidate_id.clone(),
                    secret_ref: record.secret_ref.clone(),
                    url_display: record.url_display.clone(),
                    url_hash: record.url_hash.clone(),
                    published_rank: record.published_rank,
                    reason: "secret_missing".to_string(),
                });
                warn!(
                    candidate_id = %record.candidate_id,
                    channel_id = ?pool_channel.channel_id,
                    secret_ref = %record.secret_ref,
                    url_display = %record.url_display,
                    "candidate secret is missing; marking candidate unavailable"
                );
            }
            if record.published_rank.is_none() {
                continue;
            }
            let Some(secret) = secret else {
                continue;
            };
            if !seen_ids.insert(record.candidate_id.clone()) {
                continue;
            }
            candidates.push(CandidateSource {
                id: record.candidate_id.clone(),
                url: secret.url.clone(),
                headers: secret.headers.clone(),
                origin: record.origin,
                metadata: record.metadata.clone(),
            });
        }
        channels.push(ChannelDefinition {
            key,
            name: pool_channel.name.clone(),
            category: pool_channel.category.clone(),
            candidates,
        });
    }

    let mut catalog = Catalog::from_channels(channels);
    catalog.full_pool = Some(pool);
    catalog.secret_missing = secret_missing;
    catalog.ambiguous_policy = options.ambiguous_legacy_policy;
    catalog.loaded_generation = Some(LoadedGenerationInfo {
        run_id: manifest.run_id.clone(),
        sequence: manifest.sequence,
        manifest_checksum: manifest.checksum.clone(),
        fallback_from: loaded.fallback_from.clone(),
    });
    if let Some(pool) = catalog.full_pool.clone() {
        for pool_channel in &pool.channels {
            let key = if pool_channel.channel_key.trim().is_empty() {
                ChannelKey::from_names(&pool_channel.category, &pool_channel.name)
            } else {
                ChannelKey::from_trusted(pool_channel.channel_key.clone())
            };
            if !catalog.by_key.contains_key(&key) {
                continue;
            }
            if let Some(channel_id) = &pool_channel.channel_id {
                catalog
                    .by_channel_id
                    .entry(channel_id.clone())
                    .or_insert_with(|| key.clone());
                catalog
                    .channel_id_by_key
                    .entry(key.clone())
                    .or_insert_with(|| channel_id.clone());
            }
            for record in &pool_channel.candidates {
                register_legacy_alias(
                    &mut catalog.by_legacy_id,
                    &mut catalog.ambiguous_legacy_ids,
                    &record.candidate_id,
                    &key,
                );
            }
        }
    }
    attach_identity_registry(&mut catalog, output_dir);
    Ok(catalog)
}

/// Loads a committed generation that predates the candidate-pool artifact by
/// parsing `result.txt`/`hls.txt` from the generation directory. If `hls.txt`
/// is absent, candidate ids are derived from the result URLs so the generation
/// is still visible through the catalog/API instead of failing the whole
/// reload or falling back to a top-level mirror.
fn load_legacy_generation_catalog(
    output_dir: &Path,
    loaded: crate::generation::LoadedGeneration,
    options: CatalogLoadOptions,
) -> Result<Catalog> {
    let dir = &loaded.dir;
    let result_path = dir.join("result.txt");
    let result_groups = if result_path.is_file() {
        parse_result_txt(&result_path)?
    } else {
        Vec::new()
    };
    let hls_path = dir.join("hls.txt");
    let hls_groups = if hls_path.is_file() {
        parse_hls_txt(&hls_path)?
    } else {
        Vec::new()
    };
    let m3u_path = dir.join("result.m3u");
    let result_headers = if m3u_path.is_file() {
        parse_result_m3u_headers(&m3u_path)?
    } else {
        HashMap::new()
    };
    let metadata = load_candidate_metadata(&dir.join("data").join("candidate-metadata.json"));
    let mut catalog = if hls_groups.is_empty() {
        // Derive stable_result_id from the result URLs when no hls.txt ids are
        // available.
        let mut channels: Vec<ChannelDefinition> = Vec::new();
        for group in result_groups {
            let mut candidates: Vec<CandidateSource> = Vec::new();
            for raw_url in group.urls {
                let playback_url = strip_extra_info(&raw_url).to_string();
                let header_variants = result_headers
                    .get(&playback_url)
                    .cloned()
                    .unwrap_or_default();
                let headers = header_variants.into_iter().next().unwrap_or_default();
                let id = stable_result_id(
                    &playback_url,
                    headers
                        .iter()
                        .map(|(key, value)| (key.clone(), Some(value.clone()))),
                );
                if candidates.iter().all(|candidate| candidate.id != id) {
                    candidates.push(CandidateSource {
                        id: id.clone(),
                        url: playback_url,
                        headers,
                        origin: SourceOrigin::Hls,
                        metadata: metadata.get(&id).cloned().unwrap_or_default(),
                    });
                }
            }
            if !candidates.is_empty() {
                channels.push(ChannelDefinition {
                    key: ChannelKey::from_names(&group.category, &group.name),
                    name: group.name,
                    category: group.category,
                    candidates,
                });
            }
        }
        Catalog::from_channels(channels)
    } else {
        zip_groups(result_groups, hls_groups, &result_headers, &metadata)
    };
    catalog.ambiguous_policy = options.ambiguous_legacy_policy;
    catalog.loaded_generation = Some(LoadedGenerationInfo {
        run_id: loaded.manifest.run_id.clone(),
        sequence: loaded.manifest.sequence,
        manifest_checksum: loaded.manifest.checksum.clone(),
        fallback_from: loaded.fallback_from.clone(),
    });
    attach_identity_registry(&mut catalog, output_dir);
    Ok(catalog)
}

fn register_legacy_alias(
    by_legacy_id: &mut HashMap<String, ChannelKey>,
    ambiguous_legacy_ids: &mut HashMap<String, Vec<ChannelKey>>,
    legacy_id: &str,
    key: &ChannelKey,
) {
    match by_legacy_id.get(legacy_id) {
        Some(previous) if previous != key => {
            let owners = ambiguous_legacy_ids
                .entry(legacy_id.to_string())
                .or_default();
            if !owners.contains(previous) {
                owners.push(previous.clone());
            }
            if !owners.contains(key) {
                owners.push(key.clone());
            }
        }
        Some(_) => {}
        None => {
            by_legacy_id.insert(legacy_id.to_string(), key.clone());
        }
    }
}

fn attach_identity_registry(catalog: &mut Catalog, output_dir: &Path) {
    let root = crate::identity::IdentityRegistry::default_root(output_dir);
    if !crate::identity::IdentityRegistry::exists_at(&root) {
        return;
    }
    let registry = match crate::identity::IdentityRegistry::load_at(&root) {
        Ok(registry) => registry,
        Err(error) => {
            warn!(
                error = %format!("{error:#}"),
                "identity registry is invalid; canonical channel ids are unavailable"
            );
            return;
        }
    };
    let catalog_keys: Vec<ChannelKey> = catalog.channels.iter().map(|c| c.key.clone()).collect();
    for record in registry.channels() {
        // Strong match first: the registry record remembers the exact legacy
        // channel keys observed for this identity. This keeps two channels
        // that share candidate ids (for example 凤凰中文 / 凤凰卫视) bound to
        // their own independent canonical channel ids.
        let mut matched_keys: Vec<ChannelKey> = catalog_keys
            .iter()
            .filter(|key| {
                record
                    .legacy_channel_keys
                    .iter()
                    .any(|legacy| legacy == key.as_str())
            })
            .cloned()
            .collect();
        // Fallback for renamed/recategorized channels: candidate overlap is
        // only accepted when it points at exactly one catalog channel. A
        // shared candidate id must never bind one identity to several
        // channels.
        if matched_keys.is_empty() {
            let candidate_keys: Vec<ChannelKey> = catalog_keys
                .iter()
                .filter(|key| {
                    catalog.channel(key).is_some_and(|channel| {
                        channel
                            .candidates
                            .iter()
                            .any(|candidate| record.legacy_candidate_ids.contains(&candidate.id))
                    }) || catalog.full_pool.as_ref().is_some_and(|pool| {
                        pool.channels
                            .iter()
                            .filter(|pool_channel| {
                                if pool_channel.channel_key.trim().is_empty() {
                                    ChannelKey::from_names(
                                        &pool_channel.category,
                                        &pool_channel.name,
                                    ) == **key
                                } else {
                                    ChannelKey::from_trusted(&pool_channel.channel_key) == **key
                                }
                            })
                            .any(|pool_channel| {
                                pool_channel.candidates.iter().any(|candidate| {
                                    record
                                        .legacy_candidate_ids
                                        .contains(&candidate.candidate_id)
                                })
                            })
                    })
                })
                .cloned()
                .collect();
            if candidate_keys.len() == 1 {
                matched_keys = candidate_keys;
            }
        }
        if matched_keys.is_empty() {
            continue;
        }
        for key in &matched_keys {
            catalog
                .by_channel_id
                .entry(record.channel_id.clone())
                .or_insert_with(|| key.clone());
            catalog
                .channel_id_by_key
                .entry(key.clone())
                .or_insert_with(|| record.channel_id.clone());
            for legacy_key in &record.legacy_channel_keys {
                let owners = catalog.alias_keys.entry(legacy_key.clone()).or_default();
                if !owners.contains(key) {
                    owners.push(key.clone());
                }
            }
            for candidate_id in &record.legacy_candidate_ids {
                register_legacy_alias(
                    &mut catalog.by_legacy_id,
                    &mut catalog.ambiguous_legacy_ids,
                    candidate_id,
                    key,
                );
            }
            for alias in &record.aliases {
                let owners = catalog.alias_keys.entry(alias.clone()).or_default();
                if !owners.contains(key) {
                    owners.push(key.clone());
                }
            }
            let canonical_alias = crate::identity::normalize_alias(&record.canonical_name);
            if !canonical_alias.is_empty() {
                let owners = catalog.alias_keys.entry(canonical_alias).or_default();
                if !owners.contains(key) {
                    owners.push(key.clone());
                }
            }
        }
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
            warn!(file = %path.display(), line = line_number + 1, url = %crate::secrets::display_url(url), "ignoring HLS URL without /hls/<id>.m3u8");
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
                    url = %crate::secrets::display_url(&playback_url),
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
                        url = %crate::secrets::display_url(&playback_url),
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
    Object(Box<RawCandidateObject>),
}

#[derive(Debug, Deserialize)]
struct RawCandidateObject {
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
    #[serde(default)]
    video_profile: Option<String>,
    #[serde(default)]
    video_level: Option<String>,
    #[serde(default)]
    pix_fmt: Option<String>,
    #[serde(default)]
    bit_depth: Option<u8>,
    #[serde(default)]
    b_frames: Option<bool>,
    #[serde(default)]
    gop_frames: Option<u32>,
    #[serde(default)]
    video_bitrate_kbps: Option<u32>,
    #[serde(default)]
    audio_bitrate_kbps: Option<u32>,
    #[serde(default)]
    audio_sample_rate: Option<u32>,
    #[serde(default)]
    audio_channels: Option<u8>,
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
            Self::Object(object) => {
                let RawCandidateObject {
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
                    video_profile,
                    video_level,
                    pix_fmt,
                    bit_depth,
                    b_frames,
                    gop_frames,
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    audio_sample_rate,
                    audio_channels,
                } = *object;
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
                    video_profile,
                    video_level,
                    pix_fmt,
                    bit_depth,
                    b_frames,
                    gop_frames,
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    audio_sample_rate,
                    audio_channels,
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
