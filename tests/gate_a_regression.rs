#![allow(clippy::field_reassign_with_default)]
//! Gate A independent-acceptance regression tests: immutable actor/channel
//! identity, fresh generation APIs, checksum-checked compatibility reads,
//! AAC-LC copy guard, SPS/PPS ordering, permanent 4xx retry policy, rollback
//! marker/pointer ordering, CORS Retry-After exposure and actual copy-group
//! verification.

mod gate_a_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gate_a_support::*;
use iptv_rs::catalog::Catalog;
use iptv_rs::config::{Settings, TranscodeMode};
use iptv_rs::domain::channel::{ChannelDefinition, ChannelKey};
use iptv_rs::domain::source::SourceMetadata;
use iptv_rs::generation::{
    GenerationArtifacts, GenerationDraft, GenerationFile, commit_generation, load_pointer,
    rollback_to_generation_with_runtime_dir, try_load_current,
};
use iptv_rs::hls::registry::Registry;
use iptv_rs::hls::sequence_state::{SequenceStateStore, resolve_state_dir};
use iptv_rs::hls::ts_validate::{TsRequirements, validate_ts_bytes};
use iptv_rs::identity::IdentitySnapshotMeta;
use iptv_rs::secrets::SecretStore;
use iptv_rs::update::config::UpdateConfig;
use iptv_rs::update::model::{ChannelPlan, TestStatus, UpdateCandidate};
use iptv_rs::update::output::write_outputs;
use reqwest::StatusCode;
use serde_json::Value;

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()
        .expect("http client")
}

async fn get_text(client: &reqwest::Client, url: &str) -> (StatusCode, String) {
    let response = client.get(url).send().await.expect("GET request");
    let status = response.status();
    let body = response.text().await.expect("response body");
    (status, body)
}

fn local_config(output_dir: &Path, runtime_dir: &Path) -> UpdateConfig {
    let mut config = UpdateConfig::default();
    config.output_dir = output_dir.to_path_buf();
    config.runtime_dir = Some(runtime_dir.to_path_buf());
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;
    config.open_m3u_result = true;
    config.open_rtmp = true;
    config.open_update_time = false;
    config.logo_url = String::new();
    config.open_headers = false;
    config
}

fn candidate(url: &str, order: usize) -> UpdateCandidate {
    let mut candidate = UpdateCandidate::new(
        url,
        BTreeMap::new(),
        iptv_rs::domain::source::SourceOrigin::Local,
        None,
        order,
    );
    candidate.tested = true;
    candidate.valid = true;
    candidate.selected = true;
    candidate.output_order = Some(order);
    candidate.status = TestStatus::Valid;
    candidate
}

fn plan(category: &str, name: &str, urls: &[String]) -> ChannelPlan {
    ChannelPlan {
        key: ChannelKey::from_names(category, name),
        channel_id: None,
        category: category.to_string(),
        name: name.to_string(),
        primary: name.to_string(),
        normalized: name.to_string(),
        logo: None,
        candidates: urls
            .iter()
            .enumerate()
            .map(|(order, url)| candidate(url, order))
            .collect(),
    }
}

async fn write_run(config: &UpdateConfig, run_id: &str, channels: &mut [ChannelPlan]) {
    write_outputs(config, run_id, "2027-01-02 00:00:00", channels, &[], &[])
        .await
        .expect("write_outputs");
}

fn identity_meta() -> IdentitySnapshotMeta {
    IdentitySnapshotMeta {
        schema: "identity-registry@1".to_string(),
        revision: 0,
        checksum: "sha256:empty".to_string(),
        record_count: 0,
    }
}

/// Minimal generation carrying only result.txt (same shape the acceptance
/// reproducer uses for external generation writes).
fn write_result_generation(output: &Path, run_id: &str, result: &str) {
    let mut secrets = SecretStore::empty();
    let meta = secrets
        .save_atomic(
            &output.join("candidate-secrets.v1.json"),
            "candidate-secrets.v1.json",
        )
        .expect("save empty secret store");
    let mut draft = GenerationDraft::new(run_id, "2027-01-02T00:00:00Z", identity_meta(), meta);
    draft.files.push(GenerationFile::new(
        "result.txt",
        result.as_bytes().to_vec(),
    ));
    draft.artifacts = GenerationArtifacts {
        result_txt: Some("result.txt".to_string()),
        ..Default::default()
    };
    commit_generation(output, draft, &secrets).expect("commit generation");
}

