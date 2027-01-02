#![allow(clippy::field_reassign_with_default)]
//! Gate A cross-module integration: canonical/legacy/ambiguous HTTP routing,
//! generation-authoritative compatibility routes with rollback/repair, hot
//! actor reload without interrupting a running producer, redacted candidate
//! API and restricted secret-store path overrides.

mod gate_a_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gate_a_support::*;
use iptv_rs::catalog::{Catalog, CatalogLoadOptions};
use iptv_rs::compat::ids::{stable_channel_id, stable_result_id};
use iptv_rs::config::{Settings, TranscodeMode};
use iptv_rs::domain::channel::ChannelKey;
use iptv_rs::domain::source::{
    CANDIDATE_POOL_SCHEMA, CandidatePool, CandidateRecord, ChannelCandidatePool, SourceMetadata,
    SourceOrigin,
};
use iptv_rs::generation::{
    GenerationArtifacts, GenerationDraft, GenerationFile, commit_generation,
    repair_mirrors_with_runtime_dir, resolve_secret_store_path,
    rollback_to_generation_with_runtime_dir, try_load_current,
};
use iptv_rs::identity::{AmbiguousLegacyPolicy, IdentitySnapshotMeta};
use iptv_rs::secrets::{SecretEntry, SecretStore, display_url};
use iptv_rs::update::config::UpdateConfig;
use iptv_rs::update::model::{ChannelPlan, TestStatus, UpdateCandidate};
use iptv_rs::update::output::write_outputs;
use reqwest::StatusCode;
use serde_json::Value;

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
    let mut candidate =
        UpdateCandidate::new(url, BTreeMap::new(), SourceOrigin::Local, None, order);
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

fn legacy_id(url: &str) -> String {
    stable_result_id(url, Vec::<(String, Option<String>)>::new())
}

fn write_secret_entry(
    runtime: &Path,
    candidate_id: &str,
    url: &str,
    headers: BTreeMap<String, String>,
) {
    let path = SecretStore::path(runtime);
    let mut store = SecretStore::load(&path).unwrap_or_else(|_| SecretStore::empty());
    store.upsert(
        &SecretStore::secret_ref(candidate_id),
        SecretEntry {
            channel_key: "routing-fixture".to_string(),
            candidate_id: candidate_id.to_string(),
            url: url.to_string(),
            headers,
            created_at: String::new(),
            updated_at: String::new(),
        },
    );
    store
        .save_atomic(&path, "../runtime/candidate-secrets.v1.json")
        .expect("save secret store");
}

fn pool_candidate(candidate_id: &str, url: &str) -> CandidateRecord {
    CandidateRecord {
        candidate_id: candidate_id.to_string(),
        legacy_id: candidate_id.to_string(),
        public_url: format!("http://home.lan:28000/hls/{candidate_id}.m3u8"),
        legacy_url: format!("http://home.lan:28000/hls/{candidate_id}.m3u8"),
        url_hash: iptv_rs::secrets::url_hash(url),
        url_display: display_url(url),
        secret_ref: SecretStore::secret_ref(candidate_id),
        origin: SourceOrigin::Local,
        literal_family: "ipv4".to_string(),
        transport_families: vec!["ipv4".to_string()],
        fingerprint: iptv_rs::secrets::source_fingerprint(url, &BTreeMap::new()),
        header_names: Vec::new(),
        selectable: true,
        filter_reason: None,
        published_rank: Some(0),
        status: "valid".to_string(),
        metadata: SourceMetadata::default(),
        delay_ms: 1,
        speed_mib_s: 1.0,
        extra_info: None,
    }
}

