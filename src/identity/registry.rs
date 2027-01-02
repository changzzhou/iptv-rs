//! Persistent, checksum-protected channel identity registry.
//!
//! The registry lives outside `output/generations/` and is independent of any
//! single update run. It maps an opaque `channel_id` to all historical
//! identifiers of a channel (legacy channel keys, legacy candidate ids,
//! aliases and observed source URL hashes). Identifiers are never removed
//! automatically when candidates are pruned; retirement writes an explicit
//! tombstone plus an audit event.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ids::generate_uuid_v4;
use crate::secrets::write_restricted_atomic;

/// Schema identifier for `registry.v1.json`.
pub const IDENTITY_REGISTRY_SCHEMA: &str = "identity-registry@1";
/// File name of the registry document.
pub const IDENTITY_REGISTRY_FILE: &str = "registry.v1.json";
/// Append-only audit log file name.
pub const IDENTITY_AUDIT_FILE: &str = "audit.v1.jsonl";
/// Advisory lock file name.
pub const IDENTITY_LOCK_FILE: &str = "registry.lock";

/// Observed channel information for one update run or migration snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelObservation {
    /// Legacy `stable_channel_id(category, name)` key.
    pub channel_key: String,
    pub name: String,
    pub category: String,
    pub primary: String,
    pub candidate_ids: Vec<String>,
    pub url_hashes: Vec<String>,
}

impl ChannelObservation {
    /// Builds an observation from the minimal channel fields.
    pub fn new(
        channel_key: impl Into<String>,
        name: impl Into<String>,
        category: impl Into<String>,
        primary: impl Into<String>,
        candidate_ids: Vec<String>,
        url_hashes: Vec<String>,
    ) -> Self {
        Self {
            channel_key: channel_key.into(),
            name: name.into(),
            category: category.into(),
            primary: primary.into(),
            candidate_ids,
            url_hashes,
        }
    }
}

/// Explicit retirement marker; written only by an owner-approved action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub retired_at: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
}

/// One persistent channel identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityRecord {
    pub channel_id: String,
    pub canonical_name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub legacy_channel_keys: Vec<String>,
    #[serde(default)]
    pub legacy_candidate_ids: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub source_url_hashes: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone: Option<Tombstone>,
}

/// Why an observation could not be assigned automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    /// Observation matched more than one existing channel.
    AmbiguousMatch,
    /// Two or more channels in the same run share a source URL.
    SameUrlMultiChannel,
    /// Two or more channels in the same run share a normalized name/alias.
    DuplicateName,
    /// Sources match an existing channel but the name is not a known alias.
    SuspectedRename,
    /// One observation carries identifiers of several existing channels.
    MergeCandidate,
    /// One existing channel is claimed by several observed channels.
    SplitCandidate,
    /// The matched identity has been retired and cannot be revived silently.
    Tombstoned,
    /// No unique match and automatic minting is unsafe.
    NoUniqueMatch,
}

impl PendingKind {
    /// Stable string used in pending ids and audit details.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AmbiguousMatch => "ambiguous_match",
            Self::SameUrlMultiChannel => "same_url_multi_channel",
            Self::DuplicateName => "duplicate_name",
            Self::SuspectedRename => "suspected_rename",
            Self::MergeCandidate => "merge_candidate",
            Self::SplitCandidate => "split_candidate",
            Self::Tombstoned => "tombstoned",
            Self::NoUniqueMatch => "no_unique_match",
        }
    }
}

/// A conflict awaiting owner confirmation. Pending entries never delete or
/// merge existing identities by themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingConfirmation {
    pub id: String,
    pub kind: PendingKind,
    pub observed_channel_key: String,
    pub observed_name: String,
    #[serde(default)]
    pub observed_candidate_ids: Vec<String>,
    #[serde(default)]
    pub matched_channel_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub created_at: String,
    pub last_seen_at: String,
    pub occurrences: u64,
}

/// Append-only audit event written to `audit.v1.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub at: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Checksum-protected registry payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityPayload {
    pub schema: String,
    pub revision: u64,
    pub updated_at: String,
    #[serde(default)]
    pub channels: Vec<IdentityRecord>,
    #[serde(default)]
    pub pending: Vec<PendingConfirmation>,
}

