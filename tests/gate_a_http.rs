//! Gate A HTTP semantics: headers, HEAD, Range/206/416, 503 Retry-After,
//! shared grace window, retention window and credential redaction.

mod gate_a_support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use gate_a_support::*;
use iptv_rs::config::{Settings, TranscodeMode};
use iptv_rs::domain::source::SourceMetadata;
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playlist_and_segment_http_headers_head_range_and_old_ts_window() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "HTTP",
        "HTTP-1",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.playlist_window_seconds = 2.0;
    settings.segment_retention_seconds = 6.0;
    settings.failed_session_retention_seconds = 8.0;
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
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.apple.mpegurl; charset=utf-8")
    );
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache, max-age=0, must-revalidate")
    );
    assert_eq!(
        response
            .headers()
            .get("pragma")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    let playlist_length = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .expect("explicit playlist Content-Length");
    let playlist_body = response.bytes().await.expect("playlist body");
    assert_eq!(playlist_length, playlist_body.len());
    let first_playlist = parse_media_playlist(&playlist_body);
    let first_uri = first_playlist.segments[0].uri.clone();

    // HEAD playlist: same headers/length, empty body.
    let head_playlist = client
        .head(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("HEAD playlist");
    assert_eq!(head_playlist.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        head_playlist
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok()),
        Some(playlist_length)
    );
    assert_eq!(
        head_playlist
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache, max-age=0, must-revalidate")
    );
    assert!(head_playlist.bytes().await.expect("HEAD body").is_empty());

    // Full segment GET.
    let segment_uri = first_playlist.segments.last().expect("segment").uri.clone();
    let segment_response = client
        .get(format!("{}{}", app.base_url, segment_uri))
        .send()
        .await
        .expect("segment GET");
    assert_eq!(segment_response.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        segment_response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("video/mp2t")
    );
    assert_eq!(
        segment_response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=60, immutable")
    );
    assert_eq!(
        segment_response
            .headers()
            .get("accept-ranges")
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    let segment_bytes = segment_response
        .bytes()
        .await
        .expect("segment bytes")
        .to_vec();
    let total = segment_bytes.len();

    // HEAD segment: same length, empty body.
    let head_segment = client
        .head(format!("{}{}", app.base_url, segment_uri))
        .send()
        .await
        .expect("HEAD segment");
    assert_eq!(head_segment.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        head_segment
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("video/mp2t")
    );
    assert_eq!(
        head_segment
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok()),
        Some(total)
    );
    assert!(
        head_segment
            .bytes()
            .await
            .expect("HEAD segment body")
            .is_empty()
    );

    // Closed range -> 206.
    let range = client
        .get(format!("{}{}", app.base_url, segment_uri))
        .header("Range", "bytes=0-187")
        .send()
        .await
        .expect("range request");
    assert_eq!(
        range.status().as_u16(),
        StatusCode::PARTIAL_CONTENT.as_u16()
    );
    assert_eq!(
        range
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 0-187/{total}").as_str())
    );
    assert_eq!(
        range
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok()),
        Some("188")
    );
    let range_bytes = range.bytes().await.expect("range bytes");
    assert_eq!(range_bytes.len(), 188);
    assert_eq!(range_bytes.as_ref(), &segment_bytes[..188]);

    // Open tail range -> 206.
    let tail = client
        .get(format!("{}{}", app.base_url, segment_uri))
        .header("Range", "bytes=100-")
        .send()
        .await
        .expect("tail range");
    assert_eq!(tail.status().as_u16(), StatusCode::PARTIAL_CONTENT.as_u16());
    assert_eq!(tail.bytes().await.expect("tail bytes").len(), total - 100);

    // Suffix range -> 206.
    let suffix = client
        .get(format!("{}{}", app.base_url, segment_uri))
        .header("Range", "bytes=-100")
        .send()
        .await
        .expect("suffix range");
    assert_eq!(
        suffix.status().as_u16(),
        StatusCode::PARTIAL_CONTENT.as_u16()
    );
    assert_eq!(
        suffix
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes {}-{}/{}", total - 100, total - 1, total).as_str())
    );
    assert_eq!(suffix.bytes().await.expect("suffix bytes").len(), 100);

    // Out of range -> 416 with `bytes */total`.
    let invalid = client
        .get(format!("{}{}", app.base_url, segment_uri))
        .header("Range", &format!("bytes={}-", total + 10))
        .send()
        .await
        .expect("invalid range");
    assert_eq!(
        invalid.status().as_u16(),
        StatusCode::RANGE_NOT_SATISFIABLE.as_u16()
    );
    assert_eq!(
        invalid
            .headers()
            .get("content-range")
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes */{total}").as_str())
    );

    // The first segment must slide out of the 2s window while remaining
    // downloadable for the retention window (no retention-boundary 404).
    let wait_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = client
            .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
            .send()
            .await
            .expect("playlist poll");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let playlist = parse_media_playlist(&response.bytes().await.expect("playlist"));
        if !playlist
            .segments
            .iter()
            .any(|segment| segment.uri == first_uri)
        {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "first segment never slid out of the playlist window"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let old = client
        .get(format!("{}{}", app.base_url, first_uri))
        .send()
        .await
        .expect("old segment request");
    assert_eq!(
        old.status().as_u16(),
        StatusCode::OK.as_u16(),
        "old TS must remain readable during retention"
    );
    assert_eq!(
        old.headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=60, immutable")
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redacts_urls_and_headers_in_runtime_switches_and_error_bodies() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, backup) = spawn_fake_hls(segments, 4).await;
    let host = fake.base_url.trim_start_matches("http://").to_string();

    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer header-secret-token".to_string(),
    );
    headers.insert("Cookie".to_string(), "sid=cookie-secret".to_string());
    let primary_url = format!(
        "http://alice:topsecret@{host}/source/primary/index.m3u8?token=supersecret&sig=xyz"
    );
    let backup_url =
        format!("http://bob:backup-secret@{host}/source/backup/index.m3u8?token=anothersecret");
    let backup_url_hash = iptv_rs::secrets::url_hash(&backup_url);
    let (channel, ids) = make_channel_with_metadata(
        "脱敏",
        "Secret",
        vec![
            (primary_url, headers.clone(), SourceMetadata::default()),
            (backup_url, headers, SourceMetadata::default()),
        ],
    );
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.reconnect_grace_min_seconds = 1.0;
    settings.reconnect_grace_max_seconds = 1.0;
    settings.reconnect_grace_startup_budget_seconds = 0.0;
    settings.stall_timeout_seconds = 1.0;
    let channel_key = channel.key.as_str().to_string();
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
    let _ = first.bytes().await.expect("playlist bytes");

    // Force a switch to the backup source and inspect runtime redaction.
    primary.stall();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&channel_key]["active_source"]["index"]
            .as_u64()
            .unwrap_or(0)
            == 1
            && runtime["channels"][&channel_key]["switch_count"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "source did not switch: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let raw_runtime = client
        .get(format!("{}/api/rtmp/runtime", app.base_url))
        .send()
        .await
        .expect("runtime")
        .text()
        .await
        .expect("runtime text");
    for secret in [
        "topsecret",
        "supersecret",
        "anothersecret",
        "backup-secret",
        "header-secret-token",
        "cookie-secret",
        "alice",
        "bob",
        "token=",
        "sig=",
    ] {
        assert!(
            !raw_runtime.contains(secret),
            "runtime JSON leaked {secret:?}: {raw_runtime}"
        );
    }
    let runtime: Value = serde_json::from_str(&raw_runtime).expect("runtime JSON");
    let channel_snapshot = &runtime["channels"][&channel_key];
    let active = &channel_snapshot["active_source"];
    let display = active["url_display"].as_str().expect("url_display");
    assert!(display.contains("/source/backup/index.m3u8"), "{display}");
    assert!(!display.contains('@'));
    assert!(!display.contains('?'));
    assert_eq!(active["url"].as_str(), Some(display));
    assert_eq!(
        active["url_hash"].as_str(),
        Some(backup_url_hash.as_str()),
        "url_hash must come from the shared secrets layer over the raw URL"
    );
    let switches = runtime["recent_switches"].as_array().expect("switches");
    let event = switches.last().expect("switch event");
    for endpoint in ["from_source", "to_source"] {
        let url = event[endpoint]["url"]
            .as_str()
            .expect("redacted switch url");
        assert!(!url.contains('@') && !url.contains('?'), "{url}");
    }

    // Fail both sources: after grace, the 503 body and headers must not leak.
    backup.set_fail_http(true);
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&channel_key]["failed_idle_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never entered FailedIdle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let unavailable = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("503 request");
    assert_eq!(
        unavailable.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16()
    );
    assert_eq!(
        unavailable
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("2")
    );
    assert_eq!(
        unavailable
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = unavailable.text().await.expect("503 body");
    for secret in [
        "topsecret",
        "supersecret",
        "anothersecret",
        "header-secret-token",
        "cookie-secret",
        "alice",
        "bob",
    ] {
        assert!(!body.contains(secret), "503 body leaked {secret:?}: {body}");
    }
    let body_json: Value = serde_json::from_str(&body).expect("503 JSON");
    assert!(body_json["error_code"].is_string());

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_exhaustion_returns_503_with_retry_after() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let mut channels = Vec::new();
    let mut ids = Vec::new();
    for index in 0..2 {
        let (channel, channel_ids) = make_channel(
            "容量",
            &format!("CAP-{index}"),
            vec![format!(
                "{}/source/primary/index.m3u8?c={index}",
                fake.base_url
            )],
        );
        channels.push(channel);
        ids.push(channel_ids[0].clone());
    }
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.max_streams = 1;
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(settings, iptv_rs::catalog::Catalog::from_channels(channels)).await;
    let client = reqwest::Client::new();

    let first = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    let _ = first.bytes().await.expect("playlist");
    // Run the request while the first channel still holds the only slot.
    let second = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[1]))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("capacity request");
    assert_eq!(
        second.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16()
    );
    assert_eq!(
        second
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("2")
    );
    assert_eq!(
        second
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let json: Value = second.json().await.expect("capacity JSON");
    assert_eq!(json["error_code"], "capacity_reached");
    assert_eq!(json["max_streams"], 1);
    assert_eq!(json["active_count"], 1);

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grace_serves_old_playlist_200_then_503_then_recovers_200_with_new_sequence() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "恢复",
        "GRACE",
        vec![
            format!("{}/source/primary/index.m3u8", fake.base_url),
            format!("{}/source/backup/index.m3u8", fake.base_url),
        ],
    );
    let channel_key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.reconnect_grace_min_seconds = 1.0;
    settings.reconnect_grace_max_seconds = 1.0;
    settings.reconnect_grace_startup_budget_seconds = 0.0;
    settings.stall_timeout_seconds = 1.0;
    settings.first_segment_timeout_seconds = 1.5;
    settings.failed_idle_retry_initial_seconds = 0.3;
    settings.failed_idle_retry_max_seconds = 1.0;
    settings.same_source_retries = 0;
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
    let first_body = first.bytes().await.expect("initial playlist");
    let first_playlist = parse_media_playlist(&first_body);
    let old_media_sequence = first_playlist.media_sequence;

    // Fail both candidates: primary stalls (hard stall switch), backup 503s.
    primary.stall();
    backup.set_fail_http(true);
    let deadline = Instant::now() + Duration::from_secs(15);
    let failed_snapshot = loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&channel_key]["failed_idle_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break runtime["channels"][&channel_key].clone();
        }
        assert!(
            Instant::now() < deadline,
            "channel never entered FailedIdle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let frozen_media_sequence = failed_snapshot["media_sequence"].as_u64().unwrap_or(0);
    let frozen_latest = failed_snapshot["latest_published_segment"]
        .as_u64()
        .unwrap_or(0);
    let grace_remaining = failed_snapshot["grace_remaining_ms"].as_u64().unwrap_or(0);
    assert!(
        grace_remaining > 0,
        "FailedIdle must expose the shared grace window: {failed_snapshot}"
    );

    // Inside the grace window any client receives the last complete playlist
    // with 200 and without advancing the media sequence.
    let grace_response = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .expect("grace playlist request");
    assert_eq!(
        grace_response.status().as_u16(),
        StatusCode::OK.as_u16(),
        "grace window must serve old playlist 200"
    );
    let grace_body = grace_response.bytes().await.expect("grace body");
    let grace_playlist = parse_media_playlist(&grace_body);
    assert_eq!(grace_playlist.media_sequence, frozen_media_sequence);
    let (_, grace_last_seq) = playlist_sequence_range(&grace_playlist);
    assert!(
        grace_last_seq <= frozen_latest.max(grace_last_seq),
        "grace playlist must not publish new segments"
    );
    assert!(
        !grace_body
            .windows(b"#EXT-X-DISCONTINUITY\n".len())
            .any(|window| window == b"#EXT-X-DISCONTINUITY\n"),
        "no new source segment means no new discontinuity"
    );

    // After the grace deadline the same channel returns 503 + Retry-After.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let unavailable = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .expect("post-grace request");
    assert_eq!(
        unavailable.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "post-grace must return 503"
    );
    assert_eq!(
        unavailable
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("2")
    );
    assert_eq!(
        unavailable
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let unavailable_json: Value = unavailable.json().await.expect("503 JSON");
    assert!(unavailable_json["error_code"].is_string());

    // Restore the origin; FailedIdle background recovery must publish a new
    // playlist with a discontinuity and a strictly higher media sequence.
    primary.resume();
    backup.set_fail_http(false);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&channel_key]["state"] == "playing"
            && runtime["channels"][&channel_key]["recovered_total"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "FailedIdle never recovered: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let recovered = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .expect("recovered playlist");
    assert_eq!(recovered.status().as_u16(), StatusCode::OK.as_u16());
    let recovered_body = recovered.bytes().await.expect("recovered body");
    let recovered_playlist = parse_media_playlist(&recovered_body);
    assert!(
        recovered_playlist.media_sequence > old_media_sequence,
        "recovered playlist must not regress media sequence"
    );
    assert!(
        recovered_playlist.media_sequence >= frozen_media_sequence,
        "recovered sequence must advance past the grace snapshot"
    );
    assert!(
        recovered_playlist
            .segments
            .iter()
            .any(|segment| segment.discontinuity),
        "first segment of the new session must carry a discontinuity"
    );
    assert!(recovered_playlist.discontinuity_sequence >= first_playlist.discontinuity_sequence);

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_idle_recovers_in_background_and_stops_after_idle_timeout() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, _backup) = spawn_fake_hls(segments, 4).await;
    primary.set_fail_http(true);
    primary.stall();

    let (channel, ids) = make_channel(
        "后台恢复",
        "BG",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let channel_key = channel.key.as_str().to_string();
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Copy);
    settings.idle_seconds = 2.0;
    settings.first_segment_timeout_seconds = 0.8;
    settings.stall_timeout_seconds = 0.8;
    settings.reconnect_grace_min_seconds = 0.5;
    settings.reconnect_grace_max_seconds = 0.5;
    settings.reconnect_grace_startup_budget_seconds = 0.0;
    settings.failed_idle_retry_initial_seconds = 0.25;
    settings.failed_idle_retry_max_seconds = 0.8;
    settings.same_source_retries = 0;
    settings.playlist_wait_seconds = 0.4;
    settings.startup_min_segments = 2;
    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();

    // First request cannot produce a playlist; it must return 503 quickly and
    // the channel enters FailedIdle with a scheduled background retry.
    let response = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("initial request");
    assert_eq!(
        response.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16()
    );
    assert!(response.headers().contains_key("retry-after"));
    let _ = response.bytes().await.expect("503 body");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&channel_key];
        if snapshot["failed_idle_total"].as_u64().unwrap_or(0) >= 1 {
            assert_eq!(snapshot["state"], "failed_idle");
            assert!(snapshot["next_retry_at"].is_string());
            assert!(snapshot["next_retry_in_seconds"].is_number());
            assert!(snapshot["last_error_class"].is_string());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never entered FailedIdle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Restore the origin and do not touch the playlist endpoint: background
    // recovery alone must bring the channel back to Playing.
    primary.set_fail_http(false);
    primary.resume();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&channel_key];
        if snapshot["state"] == "playing" && snapshot["recovered_total"].as_u64().unwrap_or(0) >= 1
        {
            assert!(snapshot["next_retry_at"].is_null());
            assert_eq!(snapshot["active_source"]["index"], 0);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "FailedIdle background recovery did not recover: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let recovered = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("recovered playlist");
    assert_eq!(recovered.status().as_u16(), StatusCode::OK.as_u16());
    let _ = recovered.bytes().await.expect("playlist");

    // Break the source again; with same-source retries disabled the channel
    // falls to FailedIdle, then stops background retries after idle_seconds.
    primary.set_fail_http(true);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        if runtime["channels"][&channel_key]["state"] == "failed_idle" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "channel never returned to FailedIdle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&channel_key];
        if snapshot["state"] == "idle" {
            assert!(snapshot["next_retry_at"].is_null());
            let failed_before = snapshot["failed_idle_total"].as_u64().unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let later = runtime_json(&client, &app.base_url).await;
            assert_eq!(later["channels"][&channel_key]["state"], "idle");
            assert_eq!(
                later["channels"][&channel_key]["failed_idle_total"].as_u64(),
                Some(failed_before),
                "background retries must stop after idle timeout"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "FailedIdle did not stop retrying after idle timeout: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    app.stop().await;
    fake.stop().await;
}

/// Gate A SLO regression: tv_fast's default 1.5s wait is deliberately
/// non-blocking. A cold /hls request returns 503 + Retry-After at ~1.5s
/// (never blocking for 10s/30s), the producer keeps starting in the
/// background, and a later request receives the publishable playlist (200).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tv_fast_default_playlist_wait_returns_retryable_503_then_recovers() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    std::fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;

    let (channel, ids) = make_channel(
        "TVFAST",
        "Cold-Start",
        vec![format!("{}/source/primary/index.m3u8", fake.base_url)],
    );
    let output_dir = directory.path().join("output");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    let mut settings = base_settings(&output_dir, TranscodeMode::Normalize);
    settings.apply_tv_fast_profile();
    settings.runtime_dir = Some(output_dir.join("runtime"));
    settings.idle_seconds = 30.0;
    settings.first_segment_timeout_seconds = 6.0;
    settings.stall_timeout_seconds = 3.0;
    assert!(
        (settings.playlist_wait_seconds - 1.5).abs() < f64::EPSILON,
        "tv_fast default playlist wait must stay at 1.5s"
    );
    assert_eq!(
        settings.playlist_wait_seconds,
        Settings::default().playlist_wait_seconds,
        "test must exercise the shipped tv_fast default"
    );

    let app = RunningApp::start(
        settings,
        iptv_rs::catalog::Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = reqwest::Client::new();
    let playlist_url = format!("{}/hls/{}.m3u8", app.base_url, ids[0]);

    let started = Instant::now();
    let first = client
        .get(&playlist_url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .expect("first cold /hls request must complete");
    let elapsed = started.elapsed();
    assert_eq!(
        first.status().as_u16(),
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "cold first /hls must return a retryable 503 at the 1.5s SLO"
    );
    assert!(
        first.headers().contains_key("retry-after"),
        "503 response must carry Retry-After"
    );
    let body = first.text().await.expect("first 503 body");
    assert!(
        body.contains("playlist_not_ready") || body.contains("startup_timeout"),
        "unexpected 503 body: {body}"
    );
    assert!(
        elapsed >= Duration::from_millis(1200),
        "first request returned before the configured 1.5s wait: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "first request blocked past the 1.5s SLO: {elapsed:?}"
    );

    // The producer started by the first request keeps running in the
    // background; retrying gets the playlist without another cold start.
    let recovered = wait_for_playlist_200(&client, &playlist_url, Duration::from_secs(20)).await;
    assert_eq!(recovered.status().as_u16(), StatusCode::OK.as_u16());
    let recovered_body = recovered.bytes().await.expect("recovered playlist body");
    assert!(
        !recovered_body.is_empty(),
        "recovered playlist must not be empty"
    );

    app.stop().await;
    fake.stop().await;
}
