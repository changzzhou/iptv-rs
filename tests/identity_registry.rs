#![allow(clippy::field_reassign_with_default)]
//! Identity registry, canonical channel URL and legacy alias compatibility.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use iptv_rs::catalog::{Catalog, CatalogLoadOptions, IdentifierKind};
use iptv_rs::compat::ids::stable_channel_id;
use iptv_rs::config::Settings;
use iptv_rs::domain::source::{
    CandidatePool, CandidateRecord, ChannelCandidatePool, SourceMetadata, SourceOrigin,
};
use iptv_rs::generation::{
    GenerationArtifacts, GenerationDraft, GenerationFile, commit_generation, relative_path,
};
use iptv_rs::hls::registry::Registry;
use iptv_rs::identity::{AmbiguousLegacyPolicy, ChannelObservation, IdentityRegistry, PendingKind};
use iptv_rs::secrets::{SecretEntry, SecretStore};
use iptv_rs::update::config::UpdateConfig;
use iptv_rs::update::model::{ChannelPlan, TestStatus, UpdateCandidate};
use tempfile::tempdir;

fn observation(
    category: &str,
    name: &str,
    candidate_ids: &[&str],
    url_hashes: &[&str],
) -> ChannelObservation {
    ChannelObservation::new(
        stable_channel_id(category, name),
        name.to_string(),
        category.to_string(),
        name.to_string(),
        candidate_ids.iter().map(|id| id.to_string()).collect(),
        url_hashes.iter().map(|hash| hash.to_string()).collect(),
    )
}

#[test]
fn migration_mints_opaque_distinct_channel_ids() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");

    // The display `primary` of 凤凰卫视 points at 凤凰中文 via alias.txt, but
    // identity matching must only use the channel's own name: the two
    // channels must receive independent channel ids.
    let mut phoenix_ws = observation("卫视", "凤凰卫视", &["fhw-cand"], &["hash-fhw"]);
    phoenix_ws.primary = "凤凰中文".to_string();
    let observations = vec![
        observation("央视", "CCTV-1", &["cctv1-cand"], &["hash-cctv1"]),
        observation("卫视", "凤凰中文", &["fhzw-cand"], &["hash-fhzw"]),
        phoenix_ws,
    ];

    let result = IdentityRegistry::apply_update(&output, &observations).expect("apply");
    assert!(result.migrated, "first run is the migration path");
    assert_eq!(result.newly_minted.len(), 3);
    assert_eq!(result.record_count, 3);

    let registry_path = output.join("identity").join("registry.v1.json");
    assert!(
        registry_path.is_file(),
        "registry must be persisted outside generations"
    );
    assert!(output.join("identity").join("audit.v1.jsonl").is_file());

    let reloaded = IdentityRegistry::load_for_output(&output).expect("reload");
    assert_eq!(reloaded.revision(), 1);
    assert_eq!(reloaded.channels().len(), 3);
    assert_eq!(reloaded.checksum(), result.checksum);

    let mut ids = Vec::new();
    for record in reloaded.channels() {
        assert_eq!(
            record.channel_id.len(),
            36,
            "UUIDv4 opaque id: {}",
            record.channel_id
        );
        assert_eq!(record.channel_id.as_bytes()[14], b'4');
        assert!(
            !record
                .channel_id
                .contains(&stable_channel_id(&record.category, &record.canonical_name)),
            "channel_id must not be derived from category+name"
        );
        assert!(record.tombstone.is_none());
        ids.push(record.channel_id.clone());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3, "all three channels must have distinct ids");

    let fh_ws = reloaded
        .channels()
        .iter()
        .find(|record| record.canonical_name == "凤凰卫视")
        .expect("凤凰卫视 record");
    let fh_zw = reloaded
        .channels()
        .iter()
        .find(|record| record.canonical_name == "凤凰中文")
        .expect("凤凰中文 record");
    assert_ne!(fh_ws.channel_id, fh_zw.channel_id);
    assert!(
        !fh_ws.aliases.iter().any(|alias| alias == "凤凰中文"),
        "alias.txt primary must not become an identity alias merging two channels"
    );

    let audit = fs::read_to_string(output.join("identity").join("audit.v1.jsonl")).expect("audit");
    assert!(audit.contains("\"action\":\"migrate\""));
}

#[test]
fn alias_reuse_after_temporary_disappearance_keeps_identity() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");

    let first = observation("央视", "CCTV-1", &["cand-1"], &["hash-1"]);
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&first)).expect("run1");
    let channel_id = result
        .channel_id_for(&first.channel_key)
        .expect("id")
        .to_string();

    // Channel temporarily disappears: no tombstone, no alias removal.
    let result = IdentityRegistry::apply_update(&output, &[]).expect("run2");
    assert_eq!(result.record_count, 1);
    let registry = IdentityRegistry::load_for_output(&output).expect("load");
    assert!(registry.channels()[0].tombstone.is_none());

    // Channel reappears with a different category (new legacy key) and a new
    // candidate: the alias (name) must reuse the existing channel id.
    let reappeared = observation("央视频道", "CCTV-1", &["cand-2"], &["hash-2"]);
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&reappeared)).expect("run3");
    assert_eq!(
        result.channel_id_for(&reappeared.channel_key),
        Some(channel_id.as_str())
    );
    assert!(result.newly_minted.is_empty());

    let registry = IdentityRegistry::load_for_output(&output).expect("load");
    let record = registry.record_for_channel_id(&channel_id).expect("record");
    assert!(record.legacy_channel_keys.contains(&first.channel_key));
    assert!(record.legacy_channel_keys.contains(&reappeared.channel_key));
    assert!(record.legacy_candidate_ids.contains(&"cand-1".to_string()));
    assert!(record.legacy_candidate_ids.contains(&"cand-2".to_string()));
    assert!(record.source_url_hashes.contains(&"hash-1".to_string()));
    assert!(record.source_url_hashes.contains(&"hash-2".to_string()));
}

