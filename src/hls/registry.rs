//! Channel registry: maps legacy result ids to one actor per channel and owns
//! the shared producer budget, segment index and catalog reload state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::catalog::Catalog;
use crate::config::Settings;
use crate::domain::channel::{ChannelDefinition, ChannelKey};
use crate::generation::{self, LoadedGeneration};
use crate::hls::channel_actor::{ChannelHandle, ChannelSnapshot, spawn_channel_actor};
use crate::hls::producer::{NormalizePipeline, ProducerConfig, detect_normalize_pipeline};
use crate::hls::segment_store::{SegmentEntry, SegmentStore, segment_name};

/// One resolved channel handle plus ambiguity metadata.
#[derive(Clone)]
pub struct ResolvedChannel {
    pub handle: Arc<ChannelHandle>,
    pub channel_key: ChannelKey,
    pub canonical_channel_id: Option<String>,
    pub ambiguous: bool,
    /// True when `ambiguous_legacy_policy=reject` refused the legacy id.
    pub rejected: bool,
    pub affected_channel_ids: Vec<String>,
}

#[derive(Clone)]
struct RetainedActor {
    key: ChannelKey,
    actor_id: String,
    identifiers: Vec<String>,
    handle: Arc<ChannelHandle>,
}

struct RuntimeCatalog {
    catalog: Arc<Catalog>,
    /// Display/catalog key -> actor. Re-keyed when a channel is renamed or
    /// recategorized; the underlying actor and its sequence state are keyed by
    /// the immutable actor id.
    channels: HashMap<ChannelKey, Arc<ChannelHandle>>,
    channel_order: Vec<ChannelKey>,
    /// Display key -> immutable actor id (canonical channel_id when known).
    actor_ids: HashMap<ChannelKey, String>,
    /// Immutable actor id -> handle (used for segment/state lookups and
    /// actor reuse across catalog key changes).
    actors: HashMap<String, Arc<ChannelHandle>>,
    /// Handles kept alive after their channel was removed while playing.
    retained: Vec<RetainedActor>,
}

/// Cache for the generation pointer target so compatibility routes do not
/// re-verify every generation file on each request.
#[derive(Default)]
struct GenerationCache {
    initialized: bool,
    pointer_bytes: Option<Vec<u8>>,
    loaded: Option<Arc<LoadedGeneration>>,
}

/// Error returned while resolving a compatibility artifact for a request.
#[derive(Debug)]
pub enum CompatArtifactError {
    /// The pointer points at a generation that does not contain this file.
    NotInGeneration,
    /// The committed generation is invalid, unreadable or cannot expand secrets.
    Failed(String),
}

struct RegistryInner {
    settings: Arc<Settings>,
    runtime: RwLock<RuntimeCatalog>,
    producer_config: ProducerConfig,
    runtime_dir: PathBuf,
    segments: SegmentStore,
    budget: Arc<Semaphore>,
    reload_lock: tokio::sync::Mutex<()>,
    last_reload_marker: Mutex<Option<String>>,
    generation_cache: Mutex<GenerationCache>,
    profile_name: &'static str,
    encoder_name: &'static str,
}

/// Cheaply cloneable relay registry.
#[derive(Clone)]
pub struct Registry {
    inner: Arc<RegistryInner>,
}

/// RAII guard for actors spawned during one catalog swap. If the swap fails
/// part-way through, every newly created actor is shut down (releasing its
/// sequence-state flock) instead of being left running and unreachable. The
/// synchronous `Drop` abort is a last-resort fallback if cleanup cannot run.
struct SpawnedActorGuard {
    handles: Vec<Arc<ChannelHandle>>,
    armed: bool,
}

impl SpawnedActorGuard {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
            armed: true,
        }
    }

    fn push(&mut self, handle: Arc<ChannelHandle>) {
        if self.armed {
            self.handles.push(handle);
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.handles.clear();
    }

    async fn cleanup(&mut self) {
        let handles = std::mem::take(&mut self.handles);
        for handle in handles {
            handle.shutdown().await;
        }
        self.armed = false;
    }
}

impl Drop for SpawnedActorGuard {
    fn drop(&mut self) {
        if self.armed {
            for handle in self.handles.drain(..) {
                handle.abort();
            }
        }
    }
}

