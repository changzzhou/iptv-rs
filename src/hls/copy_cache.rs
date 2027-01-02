//! Durable cache of actually verified copy-group fingerprints.
//!
//! Auto copy selection must never block a playback request while it probes
//! candidates. The actor first consults this small persistent cache; on a miss
//! the current session conservatively normalizes and a bounded background task
//! verifies candidate first segments and writes the cache for a later session.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::hls::output_profile::CopyFingerprint;
use crate::hls::sequence_state::atomic_write_fsync;

/// Schema identifier for `state/copy-verify/<actor_id>.json`.
pub const COPY_VERIFY_CACHE_SCHEMA: &str = "copy-verify-cache@1";

/// Cached actual fingerprints are treated as fresh for five minutes; older
/// entries trigger a background re-verification.
pub const COPY_VERIFY_CACHE_TTL_SECONDS: f64 = 300.0;

/// One candidate whose actual first segment was verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedCopyCandidate {
    pub candidate_id: String,
    pub fingerprint: CopyFingerprint,
}

/// Persistent per-channel copy verification result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyVerifyCache {
    pub schema: String,
    pub channel_id: String,
    pub verified_at_unix_ms: u64,
    pub candidates: Vec<CachedCopyCandidate>,
}

impl CopyVerifyCache {
    /// True when the cache entry is not older than `ttl_seconds`.
    pub fn is_fresh(&self, now_unix_ms: u64, ttl_seconds: f64) -> bool {
        let ttl_ms = (ttl_seconds.max(0.0) * 1000.0) as u64;
        now_unix_ms >= self.verified_at_unix_ms
            && now_unix_ms.saturating_sub(self.verified_at_unix_ms) <= ttl_ms
    }
}

/// Returns the cache file path for one immutable actor id.
pub fn copy_verify_cache_path(state_dir: &Path, actor_id: &str) -> PathBuf {
    state_dir
        .join("copy-verify")
        .join(format!("{actor_id}.json"))
}

/// Current wall clock in Unix milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// Loads a cache document; invalid/corrupt files are ignored (the session then
/// normalizes and re-verifies in the background).
pub fn load_copy_verify_cache(state_dir: &Path, actor_id: &str) -> Option<CopyVerifyCache> {
    let bytes = fs::read(copy_verify_cache_path(state_dir, actor_id)).ok()?;
    let cache: CopyVerifyCache = serde_json::from_slice(&bytes).ok()?;
    if cache.schema != COPY_VERIFY_CACHE_SCHEMA || cache.channel_id != actor_id {
        return None;
    }
    Some(cache)
}

/// Atomically writes the cache document.
pub fn store_copy_verify_cache(
    state_dir: &Path,
    actor_id: &str,
    candidates: Vec<CachedCopyCandidate>,
) -> io::Result<()> {
    let cache = CopyVerifyCache {
        schema: COPY_VERIFY_CACHE_SCHEMA.to_string(),
        channel_id: actor_id.to_string(),
        verified_at_unix_ms: now_unix_ms(),
        candidates,
    };
    let bytes = serde_json::to_vec_pretty(&cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_fsync(&copy_verify_cache_path(state_dir, actor_id), &bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_VERIFY_CACHE_SCHEMA, CachedCopyCandidate, CopyVerifyCache, copy_verify_cache_path,
        load_copy_verify_cache, now_unix_ms, store_copy_verify_cache,
    };
    use crate::hls::output_profile::CopyFingerprint;
    use tempfile::tempdir;

    fn fingerprint() -> CopyFingerprint {
        CopyFingerprint {
            video_codec: "h264".to_string(),
            video_profile: Some("main".to_string()),
            video_level: Some("3.1".to_string()),
            width: Some(160),
            height: Some(90),
            fps: None,
            pix_fmt: Some("yuv420p".to_string()),
            bit_depth: Some(8),
            b_frames: Some(false),
            gop_frames: None,
            audio_codec: Some("aac_low".to_string()),
            audio_sample_rate: Some(48_000),
            audio_channels: Some(2),
            audio_bitrate_kbps: Some(128),
            video_bitrate_kbps: None,
        }
    }

    #[test]
    fn cache_roundtrip_and_freshness() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let entry = CachedCopyCandidate {
            candidate_id: "cand-1".to_string(),
            fingerprint: fingerprint(),
        };
        store_copy_verify_cache(&state_dir, "actor-1", vec![entry.clone()]).expect("store");
        assert!(copy_verify_cache_path(&state_dir, "actor-1").is_file());
        let loaded = load_copy_verify_cache(&state_dir, "actor-1").expect("load");
        assert_eq!(loaded.schema, COPY_VERIFY_CACHE_SCHEMA);
        assert_eq!(loaded.channel_id, "actor-1");
        assert_eq!(loaded.candidates, vec![entry]);
        assert!(loaded.is_fresh(now_unix_ms(), 300.0));
        assert!(!loaded.is_fresh(loaded.verified_at_unix_ms + 301_000, 300.0));
        assert!(load_copy_verify_cache(&state_dir, "other-actor").is_none());
    }

    #[test]
    fn corrupt_or_foreign_cache_is_ignored() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let path = copy_verify_cache_path(&state_dir, "actor-1");
        std::fs::create_dir_all(path.parent().unwrap()).expect("dir");
        std::fs::write(&path, b"{not-json").expect("corrupt");
        assert!(load_copy_verify_cache(&state_dir, "actor-1").is_none());

        let foreign = CopyVerifyCache {
            schema: COPY_VERIFY_CACHE_SCHEMA.to_string(),
            channel_id: "another-actor".to_string(),
            verified_at_unix_ms: now_unix_ms(),
            candidates: Vec::new(),
        };
        std::fs::write(&path, serde_json::to_vec(&foreign).unwrap()).expect("foreign");
        assert!(load_copy_verify_cache(&state_dir, "actor-1").is_none());
    }
}