impl Default for IdentityPayload {
    fn default() -> Self {
        Self {
            schema: IDENTITY_REGISTRY_SCHEMA.to_string(),
            revision: 0,
            updated_at: String::new(),
            channels: Vec::new(),
            pending: Vec::new(),
        }
    }
}

/// On-disk document with payload checksum.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityDocument {
    #[serde(flatten)]
    pub payload: IdentityPayload,
    pub checksum: String,
}

/// Result of applying one update run's observations to the registry.
#[derive(Debug, Clone, Default)]
pub struct UpdateIdentityResult {
    /// `channel_key -> channel_id` (None when the channel is pending).
    pub assignments: HashMap<String, Option<String>>,
    pub newly_minted: Vec<String>,
    pub reused: Vec<String>,
    pub pending: Vec<PendingConfirmation>,
    pub warnings: Vec<String>,
    pub migrated: bool,
    pub revision: u64,
    pub checksum: String,
    pub record_count: usize,
}

impl UpdateIdentityResult {
    /// Returns the resolved channel id for a legacy channel key.
    pub fn channel_id_for(&self, channel_key: &str) -> Option<&str> {
        self.assignments
            .get(channel_key)
            .and_then(|value| value.as_deref())
    }

    /// Returns public snapshot metadata for a generation manifest.
    pub fn snapshot_meta(&self) -> IdentitySnapshotMeta {
        IdentitySnapshotMeta {
            schema: IDENTITY_REGISTRY_SCHEMA.to_string(),
            revision: self.revision,
            checksum: self.checksum.clone(),
            record_count: self.record_count,
        }
    }
}

/// Public metadata about the identity registry recorded in a generation
/// manifest. The registry itself is never copied into the generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentitySnapshotMeta {
    pub schema: String,
    pub revision: u64,
    pub checksum: String,
    pub record_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchStrength {
    Strong,
    Alias,
    SuspectedRename,
}

enum Choice {
    NoMatch,
    One(usize, MatchStrength),
    MergeOrAmbiguous,
}

/// In-memory view of the identity registry.
#[derive(Debug)]
pub struct IdentityRegistry {
    root: PathBuf,
    payload: IdentityPayload,
    checksum: String,
    pending_audit: Vec<AuditEvent>,
    lock: Option<File>,
}

impl IdentityRegistry {
    /// Returns the default registry directory for an output directory.
    pub fn default_root(output_dir: &Path) -> PathBuf {
        output_dir.join("identity")
    }

    /// Returns the registry path inside `root`.
    pub fn path_in(root: &Path) -> PathBuf {
        root.join(IDENTITY_REGISTRY_FILE)
    }

