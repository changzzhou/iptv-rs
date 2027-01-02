//! Channel registry: maps legacy result ids to one actor per channel and owns
//! the shared producer budget, segment index and catalog reload state.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::catalog::Catalog;
use crate::config::Settings;
use crate::domain::channel::{ChannelDefinition, ChannelKey};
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
    /// Handles whose actor definition no longer matches the catalog because
    /// the channel was active during reload. They are rebuilt once idle so a
    /// playing stream is never torn down by a catalog swap.
    stale: HashSet<ChannelKey>,
    /// Handles kept alive after their channel was removed while playing.
    retained: Vec<RetainedActor>,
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
        if let Some(retained) = runtime
            .retained
            .iter()
            .find(|retained| retained.identifiers.iter().any(|id| id == identifier))
        {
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
        let catalog = Catalog::load(
            &self.inner.settings.output_dir,
            self.inner.settings.candidates_file.as_deref(),
        )?;

        // Snapshot the old runtime without holding the write lock across
        // awaits while spawning replacement actors.
        let previous = {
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
                runtime.stale.clone(),
            )
        };
        let (old_catalog, old_channels, old_retained, old_stale) = previous;

        let mut channels: HashMap<ChannelKey, Arc<ChannelHandle>> =
            HashMap::with_capacity(catalog.channels().len());
        let mut channel_order: Vec<ChannelKey> = Vec::with_capacity(catalog.channels().len());
        let mut stale: HashSet<ChannelKey> = HashSet::new();
        let mut retained: Vec<RetainedActor> = Vec::new();
        let mut to_shutdown: Vec<Arc<ChannelHandle>> = Vec::new();

        for channel in catalog.channels() {
            let key = channel.key.clone();
            channel_order.push(key.clone());
            if let Some(existing) = old_channels.get(&key) {
                let unchanged = old_catalog
                    .channel(&key)
                    .is_some_and(|old| same_channel_definition(old, channel))
                    && !old_stale.contains(&key);
                let active = existing.snapshot().state.is_capacity_user();
                if unchanged || active {
                    if !unchanged {
                        stale.insert(key.clone());
                        warn!(
                            channel = %channel.name,
                            key = %key,
                            "channel definition changed while active; keeping playing actor until idle"
                        );
                    }
                    channels.insert(key, existing.clone());
                } else {
                    let handle = spawn_channel_actor(
                        channel.clone(),
                        self.inner.settings.clone(),
                        self.inner.producer_config.clone(),
                        self.inner.budget.clone(),
                        self.inner.segments.clone(),
                    )
                    .await?;
                    channels.insert(key, handle);
                    to_shutdown.push(existing.clone());
                }
            } else if let Some((_, identifiers, handle)) = old_retained
                .iter()
                .find(|(retained_key, _, _)| retained_key == &key)
            {
                let active = handle.snapshot().state.is_capacity_user();
                if active {
                    channels.insert(key.clone(), handle.clone());
                    stale.insert(key);
                } else {
                    let replacement = spawn_channel_actor(
                        channel.clone(),
                        self.inner.settings.clone(),
                        self.inner.producer_config.clone(),
                        self.inner.budget.clone(),
                        self.inner.segments.clone(),
                    )
                    .await?;
                    channels.insert(key, replacement);
                    to_shutdown.push(handle.clone());
                }
                let _ = identifiers;
            } else {
                let handle = spawn_channel_actor(
                    channel.clone(),
                    self.inner.settings.clone(),
                    self.inner.producer_config.clone(),
                    self.inner.budget.clone(),
                    self.inner.segments.clone(),
                )
                .await?;
                channels.insert(key, handle);
            }
        }

        // Channels removed from the catalog: keep playing actors reachable
        // until they go idle, then shut them down on a later reload.
        for (key, handle) in &old_channels {
            if channels.contains_key(key) {
                continue;
            }
            if handle.snapshot().state.is_capacity_user() {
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
            if handle.snapshot().state.is_capacity_user() {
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
            stale,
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
                .legacy_ids()
                .into_iter()
                .map(|(_, id)| id)
                .collect::<Vec<_>>()
                != current
                    .legacy_ids()
                    .into_iter()
                    .map(|(_, id)| id)
                    .collect::<Vec<_>>();
        for handle in to_shutdown {
            tokio::spawn(async move {
                handle.shutdown().await;
            });
        }
        info!(
            channels = current.channels().len(),
            candidates = current.candidate_count(),
            retained = old.retained.len(),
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
        stale: HashSet::new(),
        retained: Vec::new(),
    })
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
