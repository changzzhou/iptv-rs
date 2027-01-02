//! Subscription speed probing, HLS playlist analysis and optional ffprobe metadata.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use super::config::{Resolution, SpeedTestMode, UpdateConfig};
use super::model::{ChannelPlan, TestStatus, UpdateCandidate, apply_quality_filters};

const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024;
const DOWNLOAD_WINDOW: Duration = Duration::from_secs(2);
const HEAD_TIMEOUT: Duration = Duration::from_secs(3);
const AD_MARKERS: &[&str] = &[
    "no_signal",
    "advertisement",
    "default_video",
    "cctv_off",
    "/ad/",
    "_ad.",
];

/// Runs speed tests for every channel according to `full`, `quick` or `manual`.
pub async fn run_speed_tests(channels: &mut [ChannelPlan], config: &UpdateConfig) -> Result<()> {
    if config.mode == SpeedTestMode::Manual {
        return Ok(());
    }

    let timeout = Duration::from_secs_f64(config.speed_test_timeout);
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .context("failed to build speed-test HTTP client")?;
    let config = Arc::new(config.clone());
    let semaphore = Arc::new(Semaphore::new(config.concurrency.max(1)));

    match config.mode {
        SpeedTestMode::Full => {
            run_full_tests(channels, client, config, semaphore).await?;
        }
        SpeedTestMode::Quick => {
            run_quick_tests(channels, client, config, semaphore).await?;
        }
        SpeedTestMode::Manual => {}
    }
    Ok(())
}

async fn run_full_tests(
    channels: &mut [ChannelPlan],
    client: reqwest::Client,
    config: Arc<UpdateConfig>,
    semaphore: Arc<Semaphore>,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    for (channel_index, channel) in channels.iter().enumerate() {
        for (candidate_index, candidate) in channel.candidates.iter().enumerate() {
            if candidate.is_special() {
                continue;
            }
            let candidate = candidate.clone();
            let client = client.clone();
            let config = config.clone();
            let semaphore = semaphore.clone();
            tasks.spawn(async move {
                let _permit = semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("speed-test semaphore must stay open");
                let mut candidate = candidate;
                measure_candidate(&client, &mut candidate, &config).await;
                (channel_index, candidate_index, candidate)
            });
        }
    }

    while let Some(result) = tasks.join_next().await {
        let (channel_index, candidate_index, candidate) =
            result.context("speed-test worker task failed")?;
        channels[channel_index].candidates[candidate_index] = candidate;
    }
    Ok(())
}

async fn run_quick_tests(
    channels: &mut [ChannelPlan],
    client: reqwest::Client,
    config: Arc<UpdateConfig>,
    semaphore: Arc<Semaphore>,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    for (channel_index, channel) in channels.iter().enumerate() {
        if !channel
            .candidates
            .iter()
            .any(|candidate| !candidate.is_special())
        {
            continue;
        }
        let candidates = channel.candidates.clone();
        let client = client.clone();
        let config = config.clone();
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let target = config.quick_target();
            let mut valid_count = 0usize;
            let mut measured = Vec::new();
            for (candidate_index, mut candidate) in candidates.into_iter().enumerate() {
                if candidate.is_special() {
                    continue;
                }
                let _permit = semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("speed-test semaphore must stay open");
                measure_candidate(&client, &mut candidate, &config).await;
                apply_quality_filters(std::slice::from_mut(&mut candidate), &config);
                if candidate.valid {
                    valid_count += 1;
                }
                measured.push((candidate_index, candidate));
                if valid_count >= target {
                    break;
                }
            }
            (channel_index, measured)
        });
    }

    while let Some(result) = tasks.join_next().await {
        let (channel_index, measured) = result.context("quick speed-test worker failed")?;
        for (candidate_index, candidate) in measured {
            channels[channel_index].candidates[candidate_index] = candidate;
        }
    }
    Ok(())
}

