//! Immutable generation publication, pointer loading and forced rollback.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::identity::IdentitySnapshotMeta;
use crate::secrets::{SECRET_STORE_FILENAME, SecretStore, SecretStoreMeta};

use super::manifest::{
    DEFAULT_RETAIN_GENERATIONS, FileChecksum, GENERATION_MANIFEST_SCHEMA,
    GENERATION_POINTER_SCHEMA, GENERATIONS_DIR, GenerationArtifacts, GenerationManifest,
    GenerationPointer, MANIFEST_FILE, MirrorSpec, POINTER_FILE,
};

/// One file written into a generation directory.
#[derive(Debug, Clone)]
pub struct GenerationFile {
    pub path: String,
    pub content: Vec<u8>,
}

impl GenerationFile {
    /// Builds a generation file from text or bytes.
    pub fn new(path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            content: content.into(),
        }
    }
}

/// Everything needed to publish one immutable generation.
#[derive(Debug, Clone)]
pub struct GenerationDraft {
    pub run_id: String,
    pub created_at: String,
    pub files: Vec<GenerationFile>,
    pub artifacts: GenerationArtifacts,
    pub identity: IdentitySnapshotMeta,
    pub secret_store: SecretStoreMeta,
    pub channels: usize,
    pub candidates: usize,
    pub selected_candidates: usize,
    pub retain_generations: usize,
}

impl GenerationDraft {
    /// Creates a draft with the default retention policy.
    pub fn new(
        run_id: impl Into<String>,
        created_at: impl Into<String>,
        identity: IdentitySnapshotMeta,
        secret_store: SecretStoreMeta,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            created_at: created_at.into(),
            files: Vec::new(),
            artifacts: GenerationArtifacts::default(),
            identity,
            secret_store,
            channels: 0,
            candidates: 0,
            selected_candidates: 0,
            retain_generations: DEFAULT_RETAIN_GENERATIONS,
        }
    }
}

/// Summary of a committed generation.
#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub run_id: String,
    pub sequence: u64,
    pub manifest_checksum: String,
    pub generation_dir: PathBuf,
    pub mirrored_files: Vec<String>,
    pub pruned_generations: Vec<String>,
    pub previous_run_id: Option<String>,
}

/// A verified generation loaded from the pointer (or a fallback).
#[derive(Debug, Clone)]
pub struct LoadedGeneration {
    pub manifest: GenerationManifest,
    pub dir: PathBuf,
    /// Set when the pointer target was invalid and a previous committed
    /// generation was loaded instead.
    pub fallback_from: Option<String>,
}

/// Summary of a rollback or repair transaction.
#[derive(Debug, Clone)]
pub struct RollbackOutcome {
    pub run_id: String,
    pub previous_run_id: Option<String>,
    pub mirrored_files: Vec<String>,
    pub reload_marker: String,
    pub pointer_switched: bool,
}

/// Returns the directory of one generation.
pub fn generation_dir(output_dir: &Path, run_id: &str) -> PathBuf {
    output_dir.join(GENERATIONS_DIR).join(run_id)
}

/// Returns the pointer path (`output/current.json`).
pub fn pointer_path(output_dir: &Path) -> PathBuf {
    output_dir.join(POINTER_FILE)
}

/// Loads `output/current.json` when it exists and parses cleanly.
pub fn load_pointer(output_dir: &Path) -> Result<Option<GenerationPointer>> {
    let path = pointer_path(output_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read generation pointer {}", path.display()));
        }
    };
    let pointer: GenerationPointer = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid generation pointer {}", path.display()))?;
    if pointer.schema != GENERATION_POINTER_SCHEMA {
        bail!(
            "unsupported generation pointer schema {:?} (expected {:?})",
            pointer.schema,
            GENERATION_POINTER_SCHEMA
        );
    }
    Ok(Some(pointer))
}

/// Verifies a generation directory against its manifest checksums.
pub fn verify_generation(output_dir: &Path, run_id: &str) -> Result<LoadedGeneration> {
    validate_run_id(run_id)?;
    let dir = generation_dir(output_dir, run_id);
    let manifest_path = dir.join(MANIFEST_FILE);
    let bytes = fs::read(&manifest_path)
        .with_context(|| format!("missing generation manifest {}", manifest_path.display()))?;
    let manifest: GenerationManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid generation manifest {}", manifest_path.display()))?;
    if manifest.schema != GENERATION_MANIFEST_SCHEMA {
        bail!(
            "generation {} has unsupported schema {:?} (expected {:?})",
            run_id,
            manifest.schema,
            GENERATION_MANIFEST_SCHEMA
        );
    }
    if manifest.run_id != run_id {
        bail!(
            "generation manifest run_id {:?} does not match directory {:?}",
            manifest.run_id,
            run_id
        );
    }
    if !manifest.verify_checksum() {
        bail!("generation {} manifest checksum mismatch", run_id);
    }
    for (relative, expected) in &manifest.files {
        let relative_path = safe_relative(relative)?;
        let full_path = dir.join(relative_path);
        let content = fs::read(&full_path)
            .with_context(|| format!("generation {} is missing {}", run_id, relative))?;
        let actual = FileChecksum {
            sha256: sha256_hex(&content),
            size: content.len() as u64,
        };
        if &actual != expected {
            bail!(
                "generation {} file {} checksum mismatch (expected {}, got {})",
                run_id,
                relative,
                expected.sha256,
                actual.sha256
            );
        }
    }
    for spec in &manifest.mirror {
        safe_relative(&spec.path)?;
        if !manifest.files.contains_key(&spec.path) {
            bail!(
                "generation {} mirror path {} is not listed in manifest files",
                run_id,
                spec.path
            );
        }
    }
    if let Some(pool) = &manifest.artifacts.candidate_pool {
        if !manifest.files.contains_key(pool) {
            bail!(
                "generation {} candidate pool {} is not listed in manifest files",
                run_id,
                pool
            );
        }
    }
    Ok(LoadedGeneration {
        manifest,
        dir,
        fallback_from: None,
    })
}

