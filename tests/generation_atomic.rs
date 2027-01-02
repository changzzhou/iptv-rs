#![allow(clippy::field_reassign_with_default)]
//! Immutable generation commits, pointer loading/fallback, forced rollback and
//! legacy consumer mirror verification.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use iptv_rs::catalog::Catalog;
use iptv_rs::domain::channel::ChannelKey;
use iptv_rs::domain::source::SourceOrigin;
use iptv_rs::generation::{
    GENERATION_POINTER_SCHEMA, GenerationDraft, MANIFEST_FILE, commit_generation, load_pointer,
    repair_mirrors, rollback_to_generation, verify_generation,
};
use iptv_rs::secrets::SecretStore;
use iptv_rs::update::config::UpdateConfig;
use iptv_rs::update::model::{ChannelPlan, TestStatus, UpdateCandidate};
use iptv_rs::update::output::write_outputs;
use tempfile::tempdir;

fn test_config(directory: &Path) -> UpdateConfig {
    let mut config = UpdateConfig::default();
    config.output_dir = directory.join("output");
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;
    config.open_m3u_result = true;
    config.open_rtmp = true;
    config.open_update_time = false;
    config.logo_url = String::new();
    config.log_off();
    config
}

trait ConfigHelpers {
    fn log_off(&mut self);
}