async fn wait_for_runtime<F>(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
    mut predicate: F,
    label: &str,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let runtime = runtime_json(client, base_url).await;
        if predicate(&runtime) {
            return runtime;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label}: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn generate_video_only_segments(directory: &Path) -> Vec<PathBuf> {
    let pattern = directory.join("vonly-%03d.ts");
    let output = std::process::Command::new(FFMPEG)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=20",
            "-t",
            "4",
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
            "-an",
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
        .expect("ffmpeg video-only fixture must start");
    assert!(
        output.status.success(),
        "ffmpeg video-only fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut segments: Vec<PathBuf> = fs::read_dir(directory)
        .expect("fixture directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "ts"))
        .collect();
    segments.sort();
    assert!(segments.len() >= 6, "expected at least 6 segments");
    segments
}

/// Blocker 1 + 2: a category change/rename must keep the immutable canonical
/// channel_id, reuse the same running actor and sequence state, and API
/// endpoints must observe an externally committed generation immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_preserves_actor_sequence_and_candidates_api_is_fresh() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let source_url = format!("{}/source/primary/index.m3u8", fake.base_url);

    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);

    let mut run1 = vec![plan("CatA", "Chan", std::slice::from_ref(&source_url))];
    write_run(&config, "run-1", &mut run1).await;
    let channel_id = run1[0]
        .channel_id
        .clone()
        .expect("canonical channel id minted");
    let key1 = ChannelKey::from_names("CatA", "Chan").as_str().to_string();

    let mut settings = base_settings(&output, TranscodeMode::Copy);
    settings.runtime_dir = Some(runtime.clone());
    settings.idle_seconds = 30.0;
    let catalog = Catalog::load(&output, None).expect("initial catalog");
    let app = RunningApp::start(settings, catalog).await;
    let client = http_client();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{channel_id}.m3u8", app.base_url),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let _ = response.bytes().await.expect("playlist bytes");

    let runtime1 = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(15),
        |runtime| {
            runtime["channels"][&key1]["state"] == "playing"
                && runtime["channels"][&key1]["next_media_sequence"]
                    .as_u64()
                    .unwrap_or(0)
                    >= 4
                && runtime["channels"][&key1]["producer_pid"].is_u64()
        },
        "run-1 playing with sequence",
    )
    .await;
    let pid1 = runtime1["channels"][&key1]["producer_pid"]
        .as_u64()
        .expect("producer pid");
    let seq1 = runtime1["channels"][&key1]["next_media_sequence"]
        .as_u64()
        .expect("next media sequence");

    // Category change with the same source/name must keep the canonical id.
    let mut run2 = vec![plan("CatB", "Chan", std::slice::from_ref(&source_url))];
    write_run(&config, "run-2", &mut run2).await;
    assert_eq!(
        run2[0].channel_id.as_deref(),
        Some(channel_id.as_str()),
        "category change must preserve canonical channel id"
    );
    let key2 = ChannelKey::from_names("CatB", "Chan").as_str().to_string();

    // External generation write: API reads must refresh without waiting for a
    // /hls request, and both APIs must agree on the committed generation.
    let (status, generation_body) =
        get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{generation_body}");
    let generation: Value = serde_json::from_str(&generation_body).expect("generation JSON");
    assert_eq!(generation["run_id"], "run-2");
    assert_eq!(generation["catalog"]["run_id"], "run-2");

    let (status, candidates_body) =
        get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{candidates_body}");
    let candidates: Value = serde_json::from_str(&candidates_body).expect("candidates JSON");
    assert_eq!(candidates["generation"]["run_id"], "run-2");
    assert_eq!(candidates["channels"][0]["channel_key"], key2.as_str());

    // Same actor/producer keeps running; sequence never regresses and the old
    // mutable key disappears from runtime state.
    let runtime2 = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key2]["state"] == "playing",
        "run-2 playing after rename",
    )
    .await;
    assert_eq!(
        runtime2["channels"][&key2]["producer_pid"].as_u64(),
        Some(pid1),
        "category change must reuse the running producer: {runtime2}"
    );
    let seq2 = runtime2["channels"][&key2]["next_media_sequence"]
        .as_u64()
        .expect("run-2 sequence");
    assert!(
        seq2 >= seq1,
        "MEDIA-SEQUENCE regressed over rename: {seq1} -> {seq2}"
    );
    assert!(
        runtime2["channels"][&key1].is_null(),
        "old mutable channel key must disappear from runtime: {runtime2}"
    );

    let after_rename = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(8),
        |runtime| {
            runtime["channels"][&key2]["next_media_sequence"]
                .as_u64()
                .unwrap_or(0)
                > seq2
        },
        "sequence advancing after rename",
    )
    .await;
    assert!(
        after_rename["channels"][&key2]["next_media_sequence"]
            .as_u64()
            .unwrap_or(0)
            > seq2
    );

    // Canonical URL still works; sequence state lives under the immutable id.
    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{channel_id}.m3u8", app.base_url),
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let _ = response.bytes().await;
    let state_path = runtime
        .join("state")
        .join("channels")
        .join(format!("{channel_id}.json"));
    assert!(
        state_path.is_file(),
        "sequence state must be keyed by canonical channel_id: {}",
        state_path.display()
    );
    let legacy_state = runtime
        .join("state")
        .join("channels")
        .join(format!("{key1}.json"));
    assert!(
        !legacy_state.exists(),
        "sequence state must not be keyed by the mutable channel key"
    );

    app.stop().await;
    fake.stop().await;
}

