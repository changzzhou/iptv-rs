//! Opaque channel id generation.
//!
//! Channel ids must be independent of channel name and category: they are
//! random UUIDv4 values (not hashes of human-readable attributes). Randomness
//! comes from `/dev/urandom` when available, with a hashed time/pid/counter
//! fallback so the code also works in stripped-down environments.

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generates a random RFC 4122 version-4 UUID string.
pub fn generate_uuid_v4() -> String {
    let mut bytes = random_16_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn random_16_bytes() -> [u8; 16] {
    if let Ok(mut file) = File::open("/dev/urandom") {
        let mut buffer = [0u8; 16];
        if file.read_exact(&mut buffer).is_ok() {
            return buffer;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let counter = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(counter.to_le_bytes());
    let digest = hasher.finalize();
    let mut buffer = [0u8; 16];
    buffer.copy_from_slice(&digest[..16]);
    buffer
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::generate_uuid_v4;

    #[test]
    fn generates_distinct_v4_uuids() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let id = generate_uuid_v4();
            assert_eq!(id.len(), 36);
            assert_eq!(id.as_bytes()[14], b'4');
            assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
            assert!(seen.insert(id));
        }
    }
}
