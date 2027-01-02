//! Per-channel actor: one mailbox owns selection, failover, hold-back, output
//! fingerprint pinning, sequence write-ahead state and producer lifecycle while
//! HTTP handlers only read snapshots.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::config::{Settings, TranscodeMode};
use crate::domain::channel::{ChannelDefinition, ChannelKey, ChannelState};
use crate::domain::health::{
    HealthConfig, HealthTracker, SourceBackoff, SwitchDecision, SwitchGuard, SwitchReason,
};
use crate::domain::playlist::{PlaylistConfig, PlaylistRender, PlaylistWriter};
use crate::domain::source::{CandidateSource, SourceOrigin};
use crate::hls::copy_cache::{
    COPY_VERIFY_CACHE_TTL_SECONDS, CachedCopyCandidate, CopyVerifyCache, load_copy_verify_cache,
    now_unix_ms, store_copy_verify_cache,
};
use crate::hls::error::{
    ErrorClass, FailedIdlePolicy, HttpProbeResult, RetryPolicy, probe_source_http,
    read_response_limited,
};
use crate::hls::output_profile::{
    CopyFingerprint, CopyGroup, OutputFingerprint, VideoStrategy, resolve_copy_group,
};
use crate::hls::producer::{
    NormalizePipeline, ProducerConfig, ProducerEvent, ProducerHandle, ProducerProfile,
    spawn_producer,
};
use crate::hls::segment_store::SegmentStore;
use crate::hls::sequence_state::{SequenceStateStore, atomic_write_fsync, resolve_state_dir};
use crate::hls::ts_validate::{TsRequirements, decode_smoke, probe_segment, validate_ts_bytes};
use crate::secrets::{display_url, redact_text, url_hash};

/// Lightweight HTTP request counters shared between routes and snapshots.
#[derive(Debug, Default)]
pub struct HttpMetrics {
    pub playlist_requests_total: AtomicU64,
    pub playlist_503_total: AtomicU64,
    pub segment_requests_total: AtomicU64,
    pub segment_range_requests_total: AtomicU64,
    pub segment_404_total: AtomicU64,
}

/// Structured error returned by `ensure_playing`.
#[derive(Debug, Clone)]
pub enum EnsureError {
    NoCandidates,
    CapacityReached { max_streams: usize, used: usize },
    Unavailable(String),
}

/// Failure returned while waiting for the first publishable playlist.
#[derive(Debug, Clone)]
pub enum PlaylistWaitError {
    Unavailable(String),
    Timeout {
        state: ChannelState,
        last_error: Option<String>,
    },
}

/// Local runtime view of the active candidate. The `url` field is kept for
/// API compatibility but is always redacted; raw URLs/headers never leave the
/// process.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveSourceSnapshot {
    pub index: usize,
    pub id: String,
    pub url: String,
    pub url_display: String,
    pub url_hash: String,
    pub origin: SourceOrigin,
}

/// One recent automatic source switch, including both endpoint health scores.
#[derive(Debug, Clone, Serialize)]
pub struct SwitchEvent {
    pub at: String,
    pub reason: String,
    pub error_class: Option<String>,
    pub from_source: ActiveSourceSnapshot,
    pub to_source: ActiveSourceSnapshot,
    pub elapsed_ms: u64,
    pub health_before: f64,
    pub health_after: f64,
    pub same_source_retry: bool,
    pub local_error: bool,
}

/// Serializable local runtime state for one channel.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelSnapshot {
    pub key: String,
    pub name: String,
    pub category: String,
    pub state: ChannelState,
    pub profile: Option<String>,
    pub encoder: Option<String>,
    pub hardware_decode: Option<bool>,
    pub active_source: Option<ActiveSourceSnapshot>,
    pub health_score: f64,
    pub switch_count: u64,
    pub buffer_occupancy_seconds: f64,
    pub idle_remaining_seconds: f64,
    pub idle_timeout_seconds: f64,
    pub last_access_unix_ms: u64,
    pub last_error: Option<String>,
    pub last_error_class: Option<String>,
    pub last_switch_reason: Option<String>,
    pub recent_switches: Vec<SwitchEvent>,
    pub producer_pid: Option<u32>,
    pub playlist_ready: bool,
    pub media_sequence: Option<u64>,
    pub target_duration: Option<u64>,
    pub discontinuity_sequence: Option<u64>,
    pub latest_published_segment: Option<u64>,
    pub next_media_sequence: u64,
    pub playlist_revision: u64,
    // Gate A observability additions.
    pub startup_started_at: Option<String>,
    pub startup_ready_ms: Option<u64>,
    pub ready_at: Option<String>,
    pub reconnect_attempt: u32,
    pub next_retry_at: Option<String>,
    pub next_retry_in_seconds: Option<f64>,
    pub grace_remaining_ms: u64,
    pub output_fingerprint: Option<OutputFingerprint>,
    pub copy_no_failover_override: bool,
    /// Number of candidates actually verified with a matching copy
    /// fingerprint in this session (0 outside copy).
    pub copy_verified_candidates: usize,
    pub segments_published_total: u64,
    pub segments_dropped_total: u64,
    pub segments_rejected_total: u64,
    pub producer_restarts_total: u64,
    pub reconnect_total: u64,
    pub failed_idle_total: u64,
    pub recovered_total: u64,
    pub sequence_persist_fail_total: u64,
    pub sequence_regression_total: u64,
    pub playlist_requests_total: u64,
    pub playlist_503_total: u64,
    pub segment_requests_total: u64,
    pub segment_range_requests_total: u64,
    pub segment_404_total: u64,
    #[serde(skip)]
    pub playlist_body: Option<String>,
}

struct ChannelShared {
    snapshot_tx: watch::Sender<Arc<ChannelSnapshot>>,
    metrics: Arc<HttpMetrics>,
}

impl ChannelShared {
    fn snapshot(&self) -> Arc<ChannelSnapshot> {
        self.snapshot_tx.borrow().clone()
    }

    fn subscribe(&self) -> watch::Receiver<Arc<ChannelSnapshot>> {
        self.snapshot_tx.subscribe()
    }

    fn publish(&self, snapshot: ChannelSnapshot) {
        self.snapshot_tx.send_replace(Arc::new(snapshot));
    }
}

/// Cheap handle used by the registry and HTTP routes.
pub struct ChannelHandle {
    /// Immutable actor identity (canonical channel_id when available, legacy
    /// channel key otherwise). Renames/recategorization never change it.
    actor_id: String,
    shared: Arc<ChannelShared>,
    commands: mpsc::Sender<ActorCommand>,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ChannelHandle {
    /// Returns the current (mutable) catalog channel key from the snapshot.
    pub fn key(&self) -> ChannelKey {
        ChannelKey::from_trusted(self.snapshot().key.clone())
    }

    /// Returns the immutable actor identity.
    pub fn actor_id(&self) -> &str {
        &self.actor_id
    }

    /// Returns the immutable actor key used for segment filenames and state.
    pub fn actor_key(&self) -> ChannelKey {
        ChannelKey::from_trusted(self.actor_id.clone())
    }

    /// Returns the latest runtime snapshot without contacting the actor.
    pub fn snapshot(&self) -> Arc<ChannelSnapshot> {
        self.shared.snapshot()
    }

    /// Subscribes to snapshot changes.
    pub fn subscribe(&self) -> watch::Receiver<Arc<ChannelSnapshot>> {
        self.shared.subscribe()
    }

    /// Records one playlist HTTP request outcome for runtime observability.
    pub fn record_playlist_request(&self, status: u16) {
        self.shared
            .metrics
            .playlist_requests_total
            .fetch_add(1, Ordering::Relaxed);
        if status == 503 {
            self.shared
                .metrics
                .playlist_503_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one segment HTTP request outcome for runtime observability.
    pub fn record_segment_request(&self, status: u16, is_range: bool) {
        self.shared
            .metrics
            .segment_requests_total
            .fetch_add(1, Ordering::Relaxed);
        if is_range {
            self.shared
                .metrics
                .segment_range_requests_total
                .fetch_add(1, Ordering::Relaxed);
        }
        if status == 404 {
            self.shared
                .metrics
                .segment_404_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ensures a producer is running. The actor does the short capacity check
    /// and returns immediately; this never waits for ffmpeg startup.
    pub async fn ensure_playing(&self) -> Result<(), EnsureError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(ActorCommand::EnsurePlaying { reply: reply_tx })
            .await
            .map_err(|_| EnsureError::Unavailable("channel actor is not running".to_string()))?;
        reply_rx
            .await
            .map_err(|_| EnsureError::Unavailable("channel actor closed the request".to_string()))?
    }

    /// Refreshes idle state without waiting for the actor mailbox.
    pub fn touch(&self) {
        let _ = self.commands.try_send(ActorCommand::Touch);
    }

    /// Replaces the channel candidate pool in place.
    ///
    /// A running producer is never cancelled: the active source stays
    /// addressable until the session ends, while new candidates become
    /// available for failover immediately. Returns `false` if the actor has
    /// already stopped and could not accept the update.
    pub async fn update_channel(&self, channel: ChannelDefinition) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(ActorCommand::UpdateChannel {
                channel: Box::new(channel),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return false;
        }
        reply_rx.await.is_ok()
    }

    /// Waits asynchronously for a servable playlist (current session, or the
    /// grace window's last complete playlist). Never blocks longer than the
    /// supplied short HTTP wait.
    pub async fn wait_for_playlist(
        &self,
        timeout: Duration,
    ) -> Result<Arc<ChannelSnapshot>, PlaylistWaitError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut receiver = self.subscribe();
        loop {
            let snapshot = self.snapshot();
            if snapshot.playlist_body.is_some() {
                return Ok(snapshot);
            }
            if snapshot.state == ChannelState::FailedIdle {
                return Err(PlaylistWaitError::Unavailable(
                    snapshot
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "no usable source".to_string()),
                ));
            }
            match tokio::time::timeout_at(deadline, receiver.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    return Err(PlaylistWaitError::Unavailable(
                        "channel actor stopped".to_string(),
                    ));
                }
                Err(_) => {
                    let snapshot = self.snapshot();
                    if snapshot.playlist_body.is_some() {
                        return Ok(snapshot);
                    }
                    return Err(PlaylistWaitError::Timeout {
                        state: snapshot.state,
                        last_error: snapshot.last_error.clone(),
                    });
                }
            }
        }
    }

    /// Stops the actor and waits briefly for its producer to terminate.
    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(ActorCommand::Shutdown { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(4), reply_rx).await;
        }
        let join = self
            .join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(join) = join {
            let mut join = join;
            if tokio::time::timeout(Duration::from_secs(4), &mut join)
                .await
                .is_err()
            {
                join.abort();
            }
        }
    }

    /// Synchronously aborts the actor task. Used only as an RAII fallback when
    /// a catalog swap fails after some actors were already spawned and the
    /// normal async `shutdown` cleanup could not run.
    pub fn abort(&self) {
        let join = self
            .join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(join) = join {
            join.abort();
        }
    }
}

enum ActorCommand {
    EnsurePlaying {
        reply: oneshot::Sender<Result<(), EnsureError>>,
    },
    Touch,
    ProbeResult {
        generation: u64,
        result: HttpProbeResult,
    },
    /// Hot-update the channel candidate pool without interrupting a running
    /// producer or resetting sequence/grace/recovery state.
    UpdateChannel {
        channel: Box<ChannelDefinition>,
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Debug, Clone, Copy)]
struct Eviction {
    evicted_at: Instant,
    failed_grace: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingRetry {
    at: Instant,
    candidate: usize,
}

#[derive(Debug, Clone, Copy)]
struct PendingSwitch {
    at: Instant,
    reason: SwitchReason,
    class: Option<ErrorClass>,
}

#[derive(Debug, Clone)]
struct GracePlaylist {
    render: PlaylistRender,
    expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProducerStart {
    SessionStart,
    Switch,
    SameSourceRetry,
    SameSourceFallback,
}

/// Parameters needed to (re)open the per-channel sequence state store after a
/// transient failure at actor startup. Saving these lets the actor retry with
/// backoff instead of remaining permanently blocked while serving.
#[derive(Debug, Clone)]
struct SequenceOpenParams {
    state_dir: PathBuf,
    legacy_channel_key: String,
    reservation_block: u64,
}

const SEQUENCE_REOPEN_INITIAL_BACKOFF_MS: u64 = 1_000;
const SEQUENCE_REOPEN_MAX_BACKOFF_MS: u64 = 30_000;

fn sequence_reopen_backoff(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(5);
    let millis = SEQUENCE_REOPEN_INITIAL_BACKOFF_MS.saturating_mul(1u64 << shift);
    Duration::from_millis(millis.min(SEQUENCE_REOPEN_MAX_BACKOFF_MS))
}

pub(crate) async fn spawn_channel_actor(
    channel: ChannelDefinition,
    actor_id: String,
    settings: Arc<Settings>,
    producer_config: ProducerConfig,
    budget: Arc<Semaphore>,
    segments: SegmentStore,
) -> anyhow::Result<Arc<ChannelHandle>> {
    let key = channel.key.clone();
    let legacy_channel_key = key.as_str().to_string();
    let actor_key = ChannelKey::from_trusted(actor_id.clone());
    let channel_dir = channel_dir(&producer_config.runtime_dir, &actor_key);
    let segments_dir = channel_dir.join("segments");
    tokio::fs::create_dir_all(&segments_dir).await?;

    // Sequence state is keyed by immutable actor identity (canonical
    // channel_id), never by the mutable channel key.
    let state_dir = resolve_state_dir(&producer_config.runtime_dir, settings.state_dir.as_deref());
    let sequence_open = SequenceOpenParams {
        state_dir: state_dir.clone(),
        legacy_channel_key: legacy_channel_key.clone(),
        reservation_block: settings.sequence_reservation_block,
    };
    let sequence_store = if settings.persist_sequence_state {
        match SequenceStateStore::open_with_legacy(
            &state_dir,
            &actor_id,
            Some(&legacy_channel_key),
            settings.sequence_reservation_block,
        ) {
            Ok(store) => Some(store),
            Err(error) => {
                warn!(
                    channel = %key,
                    actor_id = %actor_id,
                    state_dir = %state_dir.display(),
                    %error,
                    "cannot open sequence state store; publication is blocked and the actor will retry with backoff"
                );
                None
            }
        }
    } else {
        None
    };

    let (next_media_seq, disc_high_water, had_previous_session) = match &sequence_store {
        Some(store) => {
            let state = store.state();
            // Corrupt/backup recovery always carries positive history; only a
            // truly first start (no prior state evidence) begins at 0.
            let recovered = state.has_history() || store.corrupt_recovered();
            let next = if recovered {
                state.next_media_seq_reserved
            } else {
                0
            };
            (next, state.discontinuity_sequence_high_water, recovered)
        }
        None => (0, 0, false),
    };

    let initial = empty_snapshot(&channel, &settings, next_media_seq);
    let (snapshot_tx, _) = watch::channel(Arc::new(initial));
    let shared = Arc::new(ChannelShared {
        snapshot_tx,
        metrics: Arc::new(HttpMetrics::default()),
    });
    let (command_tx, command_rx) = mpsc::channel(128);
    let (event_tx, event_rx) = mpsc::channel(128);

    let actor = ChannelActor::new(
        channel,
        actor_id.clone(),
        settings,
        producer_config,
        budget,
        segments,
        event_tx,
        command_tx.clone(),
        command_rx,
        event_rx,
        shared.clone(),
        sequence_store,
        sequence_open,
        next_media_seq,
        disc_high_water,
        had_previous_session,
    );
    let join = tokio::spawn(actor.run());

    Ok(Arc::new(ChannelHandle {
        actor_id,
        shared,
        commands: command_tx,
        join: Mutex::new(Some(join)),
    }))
}

fn empty_snapshot(
    channel: &ChannelDefinition,
    settings: &Settings,
    next_media_sequence: u64,
) -> ChannelSnapshot {
    ChannelSnapshot {
        key: channel.key.as_str().to_string(),
        name: channel.name.clone(),
        category: channel.category.clone(),
        state: ChannelState::Idle,
        profile: None,
        encoder: None,
        hardware_decode: None,
        active_source: None,
        health_score: 0.0,
        switch_count: 0,
        buffer_occupancy_seconds: 0.0,
        idle_remaining_seconds: 0.0,
        idle_timeout_seconds: settings.idle_seconds,
        last_access_unix_ms: unix_millis(),
        last_error: None,
        last_error_class: None,
        last_switch_reason: None,
        recent_switches: Vec::new(),
        producer_pid: None,
        playlist_ready: false,
        media_sequence: None,
        target_duration: None,
        discontinuity_sequence: None,
        latest_published_segment: None,
        next_media_sequence,
        playlist_revision: 0,
        startup_started_at: None,
        startup_ready_ms: None,
        ready_at: None,
        reconnect_attempt: 0,
        next_retry_at: None,
        next_retry_in_seconds: None,
        grace_remaining_ms: 0,
        output_fingerprint: None,
        copy_no_failover_override: false,
        copy_verified_candidates: 0,
        segments_published_total: 0,
        segments_dropped_total: 0,
        segments_rejected_total: 0,
        producer_restarts_total: 0,
        reconnect_total: 0,
        failed_idle_total: 0,
        recovered_total: 0,
        sequence_persist_fail_total: 0,
        sequence_regression_total: 0,
        playlist_requests_total: 0,
        playlist_503_total: 0,
        segment_requests_total: 0,
        segment_range_requests_total: 0,
        segment_404_total: 0,
        playlist_body: None,
    }
}

struct ChannelActor {
    channel: ChannelDefinition,
    /// Immutable actor identity used for sequence state, segment URIs and
    /// actor reuse across catalog renames/recategorization.
    actor_id: String,
    /// Latest candidate pool from the catalog (never contains retained
    /// in-flight sources omitted by a newer generation).
    catalog_candidates: Vec<crate::domain::source::CandidateSource>,
    settings: Arc<Settings>,
    producer_config: ProducerConfig,
    budget: Arc<Semaphore>,
    segments: SegmentStore,
    event_tx: mpsc::Sender<ProducerEvent>,
    command_tx: mpsc::Sender<ActorCommand>,
    command_rx: mpsc::Receiver<ActorCommand>,
    event_rx: mpsc::Receiver<ProducerEvent>,
    shared: Arc<ChannelShared>,
    channel_dir: PathBuf,
    segments_dir: PathBuf,