impl Registry {
    /// Builds all channel actors and the global producer budget.
    pub async fn new(settings: Settings, catalog: Catalog) -> Result<Self> {
        let settings = Arc::new(settings);
        let runtime_dir = settings.effective_runtime_dir();
        let hls_root = runtime_dir.join("hls");
        tokio::fs::create_dir_all(&hls_root).await?;

        let mut producer_config = ProducerConfig::from_settings(&settings, runtime_dir.clone());
        producer_config.normalize_pipeline = detect_normalize_pipeline(&settings).await;
        let (profile_name, encoder_name) = match settings.transcode_mode {
            crate::config::TranscodeMode::Copy => ("copy", "copy"),
            crate::config::TranscodeMode::Auto => ("auto", "auto"),
            crate::config::TranscodeMode::Normalize => (
                "normalize",
                producer_config.normalize_pipeline.ffmpeg_name(),
            ),
        };

        let budget = Arc::new(Semaphore::new(settings.max_streams));
        let segments = SegmentStore::new();
        let runtime = build_runtime(
            settings.clone(),
            catalog,
            &producer_config,
            budget.clone(),
            segments.clone(),
        )
        .await?;
        let last_marker = read_reload_marker(&settings.output_dir).await;

        let inner = RegistryInner {
            settings,
            runtime: RwLock::new(runtime),
            producer_config,
            runtime_dir,
            segments,
            budget,
            reload_lock: tokio::sync::Mutex::new(()),
            last_reload_marker: Mutex::new(last_marker),
            generation_cache: Mutex::new(GenerationCache::default()),
            profile_name,
            encoder_name,
        };
        let registry = Self {
            inner: Arc::new(inner),
        };
        info!(
            channels = registry.catalog().channels().len(),
            candidates = registry.catalog().candidate_count(),
            max_streams = registry.settings().max_streams,
            runtime_dir = %registry.inner.runtime_dir.display(),
            "channel registry initialized"
        );
        Ok(registry)
    }

    /// Resolves a canonical `channel_id`, a unique legacy candidate id, a
    /// legacy channel key or a recorded alias to its actor.
    ///
    /// Ambiguous legacy ids follow the catalog's `ambiguous_legacy_policy`:
    /// `first` keeps the historical mapping (flagged in
    /// [`Registry::resolve_detailed`]); `reject` returns `None`.
    pub fn resolve(&self, identifier: &str) -> Option<Arc<ChannelHandle>> {
        self.resolve_detailed(identifier)
            .filter(|resolved| !resolved.rejected)
            .map(|resolved| resolved.handle)
    }