#[test]
fn ambiguous_cases_go_to_pending_instead_of_merging_or_minting() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");

    // 1. Same URL on two completely unknown channels: both channels stay
    //    independent and receive their own canonical channel id; the shared
    //    URL is still recorded as an ambiguity hint.
    let same_url = vec![
        observation("A", "频道甲", &["shared-id"], &["shared-url-hash"]),
        observation("B", "频道乙", &["shared-id"], &["shared-url-hash"]),
    ];
    let result = IdentityRegistry::apply_update(&output, &same_url).expect("shared url");
    let first_id = result
        .channel_id_for(&same_url[0].channel_key)
        .expect("first shared-url channel id")
        .to_string();
    let second_id = result
        .channel_id_for(&same_url[1].channel_key)
        .expect("second shared-url channel id")
        .to_string();
    assert_ne!(
        first_id, second_id,
        "shared URL channels must stay distinct"
    );
    assert_eq!(result.newly_minted.len(), 2);
    assert!(result.pending.iter().any(|pending| {
        pending.kind == PendingKind::SameUrlMultiChannel
            && pending.observed_channel_key == same_url[0].channel_key
    }));
    let registry = IdentityRegistry::load_for_output(&output).expect("load");
    assert_eq!(registry.channels().len(), 2);
    assert!(
        registry
            .channels()
            .iter()
            .any(|record| record.channel_id == first_id)
    );
    assert!(
        registry
            .channels()
            .iter()
            .any(|record| record.channel_id == second_id)
    );

    // 2. Duplicate names without shared URLs: pending, no mint.
    let duplicate = vec![
        observation("A", "同名频道", &["a-id"], &["a-hash"]),
        observation("B", "同名频道", &["b-id"], &["b-hash"]),
    ];
    let result = IdentityRegistry::apply_update(&output, &duplicate).expect("dup names");
    assert_eq!(result.channel_id_for(&duplicate[0].channel_key), None);
    assert!(
        result
            .pending
            .iter()
            .any(|pending| pending.kind == PendingKind::DuplicateName)
    );

    // 3. Suspected rename: existing 凤凰中文, new name 凤凰卫视 with the same
    //    candidate/source. Must not auto-merge or change the canonical name.
    let original = observation("卫视", "凤凰中文", &["phoenix-cand"], &["phoenix-hash"]);
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&original)).expect("orig");
    let phoenix_id = result
        .channel_id_for(&original.channel_key)
        .expect("id")
        .to_string();
    let renamed = observation("卫视", "凤凰卫视", &["phoenix-cand"], &["phoenix-hash"]);
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&renamed)).expect("rename");
    assert_eq!(result.channel_id_for(&renamed.channel_key), None);
    assert!(
        result
            .pending
            .iter()
            .any(|pending| pending.kind == PendingKind::SuspectedRename)
    );
    let registry = IdentityRegistry::load_for_output(&output).expect("load");
    let record = registry.record_for_channel_id(&phoenix_id).expect("record");
    assert_eq!(record.canonical_name, "凤凰中文");
    assert!(!record.legacy_channel_keys.contains(&renamed.channel_key));

    // 4. Merge candidate: one channel carrying identifiers of two identities.
    let left = observation("A", "左频道", &["left-id"], &["left-hash"]);
    let right = observation("B", "右频道", &["right-id"], &["right-hash"]);
    let setup = IdentityRegistry::apply_update(&output, &[left, right]).expect("setup");
    assert_eq!(setup.newly_minted.len(), 2);
    let merged = observation(
        "C",
        "合并候选",
        &["left-id", "right-id"],
        &["left-hash", "right-hash"],
    );
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&merged)).expect("merge");
    assert_eq!(result.channel_id_for(&merged.channel_key), None);
    assert!(
        result
            .pending
            .iter()
            .any(|pending| pending.kind == PendingKind::MergeCandidate)
    );
    assert!(result.newly_minted.is_empty());

    // 5. Split candidate: one existing identity claimed by two observations.
    let base = observation("S", "拆分频道", &["split-id"], &["split-hash"]);
    let setup =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&base)).expect("setup");
    let split_id = setup
        .channel_id_for(&base.channel_key)
        .expect("id")
        .to_string();
    let split_a = observation("S", "拆分频道", &["split-id"], &["split-hash"]);
    let split_b = observation("S2", "拆分频道", &["split-id"], &["split-hash"]);
    let result = IdentityRegistry::apply_update(&output, &[split_a.clone(), split_b.clone()])
        .expect("split");
    let assigned = [
        result
            .channel_id_for(&split_a.channel_key)
            .map(str::to_string),
        result
            .channel_id_for(&split_b.channel_key)
            .map(str::to_string),
    ];
    assert!(
        assigned.iter().all(|value| value.is_none()),
        "two strong claimants must not auto-merge: {assigned:?}"
    );
    assert!(result.pending.iter().any(|pending| matches!(
        pending.kind,
        PendingKind::SplitCandidate | PendingKind::DuplicateName | PendingKind::AmbiguousMatch
    )));
    let registry = IdentityRegistry::load_for_output(&output).expect("load");
    assert_eq!(registry.records_for_legacy_candidate("split-id").len(), 1);
    assert!(registry.record_for_channel_id(&split_id).is_some());
}

