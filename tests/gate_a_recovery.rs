//! Gate A recovery, sequence persistence, copy/normalize session pinning and
//! local-error isolation tests.

mod gate_a_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use gate_a_support::*;
use iptv_rs::config::{Settings, TranscodeMode};
use iptv_rs::domain::source::SourceMetadata;
use iptv_rs::hls::sequence_state::{
    SequenceStateStore, channel_backup_path, channel_state_path, resolve_state_dir,
};
use serde_json::Value;
use tokio::net::TcpListener;

fn h264_metadata_avc1_42c00a(width: u32, height: u32, fps: f64) -> SourceMetadata {
    SourceMetadata {
        video_codec: Some("avc1.42c00a".to_string()),
        audio_codec: Some("mp4a.40.2".to_string()),
        width: Some(width),
        height: Some(height),
        fps: Some(fps),
        ..SourceMetadata::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sequence_state_survives_restart_and_never_regresses() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "重启",
        "SEQ",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.runtime_dir = Some(output_dir.join("runtime"));

    let app = RunningApp::start(
        settings.clone(),
        iptv_rs::catalog::Catalog::from_channels(vec![channel.clone()]),
    )
    .await;
    let client = reqwest::Client::new();
    let first = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let first_playlist = parse_media_playlist(&first.bytes().await.expect("playlist"));
    let (first_media, first_last) = playlist_sequence_range(&first_playlist);
    let first_disc = first_playlist.discontinuity_sequence;
    assert!(first_disc <= 1);

    // State lives under <runtime>/state, outside the disposable <runtime>/hls tree.
    let state_path = output_dir
        .join("runtime")
        .join("state")
        .join("channels")
        .join(format!("{key}.json"));
    assert!(
        state_path.is_file(),
        "sequence state file missing at {}",
        state_path.display()
    );
    assert!(
        !state_path.starts_with(output_dir.join("runtime").join("hls")),
        "sequence state must not live under runtime/hls"
    );
    let state_json: Value =
        serde_json::from_slice(&std::fs::read(&state_path).expect("state file"))
            .expect("state JSON");
    let reserved = state_json["next_media_seq_reserved"]
        .as_u64()
        .expect("reserved high-water");
    assert!(
        reserved >= 128,
        "block reservation must be >= 128: {reserved}"
    );
    let last_published = state_json["last_published_sequence"]
        .as_u64()
        .expect("write-ahead last published sequence");
    assert!(last_published >= first_last);

    // Graceful shutdown removes runtime/hls but must keep the sequence state.
    app.stop().await;
    assert!(
        state_path.is_file(),
        "sequence state must survive registry cleanup"
    );
    assert!(
        !output_dir.join("runtime").join("hls").exists(),
        "registry shutdown should have removed runtime/hls"
    );

    // Restart with the same output/runtime directory.
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let restarted = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let body = restarted.bytes().await.expect("restarted playlist");
    let playlist = parse_media_playlist(&body);
    assert!(
        playlist.media_sequence >= reserved,
        "restart must start at or after the reserved high-water: {} vs {reserved}",
        playlist.media_sequence
    );
    assert!(
        playlist.media_sequence > last_published,
        "restart must not regress or reuse published media sequences"
    );
    assert!(playlist.media_sequence >= first_media);
    assert!(
        playlist.discontinuity_sequence >= first_disc,
        "discontinuity sequence must not regress across restart"
    );
    assert!(
        String::from_utf8_lossy(&body).contains("#EXT-X-DISCONTINUITY\n"),
        "first segment of a restarted session must carry a discontinuity"
    );

    app.stop().await;
    fake.stop().await;
}

fn seed_published_sequence_state(
    settings: &Settings,
    actor_id: &str,
    last_sequence: u64,
    discontinuity: u64,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let state_dir = resolve_state_dir(
        &settings.effective_runtime_dir(),
        settings.state_dir.as_deref(),
    );
    let mut store =
        SequenceStateStore::open(&state_dir, actor_id, settings.sequence_reservation_block)
            .expect("open sequence state");
    store
        .ensure_reserved(last_sequence, Some(discontinuity))
        .expect("persist sequence state");
    drop(store);
    (
        channel_state_path(&state_dir, actor_id),
        channel_backup_path(&state_dir, actor_id),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_primary_recovers_valid_backup_without_zero_reset() {
    let directory = tempdir();
    let source_dir = directory.path().join("backup-state-src");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let (channel, ids) = make_channel(
        "恢复",
        "BACKUP",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let key = channel.key.as_str().to_string();
    let output = directory.path().join("output");
    std::fs::create_dir_all(&output).expect("output dir");
    let mut settings = base_settings(&output, TranscodeMode::Normalize);
    settings.runtime_dir = Some(output.join("runtime"));
    settings.idle_seconds = 30.0;

    let (primary_path, backup_path) = seed_published_sequence_state(&settings, &key, 500, 7);
    assert!(backup_path.is_file(), "reliable backup state must exist");
    std::fs::write(&primary_path, b"{corrupt primary state").expect("corrupt primary");

    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();
    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let body = response.bytes().await.expect("playlist body");
    let playlist = parse_media_playlist(&body);

    assert!(
        playlist.media_sequence >= 512,
        "valid backup must keep the media high-water after primary corruption: {}",
        playlist.media_sequence
    );
    assert!(
        playlist.discontinuity_sequence >= 7,
        "discontinuity sequence must not regress after backup recovery: {}",
        playlist.discontinuity_sequence
    );
    assert!(
        String::from_utf8_lossy(&body).contains("#EXT-X-DISCONTINUITY\n"),
        "recovered session must publish a discontinuity before its first segment"
    );

    let persisted: Value =
        serde_json::from_slice(&std::fs::read(&primary_path).expect("restored primary state"))
            .expect("restored state JSON");
    assert!(
        persisted["discontinuity_sequence_high_water"]
            .as_u64()
            .is_some_and(|value| value >= 8),
        "first segment after backup recovery must persist the next discontinuity high-water: {persisted}"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_primary_without_backup_uses_epoch_high_water_not_zero() {
    let directory = tempdir();
    let source_dir = directory.path().join("epoch-state-src");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let (channel, ids) = make_channel(
        "恢复",
        "NOBACKUP",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let key = channel.key.as_str().to_string();
    let output = directory.path().join("output");
    std::fs::create_dir_all(&output).expect("output dir");
    let mut settings = base_settings(&output, TranscodeMode::Normalize);
    settings.runtime_dir = Some(output.join("runtime"));
    settings.idle_seconds = 30.0;

    let (primary_path, backup_path) = seed_published_sequence_state(&settings, &key, 500, 7);
    std::fs::remove_file(&backup_path).expect("remove backup");
    std::fs::write(&primary_path, b"not json and no backup").expect("corrupt primary");

    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();
    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let body = response.bytes().await.expect("playlist body");
    let playlist = parse_media_playlist(&body);

    assert!(
        playlist.media_sequence > 512,
        "corrupt state without backup must use an epoch high-water, not media sequence 0: {}",
        playlist.media_sequence
    );
    assert!(
        playlist.discontinuity_sequence > 7,
        "corrupt state without backup must use a positive epoch discontinuity high-water: {}",
        playlist.discontinuity_sequence
    );
    assert!(
        String::from_utf8_lossy(&body).contains("#EXT-X-DISCONTINUITY\n"),
        "corrupt-recovered session must publish a discontinuity before its first segment"
    );

    let persisted: Value = serde_json::from_slice(
        &std::fs::read(&primary_path).expect("persisted epoch fallback state"),
    )
    .expect("persisted fallback JSON");
    assert!(
        persisted["next_media_seq_reserved"]
            .as_u64()
            .is_some_and(|value| value > 512),
        "epoch fallback high-water must be persisted before/at first publish: {persisted}"
    );
    assert!(
        persisted["discontinuity_sequence_high_water"]
            .as_u64()
            .is_some_and(|value| value > 7),
        "discontinuity high-water must be persisted: {persisted}"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_write_failure_stops_new_publication_and_keeps_old_playlist() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "状态失败",
        "PERSIST",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.runtime_dir = Some(output_dir.join("runtime"));
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let initial = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let initial_body = initial.bytes().await.expect("initial playlist").to_vec();
    let initial_playlist = parse_media_playlist(&initial_body);
    let initial_media_sequence = initial_playlist.media_sequence;
    let last_segment_uri = initial_playlist
        .segments
        .last()
        .expect("published segment")
        .uri
        .clone();
    let before = runtime_json(&client, &app.base_url).await;
    let initial_published_total = before["channels"][&key]["segments_published_total"]
        .as_u64()
        .expect("published total");

    // Make the state file path un-renamable by replacing it with a non-empty
    // directory; every subsequent write-ahead persist must fail closed.
    let state_path = output_dir
        .join("runtime")
        .join("state")
        .join("channels")
        .join(format!("{key}.json"));
    std::fs::remove_file(&state_path).expect("remove state file");
    std::fs::create_dir_all(state_path.join("blocker")).expect("blocker dir");

    // Wait for the first persistence failure (segments keep arriving every
    // 500ms and must be dropped once the write-ahead state cannot be written).
    let deadline = Instant::now() + Duration::from_secs(6);
    let failure_snapshot = loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = runtime["channels"][&key].clone();
        if snapshot["sequence_persist_fail_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "state write failure was never detected: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let published_after_failure = failure_snapshot["segments_published_total"]
        .as_u64()
        .expect("published total");
    assert!(published_after_failure >= initial_published_total);
    let dropped_after_failure = failure_snapshot["segments_dropped_total"]
        .as_u64()
        .unwrap_or(0);
    assert!(dropped_after_failure >= 1);

    // No further segment may be accepted once persistence is failing.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(
        snapshot["segments_published_total"].as_u64(),
        Some(published_after_failure),
        "no new segment may be published after persistence failure: {snapshot}"
    );
    assert!(
        snapshot["segments_dropped_total"].as_u64().unwrap_or(0) > dropped_after_failure,
        "new segments must be dropped while persistence is failing: {snapshot}"
    );
    assert!(
        snapshot["sequence_persist_fail_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "persistence failures must stay counted: {snapshot}"
    );

    let after = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("playlist after persist failure");
    assert_eq!(after.status().as_u16(), StatusCode::OK.as_u16());
    let after_body = after.bytes().await.expect("playlist body");
    let after_playlist = parse_media_playlist(&after_body);
    assert_eq!(
        after_playlist.media_sequence, initial_media_sequence,
        "old playlist must be preserved without sequence movement"
    );
    // The previous render's TS window must still be downloadable.
    let old_segment = client
        .get(format!("{}{}", app.base_url, last_segment_uri))
        .send()
        .await
        .expect("old segment");
    assert_eq!(old_segment.status().as_u16(), StatusCode::OK.as_u16());

    // The on-disk playlist snapshot is also frozen at the last good render.
    let snapshot_file = output_dir
        .join("runtime")
        .join("hls")
        .join(&key)
        .join("playlist.m3u8");
    let on_disk = std::fs::read_to_string(&snapshot_file).expect("playlist snapshot file");
    assert_eq!(
        parse_media_playlist(on_disk.as_bytes()).media_sequence,
        initial_media_sequence
    );

    app.stop().await;
    fake.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_pipeline_error_does_not_count_against_source_health() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, backup) = spawn_fake_hls(segments, 4).await;

    // Wrapper ffmpeg: first invocation fails with a local disk error, later
    // invocations exec the real ffmpeg.
    let marker = directory.path().join("ffmpeg-failed-once");
    let script_path = directory.path().join("fake-ffmpeg.sh");
    let script = format!(
        "#!/bin/sh\nif [ ! -f '{marker}' ]; then\n  : > '{marker}'\n  echo 'No space left on device' >&2\n  exit 1\nfi\nexec {FFMPEG} \"$@\"\n",
        marker = marker.display(),
        FFMPEG = FFMPEG,
    );
    std::fs::write(&script_path, script).expect("write wrapper");
    let mut permissions = std::fs::metadata(&script_path)
        .expect("metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script_path, permissions).expect("chmod");

    let (channel, ids) = make_channel(
        "本地错误",
        "LOCAL",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.ffmpeg_path = script_path;
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(25),
    )
    .await;
    let _ = response.bytes().await.expect("playlist");

    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(
        snapshot["switch_count"], 0,
        "local pipeline errors must not trigger source switches: {snapshot}"
    );
    assert!(
        snapshot["recent_switches"]
            .as_array()
            .is_some_and(|events| events.is_empty()),
        "no switch event should be recorded for a local error"
    );
    assert_eq!(snapshot["active_source"]["index"], 0);
    assert!(
        snapshot["producer_restarts_total"].as_u64().unwrap_or(0) >= 1,
        "pipeline fallback should restart the same source producer"
    );
    assert_eq!(
        snapshot["profile"], "normalize",
        "copy -> normalize fallback should keep the session on one pipeline"
    );
    assert_eq!(snapshot["last_error_class"], "local_pipeline");
    assert_eq!(
        backup.requests(),
        0,
        "backup candidate must never be contacted after a local pipeline error"
    );
    assert!(
        primary.requests() > 0,
        "same source must be retried after local fallback"
    );

    app.stop().await;
    fake.stop().await;
}

async fn blackhole() -> Response {
    tokio::time::sleep(Duration::from_secs(60)).await;
    StatusCode::OK.into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_segment_timeout_is_hard_failure_and_switches_source() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    // A server that accepts connections but never responds with a playlist.
    let blackhole_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let blackhole_addr = blackhole_listener.local_addr().expect("addr");
    let blackhole_join = tokio::spawn(async move {
        let app = Router::new().route("/blackhole.m3u8", get(blackhole));
        let _ = axum::serve(blackhole_listener, app).await;
    });

    let (channel, ids) = make_channel(
        "首片超时",
        "TIMEOUT",
        vec![
            format!("http://{blackhole_addr}/blackhole.m3u8"),
            format!("{}/source/primary/index.m3u8", fake.base_url),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.first_segment_timeout_seconds = 2.0;
    settings.stall_timeout_seconds = 2.0;
    settings.same_source_retries = 3;
    settings.retry_backoff_initial_ms = 100;
    settings.retry_backoff_max_ms = 400;
    settings.playlist_wait_seconds = 0.5;
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let _ = response.bytes().await.expect("playlist");

    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["active_source"]["index"], 1);
    assert!(snapshot["switch_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(snapshot["reconnect_total"], 0);
    assert_eq!(snapshot["reconnect_attempt"], 0);
    assert!(
        snapshot["producer_restarts_total"].as_u64().unwrap_or(0) <= 1,
        "first-segment timeout must switch immediately without a retry storm: {snapshot}"
    );
    let recent = snapshot["recent_switches"]
        .as_array()
        .expect("recent switches");
    let first_switch = recent.last().expect("switch event");
    assert_eq!(first_switch["reason"], "first_segment_timeout");
    assert_eq!(first_switch["to_source"]["index"], 1);

    app.stop().await;
    fake.stop().await;
    blackhole_join.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_session_never_mixes_profile_on_actual_fingerprint_mismatch() {
    let directory = tempdir();
    let primary_dir = directory.path().join("primary-src");
    let backup_dir = directory.path().join("backup-src");
    std::fs::create_dir_all(&primary_dir).expect("primary dir");
    std::fs::create_dir_all(&backup_dir).expect("backup dir");
    let primary_segments = generate_source_segments(&primary_dir, "h264");
    // Both candidates match during startup copy verification; after the first
    // playlist is visible the backup fixture is swapped to a different
    // resolution so the runtime failover observes a real fingerprint mismatch.
    let backup_segments = generate_source_segments(&backup_dir, "h264");
    let (fake_primary, primary, _unused) = spawn_fake_hls(primary_segments, 4).await;
    let (fake_backup, backup, _unused2) = spawn_fake_hls(backup_segments, 4).await;

    let metadata = h264_metadata_avc1_42c00a(160, 90, 20.0);
    let (channel, ids) = make_channel_with_metadata(
        "指纹",
        "COPY-PIN",
        vec![
            (
                format!("{}/source/primary/index.m3u8", fake_primary.base_url),
                BTreeMap::new(),
                metadata.clone(),
            ),
            (
                format!("{}/source/primary/index.m3u8", fake_backup.base_url),
                BTreeMap::new(),
                metadata,
            ),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Auto);
    settings.idle_seconds = 30.0;
    settings.stall_timeout_seconds = 1.0;
    settings.reconnect_grace_min_seconds = 2.0;
    settings.reconnect_grace_max_seconds = 2.0;
    settings.reconnect_grace_startup_budget_seconds = 0.0;
    settings.failed_idle_retry_initial_seconds = 0.5;
    settings.failed_idle_retry_max_seconds = 1.0;
    settings.same_source_retries = 0;
    seed_copy_verify_cache(&settings, &key, &ids);
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let playlist = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let body = playlist.bytes().await.expect("playlist");
    let parsed = parse_media_playlist(&body);
    let (_, good_last) = playlist_sequence_range(&parsed);
    let initial = runtime_json(&client, &app.base_url).await;
    assert_eq!(initial["channels"][&key]["profile"], "copy");
    assert_eq!(
        initial["channels"][&key]["copy_no_failover_override"],
        false
    );

    // Swap the backup fixture to a different resolution after the copy group
    // has been verified and the session is visible.
    let swapped = generate_source_segments_with(&backup_dir, "h264", "320x180", 20, 4);
    assert!(swapped.len() >= 6);

    // Stall the primary so the session switches to the now-mismatched backup.
    primary.stall();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_normalize_while_visible = false;
    let failed_snapshot = loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&key];
        if snapshot["state"] == "playing" && snapshot["profile"] == "normalize" {
            saw_normalize_while_visible = true;
        }
        if snapshot["failed_idle_total"].as_u64().unwrap_or(0) >= 1
            && snapshot["state"] == "failed_idle"
        {
            break snapshot.clone();
        }
        assert!(
            Instant::now() < deadline,
            "fingerprint mismatch never ended the session: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        !saw_normalize_while_visible,
        "a visible copy session must never silently fall back to normalize"
    );
    assert_eq!(failed_snapshot["profile"], Value::Null);
    assert_eq!(failed_snapshot["output_fingerprint"]["video_codec"], "h264");
    assert!(
        failed_snapshot["segments_rejected_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    let reasons: Vec<String> = failed_snapshot["recent_switches"]
        .as_array()
        .expect("switches")
        .iter()
        .filter_map(|event| event["reason"].as_str().map(ToString::to_string))
        .collect();
    let last_reason = failed_snapshot["last_switch_reason"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "output_fingerprint_mismatch")
            || last_reason == "output_fingerprint_mismatch",
        "expected an output_fingerprint_mismatch switch/failure reason, got recent={reasons:?} last={last_reason:?}"
    );

    // During grace the old copy playlist is still served, without any backup
    // segment/discontinuity leaking into it.
    let grace = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .expect("grace playlist");
    assert_eq!(grace.status().as_u16(), StatusCode::OK.as_u16());
    let grace_body = grace.bytes().await.expect("grace body");
    let grace_text = String::from_utf8_lossy(&grace_body);
    assert!(
        !grace_text.contains("#EXT-X-DISCONTINUITY\n"),
        "backup segment must never be published into the copy playlist: {grace_text}"
    );
    let grace_playlist = parse_media_playlist(&grace_body);
    let (_, grace_last) = playlist_sequence_range(&grace_playlist);
    assert!(
        grace_last <= good_last + 1,
        "grace playlist advanced beyond pre-failure media: {grace_last} vs {good_last}"
    );
    assert!(
        backup.requests() > 0,
        "backup was actually tried and verified"
    );
    let _ = key;

    app.stop().await;
    fake_primary.stop().await;
    fake_backup.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_source_transient_503_recovers_within_budget_without_switching() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "同源恢复",
        "SAME-SRC",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.retry_backoff_initial_ms = 300;
    settings.retry_backoff_multiplier = 2.0;
    settings.retry_backoff_max_ms = 1200;
    settings.retry_jitter_pct = 0.0;
    settings.source_recovery_deadline_seconds = 12.0;
    settings.same_source_retries = 3;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let first = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let first_playlist = parse_media_playlist(&first.bytes().await.expect("playlist"));
    let (_, before_last) = playlist_sequence_range(&first_playlist);

    // Make the primary return 503 until the actor actually observes the
    // upstream failure and schedules a same-source retry, then restore it.
    primary.set_fail_http(true);
    let deadline = Instant::now() + Duration::from_secs(10);
    let seen_reconnect = loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&key];
        if snapshot["reconnect_total"].as_u64().unwrap_or(0) >= 1 {
            break snapshot.clone();
        }
        assert!(
            snapshot["switch_count"].as_u64().unwrap_or(0) == 0,
            "transient 503 must not switch source: {runtime}"
        );
        assert!(
            Instant::now() < deadline,
            "503 did not surface as a same-source retry: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(seen_reconnect["last_error_class"].is_string());
    primary.set_fail_http(false);

    let published_at_failure = seen_reconnect["segments_published_total"]
        .as_u64()
        .unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&key];
        if snapshot["state"] == "playing"
            && snapshot["segments_published_total"].as_u64().unwrap_or(0) > published_at_failure
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "same-source recovery did not complete: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["active_source"]["index"], 0);
    assert_eq!(
        snapshot["switch_count"], 0,
        "transient 503 must recover on the same source without switching: {snapshot}"
    );
    assert!(
        snapshot["recent_switches"]
            .as_array()
            .is_some_and(|events| events.is_empty())
    );
    assert!(
        snapshot["reconnect_total"].as_u64().unwrap_or(0) >= 1,
        "same-source retry counter must move: {snapshot}"
    );
    assert_eq!(backup.requests(), 0, "backup candidate must not be used");

    let after = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("playlist after recovery");
    assert_eq!(after.status().as_u16(), StatusCode::OK.as_u16());
    let after_body = after.bytes().await.expect("playlist body");
    let after_playlist = parse_media_playlist(&after_body);
    let (_, after_last) = playlist_sequence_range(&after_playlist);
    assert!(
        after_last > before_last,
        "media sequence must advance after same-source recovery"
    );
    assert_eq!(
        String::from_utf8_lossy(&after_body)
            .matches("#EXT-X-DISCONTINUITY\n")
            .count(),
        1,
        "new producer first segment must add exactly one discontinuity"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_copy_single_candidate_normalizes_whole_session() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel_with_metadata(
        "单候选",
        "ONE",
        vec![(
            format!("{}/source/primary/index.m3u8", fake.base_url),
            BTreeMap::new(),
            h264_metadata_avc1_42c00a(160, 90, 20.0),
        )],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Auto);
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(25),
    )
    .await;
    let _ = response.bytes().await.expect("playlist");
    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(
        snapshot["profile"], "normalize",
        "auto copy requires at least two candidates; one candidate must normalize: {snapshot}"
    );
    assert!(
        matches!(snapshot["encoder"].as_str(), Some("h264_qsv" | "libx264")),
        "unexpected encoder: {snapshot}"
    );
    assert_eq!(snapshot["output_fingerprint"]["width"], 1280);
    assert_eq!(snapshot["output_fingerprint"]["height"], 720);
    assert_eq!(snapshot["output_fingerprint"]["video_profile"], "main");
    assert_eq!(snapshot["output_fingerprint"]["video_level"], "3.1");

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_copy_single_candidate_is_marked_as_no_failover_override() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "显式覆盖",
        "OVERRIDE",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let _ = response.bytes().await.expect("playlist");
    let runtime = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(snapshot["profile"], "copy");
    assert_eq!(
        snapshot["copy_no_failover_override"], true,
        "single-candidate explicit copy must be marked as a no-failover override"
    );

    app.stop().await;
    fake.stop().await;
}

#[allow(dead_code)]
fn _assert_path(_: &Path) {}
