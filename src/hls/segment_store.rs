//! In-memory index for completed MPEG-TS segment files.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::domain::channel::ChannelKey;

/// Public filename stem for a relay segment: `<channel_key>-<media_sequence>`.
pub fn segment_name(channel_key: &ChannelKey, sequence: u64) -> String {
    format!("{}-{sequence}", channel_key.as_str())
}

/// Metadata needed to serve a TS file.
#[derive(Debug, Clone)]
pub struct SegmentEntry {
    pub channel_key: ChannelKey,
    pub sequence: u64,
    pub path: PathBuf,
}

/// Cheaply cloneable, lock-protected segment index.
#[derive(Debug, Clone, Default)]
pub struct SegmentStore {
    inner: Arc<RwLock<HashMap<String, SegmentEntry>>>,
}

impl SegmentStore {
    /// Creates an empty segment index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a completed segment under `<channel_key>-<sequence>`.
    pub fn insert(&self, channel_key: &ChannelKey, sequence: u64, path: PathBuf) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.insert(
            segment_name(channel_key, sequence),
            SegmentEntry {
                channel_key: channel_key.clone(),
                sequence,
                path,
            },
        );
    }

    /// Looks up a segment by filename stem (without `.ts`).
    pub fn get(&self, name: &str) -> Option<SegmentEntry> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// Removes one segment and returns its entry when present.
    pub fn remove(&self, channel_key: &ChannelKey, sequence: u64) -> Option<SegmentEntry> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&segment_name(channel_key, sequence))
    }

    /// Returns all currently indexed segments for a channel.
    pub fn entries_for_channel(&self, channel_key: &ChannelKey) -> Vec<SegmentEntry> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|entry| &entry.channel_key == channel_key)
            .cloned()
            .collect()
    }

    /// Removes all segments for a channel and returns their entries.
    pub fn remove_channel(&self, channel_key: &ChannelKey) -> Vec<SegmentEntry> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let names: Vec<String> = inner
            .iter()
            .filter(|(_, entry)| &entry.channel_key == channel_key)
            .map(|(name, _)| name.clone())
            .collect();
        names
            .into_iter()
            .filter_map(|name| inner.remove(&name))
            .collect()
    }
}