#[test]
fn tombstone_blocks_silent_revival_and_is_audited() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");
    let observed = observation("央视", "CCTV-1", &["cand-1"], &["hash-1"]);
    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&observed)).expect("apply");
    let channel_id = result
        .channel_id_for(&observed.channel_key)
        .expect("id")
        .to_string();

    let retired = IdentityRegistry::retire(
        &output,
        &channel_id,
        "owner retired",
        Some("owner"),
        Some("new-id"),
    )
    .expect("retire");
    assert!(retired.tombstone.is_some());
    assert_eq!(
        retired.tombstone.as_ref().expect("tombstone").reason,
        "owner retired"
    );
    // Aliases are retained in the tombstoned record.
    assert!(retired.legacy_candidate_ids.contains(&"cand-1".to_string()));

    let result =
        IdentityRegistry::apply_update(&output, std::slice::from_ref(&observed)).expect("revive");
    assert_eq!(result.channel_id_for(&observed.channel_key), None);
    assert!(
        result
            .pending
            .iter()
            .any(|pending| pending.kind == PendingKind::Tombstoned)
    );
    let audit = fs::read_to_string(output.join("identity").join("audit.v1.jsonl")).expect("audit");
    assert!(audit.contains("\"action\":\"tombstone\""));
    assert!(audit.contains("owner retired"));
}

#[test]
fn registry_checksum_detects_tampering() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");
    let observed = observation("央视", "CCTV-1", &["cand-1"], &["hash-1"]);
    IdentityRegistry::apply_update(&output, std::slice::from_ref(&observed)).expect("apply");

    let path = output.join("identity").join("registry.v1.json");
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
    document["revision"] = serde_json::json!(99);
    fs::write(&path, serde_json::to_vec(&document).expect("serialize")).expect("write");
    let error = IdentityRegistry::load_for_output(&output).expect_err("tamper must fail");
    assert!(format!("{error:#}").contains("checksum mismatch"));
}

fn candidate(channel_id: Option<&str>, id: &str, url: &str, order: usize) -> UpdateCandidate {
    let mut candidate =
        UpdateCandidate::new(url, BTreeMap::new(), SourceOrigin::Local, None, order);
    candidate.id = id.to_string();
    candidate.tested = true;
    candidate.valid = true;
    candidate.selected = true;
    candidate.output_order = Some(order);
    candidate.status = TestStatus::Valid;
    let _ = channel_id;
    candidate
}

fn plan(
    category: &str,
    name: &str,
    channel_id: Option<&str>,
    candidates: Vec<UpdateCandidate>,
) -> ChannelPlan {
    ChannelPlan {
        key: iptv_rs::domain::channel::ChannelKey::from_names(category, name),
        channel_id: channel_id.map(ToOwned::to_owned),
        category: category.to_string(),
        name: name.to_string(),
        primary: name.to_string(),
        normalized: name.to_string(),
        logo: None,
        candidates,
    }
}

#[test]
fn hls_listing_legacy_compat_conflict_and_canonical_modes() {
    let mut config = UpdateConfig::default();
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;

    // Unique legacy ids: legacy_hls_listing=true keeps old URLs per candidate.
    let unique = vec![
        plan(
            "央视",
            "CCTV-1",
            Some("11111111-1111-4111-8111-111111111111"),
            vec![candidate(None, "legacy-a", "http://example.invalid/a", 0)],
        ),
        plan(
            "央视",
            "CCTV-2",
            Some("22222222-2222-4222-8222-222222222222"),
            vec![candidate(None, "legacy-b", "http://example.invalid/b", 0)],
        ),
    ];
    assert!(iptv_rs::update::output::legacy_hls_conflicts(&unique).is_empty());
    let hls_m3u = iptv_rs::update::output::render_m3u(&unique, &config, true, None);
    assert!(hls_m3u.contains("http://home.lan:28000/hls/legacy-a.m3u8"));
    assert!(hls_m3u.contains("http://home.lan:28000/hls/legacy-b.m3u8"));
    assert!(!hls_m3u.contains("11111111-1111-4111-8111-111111111111"));

    // Cross-channel legacy id conflict: never emit the wrong legacy URL;
    // emit each channel's canonical URL exactly once.
    let conflicting = vec![
        plan(
            "央视",
            "CCTV-1",
            Some("11111111-1111-4111-8111-111111111111"),
            vec![
                candidate(None, "shared-legacy", "http://example.invalid/shared", 0),
                candidate(None, "shared-legacy-2", "http://example.invalid/shared2", 1),
            ],
        ),
        plan(
            "央视",
            "CCTV-2",
            Some("22222222-2222-4222-8222-222222222222"),
            vec![candidate(
                None,
                "shared-legacy",
                "http://example.invalid/shared",
                0,
            )],
        ),
        plan(
            "央视",
            "CCTV-3",
            Some("33333333-3333-4333-8333-333333333333"),
            vec![candidate(
                None,
                "shared-legacy-2",
                "http://example.invalid/shared2",
                0,
            )],
        ),
    ];
    let conflicts = iptv_rs::update::output::legacy_hls_conflicts(&conflicting);
    assert_eq!(conflicts.len(), 2);
    let first = &conflicts
        .iter()
        .find(|c| c.legacy_id == "shared-legacy")
        .expect("conflict");
    assert_eq!(
        first.channels,
        vec!["CCTV-1".to_string(), "CCTV-2".to_string()]
    );
    assert_eq!(
        first.channel_ids,
        vec![
            Some("11111111-1111-4111-8111-111111111111".to_string()),
            Some("22222222-2222-4222-8222-222222222222".to_string())
        ]
    );
    let hls_m3u = iptv_rs::update::output::render_m3u(&conflicting, &config, true, None);
    assert!(!hls_m3u.contains("/hls/shared-legacy.m3u8"));
    assert!(!hls_m3u.contains("/hls/shared-legacy-2.m3u8"));
    assert_eq!(
        hls_m3u
            .matches("http://home.lan:28000/hls/11111111-1111-4111-8111-111111111111.m3u8")
            .count(),
        1,
        "canonical URL must be deduped per channel"
    );
    assert!(
        hls_m3u.contains("http://home.lan:28000/hls/22222222-2222-4222-8222-222222222222.m3u8")
    );
    assert!(
        hls_m3u.contains("http://home.lan:28000/hls/33333333-3333-4333-8333-333333333333.m3u8")
    );
    let hls_txt =
        iptv_rs::update::output::render_result_txt(&conflicting, &config, None, true, None);
    assert!(!hls_txt.contains("/hls/shared-legacy.m3u8"));
    assert!(
        hls_txt.contains("http://home.lan:28000/hls/11111111-1111-4111-8111-111111111111.m3u8")
    );

    // legacy_hls_listing=false: exactly one canonical URL per channel.
    config.legacy_hls_listing = false;
    let canonical = iptv_rs::update::output::render_m3u(&conflicting, &config, true, None);
    assert_eq!(
        canonical
            .matches("http://home.lan:28000/hls/11111111-1111-4111-8111-111111111111.m3u8")
            .count(),
        1,
        "one canonical line per channel even with multiple candidates"
    );
    assert!(!canonical.contains("shared-legacy"));
    assert!(!canonical.contains("shared-legacy-2"));
}