/// Blocker 2: an external generation commit (union-style minimal generation)
/// must refresh /api/candidates catalog state, not leave an older catalog.
#[tokio::test]
async fn external_generation_commit_refreshes_candidates_api() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    write_result_generation(&output, "run-1", "OldName,http://old.example/live.m3u8\n");

    let mut settings = Settings::default();
    settings.output_dir = output.clone();
    settings.runtime_dir = Some(runtime);
    settings.public_url = Some("http://test".to_string());
    let old_catalog = Catalog::from_channels(vec![ChannelDefinition {
        key: ChannelKey::from_names("OldCat", "OldName"),
        name: "OldName".to_string(),
        category: "OldCat".to_string(),
        candidates: Vec::new(),
    }]);
    let app = RunningApp::start(settings, old_catalog).await;
    let client = http_client();

    // Commit run-2 after the app started, without hitting /hls.
    write_result_generation(&output, "run-2", "NewName,http://new.example/live.m3u8\n");

    let (status, generation_body) =
        get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{generation_body}");
    let generation: Value = serde_json::from_str(&generation_body).expect("generation JSON");
    assert_eq!(generation["run_id"], "run-2");
    assert_eq!(generation["catalog"]["run_id"], "run-2");

    let (status, candidates_body) =
        get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{candidates_body}");
    let candidates: Value = serde_json::from_str(&candidates_body).expect("candidates JSON");
    assert_eq!(candidates["generation"]["run_id"], "run-2");
    assert_eq!(
        candidates["channels"][0]["name"], "NewName",
        "candidates API must not serve a stale catalog: {candidates}"
    );

    app.stop().await;
}

