//! Channel registry: maps legacy result ids to one actor per channel and owns
//! the shared producer budget, segment index and catalog reload state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::catalog::Catalog;
use crate::config::Settings;
use crate::domain::channel::ChannelKey;
use crate::hls::channel_actor::{ChannelHandle, ChannelSnapshot, spawn_channel_actor};
use crate::hls::producer::{NormalizePipeline, ProducerConfig, detect_normalize_pipeline};
use crate::hls::segment_store::{SegmentEntry, SegmentStore, segment_name};

struct RuntimeCatalog {
    catalog: Arc<Catalog>,
    channels: HashMap<ChannelKey, Arc<ChannelHandle>>,
    channel_order: Vec<ChannelKey>,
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

    /// Resolves a legacy result id or canonical channel key to its actor.
    pub fn resolve(&self, identifier: &str) -> Option<Arc<ChannelHandle>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = runtime.catalog.channel_key_for_legacy_id(identifier) {
            if let Some(handle) = runtime.channels.get(key) {
                return Some(handle.clone());
            }
        }
        let key = ChannelKey::from_trusted(identifier);
        runtime.channels.get(&key).cloned()
    }

    /// Returns a channel actor by canonical key.
    pub fn channel(&self, key: &ChannelKey) -> Option<Arc<ChannelHandle>> {
        self.inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .channels
            .get(key)
            .cloned()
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

    /// Returns runtime snapshots in catalog order.
    pub fn snapshots(&self) -> Vec<Arc<ChannelSnapshot>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime
            .channel_order
            .iter()
            .filter_map(|key| runtime.channels.get(key).map(|handle| handle.snapshot()))
            .collect()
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

    /// Returns a local loopback snapshot of all actors.
    pub fn channel_handles(&self) -> Vec<Arc<ChannelHandle>> {
        let runtime = self
            .inner
            .runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runtime
            .channel_order
            .iter()
            .filter_map(|key| runtime.channels.get(key).cloned())
            .collect()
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
        let replacement = build_runtime(
            self.inner.settings.clone(),
            catalog,
            &self.inner.producer_config,
            self.inner.budget.clone(),
            self.inner.segments.clone(),
        )
        .await?;
        let old = {
            let mut runtime = self
                .inner
                .runtime
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *runtime, replacement)
        };
        let changed = old.catalog.channels().len() != self.catalog().channels().len()
            || old
                .catalog
                .legacy_ids()
                .into_iter()
                .map(|(_, id)| id)
                .collect::<Vec<_>>()
                != self
                    .catalog()
                    .legacy_ids()
                    .into_iter()
                    .map(|(_, id)| id)
                    .collect::<Vec<_>>();
        for handle in old.channels.into_values() {
            tokio::spawn(async move {
                handle.shutdown().await;
            });
        }
        let current = self.catalog();
        info!(
            channels = current.channels().len(),
            candidates = current.candidate_count(),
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
    })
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