fn write_secret(runtime: &Path, candidate_id: &str, url: &str) {
    let path = SecretStore::path(runtime);
    let mut store = SecretStore::load(&path).unwrap_or_else(|_| SecretStore::empty());
    store.upsert(
        &SecretStore::secret_ref(candidate_id),
        SecretEntry {
            channel_key: "ignored".to_string(),
            candidate_id: candidate_id.to_string(),
            url: url.to_string(),
            headers: BTreeMap::new(),
            created_at: String::new(),
            updated_at: String::new(),
        },
    );
    store
        .save_atomic(&path, "../runtime/candidate-secrets.v1.json")
        .expect("save secrets");
}

fn write_generation_with_shared_candidate(
    output: &Path,
    runtime: &Path,
    run_id: &str,
    payload: &CandidatePool,
) {
    let mut store =
        SecretStore::load(&SecretStore::path(runtime)).unwrap_or_else(|_| SecretStore::empty());
    let secret_meta = store
        .save_atomic(
            &SecretStore::path(runtime),
            "../runtime/candidate-secrets.v1.json",
        )
        .expect("save");
    let mut draft = GenerationDraft::new(
        run_id,
        "2027-01-02 00:00:00",
        iptv_rs::identity::IdentitySnapshotMeta {
            schema: "identity-registry@1".to_string(),
            revision: 1,
            checksum: "sha256:identity".to_string(),
            record_count: payload.channels.len(),
        },
        secret_meta,
    );
    draft.files.push(GenerationFile::new(
        "data/candidate-pool.v1.json",
        serde_json::to_vec_pretty(payload).expect("pool json"),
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
    draft.candidates = payload.channels.iter().map(|c| c.candidates.len()).sum();
    draft.selected_candidates = draft.candidates;
    commit_generation(output, draft, &store).expect("commit");
    let _ = relative_path(output, &SecretStore::path(runtime));
}

fn pool_candidate(candidate_id: &str, url: &str) -> CandidateRecord {
    CandidateRecord {
        candidate_id: candidate_id.to_string(),
        legacy_id: candidate_id.to_string(),
        public_url: format!("http://home.lan:28000/hls/{candidate_id}.m3u8"),
        legacy_url: format!("http://home.lan:28000/hls/{candidate_id}.m3u8"),
        url_hash: iptv_rs::secrets::url_hash(url),
        url_display: iptv_rs::secrets::display_url(url),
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

#[tokio::test]
async fn catalog_and_registry_resolve_canonical_and_legacy_with_ambiguity_policy() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output");
    fs::create_dir_all(&runtime).expect("runtime");

    write_secret(
        &runtime,
        "shared-candidate",
        "http://example.invalid/shared.m3u8",
    );
    let payload = CandidatePool {
        schema: iptv_rs::domain::source::CANDIDATE_POOL_SCHEMA.to_string(),
        run_id: "run-shared".to_string(),
        generated_at: "2027-01-02T00:00:00Z".to_string(),
        channels: vec![
            ChannelCandidatePool {
                channel_key: stable_channel_id("央视", "CCTV-1"),
                channel_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string()),
                name: "CCTV-1".to_string(),
                category: "央视".to_string(),
                primary: "CCTV-1".to_string(),
                normalized: "cctv1".to_string(),
                logo: None,
                candidates: vec![pool_candidate(
                    "shared-candidate",
                    "http://example.invalid/shared.m3u8",
                )],
                selected_candidate_ids: vec!["shared-candidate".to_string()],
            },
            ChannelCandidatePool {
                channel_key: stable_channel_id("央视", "CCTV-2"),
                channel_id: Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".to_string()),
                name: "CCTV-2".to_string(),
                category: "央视".to_string(),
                primary: "CCTV-2".to_string(),
                normalized: "cctv2".to_string(),
                logo: None,
                candidates: vec![pool_candidate(
                    "shared-candidate",
                    "http://example.invalid/shared.m3u8",
                )],
                selected_candidate_ids: vec!["shared-candidate".to_string()],
            },
        ],
    };
    write_generation_with_shared_candidate(&output, &runtime, "run-shared", &payload);

    // Default policy: first mapping kept, marked ambiguous with canonical id.
    let catalog = Catalog::load(&output, None).expect("catalog");
    let resolved = catalog
        .resolve_channel("shared-candidate")
        .expect("ambiguous resolves");
    assert!(resolved.ambiguous);
    assert!(!resolved.rejected);
    assert_eq!(resolved.matched_via, IdentifierKind::LegacyCandidateId);
    assert_eq!(
        resolved.canonical_channel_id.as_deref(),
        Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
    );
    assert_eq!(resolved.affected_channel_ids.len(), 2);
    assert_eq!(
        resolved.channel_key,
        iptv_rs::domain::channel::ChannelKey::from_trusted(stable_channel_id("央视", "CCTV-1"))
    );

    // Canonical channel ids always resolve unambiguously.
    let canonical = catalog
        .resolve_channel("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
        .expect("canonical");
    assert_eq!(canonical.matched_via, IdentifierKind::CanonicalChannelId);
    assert!(!canonical.ambiguous);

    // Policy=reject flags ambiguity instead of guessing.
    let options = CatalogLoadOptions {
        ambiguous_legacy_policy: AmbiguousLegacyPolicy::Reject,
        secret_store_path: None,
    };
    let rejecting = Catalog::load_with_options(&output, None, options).expect("catalog reject");
    let rejected = rejecting
        .resolve_channel("shared-candidate")
        .expect("resolution");
    assert!(rejected.ambiguous);
    assert!(rejected.rejected);

    // Registry (actor map) resolves canonical ids and rejects ambiguous ids
    // under policy=reject.
    let settings = Settings {
        output_dir: output.clone(),
        runtime_dir: Some(runtime.clone()),
        ..Settings::default()
    };
    let registry = Registry::new(settings, rejecting).await.expect("registry");
    assert!(
        registry
            .resolve("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
            .is_some()
    );
    assert!(
        registry.resolve("shared-candidate").is_none(),
        "reject policy returns no handle"
    );
    let detailed = registry
        .resolve_detailed("shared-candidate")
        .expect("detailed");
    assert!(detailed.rejected && detailed.ambiguous);
    registry.shutdown_all().await;
}

fn write_local_config(
    directory: &std::path::Path,
    urls: &[(&str, &str)],
) -> iptv_rs::update::config::UpdateConfig {
    let mut config = iptv_rs::update::config::UpdateConfig::default();
    config.output_dir = directory.join("output");
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;
    config.open_m3u_result = true;
    config.open_rtmp = true;
    config.open_update_time = false;
    config.logo_url = String::new();
    config.open_headers = false;
    let _ = urls;
    config
}

fn local_candidate(url: &str, order: usize) -> UpdateCandidate {
    let mut candidate =
        UpdateCandidate::new(url, BTreeMap::new(), SourceOrigin::Local, None, order);
    candidate.tested = true;
    candidate.valid = true;
    candidate.selected = true;
    candidate.output_order = Some(order);
    candidate.status = TestStatus::Valid;
    candidate
}

fn local_plan(category: &str, name: &str, urls: &[&str]) -> ChannelPlan {
    ChannelPlan {
        key: iptv_rs::domain::channel::ChannelKey::from_names(category, name),
        channel_id: None,
        category: category.to_string(),
        name: name.to_string(),
        primary: name.to_string(),
        normalized: name.to_string(),
        logo: None,
        candidates: urls
            .iter()
            .enumerate()
            .map(|(order, url)| local_candidate(url, order))
            .collect(),
    }
}

#[tokio::test]
async fn registry_reuses_unchanged_actors_and_resolves_canonical_and_legacy_ids() {
    let directory = tempdir().expect("temp dir");
    let config = write_local_config(directory.path(), &[]);
    let output = config.output_dir.clone();
    let runtime = directory.path().join("runtime");

    let url_a = "http://example.invalid/a.m3u8";
    let url_b = "http://example.invalid/b.m3u8";
    let mut channels = vec![
        local_plan("央视", "CCTV-1", &[url_a]),
        local_plan("央视", "CCTV-2", &[url_b]),
    ];
    iptv_rs::update::output::write_outputs(
        &config,
        "run-reuse-1",
        "2027-01-02 00:00:00",
        &mut channels,
        &[],
        &[],
    )
    .await
    .expect("first update");
    let channel_ids: Vec<String> = channels
        .iter()
        .map(|channel| channel.channel_id.clone().expect("channel id"))
        .collect();

    let settings = Settings {
        output_dir: output.clone(),
        runtime_dir: Some(runtime.clone()),
        ..Settings::default()
    };
    let catalog = Catalog::load(&output, None).expect("catalog");
    let registry = Registry::new(settings, catalog).await.expect("registry");

    // Canonical channel_id, legacy candidate id and legacy channel key all
    // resolve to the same actor.
    let key = iptv_rs::domain::channel::ChannelKey::from_names("央视", "CCTV-1");
    let handle = registry.channel(&key).expect("handle");
    assert!(
        registry.resolve(&channel_ids[0]).is_some(),
        "canonical id resolves"
    );
    assert!(
        registry.resolve(&stable_result_id_for(url_a)).is_some(),
        "legacy candidate id resolves"
    );
    assert!(
        registry
            .resolve(&stable_channel_id("央视", "CCTV-1"))
            .is_some(),
        "legacy channel key resolves"
    );
    let resolved = registry
        .resolve_detailed(&channel_ids[0])
        .expect("detailed");
    assert_eq!(resolved.channel_key, key);
    assert!(!resolved.ambiguous && !resolved.rejected);

    // Second update with identical channel definitions: the actor must be
    // reused (same Arc), not rebuilt.
    let mut channels_again = vec![
        local_plan("央视", "CCTV-1", &[url_a]),
        local_plan("央视", "CCTV-2", &[url_b]),
    ];
    iptv_rs::update::output::write_outputs(
        &config,
        "run-reuse-2",
        "2027-01-02 00:01:00",
        &mut channels_again,
        &[],
        &[],
    )
    .await
    .expect("second update");
    assert_eq!(
        channels_again[0].channel_id.as_deref(),
        Some(channel_ids[0].as_str()),
        "channel id must be stable across updates"
    );
    let changed = registry.reload_now().await.expect("reload");
    assert!(!changed, "identical catalog must not report a change");
    let reloaded_handle = registry.channel(&key).expect("handle after reload");
    assert!(
        Arc::ptr_eq(&handle, &reloaded_handle),
        "unchanged channel actor must be reused across reload"
    );

    // Third update changes CCTV-1's candidate list: while idle the actor is
    // replaced, and the legacy id of the new candidate resolves.
    let url_a2 = "http://example.invalid/a2.m3u8";
    let mut channels_changed = vec![
        local_plan("央视", "CCTV-1", &[url_a2]),
        local_plan("央视", "CCTV-2", &[url_b]),
    ];
    iptv_rs::update::output::write_outputs(
        &config,
        "run-reuse-3",
        "2027-01-02 00:02:00",
        &mut channels_changed,
        &[],
        &[],
    )
    .await
    .expect("third update");
    assert_eq!(
        channels_changed[0].channel_id.as_deref(),
        Some(channel_ids[0].as_str()),
        "channel id must survive a candidate change"
    );
    registry.reload_now().await.expect("reload changed");
    let replaced_handle = registry.channel(&key).expect("updated handle");
    assert!(
        Arc::ptr_eq(&handle, &replaced_handle),
        "Gate A hot update applies the new pool in place without rebuilding the actor"
    );
    assert!(registry.resolve(&stable_result_id_for(url_a2)).is_some());
    // Old candidate id is kept as an alias by the identity registry.
    assert!(
        registry.resolve(&stable_result_id_for(url_a)).is_some(),
        "pruned candidate id remains a read-only alias"
    );

    registry.shutdown_all().await;
}

fn stable_result_id_for(url: &str) -> String {
    iptv_rs::compat::ids::stable_result_id(url, Vec::<(String, Option<String>)>::new())
}

#[test]
fn migration_from_current_catalog_creates_registry_resolvable_aliases() {
    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");
    fs::create_dir_all(output.join("data")).expect("output dirs");
    let url = "http://example.invalid/legacy.m3u8";
    let candidate_id =
        iptv_rs::compat::ids::stable_result_id(url, Vec::<(String, Option<String>)>::new());
    fs::write(
        output.join("result.txt"),
        format!("央视,#genre#\nCCTV-1,{url}\n"),
    )
    .expect("result.txt");
    fs::write(
        output.join("hls.txt"),
        format!("央视,#genre#\nCCTV-1,http://home.lan:28000/hls/{candidate_id}.m3u8\n"),
    )
    .expect("hls.txt");

    // Legacy load before migration: no canonical channel id yet.
    let legacy = Catalog::load(&output, None).expect("legacy catalog");
    let key = iptv_rs::domain::channel::ChannelKey::from_names("央视", "CCTV-1");
    assert!(legacy.channel_id_for_key(&key).is_none());

    let result = iptv_rs::identity::migrate_catalog(&output, &legacy).expect("migrate");
    assert_eq!(result.newly_minted.len(), 1);
    let channel_id = result
        .channel_id_for(&stable_channel_id("央视", "CCTV-1"))
        .expect("migrated id")
        .to_string();

    // Reloading the legacy files now attaches the registry, so canonical and
    // legacy identifiers both resolve.
    let catalog = Catalog::load(&output, None).expect("catalog with registry");
    assert_eq!(catalog.channel_id_for_key(&key), Some(channel_id.as_str()));
    let canonical = catalog.resolve_channel(&channel_id).expect("canonical");
    assert_eq!(canonical.matched_via, IdentifierKind::CanonicalChannelId);
    assert_eq!(canonical.channel_key, key);
    let via_candidate = catalog
        .resolve_channel(&candidate_id)
        .expect("legacy candidate");
    assert_eq!(via_candidate.matched_via, IdentifierKind::LegacyCandidateId);
    assert_eq!(via_candidate.channel_key, key);
    let via_old_key = catalog
        .resolve_channel(&stable_channel_id("央视", "CCTV-1"))
        .expect("old channel key");
    assert_eq!(via_old_key.channel_key, key);
}

#[tokio::test]
async fn alias_table_conflict_keeps_phoenix_channels_independent() {
    let directory = tempdir().expect("temp dir");
    let config_dir = directory.path().join("config");
    fs::create_dir_all(&config_dir).expect("config dir");
    let output = directory.path().join("output");

    fs::write(
        config_dir.join("config.ini"),
        "[Settings]\n\
         source_file = config/demo.txt\n\
         local_file = config/local.txt\n\
         open_local = True\n\
         open_subscribe = False\n\
         open_epg = False\n\
         open_m3u_result = True\n\
         open_rtmp = True\n\
         speed_test_mode = manual\n\
         open_update_time = False\n\
         public_url = http://home.lan:28000\n\
         logo_url =\n",
    )
    .expect("config.ini");
    fs::write(
        config_dir.join("demo.txt"),
        "卫视,#genre#\n凤凰中文\n凤凰卫视\n",
    )
    .expect("template");
    // Display alias table maps 凤凰卫视 to 凤凰中文; the identity registry and
    // update routing must still keep the two template channels independent.
    fs::write(config_dir.join("alias.txt"), "凤凰中文,凤凰卫视\n").expect("alias");
    fs::write(
        config_dir.join("local.txt"),
        "凤凰中文,http://example.invalid/fhzw.m3u8\n凤凰卫视,http://example.invalid/fhws.m3u8\n",
    )
    .expect("local");

    let report = iptv_rs::update::run_update(
        &config_dir,
        &output,
        iptv_rs::update::UpdateCliOverrides::default(),
    )
    .await
    .expect("update");
    assert_eq!(
        report.summary.channels, 2,
        "both channels must be published"
    );

    let result_txt = fs::read_to_string(output.join("result.txt")).expect("result.txt");
    let zw_lines: Vec<&str> = result_txt
        .lines()
        .filter_map(|line| line.strip_prefix("凤凰中文,"))
        .collect();
    let ws_lines: Vec<&str> = result_txt
        .lines()
        .filter_map(|line| line.strip_prefix("凤凰卫视,"))
        .collect();
    assert_eq!(zw_lines, vec!["http://example.invalid/fhzw.m3u8"]);
    assert_eq!(ws_lines, vec!["http://example.invalid/fhws.m3u8"]);

    let registry = IdentityRegistry::load_for_output(&output).expect("registry");
    let zw = registry
        .channels()
        .iter()
        .find(|record| record.canonical_name == "凤凰中文")
        .expect("凤凰中文 identity");
    let ws = registry
        .channels()
        .iter()
        .find(|record| record.canonical_name == "凤凰卫视")
        .expect("凤凰卫视 identity");
    assert_ne!(
        zw.channel_id, ws.channel_id,
        "independent opaque channel ids"
    );
    let zw_candidate = stable_result_id_plain("http://example.invalid/fhzw.m3u8");
    let ws_candidate = stable_result_id_plain("http://example.invalid/fhws.m3u8");
    assert!(zw.legacy_candidate_ids.contains(&zw_candidate));
    assert!(!zw.legacy_candidate_ids.contains(&ws_candidate));
    assert!(ws.legacy_candidate_ids.contains(&ws_candidate));
    assert!(!ws.legacy_candidate_ids.contains(&zw_candidate));
    assert!(!ws.aliases.iter().any(|alias| alias == "凤凰中文"));
}

fn stable_result_id_plain(url: &str) -> String {
    iptv_rs::compat::ids::stable_result_id(url, Vec::<(String, Option<String>)>::new())
}

#[test]
fn shared_url_and_headers_keep_both_channels_in_catalog_and_hls_listing() {
    use iptv_rs::domain::channel::ChannelDefinition;

    let directory = tempdir().expect("temp dir");
    let output = directory.path().join("output");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&output).expect("output dir");

    let mut config = UpdateConfig::default();
    config.output_dir = output.clone();
    config.runtime_dir = Some(runtime.clone());
    config.public_url = "http://home.lan:28000".to_string();
    config.open_epg = false;
    config.open_m3u_result = true;
    config.open_rtmp = true;
    config.open_update_time = false;
    config.logo_url = String::new();
    config.open_headers = false;

    // 凤凰中文 and 凤凰卫视 share URL + headers (same stable_result_id); the
    // alias table also maps the display primary to 凤凰中文, while the owner
    // decision keeps the two template channels independent identities.
    let shared_url = "http://example.invalid/fhzw.m3u8";
    let mut shared_headers = BTreeMap::new();
    shared_headers.insert("User-Agent".to_string(), "PhoenixUA/1.0".to_string());
    let mut shared_candidate = UpdateCandidate::new(
        shared_url,
        shared_headers.clone(),
        SourceOrigin::Local,
        None,
        0,
    );
    shared_candidate.tested = true;
    shared_candidate.valid = true;
    shared_candidate.selected = true;
    shared_candidate.output_order = Some(0);
    shared_candidate.status = TestStatus::Valid;
    let shared_id = shared_candidate.id.clone();

    let mut zw_candidates = vec![shared_candidate.clone()];
    let mut own_zw = UpdateCandidate::new(
        "http://example.invalid/fhzw-own.m3u8",
        shared_headers.clone(),
        SourceOrigin::Local,
        None,
        1,
    );
    own_zw.tested = true;
    own_zw.valid = true;
    own_zw.selected = true;
    own_zw.output_order = Some(1);
    own_zw.status = TestStatus::Valid;
    zw_candidates.push(own_zw);

    let ws_candidates = vec![shared_candidate];

    let mut zw_plan = plan("卫视", "凤凰中文", None, zw_candidates);
    zw_plan.primary = "凤凰中文".to_string();
    zw_plan.normalized = "凤凰中文".to_string();
    let mut ws_plan = plan("卫视", "凤凰卫视", None, ws_candidates);
    ws_plan.primary = "凤凰中文".to_string();
    ws_plan.normalized = "凤凰中文".to_string();

    let mut channels = vec![zw_plan, ws_plan];
    let runtime_handle = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime_handle.block_on(async {
        iptv_rs::update::output::write_outputs(
            &config,
            "run-shared-url",
            "2027-01-02 00:00:00",
            &mut channels,
            &[],
            &[],
        )
        .await
        .expect("write outputs with shared URL+headers");
    });

    let zw_id = channels[0]
        .channel_id
        .clone()
        .expect("凤凰中文 canonical id");
    let ws_id = channels[1]
        .channel_id
        .clone()
        .expect("凤凰卫视 canonical id");
    assert_ne!(zw_id, ws_id, "shared URL must not merge channel ids");

    // The catalog must retain candidates for both channels (channel-scoped
    // dedupe only) even though the legacy candidate id is shared.
    let zw_key = iptv_rs::domain::channel::ChannelKey::from_names("卫视", "凤凰中文");
    let ws_key = iptv_rs::domain::channel::ChannelKey::from_names("卫视", "凤凰卫视");
    let catalog = Catalog::load(&output, None).expect("load catalog");
    assert_eq!(
        catalog
            .channel(&zw_key)
            .expect("凤凰中文 channel")
            .candidates
            .len(),
        2,
        "凤凰中文 must keep its shared + own candidates"
    );
    assert_eq!(
        catalog
            .channel(&ws_key)
            .expect("凤凰卫视 channel")
            .candidates
            .len(),
        1,
        "凤凰卫视 must keep the shared candidate instead of being dropped"
    );
    assert_eq!(catalog.channel_id_for_key(&zw_key), Some(zw_id.as_str()));
    assert_eq!(catalog.channel_id_for_key(&ws_key), Some(ws_id.as_str()));

    // Both canonical routes resolve unambiguously to their own channel.
    let zw_resolved = catalog
        .resolve_channel(&zw_id)
        .expect("凤凰中文 canonical route");
    assert_eq!(zw_resolved.channel_key, zw_key);
    assert!(!zw_resolved.ambiguous && !zw_resolved.rejected);
    let ws_resolved = catalog
        .resolve_channel(&ws_id)
        .expect("凤凰卫视 canonical route");
    assert_eq!(ws_resolved.channel_key, ws_key);
    assert!(!ws_resolved.ambiguous && !ws_resolved.rejected);
    // The shared legacy candidate id remains marked ambiguous for callers.
    let legacy_resolved = catalog
        .resolve_channel(&shared_id)
        .expect("shared legacy id resolves first mapping");
    assert!(legacy_resolved.ambiguous);
    assert_eq!(legacy_resolved.affected_channel_ids.len(), 2);

    // Direct Catalog::from_channels must also keep both channels.
    let definition = |name: &str| ChannelDefinition {
        key: iptv_rs::domain::channel::ChannelKey::from_names("卫视", name),
        name: name.to_string(),
        category: "卫视".to_string(),
        candidates: vec![iptv_rs::domain::source::CandidateSource {
            id: shared_id.clone(),
            url: shared_url.to_string(),
            headers: shared_headers.clone(),
            origin: SourceOrigin::Local,
            metadata: SourceMetadata::default(),
        }],
    };
    let direct = Catalog::from_channels(vec![definition("凤凰中文"), definition("凤凰卫视")]);
    assert_eq!(
        direct.channel(&zw_key).expect("direct zw").candidates.len(),
        1
    );
    assert_eq!(
        direct.channel(&ws_key).expect("direct ws").candidates.len(),
        1
    );
    assert!(direct.is_legacy_id_ambiguous(&shared_id));

    // hls.m3u / hls.txt must contain both channels via canonical URLs, never
    // the shared legacy URL that could only route to the first channel.
    let hls_m3u = fs::read_to_string(output.join("hls.m3u")).expect("hls.m3u");
    assert!(
        hls_m3u.contains(&format!("http://home.lan:28000/hls/{zw_id}.m3u8")),
        "凤凰中文 missing from hls.m3u: {hls_m3u}"
    );
    assert!(
        hls_m3u.contains(&format!("http://home.lan:28000/hls/{ws_id}.m3u8")),
        "凤凰卫视 missing from hls.m3u: {hls_m3u}"
    );
    assert!(hls_m3u.contains("凤凰中文"));
    assert!(hls_m3u.contains("凤凰卫视"));
    assert!(
        !hls_m3u.contains(&format!("/hls/{shared_id}.m3u8")),
        "shared legacy URL must not be emitted in hls.m3u: {hls_m3u}"
    );
    let hls_txt = fs::read_to_string(output.join("hls.txt")).expect("hls.txt");
    assert!(hls_txt.contains("凤凰中文"));
    assert!(hls_txt.contains("凤凰卫视"));
    assert!(!hls_txt.contains(&format!("/hls/{shared_id}.m3u8")));

    // The committed pool and the runtime catalog agree for both channels.
    let pool = catalog.full_pool().expect("full pool");
    let pool_zw = pool
        .channels
        .iter()
        .find(|channel| channel.name == "凤凰中文")
        .expect("pool 凤凰中文");
    let pool_ws = pool
        .channels
        .iter()
        .find(|channel| channel.name == "凤凰卫视")
        .expect("pool 凤凰卫视");
    assert_eq!(pool_zw.candidates.len(), 2);
    assert_eq!(pool_ws.candidates.len(), 1);
    assert_eq!(pool_zw.channel_id.as_deref(), Some(zw_id.as_str()));
    assert_eq!(pool_ws.channel_id.as_deref(), Some(ws_id.as_str()));

    // Real registry resolution (same layer HTTP uses) maps both canonical ids
    // to distinct actor handles.
    let settings = Settings {
        output_dir: output.clone(),
        runtime_dir: Some(runtime),
        ..Settings::default()
    };
    let runtime_handle = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime_handle.block_on(async {
        let registry = Registry::new(settings, catalog).await.expect("registry");
        let zw_handle = registry.channel(&zw_key).expect("凤凰中文 actor");
        let ws_handle = registry.channel(&ws_key).expect("凤凰卫视 actor");
        assert_ne!(zw_handle.actor_id(), ws_handle.actor_id());
        assert_eq!(
            registry
                .catalog()
                .channel(&zw_key)
                .expect("zw catalog")
                .candidates
                .len(),
            2
        );
        assert_eq!(
            registry
                .catalog()
                .channel(&ws_key)
                .expect("ws catalog")
                .candidates
                .len(),
            1
        );
        assert!(registry.resolve(&zw_id).is_some());
        assert!(registry.resolve(&ws_id).is_some());
        registry.shutdown_all().await;
    });
}
