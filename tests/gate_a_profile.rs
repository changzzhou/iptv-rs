//! Gate A output-profile tests: default 720p normalize, explicit 1080p
//! override, and copy with normalized AAC-LC audio.

mod gate_a_support;

use std::collections::BTreeMap;
use std::time::Duration;

use gate_a_support::*;
use iptv_rs::config::TranscodeMode;
use iptv_rs::domain::source::SourceMetadata;
use serde_json::Value;

fn video_stream(probe: &Value) -> Value {
    probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .expect("video stream")
        .clone()
}

fn audio_stream(probe: &Value) -> Value {
    probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|stream| stream["codec_type"] == "audio")
        .expect("audio stream")
        .clone()
}

async fn fetch_last_segment(
    client: &reqwest::Client,
    base_url: &str,
    playlist_id: &str,
    destination: &std::path::Path,
) -> (m3u8_rs::MediaPlaylist, Vec<u8>) {
    let response = wait_for_playlist_200(
        client,
        &format!("{base_url}/hls/{playlist_id}.m3u8"),
        Duration::from_secs(30),
    )
    .await;
    let body = response.bytes().await.expect("playlist bytes");
    let playlist = parse_media_playlist(&body);
    let uri = playlist
        .segments
        .last()
        .expect("published segment")
        .uri
        .clone();
    let bytes = fetch_segment(client, base_url, &uri, destination).await;
    (playlist, bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn normalize_defaults_to_720p_main31_25fps_aac_lc() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments_with(&source_dir, "mpeg2", "160x90", 20, 4);
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "转码",
        "NORM720",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Normalize);
    settings.startup_min_segments = 2;
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let segment_path = output_dir.join("normalized-720.ts");
    let (_, bytes) = fetch_last_segment(&client, &app.base_url, &ids[0], &segment_path).await;
    assert!(!bytes.is_empty());
    decode_check(&segment_path).await;

    let probe = probe_video(&segment_path).await;
    let video = video_stream(&probe);
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["profile"], "Main");
    assert_eq!(video["level"], 31);
    assert_eq!(video["width"], 1280);
    assert_eq!(video["height"], 720);
    assert_eq!(video["pix_fmt"], "yuv420p");
    assert_eq!(video["has_b_frames"], 0);
    assert_eq!(video["r_frame_rate"], "25/1");
    let audio = audio_stream(&probe);
    assert_eq!(audio["codec_name"], "aac");
    assert_eq!(audio["profile"], "LC");
    assert_eq!(audio["sample_rate"], "48000");
    assert_eq!(audio["channels"], 2);

    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["profile"], "normalize");
    assert_eq!(snapshot["output_fingerprint"]["width"], 1280);
    assert_eq!(snapshot["output_fingerprint"]["height"], 720);
    assert_eq!(snapshot["output_fingerprint"]["video_profile"], "main");
    assert_eq!(snapshot["output_fingerprint"]["video_level"], "3.1");
    assert_eq!(snapshot["output_fingerprint"]["video_bitrate_kbps"], 3200);
    assert_eq!(snapshot["output_fingerprint"]["video_maxrate_kbps"], 4000);
    assert_eq!(snapshot["output_fingerprint"]["video_bufsize_kbps"], 8000);
    assert_eq!(snapshot["output_fingerprint"]["fps"]["num"], 25);
    assert_eq!(snapshot["output_fingerprint"]["fps"]["den"], 1);
    assert_eq!(snapshot["output_fingerprint"]["b_frames"], false);
    assert_eq!(snapshot["output_fingerprint"]["audio_codec"], "aac");
    assert_eq!(snapshot["output_fingerprint"]["audio_profile"], "aac_low");
    assert_eq!(snapshot["output_fingerprint"]["audio_sample_rate"], 48000);
    assert_eq!(snapshot["output_fingerprint"]["audio_channels"], 2);
    assert_eq!(snapshot["output_fingerprint"]["audio_bitrate_kbps"], 128);

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn normalize_1080p_override_is_main40_30000_1001() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments_with(&source_dir, "mpeg2", "160x90", 20, 4);
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "转码",
        "NORM1080",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Normalize);
    settings.startup_min_segments = 2;
    settings.normalize_height = 1080;
    settings.normalize_fps = "30000/1001".to_string();
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let segment_path = output_dir.join("normalized-1080.ts");
    let (_, bytes) = fetch_last_segment(&client, &app.base_url, &ids[0], &segment_path).await;
    assert!(!bytes.is_empty());
    decode_check(&segment_path).await;

    let probe = probe_video(&segment_path).await;
    let video = video_stream(&probe);
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["profile"], "Main");
    assert_eq!(video["level"], 40);
    assert_eq!(video["width"], 1920);
    assert_eq!(video["height"], 1080);
    assert_eq!(video["pix_fmt"], "yuv420p");
    assert_eq!(video["has_b_frames"], 0);
    assert_eq!(video["avg_frame_rate"], "30000/1001");
    let audio = audio_stream(&probe);
    assert_eq!(audio["codec_name"], "aac");
    assert_eq!(audio["profile"], "LC");
    assert_eq!(audio["sample_rate"], "48000");
    assert_eq!(audio["channels"], 2);

    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["output_fingerprint"]["width"], 1920);
    assert_eq!(snapshot["output_fingerprint"]["height"], 1080);
    assert_eq!(snapshot["output_fingerprint"]["video_profile"], "main");
    assert_eq!(snapshot["output_fingerprint"]["video_level"], "4.0");
    assert_eq!(snapshot["output_fingerprint"]["video_bitrate_kbps"], 5000);
    assert_eq!(snapshot["output_fingerprint"]["video_maxrate_kbps"], 6000);
    assert_eq!(snapshot["output_fingerprint"]["video_bufsize_kbps"], 12000);
    assert_eq!(snapshot["output_fingerprint"]["fps"]["num"], 30000);
    assert_eq!(snapshot["output_fingerprint"]["fps"]["den"], 1001);

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_copies_video_fingerprint_and_normalizes_audio_to_aac_lc() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let metadata = SourceMetadata {
        video_codec: Some("avc1.42c00a".to_string()),
        audio_codec: Some("mp4a.40.2".to_string()),
        width: Some(160),
        height: Some(90),
        fps: Some(20.0),
        ..SourceMetadata::default()
    };
    let (channel, ids) = make_channel_with_metadata(
        "直通",
        "COPY",
        vec![
            (
                format!("{}/source/primary/index.m3u8", fake.base_url),
                BTreeMap::new(),
                metadata.clone(),
            ),
            (
                format!("{}/source/backup/index.m3u8", fake.base_url),
                BTreeMap::new(),
                metadata,
            ),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Auto);
    settings.startup_min_segments = 2;
    settings.idle_seconds = 30.0;
    seed_copy_verify_cache(&settings, &key, &ids);
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let segment_path = output_dir.join("copy.ts");
    let (_, bytes) = fetch_last_segment(&client, &app.base_url, &ids[0], &segment_path).await;
    assert!(!bytes.is_empty());
    decode_check(&segment_path).await;

    let probe = probe_video(&segment_path).await;
    let video = video_stream(&probe);
    // Video is copied: source 160x90 baseline@1.0 SPS preserved (not normalized
    // to 1280x720 Main@3.1).
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["width"], 160);
    assert_eq!(video["height"], 90);
    assert_eq!(video["level"], 10);
    // Audio is always normalized to AAC-LC 48k stereo 128k in copy mode.
    let audio = audio_stream(&probe);
    assert_eq!(audio["codec_name"], "aac");
    assert_eq!(audio["profile"], "LC");
    assert_eq!(audio["sample_rate"], "48000");
    assert_eq!(audio["channels"], 2);

    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["profile"], "copy");
    assert_eq!(snapshot["encoder"], "copy");
    assert_eq!(snapshot["copy_no_failover_override"], false);
    assert_eq!(snapshot["output_fingerprint"]["audio_codec"], "aac");
    assert_eq!(snapshot["output_fingerprint"]["audio_profile"], "aac_low");
    assert_eq!(snapshot["output_fingerprint"]["audio_sample_rate"], 48000);
    assert_eq!(snapshot["output_fingerprint"]["audio_channels"], 2);
    assert_eq!(snapshot["output_fingerprint"]["audio_bitrate_kbps"], 128);

    app.stop().await;
    fake.stop().await;
}