    state: ChannelState,
    last_access: Instant,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    current_producer: Option<ProducerHandle>,
    retired_producers: Vec<ProducerHandle>,
    retired_generations: HashSet<u64>,
    generation: u64,
    active_candidate: Option<usize>,
    previous_candidate: Option<usize>,
    backoffs: Vec<SourceBackoff>,
    health: Option<HealthTracker>,
    switch_guard: SwitchGuard,
    switch_count: u64,
    last_switch_reason: Option<String>,
    recent_switches: VecDeque<SwitchEvent>,
    active_source_started_at: Option<Instant>,
    last_error: Option<String>,
    last_error_class: Option<ErrorClass>,
    producer_pid: Option<u32>,

    // Session output pin.
    video_strategy: VideoStrategy,
    normalize_pipeline: NormalizePipeline,
    output_fingerprint: OutputFingerprint,
    copy_group: Option<CopyGroup>,
    session_copy_fingerprint: Option<CopyFingerprint>,
    copy_no_failover_override: bool,
    /// Candidate indices actually verified with a matching copy fingerprint
    /// (pre-verified copy group + runtime first-segment verification).
    verified_copy_candidates: HashSet<usize>,
    copy_verify_inflight: Arc<AtomicBool>,
    auto_copy_fallback_used: bool,
    hw_decode_fallback_used: bool,
    session_visible: bool,
    had_previous_session: bool,
    recovering_from_failed_idle: bool,

    // Playlist and sequence state.
    playlist: PlaylistWriter,
    last_render: Option<PlaylistRender>,
    last_written_playlist: Option<String>,
    grace_playlist: Option<GracePlaylist>,
    grace_deadline: Option<Instant>,
    next_media_seq: u64,
    pending_discontinuity: bool,
    disc_high_water: u64,
    sequence_store: Option<SequenceStateStore>,
    sequence_open: SequenceOpenParams,
    persist_blocked: bool,
    persist_retry_at: Option<Instant>,
    sequence_reopen_attempts: u32,
    sequence_persist_fail_total: u64,
    sequence_regression_total: u64,

    // Attempt / validation.
    attempt_had_segment: bool,
    attempt_progressed: bool,
    attempt_started_at: Option<Instant>,
    probe_issued_generation: Option<u64>,
    probe_deadline: Option<Instant>,
    producer_pts_cursor: Option<(u64, f64)>,
    last_segment_completed_at: Option<Instant>,
    switching_target: Option<(usize, u64)>,
    evicted_files: HashMap<u64, Eviction>,
    attempt_dirs: HashMap<u64, PathBuf>,
    tried_in_round: HashSet<usize>,

    // Recovery.
    recovery_started_at: Option<Instant>,
    reconnect_attempt: u32,
    same_source_retries_used: u32,
    pending_retry: Option<PendingRetry>,
    pending_switch: Option<PendingSwitch>,
    failed_idle_attempts: u32,
    next_retry_at: Option<Instant>,
    last_switch_at: Option<Instant>,

    // Observability.
    startup_started_at: Option<Instant>,
    startup_started_wall: Option<SystemTime>,
    startup_ready_ms: Option<u64>,
    ready_at_wall: Option<SystemTime>,
    segments_published_total: u64,
    segments_dropped_total: u64,
    segments_rejected_total: u64,
    producer_restarts_total: u64,
    reconnect_total: u64,
    failed_idle_total: u64,
    recovered_total: u64,
}

impl ChannelActor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        channel: ChannelDefinition,
        actor_id: String,
        settings: Arc<Settings>,
        producer_config: ProducerConfig,
        budget: Arc<Semaphore>,
        segments: SegmentStore,
        event_tx: mpsc::Sender<ProducerEvent>,
        command_tx: mpsc::Sender<ActorCommand>,
        command_rx: mpsc::Receiver<ActorCommand>,
        event_rx: mpsc::Receiver<ProducerEvent>,
        shared: Arc<ChannelShared>,
        sequence_store: Option<SequenceStateStore>,
        sequence_open: SequenceOpenParams,
        next_media_seq: u64,
        disc_high_water: u64,
        had_previous_session: bool,
    ) -> Self {
        let catalog_candidates = channel.candidates.clone();
        let actor_key = ChannelKey::from_trusted(actor_id.clone());
        let channel_dir = channel_dir(&producer_config.runtime_dir, &actor_key);
        let segments_dir = channel_dir.join("segments");
        let switch_guard = SwitchGuard::new(
            settings.switch_cooldown_seconds,
            settings.max_auto_switches,
            settings.auto_switch_window_seconds,
        );
        let backoffs = (0..channel.candidates.len())
            .map(|_| SourceBackoff::default())
            .collect();
        // Auto copy selection is decided synchronously at session start from
        // the persistent verified-fingerprint cache; an initial actor snapshot
        // must never claim copy before that check.
        let (video_strategy, copy_group, copy_no_failover_override) = match settings.transcode_mode
        {
            TranscodeMode::Copy => (
                VideoStrategy::Copy,
                resolve_copy_group(&channel.candidates, settings.copy_min_verified_candidates),
                channel.candidates.len() < 2,
            ),
            TranscodeMode::Auto | TranscodeMode::Normalize => {
                (VideoStrategy::Normalize, None, false)
            }
        };
        let output_fingerprint = OutputFingerprint::normalize(&settings, &channel.candidates);
        let persist_blocked = settings.persist_sequence_state && sequence_store.is_none();
        let normalize_pipeline = producer_config.normalize_pipeline;
        let mut actor = Self {
            channel,
            actor_id,
            catalog_candidates,
            settings,
            producer_config,
            budget,
            segments,
            event_tx,
            command_tx,
            command_rx,
            event_rx,
            shared,
            channel_dir,
            segments_dir,
            state: ChannelState::Idle,
            last_access: Instant::now(),
            permit: None,
            current_producer: None,
            retired_producers: Vec::new(),
            retired_generations: HashSet::new(),
            generation: 0,
            active_candidate: None,
            previous_candidate: None,
            backoffs,
            health: None,
            switch_guard,
            switch_count: 0,
            last_switch_reason: None,
            recent_switches: VecDeque::new(),
            active_source_started_at: None,
            last_error: None,
            last_error_class: None,
            producer_pid: None,
            video_strategy,
            normalize_pipeline,
            output_fingerprint,
            copy_group,
            session_copy_fingerprint: None,
            copy_no_failover_override,
            verified_copy_candidates: HashSet::new(),
            copy_verify_inflight: Arc::new(AtomicBool::new(false)),
            auto_copy_fallback_used: false,
            hw_decode_fallback_used: false,
            session_visible: false,
            had_previous_session,
            recovering_from_failed_idle: false,
            playlist: PlaylistWriter::new(PlaylistConfig {
                channel_key: String::new(),
                segment_seconds: 1.0,
                holdback_seconds: 0.0,
                startup_holdback_seconds: None,
                startup_min_segments: 1,
                startup_min_publishable_segments: 1,
                window_seconds: 60.0,
            }),
            last_render: None,
            last_written_playlist: None,
            grace_playlist: None,
            grace_deadline: None,
            next_media_seq,
            pending_discontinuity: false,
            disc_high_water,
            sequence_store,
            sequence_open,
            persist_blocked,
            persist_retry_at: None,
            sequence_reopen_attempts: 0,
            sequence_persist_fail_total: 0,
            sequence_regression_total: 0,
            attempt_had_segment: false,
            attempt_progressed: false,
            attempt_started_at: None,
            probe_issued_generation: None,
            probe_deadline: None,
            producer_pts_cursor: None,
            last_segment_completed_at: None,
            switching_target: None,
            evicted_files: HashMap::new(),
            attempt_dirs: HashMap::new(),
            tried_in_round: HashSet::new(),
            recovery_started_at: None,
            reconnect_attempt: 0,
            same_source_retries_used: 0,
            pending_retry: None,
            pending_switch: None,
            failed_idle_attempts: 0,
            next_retry_at: None,
            last_switch_at: None,
            startup_started_at: None,
            startup_started_wall: None,
            startup_ready_ms: None,
            ready_at_wall: None,
            segments_published_total: 0,
            segments_dropped_total: 0,
            segments_rejected_total: 0,
            producer_restarts_total: 0,
            reconnect_total: 0,
            failed_idle_total: 0,
            recovered_total: 0,
        };
        actor.playlist = actor.new_playlist();
        actor
    }