impl ConfigHelpers for UpdateConfig {
    fn log_off(&mut self) {
        self.open_headers = false;
    }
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

fn channel(name: &str, urls: &[&str]) -> ChannelPlan {
    ChannelPlan {
        key: ChannelKey::from_names("央视", name),
        channel_id: None,
        category: "央视".to_string(),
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

#[tokio::test]
async fn commit_writes_pointer_manifest_mirrors_and_is_immutable() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = &config.output_dir;
    let mut channels = vec![
        channel(
            "CCTV-1",
            &[
                "http://example.invalid/a.m3u8",
                "http://example.invalid/b.m3u8",
            ],
        ),
        channel("CCTV-2", &["http://example.invalid/c.m3u8"]),
    ];
    write_run(&config, "run-1", &mut channels).await;

    // Pointer is a JSON manifest (atomic rename), not a symlink.
    let pointer = load_pointer(output)
        .expect("pointer")
        .expect("pointer exists");
    assert_eq!(pointer.schema, GENERATION_POINTER_SCHEMA);
    assert_eq!(pointer.run_id, "run-1");
    assert_eq!(pointer.sequence, 1);
    assert!(pointer.manifest_checksum.starts_with("sha256:"));
    assert!(pointer.previous_run_id.is_none());
    let pointer_meta = fs::symlink_metadata(output.join("current.json")).expect("meta");
    assert!(
        pointer_meta.file_type().is_file(),
        "pointer must be a regular JSON file"
    );

    // Immutable generation directory with a validated manifest.
    let generation_dir = output.join("generations").join("run-1");
    assert!(generation_dir.join(MANIFEST_FILE).is_file());
    let loaded = verify_generation(output, "run-1").expect("verify");
    assert_eq!(loaded.manifest.run_id, "run-1");
    assert_eq!(loaded.manifest.channels, 2);
    assert_eq!(loaded.manifest.candidates, 3);
    assert_eq!(loaded.manifest.selected_candidates, 3);
    assert!(loaded.manifest.files.contains_key("result.txt"));
    assert!(loaded.manifest.files.contains_key("result.m3u"));
    assert!(loaded.manifest.files.contains_key("hls.txt"));
    assert!(loaded.manifest.files.contains_key("hls.m3u"));
    assert!(
        loaded
            .manifest
            .files
            .contains_key("data/candidate-pool.v1.json")
    );
    assert!(
        loaded
            .manifest
            .files
            .contains_key("data/candidate-metadata.json")
    );
    assert!(
        loaded
            .manifest
            .mirror
            .iter()
            .any(|spec| spec.path == "data/candidate-pool.v1.json")
    );
    assert!(loaded.manifest.files.contains_key("ipv4/result.txt"));

    // Top-level legacy mirrors + reload marker.
    assert!(output.join("result.txt").is_file());
    assert!(output.join("result.m3u").is_file());
    assert!(output.join("hls.txt").is_file());
    assert!(output.join("hls.m3u").is_file());
    assert!(output.join("ipv4").join("result.txt").is_file());
    assert!(output.join("data").join("candidate-pool.v1.json").is_file());
    assert!(
        output
            .join("data")
            .join("candidate-metadata.json")
            .is_file()
    );
    let reload = fs::read_to_string(output.join("data").join("catalog.reload")).expect("reload");
    assert_eq!(reload.trim(), "run-1");

    let catalog = Catalog::load(output, None).expect("catalog");
    let generation = catalog.loaded_generation().expect("generation info");
    assert_eq!(generation.run_id, "run-1");
    assert!(generation.fallback_from.is_none());
    assert_eq!(catalog.secret_missing().len(), 0);

    // Generations are immutable: committing the same run id fails without
    // moving the pointer or touching mirrors.
    let secret_path = SecretStore::path(&config.effective_runtime_dir());
    let store = SecretStore::load(&secret_path).expect("secrets");
    let draft = GenerationDraft::new(
        "run-1",
        "2027-01-02 00:00:00",
        iptv_rs::identity::IdentitySnapshotMeta {
            schema: "identity-registry@1".to_string(),
            revision: 1,
            checksum: "sha256:x".to_string(),
            record_count: 0,
        },
        store.meta("../runtime/candidate-secrets.v1.json"),
    );
    let error = commit_generation(output, draft, &store).expect_err("immutable");
    assert!(format!("{error:#}").contains("already exists"));
    assert_eq!(
        load_pointer(output).expect("pointer").expect("some").run_id,
        "run-1"
    );
    assert_eq!(
        fs::read_to_string(output.join("data").join("catalog.reload"))
            .expect("reload")
            .trim(),
        "run-1"
    );
}

#[tokio::test]
async fn half_written_generations_are_never_loaded_and_fallback_to_previous() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = &config.output_dir;
    let mut channels = vec![channel("CCTV-1", &["http://example.invalid/a.m3u8"])];
    write_run(&config, "run-1", &mut channels).await;

    // Simulate a crash while staging run-2: truncated manifest + partial file.
    let generations = output.join("generations");
    let broken = generations.join("run-2");
    fs::create_dir_all(&broken).expect("broken dir");
    fs::write(
        broken.join(MANIFEST_FILE),
        b"{\"schema\":\"generation-manifest@1\",\"run_id\":\"run-2\"",
    )
    .expect("truncated");
    fs::write(broken.join("result.txt"), b"half written").expect("partial");
    fs::create_dir_all(generations.join(".staging-run-3-1-2")).expect("staging");
    fs::write(
        generations.join(".staging-run-3-1-2").join("result.txt"),
        b"partial",
    )
    .expect("staging file");

    // Pointer still targets run-1: the half-written run-2 is invisible.
    let catalog = Catalog::load(output, None).expect("catalog");
    assert_eq!(catalog.loaded_generation().expect("gen").run_id, "run-1");
    assert!(
        catalog
            .loaded_generation()
            .expect("gen")
            .fallback_from
            .is_none()
    );

    // Pointer pointing at the half-written run-2 falls back to the previous
    // committed generation (run-1) and reports fallback_from.
    let _pointer = load_pointer(output).expect("pointer").expect("some");
    let broken_pointer = serde_json::json!({
        "schema": GENERATION_POINTER_SCHEMA,
        "run_id": "run-2",
        "manifest_checksum": "sha256:deadbeef",
        "committed_at": "2027-01-02T00:00:00Z",
        "sequence": 2,
        "previous_run_id": "run-1"
    });
    fs::write(
        output.join("current.json"),
        serde_json::to_vec(&broken_pointer).expect("json"),
    )
    .expect("write pointer");
    let catalog = Catalog::load(output, None).expect("fallback catalog");
    let generation = catalog.loaded_generation().expect("gen");
    assert_eq!(generation.run_id, "run-1");
    assert_eq!(generation.fallback_from.as_deref(), Some("run-2"));

    // Fallback also works without previous_run_id by scanning committed
    // generations (valid manifest, corrupted data file).
    fs::remove_dir_all(&broken).expect("remove broken");
    let copied = generations.join("run-3");
    copy_dir(&generations.join("run-1"), &copied);
    let manifest_path = copied.join(MANIFEST_FILE);
    let mut manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).expect("read")).expect("json");
    manifest["run_id"] = serde_json::json!("run-3");
    manifest["sequence"] = serde_json::json!(3);
    fs::write(
        &manifest_path,
        serde_json::to_vec(&manifest).expect("bytes"),
    )
    .expect("write manifest");
    let pointer = serde_json::json!({
        "schema": GENERATION_POINTER_SCHEMA,
        "run_id": "run-3",
        "manifest_checksum": manifest["checksum"],
        "committed_at": "2027-01-02T00:00:00Z",
        "sequence": 3
    });
    fs::write(
        output.join("current.json"),
        serde_json::to_vec(&pointer).expect("json"),
    )
    .expect("pointer");
    let catalog = Catalog::load(output, None).expect("scan fallback");
    let generation = catalog.loaded_generation().expect("gen");
    assert_eq!(generation.run_id, "run-1");
    assert_eq!(generation.fallback_from.as_deref(), Some("run-3"));
    let _ = pointer;

    // A pointer with no valid committed generation is an error, never a
    // silent downgrade to half-written top-level mirrors.
    fs::remove_dir_all(&generations).expect("remove generations");
    fs::write(output.join("result.txt"), b"stale half mirror").expect("stale mirror");
    let error = Catalog::load(output, None).expect_err("must not load half-written mirrors");
    assert!(
        format!("{error:#}").contains("committed generation"),
        "unexpected error: {error:#}"
    );
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy");
        }
    }
}

