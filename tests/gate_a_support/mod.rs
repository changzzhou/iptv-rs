//! Shared Gate A test fixtures: controllable fake HLS origins and a local app.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header as axum_header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use iptv_rs::app::{AppState, serve_with_shutdown};
use iptv_rs::catalog::Catalog;
use iptv_rs::compat::ids::stable_result_id;
use iptv_rs::config::{Settings, TranscodeMode};
use iptv_rs::domain::channel::{ChannelDefinition, ChannelKey};
use iptv_rs::domain::source::{CandidateSource, SourceMetadata, SourceOrigin};
use iptv_rs::hls::copy_cache::{
    CachedCopyCandidate, copy_verify_cache_path, store_copy_verify_cache,
};
use iptv_rs::hls::output_profile::{CopyFingerprint, RationalFps};
use iptv_rs::hls::sequence_state::resolve_state_dir;
use m3u8_rs::{MediaPlaylist, Playlist};
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub const FFMPEG: &str = "/usr/local/bin/ffmpeg";
pub const FFPROBE: &str = "/usr/local/bin/ffprobe";

#[derive(Clone)]
pub struct FakeSource {
    pub segments: Arc<Vec<PathBuf>>,
    pub segment_duration: Duration,
    pub started: Instant,
    pub stalled: Arc<AtomicBool>,
    pub frozen_at: Arc<AtomicUsize>,
    pub fail_http: Arc<AtomicBool>,
    /// Optional forced HTTP status (0 = disabled). Used to simulate a
    /// permanent 404 after a healthy playback session.
    pub fail_status: Arc<AtomicUsize>,
    pub playlist_window: usize,
    pub request_counter: Arc<AtomicUsize>,
    /// Artificial delay for segment GET responses (0 = disabled), used to
    /// prove slow copy pre-verification never blocks the playlist request.
    pub segment_response_delay_ms: Arc<AtomicU64>,
}

