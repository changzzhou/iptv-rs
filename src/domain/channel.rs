//! Channel identity and runtime state types.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::compat::ids::stable_channel_id;
use crate::domain::source::CandidateSource;

/// Stable channel identifier derived from category and primary channel name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelKey(String);

impl ChannelKey {
    /// Builds a channel key from a category and channel name.
    pub fn from_names(category: &str, name: &str) -> Self {
        Self(stable_channel_id(category, name))
    }

    /// Wraps an already-computed key from configuration or the candidates file.
    pub fn from_trusted(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the key as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the key and returns the owned string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ChannelKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// A channel and its ordered candidate pool.
#[derive(Debug, Clone)]
pub struct ChannelDefinition {
    pub key: ChannelKey,
    pub name: String,
    pub category: String,
    pub candidates: Vec<CandidateSource>,
}

/// Actor lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Idle,
    Starting,
    Buffering,
    Playing,
    Switching,
    Stopping,
    FailedIdle,
}

impl ChannelState {
    /// Returns true while the channel owns a producer budget slot.
    pub fn is_capacity_user(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Buffering | Self::Playing | Self::Switching | Self::Stopping
        )
    }

    /// Returns true when the stream is delivering a published playlist.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Playing | Self::Switching)
    }

    /// Returns true while the actor is still acquiring initial segments.
    pub fn is_starting(self) -> bool {
        matches!(self, Self::Starting | Self::Buffering)
    }
}