#[tokio::test]
async fn rollback_and_repair_force_mirror_rewrite_and_preserve_on_failure() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = &config.output_dir;

    let url1 = "http://example.invalid/one.m3u8";
    let url2 = "http://example.invalid/two.m3u8";
    let mut channels = vec![channel("CCTV-1", &[url1])];
    write_run(&config, "run-1", &mut channels).await;
    let pointer_run1 = fs::read(output.join("current.json")).expect("pointer run1");
    let mut channels = vec![channel("CCTV-1", &[url2])];
    write_run(&config, "run-2", &mut channels).await;

    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url2)
    );
    assert!(
        load_pointer(output)
            .expect("pointer")
            .expect("some")
            .previous_run_id
            .as_deref()
            == Some("run-1")
    );

    // Simulate an operator "rolling back" by only swapping the pointer: the
    // top-level mirrors still expose run-2. repair_mirrors repairs the mirror
    // to match the pointer target.
    fs::write(output.join("current.json"), &pointer_run1).expect("pointer only");
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url2)
    );
    let outcome = repair_mirrors(output).expect("repair mirrors");
    assert_eq!(outcome.run_id, "run-1");
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url1)
    );
    assert_eq!(
        fs::read_to_string(output.join("data").join("catalog.reload"))
            .expect("reload")
            .trim(),
        "run-1"
    );
    let catalog = Catalog::load(output, None).expect("catalog");
    assert_eq!(catalog.loaded_generation().expect("gen").run_id, "run-1");
    assert_eq!(catalog.channels()[0].candidates[0].url, url1);

    // Forced rollback to run-2 re-mirrors every file and moves the pointer.
    let outcome = rollback_to_generation(output, "run-2").expect("rollback run-2");
    assert_eq!(outcome.run_id, "run-2");
    assert_eq!(outcome.previous_run_id.as_deref(), Some("run-1"));
    assert!(outcome.pointer_switched);
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url2)
    );
    let pointer = load_pointer(output).expect("pointer").expect("some");
    assert_eq!(pointer.run_id, "run-2");
    assert_eq!(pointer.previous_run_id.as_deref(), Some("run-1"));
    assert_eq!(
        fs::read_to_string(output.join("data").join("catalog.reload"))
            .expect("reload")
            .trim(),
        "run-2"
    );

    // A failing rollback target leaves the current committed generation and
    // mirrors untouched.
    let corrupt = output.join("generations").join("run-1").join("result.txt");
    fs::write(&corrupt, b"corrupted").expect("corrupt run-1");
    let error = rollback_to_generation(output, "run-1").expect_err("corrupt target must fail");
    assert!(
        format!("{error:#}").contains("checksum"),
        "unexpected: {error:#}"
    );
    assert_eq!(
        load_pointer(output).expect("pointer").expect("some").run_id,
        "run-2"
    );
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url2)
    );
    assert_eq!(
        fs::read_to_string(output.join("data").join("catalog.reload"))
            .expect("reload")
            .trim(),
        "run-2"
    );

    // A failed promotion (secret validation succeeded, generation still valid
    // for run-2) preserved by an invalid-pointer repair: repair_mirrors
    // recovers the newest valid generation and heals the pointer.
    fs::write(output.join("current.json"), b"not json").expect("garbage pointer");
    let outcome = repair_mirrors(output).expect("repair with invalid pointer");
    assert_eq!(outcome.run_id, "run-2");
    assert!(
        fs::read_to_string(output.join("result.txt"))
            .expect("result")
            .contains(url2)
    );
    assert_eq!(
        load_pointer(output).expect("pointer").expect("some").run_id,
        "run-2"
    );
}