/// Blocker 3: corrupting a generation file after it was cached must never
/// serve the corrupt bytes — fall back to the previous committed generation,
/// and fail closed (503) when no valid generation remains.
#[tokio::test]
async fn corrupted_cached_generation_falls_back_or_fails_closed() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    write_result_generation(&output, "run-1", "OldName,http://old.example/live.m3u8\n");
    write_result_generation(&output, "run-2", "NewName,http://new.example/live.m3u8\n");

    let mut settings = Settings::default();
    settings.output_dir = output.clone();
    settings.runtime_dir = Some(runtime.clone());
    settings.public_url = Some("http://test".to_string());
    let app = RunningApp::start(settings, Catalog::default()).await;
    let client = http_client();

    // First read caches the verified run-2 generation view.
    let (status, first) = get_text(&client, &format!("{}/txt", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(first.contains("new.example"), "{first}");

    // Corrupt the current generation's result.txt after it was cached.
    let corrupt_path = output.join("generations/run-2/result.txt");
    fs::write(&corrupt_path, "CORRUPTED-CURRENT-GENERATION").expect("corrupt generation file");

    let (status, second) = get_text(&client, &format!("{}/txt", app.base_url)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "corrupt current generation must fall back to previous committed generation: {second}"
    );
    assert!(
        !second.contains("CORRUPTED-CURRENT-GENERATION"),
        "corrupt generation bytes were served: {second}"
    );
    assert!(
        second.contains("old.example"),
        "expected fallback to run-1 content, got: {second}"
    );

    let (status, generation_body) =
        get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{generation_body}");
    let generation: Value = serde_json::from_str(&generation_body).expect("generation JSON");
    assert_eq!(generation["run_id"], "run-1");
    assert_eq!(generation["fallback_from"], "run-2");
    assert_eq!(generation["catalog"]["run_id"], "run-1");
    app.stop().await;

    // No previous generation: corruption must fail closed instead of 200.
    let output2 = directory.path().join("output2");
    let runtime2 = directory.path().join("runtime2");
    fs::create_dir_all(&output2).expect("output2");
    fs::create_dir_all(&runtime2).expect("runtime2");
    write_result_generation(&output2, "run-only", "Only,http://only.example/live.m3u8\n");
    let mut settings2 = Settings::default();
    settings2.output_dir = output2.clone();
    settings2.runtime_dir = Some(runtime2);
    settings2.public_url = Some("http://test".to_string());
    let app2 = RunningApp::start(settings2, Catalog::default()).await;
    let client2 = http_client();
    let (status, first) = get_text(&client2, &format!("{}/txt", app2.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(first.contains("only.example"));

    fs::write(
        output2.join("generations/run-only/result.txt"),
        "CORRUPTED-ONLY-GENERATION",
    )
    .expect("corrupt only generation file");
    let (status, body) = get_text(&client2, &format!("{}/txt", app2.base_url)).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "corrupt generation without fallback must fail closed: {body}"
    );
    assert!(!body.contains("CORRUPTED-ONLY-GENERATION"));
    app2.stop().await;
}

/// Blocker 4: copy must never publish a video-only TS; without AAC-LC audio the
/// session is rejected instead of going 200.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_only_source_is_never_published_in_copy_mode() {
    let directory = tempdir();
    let source_dir = directory.path().join("video-only");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_video_only_segments(&source_dir);
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let (channel, ids) = make_channel("VOnly", "NoAudio", vec![url]);
    let key = channel.key.as_str().to_string();

    let output = directory.path().join("output");
    fs::create_dir_all(&output).expect("output dir");
    let mut settings = base_settings(&output, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.failed_idle_retry_initial_seconds = 0.0;
    settings.failed_idle_retry_max_seconds = 0.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = http_client();

    // Poll for several seconds: no request may ever observe a 200 playlist.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let response = client
            .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
            .send()
            .await
            .expect("playlist request");
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        assert_ne!(
            status,
            StatusCode::OK,
            "video-only copy playlist must never be published: {body}"
        );
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert!(body.contains("error_code"), "{body}");
        }
        let runtime = runtime_json(&client, &app.base_url).await;
        let snapshot = &runtime["channels"][&key];
        assert_eq!(
            snapshot["segments_published_total"].as_u64().unwrap_or(0),
            0,
            "video-only TS must not be published: {snapshot}"
        );
        assert_ne!(snapshot["playlist_ready"], true);
        if snapshot["state"] == "failed_idle" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "video-only source never reached failed_idle: {runtime}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    app.stop().await;
    fake.stop().await;
}

/// New blocker: `/epg/epg.xml` and `/epg/epg.gz` must both serve the current
/// output EPG even when a generation pointer exists (EPG is produced outside
/// the immutable generation).
#[tokio::test]
async fn epg_xml_and_gz_are_consistent_with_generation_pointer() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(output.join("epg")).expect("epg dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    write_result_generation(
        &output,
        "run-epg",
        "Dummy,http://example.invalid/live.m3u8\n",
    );
    fs::write(output.join("epg/epg.xml"), "<tv><channel id=\"c1\"/></tv>").expect("epg.xml");
    fs::write(output.join("epg/epg.gz"), [0x1f_u8, 0x8b, 0x08, 0x00]).expect("epg.gz");

    let mut settings = Settings::default();
    settings.output_dir = output.clone();
    settings.runtime_dir = Some(runtime);
    settings.public_url = Some("http://home.lan:28001".to_string());
    let app = RunningApp::start(settings, Catalog::default()).await;
    let client = http_client();

    let (status, xml_body) = get_text(&client, &format!("{}/epg/epg.xml", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{xml_body}");
    assert!(xml_body.contains("<tv>"), "{xml_body}");

    let gz_response = client
        .get(format!("{}/epg/epg.gz", app.base_url))
        .send()
        .await
        .expect("epg.gz");
    assert_eq!(gz_response.status(), StatusCode::OK);
    assert_eq!(
        gz_response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/gzip")
    );
    let gz_bytes = gz_response.bytes().await.expect("epg.gz bytes");
    assert_eq!(&gz_bytes[..], &[0x1f, 0x8b, 0x08, 0x00]);

    // Both endpoints agree when the EPG outputs are absent.
    fs::remove_file(output.join("epg/epg.xml")).expect("remove epg.xml");
    fs::remove_file(output.join("epg/epg.gz")).expect("remove epg.gz");
    let (xml_status, _) = get_text(&client, &format!("{}/epg/epg.xml", app.base_url)).await;
    let (gz_status, _) = get_text(&client, &format!("{}/epg/epg.gz", app.base_url)).await;
    assert_eq!(xml_status, StatusCode::NOT_FOUND);
    assert_eq!(gz_status, StatusCode::NOT_FOUND);

    app.stop().await;
}

/// Blocker 5: SPS/PPS appearing after the first IDR must be rejected.
#[test]
fn sps_pps_after_first_idr_are_rejected() {
    let bytes = include_bytes!("fixtures/sps_after_idr.ts");
    let requirements = TsRequirements {
        require_h264: true,
        require_sps_pps: true,
        require_first_frame_idr: true,
        require_audio_aac_lc: false,
        ..TsRequirements::default()
    };
    let error = validate_ts_bytes(bytes, &requirements)
        .expect_err("SPS/PPS after first IDR must be rejected");
    assert_eq!(error.reason, "sps_pps_after_idr", "{error}");
}

/// Blocker 6: a permanent HTTP 404 after a playing session must switch/fail
/// immediately without any same-source retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permanent_http_404_is_not_retried_same_source() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, _backup) = spawn_fake_hls(segments, 6).await;
    let url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let (channel, ids) = make_channel("Retry404", "Permanent404", vec![url]);
    let key = channel.key.as_str().to_string();

    let output = directory.path().join("output");
    fs::create_dir_all(&output).expect("output dir");
    let mut settings = base_settings(&output, TranscodeMode::Copy);
    settings.idle_seconds = 30.0;
    settings.stall_timeout_seconds = 2.0;
    settings.same_source_retries = 3;
    settings.failed_idle_retry_initial_seconds = 0.0;
    settings.failed_idle_retry_max_seconds = 0.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = http_client();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let _ = response.bytes().await.expect("playlist bytes");
    let _ = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key]["state"] == "playing",
        "playing before 404",
    )
    .await;

    // Flip the upstream to permanent 404.
    primary.set_fail_status(Some(404));
    let failed = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key]["state"] == "failed_idle",
        "failed_idle after 404",
    )
    .await;
    let snapshot = &failed["channels"][&key];
    assert_eq!(
        snapshot["reconnect_total"].as_u64().unwrap_or(0),
        0,
        "permanent 404 must not trigger same-source retries: {snapshot}"
    );
    assert_eq!(
        snapshot["producer_restarts_total"].as_u64().unwrap_or(0),
        0,
        "permanent 404 must not restart the producer: {snapshot}"
    );
    assert_eq!(snapshot["switch_count"].as_u64().unwrap_or(0), 0);
    let last_error = snapshot["last_error_class"].as_str().unwrap_or("");
    assert!(
        last_error.contains("404"),
        "expected permanent HTTP 404 classification, got {last_error:?}: {snapshot}"
    );

    app.stop().await;
    fake.stop().await;
}

