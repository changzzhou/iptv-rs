//! Generation manifest and pointer schemas.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::identity::IdentitySnapshotMeta;
use crate::secrets::SecretStoreMeta;

/// Schema identifier for `manifest.v1.json`.
pub const GENERATION_MANIFEST_SCHEMA: &str = "generation-manifest@1";
/// Schema identifier for `output/current.json`.
pub const GENERATION_POINTER_SCHEMA: &str = "generation-pointer@1";
/// Sub-directory holding immutable generations.
pub const GENERATIONS_DIR: &str = "generations";
/// JSON pointer file atomically replaced after a generation is fully fsynced.
pub const POINTER_FILE: &str = "current.json";
/// Manifest file name inside each generation directory.
pub const MANIFEST_FILE: &str = "manifest.v1.json";
/// Number of recently committed generations to retain (current + previous).
pub const DEFAULT_RETAIN_GENERATIONS: usize = 3;

/// SHA-256 and byte size of one generation file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChecksum {
    pub sha256: String,
    pub size: u64,
}

/// One compatibility mirror file written to the output root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorSpec {
    /// Path relative to the generation directory and to the output root.
    pub path: String,
    /// Whether `{{secret:...}}` placeholders must be expanded from the
    /// restricted secret store when mirroring.
    pub expand_secrets: bool,
}

/// Named artifact paths inside the generation (all relative).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationArtifacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_txt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_m3u: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_txt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_m3u: Option<String>,
    #[serde(default)]
    pub family_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_pool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_metadata: Option<String>,
}

/// Immutable manifest written into `generations/<run_id>/manifest.v1.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationManifest {
    pub schema: String,
    pub run_id: String,
    pub sequence: u64,
    /// Display timestamp used for output text (config time zone).
    pub created_at: String,
    /// UTC RFC 3339 timestamp when the generation was assembled.
    pub generated_at: String,
    pub channels: usize,
    pub candidates: usize,
    pub selected_candidates: usize,
    /// Every file in the generation mapped to its checksum.
    pub files: BTreeMap<String, FileChecksum>,
    /// Files mirrored to the output root for legacy consumers.
    pub mirror: Vec<MirrorSpec>,
    pub artifacts: GenerationArtifacts,
    pub secret_store: SecretStoreMeta,
    pub identity: IdentitySnapshotMeta,
    /// SHA-256 over this manifest with `checksum` set to the empty string.
    pub checksum: String,
}

impl GenerationManifest {
    /// Computes the manifest checksum.
    pub fn compute_checksum(&self) -> String {
        let mut copy = self.clone();
        copy.checksum.clear();
        let bytes = serde_json::to_vec(&copy).unwrap_or_default();
        format!("sha256:{}", hex::encode(sha2::Sha256::digest(&bytes)))
    }

    /// Recomputes and verifies the manifest checksum.
    pub fn verify_checksum(&self) -> bool {
        !self.checksum.is_empty() && self.checksum == self.compute_checksum()
    }
}

/// Atomically replaced pointer at `output/current.json`.
///
/// The pointer is a JSON manifest (not a symlink) so it can be swapped with a
/// single `rename` on every filesystem and records the previous committed run
/// for fallback when the newest generation is corrupt or incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationPointer {
    pub schema: String,
    pub run_id: String,
    pub manifest_checksum: String,
    pub committed_at: String,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_run_id: Option<String>,
}