async fn measure_candidate(
    client: &reqwest::Client,
    candidate: &mut UpdateCandidate,
    config: &UpdateConfig,
) {
    candidate.tested = true;
    candidate.delay_ms = -1;
    candidate.speed_mib_s = 0.0;
    candidate.valid = false;

    if !candidate.url.starts_with("http://") && !candidate.url.starts_with("https://") {
        // Multicast/RTMP URLs are not HTTP speed probes. Keep them playable for
        // local/manual catalogs with a high synthetic score.
        candidate.delay_ms = 1;
        candidate.speed_mib_s = 1_000_000.0;
        candidate.status = TestStatus::Valid;
        candidate.valid = true;
        return;
    }

    let deadline = Instant::now() + Duration::from_secs_f64(config.speed_test_timeout);
    let headers = request_headers(&candidate.headers);
    let mut hls_hint = is_hls_url(&candidate.url);
    let head_timeout = deadline
        .saturating_duration_since(Instant::now())
        .min(HEAD_TIMEOUT);
    if !head_timeout.is_zero() {
        if let Ok(Ok(response)) = timeout_at(
            deadline,
            client
                .head(&candidate.url)
                .headers(headers.clone())
                .timeout(head_timeout)
                .send(),
        )
        .await
        {
            if is_hls_content_type(response.headers()) {
                hls_hint = true;
            }
        }
    }

    let request_start = Instant::now();
    let response = match timeout_at(
        deadline,
        client.get(&candidate.url).headers(headers.clone()).send(),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.is_timeout() => {
            candidate.status = TestStatus::Timeout;
            return;
        }
        Ok(Err(_)) => {
            candidate.status = TestStatus::Unreachable;
            return;
        }
        Err(_) => {
            candidate.status = TestStatus::Timeout;
            return;
        }
    };
    if !response.status().is_success() {
        candidate.status = TestStatus::Unreachable;
        return;
    }

    let response_is_hls = hls_hint || is_hls_content_type(response.headers());
    let final_url = response.url().clone();
    let delay_ms = request_start.elapsed().as_millis() as i64;

    if response_is_hls {
        match read_playlist_response(response, deadline).await {
            Ok(bytes) => {
                let status = measure_playlist_bytes(
                    client, candidate, config, final_url, bytes, &headers, deadline,
                )
                .await;
                apply_final_measurement(candidate, status);
            }
            Err(status) => {
                candidate.status = status;
            }
        }
        return;
    }

    // A manifest can omit both the Content-Type and .m3u8 suffix. Peek at the
    // first chunk so it is still recognized as HLS rather than downloaded as a
    // multi-megabyte direct stream.
    let mut response = response;
    let first_chunk = match timeout_at(deadline, response.chunk()).await {
        Ok(Ok(Some(chunk))) => chunk,
        Ok(Ok(None)) => {
            candidate.status = TestStatus::Unreachable;
            return;
        }
        Ok(Err(_)) | Err(_) => {
            candidate.status = TestStatus::Timeout;
            return;
        }
    };

    if looks_like_playlist(&first_chunk) {
        let mut bytes = first_chunk.to_vec();
        match read_remaining_playlist(&mut response, &mut bytes, deadline).await {
            Ok(()) => {
                let status = measure_playlist_bytes(
                    client, candidate, config, final_url, bytes, &headers, deadline,
                )
                .await;
                apply_final_measurement(candidate, status);
            }
            Err(status) => candidate.status = status,
        }
        return;
    }

    let mut total_bytes = first_chunk.len() as u64;
    let mut timeout_seen = false;
    let direct_deadline = deadline.min(request_start + DOWNLOAD_WINDOW);
    while total_bytes < MAX_DOWNLOAD_BYTES {
        if Instant::now() >= direct_deadline {
            break;
        }
        match timeout_at(direct_deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                total_bytes += chunk.len() as u64;
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) => {
                timeout_seen = true;
                break;
            }
            Err(_) => {
                timeout_seen = true;
                break;
            }
        }
    }
    if total_bytes == 0 {
        candidate.status = if timeout_seen {
            TestStatus::Timeout
        } else {
            TestStatus::Unreachable
        };
        return;
    }
    let elapsed = request_start.elapsed().as_secs_f64().max(0.001);
    candidate.delay_ms = delay_ms;
    candidate.speed_mib_s = total_bytes as f64 / elapsed / 1_048_576.0;
    candidate.status = TestStatus::Valid;
    candidate.valid = true;

    if candidate.resolution.is_none() && should_probe(candidate.speed_mib_s, config) {
        probe_with_ffprobe(client, candidate, config, &final_url, &headers, deadline).await;
    }
    candidate.status = TestStatus::Valid;
    candidate.valid = true;
}

fn apply_final_measurement(candidate: &mut UpdateCandidate, status: TestStatus) {
    candidate.status = status;
    candidate.valid = status == TestStatus::Valid;
}