/// Blocker 7: rollback must publish the pointer before the reload marker, and
/// a stale/matching marker must not hide a pointer change from reload_if_changed.
#[tokio::test]
async fn rollback_marker_pointer_order_and_stale_marker_recovery() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);
    let url1 = "http://127.0.0.1:1/one.m3u8".to_string();
    let url2 = "http://127.0.0.1:1/two.m3u8".to_string();
    let mut run1 = vec![plan("CLI", "One", std::slice::from_ref(&url1))];
    write_run(&config, "run-1", &mut run1).await;
    let mut run2 = vec![plan("CLI", "One", std::slice::from_ref(&url2))];
    write_run(&config, "run-2", &mut run2).await;

    let mut settings = Settings::default();
    settings.output_dir = output.clone();
    settings.runtime_dir = Some(runtime.clone());
    settings.public_url = Some("http://test".to_string());
    let catalog = Catalog::load(&output, None).expect("catalog");
    let app = RunningApp::start(settings, catalog).await;
    let client = http_client();

    let (status, body) = get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let generation: Value = serde_json::from_str(&body).expect("generation JSON");
    assert_eq!(generation["run_id"], "run-2");

    // Rollback writes mirrors, switches the pointer, then writes the marker.
    let outcome = rollback_to_generation_with_runtime_dir(&output, "run-1", Some(&runtime))
        .expect("rollback");
    assert_eq!(outcome.run_id, "run-1");
    let pointer = load_pointer(&output)
        .expect("pointer")
        .expect("generation pointer");
    assert_eq!(pointer.run_id, "run-1");
    let marker = fs::read_to_string(output.join("data").join("catalog.reload"))
        .expect("catalog.reload marker");
    assert_eq!(marker.trim(), "run-1");
    assert_eq!(
        outcome.reload_marker, "run-1",
        "marker and pointer must agree after rollback"
    );

    // Simulate the historical race where a reader already consumed the new
    // marker content while the pointer was still old: marker now matches the
    // app's last marker ("run-2") but the pointer is run-1. reload_if_changed
    // must detect the pointer/catalog mismatch and refresh anyway.
    fs::write(output.join("data").join("catalog.reload"), "run-2\n").expect("write stale marker");
    let (status, body) = get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let candidates: Value = serde_json::from_str(&body).expect("candidates JSON");
    assert_eq!(candidates["generation"]["run_id"], "run-1");

    let loaded = try_load_current(&output)
        .expect("load current")
        .expect("loaded generation");
    assert_eq!(loaded.manifest.run_id, "run-1");
    app.stop().await;
}

