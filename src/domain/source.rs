//! Candidate source model.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Where a candidate URL came from. M2 populates only the first two variants,
/// while the remaining variants reserve the shape for M3 aggregation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOrigin {
    Hls,
    Candidates,
    Local,
    Whitelist,
    Subscribe,
}

impl SourceOrigin {
    /// Returns the stable lower-case name used in logs and public metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Candidates => "candidates",
            Self::Local => "local",
            Self::Whitelist => "whitelist",
            Self::Subscribe => "subscribe",
        }
    }
}

/// Minimal media metadata persisted by `update` and used by the relay to make
/// conservative per-channel copy/normalize decisions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// H.264/H.265 profile label (`baseline`, `main`, `high`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_profile: Option<String>,
    /// H.264/H.265 level label (`3.1`, `4.0`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_level: Option<String>,
    /// Pixel format (`yuv420p`, `yuv420p10le`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pix_fmt: Option<String>,
    /// Luma bit depth (8, 10, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    /// Whether the encoded stream contains B-frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b_frames: Option<bool>,
    /// Closed GOP / keyframe interval in frames when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gop_frames: Option<u32>,
    /// Video bitrate in kbps when reported by ffprobe or the HLS manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_bitrate_kbps: Option<u32>,
    /// Audio bitrate in kbps when reported by ffprobe or the HLS manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_bitrate_kbps: Option<u32>,
    /// Audio sample rate in Hz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    /// Audio channel count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<u8>,
}

impl SourceMetadata {
    /// Returns true when this source has enough stable video metadata for the
    /// auto-copy compatibility check.
    pub fn has_complete_video_info(&self) -> bool {
        self.video_codec
            .as_deref()
            .is_some_and(|codec| !codec.trim().is_empty())
            && self.width.is_some_and(|width| width > 0)
            && self.height.is_some_and(|height| height > 0)
            && self.fps.is_some_and(|fps| fps.is_finite() && fps > 0.0)
    }

    /// Returns a canonical H.264 family name (`h264`) for H.264/AVC codec
    /// spellings, or a lower-case canonical name for other codecs.
    pub fn canonical_video_codec(&self) -> Option<String> {
        self.video_codec
            .as_deref()
            .map(str::trim)
            .filter(|codec| !codec.is_empty())
            .map(|codec| {
                let lower = codec.to_ascii_lowercase();
                if lower == "h264"
                    || lower == "avc"
                    || lower.starts_with("avc1")
                    || lower.starts_with("avc3")
                {
                    "h264".to_string()
                } else if lower == "hevc"
                    || lower == "h265"
                    || lower.starts_with("hev1")
                    || lower.starts_with("hvc1")
                {
                    "hevc".to_string()
                } else {
                    lower
                }
            })
    }
}

/// One playable source candidate for a channel.
#[derive(Debug, Clone)]
pub struct CandidateSource {
    /// Legacy `stable_result_id`, used by `/hls/<id>.m3u8` and `/hls/<id>.ts`.
    pub id: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub origin: SourceOrigin,
    pub metadata: SourceMetadata,
}

impl CandidateSource {
    /// Converts stored headers into the pair form accepted by `stable_result_id`.
    pub fn header_pairs(&self) -> Vec<(String, Option<String>)> {
        self.headers
            .iter()
            .map(|(key, value)| (key.clone(), Some(value.clone())))
            .collect()
    }
}

/// Schema identifier for `data/candidate-pool.v1.json`.
pub const CANDIDATE_POOL_SCHEMA: &str = "candidate-pool@1";

/// Public, secret-free candidate record persisted inside a generation.
///
/// Raw upstream URLs and headers never appear here: the record only carries
/// the canonical public URL, a redacted display URL, a URL hash, a
/// `secret_ref` into the restricted secret store and public fingerprints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateRecord {
    /// Legacy `stable_result_id`, also used as the legacy `/hls/<id>` alias.
    pub candidate_id: String,
    /// Legacy result id (kept explicit for clarity in public metadata).
    pub legacy_id: String,
    /// Canonical public relay URL for the candidate's channel.
    pub public_url: String,
    /// Legacy relay URL `/hls/<candidate_id>.m3u8`.
    pub legacy_url: String,
    /// `sha256:<hex>` of the raw upstream URL (including credentials).
    pub url_hash: String,
    /// Display form with userinfo/query/fragment removed.
    pub url_display: String,
    /// Reference into the restricted secret store (`cand:<candidate_id>`).
    pub secret_ref: String,
    pub origin: SourceOrigin,
    /// Literal address family of the upstream host (`ipv4` / `ipv6`).
    pub literal_family: String,
    /// Observed transport families; Gate A records the literal family only.
    #[serde(default)]
    pub transport_families: Vec<String>,
    /// Stable source fingerprint (`sha256:<hex>` over URL and headers).
    pub fingerprint: String,
    /// Header names only (values stay in the secret store).
    #[serde(default)]
    pub header_names: Vec<String>,
    /// Whether this candidate is usable as a source.
    #[serde(default)]
    pub selectable: bool,
    /// Reason the candidate was filtered or not published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_reason: Option<String>,
    /// Legacy Top-N publication rank (`None` when not published).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_rank: Option<usize>,
    /// Update pipeline status (`valid`, `filtered_speed`, ...).
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub metadata: SourceMetadata,
    #[serde(default)]
    pub delay_ms: i64,
    #[serde(default)]
    pub speed_mib_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_info: Option<String>,
}

/// Per-channel section of `candidate-pool.v1.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelCandidatePool {
    /// Legacy internal channel key (`stable_channel_id(category, name)`).
    pub channel_key: String,
    /// Opaque canonical channel id from the identity registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    pub name: String,
    pub category: String,
    #[serde(default)]
    pub primary: String,
    #[serde(default)]
    pub normalized: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    /// Complete deduplicated candidate pool (every candidate, not just Top N).
    #[serde(default)]
    pub candidates: Vec<CandidateRecord>,
    /// Legacy published Top-N candidate ids in output order.
    #[serde(default)]
    pub selected_candidate_ids: Vec<String>,
}

/// Complete candidate pool persisted as `data/candidate-pool.v1.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidatePool {
    pub schema: String,
    pub run_id: String,
    pub generated_at: String,
    #[serde(default)]
    pub channels: Vec<ChannelCandidatePool>,
}