async fn read_playlist_response(
    mut response: reqwest::Response,
    deadline: Instant,
) -> std::result::Result<Vec<u8>, TestStatus> {
    let mut bytes = Vec::new();
    read_remaining_playlist(&mut response, &mut bytes, deadline).await?;
    Ok(bytes)
}

async fn read_remaining_playlist(
    response: &mut reqwest::Response,
    bytes: &mut Vec<u8>,
    deadline: Instant,
) -> std::result::Result<(), TestStatus> {
    while bytes.len() <= MAX_PLAYLIST_BYTES {
        match timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > MAX_PLAYLIST_BYTES {
                    return Err(TestStatus::Unreachable);
                }
            }
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(_)) => return Err(TestStatus::Unreachable),
            Err(_) => return Err(TestStatus::Timeout),
        }
    }
    Err(TestStatus::Unreachable)
}

async fn fetch_playlist_bytes(
    client: &reqwest::Client,
    url: &reqwest::Url,
    headers: &HeaderMap,
    deadline: Instant,
) -> std::result::Result<Vec<u8>, TestStatus> {
    let response = match timeout_at(
        deadline,
        client.get(url.clone()).headers(headers.clone()).send(),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.is_timeout() => return Err(TestStatus::Timeout),
        Ok(Err(_)) | Err(_) => return Err(TestStatus::Unreachable),
    };
    if !response.status().is_success() {
        return Err(TestStatus::Unreachable);
    }
    read_playlist_response(response, deadline).await
}

async fn measure_playlist_bytes(
    client: &reqwest::Client,
    candidate: &mut UpdateCandidate,
    config: &UpdateConfig,
    playlist_url: reqwest::Url,
    initial_bytes: Vec<u8>,
    headers: &HeaderMap,
    deadline: Instant,
) -> TestStatus {
    let mut current_url = playlist_url;
    let mut bytes = initial_bytes;

    for _ in 0..3 {
        let playlist = match m3u8_rs::parse_playlist(&bytes) {
            Ok((_, playlist)) => playlist,
            Err(_) => return TestStatus::Unreachable,
        };
        match playlist {
            m3u8_rs::Playlist::MasterPlaylist(master) => {
                let Some(best) = master
                    .variants
                    .into_iter()
                    .max_by_key(|variant| variant.bandwidth)
                else {
                    return TestStatus::Unreachable;
                };
                if let Some(resolution) = best.resolution {
                    candidate.resolution = Some(Resolution {
                        width: resolution.width,
                        height: resolution.height,
                    });
                }
                if let Some(frame_rate) = best.frame_rate {
                    candidate.fps = Some(frame_rate);
                }
                if let Some(codecs) = best.codecs.as_deref() {
                    set_codecs_from_attribute(candidate, codecs);
                }
                // HLS BANDWIDTH is an upper bound on the variant bitrate; keep
                // it as a fallback until ffprobe reports the actual stream.
                if candidate.video_bitrate_kbps.is_none() && best.bandwidth > 0 {
                    candidate.video_bitrate_kbps =
                        Some(u32::try_from(best.bandwidth / 1000).unwrap_or(u32::MAX));
                }
                let next_url = match current_url.join(&best.uri) {
                    Ok(url) => url,
                    Err(_) => return TestStatus::Unreachable,
                };
                bytes = match fetch_playlist_bytes(client, &next_url, headers, deadline).await {
                    Ok(bytes) => bytes,
                    Err(status) => return status,
                };
                current_url = next_url;
            }
            m3u8_rs::Playlist::MediaPlaylist(media) => {
                if config.open_filter_ad && is_ad_playlist(&bytes, &media.segments, media.end_list)
                {
                    return TestStatus::FilteredAd;
                }
                let range = selected_segment_range(media.segments.len());
                let segment_urls: Vec<reqwest::Url> = media.segments[range]
                    .iter()
                    .filter_map(|segment| current_url.join(&segment.uri).ok())
                    .collect();
                if segment_urls.is_empty() {
                    return TestStatus::Unreachable;
                }

                let stats =
                    download_selected_segments(client, &segment_urls, headers, deadline).await;
                let (bytes, elapsed, delay_ms) = match stats {
                    Ok(stats) => stats,
                    Err(status) => return status,
                };
                if bytes == 0 || elapsed <= 0.0 {
                    return TestStatus::Unreachable;
                }
                candidate.delay_ms = delay_ms;
                candidate.speed_mib_s = bytes as f64 / elapsed / 1_048_576.0;

                if candidate.resolution.is_none() && should_probe(candidate.speed_mib_s, config) {
                    probe_with_ffprobe(client, candidate, config, &current_url, headers, deadline)
                        .await;
                }
                return TestStatus::Valid;
            }
        }
    }
    TestStatus::Unreachable
}

