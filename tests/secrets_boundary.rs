#![allow(clippy::field_reassign_with_default)]
//! Secret store boundary: restricted raw URL/headers, redacted public data
//! and logs, secret_missing handling and rollback secret retention.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use iptv_rs::catalog::Catalog;
use iptv_rs::domain::channel::ChannelKey;
use iptv_rs::domain::source::SourceOrigin;
use iptv_rs::generation::{
    GenerationArtifacts, GenerationDraft, GenerationFile, commit_generation, load_pointer,
    repair_mirrors, rollback_to_generation, try_load_current,
};
use iptv_rs::secrets::{SECRET_STORE_SCHEMA, SecretStore, display_url};
use iptv_rs::update::config::UpdateConfig;
use iptv_rs::update::model::{ChannelPlan, TestStatus, UnmatchedEntry, UpdateCandidate};
use iptv_rs::update::output::{RawSubscription, write_outputs};
use tempfile::tempdir;

const RAW_URL: &str = "http://alice:topsecret@example.invalid/live/one.m3u8?token=TOKEN123&x=1";
const HEADER_SECRET: &str = "Bearer HEADERSECRET";
const UA_SECRET: &str = "secret-agent-value";

fn candidate(url: &str, headers: BTreeMap<String, String>) -> UpdateCandidate {
    let mut candidate = UpdateCandidate::new(url, headers, SourceOrigin::Local, None, 0);
    candidate.tested = true;
    candidate.valid = true;
    candidate.selected = true;
    candidate.output_order = Some(0);
    candidate.status = TestStatus::Valid;
    candidate
}

fn channel(name: &str, candidate: UpdateCandidate) -> ChannelPlan {
    ChannelPlan {
        key: ChannelKey::from_names("央视", name),
        channel_id: None,
        category: "央视".to_string(),
        name: name.to_string(),
        primary: name.to_string(),
        normalized: name.to_string(),
        logo: None,
        candidates: vec![candidate],
    }
}

fn test_config(directory: &Path) -> UpdateConfig {
    let mut config = UpdateConfig::default();
    config.output_dir = directory.join("output");
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;
    config.open_m3u_result = true;
    config.open_rtmp = true;
    config.open_headers = true;
    config.open_update_time = false;
    config.logo_url = String::new();
    config
}

fn secret_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Authorization".to_string(), HEADER_SECRET.to_string()),
        ("User-Agent".to_string(), UA_SECRET.to_string()),
    ])
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn assert_no_secret_bytes(dir: &Path, secrets: &[&str]) {
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    assert!(!files.is_empty(), "expected files under {}", dir.display());
    for file in files {
        let bytes = fs::read(&file).expect("read");
        let text = String::from_utf8_lossy(&bytes);
        for secret in secrets {
            assert!(
                !text.contains(secret),
                "secret {:?} leaked into {}",
                secret,
                file.display()
            );
        }
    }
}

async fn run_write(config: &UpdateConfig, run_id: &str, channels: &mut [ChannelPlan]) {
    let unmatched = vec![UnmatchedEntry {
        name: "未知频道".to_string(),
        url: RAW_URL.to_string(),
        source: "http://user:pw@sub.example.invalid/list.m3u?key=TOKEN123".to_string(),
    }];
    let subscriptions = vec![RawSubscription {
        url: "http://user:pw@sub.example.invalid/list.m3u?key=TOKEN123".to_string(),
        body: format!("#EXTM3U\n#EXTINF:-1,CCTV-9\n{RAW_URL}\n"),
    }];
    write_outputs(
        config,
        run_id,
        "2027-01-02 00:00:00",
        channels,
        &unmatched,
        &subscriptions,
    )
    .await
    .expect("write_outputs");
}