    /// Loads the registry from `root` (read-only, no lock).
    pub fn load_at(root: &Path) -> Result<Self> {
        let path = Self::path_in(root);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    root: root.to_path_buf(),
                    payload: IdentityPayload::default(),
                    checksum: payload_checksum(&IdentityPayload::default()),
                    pending_audit: Vec::new(),
                    lock: None,
                });
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to read identity registry {}", path.display())
                });
            }
        };
        let document: IdentityDocument = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid identity registry {}", path.display()))?;
        let checksum = payload_checksum(&document.payload);
        if document.checksum != checksum {
            bail!(
                "identity registry checksum mismatch: document has {}, payload computes {}",
                document.checksum,
                checksum
            );
        }
        if document.payload.schema != IDENTITY_REGISTRY_SCHEMA {
            bail!(
                "unsupported identity registry schema {:?} (expected {:?})",
                document.payload.schema,
                IDENTITY_REGISTRY_SCHEMA
            );
        }
        Ok(Self {
            root: root.to_path_buf(),
            payload: document.payload,
            checksum,
            pending_audit: Vec::new(),
            lock: None,
        })
    }

    /// Loads the registry from `output_dir/identity`.
    pub fn load_for_output(output_dir: &Path) -> Result<Self> {
        Self::load_at(&Self::default_root(output_dir))
    }

    /// Returns true when the registry file exists.
    pub fn exists_at(root: &Path) -> bool {
        Self::path_in(root).is_file()
    }

    /// Returns the registry payload.
    pub fn payload(&self) -> &IdentityPayload {
        &self.payload
    }

    /// Returns all channel identities.
    pub fn channels(&self) -> &[IdentityRecord] {
        &self.payload.channels
    }

    /// Returns all pending confirmations.
    pub fn pending(&self) -> &[PendingConfirmation] {
        &self.payload.pending
    }

    /// Returns the current revision.
    pub fn revision(&self) -> u64 {
        self.payload.revision
    }

    /// Returns the payload checksum.
    pub fn checksum(&self) -> &str {
        &self.checksum
    }

    /// Returns public snapshot metadata for a generation manifest.
    pub fn snapshot_meta(&self) -> IdentitySnapshotMeta {
        IdentitySnapshotMeta {
            schema: IDENTITY_REGISTRY_SCHEMA.to_string(),
            revision: self.payload.revision,
            checksum: self.checksum.clone(),
            record_count: self.payload.channels.len(),
        }
    }

    /// Looks up a record by canonical channel id.
    pub fn record_for_channel_id(&self, channel_id: &str) -> Option<&IdentityRecord> {
        self.find_record(|record| record.channel_id == channel_id)
    }

    /// Returns all records that ever owned `legacy_candidate_id`.
    pub fn records_for_legacy_candidate(&self, legacy_candidate_id: &str) -> Vec<&IdentityRecord> {
        self.payload
            .channels
            .iter()
            .filter(|record| {
                record
                    .legacy_candidate_ids
                    .iter()
                    .any(|id| id == legacy_candidate_id)
            })
            .collect()
    }

    /// Returns all records that ever owned `legacy_channel_key`.
    pub fn records_for_legacy_key(&self, legacy_channel_key: &str) -> Vec<&IdentityRecord> {
        self.payload
            .channels
            .iter()
            .filter(|record| {
                record
                    .legacy_channel_keys
                    .iter()
                    .any(|key| key == legacy_channel_key)
            })
            .collect()
    }

    /// Returns all records whose normalized alias/name matches.
    pub fn records_for_alias(&self, name: &str) -> Vec<&IdentityRecord> {
        let normalized = normalize_alias(name);
        if normalized.is_empty() {
            return Vec::new();
        }
        self.payload
            .channels
            .iter()
            .filter(|record| {
                normalize_alias(&record.canonical_name) == normalized
                    || record.aliases.iter().any(|alias| alias == &normalized)
            })
            .collect()
    }

    /// Resolves an identifier using only registry state (canonical channel id,
    /// legacy candidate id, legacy channel key or alias). Multiple matches are
    /// returned as-is so callers can apply an ambiguity policy.
    pub fn find_records(&self, identifier: &str) -> Vec<&IdentityRecord> {
        if let Some(record) = self.record_for_channel_id(identifier) {
            return vec![record];
        }
        let candidates = self.records_for_legacy_candidate(identifier);
        if !candidates.is_empty() {
            return candidates;
        }
        let keys = self.records_for_legacy_key(identifier);
        if !keys.is_empty() {
            return keys;
        }
        self.records_for_alias(identifier)
    }

    /// Applies observed channels to the registry, allocating opaque channel
    /// ids only when a channel is completely unknown and unambiguous.
    pub fn apply_observations(
        &mut self,
        observations: &[ChannelObservation],
        migration: bool,
    ) -> UpdateIdentityResult {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut result = UpdateIdentityResult {
            migrated: migration,
            ..UpdateIdentityResult::default()
        };

        let observation_aliases: Vec<Vec<String>> =
            observations.iter().map(observation_aliases).collect();

        // Run-level conflicts: same URL hash or same normalized name across
        // more than one observed channel.
        let mut url_owners: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, observation) in observations.iter().enumerate() {
            for hash in &observation.url_hashes {
                url_owners.entry(hash.as_str()).or_default().push(index);
            }
        }
        let mut name_owners: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, aliases) in observation_aliases.iter().enumerate() {
            for alias in aliases {
                name_owners.entry(alias.as_str()).or_default().push(index);
            }
        }
        let mut shared_url = vec![false; observations.len()];
        let mut duplicate_name = vec![false; observations.len()];
        for owners in url_owners.values() {
            if owners.len() > 1 {
                for owner in owners {
                    shared_url[*owner] = true;
                }
            }
        }
        for owners in name_owners.values() {
            if owners.len() > 1 {
                for owner in owners {
                    duplicate_name[*owner] = true;
                }
            }
        }

        // Match every observation against existing records.
        let mut matches: Vec<Vec<(usize, MatchStrength)>> = vec![Vec::new(); observations.len()];
        for (obs_index, observation) in observations.iter().enumerate() {
            for (record_index, record) in self.payload.channels.iter().enumerate() {
                let key_match = record
                    .legacy_channel_keys
                    .iter()
                    .any(|key| key == &observation.channel_key);
                let name_match = observation_aliases[obs_index].iter().any(|alias| {
                    normalize_alias(&record.canonical_name) == *alias
                        || record.aliases.iter().any(|known| known == alias)
                });
                let candidate_match = observation.candidate_ids.iter().any(|candidate_id| {
                    record
                        .legacy_candidate_ids
                        .iter()
                        .any(|id| id == candidate_id)
                });
                let url_match = observation
                    .url_hashes
                    .iter()
                    .any(|hash| record.source_url_hashes.iter().any(|known| known == hash));
                if !(key_match || name_match || candidate_match || url_match) {
                    continue;
                }
                let strength = if key_match || (name_match && (candidate_match || url_match)) {
                    MatchStrength::Strong
                } else if name_match {
                    MatchStrength::Alias
                } else {
                    MatchStrength::SuspectedRename
                };
                matches[obs_index].push((record_index, strength));
            }
        }

        // Claimants per existing record.
        let mut claimants: Vec<Vec<(usize, MatchStrength)>> =
            vec![Vec::new(); self.payload.channels.len()];
        for (obs_index, entries) in matches.iter().enumerate() {
            for (record_index, strength) in entries {
                claimants[*record_index].push((obs_index, *strength));
            }
        }

        let mut assignments: HashMap<String, Option<String>> =
            HashMap::with_capacity(observations.len());
        for (obs_index, observation) in observations.iter().enumerate() {
            let choice = decide(&matches[obs_index], &claimants);
            match choice {
                Choice::NoMatch => {
                    if duplicate_name[obs_index] {
                        // Two channels with the same name are genuinely
                        // ambiguous and require owner confirmation.
                        self.push_pending(
                            PendingKind::DuplicateName,
                            observation,
                            &[],
                            Some(
                                "name or alias is shared with another observed channel".to_string(),
                            ),
                            &now,
                            &mut result,
                        );
                        assignments.insert(observation.channel_key.clone(), None);
                    } else {
                        if shared_url[obs_index] {
                            // A shared upstream URL must not merge or drop
                            // channels: each observed channel keeps its own
                            // canonical channel id and can route its own
                            // `/hls/<channel_id>.m3u8` stream. Keep the audit
                            // hint for operators so shared-URL channels remain
                            // visible in pending/ambiguity reports.
                            self.push_pending(
                                PendingKind::SameUrlMultiChannel,
                                observation,
                                &[],
                                Some(
                                    "source URL is shared with another observed channel; minting independent canonical channel ids"
                                        .to_string(),
                                ),
                                &now,
                                &mut result,
                            );
                        }
                        let channel_id = self.mint_record(
                            observation,
                            &observation_aliases[obs_index],
                            &now,
                            migration,
                            &mut result,
                        );
                        assignments.insert(observation.channel_key.clone(), Some(channel_id));
                    }
                }
                Choice::One(record_index, strength) => {
                    let record_channel_id = self.payload.channels[record_index].channel_id.clone();
                    let tombstoned = self.payload.channels[record_index].tombstone.is_some();
                    if tombstoned {
                        self.push_pending(
                            PendingKind::Tombstoned,
                            observation,
                            std::slice::from_ref(&record_channel_id),
                            Some(
                                "matched identity is tombstoned; owner confirmation required"
                                    .to_string(),
                            ),
                            &now,
                            &mut result,
                        );
                        assignments.insert(observation.channel_key.clone(), None);
                        continue;
                    }
                    if strength == MatchStrength::SuspectedRename {
                        self.push_pending(
                            PendingKind::SuspectedRename,
                            observation,
                            std::slice::from_ref(&record_channel_id),
                            Some("sources match an existing channel but the name changed; owner confirmation required".to_string()),
                            &now,
                            &mut result,
                        );
                        assignments.insert(observation.channel_key.clone(), None);
                        continue;
                    }
                    if claimants[record_index].len() > 1 {
                        let strong_claimants: Vec<usize> = claimants[record_index]
                            .iter()
                            .filter(|(_, strength)| *strength == MatchStrength::Strong)
                            .map(|(index, _)| *index)
                            .collect();
                        let unique_strong =
                            strong_claimants.len() == 1 && strong_claimants[0] == obs_index;
                        if !unique_strong {
                            let kind = if strong_claimants.len() > 1 {
                                PendingKind::SplitCandidate
                            } else {
                                PendingKind::AmbiguousMatch
                            };
                            self.push_pending(
                                kind,
                                observation,
                                std::slice::from_ref(&record_channel_id),
                                Some(
                                    "existing channel is claimed by more than one observed channel"
                                        .to_string(),
                                ),
                                &now,
                                &mut result,
                            );
                            assignments.insert(observation.channel_key.clone(), None);
                            continue;
                        }
                    }

                    if shared_url[obs_index] {
                        self.push_pending(
                            PendingKind::SameUrlMultiChannel,
                            observation,
                            std::slice::from_ref(&record_channel_id),
                            Some("source URL is shared with another observed channel; existing identity kept".to_string()),
                            &now,
                            &mut result,
                        );
                    }
                    if duplicate_name[obs_index] {
                        self.push_pending(
                            PendingKind::DuplicateName,
                            observation,
                            std::slice::from_ref(&record_channel_id),
                            Some("name or alias is shared with another observed channel; existing identity kept".to_string()),
                            &now,
                            &mut result,
                        );
                    }

                    self.merge_into_record(
                        record_index,
                        observation,
                        &observation_aliases[obs_index],
                        &now,
                        &mut result,
                    );
                    assignments.insert(observation.channel_key.clone(), Some(record_channel_id));
                }
                Choice::MergeOrAmbiguous => {
                    let matched: Vec<String> = matches[obs_index]
                        .iter()
                        .map(|(record_index, _)| {
                            self.payload.channels[*record_index].channel_id.clone()
                        })
                        .collect();
                    let source_overlap = matches[obs_index].iter().any(|(record_index, _)| {
                        let record = &self.payload.channels[*record_index];
                        observation
                            .candidate_ids
                            .iter()
                            .any(|id| record.legacy_candidate_ids.contains(id))
                            || observation
                                .url_hashes
                                .iter()
                                .any(|hash| record.source_url_hashes.contains(hash))
                    });
                    let kind = if source_overlap {
                        PendingKind::MergeCandidate
                    } else {
                        PendingKind::AmbiguousMatch
                    };
                    self.push_pending(
                        kind,
                        observation,
                        &matched,
                        Some(
                            "more than one existing identity matches; owner confirmation required"
                                .to_string(),
                        ),
                        &now,
                        &mut result,
                    );
                    assignments.insert(observation.channel_key.clone(), None);
                }
            }
        }

        self.payload.updated_at = now;
        result.assignments = assignments;
        result
    }

    fn mint_record(
        &mut self,
        observation: &ChannelObservation,
        aliases: &[String],
        now: &str,
        migration: bool,
        result: &mut UpdateIdentityResult,
    ) -> String {
        let channel_id = self.unique_channel_id();
        let record = IdentityRecord {
            channel_id: channel_id.clone(),
            canonical_name: observation.name.trim().to_string(),
            category: observation.category.trim().to_string(),
            legacy_channel_keys: vec![observation.channel_key.clone()],
            legacy_candidate_ids: observation.candidate_ids.clone(),
            aliases: aliases.to_vec(),
            source_url_hashes: observation.url_hashes.clone(),
            created_at: now.to_string(),
            updated_at: now.to_string(),
            last_seen_at: Some(now.to_string()),
            tombstone: None,
        };
        self.payload.channels.push(record);
        result.newly_minted.push(channel_id.clone());
        self.pending_audit.push(AuditEvent {
            at: now.to_string(),
            action: if migration {
                "migrate".to_string()
            } else {
                "mint".to_string()
            },
            channel_key: Some(observation.channel_key.clone()),
            channel_id: Some(channel_id.clone()),
            detail: Some(format!("name={}", observation.name.trim())),
        });
        channel_id
    }

    fn merge_into_record(
        &mut self,
        record_index: usize,
        observation: &ChannelObservation,
        aliases: &[String],
        now: &str,
        result: &mut UpdateIdentityResult,
    ) {
        let record = &mut self.payload.channels[record_index];
        let mut added = Vec::new();
        if !record
            .legacy_channel_keys
            .iter()
            .any(|key| key == &observation.channel_key)
        {
            record
                .legacy_channel_keys
                .push(observation.channel_key.clone());
            added.push("channel_key");
        }
        for candidate_id in &observation.candidate_ids {
            if !record.legacy_candidate_ids.contains(candidate_id) {
                record.legacy_candidate_ids.push(candidate_id.clone());
                added.push("candidate_id");
            }
        }
        for hash in &observation.url_hashes {
            if !record.source_url_hashes.contains(hash) {
                record.source_url_hashes.push(hash.clone());
            }
        }
        for alias in aliases {
            if record.aliases.contains(alias) {
                continue;
            }
            // Keep the canonical name as a stable alias too.
            if normalize_alias(&record.canonical_name) != *alias {
                record.aliases.push(alias.clone());
                added.push("alias");
            }
        }
        let canonical_alias = normalize_alias(&record.canonical_name);
        if !canonical_alias.is_empty() && !record.aliases.contains(&canonical_alias) {
            record.aliases.push(canonical_alias);
        }
        record.updated_at = now.to_string();
        record.last_seen_at = Some(now.to_string());
        let channel_id = record.channel_id.clone();
        result.reused.push(channel_id.clone());
        if !added.is_empty() {
            self.pending_audit.push(AuditEvent {
                at: now.to_string(),
                action: "alias_added".to_string(),
                channel_key: Some(observation.channel_key.clone()),
                channel_id: Some(channel_id),
                detail: Some(format!("added={}", added.join(","))),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_pending(
        &mut self,
        kind: PendingKind,
        observation: &ChannelObservation,
        matched_channel_ids: &[String],
        detail: Option<String>,
        now: &str,
        result: &mut UpdateIdentityResult,
    ) {
        let mut matched: Vec<String> = matched_channel_ids.to_vec();
        matched.sort();
        matched.dedup();
        let dedupe_key = format!(
            "{}|{}|{}",
            kind.as_str(),
            observation.channel_key,
            matched.join(",")
        );
        let id = format!(
            "pend-{}",
            &hex::encode(Sha256::digest(dedupe_key.as_bytes()))[..16]
        );
        if let Some(existing) = self
            .payload
            .pending
            .iter_mut()
            .find(|pending| pending.id == id)
        {
            existing.last_seen_at = now.to_string();
            existing.occurrences = existing.occurrences.saturating_add(1);
            result.pending.push(existing.clone());
            return;
        }
        let pending = PendingConfirmation {
            id,
            kind,
            observed_channel_key: observation.channel_key.clone(),
            observed_name: observation.name.clone(),
            observed_candidate_ids: observation.candidate_ids.iter().take(8).cloned().collect(),
            matched_channel_ids: matched,
            detail,
            created_at: now.to_string(),
            last_seen_at: now.to_string(),
            occurrences: 1,
        };
        result.warnings.push(format!(
            "identity pending confirmation {}: {} ({})",
            pending.id,
            pending.observed_name,
            pending.kind.as_str()
        ));
        self.pending_audit.push(AuditEvent {
            at: now.to_string(),
            action: "pending".to_string(),
            channel_key: Some(observation.channel_key.clone()),
            channel_id: pending.matched_channel_ids.first().cloned(),
            detail: Some(pending.kind.as_str().to_string()),
        });
        self.payload.pending.push(pending.clone());
        result.pending.push(pending);
    }

    fn unique_channel_id(&self) -> String {
        for _ in 0..32 {
            let candidate = generate_uuid_v4();
            if !self
                .payload
                .channels
                .iter()
                .any(|record| record.channel_id == candidate)
            {
                return candidate;
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        format!("urn:uuid:{}-{nanos}", generate_uuid_v4().replace('-', ""))
    }

    fn find_record(&self, predicate: impl Fn(&IdentityRecord) -> bool) -> Option<&IdentityRecord> {
        self.payload
            .channels
            .iter()
            .find(|record| predicate(record))
    }

    /// Retires a channel identity with a tombstone and an audit event.
    pub fn retire(
        output_dir: &Path,
        channel_id: &str,
        reason: &str,
        approved_by: Option<&str>,
        replaced_by: Option<&str>,
    ) -> Result<IdentityRecord> {
        let root = Self::default_root(output_dir);
        let mut registry = Self::lock_and_load(&root)?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let record = registry
            .payload
            .channels
            .iter_mut()
            .find(|record| record.channel_id == channel_id)
            .with_context(|| format!("unknown channel_id {channel_id}"))?;
        record.tombstone = Some(Tombstone {
            retired_at: now.clone(),
            reason: reason.to_string(),
            replaced_by: replaced_by.map(ToOwned::to_owned),
            approved_by: approved_by.map(ToOwned::to_owned),
        });
        record.updated_at = now.clone();
        let retired = record.clone();
        registry.pending_audit.push(AuditEvent {
            at: now,
            action: "tombstone".to_string(),
            channel_key: retired.legacy_channel_keys.first().cloned(),
            channel_id: Some(channel_id.to_string()),
            detail: Some(reason.to_string()),
        });
        registry.save_unlocked()?;
        Ok(retired)
    }

    /// Persists the registry atomically with a bumped revision.
    pub fn save(&mut self) -> Result<()> {
        self.save_unlocked()
    }

    fn save_unlocked(&mut self) -> Result<()> {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        self.payload.schema = IDENTITY_REGISTRY_SCHEMA.to_string();
        self.payload.revision = self.payload.revision.saturating_add(1);
        self.payload.updated_at = now;
        self.checksum = payload_checksum(&self.payload);
        let document = IdentityDocument {
            payload: self.payload.clone(),
            checksum: self.checksum.clone(),
        };
        fs::create_dir_all(&self.root)
            .with_context(|| format!("failed to create identity dir {}", self.root.display()))?;
        let bytes = serde_json::to_vec_pretty(&document)?;
        write_restricted_atomic(&Self::path_in(&self.root), &bytes)?;
        self.flush_audit()?;
        Ok(())
    }

    fn flush_audit(&mut self) -> Result<()> {
        if self.pending_audit.is_empty() {
            return Ok(());
        }
        let path = self.root.join(IDENTITY_AUDIT_FILE);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open identity audit log {}", path.display()))?;
        for event in self.pending_audit.drain(..) {
            let line = serde_json::to_string(&event)?;
            writeln!(file, "{line}")?;
        }
        file.sync_all()
            .with_context(|| format!("failed to sync identity audit log {}", path.display()))?;
        Ok(())
    }

    fn lock_and_load(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)
            .with_context(|| format!("failed to create identity dir {}", root.display()))?;
        let lock_path = root.join(IDENTITY_LOCK_FILE);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open identity lock {}", lock_path.display()))?;
        lock_exclusive(&lock_file)?;
        let registry = Self::load_at(root)?;
        // The lock is released when `lock_file` is dropped; to keep it alive
        // across the caller's save we leak it into the registry struct.
        let registry = registry.with_lock(lock_file);
        Ok(registry)
    }

    fn with_lock(mut self, lock: File) -> Self {
        self.lock = Some(lock);
        self
    }

    /// Applies observations under the registry file lock and persists the
    /// result atomically. Returns the assignment map and audit metadata.
    pub fn apply_update(
        output_dir: &Path,
        observations: &[ChannelObservation],
    ) -> Result<UpdateIdentityResult> {
        let root = Self::default_root(output_dir);
        let mut registry = Self::lock_and_load(&root)?;
        let first_run = registry.payload.channels.is_empty() && registry.payload.revision == 0;
        let mut result = registry.apply_observations(observations, first_run);
        registry.save_unlocked()?;
        result.revision = registry.payload.revision;
        result.checksum = registry.checksum.clone();
        result.record_count = registry.payload.channels.len();
        result.migrated = first_run;
        Ok(result)
    }

    /// Migrates an existing catalog snapshot into the identity registry.
    ///
    /// This is the explicit migration path from the current catalog/channel
    /// information; running it on a fresh registry mints one opaque id per
    /// unambiguous channel and records the old channel key and legacy
    /// candidate ids as aliases.
    pub fn migrate_from_observations(
        output_dir: &Path,
        observations: &[ChannelObservation],
    ) -> Result<UpdateIdentityResult> {
        Self::apply_update(output_dir, observations)
    }
}

impl Default for IdentityRegistry {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            payload: IdentityPayload::default(),
            checksum: payload_checksum(&IdentityPayload::default()),
            pending_audit: Vec::new(),
            lock: None,
        }
    }
}

fn decide(matches: &[(usize, MatchStrength)], claimants: &[Vec<(usize, MatchStrength)>]) -> Choice {
    if matches.is_empty() {
        return Choice::NoMatch;
    }
    if matches.len() == 1 {
        return Choice::One(matches[0].0, matches[0].1);
    }
    let strong: Vec<(usize, MatchStrength)> = matches
        .iter()
        .copied()
        .filter(|(_, strength)| *strength == MatchStrength::Strong)
        .collect();
    // A unique strong match (same legacy channel key, or same name plus
    // overlapping sources) wins even when weaker rename-suspect claimants
    // exist; the claimant check in the caller decides whether a competing
    // strong claimant turns this into a split-confirmation record.
    let _ = claimants;
    if strong.len() == 1 {
        return Choice::One(strong[0].0, MatchStrength::Strong);
    }
    Choice::MergeOrAmbiguous
}

fn observation_aliases(observation: &ChannelObservation) -> Vec<String> {
    // Identity matching deliberately uses only the channel's own name. The
    // display `primary` name comes from the user alias table (alias.txt),
    // which may intentionally merge display aliases between channels that
    // must stay distinct identities (for example 凤凰卫视 vs 凤凰中文).
    let normalized = normalize_alias(&observation.name);
    if normalized.is_empty() {
        Vec::new()
    } else {
        vec![normalized]
    }
}

/// Normalizes a channel name into an alias key.
pub fn normalize_alias(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '\u{3000}')
        .flat_map(|character| character.to_lowercase())
        .collect()
}

/// Computes the checksum of an identity payload.
pub fn payload_checksum(payload: &IdentityPayload) -> String {
    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))
}

#[cfg(unix)]
fn lock_exclusive(file: &File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to lock identity registry");
    }
    Ok(())
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &File) -> Result<()> {
    Ok(())
}

/// Ensures the audit log is flushed and the lock released on drop.
impl Drop for IdentityRegistry {
    fn drop(&mut self) {
        if let Some(file) = self.lock.take() {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
            drop(file);
        }
    }
}

/// Returns the legacy channel keys grouped by candidate id, used by tests and
/// operator tooling to inspect collisions.
pub fn candidate_id_owners(records: &[IdentityRecord]) -> BTreeMap<String, Vec<String>> {
    let mut owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for record in records {
        for id in &record.legacy_candidate_ids {
            owners
                .entry(id.clone())
                .or_default()
                .push(record.channel_id.clone());
        }
    }
    owners
}

/// Returns the set of candidate ids that are claimed by more than one channel.
pub fn ambiguous_candidate_ids(records: &[IdentityRecord]) -> HashSet<String> {
    candidate_id_owners(records)
        .into_iter()
        .filter(|(_, owners)| owners.len() > 1)
        .map(|(id, _)| id)
        .collect()
}
