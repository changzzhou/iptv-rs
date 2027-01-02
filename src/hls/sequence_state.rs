//! Durable per-channel media/discontinuity sequence state.
//!
//! The state file lives under `<runtime_dir>/state/channels/<channel>.json`
//! (or the configured `state_dir`), deliberately outside the disposable
//! `<runtime_dir>/hls` tree that `Registry::shutdown_all` removes. Every
//! publication is preceded by an atomic temp-file + fsync + rename of the
//! sequence high-water mark, so a crash or state-write failure can never cause
//! `MEDIA-SEQUENCE` or `EXT-X-DISCONTINUITY-SEQUENCE` to move backwards.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Current sequence state schema version.
pub const STATE_VERSION: u32 = 1;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Durable sequence high-water marks for one channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SequenceState {
    pub version: u32,
    pub channel: String,
    /// Next media sequence reserved for a future publication. On restart the
    /// new session starts here, discarding any unused tail of the block.
    pub next_media_seq_reserved: u64,
    /// High-water mark for `EXT-X-DISCONTINUITY-SEQUENCE`.
    pub discontinuity_sequence_high_water: u64,
    /// Last media sequence that was about to be published (write-ahead).
    pub last_published_sequence: Option<u64>,
    /// Monotonic writer epoch (fencing token).
    pub epoch: u64,
    pub updated_at_unix_ms: u64,
}

impl SequenceState {
    /// Builds a fresh state for a channel.
    pub fn fresh(channel: &str, reservation_block: u64) -> Self {
        Self {
            version: STATE_VERSION,
            channel: channel.to_string(),
            next_media_seq_reserved: reservation_block.max(1),
            discontinuity_sequence_high_water: 0,
            last_published_sequence: None,
            epoch: 0,
            updated_at_unix_ms: unix_millis(),
        }
    }

    /// True when a previous session published at least one segment.
    pub fn has_history(&self) -> bool {
        self.last_published_sequence.is_some() || self.discontinuity_sequence_high_water > 0
    }

    /// Parses and validates a persisted state document.
    pub fn from_json(bytes: &[u8], channel: &str) -> Result<Self, StateError> {
        let state: SequenceState = serde_json::from_slice(bytes)
            .map_err(|error| StateError::Corrupt(error.to_string()))?;
        if state.version != STATE_VERSION {
            return Err(StateError::Corrupt(format!(
                "unsupported sequence state version {}",
                state.version
            )));
        }
        if state.channel != channel {
            return Err(StateError::Corrupt(format!(
                "sequence state belongs to channel {:?}, not {:?}",
                state.channel, channel
            )));
        }
        Ok(state)
    }

    /// Clamps a loaded state to sane invariants: a reservation must never be
    /// zero and must always exceed the last published sequence.
    pub fn sanitize(&mut self, reservation_block: u64) {
        let block = reservation_block.max(1);
        let minimum_next = self
            .last_published_sequence
            .map_or(0, |sequence| sequence.saturating_add(1));
        if self.next_media_seq_reserved == 0 || self.next_media_seq_reserved < minimum_next {
            let blocks = minimum_next.div_ceil(block).max(1);
            self.next_media_seq_reserved = blocks.saturating_mul(block);
        }
    }
}

/// Sequence state errors.
#[derive(Debug)]
pub enum StateError {
    Io(io::Error),
    Corrupt(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "sequence state io error: {error}"),
            Self::Corrupt(message) => write!(formatter, "corrupt sequence state: {message}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<io::Error> for StateError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Single-writer, file-locked sequence state store for one channel.
pub struct SequenceStateStore {
    path: PathBuf,
    backup_path: PathBuf,
    lock_path: PathBuf,
    _lock: File,
    state: SequenceState,
    reservation_block: u64,
    corrupt_recovered: bool,
    writes: u64,
}

impl fmt::Debug for SequenceStateStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SequenceStateStore")
            .field("path", &self.path)
            .field("state", &self.state)
            .field("reservation_block", &self.reservation_block)
            .field("corrupt_recovered", &self.corrupt_recovered)
            .finish()
    }
}

impl SequenceStateStore {
    /// Opens (or creates) the state store for a channel and acquires an
    /// exclusive advisory lock so two processes cannot write the same channel.
    ///
    /// A corrupt state file is quarantined and replaced with a time-derived
    /// high-water mark so sequences jump forward instead of restarting at 0.
    pub fn open(
        state_dir: &Path,
        channel: &str,
        reservation_block: u64,
    ) -> Result<Self, StateError> {
        Self::open_with_legacy(state_dir, channel, None, reservation_block)
    }