    fn new_playlist(&self) -> PlaylistWriter {
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            // Segment URIs follow the immutable actor identity so a catalog
            // rename/recategorization never invalidates already-published
            // segment URLs or the segment index.
            channel_key: self.actor_id.clone(),
            segment_seconds: self.settings.segment_seconds,
            holdback_seconds: self.settings.holdback_seconds,
            startup_holdback_seconds: Some(self.settings.startup_holdback_seconds),
            startup_min_segments: self.settings.startup_min_segments,
            startup_min_publishable_segments: self.settings.startup_min_publishable_segments,
            window_seconds: self.settings.playlist_window_seconds,
        });
        writer.restore_sequences(self.next_media_seq, self.disc_high_water);
        writer
    }

    async fn run(mut self) {
        let mut tick = tokio::time::interval(Duration::from_millis(
            self.settings.poll_interval_ms.max(50),
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                command = self.command_rx.recv() => {
                    match command {
                        Some(ActorCommand::EnsurePlaying { reply }) => {
                            let result = self.ensure_playing().await;
                            let _ = reply.send(result);
                        }
                        Some(ActorCommand::Touch) => {
                            self.last_access = Instant::now();
                            self.publish_snapshot();
                        }
                        Some(ActorCommand::ProbeResult { generation, result }) => {
                            self.handle_probe_result(generation, result).await;
                        }
                        Some(ActorCommand::UpdateChannel { channel, reply }) => {
                            self.apply_channel_update(*channel);
                            let _ = reply.send(());
                        }
                        Some(ActorCommand::Shutdown { reply }) => {
                            self.stop_session(true).await;
                            let _ = reply.send(());
                            break;
                        }
                        None => {
                            self.stop_session(true).await;
                            break;
                        }
                    }
                }
                event = self.event_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_producer_event(event).await;
                    }
                }
                _ = tick.tick() => {
                    self.on_tick().await;
                }
            }
        }
    }

    async fn ensure_playing(&mut self) -> Result<(), EnsureError> {
        let now = Instant::now();
        self.last_access = now;

        if matches!(
            self.state,
            ChannelState::Starting
                | ChannelState::Buffering
                | ChannelState::Playing
                | ChannelState::Switching
        ) {
            self.publish_snapshot();
            return Ok(());
        }
        if self.state == ChannelState::Stopping {
            self.stop_session(false).await;
        }
        if self.channel.candidates.is_empty() {
            self.state = ChannelState::FailedIdle;
            self.last_error = Some("no candidates loaded for channel".to_string());
            self.last_error_class = None;
            self.publish_snapshot();
            return Err(EnsureError::NoCandidates);
        }
        if self.state == ChannelState::FailedIdle
            && self.next_retry_at.is_some_and(|at| Instant::now() < at)
        {
            // FailedIdle background retry is not due yet: return immediately so
            // the HTTP layer can serve the grace playlist or a short 503.
            self.publish_snapshot();
            return Ok(());
        }

        self.acquire_and_start_session(now).await
    }

    async fn acquire_and_start_session(&mut self, now: Instant) -> Result<(), EnsureError> {
        let was_failed_idle = self.state == ChannelState::FailedIdle;
        let permit = match self.budget.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                let used = self
                    .settings
                    .max_streams
                    .saturating_sub(self.budget.available_permits());
                return Err(EnsureError::CapacityReached {
                    max_streams: self.settings.max_streams,
                    used,
                });
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(EnsureError::Unavailable(
                    "producer budget semaphore is closed".to_string(),
                ));
            }
        };
        self.permit = Some(permit);
        self.prepare_session_plan();
        self.begin_session(now, was_failed_idle);
        let initial_index = self.choose_initial_candidate(now);
        self.spawn_producer_for(initial_index, now, ProducerStart::SessionStart)
            .await;
        self.publish_snapshot();
        Ok(())
    }

    /// Returns the key used for segment filenames/index entries. It is the
    /// immutable actor identity, never the mutable channel key.
    fn segment_key(&self) -> ChannelKey {
        ChannelKey::from_trusted(self.actor_id.clone())
    }

    /// Resolves the session output plan without ever waiting on network or
    /// ffprobe work.
    ///
    /// In `auto` mode, `copy` is selected only when a fresh persistent cache
    /// already proves at least two metadata-eligible candidates share the same
    /// actual copy fingerprint. On a cache miss, stale/insufficient cache, or
    /// mismatch, this session immediately normalizes and a bounded background
    /// task verifies candidates for a later session.
    ///
    /// Explicit `transcode_mode=copy` remains an operator override and does
    /// not depend on the verification cache.
    fn prepare_session_plan(&mut self) {
        self.refresh_session_plan();
        self.verified_copy_candidates.clear();

        if self.settings.transcode_mode != TranscodeMode::Auto {
            return;
        }

        let required = self.settings.copy_min_verified_candidates.max(2);
        let metadata_group = resolve_copy_group(
            &self.channel.candidates,
            self.settings.copy_min_verified_candidates,
        );
        let state_dir = resolve_state_dir(
            &self.producer_config.runtime_dir,
            self.settings.state_dir.as_deref(),
        );
        let cache = load_copy_verify_cache(&state_dir, &self.actor_id)
            .filter(|cache| cache.is_fresh(now_unix_ms(), COPY_VERIFY_CACHE_TTL_SECONDS));

        if let (Some(metadata_group), Some(cache)) = (metadata_group.as_ref(), cache.as_ref())
            && let Some((group, verified_indices)) = cached_copy_group(
                &self.channel.candidates,
                &metadata_group.candidate_indices,
                cache,
                required,
            )
        {
            self.video_strategy = VideoStrategy::Copy;
            self.copy_group = Some(group);
            self.verified_copy_candidates = verified_indices.into_iter().collect();
            self.copy_no_failover_override = false;
            return;
        }

        // Cache missing/stale/insufficient: this session normalizes right away.
        self.video_strategy = VideoStrategy::Normalize;
        self.copy_group = None;
        self.copy_no_failover_override = false;

        if let Some(metadata_group) = metadata_group {
            let candidate_indices = metadata_group.candidate_indices;
            if candidate_indices.len() >= required {
                self.spawn_copy_verification(candidate_indices, required, state_dir);
            }
        }
    }

    /// Recomputes the conservative session output plan from the current
    /// candidate pool. `prepare_session_plan` upgrades `auto` to `copy` only
    /// after a fresh persistent actual-fingerprint cache proves a group.
    fn refresh_session_plan(&mut self) {
        self.normalize_pipeline = self.producer_config.normalize_pipeline;
        self.output_fingerprint =
            OutputFingerprint::normalize(&self.settings, &self.channel.candidates);
        let (video_strategy, copy_group, copy_no_failover_override) =
            match self.settings.transcode_mode {
                TranscodeMode::Copy => (
                    VideoStrategy::Copy,
                    resolve_copy_group(
                        &self.channel.candidates,
                        self.settings.copy_min_verified_candidates,
                    ),
                    self.channel.candidates.len() < 2,
                ),
                TranscodeMode::Auto | TranscodeMode::Normalize => {
                    (VideoStrategy::Normalize, None, false)
                }
            };
        self.video_strategy = video_strategy;
        self.copy_group = copy_group;
        self.copy_no_failover_override = copy_no_failover_override;
    }

    /// Schedules a bounded background verification for a future session.
    /// Only one verification per actor can be in flight at a time; the task is
    /// detached from the actor mailbox so slow upstreams cannot delay `/hls`.
    fn spawn_copy_verification(
        &self,
        candidate_indices: Vec<usize>,
        required: usize,
        state_dir: PathBuf,
    ) {
        if self
            .copy_verify_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let actor_id = self.actor_id.clone();
        let candidates = self.channel.candidates.clone();
        let verify_dir = self.producer_config.runtime_dir.join("copy-verify");
        let ffprobe_path = self.producer_config.ffprobe_path.clone();
        let output_fingerprint = self.output_fingerprint.clone();
        let total_budget =
            Duration::from_secs_f64(self.settings.upstream_read_timeout_seconds.clamp(2.0, 5.0));
        let inflight = Arc::clone(&self.copy_verify_inflight);
        tokio::spawn(async move {
            verify_copy_group_background(
                actor_id,
                candidates,
                candidate_indices,
                required,
                state_dir,
                verify_dir,
                ffprobe_path,
                output_fingerprint,
                total_budget,
                inflight,
            )
            .await;
        });
    }

    /// Classifies an `upstream_http` ffmpeg failure with one independent
    /// HTTP/HLS probe. Permanent 4xx/TLS errors return a non-retryable class
    /// so the same source is never retried; a healthy or transient probe keeps
    /// the retryable classification.
    async fn resolve_upstream_http_class(&mut self, current: Option<usize>) -> ErrorClass {
        let Some(index) = current else {
            return ErrorClass::UpstreamHttp;
        };
        let Some(candidate) = self.channel.candidates.get(index).cloned() else {
            return ErrorClass::UpstreamHttp;
        };
        let timeout =
            Duration::from_secs_f64(self.settings.upstream_read_timeout_seconds.clamp(1.0, 3.0));
        let result = probe_source_http(&candidate.url, &candidate.headers, timeout).await;
        match result.class {
            Some(probe_class) => {
                self.last_error = Some(redact_text(&format!(
                    "independent HTTP probe classified upstream failure: {}",
                    probe_class.as_str()
                )));
                probe_class
            }
            None => ErrorClass::UpstreamHttp,
        }
    }

    fn apply_channel_update(&mut self, channel: ChannelDefinition) {
        // The registry matches actors by immutable actor_id (canonical
        // channel_id); a mutable channel key / name / category change updates
        // the same actor in place and keeps sequence/grace/recovery state.
        let old_candidates = std::mem::take(&mut self.channel.candidates);
        let new_candidates = channel.candidates;
        if channel.key != self.channel.key {
            info!(
                actor_id = %self.actor_id,
                old_key = %self.channel.key,
                new_key = %channel.key,
                "channel identity key changed; updating actor in place"
            );
        }
        self.channel.key = channel.key;
        self.channel.name = channel.name;
        self.channel.category = channel.category;
        self.catalog_candidates = new_candidates;

        let session_active = self.state.is_capacity_user();
        let mut working = self.catalog_candidates.clone();
        if session_active {
            // Keep the active and in-flight switching sources addressable even
            // if the new catalog pruned them; the producer keeps running until
            // the session ends and they are dropped from the next session.
            let mut in_flight = Vec::new();
            if let Some(index) = self.active_candidate {
                in_flight.push(index);
            }
            if let Some((index, _)) = self.switching_target {
                in_flight.push(index);
            }
            for index in in_flight {
                if let Some(source) = old_candidates.get(index)
                    && !working.iter().any(|candidate| candidate.id == source.id)
                {
                    working.push(source.clone());
                }
            }
        }
        let working_for_lookup = working.clone();
        let remap = |old_index: Option<usize>| -> Option<usize> {
            old_index
                .and_then(|index| old_candidates.get(index))
                .and_then(|source| {
                    working_for_lookup
                        .iter()
                        .position(|candidate| candidate.id == source.id)
                })
        };

        // Preserve per-source backoff state keyed by candidate id.
        let mut backoffs = vec![SourceBackoff::default(); working.len()];
        for (new_index, candidate) in working.iter().enumerate() {
            if let Some(old_index) = old_candidates.iter().position(|old| old.id == candidate.id) {
                backoffs[new_index] = self.backoffs.get(old_index).cloned().unwrap_or_default();
            }
        }
        self.channel.candidates = working;
        self.backoffs = backoffs;

        self.active_candidate = remap(self.active_candidate);
        self.previous_candidate = remap(self.previous_candidate);
        self.switching_target = self.switching_target.and_then(|(index, min_sequence)| {
            remap(Some(index)).map(|new_index| (new_index, min_sequence))
        });
        self.pending_retry = self.pending_retry.and_then(|retry| {
            remap(Some(retry.candidate)).map(|candidate| PendingRetry { candidate, ..retry })
        });
        self.tried_in_round = self
            .tried_in_round
            .iter()
            .filter_map(|index| remap(Some(*index)))
            .collect();
        self.verified_copy_candidates = self
            .verified_copy_candidates
            .iter()
            .filter_map(|index| remap(Some(*index)))
            .collect();
        if let Some(group) = &self.copy_group {
            let remapped: Vec<usize> = group
                .candidate_indices
                .iter()
                .filter_map(|index| remap(Some(*index)))
                .collect();
            self.copy_group = Some(CopyGroup {
                candidate_indices: remapped,
                fingerprint: group.fingerprint.clone(),
            });
        }

        if !session_active {
            // Idle/FailedIdle: plan the next session from the new pool. Grace
            // playlist, FailedIdle retry countdown and sequence state are
            // deliberately preserved.
            self.verified_copy_candidates.clear();
            self.refresh_session_plan();
        }
        self.publish_snapshot();
    }

    /// Drops any in-flight source retained only for the finished session so
    /// the next session starts from the latest catalog pool.
    fn restore_catalog_candidates(&mut self) {
        let old_candidates = std::mem::take(&mut self.channel.candidates);
        let same_pool = old_candidates.len() == self.catalog_candidates.len()
            && old_candidates
                .iter()
                .zip(&self.catalog_candidates)
                .all(|(left, right)| left.id == right.id);
        if !same_pool {
            self.channel.candidates = self.catalog_candidates.clone();
            let mut backoffs = vec![SourceBackoff::default(); self.channel.candidates.len()];
            for (index, candidate) in self.channel.candidates.iter().enumerate() {
                if let Some(old_index) =
                    old_candidates.iter().position(|old| old.id == candidate.id)
                {
                    backoffs[index] = self.backoffs.get(old_index).cloned().unwrap_or_default();
                }
            }
            self.backoffs = backoffs;
            if let Some(group) = &self.copy_group {
                let remapped: Vec<usize> = group
                    .candidate_indices
                    .iter()
                    .filter_map(|index| {
                        old_candidates.get(*index).and_then(|source| {
                            self.channel
                                .candidates
                                .iter()
                                .position(|candidate| candidate.id == source.id)
                        })
                    })
                    .collect();
                self.copy_group = Some(CopyGroup {
                    candidate_indices: remapped,
                    fingerprint: group.fingerprint.clone(),
                });
            }
        } else {
            self.channel.candidates = old_candidates;
        }
        // The session ended: no previous candidate index survives into the
        // next session or FailedIdle recovery round.
        self.previous_candidate = None;
    }

    fn begin_session(&mut self, now: Instant, recovering_from_failed_idle: bool) {
        self.session_copy_fingerprint = None;
        self.auto_copy_fallback_used = false;
        self.hw_decode_fallback_used = false;
        self.session_visible = false;
        self.recovering_from_failed_idle = recovering_from_failed_idle;
        self.active_candidate = None;
        self.previous_candidate = None;
        self.health = None;
        self.producer_pid = None;
        self.last_error = None;
        self.switching_target = None;
        self.tried_in_round.clear();
        self.pending_retry = None;
        self.pending_switch = None;
        self.same_source_retries_used = 0;
        self.reconnect_attempt = 0;
        self.recovery_started_at = None;
        self.attempt_had_segment = false;
        self.attempt_progressed = false;
        self.probe_issued_generation = None;
        self.probe_deadline = None;
        self.producer_pts_cursor = None;
        self.last_segment_completed_at = None;
        self.startup_started_at = Some(now);
        self.startup_started_wall = Some(SystemTime::now());
        self.startup_ready_ms = None;
        self.ready_at_wall = None;
        self.pending_discontinuity = self.settings.discontinuity_on_session_start
            && (self.had_previous_session || self.next_media_seq > 0 || self.disc_high_water > 0);
        // Keep the previous session's playlist as a short grace window if the
        // failure path already captured it; reset the writer for the new session.
        if !recovering_from_failed_idle {
            self.grace_playlist = None;
            self.grace_deadline = None;
        }
        self.last_render = None;
        self.last_written_playlist = None;
        self.playlist = self.new_playlist();
        self.mark_all_segments_evicted(now, recovering_from_failed_idle);
    }

    fn choose_initial_candidate(&self, now: Instant) -> usize {
        if let Some(group) = &self.copy_group
            && self.video_strategy == VideoStrategy::Copy
        {
            if let Some(index) = group
                .candidate_indices
                .iter()
                .copied()
                .find(|index| !self.backoffs[*index].is_frozen(now))
            {
                return index;
            }
        }
        self.backoffs
            .iter()
            .enumerate()
            .find(|(_, backoff)| !backoff.is_frozen(now))
            .map_or(0, |(index, _)| index)
    }

    fn choose_failed_idle_candidate(&self) -> usize {
        let candidates: Vec<usize> = if let Some(group) = &self.copy_group
            && self.video_strategy == VideoStrategy::Copy
            && self.settings.transcode_mode == TranscodeMode::Auto
        {
            group.candidate_indices.clone()
        } else {
            (0..self.channel.candidates.len()).collect()
        };
        candidates
            .into_iter()
            .min_by_key(|index| (self.backoffs[*index].consecutive_failures(), *index))
            .unwrap_or(0)
    }

    fn candidate_switch_compatible(&self, index: usize) -> bool {
        if index >= self.channel.candidates.len() {
            return false;
        }
        if self.session_visible && self.video_strategy == VideoStrategy::Copy {
            if let Some(group) = &self.copy_group
                && !group.candidate_indices.contains(&index)
            {
                return false;
            }
            if let Some(expected) = &self.session_copy_fingerprint
                && let Some(metadata) =
                    CopyFingerprint::from_source_metadata(&self.channel.candidates[index].metadata)
                && !metadata.compatible_with(expected)
            {
                return false;
            }
        }
        true
    }

    fn select_next_untried(&self, now: Instant, current: usize) -> Option<usize> {
        let count = self.channel.candidates.len();
        if count < 2 {
            return None;
        }
        for offset in 1..=count {
            let index = (current + offset) % count;
            if index != current
                && !self.tried_in_round.contains(&index)
                && self.candidate_switch_compatible(index)
                && !self.backoffs[index].is_frozen(now)
            {
                return Some(index);
            }
        }
        // Hard failures bypass cooldown: second pass ignores the freeze window
        // but still respects the per-round "tried once" set.
        for offset in 1..=count {
            let index = (current + offset) % count;
            if index != current
                && !self.tried_in_round.contains(&index)
                && self.candidate_switch_compatible(index)
            {
                return Some(index);
            }
        }
        None
    }

    async fn spawn_producer_for(&mut self, index: usize, now: Instant, start: ProducerStart) {
        let Some(source) = self.channel.candidates.get(index).cloned() else {
            self.fail_session(now, ErrorClass::Unknown, SwitchReason::SourceError)
                .await;
            return;
        };
        self.generation = self.generation.saturating_add(1);
        let generation = self.generation;
        let attempt_dir = self
            .producer_config
            .runtime_dir
            .join("hls")
            .join(&self.actor_id)
            .join(format!("attempt-{generation}-source-{index}"));
        self.attempt_dirs.insert(generation, attempt_dir);

        let handle = spawn_producer(
            generation,
            &self.actor_id,
            index,
            &source,
            &self.producer_config,
            ProducerProfile {
                video_strategy: self.video_strategy,
                normalize_pipeline: self.normalize_pipeline,
                output: self.output_fingerprint.clone(),
            },
            self.event_tx.clone(),
        );
        self.current_producer = Some(handle);
        self.active_candidate = Some(index);
        self.active_source_started_at = Some(now);
        self.health = Some(HealthTracker::new(
            now,
            HealthConfig {
                segment_seconds: self.settings.segment_seconds,
                warmup_seconds: self.settings.warmup_seconds,
                window_seconds: self.settings.health_window_seconds,
                first_segment_timeout_seconds: self.settings.first_segment_timeout_seconds,
                stall_timeout_seconds: self.settings.stall_timeout_seconds,
                holdback_seconds: self.settings.holdback_seconds,
            },
        ));
        self.producer_pid = None;
        self.attempt_had_segment = false;
        self.attempt_progressed = false;
        self.attempt_started_at = Some(now);
        self.probe_issued_generation = None;
        let lazy_wait = (self.settings.first_segment_timeout_seconds / 3.0).clamp(0.0, 2.0);
        self.probe_deadline = Some(now + Duration::from_secs_f64(lazy_wait));
        self.last_segment_completed_at = None;
        self.producer_pts_cursor = None;

        match start {
            ProducerStart::SessionStart => {
                self.state = ChannelState::Starting;
            }
            ProducerStart::Switch | ProducerStart::SameSourceRetry => {
                self.state = ChannelState::Switching;
                self.pending_discontinuity = true;
                self.switching_target = Some((index, self.next_media_seq));
            }
            ProducerStart::SameSourceFallback => {
                self.pending_discontinuity = true;
                if self.session_visible {
                    self.state = ChannelState::Switching;
                    self.switching_target = Some((index, self.next_media_seq));
                } else {
                    self.state = ChannelState::Starting;
                }
            }
        }
        if start != ProducerStart::SessionStart {
            self.producer_restarts_total = self.producer_restarts_total.saturating_add(1);
        }

        let profile = self.video_strategy.as_str();
        let encoder = match self.video_strategy {
            VideoStrategy::Copy => "copy",
            VideoStrategy::Normalize => self.normalize_pipeline.ffmpeg_name(),
        };
        let pipeline = match self.video_strategy {
            VideoStrategy::Copy => "copy",
            VideoStrategy::Normalize => self.normalize_pipeline.pipeline_name(),
        };
        let hardware_decode = match self.video_strategy {
            VideoStrategy::Copy => None,
            VideoStrategy::Normalize => Some(self.normalize_pipeline.hardware_decode()),
        };
        info!(
            channel = %self.channel.key,
            name = %self.channel.name,
            candidate = index,
            source_id = %source.id,
            generation,
            profile,
            encoder,
            pipeline,
            hardware_decode,
            start = ?start,
            "starting ffmpeg producer"
        );
    }

    async fn handle_producer_event(&mut self, event: ProducerEvent) {
        let now = Instant::now();
        match event {
            ProducerEvent::Started { generation, pid } => {
                if self.is_current_generation(generation) && self.state.is_capacity_user() {
                    self.producer_pid = pid;
                    self.publish_snapshot();
                }
            }
            ProducerEvent::SegmentReady {
                generation,
                path,
                duration,
                bytes,
                completed_at,
            } => {
                if !self.is_current_generation(generation) || !self.state.is_capacity_user() {
                    return;
                }
                let Some(candidate_index) = self.active_candidate else {
                    return;
                };
                self.accept_segment(candidate_index, path, duration, bytes, completed_at, now)
                    .await;
            }
            ProducerEvent::Progress {
                generation,
                out_time_us,
            } => {
                if self.is_current_generation(generation) && self.state.is_capacity_user() {
                    self.attempt_progressed = true;
                    if let Some(health) = self.health.as_mut() {
                        health.record_progress(now, out_time_us);
                    }
                }
            }
            ProducerEvent::Error {
                generation,
                class,
                immediate,
                retryable: _,
                message,
            } => {
                if !self.is_current_generation(generation)
                    || !self.state.is_capacity_user()
                    || self.current_producer.is_none()
                {
                    return;
                }
                self.last_error = Some(redact_text(&message));
                self.last_error_class = Some(class);
                if class.is_local() {
                    // Local pipeline/spawn errors never count against source
                    // health.
                    if self.try_pipeline_fallback(now).await {
                        return;
                    }
                    self.publish_snapshot();
                    return;
                }
                if immediate {
                    self.on_attempt_failure(
                        now,
                        class,
                        SwitchReason::SourceError,
                        self.attempt_had_segment,
                    )
                    .await;
                    return;
                }
                if let Some(health) = self.health.as_mut() {
                    health.record_error(now, false);
                }
                self.publish_snapshot();
            }
            ProducerEvent::PipelineError {
                generation,
                class,
                message,
            } => {
                if !self.is_current_generation(generation)
                    || !self.state.is_capacity_user()
                    || self.current_producer.is_none()
                {
                    return;
                }
                self.last_error = Some(redact_text(&message));
                self.last_error_class = Some(class);
                if class.is_local() && self.try_pipeline_fallback(now).await {
                    return;
                }
                self.publish_snapshot();
            }
            ProducerEvent::Exited {
                generation,
                success,
                code,
                had_segment,
                exit_elapsed,
                last_class,
                last_stderr,
            } => {
                self.cleanup_attempt(generation).await;
                if !self.is_current_generation(generation) {
                    return;
                }
                if !self.state.is_capacity_user() {
                    return;
                }
                let message = last_stderr
                    .last()
                    .cloned()
                    .map(|line| redact_text(&line))
                    .unwrap_or_else(|| {
                        format!("ffmpeg exited (success={success}, code={code:?}, elapsed={exit_elapsed:?})")
                    });
                let fallback_class = if had_segment || self.attempt_had_segment {
                    ErrorClass::UpstreamEof
                } else {
                    ErrorClass::Unknown
                };
                let class = last_class
                    .or(self.last_error_class)
                    .unwrap_or(fallback_class);
                self.current_producer = None;
                self.producer_pid = None;
                self.last_error = Some(message);
                self.last_error_class = Some(class);
                let reason = if class.is_local() {
                    SwitchReason::LocalFallbackExhausted
                } else {
                    SwitchReason::SourceError
                };
                self.on_attempt_failure(
                    now,
                    class,
                    reason,
                    had_segment || self.attempt_had_segment,
                )
                .await;
            }
            ProducerEvent::Stopped { generation } => {
                self.cleanup_attempt(generation).await;
                self.retired_generations.remove(&generation);
            }
        }
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        generation == self.generation && !self.retired_generations.contains(&generation)
    }

    async fn accept_segment(
        &mut self,
        producer_index: usize,
        source_path: PathBuf,
        duration: f64,
        bytes: u64,
        completed_at: Instant,
        now: Instant,
    ) {
        let data = match tokio::fs::read(&source_path).await {
            Ok(data) => data,
            Err(error) => {
                debug!(
                    channel = %self.channel.key,
                    %error,
                    "cannot read completed segment; dropping"
                );
                self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
                return;
            }
        };

        let mut requirements = match self.video_strategy {
            VideoStrategy::Normalize => TsRequirements::for_normalize(&self.output_fingerprint),
            VideoStrategy::Copy => {
                let expected = self
                    .session_copy_fingerprint
                    .as_ref()
                    .or_else(|| self.copy_group.as_ref().map(|group| &group.fingerprint));
                let mut requirements = TsRequirements::for_copy(expected);
                // Copy video is passed through, but audio is always re-encoded
                // to the session AAC-LC target; validate the actual output
                // audio parameters, never the upstream source ones.
                requirements.expected_audio_codec =
                    Some(self.output_fingerprint.audio_profile.clone());
                requirements.expected_audio_sample_rate =
                    Some(self.output_fingerprint.audio_sample_rate);
                requirements.expected_audio_channels = Some(self.output_fingerprint.audio_channels);
                requirements
            }
        };
        requirements.min_duration_seconds = Some(self.producer_config.segment_min_seconds);
        requirements.max_duration_seconds = Some(self.producer_config.segment_max_seconds);

        let report = match validate_ts_bytes(&data, &requirements) {
            Ok(report) => report,
            Err(error) => {
                let detail = format!("{}: {}", error.reason, error.detail);
                let fingerprint_mismatch = matches!(
                    error.reason,
                    "video_profile_mismatch"
                        | "video_level_mismatch"
                        | "width_mismatch"
                        | "height_mismatch"
                        | "fps_mismatch"
                        | "pix_fmt_mismatch"
                        | "b_frames_present"
                        | "audio_codec_mismatch"
                        | "audio_rate_mismatch"
                        | "audio_channels_mismatch"
                );
                if fingerprint_mismatch && self.video_strategy == VideoStrategy::Copy {
                    self.on_copy_fingerprint_mismatch(now, &source_path, detail)
                        .await;
                } else if fingerprint_mismatch && self.video_strategy == VideoStrategy::Normalize {
                    self.on_output_fingerprint_mismatch(now, &source_path, detail)
                        .await;
                } else {
                    self.on_segment_validation_failure(now, error.class, detail, &source_path)
                        .await;
                }
                return;
            }
        };

        // PTS must be continuous across segments of the same producer (no
        // per-segment reset). A new producer resets the cursor and is marked
        // with a discontinuity instead.
        if let Some((cursor_generation, previous_end)) = self.producer_pts_cursor
            && cursor_generation == self.generation
            && let Some(start) = report.pts_start
            && start + 0.25 < previous_end
        {
            self.on_segment_validation_failure(
                now,
                ErrorClass::InvalidTs,
                format!(
                    "pts regression within producer: segment starts at {start:.3}s after previous end {previous_end:.3}s"
                ),
                &source_path,
            )
            .await;
            return;
        }

        // Deep validation (ffprobe + decode smoke) only on the first segment of
        // every producer and switch boundary; subsequent segments use the
        // lightweight TS validator above.
        let deep_required = !self.attempt_had_segment
            && (self.video_strategy == VideoStrategy::Normalize
                || self.settings.copy_validate_first_segment);
        let probe =
            if deep_required {
                let timeout = Duration::from_secs(5);
                let probe =
                    match probe_segment(&self.producer_config.ffprobe_path, &source_path, timeout)
                        .await
                    {
                        Ok(probe) => probe,
                        Err(class) => {
                            self.on_segment_validation_failure(
                                now,
                                class,
                                "ffprobe deep validation failed".to_string(),
                                &source_path,
                            )
                            .await;
                            return;
                        }
                    };
                if let Err(class) =
                    decode_smoke(&self.producer_config.ffmpeg_path, &source_path, timeout).await
                {
                    self.on_segment_validation_failure(
                        now,
                        class,
                        "full decode smoke test failed".to_string(),
                        &source_path,
                    )
                    .await;
                    return;
                }
                Some(probe)
            } else {
                None
            };

        if let Some(probe) = &probe {
            match self.video_strategy {
                VideoStrategy::Normalize => {
                    if let Err(detail) = probe.check_normalize(&self.output_fingerprint) {
                        self.on_output_fingerprint_mismatch(now, &source_path, detail)
                            .await;
                        return;
                    }
                }
                VideoStrategy::Copy => {
                    let actual = merge_copy_fingerprints(
                        &report.copy_fingerprint(),
                        &probe.copy_fingerprint(),
                    );
                    if let Some(expected) = &self.session_copy_fingerprint {
                        if !actual.compatible_with(expected) {
                            self.on_copy_fingerprint_mismatch(
                                now,
                                &source_path,
                                "candidate copy fingerprint differs from pinned session fingerprint"
                                    .to_string(),
                            )
                            .await;
                            return;
                        }
                        self.verified_copy_candidates.insert(producer_index);
                        if self.video_strategy == VideoStrategy::Copy
                            && self.verified_copy_candidates.len() >= 2
                        {
                            self.copy_no_failover_override = false;
                        }
                    } else {
                        // Prefer the actual verified group anchor when present;
                        // otherwise fall back to the metadata prefilter.
                        let expected = self
                            .copy_group
                            .as_ref()
                            .map(|group| group.fingerprint.clone())
                            .or_else(|| {
                                CopyFingerprint::from_source_metadata(
                                    &self.channel.candidates[producer_index].metadata,
                                )
                            });
                        if let Some(expected) = &expected
                            && !actual.compatible_with(expected)
                        {
                            self.on_copy_fingerprint_mismatch(
                                now,
                                &source_path,
                                "actual copy stream differs from the verified copy group fingerprint"
                                    .to_string(),
                            )
                            .await;
                            return;
                        }
                        self.session_copy_fingerprint = Some(actual);
                        self.verified_copy_candidates.insert(producer_index);
                    }
                }
            }
        }

        // Write-ahead sequence reservation/state before moving or publishing.
        let sequence = self.next_media_seq;
        let discontinuity = self.pending_discontinuity;
        let next_disc_target = discontinuity.then(|| self.disc_high_water.saturating_add(1));
        if let Some(store) = self.sequence_store.as_mut() {
            if let Err(error) = store.ensure_reserved(sequence, next_disc_target) {
                self.persist_blocked = true;
                self.sequence_persist_fail_total =
                    self.sequence_persist_fail_total.saturating_add(1);
                self.persist_retry_at = Some(now + Duration::from_secs(5));
                self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
                self.last_error = Some(format!(
                    "sequence state write failed; holding last playlist: {error}"
                ));
                warn!(
                    channel = %self.channel.key,
                    sequence,
                    %error,
                    "sequence state write failed; refusing to publish new segment"
                );
                self.publish_snapshot();
                return;
            }
        } else if self.settings.persist_sequence_state {
            self.persist_blocked = true;
            self.sequence_persist_fail_total = self.sequence_persist_fail_total.saturating_add(1);
            self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
            self.last_error =
                Some("sequence state store unavailable; holding last playlist".to_string());
            self.publish_snapshot();
            return;
        }

        let destination = self.segments_dir.join(format!("{sequence:012}.ts"));
        if let Err(error) = move_file(&source_path, &destination).await {
            warn!(
                channel = %self.channel.key,
                sequence,
                source = %source_path.display(),
                destination = %destination.display(),
                %error,
                "failed to move completed segment into the channel store"
            );
            self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
            return;
        }
        self.next_media_seq = sequence.saturating_add(1);
        if discontinuity {
            self.disc_high_water = self.disc_high_water.saturating_add(1);
        }
        self.pending_discontinuity = false;
        self.attempt_had_segment = true;
        if let Some(end) = report.pts_end {
            self.producer_pts_cursor = Some((self.generation, end));
        }

        let duration = if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            report
                .duration_seconds
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(self.settings.segment_seconds)
        };
        let had_gap = self.last_segment_completed_at.is_some_and(|last| {
            completed_at.saturating_duration_since(last).as_secs_f64()
                > self.settings.segment_seconds * 1.5
        });
        if had_gap {
            self.playlist.set_holdback_bypass();
        }
        self.last_segment_completed_at = Some(completed_at);
        self.segments
            .insert(&self.segment_key(), sequence, destination);
        self.playlist.push_segment(
            sequence,
            duration,
            completed_at,
            producer_index,
            discontinuity,
        );
        if let Some(health) = self.health.as_mut() {
            health.record_segment(now, duration, bytes);
        }
        // Clear the failure streak only after stability (3 valid segments or
        // stable_reset_seconds), not on a single segment.
        self.stable_segment_accepted(now, producer_index);
        self.last_error = None;
        self.segments_published_total = self.segments_published_total.saturating_add(1);
        if self.state == ChannelState::Starting {
            self.state = ChannelState::Buffering;
        }
        self.refresh_playlist(now).await;
        self.publish_snapshot();
    }

    fn stable_segment_accepted(&mut self, _now: Instant, producer_index: usize) {
        // `stable_good_segments` is tracked via startup_ready? Use a dedicated
        // lightweight counter derived from the health tracker's total rounds is
        // not exposed; instead reset when the playlist has >= 3 shown segments
        // from this source or when the channel is stably playing.
        let shown_for_source = self.last_render.as_ref().map_or(0, |render| {
            render
                .shown
                .iter()
                .filter(|segment| segment.source_index == producer_index)
                .count()
        });
        let ready_long_enough = self.startup_ready_ms.is_some()
            && self.ready_at_wall.is_some_and(|at| {
                SystemTime::now().duration_since(at).is_ok_and(|elapsed| {
                    elapsed.as_secs_f64() >= self.settings.stable_reset_seconds
                })
            });
        if shown_for_source >= 3 || ready_long_enough {
            if let Some(backoff) = self.backoffs.get_mut(producer_index) {
                backoff.reset();
            }
        }
    }

    async fn on_segment_validation_failure(
        &mut self,
        now: Instant,
        class: ErrorClass,
        detail: String,
        source_path: &std::path::Path,
    ) {
        self.segments_rejected_total = self.segments_rejected_total.saturating_add(1);
        self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
        self.last_error = Some(redact_text(&format!("segment rejected: {detail}")));
        self.last_error_class = Some(class);
        warn!(
            channel = %self.channel.key,
            generation = self.generation,
            class = %class,
            detail = %redact_text(&detail),
            "segment failed Gate A validation"
        );
        let _ = tokio::fs::remove_file(source_path).await;

        if class.is_local() {
            if self.try_pipeline_fallback(now).await {
                return;
            }
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.switch_source_opts(now, SwitchReason::LocalFallbackExhausted, false)
                .await;
            return;
        }

        if self.video_strategy == VideoStrategy::Copy && !self.session_visible {
            if let Some(current) = self.active_candidate {
                if !self.auto_copy_fallback_used {
                    self.auto_copy_fallback_used = true;
                    self.video_strategy = VideoStrategy::Normalize;
                    self.session_copy_fingerprint = None;
                    warn!(
                        channel = %self.channel.key,
                        generation = self.generation,
                        candidate = current,
                        "copy validation failed before first playlist; switching session to normalize"
                    );
                    self.retire_current_producer();
                    self.current_producer = None;
                    self.health = None;
                    self.producer_pid = None;
                    self.attempt_had_segment = false;
                    self.spawn_producer_for(current, now, ProducerStart::SameSourceFallback)
                        .await;
                    self.publish_snapshot();
                    return;
                }
            }
        }

        self.retire_current_producer();
        self.current_producer = None;
        self.health = None;
        self.producer_pid = None;
        self.switch_source(now, SwitchReason::SourceError).await;
    }

    async fn on_copy_fingerprint_mismatch(
        &mut self,
        now: Instant,
        source_path: &std::path::Path,
        detail: String,
    ) {
        let _ = tokio::fs::remove_file(source_path).await;
        self.segments_rejected_total = self.segments_rejected_total.saturating_add(1);
        self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
        self.last_error = Some(redact_text(&format!("copy fingerprint mismatch: {detail}")));
        self.last_error_class = Some(ErrorClass::InvalidTs);
        if !self.session_visible && !self.auto_copy_fallback_used {
            if let Some(current) = self.active_candidate {
                self.auto_copy_fallback_used = true;
                self.video_strategy = VideoStrategy::Normalize;
                self.session_copy_fingerprint = None;
                self.retire_current_producer();
                self.current_producer = None;
                self.health = None;
                self.producer_pid = None;
                self.attempt_had_segment = false;
                self.spawn_producer_for(current, now, ProducerStart::SameSourceFallback)
                    .await;
                self.publish_snapshot();
                return;
            }
        }
        // Visible copy sessions never mix normalize: only switch to another
        // same-fingerprint copy candidate, otherwise end the session.
        self.retire_current_producer();
        self.current_producer = None;
        self.health = None;
        self.producer_pid = None;
        self.switch_source(now, SwitchReason::OutputFingerprintMismatch)
            .await;
    }

    async fn on_output_fingerprint_mismatch(
        &mut self,
        now: Instant,
        source_path: &std::path::Path,
        detail: String,
    ) {
        let _ = tokio::fs::remove_file(source_path).await;
        self.segments_rejected_total = self.segments_rejected_total.saturating_add(1);
        self.segments_dropped_total = self.segments_dropped_total.saturating_add(1);
        self.last_error = Some(redact_text(&format!(
            "logical output fingerprint mismatch: {detail}"
        )));
        self.last_error_class = Some(ErrorClass::InvalidTs);
        // QSV -> CPU fallback is allowed only while the logical output
        // fingerprint stays identical and the fallback is re-validated. If the
        // fallback was already used, end the session instead of silently
        // changing output.
        if !self.hw_decode_fallback_used
            && self.normalize_pipeline != NormalizePipeline::Libx264
            && let Some(fallback) = self.normalize_pipeline.fallback()
            && let Some(current) = self.active_candidate
        {
            self.hw_decode_fallback_used = true;
            self.normalize_pipeline = fallback;
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.attempt_had_segment = false;
            warn!(
                channel = %self.channel.key,
                candidate = current,
                fallback = fallback.pipeline_name(),
                "QSV output fingerprint mismatch; retrying same source on CPU fallback"
            );
            self.spawn_producer_for(current, now, ProducerStart::SameSourceFallback)
                .await;
            self.publish_snapshot();
            return;
        }
        self.retire_current_producer();
        self.current_producer = None;
        self.health = None;
        self.producer_pid = None;
        self.fail_session(
            now,
            ErrorClass::InvalidTs,
            SwitchReason::OutputFingerprintMismatch,
        )
        .await;
    }

    /// Attempts a local pipeline fallback that keeps the logical output
    /// fingerprint identical. Returns false when no fallback is available.
    async fn try_pipeline_fallback(&mut self, now: Instant) -> bool {
        let Some(current) = self.active_candidate else {
            return false;
        };
        if self.video_strategy == VideoStrategy::Copy
            && !self.session_visible
            && !self.auto_copy_fallback_used
        {
            self.auto_copy_fallback_used = true;
            self.video_strategy = VideoStrategy::Normalize;
            self.session_copy_fingerprint = None;
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.attempt_had_segment = false;
            warn!(
                channel = %self.channel.key,
                generation = self.generation,
                candidate = current,
                "copy pipeline failed before first playlist; retrying same source with normalize"
            );
            self.spawn_producer_for(current, now, ProducerStart::SameSourceFallback)
                .await;
            return true;
        }
        if self.video_strategy == VideoStrategy::Normalize
            && !self.hw_decode_fallback_used
            && let Some(fallback) = self.normalize_pipeline.fallback()
        {
            self.hw_decode_fallback_used = true;
            self.normalize_pipeline = fallback;
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.attempt_had_segment = false;
            warn!(
                channel = %self.channel.key,
                generation = self.generation,
                candidate = current,
                fallback = fallback.pipeline_name(),
                "QSV pipeline failed; retrying same source with CPU fallback (identical logical fingerprint)"
            );
            self.spawn_producer_for(current, now, ProducerStart::SameSourceFallback)
                .await;
            return true;
        }
        false
    }

    async fn on_attempt_failure(
        &mut self,
        now: Instant,
        class: ErrorClass,
        reason: SwitchReason,
        had_segment: bool,
    ) {
        self.start_recovery_round(now);
        let current = self.active_candidate;
        // ffmpeg only tells us that an upstream HTTP error happened; it never
        // yields a trustworthy status. Resolve it with one bounded independent
        // probe before deciding whether same-source retries are allowed, so
        // permanent 4xx responses switch immediately instead of being retried.
        let class = if class == ErrorClass::UpstreamHttp {
            self.resolve_upstream_http_class(current).await
        } else {
            class
        };
        let now = Instant::now();
        self.last_error_class = Some(class);

        if class.is_local() {
            if self.try_pipeline_fallback(now).await {
                return;
            }
        } else if let Some(health) = self.health.as_mut() {
            // HealthTracker is only used for diagnostics here; the structured
            // class drives the actual action.
            health.record_error(now, class.is_immediate());
        }
        if self.recovering_from_failed_idle {
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.fail_session(now, class, reason).await;
            return;
        }

        if current.is_some()
            && !class.is_local()
            && class.is_retryable()
            && self.session_visible
            // Same-source fast retry is for transient upstream errors reported
            // by the producer/probe. Health-watchdog hard decisions (first
            // segment, stall, overdue buffer, consecutive errors) prefer a
            // source switch instead of reconnecting to a possibly frozen
            // playlist.
            && matches!(reason, SwitchReason::SourceError | SwitchReason::ProbeFailed)
            && self.same_source_retries_used < self.settings.same_source_retries as u32
            && self.recovery_started_at.is_some_and(|started| {
                now.saturating_duration_since(started).as_secs_f64()
                    < self.settings.source_recovery_deadline_seconds
            })
            && self.pending_retry.is_none()
        {
            let candidate = current.unwrap_or(0);
            self.same_source_retries_used = self.same_source_retries_used.saturating_add(1);
            self.reconnect_attempt = self.same_source_retries_used;
            self.reconnect_total = self.reconnect_total.saturating_add(1);
            let delay = self.retry_policy().delay(self.same_source_retries_used);
            self.pending_retry = Some(PendingRetry {
                at: now + delay,
                candidate,
            });
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.attempt_had_segment = false;
            self.attempt_progressed = false;
            self.state = ChannelState::Switching;
            self.switching_target = Some((candidate, self.next_media_seq));
            self.pending_discontinuity = true;
            info!(
                channel = %self.channel.key,
                candidate,
                attempt = self.same_source_retries_used,
                delay_ms = delay.as_millis(),
                class = %class,
                had_segment,
                "scheduling same-source runtime recovery retry"
            );
            self.publish_snapshot();
            return;
        }

        // Cold start, permanent error, retry exhaustion or local fallback
        // exhaustion: mark the current candidate tried and move on.
        if let Some(current) = current {
            self.tried_in_round.insert(current);
        }
        self.retire_current_producer();
        self.current_producer = None;
        self.health = None;
        self.producer_pid = None;
        self.attempt_had_segment = false;
        self.attempt_progressed = false;
        self.switch_source_opts(now, reason, !class.is_local())
            .await;
    }

    fn start_recovery_round(&mut self, now: Instant) {
        if self.recovery_started_at.is_none() {
            self.recovery_started_at = Some(now);
        }
        if self.grace_deadline.is_none() {
            let grace = self.adaptive_grace_seconds();
            if grace > 0.0 {
                self.grace_deadline = Some(now + Duration::from_secs_f64(grace));
            }
        }
    }

    fn adaptive_grace_seconds(&self) -> f64 {
        adaptive_grace_formula(&self.settings)
    }

    fn grace_active(&self, now: Instant) -> bool {
        self.grace_deadline.is_some_and(|deadline| now < deadline)
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::new(
            self.settings.retry_backoff_initial_ms,
            self.settings.retry_backoff_multiplier,
            self.settings.retry_backoff_max_ms,
            self.settings.retry_jitter_pct,
        )
    }

    fn failed_idle_policy(&self) -> FailedIdlePolicy {
        FailedIdlePolicy::new(
            self.settings.failed_idle_retry_initial_seconds,
            self.settings.failed_idle_retry_max_seconds,
            self.settings.failed_idle_retry_jitter_pct,
        )
    }

    async fn switch_source(&mut self, now: Instant, reason: SwitchReason) {
        self.switch_source_opts(now, reason, true).await;
    }

    async fn switch_source_opts(
        &mut self,
        now: Instant,
        reason: SwitchReason,
        record_failure: bool,
    ) {
        let class = self.last_error_class;
        self.start_recovery_round(now);
        let Some(current) = self.active_candidate else {
            self.fail_session(now, class.unwrap_or(ErrorClass::Unknown), reason)
                .await;
            return;
        };
        // Cold-switch throttle: avoid a tight spawn/fail loop when several
        // candidates fail instantly.
        if let Some(last) = self.last_switch_at
            && now.saturating_duration_since(last) < Duration::from_millis(200)
        {
            self.pending_switch = Some(PendingSwitch {
                at: last + Duration::from_millis(200),
                reason,
                class,
            });
            self.tried_in_round.insert(current);
            self.retire_current_producer();
            self.current_producer = None;
            self.health = None;
            self.producer_pid = None;
            self.attempt_had_segment = false;
            self.attempt_progressed = false;
            self.publish_snapshot();
            return;
        }
        if record_failure && let Some(backoff) = self.backoffs.get_mut(current) {
            backoff.record_failure(now);
        }
        self.tried_in_round.insert(current);
        let from_source = self.source_snapshot(current);
        let health_before = self.health.as_ref().map_or(0.0, |health| health.score(now));
        let elapsed_ms = self.active_source_started_at.map_or(0, |started| {
            now.saturating_duration_since(started)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        });
        self.retire_current_producer();
        self.health = None;
        self.producer_pid = None;
        self.current_producer = None;
        self.active_source_started_at = None;
        self.attempt_had_segment = false;
        self.attempt_progressed = false;
        self.previous_candidate = Some(current);
        self.perform_switch(
            now,
            reason,
            class,
            from_source,
            health_before,
            elapsed_ms,
            false,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn perform_switch(
        &mut self,
        now: Instant,
        reason: SwitchReason,
        class: Option<ErrorClass>,
        from_source: ActiveSourceSnapshot,
        health_before: f64,
        elapsed_ms: u64,
        same_source_retry: bool,
    ) {
        let Some(current) = self.previous_candidate else {
            self.fail_session(now, class.unwrap_or(ErrorClass::Unknown), reason)
                .await;
            return;
        };
        if self.tried_in_round.len() >= self.channel.candidates.len().max(1) {
            self.fail_session(now, class.unwrap_or(ErrorClass::Unknown), reason)
                .await;
            return;
        }
        let Some(next) = self.select_next_untried(now, current) else {
            self.fail_session(now, class.unwrap_or(ErrorClass::Unknown), reason)
                .await;
            return;
        };
        if self.grace_deadline.is_some_and(|deadline| now >= deadline) {
            self.fail_session(now, class.unwrap_or(ErrorClass::Unknown), reason)
                .await;
            return;
        }
        self.switch_count = self.switch_count.saturating_add(1);
        self.switch_guard.record_switch(now);
        self.last_switch_at = Some(now);
        self.last_switch_reason = Some(reason.to_string());
        self.state = ChannelState::Switching;
        info!(
            channel = %self.channel.key,
            from = current,
            to = next,
            reason = %reason,
            error_class = ?class.map(|c| c.as_str()),
            switch_count = self.switch_count,
            "switching source"
        );
        self.spawn_producer_for(next, now, ProducerStart::Switch)
            .await;
        let to_source = self.source_snapshot(next);
        let health_after = self.health.as_ref().map_or(0.0, |health| health.score(now));
        self.recent_switches.push_back(SwitchEvent {
            at: now_rfc3339(),
            reason: reason.to_string(),
            error_class: class.map(|class| class.as_str()),
            from_source,
            to_source,
            elapsed_ms,
            health_before,
            health_after,
            same_source_retry,
            local_error: class.is_some_and(|class| class.is_local()),
        });
        while self.recent_switches.len() > 50 {
            self.recent_switches.pop_front();
        }
        self.publish_snapshot();
    }

    async fn fail_session(&mut self, now: Instant, class: ErrorClass, reason: SwitchReason) {
        warn!(
            channel = %self.channel.key,
            class = %class,
            reason = %reason,
            "channel has no usable source"
        );
        self.retire_current_producer();
        self.permit = None;
        self.health = None;
        self.producer_pid = None;
        self.current_producer = None;
        self.active_candidate = None;
        self.active_source_started_at = None;
        self.last_error = Some(redact_text(&format!(
            "no usable source after {reason} ({class})"
        )));
        self.last_error_class = Some(class);
        self.last_switch_reason = Some(reason.to_string());
        self.state = ChannelState::FailedIdle;
        self.failed_idle_total = self.failed_idle_total.saturating_add(1);
        self.pending_retry = None;
        self.pending_switch = None;
        self.switching_target = None;
        self.session_visible = false;
        self.recovering_from_failed_idle = false;
        self.recovery_started_at = None;
        self.tried_in_round.clear();
        self.attempt_had_segment = false;
        self.attempt_progressed = false;
        self.restore_catalog_candidates();
        if let Some(render) = self.last_render.take()
            && render.ready
        {
            let expires = self
                .grace_deadline
                .unwrap_or_else(|| now + Duration::from_secs_f64(self.adaptive_grace_seconds()));
            self.grace_playlist = Some(GracePlaylist {
                render,
                expires_at: expires,
            });
        }
        self.schedule_failed_idle_retry(now);
        self.publish_snapshot();
    }

    fn schedule_failed_idle_retry(&mut self, now: Instant) {
        let policy = self.failed_idle_policy();
        if policy.is_disabled() {
            self.next_retry_at = None;
            return;
        }
        self.failed_idle_attempts = self.failed_idle_attempts.saturating_add(1);
        let delay = policy.delay(self.failed_idle_attempts);
        self.next_retry_at = Some(now + delay);
        info!(
            channel = %self.channel.key,
            attempt = self.failed_idle_attempts,
            delay_ms = delay.as_millis(),
            "scheduled FailedIdle background recovery"
        );
    }

    async fn stop_session(&mut self, shutdown: bool) {
        if !shutdown {
            self.state = ChannelState::Stopping;
        }
        self.retire_current_producer();
        self.permit = None;
        self.health = None;
        self.producer_pid = None;
        self.current_producer = None;
        self.active_candidate = None;
        self.active_source_started_at = None;
        self.last_error = None;
        self.last_error_class = None;
        self.pending_retry = None;
        self.pending_switch = None;
        self.switching_target = None;
        self.recovery_started_at = None;
        self.grace_deadline = None;
        self.next_retry_at = None;
        self.recovering_from_failed_idle = false;
        self.tried_in_round.clear();
        self.session_visible = false;
        self.last_render = None;
        self.last_written_playlist = None;
        self.grace_playlist = None;
        self.pending_discontinuity = false;
        self.evicted_files.clear();
        self.mark_all_segments_evicted(Instant::now(), false);
        self.playlist = self.new_playlist();
        self.restore_catalog_candidates();
        self.state = ChannelState::Idle;
        self.last_access = Instant::now();
        self.publish_snapshot();
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        self.retired_producers
            .retain(|handle| !handle.is_finished());
        self.expire_segment_files(now).await;

        if self.persist_blocked && self.persist_retry_at.is_none_or(|retry_at| now >= retry_at) {
            self.try_recover_persistence(now).await;
        }

        if self.state.is_capacity_user()
            && now
                .saturating_duration_since(self.last_access)
                .as_secs_f64()
                >= self.settings.idle_seconds
        {
            info!(channel = %self.channel.key, "stopping idle channel");
            self.stop_session(false).await;
            return;
        }
        if self.state == ChannelState::FailedIdle
            && now
                .saturating_duration_since(self.last_access)
                .as_secs_f64()
                >= self.settings.idle_seconds
        {
            info!(
                channel = %self.channel.key,
                "stopping FailedIdle background recovery after idle timeout"
            );
            self.stop_session(false).await;
            return;
        }

        // Scheduled same-source retry.
        if let Some(retry) = self.pending_retry
            && now >= retry.at
        {
            self.pending_retry = None;
            let deadline_passed = self.recovery_started_at.is_some_and(|started| {
                now.saturating_duration_since(started).as_secs_f64()
                    >= self.settings.source_recovery_deadline_seconds
            });
            if !self.state.is_capacity_user() {
                // Session ended in the meantime.
            } else if deadline_passed {
                self.switch_source(now, SwitchReason::SourceError).await;
            } else {
                self.spawn_producer_for(retry.candidate, now, ProducerStart::SameSourceRetry)
                    .await;
                self.publish_snapshot();
            }
        }

        // Scheduled cold switch (throttled).
        if let Some(pending) = self.pending_switch
            && now >= pending.at
        {
            self.pending_switch = None;
            if self.state.is_capacity_user()
                && let Some(from_index) = self.active_candidate
            {
                let from_source = self.source_snapshot(from_index);
                let previous = self.previous_candidate.or(Some(from_index));
                self.previous_candidate = previous;
                self.perform_switch(
                    now,
                    pending.reason,
                    pending.class,
                    from_source,
                    0.0,
                    0,
                    false,
                )
                .await;
            }
        }

        // Recovery budget watchdog: never exceed source_recovery_deadline.
        if self.state.is_capacity_user()
            && self.recovery_started_at.is_some_and(|started| {
                now.saturating_duration_since(started).as_secs_f64()
                    >= self.settings.source_recovery_deadline_seconds
            })
            && self.current_producer.is_some()
        {
            self.last_error_class = self.last_error_class.or(Some(ErrorClass::ReadTimeout));
            let reason = SwitchReason::SourceError;
            if self.session_visible {
                self.switch_source(now, reason).await;
            } else {
                let class = self.last_error_class.unwrap_or(ErrorClass::Unknown);
                self.fail_session(now, class, reason).await;
            }
        }

        // FailedIdle background recovery.
        if self.state == ChannelState::FailedIdle
            && !self.failed_idle_policy().is_disabled()
            && self.next_retry_at.is_some_and(|at| now >= at)
        {
            match self.budget.clone().try_acquire_owned() {
                Ok(permit) => {
                    self.permit = Some(permit);
                    self.prepare_session_plan();
                    let idx = self.choose_failed_idle_candidate();
                    self.begin_session(now, true);
                    self.spawn_producer_for(idx, now, ProducerStart::SessionStart)
                        .await;
                    self.publish_snapshot();
                }
                Err(_) => {
                    self.next_retry_at = Some(now + Duration::from_secs(1));
                }
            }
        }

        if self.state.is_capacity_user() {
            self.maybe_launch_probe(now).await;
            self.refresh_playlist(now).await;
            if self.current_producer.is_some() {
                let buffer = self.playlist.buffer_occupancy_seconds();
                let decision = self
                    .health
                    .as_mut()
                    .map_or(SwitchDecision::Stay, |health| health.evaluate(now, buffer));
                match decision {
                    SwitchDecision::Stay => {}
                    SwitchDecision::Hard(reason) => self.on_hard_health(now, reason).await,
                    SwitchDecision::Soft(reason) => {
                        if self.switch_guard.can_soft_switch(now) {
                            self.switch_source(now, reason).await;
                        } else {
                            debug!(
                                channel = %self.channel.key,
                                reason = %reason,
                                "soft switch suppressed by cooldown or rolling switch cap"
                            );
                        }
                    }
                }
            }
        }

        if self.state != ChannelState::Idle {
            self.publish_snapshot();
        }
    }

    async fn on_hard_health(&mut self, now: Instant, reason: SwitchReason) {
        let class = match reason {
            SwitchReason::FirstSegmentTimeout
            | SwitchReason::StallTimeout
            | SwitchReason::OverdueLowBuffer => ErrorClass::ReadTimeout,
            SwitchReason::ConsecutiveErrors => self.last_error_class.unwrap_or(ErrorClass::Unknown),
            _ => self.last_error_class.unwrap_or(ErrorClass::Unknown),
        };
        self.on_attempt_failure(now, class, reason, self.attempt_had_segment)
            .await;
    }

    async fn refresh_playlist(&mut self, now: Instant) {
        let render = self.playlist.poll(now);
        if !self.write_playlist_snapshot(&render).await {
            return;
        }
        let ready = render.ready;
        let promote = ready
            && matches!(
                self.state,
                ChannelState::Starting | ChannelState::Buffering | ChannelState::Switching
            )
            && match self.switching_target {
                Some((target_index, minimum_sequence)) => render.shown.iter().any(|segment| {
                    segment.source_index == target_index && segment.seq >= minimum_sequence
                }),
                None => true,
            };
        self.last_render = Some(render);
        if promote {
            self.state = ChannelState::Playing;
            self.switching_target = None;
            self.playlist.enter_steady_state();
            self.on_ready(now);
        }
        let evicted = self.playlist.take_evicted();
        let failed_grace =
            self.state != ChannelState::Playing || self.recovery_started_at.is_some();
        for segment in evicted {
            self.evicted_files.insert(
                segment.seq,
                Eviction {
                    evicted_at: segment.evicted_at,
                    failed_grace,
                },
            );
        }
    }

    fn on_ready(&mut self, now: Instant) {
        self.session_visible = true;
        self.had_previous_session = true;
        self.grace_playlist = None;
        self.grace_deadline = None;
        self.recovery_started_at = None;
        self.pending_retry = None;
        self.pending_switch = None;
        self.same_source_retries_used = 0;
        self.reconnect_attempt = 0;
        self.failed_idle_attempts = 0;
        self.next_retry_at = None;
        self.tried_in_round.clear();
        if self.startup_ready_ms.is_none() {
            self.startup_ready_ms = self
                .startup_started_at
                .map(|started| now.saturating_duration_since(started).as_millis() as u64);
            self.ready_at_wall = Some(SystemTime::now());
        }
        if self.recovering_from_failed_idle {
            self.recovered_total = self.recovered_total.saturating_add(1);
            self.recovering_from_failed_idle = false;
            info!(channel = %self.channel.key, "recovered channel from FailedIdle");
        }
        self.last_error = None;
    }

    async fn write_playlist_snapshot(&mut self, render: &PlaylistRender) -> bool {
        if self.last_written_playlist.as_deref() == Some(render.body.as_str()) {
            return true;
        }
        let path = self.channel_dir.join("playlist.m3u8");
        if let Err(error) = atomic_write_fsync(&path, render.body.as_bytes()) {
            warn!(
                channel = %self.channel.key,
                path = %path.display(),
                %error,
                "failed to atomically publish playlist snapshot; keeping previous render"
            );
            return false;
        }
        self.last_written_playlist = Some(render.body.clone());
        true
    }

    async fn maybe_launch_probe(&mut self, now: Instant) {
        if self.current_producer.is_none() || self.attempt_had_segment || self.attempt_progressed {
            return;
        }
        if self.probe_issued_generation == Some(self.generation) {
            return;
        }
        let Some(deadline) = self.probe_deadline else {
            return;
        };
        if now < deadline {
            return;
        }
        let Some(index) = self.active_candidate else {
            return;
        };
        let remaining = self.probe_remaining_budget(now);
        if remaining < Duration::from_millis(200) {
            return;
        }
        let candidate = self.channel.candidates[index].clone();
        let timeout = remaining
            .min(Duration::from_secs_f64(
                self.settings.upstream_read_timeout_seconds,
            ))
            .max(Duration::from_millis(500));
        self.probe_issued_generation = Some(self.generation);
        let generation = self.generation;
        let command_tx = self.command_tx.clone();
        tokio::spawn(async move {
            let result = probe_source_http(&candidate.url, &candidate.headers, timeout).await;
            let _ = command_tx
                .send(ActorCommand::ProbeResult { generation, result })
                .await;
        });
        debug!(
            channel = %self.channel.key,
            generation,
            timeout_ms = timeout.as_millis(),
            "launched lazy HTTP/HLS classification probe"
        );
    }

    fn probe_remaining_budget(&self, now: Instant) -> Duration {
        let mut remaining = Duration::from_secs_f64(self.settings.source_recovery_deadline_seconds);
        if let Some(started) = self.recovery_started_at {
            let deadline =
                started + Duration::from_secs_f64(self.settings.source_recovery_deadline_seconds);
            remaining = remaining.min(deadline.saturating_duration_since(now));
        }
        if let Some(grace) = self.grace_deadline {
            remaining = remaining.min(grace.saturating_duration_since(now));
        }
        remaining
    }

    async fn handle_probe_result(&mut self, generation: u64, result: HttpProbeResult) {
        if generation != self.generation
            || !self.state.is_capacity_user()
            || self.attempt_had_segment
            || self.current_producer.is_none()
        {
            return;
        }
        if let Some(class) = result.class {
            self.last_error = Some(format!(
                "independent HTTP/HLS probe classified upstream failure: {}",
                class.as_str()
            ));
            self.last_error_class = Some(class);
            self.on_attempt_failure(Instant::now(), class, SwitchReason::ProbeFailed, false)
                .await;
        }
    }

    async fn try_recover_persistence(&mut self, now: Instant) {
        // A store that failed to open at actor startup is retried with
        // exponential backoff. On success adopt any persisted high-water
        // marks before resuming publication so sequences never regress.
        if self.sequence_store.is_none() {
            if !self.settings.persist_sequence_state {
                self.persist_blocked = false;
                self.persist_retry_at = None;
                return;
            }
            match SequenceStateStore::open_with_legacy(
                &self.sequence_open.state_dir,
                &self.actor_id,
                Some(&self.sequence_open.legacy_channel_key),
                self.sequence_open.reservation_block,
            ) {
                Ok(store) => {
                    let recovered = store.state().has_history() || store.corrupt_recovered();
                    if recovered {
                        self.next_media_seq = self
                            .next_media_seq
                            .max(store.state().next_media_seq_reserved);
                        self.disc_high_water = self
                            .disc_high_water
                            .max(store.state().discontinuity_sequence_high_water);
                        self.playlist
                            .restore_sequences(self.next_media_seq, self.disc_high_water);
                    }
                    self.sequence_store = Some(store);
                    self.sequence_reopen_attempts = 0;
                    self.persist_blocked = false;
                    self.persist_retry_at = None;
                    info!(
                        channel = %self.channel.key,
                        actor_id = %self.actor_id,
                        "sequence state store reopened after startup failure"
                    );
                }
                Err(error) => {
                    self.sequence_reopen_attempts = self.sequence_reopen_attempts.saturating_add(1);
                    let delay = sequence_reopen_backoff(self.sequence_reopen_attempts);
                    self.persist_retry_at = Some(now + delay);
                    self.sequence_persist_fail_total =
                        self.sequence_persist_fail_total.saturating_add(1);
                    warn!(
                        channel = %self.channel.key,
                        actor_id = %self.actor_id,
                        retry_in_ms = delay.as_millis() as u64,
                        %error,
                        "sequence state store reopen failed; will retry with backoff"
                    );
                    return;
                }
            }
        }

        let next = self.next_media_seq;
        let target = self
            .pending_discontinuity
            .then(|| self.disc_high_water.saturating_add(1));
        let success = match self.sequence_store.as_mut() {
            Some(store) => store.ensure_reserved(next, target).is_ok(),
            None => false,
        };
        if success {
            self.persist_blocked = false;
            self.persist_retry_at = None;
            self.sequence_reopen_attempts = 0;
            info!(channel = %self.channel.key, "sequence state persistence recovered");
        } else {
            self.sequence_persist_fail_total = self.sequence_persist_fail_total.saturating_add(1);
            self.persist_retry_at = Some(now + Duration::from_secs(5));
        }
    }

    fn mark_all_segments_evicted(&mut self, now: Instant, failed_grace: bool) {
        for entry in self.segments.entries_for_channel(&self.segment_key()) {
            let eviction = self
                .evicted_files
                .entry(entry.sequence)
                .or_insert(Eviction {
                    evicted_at: now,
                    failed_grace,
                });
            if failed_grace {
                eviction.failed_grace = true;
            }
        }
    }

    async fn expire_segment_files(&mut self, now: Instant) {
        let normal = Duration::from_secs_f64(self.settings.segment_retention_seconds);
        let failed = Duration::from_secs_f64(self.settings.failed_session_retention_seconds);
        let expired: Vec<u64> = self
            .evicted_files
            .iter()
            .filter(|(_, eviction)| {
                let retention = if eviction.failed_grace {
                    failed
                } else {
                    normal
                };
                now.saturating_duration_since(eviction.evicted_at) >= retention
            })
            .map(|(sequence, _)| *sequence)
            .collect();
        for sequence in expired {
            self.remove_segment_file(sequence).await;
        }
    }

    async fn remove_segment_file(&mut self, sequence: u64) {
        if let Some(entry) = self.segments.remove(&self.segment_key(), sequence) {
            if let Err(error) = tokio::fs::remove_file(&entry.path).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    debug!(
                        channel = %self.channel.key,
                        sequence,
                        %error,
                        "failed to remove expired segment"
                    );
                }
            }
        }
        self.evicted_files.remove(&sequence);
    }

    async fn cleanup_attempt(&mut self, generation: u64) {
        if let Some(path) = self.attempt_dirs.remove(&generation) {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
    }

    fn source_snapshot(&self, index: usize) -> ActiveSourceSnapshot {
        let candidate = &self.channel.candidates[index];
        let url_display = display_url(&candidate.url);
        ActiveSourceSnapshot {
            index,
            id: candidate.id.clone(),
            // Compatibility alias: always the redacted display form.
            url: url_display.clone(),
            url_display,
            url_hash: url_hash(&candidate.url),
            origin: candidate.origin,
        }
    }

    fn retire_current_producer(&mut self) {
        if let Some(handle) = self.current_producer.take() {
            self.retired_generations.insert(handle.generation());
            handle.cancel();
            self.retired_producers.push(handle);
        }
    }

    fn current_servable_render(&self, now: Instant) -> Option<PlaylistRender> {
        if let Some(render) = &self.last_render
            && render.ready
            && (self.state == ChannelState::Playing || self.grace_active(now))
        {
            return Some(render.clone());
        }
        if let Some(grace) = &self.grace_playlist
            && now < grace.expires_at
        {
            return Some(grace.render.clone());
        }
        None
    }

    fn publish_snapshot(&self) {
        let now = Instant::now();
        let active_source = self
            .active_candidate
            .map(|index| self.source_snapshot(index));
        let health_score = self.health.as_ref().map_or(0.0, |health| health.score(now));
        let (profile, encoder, hardware_decode) = if self.state.is_capacity_user() {
            match self.video_strategy {
                VideoStrategy::Copy => (Some("copy".to_string()), Some("copy".to_string()), None),
                VideoStrategy::Normalize => (
                    Some("normalize".to_string()),
                    Some(self.normalize_pipeline.ffmpeg_name().to_string()),
                    Some(self.normalize_pipeline.hardware_decode()),
                ),
            }
        } else {
            (None, None, None)
        };
        let servable = self.current_servable_render(now);
        let idle_remaining = if self.state.is_capacity_user() {
            (self.settings.idle_seconds
                - now
                    .saturating_duration_since(self.last_access)
                    .as_secs_f64())
            .max(0.0)
        } else {
            0.0
        };
        let elapsed_ms = now
            .saturating_duration_since(self.last_access)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let grace_remaining_ms = self
            .grace_deadline
            .map(|deadline| deadline.saturating_duration_since(now).as_millis() as u64)
            .unwrap_or(0);
        let (next_retry_at, next_retry_in_seconds) = match self.next_retry_at {
            Some(at) => {
                let delta = at.saturating_duration_since(now);
                (
                    Some(system_time_rfc3339(SystemTime::now() + delta)),
                    Some(delta.as_secs_f64()),
                )
            }
            None => (None, None),
        };
        let metrics = &self.shared.metrics;
        let snapshot = ChannelSnapshot {
            key: self.channel.key.as_str().to_string(),
            name: self.channel.name.clone(),
            category: self.channel.category.clone(),
            state: self.state,
            profile,
            encoder,
            hardware_decode,
            active_source,
            health_score,
            switch_count: self.switch_count,
            buffer_occupancy_seconds: self.playlist.buffer_occupancy_seconds(),
            idle_remaining_seconds: idle_remaining,
            idle_timeout_seconds: self.settings.idle_seconds,
            last_access_unix_ms: unix_millis().saturating_sub(elapsed_ms),
            last_error: self.last_error.as_deref().map(redact_text),
            last_error_class: self.last_error_class.map(|class| class.as_str()),
            last_switch_reason: self.last_switch_reason.clone(),
            recent_switches: self.recent_switches.iter().cloned().collect(),
            producer_pid: self.producer_pid,
            playlist_ready: servable.as_ref().is_some_and(|render| render.ready),
            media_sequence: servable.as_ref().map(|render| render.media_sequence),
            target_duration: servable.as_ref().map(|render| render.target_duration),
            discontinuity_sequence: servable
                .as_ref()
                .map(|render| render.discontinuity_sequence),
            latest_published_segment: servable
                .as_ref()
                .and_then(|render| render.shown.last())
                .map(|segment| segment.seq),
            next_media_sequence: self.next_media_seq,
            playlist_revision: servable.as_ref().map_or(0, |render| render.revision),
            startup_started_at: self.startup_started_wall.map(system_time_rfc3339),
            startup_ready_ms: self.startup_ready_ms,
            ready_at: self.ready_at_wall.map(system_time_rfc3339),
            reconnect_attempt: self.reconnect_attempt,
            next_retry_at,
            next_retry_in_seconds,
            grace_remaining_ms,
            output_fingerprint: Some(self.output_fingerprint.clone()),
            copy_no_failover_override: self.copy_no_failover_override,
            copy_verified_candidates: self.verified_copy_candidates.len(),
            segments_published_total: self.segments_published_total,
            segments_dropped_total: self.segments_dropped_total,
            segments_rejected_total: self.segments_rejected_total,
            producer_restarts_total: self.producer_restarts_total,
            reconnect_total: self.reconnect_total,
            failed_idle_total: self.failed_idle_total,
            recovered_total: self.recovered_total,
            sequence_persist_fail_total: self.sequence_persist_fail_total,
            sequence_regression_total: self.sequence_regression_total,
            playlist_requests_total: metrics.playlist_requests_total.load(Ordering::Relaxed),
            playlist_503_total: metrics.playlist_503_total.load(Ordering::Relaxed),
            segment_requests_total: metrics.segment_requests_total.load(Ordering::Relaxed),
            segment_range_requests_total: metrics
                .segment_range_requests_total
                .load(Ordering::Relaxed),
            segment_404_total: metrics.segment_404_total.load(Ordering::Relaxed),
            playlist_body: servable
                .filter(|render| render.ready)
                .map(|render| render.body),
        };
        self.shared.publish(snapshot);
    }
}