/// Blocker 8: cross-origin responses must expose Retry-After so the H5
/// verifier can honor 503 retry hints.
#[tokio::test]
async fn cors_exposes_retry_after_on_503() {
    let directory = tempdir();
    let output = directory.path().join("output");
    fs::create_dir_all(&output).expect("output dir");
    let channel = ChannelDefinition {
        key: ChannelKey::from_names("GateA", "NoSource"),
        name: "NoSource".to_string(),
        category: "GateA".to_string(),
        candidates: Vec::new(),
    };
    let channel_key = channel.key.as_str().to_string();
    let app = RunningApp::start(
        base_settings(&output, TranscodeMode::Normalize),
        Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = http_client();

    let response = client
        .get(format!("{}/hls/{channel_key}.m3u8", app.base_url))
        .header("Origin", "http://127.0.0.1:8080")
        .send()
        .await
        .expect("503 request");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("*")
    );
    let expose = response
        .headers()
        .get("access-control-expose-headers")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        expose.contains("retry-after"),
        "Access-Control-Expose-Headers must include Retry-After, got {expose:?}"
    );
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("2")
    );
    app.stop().await;
}

/// Blocker 9: auto copy requires at least two candidates whose actual first
/// segments probe to the same fingerprint. Metadata-only agreement with a
/// mismatched backup must fall back to normalize instead of claiming copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_copy_requires_two_actually_verified_same_fingerprint_candidates() {
    let directory = tempdir();
    let primary_dir = directory.path().join("primary-src");
    let backup_dir = directory.path().join("backup-src");
    fs::create_dir_all(&primary_dir).expect("primary dir");
    fs::create_dir_all(&backup_dir).expect("backup dir");
    let primary_segments = generate_source_segments(&primary_dir, "h264");
    // Metadata claims 160x90 for both, but the backup actually differs.
    let backup_segments = generate_source_segments_with(&backup_dir, "h264", "320x180", 20, 4);
    let (fake_primary, _primary, _unused) = spawn_fake_hls(primary_segments, 4).await;
    let (fake_backup, _backup, _unused2) = spawn_fake_hls(backup_segments, 4).await;

    let metadata = SourceMetadata {
        video_codec: Some("avc1.42c00a".to_string()),
        audio_codec: Some("mp4a.40.2".to_string()),
        width: Some(160),
        height: Some(90),
        fps: Some(20.0),
        ..SourceMetadata::default()
    };
    let (channel, ids) = make_channel_with_metadata(
        "AutoCopy",
        "UnverifiedGroup",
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
    let output = directory.path().join("output");
    fs::create_dir_all(&output).expect("output dir");
    let mut settings = base_settings(&output, TranscodeMode::Auto);
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = http_client();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{}.m3u8", app.base_url, ids[0]),
        Duration::from_secs(25),
    )
    .await;
    assert_eq!(response.status().as_u16(), 200);
    let _ = response.bytes().await.expect("playlist bytes");

    let runtime = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key]["state"] == "playing",
        "auto session playing",
    )
    .await;
    let snapshot = &runtime["channels"][&key];
    assert_eq!(
        snapshot["profile"], "normalize",
        "metadata-only copy group with a mismatched backup must normalize: {snapshot}"
    );
    assert_eq!(
        snapshot["copy_verified_candidates"].as_u64().unwrap_or(0),
        0
    );

    // The candidate id used by the caller was the primary; still serving.
    let response = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .send()
        .await
        .expect("normalized playlist");
    assert_eq!(response.status(), StatusCode::OK);

    app.stop().await;
    fake_primary.stop().await;
    fake_backup.stop().await;
}