#[tokio::test]
async fn secrets_stay_out_of_generation_and_logs_but_resolve_in_memory() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let mut channels = vec![channel("CCTV-1", candidate(RAW_URL, secret_headers()))];

    run_write(&config, "run-secrets-1", &mut channels).await;

    let output = &config.output_dir;
    let runtime = config.effective_runtime_dir();
    let secret_path = SecretStore::path(&runtime);
    let generation_dir = output.join("generations").join("run-secrets-1");

    // 1. Restricted secret store holds raw values with mode 0600.
    assert!(
        secret_path.is_file(),
        "secret store must exist outside the generation"
    );
    let secret_doc = fs::read_to_string(&secret_path).expect("secret store content");
    assert!(secret_doc.contains("TOKEN123"));
    assert!(secret_doc.contains("topsecret"));
    assert!(secret_doc.contains("HEADERSECRET"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&secret_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "secret store must be 0600");
    }
    let store = SecretStore::load(&secret_path).expect("valid secret store");
    assert_eq!(store.revision(), 1);
    assert_eq!(store.len(), 1);
    let candidate_id = channels[0].candidates[0].id.clone();
    let secret_ref = SecretStore::secret_ref(&candidate_id);
    let entry = store.get(&secret_ref).expect("secret entry");
    assert_eq!(entry.url, RAW_URL);
    assert_eq!(
        entry.headers.get("Authorization").map(String::as_str),
        Some(HEADER_SECRET)
    );

    // 2. The generation never carries plaintext tokens, credentials or headers.
    assert_no_secret_bytes(
        &generation_dir,
        &["TOKEN123", "topsecret", "HEADERSECRET", UA_SECRET],
    );
    assert!(
        !generation_dir.join("identity").exists(),
        "identity registry lives outside generations"
    );
    // 3. Logs are redacted (speed/result/unmatch/subscribe copies).
    assert_no_secret_bytes(
        &output.join("log"),
        &["TOKEN123", "topsecret", "HEADERSECRET", UA_SECRET],
    );
    let speed_log = fs::read_to_string(output.join("log").join("speed_test.jsonl")).expect("log");
    assert!(speed_log.contains("http://example.invalid/live/one.m3u8"));
    assert!(!speed_log.contains("example.invalid/live/one.m3u8?"));

    // 4. Legacy top-level result outputs are mirrored with expanded values so
    //    old consumers keep working.
    let result_txt = fs::read_to_string(output.join("result.txt")).expect("result.txt");
    assert!(result_txt.contains(RAW_URL));
    let result_m3u = fs::read_to_string(output.join("result.m3u")).expect("result.m3u");
    assert!(result_m3u.contains(RAW_URL));
    assert!(result_m3u.contains(&format!("#EXTVLCOPT:http-authorization={HEADER_SECRET}")));
    // The immutable generation copy still uses placeholders.
    let generation_result =
        fs::read_to_string(generation_dir.join("result.txt")).expect("gen result");
    assert!(generation_result.contains(&format!("{{{{secret:{secret_ref}}}}}")));

    // 5. Candidate pool only stores public metadata.
    let pool_text = fs::read_to_string(generation_dir.join("data").join("candidate-pool.v1.json"))
        .expect("pool");
    let pool: serde_json::Value = serde_json::from_str(&pool_text).expect("pool json");
    let record = &pool["channels"][0]["candidates"][0];
    assert_eq!(record["candidate_id"], candidate_id.as_str());
    assert_eq!(record["url_display"], display_url(RAW_URL));
    assert_eq!(
        record["url_display"],
        "http://example.invalid/live/one.m3u8"
    );
    assert!(
        record["url_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("sha256:"))
    );
    assert_eq!(record["secret_ref"], secret_ref.as_str());
    assert_eq!(record["literal_family"], "ipv4");
    assert!(
        record["header_names"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == "Authorization")),
        "header names are public metadata"
    );
    assert!(
        record.get("url").is_none(),
        "raw url must not be part of CandidateRecord"
    );
    assert!(record.get("headers").is_none());

    // 6. Catalog::load resolves secret_ref back into runtime CandidateSource.
    let catalog = Catalog::load(output, None).expect("catalog");
    assert!(catalog.secret_missing().is_empty());
    assert!(catalog.loaded_generation().is_some());
    let loaded = &catalog.channels()[0].candidates[0];
    assert_eq!(loaded.id, candidate_id);
    assert_eq!(loaded.url, RAW_URL);
    assert_eq!(
        loaded.headers.get("Authorization").map(String::as_str),
        Some(HEADER_SECRET)
    );
    assert_eq!(
        loaded.headers.get("User-Agent").map(String::as_str),
        Some(UA_SECRET)
    );
}

