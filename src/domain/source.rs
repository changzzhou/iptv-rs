//! Candidate source model.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Where a candidate URL came from. M2 populates only the first two variants,
/// while the remaining variants reserve the shape for M3 aggregation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOrigin {
    Hls,
    Candidates,
    Local,
    Whitelist,
    Subscribe,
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