    /// Resolves an identifier and returns ambiguity/canonical metadata along
    /// with the actor handle.
    pub fn resolve_detailed(&self, identifier: &str) -> Option<ResolvedChannel> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(resolution) = runtime.catalog.resolve_channel(identifier) {
            let handle = runtime
                .channels
                .get(&resolution.channel_key)
                .cloned()
                .or_else(|| {
                    runtime
                        .retained
                        .iter()
                        .find(|retained| retained.key == resolution.channel_key)
                        .map(|retained| retained.handle.clone())
                });
            if let Some(handle) = handle {
                if resolution.rejected {
                    warn!(
                        identifier = %identifier,
                        canonical_channel_id = ?resolution.canonical_channel_id,
                        affected_channel_ids = ?resolution.affected_channel_ids,
                        "ambiguous legacy identifier rejected by ambiguous_legacy_policy=reject"
                    );
                } else if resolution.ambiguous {
                    warn!(
                        identifier = %identifier,
                        canonical_channel_id = ?resolution.canonical_channel_id,
                        affected_channel_ids = ?resolution.affected_channel_ids,
                        "ambiguous legacy identifier resolved with first mapping (ambiguous_legacy_policy=first)"
                    );
                }
                return Some(ResolvedChannel {
                    handle,
                    channel_key: resolution.channel_key,
                    canonical_channel_id: resolution.canonical_channel_id,
                    ambiguous: resolution.ambiguous,
                    rejected: resolution.rejected,
                    affected_channel_ids: resolution.affected_channel_ids,
                });
            }
        }
        if let Some(retained) = runtime.retained.iter().find(|retained| {
            (retained.identifiers.iter().any(|id| id == identifier)
                || retained.key.as_str() == identifier
                || retained.actor_id == identifier)
                && retained_handle_is_reachable(&retained.handle)
        }) {
            return Some(ResolvedChannel {
                handle: retained.handle.clone(),
                channel_key: retained.key.clone(),
                canonical_channel_id: None,
                ambiguous: false,
                rejected: false,
                affected_channel_ids: Vec::new(),
            });
        }
        None
    }

    /// Returns a channel actor by canonical/display key, immutable actor id
    /// (segment key), or retained actor key.
    pub fn channel(&self, key: &ChannelKey) -> Option<Arc<ChannelHandle>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime
            .channels
            .get(key)
            .cloned()
            .or_else(|| runtime.actors.get(key.as_str()).cloned())
            .or_else(|| {
                runtime
                    .retained
                    .iter()
                    .find(|retained| &retained.key == key || retained.actor_id == key.as_str())
                    .map(|retained| retained.handle.clone())
            })
    }

    /// Looks up a published segment by its public filename stem.
    pub fn segment(&self, name: &str) -> Option<SegmentEntry> {
        self.inner.segments.get(name)
    }

    /// Returns the latest published segment for a channel, if any.
    pub fn latest_published_segment(&self, handle: &ChannelHandle) -> Option<SegmentEntry> {
        let snapshot = handle.snapshot();
        let sequence = snapshot.latest_published_segment?;
        self.inner
            .segments
            .get(&segment_name(&handle.actor_key(), sequence))
    }

    /// Returns runtime snapshots in catalog order (plus channels that were
    /// removed from the catalog while still playing).
    pub fn snapshots(&self) -> Vec<Arc<ChannelSnapshot>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshots: Vec<Arc<ChannelSnapshot>> = runtime
            .channel_order
            .iter()
            .filter_map(|key| runtime.channels.get(key).map(|handle| handle.snapshot()))
            .collect();
        for retained in &runtime.retained {
            if !snapshots
                .iter()
                .any(|snapshot| snapshot.key == retained.key.as_str())
            {
                snapshots.push(retained.handle.snapshot());
            }
        }
        snapshots
    }

    /// Returns the shared settings.
    pub fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    /// Returns the currently loaded catalog.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .catalog
            .clone()
    }

    /// Returns the resolved runtime directory.
    pub fn runtime_dir(&self) -> &std::path::Path {
        &self.inner.runtime_dir
    }

    /// Returns the committed generation that `output/current.json` currently
    /// points to, verifying its manifest/checksums (cached per pointer
    /// content). Returns `Ok(None)` when no pointer exists (legacy mirror
    /// deployments).
    pub fn current_generation(&self) -> Result<Option<Arc<LoadedGeneration>>> {
        let pointer_path = generation::pointer_path(&self.inner.settings.output_dir);
        let pointer_bytes = match std::fs::read(&pointer_path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "failed to read generation pointer {}",
                        pointer_path.display()
                    )
                });
            }
        };
        {
            let cache = self
                .inner
                .generation_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.initialized && cache.pointer_bytes == pointer_bytes {
                return Ok(cache.loaded.clone());
            }
        }
        let loaded = if pointer_bytes.is_some() {
            generation::try_load_current(&self.inner.settings.output_dir)?.map(Arc::new)
        } else {
            None
        };
        {
            let mut cache = self
                .inner
                .generation_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.initialized = true;
            cache.pointer_bytes = pointer_bytes;
            cache.loaded = loaded.clone();
        }
        Ok(loaded)
    }

    /// Drops the cached generation view so the next access re-verifies the
    /// committed generation (and falls back to the previous committed
    /// generation or fails closed when it is corrupt).
    fn invalidate_generation_cache(&self) {
        let mut cache = self
            .inner
            .generation_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.initialized = false;
        cache.pointer_bytes = None;
        cache.loaded = None;
    }

    /// Returns true when `relative` is available as a compatibility artifact.
    ///
    /// With a committed generation only the files listed in its manifest are
    /// considered authoritative; without a pointer (legacy fixtures) the
    /// top-level mirror file is checked.
    pub fn has_compat_artifact(&self, relative: &str) -> bool {
        let relative = relative.trim_start_matches('/');
        match self.current_generation() {
            Ok(Some(loaded)) => loaded
                .manifest
                .mirror
                .iter()
                .any(|spec| spec.path == relative),
            Ok(None) => self.inner.settings.output_dir.join(relative).is_file(),
            Err(_) => false,
        }
    }

    /// Reads a compatibility artifact from the committed generation (expanding
    /// `{{secret:...}}` placeholders in memory when the manifest marks the
    /// file as secret-bearing) or, only when no generation pointer exists,
    /// from the legacy top-level mirror.
    ///
    /// The cached generation view is verified against the manifest checksum
    /// for every served file. A corrupt or missing file invalidates the cache
    /// and re-resolves `current.json` (falling back to the previous committed
    /// generation); if no valid generation remains the read fails closed
    /// instead of serving corrupt bytes.
    pub fn read_compat_artifact(
        &self,
        relative: &str,
    ) -> Result<Option<Vec<u8>>, CompatArtifactError> {
        let relative = relative.trim_start_matches('/');
        for attempt in 0..2 {
            let loaded = match self.current_generation() {
                Ok(loaded) => loaded,
                Err(error) => return Err(CompatArtifactError::Failed(format!("{error:#}"))),
            };
            let Some(loaded) = loaded else {
                let path = self.inner.settings.output_dir.join(relative);
                return match std::fs::read(&path) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(CompatArtifactError::Failed(format!(
                        "cannot read {relative}: {error}"
                    ))),
                };
            };
            let Some(spec) = loaded
                .manifest
                .mirror
                .iter()
                .find(|spec| spec.path == relative)
            else {
                return Err(CompatArtifactError::NotInGeneration);
            };
            let path = loaded.dir.join(relative);
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    if attempt == 0 {
                        warn!(
                            run_id = %loaded.manifest.run_id,
                            file = relative,
                            %error,
                            "generation file is unreadable; re-validating committed generation"
                        );
                        self.invalidate_generation_cache();
                        continue;
                    }
                    return Err(CompatArtifactError::Failed(format!(
                        "generation {} is missing {relative}: {error}",
                        loaded.manifest.run_id
                    )));
                }
            };
            if !generation::verify_file_bytes(&loaded, relative, &bytes) {
                if attempt == 0 {
                    warn!(
                        run_id = %loaded.manifest.run_id,
                        file = relative,
                        "generation file failed checksum validation; falling back to previous committed generation"
                    );
                    self.invalidate_generation_cache();
                    continue;
                }
                return Err(CompatArtifactError::Failed(format!(
                    "generation file {relative} failed checksum validation"
                )));
            }
            if !spec.expand_secrets {
                return Ok(Some(bytes));
            }
            let text = String::from_utf8(bytes).map_err(|_| {
                CompatArtifactError::Failed(format!("{relative} is not valid UTF-8"))
            })?;
            let secret_override = self.inner.settings.secret_store_path.as_deref();
            let secrets = generation::load_secrets_for_generation_with_override(
                &self.inner.settings.output_dir,
                &loaded,
                secret_override,
            )
            .map_err(|error| CompatArtifactError::Failed(format!("{error:#}")))?;
            let expanded = secrets.expand_placeholders(&text).map_err(|error| {
                CompatArtifactError::Failed(format!("failed to expand {relative}: {error:#}"))
            })?;
            return Ok(Some(expanded.into_bytes()));
        }
        Err(CompatArtifactError::Failed(format!(
            "generation artifact {relative} could not be verified"
        )))
    }

    /// Returns the active output profile name (`copy` or `normalize`).
    pub fn profile_name(&self) -> &'static str {
        self.inner.profile_name
    }

    /// Returns the active video encoder name (`copy`, `auto`, `h264_qsv`, or `libx264`).
    pub fn encoder_name(&self) -> &'static str {
        self.inner.encoder_name
    }

    /// Returns the normalize pipeline selected during startup smoke tests.
    pub fn normalize_pipeline(&self) -> NormalizePipeline {
        self.inner.producer_config.normalize_pipeline
    }

    /// Returns the current producer-budget usage.
    pub fn capacity(&self) -> (usize, usize) {
        let used = self
            .inner
            .settings
            .max_streams
            .saturating_sub(self.inner.budget.available_permits());
        (used, self.inner.settings.max_streams)
    }

    /// Returns all live actor handles (including draining removed channels).
    pub fn channel_handles(&self) -> Vec<Arc<ChannelHandle>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut handles: Vec<Arc<ChannelHandle>> = runtime
            .channel_order
            .iter()
            .filter_map(|key| runtime.channels.get(key).cloned())
            .collect();
        handles.extend(
            runtime
                .retained
                .iter()
                .map(|retained| retained.handle.clone()),
        );
        handles
    }

    /// Reloads the catalog when the update marker changed or when the
    /// committed generation pointer no longer matches the loaded catalog.
    ///
    /// The marker is written atomically at the end of `iptv-rs update`; using
    /// its run-id content rather than mtime avoids coarse filesystem timestamp
    /// resolution and keeps the check safe for same-second updates. Comparing
    /// the pointer target with the catalog also closes the rollback
    /// marker/pointer race where a reader consumed the new marker before the
    /// pointer switch.
    pub async fn reload_if_changed(&self) -> Result<bool> {
        if !self.reload_needed().await? {
            return Ok(false);
        }
        let _guard = self.inner.reload_lock.lock().await;
        if !self.reload_needed().await? {
            return Ok(false);
        }
        let marker = read_reload_marker(&self.inner.settings.output_dir).await;
        self.swap_catalog().await?;
        self.set_marker(marker);
        Ok(true)
    }

    async fn reload_needed(&self) -> Result<bool> {
        let marker = read_reload_marker(&self.inner.settings.output_dir).await;
        if marker
            .as_deref()
            .is_some_and(|marker| !self.marker_matches(marker))
        {
            return Ok(true);
        }
        self.generation_differs_from_catalog()
    }

    fn generation_differs_from_catalog(&self) -> Result<bool> {
        if self.inner.settings.candidates_file.is_some() {
            return Ok(false);
        }
        match self.current_generation()? {
            Some(loaded) => match self.catalog().loaded_generation() {
                Some(info) => Ok(info.run_id != loaded.manifest.run_id
                    || info.manifest_checksum != loaded.manifest.checksum),
                None => Ok(true),
            },
            None => Ok(self.catalog().loaded_generation().is_some()),
        }
    }

    /// Unconditionally reloads the catalog from the configured output files.
    pub async fn reload_now(&self) -> Result<bool> {
        let _guard = self.inner.reload_lock.lock().await;
        let marker = read_reload_marker(&self.inner.settings.output_dir).await;
        let changed = self.swap_catalog().await?;
        self.set_marker(marker);
        Ok(changed)
    }

    async fn swap_catalog(&self) -> Result<bool> {
        let catalog = Catalog::load_with_options(
            &self.inner.settings.output_dir,
            self.inner.settings.candidates_file.as_deref(),
            self.inner.settings.catalog_load_options(),
        )?;

        // Snapshot the old runtime without holding the write lock across
        // awaits while updating or spawning actors.
        let (old_catalog, old_channels, old_actor_ids, old_actors, old_retained) = {
            let runtime = self
                .inner
                .runtime
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                runtime.catalog.clone(),
                runtime.channels.clone(),
                runtime.actor_ids.clone(),
                runtime.actors.clone(),
                runtime.retained.clone(),
            )
        };

        let mut channels: HashMap<ChannelKey, Arc<ChannelHandle>> =
            HashMap::with_capacity(catalog.channels().len());
        let mut channel_order: Vec<ChannelKey> = Vec::with_capacity(catalog.channels().len());
        let mut actor_ids: HashMap<ChannelKey, String> =
            HashMap::with_capacity(catalog.channels().len());
        let mut actors: HashMap<String, Arc<ChannelHandle>> =
            HashMap::with_capacity(catalog.channels().len());
        let mut retained: Vec<RetainedActor> = Vec::new();
        let mut to_shutdown: Vec<Arc<ChannelHandle>> = Vec::new();
        let mut reused: Vec<Arc<ChannelHandle>> = Vec::new();
        let mut hot_updated = 0usize;
        let mut spawned = 0usize;
        let mut spawn_guard = SpawnedActorGuard::new();

        let spawn_result: Result<()> = async {
            for channel in catalog.channels() {
                let key = channel.key.clone();
                let actor_id = actor_id_for(&catalog, &key);
                channel_order.push(key.clone());
                let old_same_key = old_channels.get(&key).cloned();
                let old_actor_id_same_key = old_actor_ids.get(&key).cloned();
                // Match by immutable actor id first so a rename/recategorization
                // keeps the same actor and sequence state; fall back to legacy key
                // matching for channels without a canonical channel_id.
                let existing = old_actors
                    .get(&actor_id)
                    .cloned()
                    .or_else(|| old_same_key.clone())
                    .or_else(|| {
                        old_retained
                            .iter()
                            .find(|retained| retained.actor_id == actor_id || retained.key == key)
                            .map(|retained| retained.handle.clone())
                    });
                if let Some(handle) = existing {
                    let identity_matches = old_actors
                        .get(&actor_id)
                        .is_some_and(|old| Arc::ptr_eq(old, &handle))
                        || old_actor_id_same_key.as_deref() == Some(actor_id.as_str());
                    let unchanged = identity_matches
                        && old_same_key
                            .as_ref()
                            .is_some_and(|old| Arc::ptr_eq(old, &handle))
                        && old_catalog
                            .channel(&key)
                            .is_some_and(|old| same_channel_definition(old, channel));
                    if unchanged {
                        reused.push(handle.clone());
                        channels.insert(key.clone(), handle.clone());
                        actor_ids.insert(key, actor_id.clone());
                        actors.insert(actor_id, handle);
                        continue;
                    }
                    // Hot update: apply the new candidate pool/key in place
                    // without cancelling a running producer or resetting
                    // sequence/grace/recovery state.
                    if handle.update_channel(channel.clone()).await {
                        hot_updated += 1;
                        reused.push(handle.clone());
                        channels.insert(key.clone(), handle.clone());
                        actor_ids.insert(key, actor_id.clone());
                        actors.insert(actor_id, handle);
                        continue;
                    }
                    to_shutdown.push(handle);
                }
                if let Some(previous) = old_same_key
                    && !to_shutdown
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, &previous))
                {
                    to_shutdown.push(previous);
                }
                let handle = spawn_channel_actor(
                    channel.clone(),
                    actor_id.clone(),
                    self.inner.settings.clone(),
                    self.inner.producer_config.clone(),
                    self.inner.budget.clone(),
                    self.inner.segments.clone(),
                )
                .await?;
                spawn_guard.push(handle.clone());
                spawned += 1;
                reused.push(handle.clone());
                channels.insert(key.clone(), handle.clone());
                actor_ids.insert(key, actor_id.clone());
                actors.insert(actor_id, handle);
            }
            Ok(())
        }
        .await;
        if let Err(error) = spawn_result {
            // Deterministically shut down every actor spawned before the
            // failure so no unreferenced actor keeps its sequence lock alive.
            spawn_guard.cleanup().await;
            return Err(error);
        }
        spawn_guard.disarm();

        let was_reused =
            |handle: &Arc<ChannelHandle>| reused.iter().any(|used| Arc::ptr_eq(used, handle));

        // Channels removed from the catalog: keep playing actors reachable
        // until they go idle, then shut them down on a later reload. Actors
        // that were re-keyed by a rename are in `reused` and are not removed.
        for (key, handle) in &old_channels {
            if channels.contains_key(key) || was_reused(handle) {
                continue;
            }
            let actor_id = old_actor_ids
                .get(key)
                .cloned()
                .unwrap_or_else(|| actor_id_for(&old_catalog, key));
            if retained_handle_is_reachable(handle) {
                retained.push(RetainedActor {
                    key: key.clone(),
                    actor_id,
                    identifiers: retained_identifiers(&old_catalog, key),
                    handle: handle.clone(),
                });
            } else {
                to_shutdown.push(handle.clone());
            }
        }
        for old in old_retained {
            if channels.contains_key(&old.key)
                || was_reused(&old.handle)
                || retained
                    .iter()
                    .any(|entry| Arc::ptr_eq(&entry.handle, &old.handle))
            {
                continue;
            }
            if retained_handle_is_reachable(&old.handle) {
                retained.push(old);
            } else {
                to_shutdown.push(old.handle);
            }
        }

        let replacement = RuntimeCatalog {
            catalog: Arc::new(catalog),
            channels,
            channel_order,
            actor_ids,
            actors,
            retained,
        };
        let old = {
            let mut runtime = self
                .inner
                .runtime
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *runtime, replacement)
        };
        // Any generation file may have changed underneath the pointer; force
        // compatibility reads to re-verify against the new committed state.
        self.invalidate_generation_cache();
        let current = self.catalog();
        let changed = old.catalog.channels().len() != current.channels().len()
            || old
                .catalog
                .channels()
                .iter()
                .zip(current.channels())
                .any(|(left, right)| !same_channel_definition(left, right));
        for handle in to_shutdown {
            tokio::spawn(async move {
                handle.shutdown().await;
            });
        }
        info!(
            channels = current.channels().len(),
            candidates = current.candidate_count(),
            retained = old.retained.len(),
            hot_updated,
            spawned,
            changed,
            "channel catalog reloaded"
        );
        Ok(changed)
    }

    fn marker_matches(&self, marker: &str) -> bool {
        self.inner
            .last_reload_marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(marker)
    }

    fn set_marker(&self, marker: Option<String>) {
        *self
            .inner
            .last_reload_marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = marker;
    }

    /// Stops every actor and removes runtime segment files.
    pub async fn shutdown_all(&self) {
        let handles = self.channel_handles();
        let mut tasks = Vec::with_capacity(handles.len());
        for handle in handles {
            tasks.push(tokio::spawn(async move {
                handle.shutdown().await;
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
        let _ = tokio::fs::remove_dir_all(self.inner.runtime_dir.join("hls")).await;
    }
}

async fn build_runtime(
    settings: Arc<Settings>,
    catalog: Catalog,
    producer_config: &ProducerConfig,
    budget: Arc<Semaphore>,
    segments: SegmentStore,
) -> Result<RuntimeCatalog> {
    let catalog = Arc::new(catalog);
    let mut channels = HashMap::with_capacity(catalog.channels().len());
    let mut channel_order = Vec::with_capacity(catalog.channels().len());
    let mut actor_ids = HashMap::with_capacity(catalog.channels().len());
    let mut actors = HashMap::with_capacity(catalog.channels().len());
    for channel in catalog.channels() {
        let key = channel.key.clone();
        let actor_id = actor_id_for(&catalog, &key);
        let handle = spawn_channel_actor(
            channel.clone(),
            actor_id.clone(),
            settings.clone(),
            producer_config.clone(),
            budget.clone(),
            segments.clone(),
        )
        .await?;
        channel_order.push(key.clone());
        channels.insert(key.clone(), handle.clone());
        actor_ids.insert(key, actor_id.clone());
        actors.insert(actor_id, handle);
    }
    Ok(RuntimeCatalog {
        catalog,
        channels,
        channel_order,
        actor_ids,
        actors,
        retained: Vec::new(),
    })
}

/// Immutable actor identity for a catalog channel: the canonical channel_id
/// when the identity registry/generation provides one, otherwise the legacy
/// channel key (pre-identity deployments and in-memory fixtures).
fn actor_id_for(catalog: &Catalog, key: &ChannelKey) -> String {
    catalog
        .channel_id_for_key(key)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| key.as_str().to_string())
}

/// True while a retained (removed-from-catalog) actor may still serve an
/// in-flight viewer: either it owns a producer slot or it still exposes the
/// grace playlist. Once it is idle it should no longer be routed.
fn retained_handle_is_reachable(handle: &ChannelHandle) -> bool {
    let snapshot = handle.snapshot();
    snapshot.state.is_capacity_user() || snapshot.playlist_body.is_some()
}

fn same_channel_definition(left: &ChannelDefinition, right: &ChannelDefinition) -> bool {
    left.key == right.key
        && left.name == right.name
        && left.category == right.category
        && left.candidates.len() == right.candidates.len()
        && left
            .candidates
            .iter()
            .zip(&right.candidates)
            .all(|(left, right)| {
                left.id == right.id
                    && left.url == right.url
                    && left.headers == right.headers
                    && left.origin == right.origin
                    && left.metadata == right.metadata
            })
}

fn retained_identifiers(catalog: &Catalog, key: &ChannelKey) -> Vec<String> {
    let mut identifiers = vec![key.as_str().to_string()];
    if let Some(channel_id) = catalog.channel_id_for_key(key) {
        identifiers.push(channel_id.to_string());
    }
    if let Some(channel) = catalog.channel(key) {
        for candidate in &channel.candidates {
            if !identifiers.contains(&candidate.id) {
                identifiers.push(candidate.id.clone());
            }
        }
    }
    identifiers
}

async fn read_reload_marker(output_dir: &Path) -> Option<String> {
    let path = output_dir.join("data").join("catalog.reload");
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            let marker = content.trim();
            (!marker.is_empty()).then(|| marker.to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            warn!(path = %path.display(), %error, "failed to read catalog reload marker");
            None
        }
    }
}