#[tokio::test]
async fn missing_or_tampered_secret_marks_candidate_secret_missing() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let mut channels = vec![channel("CCTV-1", candidate(RAW_URL, secret_headers()))];
    run_write(&config, "run-secret-missing", &mut channels).await;

    let output = &config.output_dir;
    let candidate_id = channels[0].candidates[0].id.clone();
    let secret_path = SecretStore::path(&config.effective_runtime_dir());

    // Missing store file: candidate is marked secret_missing and is unusable
    // (never resolved to an empty/plaintext URL).
    fs::remove_file(&secret_path).expect("remove secrets");
    let catalog = Catalog::load(output, None).expect("catalog still loads");
    assert_eq!(catalog.secret_missing().len(), 1);
    let missing = &catalog.secret_missing()[0];
    assert_eq!(missing.reason, "secret_missing");
    assert_eq!(missing.candidate_id, candidate_id);
    assert_eq!(missing.secret_ref, SecretStore::secret_ref(&candidate_id));
    assert_eq!(missing.url_display, "http://example.invalid/live/one.m3u8");
    assert!(missing.url_hash.starts_with("sha256:"));
    assert!(
        catalog.channels()[0].candidates.is_empty(),
        "secret_missing candidate must not reach the actor"
    );
    assert!(
        catalog.resolve_channel(&candidate_id).is_some(),
        "legacy alias remains resolvable even when the candidate secret is missing"
    );

    // Forced rollback refuses to run with missing secrets and leaves the
    // committed pointer untouched.
    let error =
        rollback_to_generation(output, "run-secret-missing").expect_err("rollback must fail");
    assert!(
        format!("{error:#}").contains("secret store"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        load_pointer(output).expect("pointer").expect("some").run_id,
        "run-secret-missing"
    );

    // Tampered store (checksum mismatch) is treated the same way.
    let mut store = SecretStore::empty();
    store.upsert(
        &SecretStore::secret_ref(&candidate_id),
        iptv_rs::secrets::SecretEntry {
            channel_key: "x".to_string(),
            candidate_id: candidate_id.clone(),
            url: "http://evil.invalid/changed".to_string(),
            headers: BTreeMap::new(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    );
    let meta = store
        .save_atomic(&secret_path, "../runtime/candidate-secrets.v1.json")
        .expect("save");
    assert_eq!(meta.schema, SECRET_STORE_SCHEMA);
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&secret_path).expect("read")).expect("json");
    let key = SecretStore::secret_ref(&candidate_id);
    document["entries"][&key]["url"] = serde_json::json!("http://evil.invalid/tampered");
    fs::write(&secret_path, serde_json::to_vec(&document).expect("bytes")).expect("write");
    let catalog = Catalog::load(output, None).expect("catalog with tampered store");
    assert_eq!(catalog.secret_missing().len(), 1);
    assert!(catalog.channels()[0].candidates.is_empty());
    assert!(rollback_to_generation(output, "run-secret-missing").is_err());
}