impl FakeSource {
    pub fn new(segments: Vec<PathBuf>, playlist_window: usize) -> Self {
        Self {
            segments: Arc::new(segments),
            segment_duration: Duration::from_millis(500),
            started: Instant::now(),
            stalled: Arc::new(AtomicBool::new(false)),
            frozen_at: Arc::new(AtomicUsize::new(0)),
            fail_http: Arc::new(AtomicBool::new(false)),
            fail_status: Arc::new(AtomicUsize::new(0)),
            playlist_window,
            request_counter: Arc::new(AtomicUsize::new(0)),
            segment_response_delay_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn produced(&self) -> usize {
        if self.stalled.load(Ordering::SeqCst) {
            return self.frozen_at.load(Ordering::SeqCst);
        }
        let elapsed = self.started.elapsed().as_secs_f64();
        let step = self.segment_duration.as_secs_f64();
        4 + (elapsed / step) as usize
    }

    pub fn stall(&self) {
        let frozen = self.produced().max(4);
        self.frozen_at.store(frozen, Ordering::SeqCst);
        self.stalled.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.stalled.store(false, Ordering::SeqCst);
    }

    pub fn set_fail_http(&self, fail: bool) {
        self.fail_http.store(fail, Ordering::SeqCst);
    }

    /// Forces every playlist/segment response to the given HTTP status.
    pub fn set_fail_status(&self, status: Option<u16>) {
        self.fail_status
            .store(status.unwrap_or(0) as usize, Ordering::SeqCst);
    }

    fn forced_failure(&self) -> Option<Response> {
        let status = self.fail_status.load(Ordering::SeqCst);
        if status == 0 {
            return None;
        }
        let status = u16::try_from(status)
            .ok()
            .and_then(|code| StatusCode::from_u16(code).ok())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Some(status.into_response())
    }

    pub fn requests(&self) -> usize {
        self.request_counter.load(Ordering::SeqCst)
    }

    pub fn set_segment_response_delay(&self, delay: Duration) {
        let millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.segment_response_delay_ms
            .store(millis, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct FakeState {
    primary: FakeSource,
    backup: FakeSource,
}

pub async fn spawn_fake_hls(
    segments: Vec<PathBuf>,
    playlist_window: usize,
) -> (FakeServer, FakeSource, FakeSource) {
    let primary = FakeSource::new(segments.clone(), playlist_window);
    let backup = FakeSource::new(segments, playlist_window);
    let state = FakeState {
        primary: primary.clone(),
        backup: backup.clone(),
    };
    let app = Router::new()
        .route("/source/:source/index.m3u8", get(fake_playlist))
        .route("/seg/:source/:file", get(fake_segment))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake HLS listener must bind");
    let address = listener
        .local_addr()
        .expect("listener must have an address");
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    let server = FakeServer {
        base_url: format!("http://{address}"),
        shutdown: Some(shutdown_tx),
        join,
    };
    (server, primary, backup)
}

pub struct FakeServer {
    pub base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl FakeServer {
    pub async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
    }
}

async fn fake_playlist(
    State(state): State<FakeState>,
    AxumPath(source): AxumPath<String>,
) -> Response {
    let (source_name, source) = match source.as_str() {
        "primary" => ("primary", state.primary.clone()),
        "backup" => ("backup", state.backup.clone()),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    source.request_counter.fetch_add(1, Ordering::SeqCst);
    if let Some(response) = source.forced_failure() {
        return response;
    }
    if source.fail_http.load(Ordering::SeqCst) {
        let mut response = Response::new(Body::from("upstream unavailable"));
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response.headers_mut().insert(
            axum_header::RETRY_AFTER,
            axum_header::HeaderValue::from_static("2"),
        );
        return response;
    }
    let produced = source.produced();
    let start = produced.saturating_sub(source.playlist_window);
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{start}\n"
    );
    for sequence in start..produced {
        body.push_str(&format!(
            "#EXTINF:{:.3},\n/seg/{source_name}/{sequence}.ts\n",
            source.segment_duration.as_secs_f64(),
        ));
    }
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        axum_header::CONTENT_TYPE,
        axum_header::HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    response
}

async fn fake_segment(
    State(state): State<FakeState>,
    AxumPath((source, file)): AxumPath<(String, String)>,
) -> Response {
    let source = match source.as_str() {
        "primary" => state.primary,
        "backup" => state.backup,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if let Some(response) = source.forced_failure() {
        return response;
    }
    if source.fail_http.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let Some(sequence) = file
        .strip_suffix(".ts")
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if sequence >= source.produced() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let delay_ms = source.segment_response_delay_ms.load(Ordering::SeqCst);
    if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    let path = &source.segments[sequence % source.segments.len()];
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                axum_header::CONTENT_TYPE,
                axum_header::HeaderValue::from_static("video/mp2t"),
            );
            response
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

pub struct RunningApp {
    pub base_url: String,
    pub state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl RunningApp {
    pub async fn start(settings: Settings, catalog: Catalog) -> Self {
        let state = AppState::new(settings, catalog)
            .await
            .expect("app state must initialize");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("app listener must bind");
        let address = listener.local_addr().expect("app listener address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server_state = state.clone();
        let join = tokio::spawn(async move {
            let _ = serve_with_shutdown(listener, server_state, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            base_url: format!("http://{address}"),
            state,
            shutdown: Some(shutdown_tx),
            join,
        }
    }

    pub async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
        self.state.shutdown().await;
    }
}

pub fn generate_source_segments(directory: &Path, video_codec: &str) -> Vec<PathBuf> {
    generate_source_segments_with(directory, video_codec, "160x90", 20, 4)
}

pub fn generate_source_segments_with(
    directory: &Path,
    video_codec: &str,
    size: &str,
    rate: u32,
    duration_seconds: u32,
) -> Vec<PathBuf> {
    let pattern = directory.join("src-%03d.ts");
    let mut command = std::process::Command::new(FFMPEG);
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc=size={size}:rate={rate}"),
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000",
        "-t",
        &duration_seconds.to_string(),
    ]);
    match video_codec {
        "h264" => {
            command.args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "10",
                "-keyint_min",
                "10",
                "-sc_threshold",
                "0",
            ]);
        }
        "mpeg2" => {
            command.args(["-c:v", "mpeg2video", "-q:v", "5", "-g", "10"]);
        }
        other => panic!("unsupported test codec {other}"),
    }
    let output = command
        .args([
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-ac",
            "2",
            "-f",
            "segment",
            "-segment_time",
            "0.5",
            "-segment_format",
            "mpegts",
            "-reset_timestamps",
            "1",
        ])
        .arg(&pattern)
        .output()
        .expect("ffmpeg fixture generation must start");
    assert!(
        output.status.success(),
        "ffmpeg fixture generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut segments: Vec<PathBuf> = std::fs::read_dir(directory)
        .expect("fixture directory must be readable")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "ts"))
        .collect();
    segments.sort();
    assert!(
        segments.len() >= 6,
        "expected at least 6 source segments, got {}",
        segments.len()
    );
    segments
}

pub fn make_channel(
    category: &str,
    name: &str,
    source_urls: Vec<String>,
) -> (ChannelDefinition, Vec<String>) {
    make_channel_with_metadata(
        category,
        name,
        source_urls
            .into_iter()
            .map(|url| (url, BTreeMap::new(), SourceMetadata::default()))
            .collect(),
    )
}

pub fn make_channel_with_metadata(
    category: &str,
    name: &str,
    sources: Vec<(String, BTreeMap<String, String>, SourceMetadata)>,
) -> (ChannelDefinition, Vec<String>) {
    let mut ids = Vec::with_capacity(sources.len());
    let mut candidates = Vec::with_capacity(sources.len());
    for (url, headers, metadata) in sources {
        let header_pairs: Vec<(String, Option<String>)> = headers
            .iter()
            .map(|(key, value)| (key.clone(), Some(value.clone())))
            .collect();
        let id = stable_result_id(&url, header_pairs);
        ids.push(id.clone());
        candidates.push(CandidateSource {
            id,
            url,
            headers,
            origin: SourceOrigin::Hls,
            metadata,
        });
    }
    (
        ChannelDefinition {
            key: ChannelKey::from_names(category, name),
            name: name.to_string(),
            category: category.to_string(),
            candidates,
        },
        ids,
    )
}

pub fn base_settings(output_dir: &Path, transcode_mode: TranscodeMode) -> Settings {
    Settings {
        output_dir: output_dir.to_path_buf(),
        runtime_dir: Some(output_dir.join("runtime")),
        public_url: Some("http://home.lan:28001".to_string()),
        segment_seconds: 0.5,
        holdback_seconds: 1.0,
        startup_min_segments: 4,
        startup_min_publishable_segments: 2,
        startup_holdback_seconds: 0.0,
        playlist_window_seconds: 6.0,
        idle_seconds: 30.0,
        max_streams: 4,
        switch_cooldown_seconds: 0.5,
        max_auto_switches: 3,
        auto_switch_window_seconds: 10.0,
        first_segment_timeout_seconds: 5.0,
        stall_timeout_seconds: 2.0,
        warmup_seconds: 1.0,
        health_window_seconds: 1.5,
        segment_retention_seconds: 1.0,
        failed_session_retention_seconds: 3.0,
        transcode_mode,
        ffmpeg_path: FFMPEG.into(),
        ffprobe_path: FFPROBE.into(),
        input_realtime: true,
        poll_interval_ms: 50,
        startup_timeout_seconds: 15.0,
        reconnect_grace_min_seconds: 1.0,
        reconnect_grace_max_seconds: 2.0,
        reconnect_grace_startup_budget_seconds: 0.0,
        source_recovery_deadline_seconds: 12.0,
        same_source_retries: 3,
        retry_backoff_initial_ms: 100,
        retry_backoff_max_ms: 400,
        playlist_wait_seconds: 1.5,
        failed_idle_retry_initial_seconds: 0.3,
        failed_idle_retry_max_seconds: 2.0,
        ..Settings::default()
    }
}

/// Persistent actual-fingerprint cache path for a test channel actor.
pub fn copy_verify_cache_path_for(settings: &Settings, actor_id: &str) -> PathBuf {
    let state_dir = resolve_state_dir(
        &settings.effective_runtime_dir(),
        settings.state_dir.as_deref(),
    );
    copy_verify_cache_path(&state_dir, actor_id)
}

/// Fingerprint matching the 160x90/20fps H.264 + AAC fixture stream after
/// copy audio normalization. Fields not needed for safety are left unknown.
pub fn test_copy_fingerprint() -> CopyFingerprint {
    CopyFingerprint {
        video_codec: "h264".to_string(),
        video_profile: None,
        video_level: None,
        width: Some(160),
        height: Some(90),
        fps: Some(RationalFps::new(20, 1)),
        pix_fmt: Some("yuv420p".to_string()),
        bit_depth: Some(8),
        b_frames: None,
        gop_frames: None,
        audio_codec: Some("aac_low".to_string()),
        audio_sample_rate: Some(48_000),
        audio_channels: Some(2),
        audio_bitrate_kbps: Some(128),
        video_bitrate_kbps: None,
    }
}

/// Seeds a fresh persistent copy verification cache for auto-mode tests that
/// want the first session to select copy immediately.
pub fn seed_copy_verify_cache(settings: &Settings, actor_id: &str, candidate_ids: &[String]) {
    let state_dir = resolve_state_dir(
        &settings.effective_runtime_dir(),
        settings.state_dir.as_deref(),
    );
    let candidates = candidate_ids
        .iter()
        .map(|candidate_id| CachedCopyCandidate {
            candidate_id: candidate_id.clone(),
            fingerprint: test_copy_fingerprint(),
        })
        .collect();
    store_copy_verify_cache(&state_dir, actor_id, candidates)
        .expect("seed copy verification cache");
}

pub fn parse_media_playlist(bytes: &[u8]) -> MediaPlaylist {
    match m3u8_rs::parse_playlist(bytes) {
        Ok((_, Playlist::MediaPlaylist(playlist))) => playlist,
        Ok((_, Playlist::MasterPlaylist(_))) => panic!("relay returned a master playlist"),
        Err(error) => panic!("relay returned an invalid playlist: {error:?}"),
    }
}

pub fn playlist_sequence_range(playlist: &MediaPlaylist) -> (u64, u64) {
    assert!(
        !playlist.segments.is_empty(),
        "playlist should have segments"
    );
    let last_sequence = playlist.media_sequence
        + u64::try_from(playlist.segments.len() - 1).expect("segment count fits u64");
    (playlist.media_sequence, last_sequence)
}

pub async fn runtime_json(client: &reqwest::Client, base_url: &str) -> Value {
    client
        .get(format!("{base_url}/api/rtmp/runtime"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .expect("runtime request must complete")
        .json::<Value>()
        .await
        .expect("runtime response must be JSON")
}

pub async fn wait_for_playlist_200(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> reqwest::Response {
    let deadline = Instant::now() + timeout;
    loop {
        let response = client
            .get(url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("playlist request must complete");
        let status = response.status();
        if status.as_u16() == StatusCode::OK.as_u16() {
            return response;
        }
        assert_eq!(
            status.as_u16(),
            StatusCode::SERVICE_UNAVAILABLE.as_u16(),
            "playlist request returned unexpected status {status}"
        );
        assert!(
            response.headers().contains_key("retry-after"),
            "503 playlist response must carry Retry-After"
        );
        let _ = response.bytes().await;
        assert!(
            Instant::now() < deadline,
            "playlist never became ready within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn probe_stream(path: &Path) -> (String, String, Option<u64>) {
    let output = tokio::process::Command::new(FFPROBE)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,channels",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await
        .expect("ffprobe must start");
    assert!(
        output.status.success(),
        "ffprobe failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).expect("ffprobe JSON");
    let streams = json["streams"].as_array().expect("streams array");
    let video = streams
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .expect("video stream")
        .clone();
    let audio = streams
        .iter()
        .find(|stream| stream["codec_type"] == "audio")
        .expect("audio stream")
        .clone();
    (
        video["codec_name"].as_str().unwrap_or_default().to_string(),
        audio["codec_name"].as_str().unwrap_or_default().to_string(),
        audio["channels"].as_u64(),
    )
}

pub async fn probe_video(path: &Path) -> Value {
    let output = tokio::process::Command::new(FFPROBE)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,profile,level,width,height,pix_fmt,r_frame_rate,avg_frame_rate,has_b_frames,sample_rate,channels",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await
        .expect("ffprobe must start");
    assert!(
        output.status.success(),
        "ffprobe failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ffprobe JSON")
}

pub async fn decode_check(path: &Path) {
    let output = tokio::process::Command::new(FFMPEG)
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .await
        .expect("ffmpeg decode check must start");
    assert!(
        output.status.success(),
        "ffmpeg could not decode {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Fetches one segment from a playlist URI and writes it to `destination`.
pub async fn fetch_segment(
    client: &reqwest::Client,
    base_url: &str,
    uri: &str,
    destination: &Path,
) -> Vec<u8> {
    let response = client
        .get(format!("{base_url}{uri}"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("segment request");
    assert_eq!(response.status().as_u16(), 200, "segment {uri} status");
    let bytes = response.bytes().await.expect("segment bytes").to_vec();
    std::fs::write(destination, &bytes).expect("write segment");
    bytes
}

pub fn tempdir() -> TempDir {
    tempfile::tempdir().expect("temp dir")
}
