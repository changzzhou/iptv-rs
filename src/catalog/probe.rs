//! Optional `check-config --probe` support using reqwest and m3u8-rs.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;

use crate::catalog::Catalog;
use crate::domain::source::CandidateSource;
use crate::secrets::{display_url, redact_text, url_hash};

const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;

/// Result of fetching and parsing one candidate HLS playlist.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub channel: String,
    pub id: String,
    /// Redacted display URL (no userinfo, query or fragment).
    pub url: String,
    pub url_hash: String,
    pub status: Option<u16>,
    pub playlist_kind: Option<String>,
    pub segments: Option<usize>,
    pub error: Option<String>,
}

/// Probes every candidate in catalog order. This is opt-in and read-only.
pub async fn probe_catalog(catalog: &Catalog) -> Vec<ProbeResult> {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            let message = format!("failed to build HTTP client: {error}");
            return catalog
                .channels()
                .iter()
                .flat_map(|channel| {
                    let message = message.clone();
                    channel.candidates.iter().map(move |candidate| ProbeResult {
                        channel: channel.name.clone(),
                        id: candidate.id.clone(),
                        url: display_url(&candidate.url),
                        url_hash: url_hash(&candidate.url),
                        status: None,
                        playlist_kind: None,
                        segments: None,
                        error: Some(message.clone()),
                    })
                })
                .collect();
        }
    };

    let mut results = Vec::new();
    for channel in catalog.channels() {
        for candidate in &channel.candidates {
            results.push(probe_candidate(&client, &channel.name, candidate).await);
        }
    }
    results
}

async fn probe_candidate(
    client: &reqwest::Client,
    channel: &str,
    candidate: &CandidateSource,
) -> ProbeResult {
    let mut result = ProbeResult {
        channel: channel.to_string(),
        id: candidate.id.clone(),
        url: display_url(&candidate.url),
        url_hash: url_hash(&candidate.url),
        status: None,
        playlist_kind: None,
        segments: None,
        error: None,
    };
    let response = match client
        .get(&candidate.url)
        .headers(headers(candidate))
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            result.error = Some(redact_text(&error.to_string()));
            return result;
        }
    };
    result.status = Some(response.status().as_u16());
    if !response.status().is_success() {
        result.error = Some(format!("HTTP {}", response.status()));
        return result;
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_PLAYLIST_BYTES as u64)
    {
        result.error = Some(format!("playlist exceeds {MAX_PLAYLIST_BYTES} bytes"));
        return result;
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            result.error = Some(redact_text(&error.to_string()));
            return result;
        }
    };
    if bytes.len() > MAX_PLAYLIST_BYTES {
        result.error = Some(format!("playlist exceeds {MAX_PLAYLIST_BYTES} bytes"));
        return result;
    }
    match m3u8_rs::parse_playlist(&bytes) {
        Ok((_, m3u8_rs::Playlist::MasterPlaylist(playlist))) => {
            result.playlist_kind = Some("master".to_string());
            result.segments = Some(playlist.variants.len());
        }
        Ok((_, m3u8_rs::Playlist::MediaPlaylist(playlist))) => {
            result.playlist_kind = Some("media".to_string());
            result.segments = Some(playlist.segments.len());
        }
        Err(error) => {
            result.error = Some(format!("invalid HLS playlist: {error:?}"));
        }
    }
    result
}

fn headers(candidate: &CandidateSource) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (key, value) in &candidate.headers {
        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(name, value);
    }
    headers
}
