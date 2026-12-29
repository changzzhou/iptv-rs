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

/// One playable source candidate for a channel.
#[derive(Debug, Clone)]
pub struct CandidateSource {
    /// Legacy `stable_result_id`, used by `/hls/<id>.m3u8` and `/hls/<id>.ts`.
    pub id: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub origin: SourceOrigin,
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