#[tokio::test]
async fn rollback_keeps_old_generation_secrets_and_remirrors() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let url_a = "http://example.invalid/old.m3u8?token=OLDTOKEN";
    let url_b = "http://example.invalid/new.m3u8?token=NEWTOKEN";

    let mut channels_a = vec![channel("CCTV-1", candidate(url_a, BTreeMap::new()))];
    run_write(&config, "run-old", &mut channels_a).await;
    let mut channels_b = vec![channel("CCTV-1", candidate(url_b, BTreeMap::new()))];
    run_write(&config, "run-new", &mut channels_b).await;

    let output = &config.output_dir;
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains("NEWTOKEN")
    );
    let store_path = SecretStore::path(&config.effective_runtime_dir());
    let store = SecretStore::load(&store_path).expect("store");
    assert!(
        store.len() >= 2,
        "old generation secrets are retained for rollback"
    );

    // Roll back to the older generation: mirrors must be re-expanded from the
    // retained secrets (not left pointing at the newer playlist).
    let outcome = rollback_to_generation(output, "run-old").expect("rollback");
    assert_eq!(outcome.run_id, "run-old");
    assert_eq!(outcome.previous_run_id.as_deref(), Some("run-new"));
    let result_txt = fs::read_to_string(output.join("result.txt")).expect("result");
    assert!(
        result_txt.contains("OLDTOKEN"),
        "old mirror must be restored: {result_txt}"
    );
    assert!(!result_txt.contains("NEWTOKEN"));
    let hls_txt = fs::read_to_string(output.join("hls.txt")).expect("hls");
    assert!(!hls_txt.contains("NEWTOKEN"));
    let reload = fs::read_to_string(output.join("data").join("catalog.reload")).expect("reload");
    assert_eq!(reload.trim(), "run-old");
    assert_eq!(
        load_pointer(output).expect("pointer").expect("some").run_id,
        "run-old"
    );

    let catalog = Catalog::load(output, None).expect("catalog after rollback");
    assert_eq!(
        catalog.loaded_generation().expect("generation").run_id,
        "run-old"
    );
    assert_eq!(catalog.channels()[0].candidates[0].url, url_a);
    // The rolled-back-to channel reuses the existing canonical channel id.
    assert!(catalog.channel_id_for_key(&channels_a[0].key).is_some());
    assert_eq!(
        catalog.channel_id_for_key(&channels_a[0].key),
        catalog.channel_id_for_key(&channels_b[0].key)
    );
}