fn merge_copy_fingerprints(report: &CopyFingerprint, probe: &CopyFingerprint) -> CopyFingerprint {
    CopyFingerprint {
        video_codec: if report.video_codec.is_empty() {
            probe.video_codec.clone()
        } else {
            report.video_codec.clone()
        },
        video_profile: probe.video_profile.clone().or(report.video_profile.clone()),
        video_level: probe.video_level.clone().or(report.video_level.clone()),
        width: probe.width.or(report.width),
        height: probe.height.or(report.height),
        fps: report.fps.or(probe.fps),
        pix_fmt: probe.pix_fmt.clone().or(report.pix_fmt.clone()),
        bit_depth: probe.bit_depth.or(report.bit_depth),
        b_frames: probe.b_frames.or(report.b_frames),
        gop_frames: probe.gop_frames.or(report.gop_frames),
        audio_codec: report.audio_codec.clone().or(probe.audio_codec.clone()),
        audio_sample_rate: report.audio_sample_rate.or(probe.audio_sample_rate),
        audio_channels: report.audio_channels.or(probe.audio_channels),
        audio_bitrate_kbps: probe.audio_bitrate_kbps.or(report.audio_bitrate_kbps),
        video_bitrate_kbps: probe.video_bitrate_kbps.or(report.video_bitrate_kbps),
    }
}