#[tokio::test]
async fn update_pipeline_prunes_old_generations_and_keeps_three() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = &config.output_dir;

    for index in 1..=4 {
        let url = format!("http://example.invalid/live-{index}.m3u8");
        let mut channels = vec![channel("CCTV-1", &[url.as_str()])];
        write_run(&config, &format!("run-{index}"), &mut channels).await;
    }

    let mut dirs: Vec<String> = fs::read_dir(output.join("generations"))
        .expect("generations dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| !name.starts_with('.'))
        .collect();
    dirs.sort();
    assert_eq!(
        dirs,
        vec!["run-2", "run-3", "run-4"],
        "retain the latest 3 generations"
    );

    let pointer = load_pointer(output).expect("pointer").expect("some");
    assert_eq!(pointer.run_id, "run-4");
    assert_eq!(pointer.sequence, 4);
    assert_eq!(pointer.previous_run_id.as_deref(), Some("run-3"));

    let result_txt = fs::read_to_string(output.join("result.txt")).expect("result");
    assert!(result_txt.contains("http://example.invalid/live-4.m3u8"));
    let hls_m3u = fs::read_to_string(output.join("hls.m3u")).expect("hls m3u");
    assert!(hls_m3u.contains("http://home.lan:28000/hls/"));

    let catalog = Catalog::load(output, None).expect("catalog");
    assert_eq!(catalog.loaded_generation().expect("gen").run_id, "run-4");
    assert_eq!(
        catalog.channels()[0].candidates[0].url,
        "http://example.invalid/live-4.m3u8"
    );
}

#[tokio::test]
async fn generation_result_placeholders_never_contain_raw_urls_until_mirror() {
    let directory = tempdir().expect("temp dir");
    let config = test_config(directory.path());
    let output = &config.output_dir;
    let raw = "http://user:pass@example.invalid/live.m3u8?token=SECRET-TOKEN";
    let mut channels = vec![channel("CCTV-1", &[raw])];
    write_run(&config, "run-placeholder", &mut channels).await;

    let generation_result = fs::read_to_string(
        output
            .join("generations")
            .join("run-placeholder")
            .join("result.txt"),
    )
    .expect("generation result");
    assert!(
        !generation_result.contains("SECRET-TOKEN"),
        "{generation_result}"
    );
    assert!(
        !generation_result.contains("user:pass"),
        "{generation_result}"
    );
    assert!(generation_result.contains("{{secret:cand:"));

    let mirror_result = fs::read_to_string(output.join("result.txt")).expect("mirror result");
    assert!(
        mirror_result.contains(raw),
        "legacy mirror must expand the secret: {mirror_result}"
    );
}