/// Verifies raw bytes against the manifest checksum recorded for `relative`
/// inside `loaded`.
pub fn verify_file_bytes(loaded: &LoadedGeneration, relative: &str, bytes: &[u8]) -> bool {
    loaded.manifest.files.get(relative).is_some_and(|expected| {
        expected.size == bytes.len() as u64 && expected.sha256 == sha256_hex(bytes)
    })
}

/// Loads the committed generation referenced by `output/current.json`.
///
/// Returns `Ok(None)` when no pointer exists (legacy deployments/tests that
/// only have top-level `result.txt`/`hls.txt`). When a pointer exists but its
/// target is invalid, the previous committed generation is loaded and
/// `fallback_from` records the failed run id. A pointer that exists with no
/// usable fallback is an error: half-written updates are never loaded.
pub fn try_load_current(output_dir: &Path) -> Result<Option<LoadedGeneration>> {
    let path = pointer_path(output_dir);
    if !path.exists() {
        return Ok(None);
    }
    let pointer_bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read generation pointer {}", path.display()));
        }
    };
    let parsed: Result<GenerationPointer> = serde_json::from_slice(&pointer_bytes)
        .map_err(anyhow::Error::from)
        .and_then(|pointer: GenerationPointer| {
            if pointer.schema != GENERATION_POINTER_SCHEMA {
                bail!(
                    "unsupported generation pointer schema {:?} (expected {:?})",
                    pointer.schema,
                    GENERATION_POINTER_SCHEMA
                );
            }
            Ok(pointer)
        });

    let mut failures = Vec::new();
    match parsed {
        Ok(pointer) => {
            match verify_generation(output_dir, &pointer.run_id).and_then(|loaded| {
                if loaded.manifest.checksum != pointer.manifest_checksum {
                    bail!(
                        "pointer checksum {} does not match manifest checksum {}",
                        pointer.manifest_checksum,
                        loaded.manifest.checksum
                    );
                }
                Ok(loaded)
            }) {
                Ok(loaded) => return Ok(Some(loaded)),
                Err(error) => {
                    warn!(
                        run_id = %pointer.run_id,
                        error = %format!("{error:#}"),
                        "committed generation failed validation; trying previous generation"
                    );
                    failures.push(format!("{}: {error:#}", pointer.run_id));
                }
            }
            if let Some(previous) = &pointer.previous_run_id {
                match verify_generation(output_dir, previous) {
                    Ok(mut loaded) => {
                        loaded.fallback_from = Some(pointer.run_id.clone());
                        info!(run_id = %loaded.manifest.run_id, failed = %pointer.run_id, "fell back to previous committed generation");
                        return Ok(Some(loaded));
                    }
                    Err(error) => failures.push(format!("previous {previous}: {error:#}")),
                }
            }
            let mut candidates = list_generations(output_dir);
            candidates.sort_by_key(|candidate| Reverse(candidate.1));
            for (run_id, _, _) in candidates {
                if run_id == pointer.run_id {
                    continue;
                }
                match verify_generation(output_dir, &run_id) {
                    Ok(mut loaded) => {
                        loaded.fallback_from = Some(pointer.run_id.clone());
                        info!(run_id = %loaded.manifest.run_id, failed = %pointer.run_id, "fell back to committed generation");
                        return Ok(Some(loaded));
                    }
                    Err(error) => failures.push(format!("{run_id}: {error:#}")),
                }
            }
            bail!(
                "generation pointer {} is invalid and no previous committed generation is usable: {}",
                pointer.run_id,
                failures.join("; ")
            )
        }
        Err(error) => {
            warn!(
                error = %format!("{error:#}"),
                "generation pointer is invalid; scanning for newest committed generation"
            );
            failures.push(format!("pointer: {error:#}"));
            let mut candidates = list_generations(output_dir);
            candidates.sort_by_key(|candidate| Reverse(candidate.1));
            for (run_id, _, _) in candidates {
                match verify_generation(output_dir, &run_id) {
                    Ok(mut loaded) => {
                        loaded.fallback_from = Some("<invalid-pointer>".to_string());
                        info!(run_id = %loaded.manifest.run_id, "loaded committed generation with invalid pointer");
                        return Ok(Some(loaded));
                    }
                    Err(error) => failures.push(format!("{run_id}: {error:#}")),
                }
            }
            bail!(
                "generation pointer is invalid and no committed generation is usable: {}",
                failures.join("; ")
            )
        }
    }
}