struct CopyVerifyInflightGuard(Arc<AtomicBool>);

impl Drop for CopyVerifyInflightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Selects a cached actual-fingerprint copy group for the current candidate
/// pool. Only candidates from the metadata-prefiltered group that also have a
/// complete, compatible cached actual fingerprint are eligible.
fn cached_copy_group(
    candidates: &[CandidateSource],
    metadata_indices: &[usize],
    cache: &CopyVerifyCache,
    required: usize,
) -> Option<(CopyGroup, Vec<usize>)> {
    let mut verified: Vec<(usize, CopyFingerprint)> = Vec::new();
    let mut seen_ids = HashSet::new();
    for &index in metadata_indices {
        let Some(candidate) = candidates.get(index) else {
            continue;
        };
        if !seen_ids.insert(candidate.id.as_str()) {
            continue;
        }
        let Some(entry) = cache
            .candidates
            .iter()
            .find(|entry| entry.candidate_id == candidate.id)
        else {
            continue;
        };
        if copy_fingerprint_is_verified(&entry.fingerprint) {
            verified.push((index, entry.fingerprint.clone()));
        }
    }
    if verified.len() < required {
        return None;
    }
    let mut best: Option<(Vec<usize>, CopyFingerprint)> = None;
    for (_, anchor) in &verified {
        let mut indices: Vec<usize> = verified
            .iter()
            .filter(|(_, fingerprint)| anchor.compatible_with(fingerprint))
            .map(|(index, _)| *index)
            .collect();
        indices.sort_unstable();
        if indices.len() >= required
            && best
                .as_ref()
                .is_none_or(|(current, _)| indices.len() > current.len())
        {
            best = Some((indices, anchor.clone()));
        }
    }
    best.map(|(candidate_indices, fingerprint)| {
        let group = CopyGroup {
            candidate_indices: candidate_indices.clone(),
            fingerprint,
        };
        (group, candidate_indices)
    })
}