async fn download_selected_segments(
    client: &reqwest::Client,
    urls: &[reqwest::Url],
    headers: &HeaderMap,
    deadline: Instant,
) -> std::result::Result<(u64, f64, i64), TestStatus> {
    let mut stats = Vec::new();
    if urls.len() >= 2 {
        let (left, right) = tokio::join!(
            download_segment(client, &urls[0], headers, deadline),
            download_segment(client, &urls[1], headers, deadline)
        );
        stats.push(left);
        stats.push(right);
    } else {
        for url in urls {
            stats.push(download_segment(client, url, headers, deadline).await);
        }
    }

    let mut total_bytes = 0u64;
    let mut total_elapsed = 0.0f64;
    let mut delay_ms = i64::MAX;
    let mut last_error = TestStatus::Unreachable;
    let mut successes = 0usize;
    for result in stats {
        match result {
            Ok((bytes, elapsed, delay)) => {
                successes += 1;
                total_bytes += bytes;
                total_elapsed += elapsed.max(0.001);
                delay_ms = delay_ms.min(delay);
            }
            Err(status) => last_error = status,
        }
    }
    if successes == 0 {
        return Err(last_error);
    }
    Ok((total_bytes, total_elapsed, delay_ms))
}

async fn download_segment(
    client: &reqwest::Client,
    url: &reqwest::Url,
    headers: &HeaderMap,
    deadline: Instant,
) -> std::result::Result<(u64, f64, i64), TestStatus> {
    let started = Instant::now();
    let response = match timeout_at(
        deadline.min(started + DOWNLOAD_WINDOW),
        client.get(url.clone()).headers(headers.clone()).send(),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.is_timeout() => return Err(TestStatus::Timeout),
        Ok(Err(_)) | Err(_) => return Err(TestStatus::Unreachable),
    };
    if !response.status().is_success() {
        return Err(TestStatus::Unreachable);
    }
    let delay_ms = started.elapsed().as_millis() as i64;
    let request_deadline = deadline.min(started + DOWNLOAD_WINDOW);
    let mut response = response;
    let mut bytes = 0u64;
    while bytes < MAX_DOWNLOAD_BYTES {
        if Instant::now() >= request_deadline {
            break;
        }
        match timeout_at(request_deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => bytes += chunk.len() as u64,
            Ok(Ok(None)) => break,
            Ok(Err(_)) => return Err(TestStatus::Unreachable),
            Err(_) => return Err(TestStatus::Timeout),
        }
    }
    if bytes == 0 {
        return Err(TestStatus::Unreachable);
    }
    Ok((bytes, started.elapsed().as_secs_f64(), delay_ms))
}