/// Auto copy pre-verification must run off the session-start path. On a source
/// whose first segment takes longer than `playlist_wait_seconds`, the first
/// `/hls` request must return a retryable 503 at the configured wait budget —
/// never after the background copy-verification budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_copy_verification_never_delays_first_hls_request() {
    let directory = tempdir();
    let source_dir = directory.path().join("slow-copy-src");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake_primary, primary, _unused) = spawn_fake_hls(segments.clone(), 4).await;
    let (fake_backup, backup, _unused2) = spawn_fake_hls(segments, 4).await;
    primary.set_segment_response_delay(Duration::from_millis(1500));
    backup.set_segment_response_delay(Duration::from_millis(1500));

    let metadata = SourceMetadata {
        video_codec: Some("avc1.42c00a".to_string()),
        audio_codec: Some("mp4a.40.2".to_string()),
        width: Some(160),
        height: Some(90),
        fps: Some(20.0),
        ..SourceMetadata::default()
    };
    let (channel, ids) = make_channel_with_metadata(
        "AutoCopySlow",
        "SlowFirstSegment",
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
    let output = directory.path().join("output");
    fs::create_dir_all(&output).expect("output dir");

    let mut settings = base_settings(&output, TranscodeMode::Auto);
    settings.playlist_wait_seconds = 0.5;
    settings.upstream_read_timeout_seconds = 2.0;
    settings.first_segment_timeout_seconds = 5.0;
    settings.idle_seconds = 30.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = http_client();

    let started = Instant::now();
    let response = client
        .get(format!("{}/hls/{}.m3u8", app.base_url, ids[0]))
        .timeout(Duration::from_millis(1700))
        .send()
        .await
        .expect("first /hls request must not wait for copy pre-verification");
    let elapsed = started.elapsed();
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "slow first segment should return a retryable 503"
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "first /hls latency {elapsed:?} exceeded playlist_wait_seconds plus margin; \
         copy pre-verification likely blocked the session-start path"
    );
    let body = response.text().await.expect("503 response body");
    assert!(
        body.contains("playlist_not_ready") || body.contains("startup_timeout"),
        "unexpected 503 body: {body}"
    );

    primary.set_segment_response_delay(Duration::ZERO);
    backup.set_segment_response_delay(Duration::ZERO);
    app.stop().await;
    fake_primary.stop().await;
    fake_backup.stop().await;
}

