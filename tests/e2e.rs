//! Local end-to-end tests for the M2 relay. No external network or NAS access
//! is used: ffmpeg generates tiny MPEG-TS fixtures and axum serves fake HLS.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use iptv_rs::hls::copy_cache::load_copy_verify_cache;
use m3u8_rs::{MediaPlaylist, Playlist};
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const FFMPEG: &str = "/usr/local/bin/ffmpeg";
const FFPROBE: &str = "/usr/local/bin/ffprobe";

#[derive(Clone)]
struct FakeSource {
    segments: Arc<Vec<PathBuf>>,
    segment_duration: Duration,
    started: Instant,
    stalled: Arc<AtomicBool>,
    frozen_at: Arc<AtomicUsize>,
    playlist_window: usize,
}

impl FakeSource {
    fn new(segments: Vec<PathBuf>, playlist_window: usize) -> Self {
        Self {
            segments: Arc::new(segments),
            segment_duration: Duration::from_millis(500),
            started: Instant::now(),
            stalled: Arc::new(AtomicBool::new(false)),
            frozen_at: Arc::new(AtomicUsize::new(0)),
            playlist_window,
        }
    }

    fn produced(&self) -> usize {
        if self.stalled.load(Ordering::SeqCst) {
            return self.frozen_at.load(Ordering::SeqCst);
        }
        let elapsed = self.started.elapsed().as_secs_f64();
        let step = self.segment_duration.as_secs_f64();
        4 + (elapsed / step) as usize
    }

    fn stall(&self) {
        let frozen = self.produced().max(4);
        self.frozen_at.store(frozen, Ordering::SeqCst);
        self.stalled.store(true, Ordering::SeqCst);
    }

    fn resume(&self) {
        self.stalled.store(false, Ordering::SeqCst);
    }

    fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
struct FakeState {
    primary: FakeSource,
    backup: FakeSource,
}

async fn spawn_fake_hls(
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

struct FakeServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl FakeServer {
    async fn stop(mut self) {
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
    let source_name = match source.as_str() {
        "primary" => "primary",
        "backup" => "backup",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let source = if source_name == "primary" {
        state.primary.clone()
    } else {
        state.backup.clone()
    };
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
    response.headers_mut().insert(
        axum_header::CACHE_CONTROL,
        axum_header::HeaderValue::from_static("no-cache"),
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
    let Some(sequence) = file
        .strip_suffix(".ts")
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if sequence >= source.produced() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = &source.segments[sequence % source.segments.len()];
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                axum_header::CONTENT_TYPE,
                axum_header::HeaderValue::from_static("video/mp2t"),
            );
            response.headers_mut().insert(
                axum_header::CACHE_CONTROL,
                axum_header::HeaderValue::from_static("no-cache"),
            );
            response
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

struct RunningApp {
    base_url: String,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

impl RunningApp {
    async fn start(settings: Settings, catalog: Catalog) -> Self {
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

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
        self.state.shutdown().await;
    }
}

async fn wait_for_playlist_200(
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

fn generate_source_segments(directory: &Path, video_codec: &str) -> Vec<PathBuf> {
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
        "testsrc=size=160x90:rate=20",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000",
        "-t",
        "4",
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

fn make_channel(
    category: &str,
    name: &str,
    source_urls: Vec<String>,
) -> (ChannelDefinition, Vec<String>) {
    let mut ids = Vec::with_capacity(source_urls.len());
    let mut candidates = Vec::with_capacity(source_urls.len());
    for url in source_urls {
        let id = stable_result_id(&url, Vec::<(String, Option<String>)>::new());
        ids.push(id.clone());
        candidates.push(CandidateSource {
            id,
            url,
            headers: BTreeMap::new(),
            origin: SourceOrigin::Hls,
            metadata: SourceMetadata::default(),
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

fn base_settings(output_dir: &Path, transcode_mode: TranscodeMode) -> Settings {
    Settings {
        output_dir: output_dir.to_path_buf(),
        runtime_dir: Some(output_dir.join("runtime")),
        public_url: Some("http://home.lan:28001".to_string()),
        segment_seconds: 0.5,
        holdback_seconds: 1.0,
        startup_min_segments: 4,
        playlist_window_seconds: 6.0,
        idle_seconds: 4.0,
        max_streams: 4,
        switch_cooldown_seconds: 0.5,
        max_auto_switches: 3,
        auto_switch_window_seconds: 10.0,
        first_segment_timeout_seconds: 5.0,
        stall_timeout_seconds: 2.0,
        warmup_seconds: 1.0,
        health_window_seconds: 1.5,
        segment_retention_seconds: 1.0,
        transcode_mode,
        ffmpeg_path: FFMPEG.into(),
        ffprobe_path: FFPROBE.into(),
        input_realtime: true,
        poll_interval_ms: 50,
        startup_timeout_seconds: 15.0,
        ..Settings::default()
    }
}

fn parse_media_playlist(bytes: &[u8]) -> MediaPlaylist {
    match m3u8_rs::parse_playlist(bytes) {
        Ok((_, Playlist::MediaPlaylist(playlist))) => playlist,
        Ok((_, Playlist::MasterPlaylist(_))) => panic!("relay returned a master playlist"),
        Err(error) => panic!("relay returned an invalid playlist: {error:?}"),
    }
}

fn playlist_sequence_range(playlist: &MediaPlaylist) -> (u64, u64) {
    assert!(
        !playlist.segments.is_empty(),
        "playlist should have segments"
    );
    let last_sequence = playlist.media_sequence
        + u64::try_from(playlist.segments.len() - 1).expect("segment count fits u64");
    (playlist.media_sequence, last_sequence)
}

async fn runtime_json(client: &reqwest::Client, base_url: &str) -> Value {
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

async fn probe_stream(path: &Path) -> (String, String, Option<u64>) {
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

async fn decode_check(path: &Path) {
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

fn process_exists(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .output()
        .expect("ps must run");
    !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_copy_holdback_range_failover_static_and_idle() {
    let directory = tempdir().expect("temp dir");
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, backup) = spawn_fake_hls(segments, 4).await;

    let primary_url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let backup_url = format!("{}/source/backup/index.m3u8", fake.base_url);
    let (channel, ids) = make_channel(
        "央视",
        "CCTV-1",
        vec![primary_url.clone(), backup_url.clone()],
    );
    let primary_id = ids[0].clone();
    let backup_id = ids[1].clone();
    let channel_key = channel.key.clone();

    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    std::fs::write(
        output_dir.join("result.m3u"),
        format!("#EXTM3U\n#EXTINF:-1,CCTV-1\nhttp://home.lan:28000/hls/{primary_id}.m3u8\n"),
    )
    .expect("result m3u");
    std::fs::write(
        output_dir.join("hls.m3u"),
        format!("#EXTM3U\n#EXTINF:-1,CCTV-1\nhttp://home.lan:28000/hls/{backup_id}.m3u8\n"),
    )
    .expect("hls m3u");
    std::fs::write(
        output_dir.join("result.txt"),
        "央视,#genre#\nCCTV-1,http://example.com/a\n",
    )
    .expect("result txt");
    std::fs::write(
        output_dir.join("hls.txt"),
        "CCTV-1,http://home.lan:28000/hls/a.m3u8\n",
    )
    .expect("hls txt");

    let settings = base_settings(&output_dir, TranscodeMode::Copy);
    let catalog = Catalog::from_channels(vec![channel]);
    let app = RunningApp::start(settings, catalog).await;
    let client = reqwest::Client::new();

    let primary_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{primary_id}.m3u8", app.base_url),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(primary_response.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        primary_response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache, max-age=0, must-revalidate")
    );
    assert!(primary_response.headers().contains_key("content-length"));
    assert_eq!(
        primary_response
            .headers()
            .get("pragma")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    let first_playlist_bytes = primary_response.bytes().await.expect("playlist bytes");
    let first_playlist = parse_media_playlist(&first_playlist_bytes);
    assert_eq!(first_playlist.version, Some(3));
    assert!(first_playlist.target_duration >= 1);
    assert!(first_playlist.segments.len() >= 2);
    let (_, initial_last_sequence) = playlist_sequence_range(&first_playlist);

    let alt_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{backup_id}.m3u8", app.base_url),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(alt_response.status().as_u16(), StatusCode::OK.as_u16());
    let alt_playlist = parse_media_playlist(&alt_response.bytes().await.expect("alt bytes"));
    assert!(alt_playlist.media_sequence >= first_playlist.media_sequence);

    // Gate A starts with startup hold-back 0 and only raises the steady
    // hold-back (2 target segments) after Playing, so allow the next segment
    // to enter the steady hold-back buffer before checking occupancy.
    let mut runtime_before = runtime_json(&client, &app.base_url).await;
    let buffer_deadline = Instant::now() + Duration::from_secs(5);
    while runtime_before["channels"][channel_key.as_str()]["buffer_occupancy_seconds"]
        .as_f64()
        .unwrap_or(0.0)
        <= 0.0
    {
        assert!(
            Instant::now() < buffer_deadline,
            "steady hold-back never buffered a segment: {runtime_before}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        runtime_before = runtime_json(&client, &app.base_url).await;
    }
    let channel_before = &runtime_before["channels"][channel_key.as_str()];
    assert_eq!(runtime_before["profile"], "copy");
    assert_eq!(runtime_before["encoder"], "copy");
    assert_eq!(channel_before["profile"], "copy");
    assert_eq!(channel_before["encoder"], "copy");
    assert_eq!(channel_before["active_source"]["index"], 0);
    assert_eq!(channel_before["switch_count"], 0);
    assert!(channel_before["health_score"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(
        channel_before["buffer_occupancy_seconds"]
            .as_f64()
            .unwrap_or(0.0)
            > 0.0
    );
    let producer_pid = channel_before["producer_pid"]
        .as_u64()
        .expect("producer pid while playing") as u32;

    let segment_uri = first_playlist
        .segments
        .last()
        .expect("published segment")
        .uri
        .clone();
    let segment_url = format!("{}{}", app.base_url, segment_uri);
    let range_response = client
        .get(&segment_url)
        .header("Range", "bytes=0-187")
        .send()
        .await
        .expect("range request");
    assert_eq!(
        range_response.status().as_u16(),
        StatusCode::PARTIAL_CONTENT.as_u16()
    );
    assert_eq!(
        range_response
            .headers()
            .get("accept-ranges")
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        range_response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=60, immutable")
    );
    assert!(range_response.headers().contains_key("content-range"));
    let range_bytes = range_response.bytes().await.expect("range body");
    assert_eq!(range_bytes.len(), 188);

    let full_response = client
        .get(&segment_url)
        .send()
        .await
        .expect("full segment request");
    assert_eq!(full_response.status().as_u16(), StatusCode::OK.as_u16());
    let segment_bytes = full_response.bytes().await.expect("segment bytes");
    let copy_segment_path = output_dir.join("copy-segment.ts");
    std::fs::write(&copy_segment_path, &segment_bytes).expect("write copy segment");
    let (video_codec, audio_codec, audio_channels) = probe_stream(&copy_segment_path).await;
    assert_eq!(video_codec, "h264");
    assert_eq!(audio_codec, "aac");
    assert_eq!(audio_channels, Some(2));
    decode_check(&copy_segment_path).await;

    let m3u_response = client
        .get(format!("{}/m3u", app.base_url))
        .send()
        .await
        .expect("m3u request");
    assert_eq!(m3u_response.status().as_u16(), StatusCode::OK.as_u16());
    let m3u_body = m3u_response.text().await.expect("m3u body");
    assert!(m3u_body.contains("http://home.lan:28001/hls/"));
    assert!(!m3u_body.contains("http://home.lan:28000"));
    for route in ["/hls/m3u", "/txt", "/hls"] {
        let response = client
            .get(format!("{}{route}", app.base_url))
            .send()
            .await
            .expect("static compatibility request");
        assert_eq!(
            response.status().as_u16(),
            StatusCode::OK.as_u16(),
            "route {route}"
        );
        let _ = response.text().await;
    }

    // A short pause (< stall timeout) must keep serving the same source and
    // must not expose a discontinuity to the client.
    primary.stall();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let during_pause = client
        .get(format!("{}/hls/{primary_id}.m3u8", app.base_url))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("playlist during short pause");
    assert_eq!(during_pause.status().as_u16(), StatusCode::OK.as_u16());
    let during_pause_bytes = during_pause.bytes().await.expect("during-pause playlist");
    assert!(!String::from_utf8_lossy(&during_pause_bytes).contains("#EXT-X-DISCONTINUITY\n"));
    let during_pause_playlist = parse_media_playlist(&during_pause_bytes);
    let during_segment = during_pause_playlist
        .segments
        .last()
        .expect("segment during short pause")
        .uri
        .clone();
    let during_segment_response = client
        .get(format!("{}{}", app.base_url, during_segment))
        .send()
        .await
        .expect("segment during short pause");
    assert_eq!(
        during_segment_response.status().as_u16(),
        StatusCode::OK.as_u16()
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    primary.resume();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let runtime_after_short_pause = runtime_json(&client, &app.base_url).await;
    assert_eq!(
        runtime_after_short_pause["channels"][channel_key.as_str()]["switch_count"],
        0
    );
    assert_eq!(
        runtime_after_short_pause["channels"][channel_key.as_str()]["active_source"]["index"],
        0
    );

    // A long pause must trigger a cold failover to the backup source.
    primary.stall();
    let switch_deadline = Instant::now() + Duration::from_secs(18);
    loop {
        // Poll the playlist like a player; this both refreshes idle time and
        // lets us observe when the actor publishes the switched source.
        let playlist_response = client
            .get(format!("{}/hls/{primary_id}.m3u8", app.base_url))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("poll playlist during stall");
        assert_eq!(playlist_response.status().as_u16(), StatusCode::OK.as_u16());
        let _ = playlist_response.bytes().await;

        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][channel_key.as_str()]["switch_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break;
        }
        assert!(
            Instant::now() < switch_deadline,
            "source did not switch after long stall; runtime={runtime}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    let switched_playlist = loop {
        let response = client
            .get(format!("{}/hls/{primary_id}.m3u8", app.base_url))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("post-switch playlist request");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let bytes = response.bytes().await.expect("post-switch playlist bytes");
        let text = String::from_utf8_lossy(&bytes).to_string();
        if text.contains("#EXT-X-DISCONTINUITY\n") {
            break bytes;
        }
        assert!(
            Instant::now() < switch_deadline,
            "playlist never showed a discontinuity after switch: {text}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    let switched_playlist_text = String::from_utf8_lossy(&switched_playlist);
    assert_eq!(
        switched_playlist_text
            .matches("#EXT-X-DISCONTINUITY\n")
            .count(),
        1,
        "one cold switch should emit one discontinuity: {switched_playlist_text}"
    );
    let switched = parse_media_playlist(&switched_playlist);
    let (_, switched_last_sequence) = playlist_sequence_range(&switched);
    assert!(
        switched_last_sequence > initial_last_sequence,
        "media sequence did not advance across switch"
    );
    let switched_segment_uri = switched
        .segments
        .last()
        .expect("post-switch segment")
        .uri
        .clone();
    let switched_response = client
        .get(format!("{}{}", app.base_url, switched_segment_uri))
        .send()
        .await
        .expect("post-switch segment request");
    assert_eq!(switched_response.status().as_u16(), StatusCode::OK.as_u16());
    let switched_segment_path = output_dir.join("switched-segment.ts");
    std::fs::write(
        &switched_segment_path,
        switched_response
            .bytes()
            .await
            .expect("switched segment bytes"),
    )
    .expect("write switched segment");
    decode_check(&switched_segment_path).await;
    let (switched_video, _, _) = probe_stream(&switched_segment_path).await;
    assert_eq!(switched_video, "h264");

    let runtime_after_switch = runtime_json(&client, &app.base_url).await;
    let channel_after = &runtime_after_switch["channels"][channel_key.as_str()];
    assert_eq!(channel_after["active_source"]["index"], 1);
    assert!(
        channel_after["switch_count"].as_u64().unwrap_or(0) >= 1,
        "switch_count should increase: {channel_after}"
    );
    assert!(channel_after["last_switch_reason"].is_string());
    assert_eq!(channel_after["state"], "playing");
    let recent_switches = runtime_after_switch["recent_switches"]
        .as_array()
        .expect("recent_switches array");
    assert!(!recent_switches.is_empty());
    let event = recent_switches.last().expect("switch event");
    assert!(event["reason"].is_string());
    assert_eq!(event["from_source"]["index"], 0);
    assert_eq!(event["to_source"]["index"], 1);
    assert!(event["elapsed_ms"].is_u64());
    assert!(event["health_before"].is_number());
    assert!(event["health_after"].is_number());

    // No requests for idle_seconds should stop ffmpeg and recycle its process.
    let idle_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["active_count"].as_u64() == Some(0)
            && runtime["channels"][channel_key.as_str()]["state"] == "idle"
        {
            break;
        }
        assert!(
            Instant::now() < idle_deadline,
            "channel did not become idle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let gone_deadline = Instant::now() + Duration::from_secs(5);
    while process_exists(producer_pid) {
        assert!(
            Instant::now() < gone_deadline,
            "ffmpeg pid {producer_pid} leaked"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A new request must start the channel again.
    primary.resume();
    let restart_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{primary_id}.m3u8", app.base_url),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(restart_response.status().as_u16(), StatusCode::OK.as_u16());
    let restart_playlist =
        parse_media_playlist(&restart_response.bytes().await.expect("restart bytes"));
    assert!(!restart_playlist.segments.is_empty());
    let runtime_restarted = runtime_json(&client, &app.base_url).await;
    assert!(runtime_restarted["active_count"].as_u64().unwrap_or(0) >= 1);
    assert!(!backup.is_stalled());

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_auto_mode_copies_uniform_channels_and_normalizes_missing_metadata() {
    let directory = tempdir().expect("temp dir");
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let url_a = format!("{}/source/primary/index.m3u8?slot=a", fake.base_url);
    let url_b = format!("{}/source/backup/index.m3u8?slot=b", fake.base_url);

    let (mut copy_channel, copy_ids) = make_channel("自动策略", "参数一致", vec![url_a, url_b]);
    for candidate in &mut copy_channel.candidates {
        candidate.metadata = SourceMetadata {
            video_codec: Some("avc1.42c00a".to_string()),
            audio_codec: Some("mp4a.40.2".to_string()),
            width: Some(160),
            height: Some(90),
            fps: Some(20.0),
            ..SourceMetadata::default()
        };
    }
    let (normalize_channel, normalize_ids) = make_channel(
        "自动策略",
        "参数缺失",
        vec![format!(
            "{}/source/primary/index.m3u8?slot=n",
            fake.base_url
        )],
    );

    let copy_key = copy_channel_key("自动策略", "参数一致");
    let normalize_key = copy_channel_key("自动策略", "参数缺失");
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Auto);
    settings.holdback_seconds = 0.5;
    settings.max_streams = 2;
    settings.idle_seconds = 3.0;
    let state_dir = settings.effective_runtime_dir().join("state");
    let app = RunningApp::start(
        settings,
        Catalog::from_channels(vec![copy_channel, normalize_channel]),
    )
    .await;
    let client = reqwest::Client::new();

    // No fresh actual-fingerprint cache exists yet: the first auto session
    // must normalize immediately and verify copy candidates in the background.
    let copy_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, copy_ids[0]),
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(copy_response.status().as_u16(), StatusCode::OK.as_u16());
    let _ = copy_response
        .bytes()
        .await
        .expect("first auto playlist bytes");
    let runtime = runtime_json(&client, &app.base_url).await;
    let first_snapshot = &runtime["channels"][&copy_key];
    assert_eq!(
        first_snapshot["profile"], "normalize",
        "auto copy must normalize before actual verification completes: {first_snapshot}"
    );
    assert!(
        matches!(
            first_snapshot["encoder"].as_str(),
            Some("h264_qsv" | "libx264")
        ),
        "unexpected first-session encoder: {first_snapshot}"
    );

    // The background task must persist at least two verified candidates.
    let cache_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(cache) = load_copy_verify_cache(&state_dir, &copy_key)
            && cache.candidates.len() >= 2
        {
            break;
        }
        assert!(
            Instant::now() < cache_deadline,
            "background copy verification never populated the cache"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Wait for the first session to end so the next request opens a new
    // session that can consume the persisted cache.
    let idle_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&copy_key]["state"] == "idle" {
            break;
        }
        assert!(
            Instant::now() < idle_deadline,
            "first auto session did not become idle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let copy_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, copy_ids[0]),
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(copy_response.status().as_u16(), StatusCode::OK.as_u16());
    let _ = copy_response
        .bytes()
        .await
        .expect("cached auto copy playlist bytes");
    let runtime = runtime_json(&client, &app.base_url).await;
    let copy_snapshot = &runtime["channels"][&copy_key];
    assert_eq!(copy_snapshot["profile"], "copy");
    assert_eq!(copy_snapshot["encoder"], "copy");
    assert!(copy_snapshot["hardware_decode"].is_null());
    assert!(
        copy_snapshot["copy_verified_candidates"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );
    assert_eq!(copy_snapshot["copy_no_failover_override"], false);

    let normalize_response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, normalize_ids[0]),
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(
        normalize_response.status().as_u16(),
        StatusCode::OK.as_u16()
    );
    let _ = normalize_response
        .bytes()
        .await
        .expect("fallback normalize playlist bytes");
    let runtime = runtime_json(&client, &app.base_url).await;
    let normalize_snapshot = &runtime["channels"][&normalize_key];
    assert_eq!(normalize_snapshot["profile"], "normalize");
    assert!(
        matches!(
            normalize_snapshot["encoder"].as_str(),
            Some("h264_qsv" | "libx264")
        ),
        "unexpected encoder: {normalize_snapshot}"
    );
    assert!(normalize_snapshot["hardware_decode"].is_boolean());

    app.stop().await;
    fake.stop().await;
}

fn copy_channel_key(category: &str, name: &str) -> String {
    ChannelKey::from_names(category, name).as_str().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_normalize_transcodes_mpeg2_to_h264_aac_stereo() {
    let directory = tempdir().expect("temp dir");
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "mpeg2");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let (channel, ids) = make_channel("测试", "转码台", vec![url]);
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");

    let mut settings = base_settings(&output_dir, TranscodeMode::Normalize);
    settings.holdback_seconds = 0.5;
    settings.max_streams = 1;
    settings.idle_seconds = 10.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = reqwest::Client::new();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
    let playlist = parse_media_playlist(&response.bytes().await.expect("playlist bytes"));
    let segment = playlist.segments.last().expect("published segment");
    let segment_response = client
        .get(format!("{}{}", app.base_url, segment.uri))
        .send()
        .await
        .expect("normalized segment request");
    assert_eq!(segment_response.status().as_u16(), StatusCode::OK.as_u16());
    let segment_path = output_dir.join("normalized.ts");
    std::fs::write(
        &segment_path,
        segment_response.bytes().await.expect("segment bytes"),
    )
    .expect("write normalized segment");

    let (video, audio, channels) = probe_stream(&segment_path).await;
    assert_eq!(video, "h264");
    assert_eq!(audio, "aac");
    assert_eq!(channels, Some(2));
    decode_check(&segment_path).await;
    let runtime = runtime_json(&client, &app.base_url).await;
    assert_eq!(runtime["profile"], "normalize");
    assert!(
        matches!(runtime["encoder"].as_str(), Some("h264_qsv" | "libx264")),
        "unexpected encoder: {runtime}"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_three_concurrent_streams_keep_http_nonblocking_and_limit_capacity() {
    let directory = tempdir().expect("temp dir");
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 6).await;

    let mut channels = Vec::new();
    let mut ids = Vec::new();
    for index in 0..4 {
        let url = format!(
            "{}/source/primary/index.m3u8?channel={index}",
            fake.base_url
        );
        let (channel, channel_ids) = make_channel("并发", &format!("频道-{index}"), vec![url]);
        channels.push(channel);
        ids.push(channel_ids[0].clone());
    }
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    std::fs::write(
        output_dir.join("result.m3u"),
        format!(
            "#EXTM3U\n#EXTINF:-1,CCTV-1\nhttp://home.lan:28000/hls/{}.m3u8\n",
            ids[0]
        ),
    )
    .expect("m3u fixture");

    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.max_streams = 3;
    settings.holdback_seconds = 0.5;
    settings.idle_seconds = 10.0;
    let app = RunningApp::start(settings, Catalog::from_channels(channels)).await;
    let client = reqwest::Client::new();

    let mut tasks = Vec::new();
    for id in &ids[..3] {
        let client = client.clone();
        let url = format!("{}/hls/{id}.m3u8", app.base_url);
        tasks.push(tokio::spawn(async move {
            wait_for_playlist_200(&client, &url, Duration::from_secs(25)).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    let runtime_response = client
        .get(format!("{}/api/runtime", app.base_url))
        .send()
        .await
        .expect("runtime request");
    let runtime_latency = started.elapsed();
    assert_eq!(runtime_response.status().as_u16(), StatusCode::OK.as_u16());
    assert!(
        runtime_latency < Duration::from_millis(100),
        "runtime API blocked for {runtime_latency:?}"
    );

    let started = Instant::now();
    let m3u_response = client
        .get(format!("{}/m3u", app.base_url))
        .send()
        .await
        .expect("m3u request");
    let m3u_latency = started.elapsed();
    assert_eq!(m3u_response.status().as_u16(), StatusCode::OK.as_u16());
    assert!(
        m3u_latency < Duration::from_millis(100),
        "/m3u blocked for {m3u_latency:?}"
    );

    let fourth = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[3]))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("fourth stream request");
    assert_eq!(
        fourth.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16()
    );
    assert!(
        fourth.headers().contains_key("retry-after"),
        "capacity 503 must carry Retry-After"
    );
    let fourth_json: Value = fourth.json().await.expect("capacity JSON");
    assert_eq!(fourth_json["error_code"], "capacity_reached");

    for task in tasks {
        let response = task.await.expect("request task");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let _ = response.bytes().await.expect("playlist bytes");
    }
    assert!(fake.base_url.starts_with("http://127.0.0.1:"));

    app.stop().await;
    fake.stop().await;
}