    /// Opens the state store for `channel`, optionally migrating the state
    /// file of a previous mutable channel key when the immutable channel_id
    /// state file does not exist yet (legacy deployment upgrade).
    pub fn open_with_legacy(
        state_dir: &Path,
        channel: &str,
        legacy_channel: Option<&str>,
        reservation_block: u64,
    ) -> Result<Self, StateError> {
        let channel_dir = state_dir.join("channels");
        fs::create_dir_all(&channel_dir)?;
        let path = channel_dir.join(format!("{channel}.json"));
        let backup_path = channel_backup_path(state_dir, channel);
        let lock_path = channel_dir.join(format!("{channel}.lock"));
        let lock = acquire_lock(&lock_path)?;

        let legacy_path = legacy_channel
            .filter(|legacy| *legacy != channel)
            .map(|legacy| channel_dir.join(format!("{legacy}.json")));
        // Any existing primary/backup/legacy/quarantined file is evidence of a
        // prior run: corruption recovery must never look like a first start.
        let prior_evidence = path.exists()
            || backup_path.exists()
            || legacy_path.as_ref().is_some_and(|legacy| legacy.exists())
            || has_corrupt_evidence(&channel_dir, channel);

        let mut corrupt_recovered = false;
        let state = match fs::read(&path) {
            Ok(bytes) => match SequenceState::from_json(&bytes, channel) {
                Ok(mut state) => {
                    state.sanitize(reservation_block);
                    state.epoch = state.epoch.saturating_add(1);
                    state
                }
                Err(_) => {
                    corrupt_recovered = true;
                    quarantine_corrupt(&path);
                    recover_state(
                        &backup_path,
                        channel,
                        reservation_block,
                        prior_evidence,
                        &mut corrupt_recovered,
                    )
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut state = None;
                if let (Some(legacy), Some(legacy_path)) = (
                    legacy_channel.filter(|legacy| *legacy != channel),
                    legacy_path.as_ref(),
                ) {
                    match fs::read(legacy_path) {
                        Ok(bytes) => match SequenceState::from_json(&bytes, legacy) {
                            Ok(mut migrated) => {
                                migrated.channel = channel.to_string();
                                migrated.sanitize(reservation_block);
                                migrated.epoch = migrated.epoch.saturating_add(1);
                                if let Ok(encoded) = serde_json::to_vec_pretty(&migrated) {
                                    let _ = atomic_write_fsync(&path, &encoded);
                                }
                                state = Some(migrated);
                            }
                            Err(_) => {
                                corrupt_recovered = true;
                                quarantine_corrupt(legacy_path);
                            }
                        },
                        Err(legacy_error) if legacy_error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => {
                            corrupt_recovered = true;
                        }
                    }
                }
                state.unwrap_or_else(|| {
                    recover_state(
                        &backup_path,
                        channel,
                        reservation_block,
                        prior_evidence,
                        &mut corrupt_recovered,
                    )
                })
            }
            Err(_) => {
                // An existing state path could not be read: never treat this
                // as a first start. Try the backup, then use a safe epoch-based
                // high-water mark (publication still requires a durable write).
                corrupt_recovered = true;
                quarantine_corrupt(&path);
                recover_state(
                    &backup_path,
                    channel,
                    reservation_block,
                    true,
                    &mut corrupt_recovered,
                )
            }
        };

        let mut state = state;
        if state.epoch == 0 {
            state.epoch = 1;
        }
        let mut store = Self {
            path,
            backup_path,
            lock_path,
            _lock: lock,
            state,
            reservation_block: reservation_block.max(1),
            corrupt_recovered,
            writes: 0,
        };
        // Persist epoch/fresh/recovered state eagerly (backup + primary). If
        // this fails, every later write before publication will also fail and
        // block publication instead of serving from an unpersisted state.
        let _ = store.persist();
        Ok(store)
    }

    /// Returns the current state snapshot.
    pub fn state(&self) -> &SequenceState {
        &self.state
    }

    /// True when a corrupt state file was quarantined during open.
    pub fn corrupt_recovered(&self) -> bool {
        self.corrupt_recovered
    }

    /// Number of successful atomic state writes.
    pub fn writes(&self) -> u64 {
        self.writes
    }

    /// Returns the path of the state file (for diagnostics/tests).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the path of the advisory lock file.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Reserves `sequence`, ensures the discontinuity high-water covers
    /// `discontinuity_target`, and atomically persists the write-ahead state
    /// before the caller may publish the segment.
    ///
    /// The in-memory state is only committed after the fsync+rename succeeds,
    /// so a failed write never lets a later call think the sequence is already
    /// reserved and silently publish without durable state.
    pub fn ensure_reserved(
        &mut self,
        sequence: u64,
        discontinuity_target: Option<u64>,
    ) -> Result<(), StateError> {
        let mut next = self.state.clone();
        let block = self.reservation_block.max(1);
        if sequence >= next.next_media_seq_reserved {
            let blocks = (sequence / block) + 1;
            next.next_media_seq_reserved = blocks.saturating_mul(block);
        }
        if let Some(target) = discontinuity_target
            && target > next.discontinuity_sequence_high_water
        {
            next.discontinuity_sequence_high_water = target;
        }
        next.last_published_sequence = Some(sequence);
        if next == self.state {
            return Ok(());
        }
        next.updated_at_unix_ms = unix_millis();
        self.persist_state(&next)?;
        self.state = next;
        self.writes = self.writes.saturating_add(1);
        Ok(())
    }

    fn persist(&mut self) -> Result<(), StateError> {
        self.persist_state(&self.state)?;
        self.writes = self.writes.saturating_add(1);
        Ok(())
    }

    /// Persists the backup first and then the primary state file; both writes
    /// are atomic + fsynced before the caller may publish a segment. If the
    /// primary write fails the previous primary (or a valid backup) remains
    /// usable, and the caller receives an error so nothing is published.
    fn persist_state(&self, state: &SequenceState) -> Result<(), StateError> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|error| StateError::Corrupt(error.to_string()))?;
        atomic_write_fsync(&self.backup_path, &bytes)?;
        atomic_write_fsync(&self.path, &bytes)?;
        Ok(())
    }
}