#[tokio::test]
async fn subscribe_logs_redact_extvlcopt_credentials_end_to_end() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let mut channels = vec![channel("CCTV-1", candidate(RAW_URL, BTreeMap::new()))];
    let body = format!(
        "#EXTM3U\n#EXTINF:-1,CCTV-1\n\
#EXTVLCOPT:http-authorization=Bearer EXTVLCOPT_AUTH_SECRET\n\
#EXTVLCOPT:http-cookie=Cookie=session=EXTVLCOPT_COOKIE_SECRET\n\
#EXTVLCOPT:http-user-agent=EXTVLCOPT_UA_SECRET\n\
{RAW_URL}\n"
    );
    let subscriptions = vec![RawSubscription {
        url: "http://sub.example.invalid/list.m3u".to_string(),
        body,
    }];
    write_outputs(
        &config,
        "run-extvlcopt",
        "2027-01-02 00:00:00",
        &mut channels,
        &[],
        &subscriptions,
    )
    .await
    .expect("write outputs");

    let log_dir = config.output_dir.join("log");
    assert_no_secret_bytes(
        &log_dir,
        &[
            "EXTVLCOPT_AUTH_SECRET",
            "EXTVLCOPT_COOKIE_SECRET",
            "EXTVLCOPT_UA_SECRET",
            "TOKEN123",
        ],
    );
    assert_no_secret_bytes(
        &config.output_dir.join("generations"),
        &[
            "EXTVLCOPT_AUTH_SECRET",
            "EXTVLCOPT_COOKIE_SECRET",
            "EXTVLCOPT_UA_SECRET",
            "TOKEN123",
        ],
    );
    let subscribe_dir = log_dir.join("subscribe");
    let mut files = Vec::new();
    collect_files(&subscribe_dir, &mut files);
    assert!(!files.is_empty(), "subscribe log copy must exist");
    let content = fs::read_to_string(&files[0]).expect("subscribe log");
    assert!(content.contains("#EXTVLCOPT:http-authorization=<redacted>"));
    assert!(content.contains("#EXTVLCOPT:http-cookie=<redacted>"));
    assert!(content.contains("#EXTVLCOPT:http-user-agent=<redacted>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_updates_keep_all_secret_refs_and_generations_rollbackable() {
    const WORKERS: usize = 6;
    const CANDIDATES_PER_WORKER: usize = 40;

    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output_dir = config.output_dir.clone();
    let runtime_dir = config.effective_runtime_dir();

    let mut tasks = Vec::new();
    for worker in 0..WORKERS {
        let mut worker_config = config.clone();
        worker_config.output_dir = output_dir.clone();
        tasks.push(tokio::spawn(async move {
            let mut channels = Vec::new();
            for index in 0..CANDIDATES_PER_WORKER {
                let url = format!(
                    "http://example.invalid/worker-{worker}/candidate-{index}.m3u8?token=secret-{worker}-{index}"
                );
                channels.push(channel(
                    &format!("CONCURRENT-{worker}-{index}"),
                    candidate(&url, BTreeMap::new()),
                ));
            }
            let run_id = format!("run-concurrent-{worker}");
            write_outputs(
                &worker_config,
                &run_id,
                "2027-01-02 00:00:00",
                &mut channels,
                &[],
                &[],
            )
            .await
            .unwrap_or_else(|error| panic!("worker {worker} update failed: {error:#}"));
            run_id
        }));
    }

    for task in tasks {
        task.await.expect("worker join");
    }

    // Every concurrent update merged into the shared secret store: none of the
    // earlier writers' entries were overwritten by a stale snapshot.
    let store = SecretStore::load(&SecretStore::path(&runtime_dir)).expect("secret store");
    assert_eq!(
        store.len(),
        WORKERS * CANDIDATES_PER_WORKER,
        "concurrent updates lost secret store entries"
    );

    // The two most recently committed generations can both be rolled back to:
    // their full candidate pools still resolve against the merged store.
    let pointer = load_pointer(&output_dir)
        .expect("pointer")
        .expect("current pointer");
    let previous = pointer
        .previous_run_id
        .clone()
        .expect("second retained generation");
    let targets = vec![pointer.run_id.clone(), previous];
    for run_id in &targets {
        let outcome = rollback_to_generation(&output_dir, run_id)
            .unwrap_or_else(|error| panic!("rollback to {run_id} failed: {error:#}"));
        assert_eq!(&outcome.run_id, run_id);
    }
}

#[tokio::test]
async fn missing_secret_ref_refuses_generation_commit_and_keeps_pointer() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let mut channels = vec![channel("CCTV-1", candidate(RAW_URL, BTreeMap::new()))];
    run_write(&config, "run-good", &mut channels).await;

    let output = &config.output_dir;
    let loaded = try_load_current(output)
        .expect("load current")
        .expect("current generation");
    assert_eq!(loaded.manifest.run_id, "run-good");
    let mut pool = Catalog::load(output, None)
        .expect("catalog")
        .full_pool()
        .expect("pool")
        .clone();
    pool.run_id = "run-missing-secret".to_string();
    pool.channels[0].candidates[0].secret_ref = "cand:missing-secret".to_string();
    pool.channels[0].candidates[0].candidate_id = "missing-secret".to_string();

    let mut draft = GenerationDraft::new(
        "run-missing-secret",
        "2027-01-02 00:00:00",
        loaded.manifest.identity.clone(),
        loaded.manifest.secret_store.clone(),
    );
    draft.files.push(GenerationFile::new(
        "data/candidate-pool.v1.json",
        serde_json::to_vec_pretty(&pool).expect("pool json"),
    ));
    draft.artifacts = GenerationArtifacts {
        candidate_pool: Some("data/candidate-pool.v1.json".to_string()),
        ..GenerationArtifacts::default()
    };

    let store = SecretStore::load(&SecretStore::path(&config.effective_runtime_dir()))
        .expect("secret store");
    let error = commit_generation(output, draft, &store)
        .expect_err("missing secret_ref must refuse to commit");
    assert!(
        format!("{error:#}").contains("missing")
            && format!("{error:#}").contains("cand:missing-secret"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        load_pointer(output)
            .expect("pointer")
            .expect("current pointer")
            .run_id,
        "run-good",
        "previous committed pointer must remain unchanged"
    );
    assert!(
        !output
            .join("generations")
            .join("run-missing-secret")
            .exists(),
        "failed generation must not be left visible"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_waits_for_the_shared_update_lock() {
    use std::os::unix::io::AsRawFd;
    use std::sync::mpsc;
    use std::time::Duration;

    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = config.output_dir.clone();

    let mut seed_channels = vec![channel(
        "CCTV-1",
        candidate(
            "http://example.invalid/seed.m3u8?token=SEED",
            BTreeMap::new(),
        ),
    )];
    run_write(&config, "run-seed", &mut seed_channels).await;

    // Hold the same `.update.lock` path that write_outputs/rollback/repair use.
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(output.join(".update.lock"))
        .expect("open .update.lock");
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "test must hold .update.lock");

    let (done_tx, done_rx) = mpsc::channel();
    let mut worker_config = config.clone();
    worker_config.output_dir = output.clone();
    let worker_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut channels = vec![channel(
            "CCTV-1",
            candidate("http://example.invalid/new.m3u8?token=NEW", BTreeMap::new()),
        )];
        let result = runtime.block_on(write_outputs(
            &worker_config,
            "run-after-lock",
            "2027-01-02 00:00:00",
            &mut channels,
            &[],
            &[],
        ));
        let _ = done_tx.send(result.is_ok());
        result
    });

    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "write_outputs (update) did not wait for the shared .update.lock"
    );
    assert_eq!(load_pointer(&output).unwrap().unwrap().run_id, "run-seed");

    drop(lock_file);
    worker_thread
        .join()
        .expect("update thread")
        .expect("update after lock release");
    assert_eq!(
        load_pointer(&output).unwrap().unwrap().run_id,
        "run-after-lock"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_and_repair_serialize_on_the_same_update_lock() {
    use std::os::unix::io::AsRawFd;
    use std::sync::mpsc;
    use std::time::Duration;

    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = config.output_dir.clone();
    let runtime = config.effective_runtime_dir();

    let mut old_channels = vec![channel(
        "CCTV-1",
        candidate("http://example.invalid/old.m3u8?token=OLD", BTreeMap::new()),
    )];
    run_write(&config, "run-old", &mut old_channels).await;
    let mut current_channels = vec![channel(
        "CCTV-1",
        candidate(
            "http://example.invalid/current.m3u8?token=CURRENT",
            BTreeMap::new(),
        ),
    )];
    run_write(&config, "run-current", &mut current_channels).await;
    assert_eq!(
        load_pointer(&output).unwrap().unwrap().run_id,
        "run-current"
    );

    // Hold `.update.lock` to model an in-flight update's critical section.
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(output.join(".update.lock"))
        .expect("open .update.lock");
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "test must hold .update.lock");

    let (done_tx, done_rx) = mpsc::channel();
    let rollback_output = output.clone();
    let rollback_done = done_tx.clone();
    let rollback_thread = std::thread::spawn(move || {
        let result = rollback_to_generation(&rollback_output, "run-old");
        let _ = rollback_done.send(result.is_ok());
        result
    });
    let repair_output = output.clone();
    let repair_thread = std::thread::spawn(move || {
        let result = repair_mirrors(&repair_output);
        let _ = done_tx.send(result.is_ok());
        result
    });

    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "rollback/repair-mirrors ran while .update.lock was held by an update"
    );

    // Still under `.update.lock`, commit a new generation like the in-flight
    // update would at the end of its critical section.
    let loaded = try_load_current(&output).unwrap().unwrap();
    let mut pool = Catalog::load(&output, None)
        .expect("catalog")
        .full_pool()
        .expect("pool")
        .clone();
    pool.run_id = "run-inflight".to_string();
    let mut draft = GenerationDraft::new(
        "run-inflight",
        "2027-01-02 00:00:00",
        loaded.manifest.identity.clone(),
        loaded.manifest.secret_store.clone(),
    );
    draft.files.push(GenerationFile::new(
        "data/candidate-pool.v1.json",
        serde_json::to_vec_pretty(&pool).expect("pool json"),
    ));
    draft.artifacts = GenerationArtifacts {
        candidate_pool: Some("data/candidate-pool.v1.json".to_string()),
        ..GenerationArtifacts::default()
    };
    let store = SecretStore::load(&SecretStore::path(&runtime)).expect("secret store");
    commit_generation(&output, draft, &store).expect("in-flight commit");
    assert_eq!(
        load_pointer(&output).unwrap().unwrap().run_id,
        "run-inflight"
    );

    // Release the shared lock: the queued rollback/repair now run after the
    // in-flight commit and the rollback must win the final pointer.
    drop(lock_file);
    rollback_thread
        .join()
        .expect("rollback thread")
        .expect("rollback after update lock release");
    repair_thread
        .join()
        .expect("repair thread")
        .expect("repair after update lock release");
    assert_eq!(
        load_pointer(&output).unwrap().unwrap().run_id,
        "run-old",
        "an in-flight update must not overwrite a rollback queued behind the same lock"
    );
    let result_txt = fs::read_to_string(output.join("result.txt")).expect("result.txt");
    assert!(
        result_txt.contains("OLD"),
        "mirrors must match the rolled-back generation: {result_txt}"
    );
}