/// Commits one immutable generation and mirrors it to the output root.
///
/// Order: stage + fsync generation -> rename into `generations/<run_id>` ->
/// atomic pointer update -> expand and atomically mirror top-level files ->
/// write `data/catalog.reload` -> post-commit self-check -> prune old
/// generations. On any failure after the pointer update, the previous pointer
/// and mirrors are restored.
pub fn commit_generation(
    output_dir: &Path,
    draft: GenerationDraft,
    secrets: &SecretStore,
) -> Result<CommitOutcome> {
    validate_run_id(&draft.run_id)?;
    let generations_dir = output_dir.join(GENERATIONS_DIR);
    fs::create_dir_all(&generations_dir)
        .with_context(|| format!("failed to create {}", generations_dir.display()))?;
    let _lock = OutputLock::acquire(&generations_dir.join(".commit.lock"))?;

    let previous_pointer = read_pointer_lenient(output_dir);
    let sequence = next_sequence(&generations_dir);
    let final_dir = generations_dir.join(&draft.run_id);
    if final_dir.exists() {
        bail!(
            "generation {} already exists at {}; generations are immutable",
            draft.run_id,
            final_dir.display()
        );
    }

    // 1. Stage the complete generation and fsync every file.
    let staging_dir = generations_dir.join(format!(
        ".staging-{}-{}-{}",
        draft.run_id,
        std::process::id(),
        nanos()
    ));
    fs::create_dir_all(&staging_dir)
        .with_context(|| format!("failed to create {}", staging_dir.display()))?;
    let staged = (|| -> Result<BTreeMap<String, FileChecksum>> {
        let mut files = BTreeMap::new();
        for file in &draft.files {
            let relative = normalize_relative(&file.path)?;
            if relative == MANIFEST_FILE {
                bail!("generation draft must not include {}", MANIFEST_FILE);
            }
            if files.contains_key(&relative) {
                bail!("duplicate generation file {}", relative);
            }
            let destination = staging_dir.join(&relative);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            write_file_sync(&destination, &file.content)?;
            files.insert(
                relative,
                FileChecksum {
                    sha256: sha256_hex(&file.content),
                    size: file.content.len() as u64,
                },
            );
        }
        Ok(files)
    })();
    let files = match staged {
        Ok(files) => files,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
    };

    let mirror = build_mirror_specs(&draft.artifacts, &files)?;
    let mut manifest = GenerationManifest {
        schema: GENERATION_MANIFEST_SCHEMA.to_string(),
        run_id: draft.run_id.clone(),
        sequence,
        created_at: draft.created_at.clone(),
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        channels: draft.channels,
        candidates: draft.candidates,
        selected_candidates: draft.selected_candidates,
        files,
        mirror,
        artifacts: draft.artifacts.clone(),
        secret_store: draft.secret_store.clone(),
        identity: draft.identity.clone(),
        checksum: String::new(),
    };
    manifest.checksum = manifest.compute_checksum();
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    write_file_sync(&staging_dir.join(MANIFEST_FILE), &manifest_bytes)?;
    fsync_dir(&staging_dir);

    // 2. Rename the fsynced staging directory into place (immutable).
    if let Err(error) = fs::rename(&staging_dir, &final_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error).with_context(|| {
            format!(
                "failed to publish generation directory {}",
                final_dir.display()
            )
        });
    }
    fsync_dir(&generations_dir);

    // Snapshot everything that may be touched so a failed commit can restore
    // the previous committed state.
    let target = LoadedGeneration {
        manifest: manifest.clone(),
        dir: final_dir.clone(),
        fallback_from: None,
    };
    // Pre-commit secret validation: every candidate `secret_ref` and every
    // mirrored placeholder must resolve before the immutable pointer moves.
    // A missing secret fails the commit while the previous generation (and
    // pointer) remain untouched — never expose a half-finished generation.
    let expected = match validate_generation_secret_refs(&target, secrets)
        .and_then(|()| expected_mirror_files(&target, secrets))
    {
        Ok(expected) => expected,
        Err(error) => {
            let _ = fs::remove_dir_all(&final_dir);
            return Err(error).context(
                "generation references secrets missing from the secret store; refusing to commit",
            );
        }
    };
    let mut tracked: BTreeSet<String> = target
        .manifest
        .mirror
        .iter()
        .map(|spec| spec.path.clone())
        .collect();
    if let Some(previous) = &previous_pointer {
        if let Ok(previous_loaded) = verify_generation(output_dir, &previous.run_id) {
            tracked.extend(
                previous_loaded
                    .manifest
                    .mirror
                    .iter()
                    .map(|spec| spec.path.clone()),
            );
        }
    }
    tracked.insert("data/catalog.reload".to_string());
    tracked.insert(POINTER_FILE.to_string());
    let backup = snapshot_paths(output_dir, &tracked);

    // 3. Atomically update the pointer.
    let previous_run_id = previous_pointer
        .as_ref()
        .map(|pointer| pointer.run_id.clone());
    let pointer = GenerationPointer {
        schema: GENERATION_POINTER_SCHEMA.to_string(),
        run_id: draft.run_id.clone(),
        manifest_checksum: manifest.checksum.clone(),
        committed_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        sequence,
        previous_run_id: previous_run_id.clone(),
    };
    if let Err(error) = write_pointer_atomic(output_dir, &pointer) {
        let _ = fs::remove_dir_all(&final_dir);
        return Err(error);
    }

    // 4. Mirror top-level files, write the reload marker, self-check.
    let mirror_result = (|| -> Result<Vec<String>> {
        install_mirrors(output_dir, &target.manifest, &expected)?;
        write_reload_marker_sync(output_dir, &draft.run_id)?;
        verify_mirrors(output_dir, &expected)?;
        let reread =
            load_pointer(output_dir)?.context("generation pointer disappeared after commit")?;
        if reread.run_id != draft.run_id || reread.manifest_checksum != manifest.checksum {
            bail!("post-commit pointer self-check failed");
        }
        verify_generation(output_dir, &draft.run_id)?;
        // Post-commit secret_ref verification against the on-disk store.
        let committed_secrets = load_secrets_for_generation(output_dir, &target)?;
        validate_generation_secret_refs(&target, &committed_secrets)?;
        Ok(expected.keys().cloned().collect())
    })();
    let mirrored_files = match mirror_result {
        Ok(files) => files,
        Err(error) => {
            let _ = restore_paths(output_dir, &backup);
            let _ = fs::remove_dir_all(&final_dir);
            return Err(error).context(
                "generation commit failed after pointer update; restored previous pointer and mirrors",
            );
        }
    };

    // 5. Retain the most recent generations (best effort).
    let retain = draft.retain_generations.max(2);
    let pruned_generations = prune_generations(
        &generations_dir,
        &draft.run_id,
        previous_run_id.as_deref(),
        retain,
    );

    info!(
        run_id = %draft.run_id,
        sequence,
        mirrored = mirrored_files.len(),
        pruned = pruned_generations.len(),
        "generation committed"
    );
    Ok(CommitOutcome {
        run_id: draft.run_id,
        sequence,
        manifest_checksum: manifest.checksum,
        generation_dir: final_dir,
        mirrored_files,
        pruned_generations,
        previous_run_id,
    })
}

