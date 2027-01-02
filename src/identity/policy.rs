//! Configuration for ambiguous legacy identifier resolution.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Environment variable that selects the ambiguous legacy URL policy.
pub const AMBIGUOUS_LEGACY_POLICY_ENV: &str = "IPTV_RS_AMBIGUOUS_LEGACY_POLICY";

/// How a legacy identifier that maps to more than one channel is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AmbiguousLegacyPolicy {
    /// Keep the historical first mapping (compatibility default) and flag the
    /// resolution as ambiguous with the canonical channel id.
    #[default]
    First,
    /// Reject ambiguous legacy identifiers instead of guessing a channel.
    Reject,
}

impl AmbiguousLegacyPolicy {
    /// Parses `first` or `reject`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "first" => Some(Self::First),
            "reject" => Some(Self::Reject),
            _ => None,
        }
    }

    /// Reads the policy from `IPTV_RS_AMBIGUOUS_LEGACY_POLICY`, defaulting to
    /// [`AmbiguousLegacyPolicy::First`].
    pub fn from_env() -> Self {
        std::env::var(AMBIGUOUS_LEGACY_POLICY_ENV)
            .ok()
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

impl fmt::Display for AmbiguousLegacyPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::First => "first",
            Self::Reject => "reject",
        })
    }
}

impl FromStr for AmbiguousLegacyPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| {
            format!("ambiguous legacy policy must be first or reject, got {value:?}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::AmbiguousLegacyPolicy;

    #[test]
    fn parses_both_policies_and_defaults_to_first() {
        assert_eq!(
            AmbiguousLegacyPolicy::parse("FIRST"),
            Some(AmbiguousLegacyPolicy::First)
        );
        assert_eq!(
            AmbiguousLegacyPolicy::parse(" reject "),
            Some(AmbiguousLegacyPolicy::Reject)
        );
        assert_eq!(AmbiguousLegacyPolicy::parse("guess"), None);
        assert_eq!(
            AmbiguousLegacyPolicy::default(),
            AmbiguousLegacyPolicy::First
        );
    }
}