#[tokio::test]
async fn corrupt_secret_store_fails_closed_and_preserves_old_generation_rollback() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = config.output_dir.clone();
    let runtime = config.effective_runtime_dir();
    let secret_path = SecretStore::path(&runtime);

    let old_url = "http://example.invalid/old.m3u8?token=OLDTOKEN";
    let mut old_channels = vec![channel("CCTV-1", candidate(old_url, BTreeMap::new()))];
    let old_candidate_id = old_channels[0].candidates[0].id.clone();
    run_write(&config, "run-old", &mut old_channels).await;
    let valid_store_bytes = fs::read(&secret_path).expect("valid store bytes");

    // 1. Unparseable JSON: write_outputs must fail closed and leave the file,
    //    pointer and old generation untouched.
    let invalid = b"{ this is not valid json".to_vec();
    fs::write(&secret_path, &invalid).expect("corrupt store");
    let mut new_channels = vec![channel(
        "CCTV-1",
        candidate(
            "http://example.invalid/new.m3u8?token=NEWTOKEN",
            BTreeMap::new(),
        ),
    )];
    let error = write_outputs(
        &config,
        "run-new-corrupt",
        "2027-01-02 00:00:00",
        &mut new_channels,
        &[],
        &[],
    )
    .await
    .expect_err("corrupt secret store must fail closed");
    let message = format!("{error:#}");
    assert!(
        message.contains("secret store") && message.contains("refusing to overwrite"),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("OLDTOKEN"),
        "error must not leak secrets: {message}"
    );
    assert_eq!(
        fs::read(&secret_path).expect("store read"),
        invalid,
        "corrupt secret store must not be replaced by an empty store"
    );
    assert_eq!(load_pointer(&output).unwrap().unwrap().run_id, "run-old");
    assert!(!output.join("generations").join("run-new-corrupt").exists());

    // 2. Checksum tamper (valid JSON, invalid payload checksum): same
    //    fail-closed behavior.
    let mut document: serde_json::Value =
        serde_json::from_slice(&valid_store_bytes).expect("valid store json");
    let secret_ref = SecretStore::secret_ref(&old_candidate_id);
    document["entries"][&secret_ref]["url"] = serde_json::json!("http://evil.invalid/tampered");
    let tampered = serde_json::to_vec(&document).expect("tampered json");
    fs::write(&secret_path, &tampered).expect("write tampered store");
    let mut new_channels = vec![channel(
        "CCTV-1",
        candidate(
            "http://example.invalid/new2.m3u8?token=NEWTOKEN2",
            BTreeMap::new(),
        ),
    )];
    let error = write_outputs(
        &config,
        "run-new-tampered",
        "2027-01-02 00:00:00",
        &mut new_channels,
        &[],
        &[],
    )
    .await
    .expect_err("checksum-tampered secret store must fail closed");
    assert!(
        format!("{error:#}").contains("secret store"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        fs::read(&secret_path).expect("store read"),
        tampered,
        "tampered secret store must not be overwritten"
    );
    assert_eq!(load_pointer(&output).unwrap().unwrap().run_id, "run-old");

    // 3. Restore the original valid store: the older generation is still
    //    rollback-able and still resolves its original secret.
    fs::write(&secret_path, &valid_store_bytes).expect("restore store");
    let outcome = rollback_to_generation(&output, "run-old").expect("rollback run-old");
    assert_eq!(outcome.run_id, "run-old");
    let catalog = Catalog::load(&output, None).expect("catalog after rollback");
    assert!(catalog.secret_missing().is_empty());
    assert_eq!(catalog.channels()[0].candidates[0].url, old_url);
}