/// Forced rollback transaction.
///
/// Validates the target generation and its secrets, stages and fsyncs the
/// expanded top-level mirrors, atomically replaces the mirrors, switches the
/// pointer, then writes `catalog.reload` and runs a post-commit self-check.
/// On failure the previous pointer and top-level mirrors are restored. It is
/// impossible to move the pointer without re-mirroring.
pub fn rollback_to_generation(output_dir: &Path, target_run_id: &str) -> Result<RollbackOutcome> {
    rollback_to_generation_with_runtime_dir(output_dir, target_run_id, None)
}

/// Forced rollback with an explicit runtime directory hosting the restricted
/// secret store (used by `iptv-rs rollback --runtime-dir`).
pub fn rollback_to_generation_with_runtime_dir(
    output_dir: &Path,
    target_run_id: &str,
    runtime_dir: Option<&Path>,
) -> Result<RollbackOutcome> {
    validate_run_id(target_run_id)?;
    let generations_dir = output_dir.join(GENERATIONS_DIR);
    fs::create_dir_all(&generations_dir)?;
    // Unify with `write_outputs`: an in-flight update holds `.update.lock`
    // until its commit finishes, and this rollback waits for it rather than
    // racing its pointer/mirror transaction. Lock order is always
    // `.update.lock` -> `.commit.lock`.
    let _update_lock = acquire_update_lock(output_dir)?;
    let _lock = OutputLock::acquire(&generations_dir.join(".commit.lock"))?;

    let previous_pointer = read_pointer_lenient(output_dir);
    let target = verify_generation(output_dir, target_run_id)
        .with_context(|| format!("rollback target generation {target_run_id} is not committed"))?;
    let secrets = load_secrets_for_rollback(output_dir, &target, runtime_dir)?;
    validate_generation_secret_refs(&target, &secrets)?;
    let expected = expected_mirror_files(&target, &secrets).with_context(|| {
        format!("rollback target {target_run_id} references secrets that are missing from the secret store")
    })?;

    run_forced_mirror_transaction(
        output_dir,
        &target,
        secrets,
        expected,
        previous_pointer.as_ref(),
        true,
    )
}

/// Re-mirrors the currently committed generation from its immutable files and
/// verifies the mirrors byte for byte. Also repairs an invalid pointer when a
/// valid previous committed generation can be loaded.
pub fn repair_mirrors(output_dir: &Path) -> Result<RollbackOutcome> {
    repair_mirrors_with_runtime_dir(output_dir, None)
}

/// Re-mirrors with an explicit runtime directory hosting the restricted
/// secret store (used by `iptv-rs repair-mirrors --runtime-dir`).
pub fn repair_mirrors_with_runtime_dir(
    output_dir: &Path,
    runtime_dir: Option<&Path>,
) -> Result<RollbackOutcome> {
    let generations_dir = output_dir.join(GENERATIONS_DIR);
    fs::create_dir_all(&generations_dir)?;
    // Same operation lock as update/rollback: repair-mirrors must not read a
    // pointer or mirror state that an in-flight update is changing, and an
    // update must not commit halfway through a repair.
    let _update_lock = acquire_update_lock(output_dir)?;
    let _lock = OutputLock::acquire(&generations_dir.join(".commit.lock"))?;

    let loaded = try_load_current(output_dir)?
        .context("no committed generation pointer exists to repair mirrors from")?;
    let secrets = load_secrets_for_rollback(output_dir, &loaded, runtime_dir)?;
    validate_generation_secret_refs(&loaded, &secrets)?;
    let expected = expected_mirror_files(&loaded, &secrets)?;
    let previous_pointer = read_pointer_lenient(output_dir);
    run_forced_mirror_transaction(
        output_dir,
        &loaded,
        secrets,
        expected,
        previous_pointer.as_ref(),
        true,
    )
}

