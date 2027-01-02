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

struct RetainedActor {
    key: ChannelKey,
    identifiers: Vec<String>,
    handle: Arc<ChannelHandle>,
}

struct RuntimeCatalog {
    catalog: Arc<Catalog>,
    channels: HashMap<ChannelKey, Arc<ChannelHandle>>,
    channel_order: Vec<ChannelKey>,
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
            retained.identifiers.iter().any(|id| id == identifier)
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

    /// Returns a channel actor by canonical key.
    pub fn channel(&self, key: &ChannelKey) -> Option<Arc<ChannelHandle>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime.channels.get(key).cloned().or_else(|| {
            runtime
                .retained
                .iter()
                .find(|retained| &retained.key == key)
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
            .get(&segment_name(handle.key(), sequence))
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
    pub fn read_compat_artifact(
        &self,
        relative: &str,
    ) -> Result<Option<Vec<u8>>, CompatArtifactError> {
        let relative = relative.trim_start_matches('/');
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
        let bytes = std::fs::read(&path).map_err(|error| {
            CompatArtifactError::Failed(format!(
                "generation {} is missing {relative}: {error}",
                loaded.manifest.run_id
            ))
        })?;
        if !spec.expand_secrets {
            return Ok(Some(bytes));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| CompatArtifactError::Failed(format!("{relative} is not valid UTF-8")))?;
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
        Ok(Some(expanded.into_bytes()))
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

    /// Reloads `result.txt`/`hls.txt` when the update marker content changed.
    ///
    /// The marker is written atomically at the end of `iptv-rs update`; using
    /// its run-id content rather than mtime avoids coarse filesystem timestamp
    /// resolution and keeps the check safe for same-second updates.
    pub async fn reload_if_changed(&self) -> Result<bool> {
        let Some(marker) = read_reload_marker(&self.inner.settings.output_dir).await else {
            return Ok(false);
        };
        if self.marker_matches(&marker) {
            return Ok(false);
        }

        let _guard = self.inner.reload_lock.lock().await;
        let Some(marker) = read_reload_marker(&self.inner.settings.output_dir).await else {
            return Ok(false);
        };
        if self.marker_matches(&marker) {
            return Ok(false);
        }
        self.swap_catalog().await?;
        self.set_marker(Some(marker));
        Ok(true)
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
        let (old_catalog, old_channels, old_retained) = {
            let runtime = self
                .inner
                .runtime
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                runtime.catalog.clone(),
                runtime.channels.clone(),
                runtime
                    .retained
                    .iter()
                    .map(|retained| {
                        (
                            retained.key.clone(),
                            retained.identifiers.clone(),
                            retained.handle.clone(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };

        let mut channels: HashMap<ChannelKey, Arc<ChannelHandle>> =
            HashMap::with_capacity(catalog.channels().len());
        let mut channel_order: Vec<ChannelKey> = Vec::with_capacity(catalog.channels().len());
        let mut retained: Vec<RetainedActor> = Vec::new();
        let mut to_shutdown: Vec<Arc<ChannelHandle>> = Vec::new();
        let mut hot_updated = 0usize;
        let mut spawned = 0usize;

        for channel in catalog.channels() {
            let key = channel.key.clone();
            channel_order.push(key.clone());
            let existing_in_catalog = old_channels.get(&key).cloned();
            let existing = existing_in_catalog.clone().or_else(|| {
                old_retained
                    .iter()
                    .find(|(retained_key, _, _)| retained_key == &key)
                    .map(|(_, _, handle)| handle.clone())
            });
            if let Some(handle) = existing {
                let unchanged = existing_in_catalog.is_some()
                    && old_catalog
                        .channel(&key)
                        .is_some_and(|old| same_channel_definition(old, channel));
                if unchanged {
                    channels.insert(key, handle);
                    continue;
                }
                // Hot update: apply the new candidate pool in place without
                // cancelling a running producer or resetting sequence/grace
                // state. Only spawn a fresh actor if the old one has stopped.
                if handle.update_channel(channel.clone()).await {
                    hot_updated += 1;
                    channels.insert(key, handle);
                    continue;
                }
                to_shutdown.push(handle);
            }
            let handle = spawn_channel_actor(
                channel.clone(),
                self.inner.settings.clone(),
                self.inner.producer_config.clone(),
                self.inner.budget.clone(),
                self.inner.segments.clone(),
            )
            .await?;
            spawned += 1;
            channels.insert(key, handle);
        }

        // Channels removed from the catalog: keep playing actors reachable
        // until they go idle, then shut them down on a later reload.
        for (key, handle) in &old_channels {
            if channels.contains_key(key) {
                continue;
            }
            if retained_handle_is_reachable(handle) {
                retained.push(RetainedActor {
                    key: key.clone(),
                    identifiers: retained_identifiers(&old_catalog, key),
                    handle: handle.clone(),
                });
            } else {
                to_shutdown.push(handle.clone());
            }
        }
        for (key, identifiers, handle) in &old_retained {
            if channels.contains_key(key) || retained.iter().any(|entry| &entry.key == key) {
                continue;
            }
            if retained_handle_is_reachable(handle) {
                retained.push(RetainedActor {
                    key: key.clone(),
                    identifiers: identifiers.clone(),
                    handle: handle.clone(),
                });
            } else {
                to_shutdown.push(handle.clone());
            }
        }

        let replacement = RuntimeCatalog {
            catalog: Arc::new(catalog),
            channels,
            channel_order,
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
    for channel in catalog.channels() {
        let key = channel.key.clone();
        let handle = spawn_channel_actor(
            channel.clone(),
            settings.clone(),
            producer_config.clone(),
            budget.clone(),
            segments.clone(),
        )
        .await?;
        channel_order.push(key.clone());
        channels.insert(key, handle);
    }
    Ok(RuntimeCatalog {
        catalog,
        channels,
        channel_order,
        retained: Vec::new(),
    })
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