/// Resolves the configured or default state root directory.
pub fn resolve_state_dir(runtime_dir: &Path, configured: Option<&Path>) -> PathBuf {
    configured
        .map(Path::to_path_buf)
        .unwrap_or_else(|| runtime_dir.join("state"))
}

/// Returns the state file path for one channel.
pub fn channel_state_path(state_dir: &Path, channel: &str) -> PathBuf {
    state_dir.join("channels").join(format!("{channel}.json"))
}

/// Returns the backup state file path for one channel.
pub fn channel_backup_path(state_dir: &Path, channel: &str) -> PathBuf {
    state_dir
        .join("channels")
        .join(format!("{channel}.json.bak"))
}

/// Atomically writes `bytes` to `path`: temp file in the same directory,
/// write + fsync, rename, then fsync the parent directory.
pub fn atomic_write_fsync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp_name = format!(".{file_name}.tmp.{}.{counter}", std::process::id());
    let temp_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(temp_name);
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Some(parent) = path.parent()
        && let Ok(directory) = File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn quarantine_corrupt(path: &Path) {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let backup_name = format!(
        "{file_name}.corrupt.{}.{}",
        std::process::id(),
        unix_millis()
    );
    let _ = fs::rename(path, path.with_file_name(backup_name));
}

fn has_corrupt_evidence(channel_dir: &Path, channel: &str) -> bool {
    let prefix = format!("{channel}.json");
    let Ok(entries) = fs::read_dir(channel_dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        name.starts_with(&prefix) && name.contains(".corrupt.")
    })
}

/// Recovers state after a corrupt/missing primary: prefer the backup, then an
/// epoch-based safe high-water mark. Only a channel with no prior state
/// evidence (truly first start) may begin at sequence 0.
fn recover_state(
    backup_path: &Path,
    channel: &str,
    reservation_block: u64,
    prior_evidence: bool,
    corrupt_recovered: &mut bool,
) -> SequenceState {
    if let Ok(bytes) = fs::read(backup_path) {
        match SequenceState::from_json(&bytes, channel) {
            Ok(mut state) => {
                *corrupt_recovered = true;
                state.sanitize(reservation_block);
                state.epoch = state.epoch.saturating_add(1);
                return state;
            }
            Err(_) => {
                *corrupt_recovered = true;
                quarantine_corrupt(backup_path);
            }
        }
    }
    if prior_evidence {
        *corrupt_recovered = true;
        safe_epoch_fallback(channel, reservation_block)
    } else {
        SequenceState::fresh(channel, reservation_block)
    }
}