fn run_forced_mirror_transaction(
    output_dir: &Path,
    target: &LoadedGeneration,
    secrets: SecretStore,
    expected: BTreeMap<String, Vec<u8>>,
    previous_pointer: Option<&GenerationPointer>,
    force_pointer: bool,
) -> Result<RollbackOutcome> {
    let previous_pointer_bytes = fs::read(pointer_path(output_dir)).ok();
    let previous_run_id = previous_pointer.map(|pointer| pointer.run_id.clone());

    let mut tracked: BTreeSet<String> = expected.keys().cloned().collect();
    if let Some(previous) = previous_pointer {
        if let Ok(previous_loaded) = verify_generation(output_dir, &previous.run_id) {
            tracked.extend(
                previous_loaded
                    .manifest
                    .mirror
                    .iter()
                    .map(|spec| spec.path.clone()),
            );
        }
    }
    tracked.insert("data/catalog.reload".to_string());
    tracked.insert(POINTER_FILE.to_string());
    let backup = snapshot_paths(output_dir, &tracked);

    let staging_dir = output_dir.join(format!(".mirror-stage-{}-{}", std::process::id(), nanos()));
    fs::create_dir_all(&staging_dir)?;

    let result = (|| -> Result<RollbackOutcome> {
        // Stage every expanded mirror file and fsync it.
        for (relative, content) in &expected {
            let staged = staging_dir.join(normalize_relative(relative)?);
            if let Some(parent) = staged.parent() {
                fs::create_dir_all(parent)?;
            }
            write_file_sync(&staged, content)?;
        }
        fsync_dir(&staging_dir);

        // Atomically replace top-level mirrors from staging.
        let mut mirrored_files = Vec::with_capacity(expected.len());
        for relative in expected.keys() {
            let staged = staging_dir.join(normalize_relative(relative)?);
            let destination = output_dir.join(normalize_relative(relative)?);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&staged, &destination)
                .with_context(|| format!("failed to replace mirror {}", destination.display()))?;
            fsync_dir(destination.parent().unwrap_or(output_dir));
            mirrored_files.push(relative.clone());
        }
        remove_stale_family_dirs(output_dir, &target.manifest)?;

        // Switch the pointer (never without re-mirroring first).
        let pointer_changed = match previous_pointer {
            Some(previous)
                if !force_pointer
                    && previous.run_id == target.manifest.run_id
                    && previous.manifest_checksum == target.manifest.checksum =>
            {
                false
            }
            _ => {
                let previous_for_pointer = match previous_pointer {
                    Some(previous) if previous.run_id == target.manifest.run_id => {
                        previous.previous_run_id.clone()
                    }
                    Some(previous) => Some(previous.run_id.clone()),
                    None => None,
                };
                let pointer = GenerationPointer {
                    schema: GENERATION_POINTER_SCHEMA.to_string(),
                    run_id: target.manifest.run_id.clone(),
                    manifest_checksum: target.manifest.checksum.clone(),
                    committed_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                    sequence: target.manifest.sequence,
                    previous_run_id: previous_for_pointer,
                };
                write_pointer_atomic(output_dir, &pointer)?;
                true
            }
        };

        // Publish the reload marker only after the pointer switch: a
        // concurrent reader can then never consume the new marker while still
        // reading the old pointer.
        write_reload_marker_sync(output_dir, &target.manifest.run_id)?;

        // Post-commit self-check.
        verify_mirrors(output_dir, &expected)?;
        let expected_reload = format!("{}\n", target.manifest.run_id);
        let actual_reload =
            fs::read_to_string(output_dir.join("data").join("catalog.reload")).unwrap_or_default();
        if actual_reload != expected_reload {
            bail!("catalog.reload self-check failed");
        }
        if pointer_changed || force_pointer {
            let pointer =
                load_pointer(output_dir)?.context("pointer missing after mirror transaction")?;
            if pointer.run_id != target.manifest.run_id
                || pointer.manifest_checksum != target.manifest.checksum
            {
                bail!("post-transaction pointer self-check failed");
            }
        }
        verify_generation(output_dir, &target.manifest.run_id)?;
        let _ = secrets;

        Ok(RollbackOutcome {
            run_id: target.manifest.run_id.clone(),
            previous_run_id: previous_run_id.clone(),
            mirrored_files,
            reload_marker: expected_reload.trim().to_string(),
            pointer_switched: pointer_changed,
        })
    })();

    let _ = fs::remove_dir_all(&staging_dir);
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let _ = restore_paths(output_dir, &backup);
            if let Some(bytes) = previous_pointer_bytes {
                let _ = write_file_atomic(&pointer_path(output_dir), &bytes);
            } else {
                let _ = fs::remove_file(pointer_path(output_dir));
            }
            Err(error.context(
                "mirror/rollback transaction failed; previous committed generation restored",
            ))
        }
    }
}