async fn probe_with_ffprobe(
    _client: &reqwest::Client,
    candidate: &mut UpdateCandidate,
    config: &UpdateConfig,
    url: &reqwest::Url,
    headers: &HeaderMap,
    deadline: Instant,
) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return;
    }
    let probe_timeout = remaining.min(Duration::from_secs(5));
    let mut command = tokio::process::Command::new(&config.ffprobe_path);
    command.kill_on_drop(true);
    command
        .arg("-v")
        .arg("error")
        .arg("-print_format")
        .arg("json")
        .arg("-show_entries")
        .arg(
            "stream=codec_type,codec_name,profile,level,width,height,pix_fmt,bits_per_raw_sample,\
             avg_frame_rate,r_frame_rate,has_b_frames,bit_rate,sample_rate,channels",
        );
    if !headers.is_empty() {
        let header_block = headers
            .iter()
            .filter_map(|(key, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| format!("{}: {value}\r\n", key.as_str()))
            })
            .collect::<String>();
        if !header_block.is_empty() {
            command.arg("-headers").arg(header_block);
        }
    }
    command.arg(url.as_str());

    let probe_deadline = deadline.min(Instant::now() + probe_timeout);
    let Ok(Ok(output)) = timeout_at(probe_deadline, command.output()).await else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return;
    };
    let Some(streams) = json.get("streams").and_then(serde_json::Value::as_array) else {
        return;
    };
    for stream in streams {
        let codec_type = stream.get("codec_type").and_then(serde_json::Value::as_str);
        let codec_name = stream
            .get("codec_name")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        match codec_type {
            Some("video") => {
                if let (Some(width), Some(height)) = (
                    stream.get("width").and_then(serde_json::Value::as_u64),
                    stream.get("height").and_then(serde_json::Value::as_u64),
                ) {
                    candidate.resolution = Some(Resolution { width, height });
                }
                candidate.fps = stream
                    .get("avg_frame_rate")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_frame_rate)
                    .or_else(|| {
                        stream
                            .get("r_frame_rate")
                            .and_then(serde_json::Value::as_str)
                            .and_then(parse_frame_rate)
                    });
                candidate.video_profile = stream
                    .get("profile")
                    .and_then(serde_json::Value::as_str)
                    .map(crate::hls::ts_validate::canonical_ffprobe_profile);
                candidate.video_level = stream
                    .get("level")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|level| u8::try_from(level).ok())
                    .map(crate::hls::output_profile::level_name);
                candidate.pix_fmt = stream
                    .get("pix_fmt")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned);
                candidate.bit_depth = stream
                    .get("bits_per_raw_sample")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|value| value.trim().parse::<u8>().ok())
                    .or_else(|| {
                        candidate.pix_fmt.as_deref().map(|pix_fmt| match pix_fmt {
                            value if value.contains("10") => 10,
                            value if value.contains("12") => 12,
                            _ => 8,
                        })
                    });
                candidate.b_frames = stream
                    .get("has_b_frames")
                    .and_then(serde_json::Value::as_u64)
                    .map(|count| count > 0);
                candidate.video_bitrate_kbps = stream
                    .get("bit_rate")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(|bps| (bps / 1000) as u32);
                candidate.video_codec = codec_name;
            }
            Some("audio") => {
                candidate.audio_codec = codec_name;
                candidate.audio_sample_rate = stream
                    .get("sample_rate")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|value| value.parse::<u32>().ok());
                candidate.audio_channels = stream
                    .get("channels")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u8::try_from(value).ok());
                candidate.audio_bitrate_kbps = stream
                    .get("bit_rate")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(|bps| (bps / 1000) as u32);
            }
            _ => {}
        }
    }
}

fn should_probe(speed_mib_s: f64, config: &UpdateConfig) -> bool {
    let mapped_min = config
        .resolution_speed_map
        .values()
        .copied()
        .fold(config.min_speed, f64::min);
    speed_mib_s >= mapped_min
}

fn request_headers(headers: &BTreeMap<String, String>) -> HeaderMap {
    let mut result = HeaderMap::new();
    for (key, value) in headers {
        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            continue;
        };
        result.insert(name, value);
    }
    result
}

fn is_hls_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            [
                "application/vnd.apple.mpegurl",
                "application/x-mpegurl",
                "audio/mpegurl",
                "audio/x-mpegurl",
            ]
            .iter()
            .any(|item| value.contains(item))
        })
}

fn is_hls_url(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|url| {
        let path = url.path().to_ascii_lowercase();
        path.ends_with(".m3u8") || path.ends_with(".m3u")
    })
}

fn looks_like_playlist(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take(7)
        .eq(b"#EXTM3U".iter().copied())
}

fn selected_segment_range(length: usize) -> std::ops::Range<usize> {
    if length >= 3 {
        (length - 3)..(length - 1)
    } else {
        length.saturating_sub(2)..length
    }
}

fn is_ad_playlist(bytes: &[u8], segments: &[m3u8_rs::MediaSegment], end_list: bool) -> bool {
    let body = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if AD_MARKERS.iter().any(|marker| body.contains(marker)) {
        return true;
    }
    if segments.iter().any(|segment| {
        let uri = segment.uri.to_ascii_lowercase();
        AD_MARKERS.iter().any(|marker| uri.contains(marker))
    }) {
        return true;
    }
    if end_list {
        let total_duration: f64 = segments
            .iter()
            .map(|segment| f64::from(segment.duration))
            .sum();
        return total_duration <= 90.0;
    }
    false
}