/// True when an actual fingerprint has enough complete, copy-safe parameters
/// to be trusted from the persistent cache. Missing video geometry/frame rate
/// or audio parameters conservatively fall back to normalization.
fn copy_fingerprint_is_verified(fingerprint: &CopyFingerprint) -> bool {
    if !fingerprint.video_codec.eq_ignore_ascii_case("h264") {
        return false;
    }
    let Some(width) = fingerprint.width else {
        return false;
    };
    let Some(height) = fingerprint.height else {
        return false;
    };
    if width == 0 || height == 0 || fingerprint.fps.is_none() {
        return false;
    }
    let Some(pix_fmt) = fingerprint.pix_fmt.as_deref() else {
        return false;
    };
    let pix_fmt = pix_fmt.to_ascii_lowercase();
    if !pix_fmt.starts_with("yuv420p")
        || pix_fmt.contains("10")
        || pix_fmt.contains("12")
        || fingerprint.bit_depth != Some(8)
    {
        return false;
    }
    fingerprint.audio_codec.as_deref() == Some("aac_low")
        && fingerprint.audio_sample_rate.is_some()
        && fingerprint.audio_channels.is_some()
        && fingerprint.audio_bitrate_kbps.is_some()
}

/// Runs bounded copy verification off the actor mailbox. Candidate fetches are
/// launched concurrently under one shared deadline so a slow/invalid candidate
/// cannot starve healthy candidates or delay a playback request.
#[allow(clippy::too_many_arguments)]
async fn verify_copy_group_background(
    actor_id: String,
    candidates: Vec<CandidateSource>,
    candidate_indices: Vec<usize>,
    required: usize,
    state_dir: PathBuf,
    verify_dir: PathBuf,
    ffprobe_path: PathBuf,
    output_fingerprint: OutputFingerprint,
    total_budget: Duration,
    inflight: Arc<AtomicBool>,
) {
    let _guard = CopyVerifyInflightGuard(inflight);
    let deadline = Instant::now() + total_budget;
    let Ok(client) = reqwest::Client::builder()
        .timeout(total_budget)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
    else {
        return;
    };

    let mut handles = Vec::new();
    for index in candidate_indices
        .into_iter()
        .take(COPY_VERIFY_MAX_CANDIDATES)
    {
        let Some(candidate) = candidates.get(index).cloned() else {
            continue;
        };
        let client = client.clone();
        let verify_dir = verify_dir.clone();
        let ffprobe_path = ffprobe_path.clone();
        let output_fingerprint = output_fingerprint.clone();
        handles.push(tokio::spawn(async move {
            let fingerprint = verify_copy_candidate(
                &client,
                &candidate,
                deadline,
                &ffprobe_path,
                &verify_dir,
                &output_fingerprint,
            )
            .await?;
            Some((index, candidate.id, fingerprint))
        }));
    }

    let mut entries = Vec::new();
    for handle in handles {
        if let Ok(Some((_index, candidate_id, fingerprint))) = handle.await {
            entries.push(CachedCopyCandidate {
                candidate_id,
                fingerprint,
            });
        }
    }
    entries.sort_by(|left, right| left.candidate_id.cmp(&right.candidate_id));
    entries.dedup_by(|left, right| left.candidate_id == right.candidate_id);
    if entries.len() < required {
        return;
    }
    let verified = entries.len();
    match store_copy_verify_cache(&state_dir, &actor_id, entries) {
        Ok(()) => info!(
            actor_id = %actor_id,
            verified,
            budget_ms = total_budget.as_millis(),
            "persisted background copy fingerprint verification"
        ),
        Err(error) => warn!(
            actor_id = %actor_id,
            verified,
            %error,
            "failed to persist background copy fingerprint verification"
        ),
    }
}