/// Installs top-level mirrors for `manifest` from already-expanded contents.
fn install_mirrors(
    output_dir: &Path,
    manifest: &GenerationManifest,
    expected: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    for (relative, content) in expected {
        let destination = output_dir.join(normalize_relative(relative)?);
        write_file_atomic(&destination, content)?;
    }
    remove_stale_family_dirs(output_dir, manifest)
}

fn remove_stale_family_dirs(output_dir: &Path, manifest: &GenerationManifest) -> Result<()> {
    for family in ["ipv4", "ipv6"] {
        let prefix = format!("{family}/");
        let present = manifest
            .mirror
            .iter()
            .any(|spec| spec.path.starts_with(&prefix));
        if !present {
            let dir = output_dir.join(family);
            if dir.exists() {
                fs::remove_dir_all(&dir).with_context(|| {
                    format!("failed to remove stale family mirror {}", dir.display())
                })?;
            }
        }
    }
    Ok(())
}

fn verify_mirrors(output_dir: &Path, expected: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    for (relative, content) in expected {
        let destination = output_dir.join(normalize_relative(relative)?);
        let actual = fs::read(&destination).with_context(|| {
            format!(
                "mirror {} is missing after transaction",
                destination.display()
            )
        })?;
        if &actual != content {
            bail!("mirror {} does not match the generation", relative);
        }
    }
    Ok(())
}

fn expected_mirror_files(
    target: &LoadedGeneration,
    secrets: &SecretStore,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut expected = BTreeMap::new();
    for spec in &target.manifest.mirror {
        let relative = normalize_relative(&spec.path)?;
        let bytes = fs::read(target.dir.join(&relative))
            .with_context(|| format!("generation file {} is missing", spec.path))?;
        let expanded = if spec.expand_secrets {
            let text = String::from_utf8(bytes)
                .with_context(|| format!("mirror file {} is not UTF-8", spec.path))?;
            secrets
                .expand_placeholders(&text)
                .with_context(|| format!("failed to expand secrets for {}", spec.path))?
                .into_bytes()
        } else {
            bytes
        };
        expected.insert(relative, expanded);
    }
    Ok(expected)
}

fn build_mirror_specs(
    artifacts: &GenerationArtifacts,
    files: &BTreeMap<String, FileChecksum>,
) -> Result<Vec<MirrorSpec>> {
    let mut paths: Vec<(String, bool)> = Vec::new();
    for (path, expand) in [
        (&artifacts.result_txt, true),
        (&artifacts.result_m3u, true),
        (&artifacts.hls_txt, false),
        (&artifacts.hls_m3u, false),
    ] {
        if let Some(path) = path {
            paths.push((path.clone(), expand));
        }
    }
    for path in &artifacts.family_files {
        let expand = path.ends_with("result.txt") || path.ends_with("result.m3u");
        paths.push((path.clone(), expand));
    }
    for (path, expand) in [
        (&artifacts.candidate_pool, false),
        (&artifacts.candidate_metadata, false),
    ] {
        if let Some(path) = path {
            paths.push((path.clone(), expand));
        }
    }
    let mut specs = Vec::with_capacity(paths.len());
    for (path, expand) in paths {
        if !files.contains_key(&path) {
            bail!("artifact {path} is not present in the generation draft");
        }
        specs.push(MirrorSpec {
            path,
            expand_secrets: expand,
        });
    }
    Ok(specs)
}

fn snapshot_paths(
    output_dir: &Path,
    paths: &BTreeSet<String>,
) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut snapshot = BTreeMap::new();
    for relative in paths {
        let Ok(relative_path) = normalize_relative(relative) else {
            continue;
        };
        let path = output_dir.join(relative_path);
        snapshot.insert(relative.clone(), fs::read(&path).ok());
    }
    snapshot
}