/// Epoch/time-derived safe high-water for corrupt-state recovery. It carries
/// positive history (so the actor never starts from 0) and both a media and a
/// discontinuity sequence floor that only move forward across restarts.
fn safe_epoch_fallback(channel: &str, reservation_block: u64) -> SequenceState {
    let block = reservation_block.max(1);
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |duration| duration.as_secs())
        .max(1);
    let media_high_water = seconds.saturating_mul(block).max(block);
    let mut state = SequenceState::fresh(channel, block);
    state.next_media_seq_reserved = media_high_water;
    state.discontinuity_sequence_high_water = seconds;
    state.last_published_sequence = Some(media_high_water.saturating_sub(1));
    state.epoch = 1;
    state
}

#[cfg(unix)]
fn acquire_lock(path: &Path) -> Result<File, StateError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` owns a valid open descriptor for the duration of the call.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        return Err(StateError::Io(io::Error::last_os_error()));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn acquire_lock(path: &Path) -> Result<File, StateError> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        SequenceState, SequenceStateStore, StateError, atomic_write_fsync, channel_state_path,
        resolve_state_dir,
    };

    #[test]
    fn fresh_store_reserves_a_block_and_restart_jumps_to_high_water() {
        let dir = tempdir().expect("temp dir");
        let state_dir = resolve_state_dir(dir.path(), None);
        assert_eq!(state_dir, dir.path().join("state"));

        let mut store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        assert!(!store.state().has_history());
        store.ensure_reserved(0, None).expect("reserve 0");
        assert_eq!(store.state().next_media_seq_reserved, 128);
        assert_eq!(store.state().last_published_sequence, Some(0));
        store.ensure_reserved(1, Some(1)).expect("reserve 1");
        assert_eq!(store.state().discontinuity_sequence_high_water, 1);
        drop(store);

        let reopened = SequenceStateStore::open(&state_dir, "chan", 128).expect("reopen");
        assert!(reopened.state().has_history());
        assert_eq!(reopened.state().next_media_seq_reserved, 128);
        assert_eq!(reopened.state().discontinuity_sequence_high_water, 1);
        assert_eq!(reopened.state().last_published_sequence, Some(1));
        assert!(reopened.state().epoch >= 2);
    }

    #[test]
    fn corrupt_state_is_quarantined_and_falls_back_to_time_high_water() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let path = channel_state_path(&state_dir, "chan");
        fs::create_dir_all(path.parent().unwrap()).expect("state dir");
        fs::write(&path, b"{not valid json").expect("corrupt state");
        let store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        assert!(store.corrupt_recovered());
        assert!(
            store.state().has_history(),
            "corrupt recovery must not look like a first start"
        );
        assert!(store.state().next_media_seq_reserved >= 128);
        assert!(store.state().next_media_seq_reserved > 128);
        assert!(store.state().discontinuity_sequence_high_water >= 1);
        assert!(store.state().last_published_sequence.is_some());
        // The epoch-based fallback high-water is persisted eagerly so a second
        // restart cannot observe a fresh/zero state.
        let persisted = fs::read(&path).expect("persisted recovered state");
        let parsed = SequenceState::from_json(&persisted, "chan").expect("valid persisted state");
        assert!(parsed.has_history());
        let quarantined: Vec<_> = fs::read_dir(path.parent().unwrap())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("corrupt"))
            .collect();
        assert!(!quarantined.is_empty());
    }

    #[test]
    fn state_write_failure_is_reported_and_never_silently_advances() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let mut store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        // Replace the state file with a non-empty directory so atomic rename
        // fails deterministically even when tests run as root.
        let path = store.path().to_path_buf();
        let _ = fs::remove_file(&path);
        fs::create_dir_all(path.join("blocker")).expect("blocker dir");
        let error = store.ensure_reserved(0, None).expect_err("write must fail");
        assert!(matches!(error, StateError::Io(_)), "unexpected: {error:?}");
        // A retry with the same sequence must also fail: the failed attempt
        // must not have been committed into the in-memory high-water state.
        let retry = store
            .ensure_reserved(0, None)
            .expect_err("retry must still fail until the path is writable");
        assert!(matches!(retry, StateError::Io(_)), "unexpected: {retry:?}");
    }

    #[test]
    fn state_json_validation_rejects_wrong_channel_and_version() {
        let mut state = SequenceState::fresh("chan", 128);
        state.epoch = 1;
        let bytes = serde_json::to_vec(&state).unwrap();
        assert!(SequenceState::from_json(&bytes, "chan").is_ok());
        assert!(SequenceState::from_json(&bytes, "other").is_err());
        state.version = 99;
        let bytes = serde_json::to_vec(&state).unwrap();
        assert!(SequenceState::from_json(&bytes, "chan").is_err());
    }

    #[test]
    fn corrupt_primary_recovers_valid_backup_without_regression() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let mut store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        store.ensure_reserved(0, None).expect("reserve 0");
        store.ensure_reserved(500, Some(7)).expect("reserve 500");
        let reserved = store.state().next_media_seq_reserved;
        let disc = store.state().discontinuity_sequence_high_water;
        assert!(reserved >= 512);
        assert_eq!(disc, 7);
        drop(store);

        let primary = channel_state_path(&state_dir, "chan");
        let backup = super::channel_backup_path(&state_dir, "chan");
        assert!(
            backup.is_file(),
            "backup state must be written alongside primary"
        );
        fs::write(&primary, b"{corrupt primary").expect("corrupt primary");

        let reopened = SequenceStateStore::open(&state_dir, "chan", 128).expect("reopen");
        assert!(reopened.corrupt_recovered());
        assert!(reopened.state().has_history());
        assert_eq!(reopened.state().next_media_seq_reserved, reserved);
        assert_eq!(reopened.state().discontinuity_sequence_high_water, disc);
        assert_eq!(reopened.state().last_published_sequence, Some(500));
        // Primary was restored from the backup.
        let restored = fs::read_to_string(&primary).expect("restored primary");
        let parsed = SequenceState::from_json(restored.as_bytes(), "chan").expect("valid");
        assert_eq!(parsed.next_media_seq_reserved, reserved);
    }

    #[test]
    fn corrupt_primary_without_backup_uses_epoch_high_water_not_zero() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let primary = channel_state_path(&state_dir, "chan");
        fs::create_dir_all(primary.parent().unwrap()).expect("state dir");
        fs::write(&primary, b"not-json-and-no-backup").expect("corrupt primary");

        let mut store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        assert!(store.corrupt_recovered());
        assert!(store.state().has_history());
        assert!(
            store.state().next_media_seq_reserved > 128,
            "corrupt recovery must use a positive epoch high-water: {:?}",
            store.state()
        );
        assert!(store.state().last_published_sequence.is_some());
        assert!(store.state().discontinuity_sequence_high_water >= 1);

        // First write-ahead reservation before publishing must persist and
        // keep both media and discontinuity floors monotonic.
        let next_seq = store.state().next_media_seq_reserved;
        let next_disc = store.state().discontinuity_sequence_high_water + 1;
        store
            .ensure_reserved(next_seq, Some(next_disc))
            .expect("reserve after recovery");
        assert!(store.state().next_media_seq_reserved >= next_seq);
        assert!(store.state().discontinuity_sequence_high_water >= next_disc);
        let persisted = fs::read(&primary).expect("persisted");
        let parsed = SequenceState::from_json(&persisted, "chan").expect("valid persisted");
        assert!(parsed.next_media_seq_reserved >= next_seq);
        assert!(parsed.discontinuity_sequence_high_water >= next_disc);
    }

    #[test]
    fn truly_first_start_without_any_state_evidence_starts_at_zero() {
        let dir = tempdir().expect("temp dir");
        let state_dir = dir.path().join("state");
        let store = SequenceStateStore::open(&state_dir, "chan", 128).expect("open");
        assert!(!store.corrupt_recovered());
        assert!(!store.state().has_history());
        assert_eq!(store.state().next_media_seq_reserved, 128);
        assert_eq!(store.state().discontinuity_sequence_high_water, 0);
        assert_eq!(store.state().last_published_sequence, None);
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_preserves_payload() {
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("nested").join("state.json");
        atomic_write_fsync(&path, b"one").expect("first write");
        atomic_write_fsync(&path, b"two").expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"two");
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp files must be renamed away");
    }
}
