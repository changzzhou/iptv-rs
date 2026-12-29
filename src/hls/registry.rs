//! Channel registry: maps legacy result ids to one actor per channel and owns
//! the shared producer budget and segment index.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::Semaphore;
use tracing::info;

use crate::catalog::Catalog;
use crate::config::Settings;
use crate::domain::channel::ChannelKey;
use crate::hls::channel_actor::{ChannelHandle, ChannelSnapshot, spawn_channel_actor};
use crate::hls::producer::{ProducerConfig, detect_normalize_encoder};
use crate::hls::segment_store::{SegmentEntry, SegmentStore, segment_name};

struct RegistryInner {
    settings: Arc<Settings>,
    catalog: Arc<Catalog>,
    runtime_dir: PathBuf,
    channels: HashMap<ChannelKey, Arc<ChannelHandle>>,
    channel_order: Vec<ChannelKey>,
    segments: SegmentStore,
    budget: Arc<Semaphore>,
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
        let catalog = Arc::new(catalog);
        let runtime_dir = settings.effective_runtime_dir();
        let hls_root = runtime_dir.join("hls");
        tokio::fs::create_dir_all(&hls_root).await?;

        let mut producer_config = ProducerConfig::from_settings(&settings, runtime_dir.clone());
        producer_config.normalize_encoder = detect_normalize_encoder(&settings).await;
        let (profile_name, encoder_name) = match settings.transcode_mode {
            crate::config::TranscodeMode::Copy => ("copy", "copy"),
            crate::config::TranscodeMode::Auto | crate::config::TranscodeMode::Normalize => {
                ("normalize", producer_config.normalize_encoder.ffmpeg_name())
            }
        };

        let budget = Arc::new(Semaphore::new(settings.max_streams));
        let segments = SegmentStore::new();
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

        info!(
            channels = channel_order.len(),
            candidates = catalog.candidate_count(),
            max_streams = settings.max_streams,
            runtime_dir = %runtime_dir.display(),
            "channel registry initialized"
        );

        Ok(Self {
            inner: Arc::new(RegistryInner {
                settings,
                catalog,
                runtime_dir,
                channels,
                channel_order,
                segments,
                budget,
                profile_name,
                encoder_name,
            }),
        })
    }

    /// Resolves a legacy result id or canonical channel key to its actor.
    pub fn resolve(&self, identifier: &str) -> Option<Arc<ChannelHandle>> {
        if let Some(key) = self.inner.catalog.channel_key_for_legacy_id(identifier) {
            if let Some(handle) = self.inner.channels.get(key) {
                return Some(handle.clone());
            }
        }
        let key = ChannelKey::from_trusted(identifier);
        self.inner.channels.get(&key).cloned()
    }

    /// Returns a channel actor by canonical key.
    pub fn channel(&self, key: &ChannelKey) -> Option<Arc<ChannelHandle>> {
        self.inner.channels.get(key).cloned()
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
        self.inner
            .channel_order
            .iter()
            .filter_map(|key| self.inner.channels.get(key).map(|handle| handle.snapshot()))
            .collect()
    }

    /// Returns the shared settings.
    pub fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    /// Returns the loaded catalog.
    pub fn catalog(&self) -> &Catalog {
        &self.inner.catalog
    }

    /// Returns the resolved runtime directory.
    pub fn runtime_dir(&self) -> &std::path::Path {
        &self.inner.runtime_dir
    }

    /// Returns the active output profile name (`copy` or `normalize`).
    pub fn profile_name(&self) -> &'static str {
        self.inner.profile_name
    }

    /// Returns the active video encoder name (`copy`, `h264_qsv`, or `libx264`).
    pub fn encoder_name(&self) -> &'static str {
        self.inner.encoder_name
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
        self.inner
            .channel_order
            .iter()
            .filter_map(|key| self.inner.channels.get(key).cloned())
            .collect()
    }

    /// Stops every actor and removes runtime segment files.
    pub async fn shutdown_all(&self) {
        let mut tasks = Vec::with_capacity(self.inner.channels.len());
        for handle in self.inner.channels.values() {
            let handle = handle.clone();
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