/// Review item 4: if a catalog swap fails after spawning some actors, those
/// actors must be cleaned up (RAII) and their sequence-state flock released;
/// otherwise the next reload can never open the store for those channels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_reload_cleans_up_spawned_actors_and_releases_sequence_locks() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);

    let url_a = "http://example.invalid/a.m3u8".to_string();
    let url_b = "http://example.invalid/b.m3u8".to_string();
    let mut channels = vec![
        plan("CCTV", "A", std::slice::from_ref(&url_a)),
        plan("CCTV", "B", std::slice::from_ref(&url_b)),
    ];
    write_run(&config, "run-two-channels", &mut channels).await;
    let key_a = ChannelKey::from_names("CCTV", "A");
    let actor_id_a = channels[0]
        .channel_id
        .clone()
        .expect("channel A canonical id");
    let actor_id_b = channels[1]
        .channel_id
        .clone()
        .expect("channel B canonical id");

    // Make B's actor directory uncreatable: runtime/hls/<B actor id> is a
    // regular file, so `create_dir_all(.../segments)` fails after A has spawned.
    fs::create_dir_all(runtime.join("hls")).expect("hls root");
    fs::write(runtime.join("hls").join(&actor_id_b), b"not a directory").expect("blocker file");

    let mut settings = base_settings(&output, TranscodeMode::Normalize);
    settings.runtime_dir = Some(runtime.clone());
    settings.persist_sequence_state = true;
    settings.sequence_reservation_block = 128;
    settings.poll_interval_ms = 20;
    settings.playlist_wait_seconds = 0.1;

    let registry = Registry::new(settings.clone(), Catalog::from_channels(Vec::new()))
        .await
        .expect("empty registry");
    let error = registry
        .reload_now()
        .await
        .expect_err("reload must fail while spawning channel B");
    assert!(
        format!("{error:#}")
            .to_ascii_lowercase()
            .contains("directory")
            || format!("{error:#}")
                .to_ascii_lowercase()
                .contains("os error"),
        "unexpected reload error: {error:#}"
    );
    assert!(
        registry.channel(&key_a).is_none(),
        "failed reload must not install a partial runtime"
    );

    // No orphan actor may still hold A's sequence-state flock.
    let state_dir = resolve_state_dir(
        &settings.effective_runtime_dir(),
        settings.state_dir.as_deref(),
    );
    let lock_check =
        SequenceStateStore::open(&state_dir, &actor_id_a, settings.sequence_reservation_block);
    assert!(
        lock_check.is_ok(),
        "failed reload leaked an actor still holding the sequence lock: {:?}",
        lock_check.err()
    );
    drop(lock_check);
    registry.shutdown_all().await;
}