async fn verify_copy_candidate(
    client: &reqwest::Client,
    candidate: &CandidateSource,
    deadline: Instant,
    ffprobe_path: &std::path::Path,
    verify_dir: &std::path::Path,
    output_fingerprint: &OutputFingerprint,
) -> Option<CopyFingerprint> {
    let segment = fetch_copy_verify_segment(client, candidate, deadline).await?;
    let requirements = TsRequirements {
        require_h264: true,
        require_sps_pps: true,
        require_first_frame_idr: true,
        require_audio_aac_lc: false,
        ..TsRequirements::default()
    };
    let report = validate_ts_bytes(&segment, &requirements).ok()?;
    // Copy re-encodes the source audio to AAC-LC; a source without an audio
    // stream cannot produce a compliant copy output.
    report.audio_pid?;

    tokio::fs::create_dir_all(verify_dir).await.ok()?;
    let counter = COPY_VERIFY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = verify_dir.join(format!("{}-{counter}.ts", std::process::id()));
    if tokio::fs::write(&path, &segment).await.is_err() {
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    // `probe_segment` enforces a 500ms minimum timeout internally; refuse to
    // start a probe that could exceed this task's total budget.
    if remaining < Duration::from_millis(500) {
        let _ = tokio::fs::remove_file(&path).await;
        return None;
    }
    let probe_timeout = remaining.min(Duration::from_secs(2));
    let probe_result = probe_segment(ffprobe_path, &path, probe_timeout).await;
    let _ = tokio::fs::remove_file(&path).await;
    let probe = probe_result.ok()?;
    if probe.video_codec.as_deref() != Some("h264") || probe.audio_codec.is_none() {
        return None;
    }

    let mut fingerprint =
        merge_copy_fingerprints(&report.copy_fingerprint(), &probe.copy_fingerprint());
    // Copy always re-encodes audio to the configured AAC-LC output.
    fingerprint.audio_codec = Some("aac_low".to_string());
    fingerprint.audio_sample_rate = Some(output_fingerprint.audio_sample_rate);
    fingerprint.audio_channels = Some(output_fingerprint.audio_channels);
    fingerprint.audio_bitrate_kbps = Some(output_fingerprint.audio_bitrate_kbps);
    copy_fingerprint_is_verified(&fingerprint).then_some(fingerprint)
}

/// Adaptive channel-level reconnect grace:
/// `max(min_grace, 2 * target_segment + startup_budget)` capped at `max_grace`.
pub fn adaptive_grace_formula(settings: &Settings) -> f64 {
    let formula = 2.0 * settings.segment_seconds + settings.reconnect_grace_startup_budget_seconds;
    let grace = formula
        .max(settings.reconnect_grace_min_seconds)
        .min(settings.reconnect_grace_max_seconds);
    if grace.is_finite() {
        grace.max(0.0)
    } else {
        0.0
    }
}

fn channel_dir(runtime_dir: &std::path::Path, key: &ChannelKey) -> PathBuf {
    runtime_dir.join("hls").join(key.as_str())
}

const COPY_VERIFY_MAX_CANDIDATES: usize = 4;
const COPY_VERIFY_MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;
const COPY_VERIFY_MAX_SEGMENT_BYTES: usize = 8 * 1024 * 1024;
static COPY_VERIFY_COUNTER: AtomicU64 = AtomicU64::new(0);

fn copy_verify_headers(
    candidate: &crate::domain::source::CandidateSource,
) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    for (key, value) in &candidate.headers {
        let Ok(name) = reqwest::header::HeaderName::from_bytes(key.as_bytes()) else {
            continue;
        };
        let Ok(value) = reqwest::header::HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(name, value);
    }
    headers
}