fn set_codecs_from_attribute(candidate: &mut UpdateCandidate, codecs: &str) {
    for codec in codecs
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let lower = codec.to_ascii_lowercase();
        if lower.starts_with("mp4a") || lower.starts_with("ac-3") || lower.starts_with("opus") {
            candidate.audio_codec = Some(codec.to_string());
        } else {
            if let Some((profile, level)) =
                crate::hls::output_profile::parse_avc1_profile_level(codec)
            {
                candidate.video_profile.get_or_insert(profile);
                candidate.video_level.get_or_insert(level);
            }
            candidate.video_codec = Some(codec.to_string());
        }
    }
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/')?;
    let numerator = numerator.parse::<f64>().ok()?;
    let denominator = denominator.parse::<f64>().ok()?;
    if denominator == 0.0 {
        None
    } else {
        Some(numerator / denominator)
    }
}

/// Highest-bandwidth master-playlist variant metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct MasterVariantInfo {
    pub uri: String,
    pub resolution: Option<Resolution>,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
}

/// Resolves the highest-bandwidth variant metadata from a master playlist body.
/// This is public for focused unit tests and diagnostic tooling.
pub fn best_master_variant(bytes: &[u8]) -> Result<MasterVariantInfo> {
    let (_, playlist) = m3u8_rs::parse_playlist(bytes)
        .map_err(|error| anyhow::anyhow!("invalid HLS playlist: {error}"))?;
    let m3u8_rs::Playlist::MasterPlaylist(master) = playlist else {
        anyhow::bail!("playlist is not a master playlist");
    };
    let best = master
        .variants
        .into_iter()
        .max_by_key(|variant| variant.bandwidth)
        .context("master playlist has no variants")?;
    Ok(MasterVariantInfo {
        uri: best.uri,
        resolution: best.resolution.map(|resolution| Resolution {
            width: resolution.width,
            height: resolution.height,
        }),
        frame_rate: best.frame_rate,
        codecs: best.codecs,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        best_master_variant, is_ad_playlist, looks_like_playlist, parse_frame_rate,
        selected_segment_range,
    };

    #[test]
    fn selects_the_two_segments_before_the_tail() {
        assert_eq!(selected_segment_range(4).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(selected_segment_range(3).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(selected_segment_range(2).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(selected_segment_range(1).collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn master_playlist_uses_highest_bandwidth_variant() {
        let playlist = b"#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n\
            low.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=25.0,CODECS=\"avc1.64001f,mp4a.40.2\"\n\
            high.m3u8\n";
        let variant = best_master_variant(playlist).expect("master playlist must parse");
        assert_eq!(variant.uri, "high.m3u8");
        assert_eq!(
            variant.resolution.expect("resolution").to_string(),
            "1920x1080"
        );
        assert_eq!(variant.frame_rate, Some(25.0));
        assert_eq!(variant.codecs.as_deref(), Some("avc1.64001f,mp4a.40.2"));
    }

    #[test]
    fn filters_short_endlist_and_ad_markers() {
        let media = m3u8_rs::MediaPlaylist {
            segments: vec![
                m3u8_rs::MediaSegment {
                    uri: "seg0.ts".to_string(),
                    duration: 10.0,
                    ..Default::default()
                },
                m3u8_rs::MediaSegment {
                    uri: "seg1.ts".to_string(),
                    duration: 10.0,
                    ..Default::default()
                },
            ],
            end_list: true,
            ..Default::default()
        };
        assert!(is_ad_playlist(
            b"#EXTM3U\nseg0.ts\n",
            &media.segments,
            media.end_list
        ));
        assert!(is_ad_playlist(
            b"#EXTM3U\nno_signal/seg0.ts\n",
            &media.segments,
            false
        ));

        let mut long_media = media.clone();
        long_media.segments[0].duration = 60.0;
        long_media.segments[1].duration = 60.0;
        long_media.end_list = true;
        assert!(!is_ad_playlist(
            b"#EXTM3U\n",
            &long_media.segments,
            long_media.end_list
        ));
    }

    #[test]
    fn detects_playlist_prefix_and_frame_rates() {
        assert!(looks_like_playlist(b"\n  #EXTM3U\n"));
        assert!(!looks_like_playlist(b"<html>"));
        assert_eq!(parse_frame_rate("30000/1001"), Some(29.97002997002997));
        assert_eq!(parse_frame_rate("0/0"), None);
    }
}