/// Writes a committed generation with three channels: two sharing the same
/// legacy candidate id (ambiguous) plus one unique channel.
fn write_routing_generation(output: &Path, runtime: &Path) -> (String, String, String) {
    let shared_url = "http://alice:sharedpw@127.0.0.1:1/shared.m3u8?token=supersecret";
    let unique_url = "http://bob:uniquepw@127.0.0.1:1/unique.m3u8?token=uniquesecret";
    let shared_id = "shared-candidate".to_string();
    let unique_id = "unique-candidate".to_string();
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer routing-header-secret".to_string(),
    );
    write_secret_entry(runtime, &shared_id, shared_url, headers.clone());
    write_secret_entry(runtime, &unique_id, unique_url, headers);

    let channel_ids = [
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string(),
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".to_string(),
        "cccccccc-cccc-4ccc-8ccc-cccccccccccc".to_string(),
    ];
    let payload = CandidatePool {
        schema: CANDIDATE_POOL_SCHEMA.to_string(),
        run_id: "run-routing-1".to_string(),
        generated_at: "2027-01-02T00:00:00Z".to_string(),
        channels: vec![
            ChannelCandidatePool {
                channel_key: stable_channel_id("央视", "CCTV-1"),
                channel_id: Some(channel_ids[0].clone()),
                name: "CCTV-1".to_string(),
                category: "央视".to_string(),
                primary: "CCTV-1".to_string(),
                normalized: "cctv1".to_string(),
                logo: None,
                candidates: vec![pool_candidate(&shared_id, shared_url)],
                selected_candidate_ids: vec![shared_id.clone()],
            },
            ChannelCandidatePool {
                channel_key: stable_channel_id("央视", "CCTV-2"),
                channel_id: Some(channel_ids[1].clone()),
                name: "CCTV-2".to_string(),
                category: "央视".to_string(),
                primary: "CCTV-2".to_string(),
                normalized: "cctv2".to_string(),
                logo: None,
                candidates: vec![pool_candidate(&shared_id, shared_url)],
                selected_candidate_ids: vec![shared_id.clone()],
            },
            ChannelCandidatePool {
                channel_key: stable_channel_id("央视", "CCTV-3"),
                channel_id: Some(channel_ids[2].clone()),
                name: "CCTV-3".to_string(),
                category: "央视".to_string(),
                primary: "CCTV-3".to_string(),
                normalized: "cctv3".to_string(),
                logo: None,
                candidates: vec![pool_candidate(&unique_id, unique_url)],
                selected_candidate_ids: vec![unique_id.clone()],
            },
        ],
    };

    let mut store = SecretStore::load(&SecretStore::path(runtime)).expect("load secret store");
    let secret_meta = store
        .save_atomic(
            &SecretStore::path(runtime),
            "../runtime/candidate-secrets.v1.json",
        )
        .expect("save secret meta");
    let mut draft = GenerationDraft::new(
        "run-routing-1",
        "2027-01-02 00:00:00",
        IdentitySnapshotMeta {
            schema: "identity-registry@1".to_string(),
            revision: 1,
            checksum: "sha256:routing-identity".to_string(),
            record_count: 3,
        },
        secret_meta,
    );
    draft.files.push(GenerationFile::new(
        "data/candidate-pool.v1.json",
        serde_json::to_vec_pretty(&payload).expect("pool json"),
    ));
    draft.files.push(GenerationFile::new(
        "data/candidate-metadata.json",
        b"{}".to_vec(),
    ));
    draft
        .files
        .push(GenerationFile::new("result.txt", b"".to_vec()));
    draft
        .files
        .push(GenerationFile::new("hls.txt", b"".to_vec()));
    draft.artifacts = GenerationArtifacts {
        result_txt: Some("result.txt".to_string()),
        hls_txt: Some("hls.txt".to_string()),
        candidate_pool: Some("data/candidate-pool.v1.json".to_string()),
        candidate_metadata: Some("data/candidate-metadata.json".to_string()),
        ..GenerationArtifacts::default()
    };
    draft.channels = payload.channels.len();
    draft.candidates = payload
        .channels
        .iter()
        .map(|channel| channel.candidates.len())
        .sum();
    draft.selected_candidates = draft.candidates;
    commit_generation(output, draft, &store).expect("commit routing generation");
    (
        channel_ids[0].clone(),
        channel_ids[1].clone(),
        channel_ids[2].clone(),
    )
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client")
}

async fn get_text(client: &reqwest::Client, url: &str) -> (StatusCode, String) {
    let response = client.get(url).send().await.expect("GET request");
    let status = response.status();
    let body = response.text().await.expect("response body");
    (status, body)
}