/// Fetches the first complete media segment of a candidate for the Gate A copy
/// eligibility check. Bounded by the supplied deadline and byte caps.
async fn fetch_copy_verify_segment(
    client: &reqwest::Client,
    candidate: &crate::domain::source::CandidateSource,
    deadline: Instant,
) -> Option<Vec<u8>> {
    let mut current = reqwest::Url::parse(&candidate.url).ok()?;
    let headers = copy_verify_headers(candidate);
    for _ in 0..3 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let mut response = tokio::time::timeout(
            remaining,
            client.get(current.clone()).headers(headers.clone()).send(),
        )
        .await
        .ok()?
        .ok()?;
        if !response.status().is_success() {
            return None;
        }
        // Stream with a hard cap: Content-Length is only an early reject, so
        // chunked / length-less responses cannot grow memory before the limit
        // is checked.
        let bytes = read_response_limited(
            &mut response,
            COPY_VERIFY_MAX_PLAYLIST_BYTES,
            Some(deadline),
        )
        .await
        .ok()?;
        if bytes.is_empty() {
            return None;
        }
        match m3u8_rs::parse_playlist(&bytes).ok()?.1 {
            m3u8_rs::Playlist::MasterPlaylist(master) => {
                let variant = master.variants.into_iter().max_by_key(|v| v.bandwidth)?;
                if variant.uri.trim().is_empty() {
                    return None;
                }
                current = current.join(variant.uri.trim()).ok()?;
            }
            m3u8_rs::Playlist::MediaPlaylist(playlist) => {
                let segment = playlist
                    .segments
                    .into_iter()
                    .find(|segment| !segment.uri.trim().is_empty())?;
                let segment_url = current.join(segment.uri.trim()).ok()?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                let mut response = tokio::time::timeout(
                    remaining,
                    client.get(segment_url).headers(headers.clone()).send(),
                )
                .await
                .ok()?
                .ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let bytes = read_response_limited(
                    &mut response,
                    COPY_VERIFY_MAX_SEGMENT_BYTES,
                    Some(deadline),
                )
                .await
                .ok()?;
                if bytes.is_empty() {
                    return None;
                }
                return Some(bytes);
            }
        }
    }
    None
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u128::from(u64::MAX)) as u64
        })
}

fn system_time_rfc3339(time: SystemTime) -> String {
    let datetime: DateTime<Utc> = time.into();
    datetime.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn move_file(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    match tokio::fs::rename(source, destination).await {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            tokio::fs::copy(source, destination).await?;
            let _ = tokio::fs::remove_file(source).await;
            if destination.exists() {
                Ok(())
            } else {
                Err(rename_error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        adaptive_grace_formula, channel_dir, empty_snapshot, fetch_copy_verify_segment,
        merge_copy_fingerprints,
    };
    use crate::config::Settings;
    use crate::domain::channel::{ChannelDefinition, ChannelKey, ChannelState};
    use crate::domain::source::{CandidateSource, SourceMetadata, SourceOrigin};

    fn test_channel(key: &str, count: usize) -> ChannelDefinition {
        let candidates = (0..count)
            .map(|index| CandidateSource {
                id: format!("source-{index}"),
                url: "http://user:secret@example.com/live/index.m3u8?token=abc#frag".to_string(),
                headers: BTreeMap::new(),
                origin: SourceOrigin::Hls,
                metadata: SourceMetadata::default(),
            })
            .collect();
        ChannelDefinition {
            key: ChannelKey::from_trusted(key),
            name: "CCTV-1".to_string(),
            category: "央视".to_string(),
            candidates,
        }
    }

    #[test]
    fn playlist_body_is_not_serialized_in_runtime_snapshots() {
        let settings = Settings::default();
        let channel = test_channel("key", 1);
        let mut snapshot = empty_snapshot(&channel, &settings, 0);
        snapshot.state = ChannelState::Playing;
        snapshot.profile = Some("copy".to_string());
        snapshot.encoder = Some("copy".to_string());
        snapshot.hardware_decode = Some(false);
        snapshot.health_score = 100.0;
        snapshot.buffer_occupancy_seconds = 6.0;
        snapshot.idle_remaining_seconds = 50.0;
        snapshot.last_access_unix_ms = 0;
        snapshot.playlist_ready = true;
        snapshot.media_sequence = Some(0);
        snapshot.target_duration = Some(3);
        snapshot.discontinuity_sequence = Some(0);
        snapshot.latest_published_segment = Some(1);
        snapshot.next_media_sequence = 4;
        snapshot.playlist_body = Some("#EXTM3U".to_string());
        let json = serde_json::to_string(&snapshot).expect("snapshot must serialize");
        assert!(!json.contains("#EXTM3U"));
        assert!(json.contains("\"state\":\"playing\""));
        assert!(json.contains("\"last_error_class\""));
        assert!(json.contains("\"segments_published_total\""));
        assert!(json.contains("\"reconnect_attempt\""));
    }

    #[test]
    fn adaptive_grace_matches_gate_a_formula_and_hard_cap() {
        let settings = Settings {
            segment_seconds: 2.0,
            reconnect_grace_min_seconds: 10.0,
            reconnect_grace_max_seconds: 20.0,
            reconnect_grace_startup_budget_seconds: 8.0,
            ..Settings::default()
        };
        // max(10, 2*2 + 8) = 12
        assert!((adaptive_grace_formula(&settings) - 12.0).abs() < 1e-9);
        // 4s copy segments: max(10, 16) = 16 >= 15
        let four_second = Settings {
            segment_seconds: 4.0,
            ..settings.clone()
        };
        assert!(adaptive_grace_formula(&four_second) >= 15.0);
        // Very large segments are capped at 20s.
        let capped = Settings {
            segment_seconds: 30.0,
            ..settings
        };
        assert!((adaptive_grace_formula(&capped) - 20.0).abs() < 1e-9);
        // Compat profile: zero min/max means no grace.
        let mut compat = Settings::default();
        compat.apply_compat_profile();
        assert_eq!(adaptive_grace_formula(&compat), 0.0);
    }

    #[test]
    fn copy_fingerprint_merge_prefers_probe_details() {
        let report = crate::hls::output_profile::CopyFingerprint {
            video_codec: "h264".to_string(),
            video_profile: Some("high".to_string()),
            video_level: Some("3.1".to_string()),
            width: Some(1280),
            height: Some(720),
            fps: Some(crate::hls::output_profile::RationalFps::new(25, 1)),
            pix_fmt: None,
            bit_depth: None,
            b_frames: None,
            gop_frames: None,
            audio_codec: Some("aac_low".to_string()),
            audio_sample_rate: Some(48_000),
            audio_channels: Some(2),
            audio_bitrate_kbps: None,
            video_bitrate_kbps: None,
        };
        let probe = crate::hls::output_profile::CopyFingerprint {
            video_codec: "h264".to_string(),
            video_profile: Some("high".to_string()),
            video_level: Some("3.1".to_string()),
            width: Some(1280),
            height: Some(720),
            fps: Some(crate::hls::output_profile::RationalFps::new(25, 1)),
            pix_fmt: Some("yuv420p".to_string()),
            bit_depth: Some(8),
            b_frames: Some(false),
            gop_frames: None,
            audio_codec: Some("aac_low".to_string()),
            audio_sample_rate: Some(48_000),
            audio_channels: Some(2),
            audio_bitrate_kbps: Some(128),
            video_bitrate_kbps: None,
        };
        let merged = merge_copy_fingerprints(&report, &probe);
        assert_eq!(merged.pix_fmt.as_deref(), Some("yuv420p"));
        assert_eq!(merged.b_frames, Some(false));
        assert!(merged.compatible_with(&report));
    }

    #[test]
    fn state_dir_is_outside_disposable_hls_tree() {
        let directory = tempfile::tempdir().expect("temp dir");
        let runtime = directory.path().join("runtime");
        let channel = test_channel("chan", 1);
        let state_dir = crate::hls::sequence_state::resolve_state_dir(&runtime, None);
        assert!(!state_dir.starts_with(channel_dir(&runtime, &channel.key)));
        assert!(state_dir.starts_with(&runtime));
        assert_eq!(
            state_dir.file_name().and_then(|n| n.to_str()),
            Some("state")
        );
    }

    #[test]
    fn actor_defaults_require_persistent_sequence_reservations() {
        let settings = Settings::default();
        assert!(settings.persist_sequence_state);
        assert!(settings.sequence_reservation_block >= 128);
    }

    async fn spawn_copy_verify_server(
        playlist: String,
        segment_total: usize,
        chunk_delay: std::time::Duration,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let written = Arc::new(AtomicU64::new(0));
        let written_task = written.clone();
        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = [0u8; 4096];
                let n = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..n]);
                if request.starts_with("GET /segment.ts") {
                    let header =
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
                    if socket.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    written_task.fetch_add(header.len() as u64, Ordering::SeqCst);
                    let chunk = vec![b's'; 64 * 1024];
                    let mut sent = 0usize;
                    while sent < segment_total {
                        let take = (segment_total - sent).min(chunk.len());
                        if socket.write_all(&chunk[..take]).await.is_err() {
                            break;
                        }
                        written_task.fetch_add(take as u64, Ordering::SeqCst);
                        sent += take;
                        if !chunk_delay.is_zero() {
                            tokio::time::sleep(chunk_delay).await;
                        }
                    }
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nConnection: close\r\n\r\n{playlist}"
                    );
                    if socket.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    written_task.fetch_add(header.len() as u64, Ordering::SeqCst);
                }
            }
        });
        (format!("http://{addr}"), written, handle)
    }

    fn copy_verify_candidate(base: &str) -> CandidateSource {
        CandidateSource {
            id: "candidate".to_string(),
            url: format!("{base}/index.m3u8"),
            headers: BTreeMap::new(),
            origin: SourceOrigin::Hls,
            metadata: SourceMetadata::default(),
        }
    }

    const COPY_VERIFY_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";

    #[tokio::test]
    async fn copy_verify_streams_chunked_segment_and_stops_at_hard_cap() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        // 32 MiB over a length-less/chunked response: the 8 MiB hard cap must
        // stop reading well before the full body is consumed.
        let (base, written, server) = spawn_copy_verify_server(
            COPY_VERIFY_PLAYLIST.to_string(),
            32 * 1024 * 1024,
            Duration::from_millis(1),
        )
        .await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .expect("client");
        let candidate = copy_verify_candidate(&base);
        let started = Instant::now();
        let result =
            fetch_copy_verify_segment(&client, &candidate, Instant::now() + Duration::from_secs(6))
                .await;
        let elapsed = started.elapsed();
        server.abort();
        assert!(
            result.is_none(),
            "oversized chunked segment must be rejected"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "copy verification waited for the full oversized body: {elapsed:?}"
        );
        let written = written.load(Ordering::SeqCst);
        assert!(
            written < 32 * 1024 * 1024,
            "copy verification read the full oversized body: {written} bytes"
        );
    }

    #[tokio::test]
    async fn copy_verify_accepts_small_length_less_segment() {
        use std::time::{Duration, Instant};

        let (base, _written, server) =
            spawn_copy_verify_server(COPY_VERIFY_PLAYLIST.to_string(), 1024, Duration::ZERO).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .build()
            .expect("client");
        let candidate = copy_verify_candidate(&base);
        let result =
            fetch_copy_verify_segment(&client, &candidate, Instant::now() + Duration::from_secs(3))
                .await;
        server.abort();
        assert_eq!(result.map(|bytes| bytes.len()), Some(1024));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sequence_store_reopens_after_temporary_lock_with_backoff() {
        use std::fs::OpenOptions;
        use std::os::unix::io::AsRawFd;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use tokio::sync::Semaphore;

        use super::spawn_channel_actor;
        use crate::config::TranscodeMode;
        use crate::hls::producer::ProducerConfig;
        use crate::hls::segment_store::SegmentStore;
        use crate::hls::sequence_state::{SequenceStateStore, resolve_state_dir};

        let directory = tempfile::tempdir().expect("temp dir");
        let runtime = directory.path().join("runtime");
        let state_dir = resolve_state_dir(&runtime, None);
        let actor_id = "actor-open-retry";
        let state_path = state_dir.join("channels").join(format!("{actor_id}.json"));

        // Seed an existing high-water state: the actor must adopt it when the
        // store finally reopens instead of restarting at sequence 0.
        let mut seeded =
            SequenceStateStore::open_with_legacy(&state_dir, actor_id, None, 128).expect("seed");
        seeded
            .ensure_reserved(127, Some(3))
            .expect("seed reservation");
        drop(seeded);
        let before: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).expect("state"))
                .expect("json");
        let epoch_before = before["epoch"].as_u64().expect("epoch");
        assert!(epoch_before >= 1);

        // Hold the sequence lock to simulate a transient startup failure.
        let lock_path = state_dir.join("channels").join(format!("{actor_id}.lock"));
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("lock file");
        // SAFETY: lock_file owns a valid descriptor for the duration of the call.
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "test must hold the sequence lock");

        let settings = Settings {
            runtime_dir: Some(runtime.clone()),
            persist_sequence_state: true,
            sequence_reservation_block: 128,
            poll_interval_ms: 20,
            transcode_mode: TranscodeMode::Normalize,
            startup_timeout_seconds: 1.0,
            playlist_wait_seconds: 0.2,
            ..Settings::default()
        };
        let channel = ChannelDefinition {
            key: ChannelKey::from_trusted("retry-channel"),
            name: "Retry".to_string(),
            category: "Test".to_string(),
            candidates: Vec::new(),
        };
        let producer_config = ProducerConfig::from_settings(&settings, runtime.clone());
        let handle = spawn_channel_actor(
            channel,
            actor_id.to_string(),
            Arc::new(settings.clone()),
            producer_config,
            Arc::new(Semaphore::new(1)),
            SegmentStore::new(),
        )
        .await
        .expect("spawn actor with failing sequence open");

        // While the lock is held the actor must not touch the persisted state.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let locked_state: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).expect("state"))
                .expect("json");
        assert_eq!(
            locked_state["epoch"].as_u64(),
            Some(epoch_before),
            "actor must not reopen while the lock is held"
        );

        // Release the lock; the first backoff is ~1s, so recovery happens
        // within a few seconds without restarting the actor.
        drop(lock_file);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reopened = false;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&state_path)
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
                && value["epoch"]
                    .as_u64()
                    .is_some_and(|epoch| epoch > epoch_before)
            {
                reopened = true;
                let last_published = value["last_published_sequence"].as_u64();
                let reserved = value["next_media_seq_reserved"].as_u64().unwrap_or(0);
                assert!(
                    reserved >= 128,
                    "reopened store must preserve the high-water mark: {value}"
                );
                assert!(
                    last_published.is_some_and(|sequence| sequence >= 127),
                    "reopened actor must not regress published sequences: {value}"
                );
                assert!(
                    value["discontinuity_sequence_high_water"]
                        .as_u64()
                        .is_some_and(|disc| disc >= 3),
                    "reopened actor must preserve discontinuity high-water: {value}"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            reopened,
            "actor did not reopen the sequence store after the lock was released"
        );
        handle.shutdown().await;
    }
}