fn restore_paths(output_dir: &Path, snapshot: &BTreeMap<String, Option<Vec<u8>>>) -> Result<()> {
    for (relative, content) in snapshot {
        let Ok(relative_path) = normalize_relative(relative) else {
            continue;
        };
        let path = output_dir.join(relative_path);
        match content {
            Some(bytes) => write_file_atomic(&path, bytes)?,
            None => {
                if let Err(error) = fs::remove_file(&path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(error)
                            .with_context(|| format!("failed to remove {}", path.display()));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Reads and validates the secret store for a generation.
fn load_secrets_for_rollback(
    output_dir: &Path,
    target: &LoadedGeneration,
    runtime_dir: Option<&Path>,
) -> Result<SecretStore> {
    let override_path = runtime_dir.map(SecretStore::path);
    load_secrets_for_generation_with_override(output_dir, target, override_path.as_deref())
}

pub fn load_secrets_for_generation(
    output_dir: &Path,
    target: &LoadedGeneration,
) -> Result<SecretStore> {
    load_secrets_for_generation_with_override(output_dir, target, None)
}

/// Loads the secret store for a generation, optionally overriding the path
/// (for example `IPTV_RS_SECRET_STORE_PATH` or a read-only config mount).
pub fn load_secrets_for_generation_with_override(
    output_dir: &Path,
    target: &LoadedGeneration,
    override_path: Option<&Path>,
) -> Result<SecretStore> {
    let path = match override_path {
        Some(path) => path.to_path_buf(),
        None => {
            resolve_secret_store_path(output_dir, Some(&target.manifest.secret_store.path_hint))
        }
    };
    if !path.is_file() {
        bail!(
            "secret store {} is missing for generation {}",
            path.display(),
            target.manifest.run_id
        );
    }
    let store = SecretStore::load(&path)?;
    if store.checksum() != target.manifest.secret_store.checksum {
        // The shared secret store may have been advanced by a newer update;
        // only the referenced refs must still be present.
        warn!(
            run_id = %target.manifest.run_id,
            expected = %target.manifest.secret_store.checksum,
            actual = store.checksum(),
            "secret store revision advanced since generation was committed"
        );
    }
    Ok(store)
}

fn validate_generation_secret_refs(target: &LoadedGeneration, secrets: &SecretStore) -> Result<()> {
    let refs = generation_secret_refs(target)?;
    secrets.validate_refs(refs.iter().map(String::as_str))
}

/// Extracts all `secret_ref` values from a generation's candidate pool.
pub fn generation_secret_refs(target: &LoadedGeneration) -> Result<Vec<String>> {
    let Some(pool_path) = &target.manifest.artifacts.candidate_pool else {
        return Ok(Vec::new());
    };
    let bytes = fs::read(target.dir.join(pool_path))
        .with_context(|| format!("missing candidate pool {}", pool_path))?;
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid candidate pool {}", pool_path))?;
    let mut refs = Vec::new();
    collect_secret_refs(&value, &mut refs);
    refs.sort();
    refs.dedup();
    Ok(refs)
}

fn collect_secret_refs(value: &Value, refs: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(secret_ref)) = map.get("secret_ref") {
                refs.push(secret_ref.clone());
            }
            for item in map.values() {
                collect_secret_refs(item, refs);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_refs(item, refs);
            }
        }
        _ => {}
    }
}

/// Resolves where the restricted secret store lives.
///
/// Order: the generation's `path_hint`, `IPTV_RS_RUNTIME_DIR`, the sibling
/// `../runtime` directory (the production compose layout mounts `/output` and
/// `/runtime` side by side) and finally `<output>/runtime`.
pub fn resolve_secret_store_path(output_dir: &Path, hint: Option<&str>) -> PathBuf {
    let candidates = secret_store_candidates(output_dir, hint);
    for candidate in &candidates {
        if candidate.is_file() {
            return candidate.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| output_dir.join(SECRET_STORE_FILENAME))
}

fn secret_store_candidates(output_dir: &Path, hint: Option<&str>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(hint) = hint.filter(|hint| !hint.trim().is_empty()) {
        let candidate = normalize_path(&output_dir.join(hint));
        candidates.push(candidate);
    }
    if let Ok(path) = std::env::var("IPTV_RS_SECRET_STORE_PATH") {
        let path = path.trim();
        if !path.is_empty() {
            candidates.push(PathBuf::from(path));
        }
    }
    if let Ok(runtime) = std::env::var("IPTV_RS_RUNTIME_DIR") {
        let runtime = runtime.trim();
        if !runtime.is_empty() {
            candidates.push(SecretStore::path(Path::new(runtime)));
        }
    }
    if let Some(parent) = output_dir.parent() {
        candidates.push(SecretStore::path(&parent.join("runtime")));
    }
    candidates.push(SecretStore::path(&output_dir.join("runtime")));
    candidates.push(output_dir.join(SECRET_STORE_FILENAME));
    let mut deduped = Vec::new();
    for candidate in candidates {
        if !deduped.contains(&candidate) {
            deduped.push(candidate);
        }
    }
    deduped
}

/// Computes a lexical relative path from `from_dir` to `to`.
pub fn relative_path(from_dir: &Path, to: &Path) -> String {
    let from: Vec<Component<'_>> = from_dir.components().collect();
    let target: Vec<Component<'_>> = to.components().collect();
    if from.first().map(std::mem::discriminant) != target.first().map(std::mem::discriminant) {
        return to.to_string_lossy().to_string();
    }
    let mut common = 0usize;
    while common < from.len() && common < target.len() && from[common] == target[common] {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for component in &from[common..] {
        if matches!(component, Component::Normal(_)) {
            parts.push("..".to_string());
        }
    }
    for component in &target[common..] {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            other => parts.push(other.as_os_str().to_string_lossy().to_string()),
        }
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn read_pointer_lenient(output_dir: &Path) -> Option<GenerationPointer> {
    match load_pointer(output_dir) {
        Ok(pointer) => pointer,
        Err(error) => {
            warn!(error = %format!("{error:#}"), "ignoring invalid generation pointer");
            None
        }
    }
}

fn write_pointer_atomic(output_dir: &Path, pointer: &GenerationPointer) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(pointer)?;
    write_file_atomic(&pointer_path(output_dir), &bytes)
}

fn write_reload_marker_sync(output_dir: &Path, run_id: &str) -> Result<()> {
    let path = output_dir.join("data").join("catalog.reload");
    write_file_atomic(&path, format!("{run_id}\n").as_bytes())
}

fn next_sequence(generations_dir: &Path) -> u64 {
    let mut max = 0u64;
    if let Ok(entries) = fs::read_dir(generations_dir) {
        for entry in entries.flatten() {
            if let Some(run_id) = entry.file_name().to_str() {
                if let Ok(manifest) = read_manifest(&entry.path().join(MANIFEST_FILE)) {
                    if manifest.run_id == run_id {
                        max = max.max(manifest.sequence);
                    }
                }
            }
        }
    }
    max + 1
}

fn list_generations(output_dir: &Path) -> Vec<(String, u64, String)> {
    let generations_dir = output_dir.join(GENERATIONS_DIR);
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(&generations_dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if !entry.path().is_dir() {
            continue;
        }
        if let Ok(manifest) = read_manifest(&entry.path().join(MANIFEST_FILE)) {
            if manifest.run_id == name && manifest.verify_checksum() {
                result.push((name, manifest.sequence, manifest.checksum));
            }
        }
    }
    result
}

fn read_manifest(path: &Path) -> Result<GenerationManifest> {
    let bytes = fs::read(path)?;
    let manifest: GenerationManifest = serde_json::from_slice(&bytes)?;
    Ok(manifest)
}

fn prune_generations(
    generations_dir: &Path,
    current_run_id: &str,
    previous_run_id: Option<&str>,
    retain: usize,
) -> Vec<String> {
    let mut generations: Vec<(String, u64)> = Vec::new();
    let Ok(entries) = fs::read_dir(generations_dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if name.starts_with('.') || !entry.path().is_dir() {
            continue;
        }
        if let Ok(manifest) = read_manifest(&entry.path().join(MANIFEST_FILE)) {
            if manifest.run_id == name {
                generations.push((name, manifest.sequence));
            }
        }
    }
    generations.sort_by_key(|generation| Reverse(generation.1));
    let keep_count = retain.max(2);
    let mut kept: BTreeSet<String> = generations
        .iter()
        .take(keep_count)
        .map(|(name, _)| name.clone())
        .collect();
    kept.insert(current_run_id.to_string());
    if let Some(previous) = previous_run_id {
        kept.insert(previous.to_string());
    }
    let mut pruned = Vec::new();
    for (name, _) in generations {
        if kept.contains(&name) {
            continue;
        }
        if fs::remove_dir_all(generations_dir.join(&name)).is_ok() {
            pruned.push(name);
        }
    }
    pruned
}

fn validate_run_id(run_id: &str) -> Result<()> {
    if run_id.is_empty() || run_id.starts_with('.') || run_id.contains("..") {
        bail!("invalid generation run_id {run_id:?}");
    }
    if !run_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        bail!("invalid generation run_id {run_id:?}");
    }
    Ok(())
}

fn normalize_relative(path: &str) -> Result<String> {
    let path = safe_relative(path)?;
    Ok(path.to_string_lossy().replace('\\', "/"))
}

fn safe_relative(path: &str) -> Result<&Path> {
    let path = Path::new(path);
    if path.is_absolute() {
        bail!("generation file path {path:?} must be relative");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => bail!("generation file path {path:?} escapes the generation directory"),
        }
    }
    Ok(path)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    result
}

fn write_file_sync(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file =
        File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to fsync {}", path.display()))?;
    Ok(())
}

/// Writes `bytes` to `path` through a sibling temp file plus atomic rename and
/// fsyncs both the file and its parent directory.
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("cannot determine parent of {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = parent.join(format!(".{name}.tmp-{}-{}", std::process::id(), nanos()));
    if let Err(error) = write_file_sync(&temp, bytes) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error)
            .with_context(|| format!("failed to atomically replace {}", path.display()));
    }
    fsync_dir(parent);
    Ok(())
}