fn integration_settings(
    output_dir: &Path,
    runtime_dir: &Path,
    transcode_mode: TranscodeMode,
) -> Settings {
    Settings {
        output_dir: output_dir.to_path_buf(),
        runtime_dir: Some(runtime_dir.to_path_buf()),
        public_url: Some("http://home.lan:28001".to_string()),
        playlist_wait_seconds: 0.05,
        startup_timeout_seconds: 0.2,
        first_segment_timeout_seconds: 0.2,
        stall_timeout_seconds: 0.5,
        failed_idle_retry_initial_seconds: 0.0,
        failed_idle_retry_max_seconds: 0.0,
        ffmpeg_path: FFMPEG.into(),
        ffprobe_path: FFPROBE.into(),
        transcode_mode,
        idle_seconds: 30.0,
        ..Settings::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn canonical_legacy_and_ambiguous_routing_is_consistent_and_redacted() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");

    let (channel_id_a, channel_id_b, channel_id_c) = write_routing_generation(&output, &runtime);
    let channel_ids = [channel_id_a, channel_id_b, channel_id_c];
    let shared_id = "shared-candidate".to_string();
    let unique_id = "unique-candidate".to_string();
    let unique_key = stable_channel_id("央视", "CCTV-3");

    let settings = integration_settings(&output, &runtime, TranscodeMode::Copy);

    // ---- ambiguous_legacy_policy=first (default compatibility) ----
    let catalog = Catalog::load_with_options(
        &output,
        None,
        CatalogLoadOptions {
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::First,
            secret_store_path: None,
        },
    )
    .expect("catalog first");
    let app = RunningApp::start(settings.clone(), catalog).await;
    let client = http_client();

    // Canonical channel id resolves and carries its canonical id header.
    let canonical_url = format!("{}/hls/{}.m3u8", app.base_url, channel_ids[0]);
    let canonical_response = client.get(&canonical_url).send().await.expect("canonical");
    let status = canonical_response.status();
    assert!(
        status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::OK,
        "canonical id must route (503/200), got {status}"
    );
    assert_eq!(
        canonical_response
            .headers()
            .get("x-iptv-canonical-channel-id")
            .and_then(|value| value.to_str().ok()),
        Some(channel_ids[0].as_str())
    );
    let _ = canonical_response.bytes().await;

    // Ambiguous legacy candidate id: policy=first routes to the first owner
    // and flags the ambiguity instead of silently guessing or 404/410.
    let ambiguous_url = format!("{}/hls/{shared_id}.m3u8", app.base_url);
    let ambiguous_response = client
        .get(&ambiguous_url)
        .send()
        .await
        .expect("ambiguous first");
    assert_eq!(
        ambiguous_response
            .headers()
            .get("x-iptv-ambiguous")
            .and_then(|value| value.to_str().ok()),
        Some("true"),
        "ambiguous first mapping must be flagged"
    );
    assert_eq!(
        ambiguous_response
            .headers()
            .get("x-iptv-canonical-channel-id")
            .and_then(|value| value.to_str().ok()),
        Some(channel_ids[0].as_str())
    );
    let status = ambiguous_response.status();
    assert!(
        status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::OK,
        "ambiguous first must route to first owner, got {status}"
    );
    let _ = ambiguous_response.bytes().await;

    // Unique legacy candidate id and legacy channel key both route.
    for identifier in [unique_id.as_str(), unique_key.as_str()] {
        let response = client
            .get(format!("{}/hls/{identifier}.m3u8", app.base_url))
            .send()
            .await
            .expect("legacy route");
        assert_ne!(response.status(), StatusCode::NOT_FOUND);
        assert_ne!(response.status(), StatusCode::GONE);
        assert!(
            response.headers().get("x-iptv-ambiguous").is_none(),
            "unique legacy id must not be marked ambiguous"
        );
        assert_eq!(
            response
                .headers()
                .get("x-iptv-canonical-channel-id")
                .and_then(|value| value.to_str().ok()),
            Some(channel_ids[2].as_str())
        );
        let _ = response.bytes().await;
    }

    // Unknown identifier is a JSON 404.
    let (status, body) = get_text(
        &client,
        &format!("{}/hls/unknown-channel.m3u8", app.base_url),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let json: Value = serde_json::from_str(&body).expect("404 JSON");
    assert_eq!(json["error_code"], "channel_not_found");

    // Candidate API: redacted metadata + canonical id + ambiguity markers.
    let (status, candidates_body) =
        get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    for secret in [
        "supersecret",
        "uniquesecret",
        "sharedpw",
        "uniquepw",
        "alice",
        "bob",
        "token=",
        "headers",
        "routing-header-secret",
    ] {
        assert!(
            !candidates_body.contains(secret),
            "candidate API leaked {secret:?}: {candidates_body}"
        );
    }
    let candidates: Value = serde_json::from_str(&candidates_body).expect("candidates JSON");
    let ambiguous_entries = candidates["ambiguous_legacy_ids"]
        .as_array()
        .expect("ambiguous_legacy_ids array");
    let shared_entry = ambiguous_entries
        .iter()
        .find(|entry| entry["legacy_id"] == shared_id.as_str())
        .expect("shared legacy id must be reported ambiguous");
    let affected: Vec<&str> = shared_entry["affected_channel_ids"]
        .as_array()
        .expect("affected ids")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(affected.len(), 2, "{affected:?}");
    assert!(affected.contains(&channel_ids[0].as_str()));
    assert!(affected.contains(&channel_ids[1].as_str()));
    let channel_entries = candidates["channels"].as_array().expect("channels array");
    let first_channel = channel_entries
        .iter()
        .find(|entry| entry["canonical_channel_id"] == channel_ids[0].as_str())
        .expect("first channel entry");
    let first_candidate = &first_channel["candidates"][0];
    assert_eq!(
        first_candidate["url_display"],
        "http://127.0.0.1:1/shared.m3u8"
    );
    assert!(
        first_candidate["url_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("sha256:"))
    );
    assert!(
        first_candidate.get("url").is_none(),
        "raw url key must not exist"
    );

    // Runtime API carries the same canonical id and ambiguity metadata.
    let (status, runtime_body) = get_text(&client, &format!("{}/api/runtime", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    for secret in ["supersecret", "uniquesecret", "sharedpw", "token="] {
        assert!(!runtime_body.contains(secret), "runtime leaked {secret:?}");
    }
    let runtime: Value = serde_json::from_str(&runtime_body).expect("runtime JSON");
    assert_eq!(
        runtime["catalog"]["ambiguous_legacy_policy"], "first",
        "runtime must expose the active ambiguity policy: {runtime}"
    );
    let runtime_ambiguous = runtime["catalog"]["ambiguous_legacy_ids"]
        .as_array()
        .expect("runtime ambiguous array");
    assert!(
        runtime_ambiguous
            .iter()
            .any(|entry| entry["legacy_id"] == shared_id.as_str())
    );
    let key0 = ChannelKey::from_names("央视", "CCTV-1");
    assert_eq!(
        runtime["channels"][key0.as_str()]["canonical_channel_id"],
        channel_ids[0].as_str()
    );
    app.stop().await;

    // ---- ambiguous_legacy_policy=reject ----
    let rejecting_catalog = Catalog::load_with_options(
        &output,
        None,
        CatalogLoadOptions {
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::Reject,
            secret_store_path: None,
        },
    )
    .expect("catalog reject");
    let app = RunningApp::start(settings, rejecting_catalog).await;
    let client = http_client();

    let response = client
        .get(format!("{}/hls/{shared_id}.m3u8", app.base_url))
        .send()
        .await
        .expect("ambiguous reject");
    assert_eq!(
        response.status(),
        StatusCode::GONE,
        "reject policy must return 410 Gone, not misroute or 404"
    );
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = response.text().await.expect("410 body");
    for secret in ["supersecret", "sharedpw", "alice", "token="] {
        assert!(!body.contains(secret), "410 body leaked {secret:?}: {body}");
    }
    let json: Value = serde_json::from_str(&body).expect("410 JSON");
    assert_eq!(json["error_code"], "ambiguous_legacy_id");
    assert_eq!(json["ambiguous"], true);
    let canonical_paths: Vec<&str> = json["canonical_paths"]
        .as_array()
        .expect("canonical_paths")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(canonical_paths.contains(&format!("/hls/{}.m3u8", channel_ids[0]).as_str()));
    assert!(canonical_paths.contains(&format!("/hls/{}.m3u8", channel_ids[1]).as_str()));
    assert!(json["migration_hint"].is_string());

    // Canonical id and non-ambiguous legacy ids are unaffected by reject.
    for identifier in [channel_ids[0].as_str(), unique_id.as_str()] {
        let response = client
            .get(format!("{}/hls/{identifier}.m3u8", app.base_url))
            .send()
            .await
            .expect("route under reject");
        assert_ne!(response.status(), StatusCode::GONE);
        assert_ne!(response.status(), StatusCode::NOT_FOUND);
        let _ = response.bytes().await;
    }
    app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compatibility_routes_follow_the_committed_generation_through_rollback_and_repair() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);

    let url_v1 = "http://alice:pw1@127.0.0.1:1/v1.m3u8?token=run1secret";
    let url_v2 = "http://bob:pw2@127.0.0.1:1/v2.m3u8?token=run2secret";
    let id_v1 = legacy_id(url_v1);
    let id_v2 = legacy_id(url_v2);

    let mut run1 = vec![plan("央视", "CCTV-1", &[url_v1.to_string()])];
    write_run(&config, "run-1", &mut run1).await;
    let mut run2 = vec![plan("央视", "CCTV-1", &[url_v2.to_string()])];
    write_run(&config, "run-2", &mut run2).await;

    let settings = integration_settings(&output, &runtime, TranscodeMode::Copy);
    let catalog = Catalog::load_with_options(
        &output,
        None,
        CatalogLoadOptions {
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::First,
            secret_store_path: None,
        },
    )
    .expect("catalog");
    let app = RunningApp::start(settings, catalog).await;
    let client = http_client();

    // Compatibility routes read generation run-2 and expand secrets in memory.
    let (status, m3u) = get_text(&client, &format!("{}/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        m3u.contains(url_v2),
        "/m3u must serve generation run-2: {m3u}"
    );
    assert!(!m3u.contains("run1secret"));

    let (status, hls_m3u) = get_text(&client, &format!("{}/hls/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(hls_m3u.contains(&format!("/hls/{id_v2}.m3u8")), "{hls_m3u}");
    assert!(!hls_m3u.contains(&id_v1));

    let (status, hls_root) = get_text(&client, &format!("{}/hls", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(hls_root.contains(&id_v2));

    let (status, txt) = get_text(&client, &format!("{}/txt", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(txt.contains(url_v2));

    let (status, content) = get_text(&client, &format!("{}/content", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(content.contains(url_v2));

    let (status, generation_body) =
        get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    let generation: Value = serde_json::from_str(&generation_body).expect("generation JSON");
    assert_eq!(generation["mode"], "generation");
    assert_eq!(generation["run_id"], "run-2");
    assert!(
        generation["manifest_checksum"]
            .as_str()
            .is_some_and(|checksum| checksum.starts_with("sha256:"))
    );

    let (status, candidates_body) =
        get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    for secret in ["run2secret", "bob", "pw2", "token="] {
        assert!(
            !candidates_body.contains(secret),
            "candidate API leaked {secret:?}: {candidates_body}"
        );
    }
    assert!(
        candidates_body.contains("http://127.0.0.1:1/v2.m3u8"),
        "candidate API must expose the redacted display URL: {candidates_body}"
    );

    // Public metadata is read from the generation as well (not the mirror).
    let (status, pool_body) = get_text(
        &client,
        &format!("{}/data/candidate-pool.v1.json", app.base_url),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pool: Value = serde_json::from_str(&pool_body).expect("candidate pool JSON");
    assert_eq!(pool["run_id"], "run-2");
    assert!(!pool_body.contains("run2secret"));
    let (status, metadata_body) = get_text(
        &client,
        &format!("{}/data/candidate-metadata.json", app.base_url),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_str(&metadata_body).expect("metadata JSON");
    assert!(metadata.is_object());

    // Corrupting the top-level mirror must not change what new-service routes
    // serve: the generation pointer is authoritative.
    for mirror in [
        "result.m3u",
        "result.txt",
        "hls.m3u",
        "hls.txt",
        "data/candidate-pool.v1.json",
        "data/candidate-metadata.json",
    ] {
        fs::write(output.join(mirror), "MIRROR-CORRUPT").expect("corrupt mirror");
    }
    let (status, m3u) = get_text(&client, &format!("{}/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        m3u.contains(url_v2),
        "/m3u must ignore the corrupted mirror"
    );
    assert!(!m3u.contains("MIRROR-CORRUPT"));
    let (status, hls_m3u) = get_text(&client, &format!("{}/hls/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(hls_m3u.contains(&id_v2));
    assert!(!hls_m3u.contains("MIRROR-CORRUPT"));

    // Rollback transaction re-mirrors run-1, rewrites the pointer and writes
    // catalog.reload; routes must immediately agree.
    let outcome = rollback_to_generation_with_runtime_dir(&output, "run-1", Some(&runtime))
        .expect("rollback");
    assert_eq!(outcome.run_id, "run-1");
    assert_eq!(outcome.previous_run_id.as_deref(), Some("run-2"));
    assert!(outcome.pointer_switched);

    let (status, m3u) = get_text(&client, &format!("{}/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        m3u.contains(url_v1),
        "post-rollback /m3u must serve run-1: {m3u}"
    );
    assert!(!m3u.contains("run2secret"));
    let (status, hls_m3u) = get_text(&client, &format!("{}/hls/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(hls_m3u.contains(&id_v1));
    assert!(!hls_m3u.contains(&id_v2));
    let (status, pool_body) = get_text(
        &client,
        &format!("{}/data/candidate-pool.v1.json", app.base_url),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pool: Value = serde_json::from_str(&pool_body).expect("candidate pool JSON");
    assert_eq!(pool["run_id"], "run-1");

    let (status, generation_body) =
        get_text(&client, &format!("{}/api/generation", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    let generation: Value = serde_json::from_str(&generation_body).expect("generation JSON");
    assert_eq!(generation["run_id"], "run-1");

    let mirror_on_disk = fs::read_to_string(output.join("result.txt")).expect("mirror file");
    assert!(
        mirror_on_disk.contains(url_v1),
        "rollback must re-mirror run-1"
    );
    assert!(!mirror_on_disk.contains("MIRROR-CORRUPT"));

    // The reload marker written by the rollback makes the next /hls request
    // reload the catalog to the rolled-back generation.
    let (status, _) = get_text(
        &client,
        &format!("{}/hls/does-not-exist.m3u8", app.base_url),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        app.state
            .registry
            .catalog()
            .loaded_generation()
            .expect("loaded generation")
            .run_id,
        "run-1"
    );

    // repair-mirrors restores the corrupted top-level mirror from run-1.
    fs::write(output.join("result.txt"), "MIRROR-CORRUPT-2").expect("corrupt mirror");
    let outcome = repair_mirrors_with_runtime_dir(&output, Some(&runtime)).expect("repair");
    assert_eq!(outcome.run_id, "run-1");
    let mirror_on_disk = fs::read_to_string(output.join("result.txt")).expect("mirror file");
    assert!(mirror_on_disk.contains(url_v1));
    assert!(!mirror_on_disk.contains("MIRROR-CORRUPT-2"));

    app.stop().await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_actor_hot_reload_keeps_producer_and_applies_new_candidates() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, primary, _backup) = spawn_fake_hls(segments, 4).await;
    let primary_url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let backup_url = format!("{}/source/backup/index.m3u8", fake.base_url);
    let primary_id = legacy_id(&primary_url);
    let backup_id = legacy_id(&backup_url);

    let (channel, _ids) = make_channel("热点", "Hot", vec![primary_url.clone()]);
    let key = channel.key.as_str().to_string();

    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    // Start from a committed generation so the channel already has its
    // immutable canonical channel_id (the production Gate A layout).
    let config = local_config(&output, &runtime);
    let mut initial_channels = vec![plan("热点", "Hot", std::slice::from_ref(&primary_url))];
    write_run(&config, "run-hot-0", &mut initial_channels).await;
    let _ = channel;
    let mut settings = base_settings(&output, TranscodeMode::Copy);
    settings.runtime_dir = Some(runtime.clone());
    settings.idle_seconds = 30.0;
    let catalog = Catalog::load(&output, None).expect("initial catalog");
    let app = RunningApp::start(settings, catalog).await;
    let client = http_client();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{primary_id}.m3u8", app.base_url),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("playlist bytes");

    let runtime_before = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key]["producer_pid"].is_u64(),
        "initial producer pid",
    )
    .await;
    let pid_before = runtime_before["channels"][&key]["producer_pid"]
        .as_u64()
        .expect("pid");
    let published_before = runtime_before["channels"][&key]["segments_published_total"]
        .as_u64()
        .expect("segments published");

    // Publish a new generation for the same channel: the active primary is
    // pruned and a new (live) backup candidate is added.
    let mut channels = vec![plan("热点", "Hot", std::slice::from_ref(&backup_url))];
    write_run(&config, "run-hot-1", &mut channels).await;
    let changed = app.state.registry.reload_now().await.expect("reload");
    assert!(changed, "candidate pool change must be reported");

    // The running producer must survive the reload untouched.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let runtime_after = runtime_json(&client, &app.base_url).await;
    let snapshot = &runtime_after["channels"][&key];
    assert_eq!(
        snapshot["producer_pid"].as_u64(),
        Some(pid_before),
        "hot reload must not restart the running producer: {snapshot}"
    );
    assert_eq!(snapshot["state"], "playing", "{snapshot}");
    assert_eq!(snapshot["active_source"]["id"], primary_id.as_str());
    assert_eq!(snapshot["producer_restarts_total"], 0);
    assert_eq!(snapshot["switch_count"], 0);

    // The producer keeps publishing new segments after the reload.
    let runtime_after = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(6),
        |runtime| {
            runtime["channels"][&key]["segments_published_total"]
                .as_u64()
                .is_some_and(|published| published > published_before)
        },
        "segments published after hot reload",
    )
    .await;
    let next_seq_before_switch = runtime_after["channels"][&key]["next_media_sequence"]
        .as_u64()
        .expect("next media sequence");
    assert!(next_seq_before_switch > 0);

    // Fail the active primary: the actor must switch to the candidate from the
    // hot-updated pool (it did not exist in the original actor definition).
    primary.stall();
    let runtime_switched = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(20),
        |runtime| {
            runtime["channels"][&key]["active_source"]["id"] == backup_id.as_str()
                && runtime["channels"][&key]["switch_count"]
                    .as_u64()
                    .is_some_and(|count| count >= 1)
        },
        "switch to hot-added backup candidate",
    )
    .await;
    let snapshot = &runtime_switched["channels"][&key];
    assert_eq!(snapshot["active_source"]["id"], backup_id.as_str());
    assert!(
        snapshot["next_media_sequence"]
            .as_u64()
            .is_some_and(|sequence| sequence >= next_seq_before_switch),
        "hot reload must not reset sequence state: {snapshot}"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_channel_keeps_playing_until_idle_then_leaves_routing() {
    let directory = tempdir();
    let source_dir = directory.path().join("source");
    fs::create_dir_all(&source_dir).expect("source dir");
    let segments = generate_source_segments(&source_dir, "h264");
    let (fake, _primary, _backup) = spawn_fake_hls(segments, 4).await;
    let primary_url = format!("{}/source/primary/index.m3u8", fake.base_url);
    let primary_id = legacy_id(&primary_url);

    let (channel, _ids) = make_channel("删除", "Gone", vec![primary_url.clone()]);
    let key = channel.key.as_str().to_string();

    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let mut settings = base_settings(&output, TranscodeMode::Copy);
    settings.runtime_dir = Some(runtime.clone());
    // Long enough for the first segment + validation, short enough to observe
    // the idle transition after deletion without a 60s wait.
    settings.idle_seconds = 4.0;
    let app = RunningApp::start(settings, Catalog::from_channels(vec![channel])).await;
    let client = http_client();

    let response = wait_for_playlist_200(
        &client,
        &format!("{}/hls/{primary_id}.m3u8", app.base_url),
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("playlist bytes");
    let runtime_before = wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(10),
        |runtime| runtime["channels"][&key]["producer_pid"].is_u64(),
        "producer pid",
    )
    .await;
    let pid_before = runtime_before["channels"][&key]["producer_pid"]
        .as_u64()
        .expect("pid");

    // Remove the channel from the catalog while it is playing.
    let config = local_config(&output, &runtime);
    let mut channels = vec![plan(
        "其他",
        "Other",
        &["http://127.0.0.1:1/other.m3u8".to_string()],
    )];
    write_run(&config, "run-delete-1", &mut channels).await;
    let changed = app.state.registry.reload_now().await.expect("reload");
    assert!(changed);

    // While still playing, the removed channel remains reachable and keeps the
    // same producer (no immediate kill on catalog reload).
    let response = client
        .get(format!("{}/hls/{primary_id}.m3u8", app.base_url))
        .send()
        .await
        .expect("retained playlist");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "removed channel must keep serving while playing"
    );
    let _ = response.bytes().await;
    let runtime_retained = runtime_json(&client, &app.base_url).await;
    assert_eq!(
        runtime_retained["channels"][&key]["producer_pid"].as_u64(),
        Some(pid_before)
    );
    assert_eq!(runtime_retained["channels"][&key]["state"], "playing");
    assert!(
        app.state.registry.resolve_detailed(&primary_id).is_some(),
        "retained channel must resolve while playing"
    );

    // After the idle timeout the actor stops and the removed channel leaves
    // routing (404) even before the next reload shuts the actor down.
    wait_for_runtime(
        &client,
        &app.base_url,
        Duration::from_secs(15),
        |runtime| runtime["channels"][&key]["state"] == "idle",
        "idle after deletion",
    )
    .await;
    assert!(
        app.state.registry.resolve_detailed(&primary_id).is_none(),
        "idle retained channel must no longer route"
    );
    let (status, body) =
        get_text(&client, &format!("{}/hls/{primary_id}.m3u8", app.base_url)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let json: Value = serde_json::from_str(&body).expect("404 JSON");
    assert_eq!(json["error_code"], "channel_not_found");

    // A later reload shuts the drained actor down for good.
    let _ = app
        .state
        .registry
        .reload_now()
        .await
        .expect("reload after idle");
    let removed_key = ChannelKey::from_names("删除", "Gone");
    assert!(
        app.state.registry.channel(&removed_key).is_none(),
        "idle retained actor must be shut down by a later reload"
    );

    app.stop().await;
    fake.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_store_path_override_supports_read_only_mount_layout() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);
    let secret_url = "http://alice:mountpw@127.0.0.1:1/mounted.m3u8?token=mountsecret";
    let mut channels = vec![plan("密钥", "Mount", &[secret_url.to_string()])];
    write_run(&config, "run-secret-1", &mut channels).await;

    let pointer = try_load_current(&output)
        .expect("load current")
        .expect("generation");
    let hint_path =
        resolve_secret_store_path(&output, Some(&pointer.manifest.secret_store.path_hint));
    assert!(
        hint_path.ends_with("candidate-secrets.v1.json"),
        "manifest hint must resolve to the secret store: {}",
        hint_path.display()
    );
    let original_store = runtime.join("candidate-secrets.v1.json");
    assert_eq!(hint_path, original_store);
    assert!(original_store.is_file());

    // Move the store to a separate directory (the compose secrets mount).
    let mount_dir = directory.path().join("secrets-mount");
    fs::create_dir_all(&mount_dir).expect("mount dir");
    let mounted_store: PathBuf = mount_dir.join("candidate-secrets.v1.json");
    fs::rename(&original_store, &mounted_store).expect("move secret store");

    // Without the override the hint path is gone: candidates become
    // secret_missing instead of falling back to plaintext.
    let missing_catalog = Catalog::load(&output, None).expect("catalog without store");
    assert_eq!(missing_catalog.candidate_count(), 0);
    assert_eq!(missing_catalog.secret_missing().len(), 1);

    // With the explicit store path, the raw URL is resolved only in memory.
    let loaded = Catalog::load_with_options(
        &output,
        None,
        CatalogLoadOptions {
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::First,
            secret_store_path: Some(mounted_store.clone()),
        },
    )
    .expect("catalog with store override");
    assert_eq!(loaded.candidate_count(), 1);
    assert_eq!(loaded.channels()[0].candidates[0].url, secret_url);
    assert!(!loaded.channels()[0].candidates[0].url.is_empty());

    // Serving /m3u through the generation expands the placeholder using the
    // override path, while the candidate API stays redacted.
    let settings = Settings {
        secret_store_path: Some(mounted_store.clone()),
        ..integration_settings(&output, &runtime, TranscodeMode::Copy)
    };
    let app = RunningApp::start(settings, loaded).await;
    let client = http_client();

    let (status, m3u) = get_text(&client, &format!("{}/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        m3u.contains(secret_url),
        "/m3u must expand the secret from the override store: {m3u}"
    );

    let (status, candidates_body) =
        get_text(&client, &format!("{}/api/candidates", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    for secret in ["mountpw", "mountsecret", "token="] {
        assert!(
            !candidates_body.contains(secret),
            "candidate API leaked {secret:?}: {candidates_body}"
        );
    }
    assert!(candidates_body.contains(&display_url(secret_url)));
    app.stop().await;

    // Rollback resolves the same override runtime directory to re-mirror.
    let outcome =
        rollback_to_generation_with_runtime_dir(&output, "run-secret-1", Some(&mount_dir))
            .expect("rollback with runtime override");
    assert_eq!(outcome.run_id, "run-secret-1");
    let mirror = fs::read_to_string(output.join("result.txt")).expect("mirror");
    assert!(
        mirror.contains(secret_url),
        "rollback must re-mirror with override store"
    );
}

#[tokio::test]
async fn rollback_and_repair_mirrors_cli_commands_are_wired() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);

    let url_v1 = "http://alice:pw1@127.0.0.1:1/cli-v1.m3u8?token=cli1secret";
    let url_v2 = "http://bob:pw2@127.0.0.1:1/cli-v2.m3u8?token=cli2secret";
    let mut run1 = vec![plan("CLI", "One", &[url_v1.to_string()])];
    write_run(&config, "run-cli-1", &mut run1).await;
    let mut run2 = vec![plan("CLI", "One", &[url_v2.to_string()])];
    write_run(&config, "run-cli-2", &mut run2).await;

    let bin = env!("CARGO_BIN_EXE_iptv-rs");

    let rollback = tokio::process::Command::new(bin)
        .arg("rollback")
        .arg("--output-dir")
        .arg(&output)
        .arg("--run-id")
        .arg("run-cli-1")
        .arg("--runtime-dir")
        .arg(&runtime)
        .arg("--json")
        .output()
        .await
        .expect("run rollback command");
    assert!(
        rollback.status.success(),
        "rollback failed: {}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    let rollback_json: Value = serde_json::from_slice(&rollback.stdout).expect("rollback JSON");
    assert_eq!(rollback_json["command"], "rollback");
    assert_eq!(rollback_json["run_id"], "run-cli-1");
    assert_eq!(rollback_json["pointer_switched"], true);
    let pointer = try_load_current(&output)
        .expect("pointer")
        .expect("generation");
    assert_eq!(pointer.manifest.run_id, "run-cli-1");
    let mirror = fs::read_to_string(output.join("result.txt")).expect("mirror");
    assert!(mirror.contains(url_v1));

    fs::write(output.join("result.txt"), "CLI-MIRROR-CORRUPT").expect("corrupt mirror");
    let repair = tokio::process::Command::new(bin)
        .arg("repair-mirrors")
        .arg("--output-dir")
        .arg(&output)
        .arg("--runtime-dir")
        .arg(&runtime)
        .arg("--json")
        .output()
        .await
        .expect("run repair-mirrors command");
    assert!(
        repair.status.success(),
        "repair-mirrors failed: {}",
        String::from_utf8_lossy(&repair.stderr)
    );
    let repair_json: Value = serde_json::from_slice(&repair.stdout).expect("repair JSON");
    assert_eq!(repair_json["command"], "repair-mirrors");
    assert_eq!(repair_json["run_id"], "run-cli-1");
    let mirror = fs::read_to_string(output.join("result.txt")).expect("mirror");
    assert!(mirror.contains(url_v1));
    assert!(!mirror.contains("CLI-MIRROR-CORRUPT"));
}

/// P0-1 regression: two channels sharing URL+headers (凤凰中文 / 凤凰卫视)
/// must both stay in the runtime catalog and hls.m3u, and both canonical
/// channel ids must resolve to distinct actors.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_url_channels_both_resolve_and_appear_in_hls_m3u() {
    let directory = tempdir();
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");
    fs::create_dir_all(&runtime).expect("runtime dir");
    let config = local_config(&output, &runtime);

    let shared_url = "http://example.invalid/phoenix-shared.m3u8";
    let headers = BTreeMap::from([("User-Agent".to_string(), "PhoenixUA/1.0".to_string())]);
    let mut shared = UpdateCandidate::new(shared_url, headers, SourceOrigin::Local, None, 0);
    shared.tested = true;
    shared.valid = true;
    shared.selected = true;
    shared.output_order = Some(0);
    shared.status = TestStatus::Valid;
    let shared_id = shared.id.clone();

    let mut zw = plan("卫视", "凤凰中文", &[shared_url.to_string()]);
    zw.primary = "凤凰中文".to_string();
    zw.normalized = "凤凰中文".to_string();
    zw.candidates = vec![shared.clone()];
    let mut ws = plan("卫视", "凤凰卫视", &[shared_url.to_string()]);
    ws.primary = "凤凰中文".to_string();
    ws.normalized = "凤凰中文".to_string();
    ws.candidates = vec![shared];
    let mut channels = vec![zw, ws];
    write_run(&config, "run-shared-url-routes", &mut channels).await;
    let zw_id = channels[0].channel_id.clone().expect("凤凰中文 id");
    let ws_id = channels[1].channel_id.clone().expect("凤凰卫视 id");
    assert_ne!(zw_id, ws_id);

    let catalog = Catalog::load(&output, None).expect("catalog");
    let settings = base_settings(&output, TranscodeMode::Normalize);
    let app = RunningApp::start(settings, catalog).await;
    let client = http_client();

    // Both canonical ids resolve to distinct actors through the same registry
    // the HTTP routes use.
    let zw_handle = app
        .state
        .registry
        .resolve(&zw_id)
        .expect("凤凰中文 canonical route resolves");
    let ws_handle = app
        .state
        .registry
        .resolve(&ws_id)
        .expect("凤凰卫视 canonical route resolves");
    assert_ne!(zw_handle.actor_id(), ws_handle.actor_id());

    // Served hls.m3u comes from the committed generation and must list both
    // channels with their canonical URLs, never the ambiguous legacy URL.
    let (status, hls_m3u) = get_text(&client, &format!("{}/hls/m3u", app.base_url)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(hls_m3u.contains(&format!("/hls/{zw_id}.m3u8")), "{hls_m3u}");
    assert!(hls_m3u.contains(&format!("/hls/{ws_id}.m3u8")), "{hls_m3u}");
    assert!(hls_m3u.contains("凤凰中文"));
    assert!(hls_m3u.contains("凤凰卫视"));
    assert!(!hls_m3u.contains(&format!("/hls/{shared_id}.m3u8")));

    // /api/runtime reports both channels with their own candidates and
    // canonical channel ids.
    let runtime = runtime_json(&client, &app.base_url).await;
    let catalog_channels = runtime["catalog"]["channels"]
        .as_array()
        .expect("catalog channels array");
    for (name, id) in [("凤凰中文", &zw_id), ("凤凰卫视", &ws_id)] {
        let entry = catalog_channels
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("runtime catalog missing {name}: {runtime}"));
        assert_eq!(entry["candidates"], 1, "{name} candidates: {entry}");
        assert_eq!(entry["canonical_channel_id"], id.as_str(), "{entry}");
    }

    app.stop().await;
}