fn fsync_dir(path: &Path) {
    if let Ok(handle) = File::open(path) {
        let _ = handle.sync_all();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

pub(crate) struct OutputLock {
    file: File,
}

impl OutputLock {
    fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to open lock {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("failed to acquire output lock");
            }
        }
        Ok(Self { file })
    }
}

impl Drop for OutputLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// Cross-process operation lock shared by `write_outputs` (update),
/// `rollback_to_generation*` and `repair_mirrors*`.
///
/// It serializes the whole read-modify-write window so a concurrent update
/// can never commit after a rollback and overwrite its pointer. Lock order is
/// always `.update.lock` (operation-level) before `.commit.lock`
/// (short commit/mirror transaction). `commit_generation` itself only takes
/// `.commit.lock` because its callers (`write_outputs`) already hold
/// `.update.lock`; callers must never acquire `.commit.lock` first and then
/// try to take `.update.lock`.
pub(crate) fn acquire_update_lock(output_dir: &Path) -> Result<OutputLock> {
    OutputLock::acquire(&output_dir.join(".update.lock"))
}

/// Reads the content of a file inside a generation, if present.
pub fn read_generation_file(dir: &Path, relative: &str) -> Result<Option<Vec<u8>>> {
    let relative = safe_relative(relative)?;
    let path = dir.join(relative);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Reads a required file from a generation.
pub fn read_required_generation_file(dir: &Path, relative: &str) -> Result<Vec<u8>> {
    read_generation_file(dir, relative)?
        .with_context(|| format!("generation file {relative} is missing"))
}

/// Reads all bytes from a file handle (helper used by tests).
pub fn read_all(mut reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer)?;
    Ok(buffer)
}
