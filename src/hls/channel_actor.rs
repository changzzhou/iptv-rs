//! Per-channel actor: one mailbox owns selection, failover, hold-back and
//! producer lifecycle for a channel while HTTP handlers only read snapshots.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::config::{Settings, TranscodeMode};
use crate::domain::channel::{ChannelDefinition, ChannelKey, ChannelState};
use crate::domain::health::{
    HealthConfig, HealthTracker, SourceBackoff, SwitchDecision, SwitchGuard, SwitchReason,
};
use crate::domain::playlist::{PlaylistConfig, PlaylistRender, PlaylistWriter};
use crate::domain::source::SourceOrigin;
use crate::hls::producer::{
    NormalizePipeline, ProducerConfig, ProducerEvent, ProducerHandle, ProducerProfile,
    VideoStrategy, resolve_video_strategy, spawn_producer,
};
use crate::hls::segment_store::SegmentStore;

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

/// Local runtime view of the active candidate.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveSourceSnapshot {
    pub index: usize,
    pub id: String,
    pub url: String,
    pub origin: SourceOrigin,
}

/// One recent automatic source switch, including both endpoint health scores.
#[derive(Debug, Clone, Serialize)]
pub struct SwitchEvent {
    pub at: String,
    pub reason: String,
    pub from_source: ActiveSourceSnapshot,
    pub to_source: ActiveSourceSnapshot,
    pub elapsed_ms: u64,
    pub health_before: f64,
    pub health_after: f64,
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
    pub last_switch_reason: Option<String>,
    pub recent_switches: Vec<SwitchEvent>,
    pub producer_pid: Option<u32>,
    pub playlist_ready: bool,
    pub media_sequence: Option<u64>,
    pub target_duration: Option<u64>,
    pub discontinuity_sequence: Option<u64>,
    pub latest_published_segment: Option<u64>,
    pub next_media_sequence: u64,
    #[serde(skip)]
    pub playlist_body: Option<String>,
}

struct ChannelShared {
    snapshot_tx: watch::Sender<Arc<ChannelSnapshot>>,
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
    key: ChannelKey,
    shared: Arc<ChannelShared>,
    commands: mpsc::Sender<ActorCommand>,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ChannelHandle {
    /// Returns the channel key.
    pub fn key(&self) -> &ChannelKey {
        &self.key
    }

    /// Returns the latest runtime snapshot without contacting the actor.
    pub fn snapshot(&self) -> Arc<ChannelSnapshot> {
        self.shared.snapshot()
    }

    /// Subscribes to snapshot changes.
    pub fn subscribe(&self) -> watch::Receiver<Arc<ChannelSnapshot>> {
        self.shared.subscribe()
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

    /// Waits asynchronously for the startup buffer to produce a playlist.
    pub async fn wait_for_playlist(
        &self,
        timeout: Duration,
    ) -> Result<Arc<ChannelSnapshot>, PlaylistWaitError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut receiver = self.shared.subscribe();
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if snapshot.playlist_ready && snapshot.playlist_body.is_some() {
                return Ok(snapshot);
            }
            if snapshot.state == ChannelState::FailedIdle && snapshot.last_error.is_some() {
                return Err(PlaylistWaitError::Unavailable(
                    snapshot
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "stream failed".to_string()),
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
}

enum ActorCommand {
    EnsurePlaying {
        reply: oneshot::Sender<Result<(), EnsureError>>,
    },
    Touch,
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

pub(crate) async fn spawn_channel_actor(
    channel: ChannelDefinition,
    settings: Arc<Settings>,
    producer_config: ProducerConfig,
    budget: Arc<Semaphore>,
    segments: SegmentStore,
) -> anyhow::Result<Arc<ChannelHandle>> {
    let key = channel.key.clone();
    let segments_dir = segments_dir(&producer_config.runtime_dir, &key);
    tokio::fs::create_dir_all(&segments_dir).await?;

    let initial = ChannelSnapshot {
        key: key.as_str().to_string(),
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
        last_switch_reason: None,
        recent_switches: Vec::new(),
        producer_pid: None,
        playlist_ready: false,
        media_sequence: None,
        target_duration: None,
        discontinuity_sequence: None,
        latest_published_segment: None,
        next_media_sequence: 0,
        playlist_body: None,
    };
    let (snapshot_tx, _) = watch::channel(Arc::new(initial));
    let shared = Arc::new(ChannelShared { snapshot_tx });
    let (command_tx, command_rx) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(128);

    let actor = ChannelActor::new(
        channel,
        settings,
        producer_config,
        budget,
        segments,
        event_tx,
        command_rx,
        event_rx,
        shared.clone(),
    );
    let join = tokio::spawn(actor.run());

    Ok(Arc::new(ChannelHandle {
        key,
        shared,
        commands: command_tx,
        join: Mutex::new(Some(join)),
    }))
}

struct ChannelActor {
    channel: ChannelDefinition,
    settings: Arc<Settings>,
    producer_config: ProducerConfig,
    video_strategy: VideoStrategy,
    normalize_pipeline: NormalizePipeline,
    auto_copy_fallback_used: bool,
    hw_decode_fallback_used: bool,
    budget: Arc<Semaphore>,
    segments: SegmentStore,
    event_tx: mpsc::Sender<ProducerEvent>,
    command_rx: mpsc::Receiver<ActorCommand>,
    event_rx: mpsc::Receiver<ProducerEvent>,
    shared: Arc<ChannelShared>,
    segments_dir: PathBuf,

    state: ChannelState,
    last_access: Instant,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    current_producer: Option<ProducerHandle>,
    retired_producers: Vec<ProducerHandle>,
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
    producer_pid: Option<u32>,

    playlist: PlaylistWriter,
    last_render: Option<PlaylistRender>,
    next_media_seq: u64,
    pending_discontinuity: bool,
    last_segment_completed_at: Option<Instant>,
    switching_target: Option<(usize, u64)>,
    evicted_files: HashMap<u64, Instant>,
    attempt_dirs: HashMap<u64, PathBuf>,
}

impl ChannelActor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        channel: ChannelDefinition,
        settings: Arc<Settings>,
        producer_config: ProducerConfig,
        budget: Arc<Semaphore>,
        segments: SegmentStore,
        event_tx: mpsc::Sender<ProducerEvent>,
        command_rx: mpsc::Receiver<ActorCommand>,
        event_rx: mpsc::Receiver<ProducerEvent>,
        shared: Arc<ChannelShared>,
    ) -> Self {
        let playlist = PlaylistWriter::new(PlaylistConfig {
            channel_key: channel.key.as_str().to_string(),
            segment_seconds: settings.segment_seconds,
            holdback_seconds: settings.holdback_seconds,
            startup_min_segments: settings.startup_min_segments,
            window_seconds: settings.playlist_window_seconds,
        });
        let switch_guard = SwitchGuard::new(
            settings.switch_cooldown_seconds,
            settings.max_auto_switches,
            settings.auto_switch_window_seconds,
        );
        let backoffs = (0..channel.candidates.len())
            .map(|_| SourceBackoff::default())
            .collect();
        let segments_dir = segments_dir(&producer_config.runtime_dir, &channel.key);
        let video_strategy = resolve_video_strategy(settings.transcode_mode, &channel.candidates);
        let normalize_pipeline = producer_config.normalize_pipeline;
        Self {
            channel,
            settings,
            producer_config,
            video_strategy,
            normalize_pipeline,
            auto_copy_fallback_used: false,
            hw_decode_fallback_used: false,
            budget,
            segments,
            event_tx,
            command_rx,
            event_rx,
            shared,
            segments_dir,
            state: ChannelState::Idle,
            last_access: Instant::now(),
            permit: None,
            current_producer: None,
            retired_producers: Vec::new(),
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
            producer_pid: None,
            playlist,
            last_render: None,
            next_media_seq: 0,
            pending_discontinuity: false,
            last_segment_completed_at: None,
            switching_target: None,
            evicted_files: HashMap::new(),
            attempt_dirs: HashMap::new(),
        }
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
            self.publish_snapshot();
            return Err(EnsureError::NoCandidates);
        }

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
        self.reset_session_state();
        let initial_index = self.choose_initial_candidate(now);
        self.spawn_producer_for(initial_index, false, now).await;
        self.publish_snapshot();
        Ok(())
    }

    fn reset_session_state(&mut self) {
        self.video_strategy =
            resolve_video_strategy(self.settings.transcode_mode, &self.channel.candidates);
        self.normalize_pipeline = self.producer_config.normalize_pipeline;
        self.auto_copy_fallback_used = false;
        self.hw_decode_fallback_used = false;
        self.last_error = None;
        self.last_switch_reason = None;
        self.active_source_started_at = None;
        self.producer_pid = None;
        self.active_candidate = None;
        self.previous_candidate = None;
        self.health = None;
        self.playlist = PlaylistWriter::new(PlaylistConfig {
            channel_key: self.channel.key.as_str().to_string(),
            segment_seconds: self.settings.segment_seconds,
            holdback_seconds: self.settings.holdback_seconds,
            startup_min_segments: self.settings.startup_min_segments,
            window_seconds: self.settings.playlist_window_seconds,
        });
        self.last_render = None;
        self.pending_discontinuity = false;
        self.last_segment_completed_at = None;
        self.switching_target = None;
        self.evicted_files.clear();
    }

    fn choose_initial_candidate(&self, now: Instant) -> usize {
        self.backoffs
            .iter()
            .enumerate()
            .find(|(_, backoff)| !backoff.is_frozen(now))
            .map_or(0, |(index, _)| index)
    }

    fn select_next_candidate(&self, now: Instant, current: usize) -> Option<usize> {
        let count = self.channel.candidates.len();
        if count < 2 {
            return None;
        }
        for offset in 1..=count {
            let index = (current + offset) % count;
            if index != current && !self.backoffs[index].is_frozen(now) {
                return Some(index);
            }
        }
        self.previous_candidate
            .filter(|previous| *previous != current && *previous < count)
            .or_else(|| {
                (0..count)
                    .filter(|index| *index != current)
                    .min_by_key(|index| self.backoffs[*index].consecutive_failures())
            })
    }

    async fn spawn_producer_for(&mut self, index: usize, switching: bool, now: Instant) {
        let Some(source) = self.channel.candidates.get(index).cloned() else {
            self.fail_session("candidate index is out of range").await;
            return;
        };
        self.generation = self.generation.saturating_add(1);
        let generation = self.generation;
        let attempt_dir = self
            .producer_config
            .runtime_dir
            .join("hls")
            .join(self.channel.key.as_str())
            .join(format!("attempt-{generation}-source-{index}"));
        self.attempt_dirs.insert(generation, attempt_dir);

        let handle = spawn_producer(
            generation,
            self.channel.key.as_str(),
            index,
            &source,
            &self.producer_config,
            ProducerProfile {
                video_strategy: self.video_strategy,
                normalize_pipeline: self.normalize_pipeline,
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
        self.pending_discontinuity = switching;
        self.last_segment_completed_at = None;
        if switching {
            self.state = ChannelState::Switching;
            self.switching_target = Some((index, self.next_media_seq));
        } else {
            self.state = ChannelState::Starting;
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
            profile,
            encoder,
            pipeline,
            hardware_decode,
            switching,
            "starting ffmpeg producer"
        );
    }

    async fn handle_producer_event(&mut self, event: ProducerEvent) {
        let now = Instant::now();
        match event {
            ProducerEvent::Started { generation, pid } => {
                if generation == self.generation && self.state.is_capacity_user() {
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
                if generation != self.generation || !self.state.is_capacity_user() {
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
                if generation == self.generation && self.state.is_capacity_user() {
                    if let Some(health) = self.health.as_mut() {
                        health.record_progress(now, out_time_us);
                    }
                }
            }
            ProducerEvent::Error {
                generation,
                immediate,
                message,
            } => {
                if generation != self.generation
                    || !self.state.is_capacity_user()
                    || self.current_producer.is_none()
                {
                    return;
                }
                if let Some(health) = self.health.as_mut() {
                    health.record_error(now, immediate);
                }
                self.last_error = Some(message);
                if immediate {
                    let buffer = self.playlist.buffer_occupancy_seconds();
                    if let Some(health) = self.health.as_mut() {
                        if let SwitchDecision::Hard(reason) = health.evaluate(now, buffer) {
                            self.switch_source(now, reason).await;
                            return;
                        }
                    }
                }
                self.publish_snapshot();
            }
            ProducerEvent::PipelineError {
                generation,
                message,
            } => {
                if generation != self.generation
                    || !self.state.is_capacity_user()
                    || self.current_producer.is_none()
                {
                    return;
                }
                if self.video_strategy == VideoStrategy::Normalize
                    && self.normalize_pipeline == NormalizePipeline::QsvHardwareDecode
                    && !self.hw_decode_fallback_used
                    && let Some(fallback) = self.normalize_pipeline.fallback()
                    && let Some(current) = self.active_candidate
                {
                    self.hw_decode_fallback_used = true;
                    self.normalize_pipeline = fallback;
                    self.retire_current_producer();
                    self.last_error = Some(message.clone());
                    warn!(
                        channel = %self.channel.key,
                        generation,
                        candidate = current,
                        fallback = fallback.pipeline_name(),
                        message = %message,
                        "QSV hardware decode reported a source error; retrying same source with CPU decode"
                    );
                    self.spawn_producer_for(current, false, now).await;
                }
            }
            ProducerEvent::Exited {
                generation,
                success,
                code,
                last_stderr,
            } => {
                self.cleanup_attempt(generation).await;
                if generation != self.generation {
                    return;
                }
                let message = last_stderr
                    .last()
                    .cloned()
                    .unwrap_or_else(|| format!("ffmpeg exited (success={success}, code={code:?})"));
                let no_segment = self.last_segment_completed_at.is_none();
                let current_candidate = self.active_candidate;
                if no_segment && let Some(current) = current_candidate {
                    if self.video_strategy == VideoStrategy::Copy
                        && self.settings.transcode_mode == TranscodeMode::Auto
                        && !self.auto_copy_fallback_used
                    {
                        self.auto_copy_fallback_used = true;
                        self.video_strategy = VideoStrategy::Normalize;
                        self.current_producer = None;
                        self.last_error = Some(message.clone());
                        warn!(
                            channel = %self.channel.key,
                            generation,
                            candidate = current,
                            message = %message,
                            "auto copy failed before first segment; retrying same source with normalize"
                        );
                        self.spawn_producer_for(current, false, now).await;
                        return;
                    }
                    if self.video_strategy == VideoStrategy::Normalize
                        && self.normalize_pipeline == NormalizePipeline::QsvHardwareDecode
                        && !self.hw_decode_fallback_used
                        && let Some(fallback) = self.normalize_pipeline.fallback()
                    {
                        self.hw_decode_fallback_used = true;
                        self.normalize_pipeline = fallback;
                        self.current_producer = None;
                        self.last_error = Some(message.clone());
                        warn!(
                            channel = %self.channel.key,
                            generation,
                            candidate = current,
                            fallback = fallback.pipeline_name(),
                            message = %message,
                            "QSV hardware decode failed before first segment; retrying same source with CPU decode"
                        );
                        self.spawn_producer_for(current, false, now).await;
                        return;
                    }
                }
                warn!(
                    channel = %self.channel.key,
                    generation,
                    success,
                    code,
                    message = %message,
                    "producer exited; failing over"
                );
                self.current_producer = None;
                self.last_error = Some(message);
                self.switch_source(now, SwitchReason::SourceError).await;
            }
            ProducerEvent::Stopped { generation } => {
                self.cleanup_attempt(generation).await;
            }
        }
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
        let sequence = self.next_media_seq;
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
            return;
        }
        self.next_media_seq = self.next_media_seq.saturating_add(1);

        let duration = if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            self.settings.segment_seconds
        };
        let had_gap = self.last_segment_completed_at.is_some_and(|last| {
            now.saturating_duration_since(last).as_secs_f64() > self.settings.segment_seconds * 1.5
        });
        if had_gap {
            self.playlist.set_holdback_bypass();
        }
        self.last_segment_completed_at = Some(completed_at);
        let discontinuity = std::mem::take(&mut self.pending_discontinuity);
        self.playlist.push_segment(
            sequence,
            duration,
            completed_at,
            producer_index,
            discontinuity,
        );
        self.segments
            .insert(&self.channel.key, sequence, destination);

        if let Some(health) = self.health.as_mut() {
            health.record_segment(now, duration, bytes);
        }
        if let Some(backoff) = self.backoffs.get_mut(producer_index) {
            backoff.reset();
        }
        self.last_error = None;

        if self.state == ChannelState::Starting {
            self.state = ChannelState::Buffering;
        }
        self.refresh_playlist(now).await;
        self.publish_snapshot();
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        self.retired_producers
            .retain(|handle| !handle.is_finished());

        if self.state.is_capacity_user() {
            let elapsed = now
                .saturating_duration_since(self.last_access)
                .as_secs_f64();
            if elapsed >= self.settings.idle_seconds {
                info!(channel = %self.channel.key, "stopping idle channel");
                self.stop_session(false).await;
                return;
            }
        }

        if matches!(
            self.state,
            ChannelState::Starting
                | ChannelState::Buffering
                | ChannelState::Playing
                | ChannelState::Switching
        ) {
            self.refresh_playlist(now).await;
            self.expire_segment_files(now).await;

            let buffer = self.playlist.buffer_occupancy_seconds();
            let decision = self
                .health
                .as_mut()
                .map_or(SwitchDecision::Stay, |health| health.evaluate(now, buffer));
            match decision {
                SwitchDecision::Stay => {}
                SwitchDecision::Hard(reason) => {
                    self.switch_source(now, reason).await;
                }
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
        } else if self.state == ChannelState::FailedIdle {
            self.expire_segment_files(now).await;
        }

        if self.state != ChannelState::Idle {
            self.publish_snapshot();
        }
    }

    async fn refresh_playlist(&mut self, now: Instant) {
        let render = self.playlist.poll(now);
        if render.ready {
            if self.state == ChannelState::Buffering {
                self.state = ChannelState::Playing;
            }
            if self.state == ChannelState::Switching {
                if let Some((target_index, minimum_sequence)) = self.switching_target {
                    let target_visible = render.shown.iter().any(|segment| {
                        segment.source_index == target_index && segment.seq >= minimum_sequence
                    });
                    if target_visible {
                        self.state = ChannelState::Playing;
                        self.switching_target = None;
                    }
                }
            }
        }
        self.last_render = Some(render);
        let evicted = self.playlist.take_evicted();
        for segment in evicted {
            self.evicted_files.insert(segment.seq, segment.evicted_at);
        }
        if self.settings.segment_retention_seconds <= 0.0 {
            let expired: Vec<u64> = self.evicted_files.keys().copied().collect();
            for sequence in expired {
                self.remove_segment_file(sequence).await;
            }
        }
    }

    async fn expire_segment_files(&mut self, now: Instant) {
        let retention = Duration::from_secs_f64(self.settings.segment_retention_seconds);
        let expired: Vec<u64> = self
            .evicted_files
            .iter()
            .filter(|(_, evicted_at)| now.saturating_duration_since(**evicted_at) >= retention)
            .map(|(sequence, _)| *sequence)
            .collect();
        for sequence in expired {
            self.remove_segment_file(sequence).await;
        }
    }

    async fn remove_segment_file(&mut self, sequence: u64) {
        if let Some(entry) = self.segments.remove(&self.channel.key, sequence) {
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

    async fn switch_source(&mut self, now: Instant, reason: SwitchReason) {
        let Some(current) = self.active_candidate else {
            self.fail_session("no active candidate to switch from")
                .await;
            return;
        };
        let from_source = self.source_snapshot(current);
        let health_before = self.health.as_ref().map_or(0.0, |health| health.score(now));
        let elapsed_ms = self.active_source_started_at.map_or(0, |started| {
            now.saturating_duration_since(started)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        });
        if let Some(backoff) = self.backoffs.get_mut(current) {
            backoff.record_failure(now);
        }
        self.retire_current_producer();
        self.health = None;
        self.producer_pid = None;
        self.active_source_started_at = None;

        // Keep the old `previous_candidate` visible to selection so a failed
        // cold-start can roll back when no fresher candidate is available.
        let next = self.select_next_candidate(now, current);
        self.previous_candidate = Some(current);
        let Some(next) = next else {
            self.fail_session(&format!("all candidates exhausted after {reason}"))
                .await;
            return;
        };

        self.switch_count = self.switch_count.saturating_add(1);
        self.switch_guard.record_switch(now);
        self.last_switch_reason = Some(reason.to_string());
        info!(
            channel = %self.channel.key,
            from = current,
            to = next,
            reason = %reason,
            switch_count = self.switch_count,
            "switching source"
        );
        self.spawn_producer_for(next, true, now).await;
        let to_source = self.source_snapshot(next);
        let health_after = self.health.as_ref().map_or(0.0, |health| health.score(now));
        self.recent_switches.push_back(SwitchEvent {
            at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            reason: reason.to_string(),
            from_source,
            to_source,
            elapsed_ms,
            health_before,
            health_after,
        });
        while self.recent_switches.len() > 50 {
            self.recent_switches.pop_front();
        }
        self.publish_snapshot();
    }

    fn source_snapshot(&self, index: usize) -> ActiveSourceSnapshot {
        let candidate = &self.channel.candidates[index];
        ActiveSourceSnapshot {
            index,
            id: candidate.id.clone(),
            url: candidate.url.clone(),
            origin: candidate.origin,
        }
    }

    fn retire_current_producer(&mut self) {
        if let Some(handle) = self.current_producer.take() {
            handle.cancel();
            self.retired_producers.push(handle);
        }
    }

    async fn fail_session(&mut self, reason: &str) {
        warn!(channel = %self.channel.key, reason, "channel has no usable source");
        self.retire_current_producer();
        self.permit = None;
        self.health = None;
        self.producer_pid = None;
        self.active_candidate = None;
        self.active_source_started_at = None;
        self.last_error = Some(reason.to_string());
        self.state = ChannelState::FailedIdle;
        self.playlist = PlaylistWriter::new(PlaylistConfig {
            channel_key: self.channel.key.as_str().to_string(),
            segment_seconds: self.settings.segment_seconds,
            holdback_seconds: self.settings.holdback_seconds,
            startup_min_segments: self.settings.startup_min_segments,
            window_seconds: self.settings.playlist_window_seconds,
        });
        self.last_render = None;
        self.pending_discontinuity = false;
        self.last_segment_completed_at = None;
        self.switching_target = None;
        self.evicted_files.clear();
        self.clear_channel_segments().await;
        self.publish_snapshot();
    }

    async fn stop_session(&mut self, shutdown: bool) {
        if !shutdown {
            self.state = ChannelState::Stopping;
        }
        self.retire_current_producer();
        self.permit = None;
        self.health = None;
        self.producer_pid = None;
        self.active_candidate = None;
        self.active_source_started_at = None;
        self.last_error = None;
        self.playlist = PlaylistWriter::new(PlaylistConfig {
            channel_key: self.channel.key.as_str().to_string(),
            segment_seconds: self.settings.segment_seconds,
            holdback_seconds: self.settings.holdback_seconds,
            startup_min_segments: self.settings.startup_min_segments,
            window_seconds: self.settings.playlist_window_seconds,
        });
        self.last_render = None;
        self.pending_discontinuity = false;
        self.last_segment_completed_at = None;
        self.switching_target = None;
        self.evicted_files.clear();
        self.clear_channel_segments().await;
        self.state = ChannelState::Idle;
        self.last_access = Instant::now();
        self.publish_snapshot();
    }

    async fn clear_channel_segments(&mut self) {
        let entries = self.segments.remove_channel(&self.channel.key);
        for entry in entries {
            if let Err(error) = tokio::fs::remove_file(&entry.path).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    debug!(%error, path = %entry.path.display(), "failed to remove segment on stop");
                }
            }
        }
    }

    async fn cleanup_attempt(&mut self, generation: u64) {
        if let Some(path) = self.attempt_dirs.remove(&generation) {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
    }

    fn publish_snapshot(&self) {
        let now = Instant::now();
        let active_source = self.active_candidate.and_then(|index| {
            self.channel
                .candidates
                .get(index)
                .map(|candidate| ActiveSourceSnapshot {
                    index,
                    id: candidate.id.clone(),
                    url: candidate.url.clone(),
                    origin: candidate.origin,
                })
        });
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
        let render = self.last_render.as_ref();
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
            last_error: self.last_error.clone(),
            last_switch_reason: self.last_switch_reason.clone(),
            recent_switches: self.recent_switches.iter().cloned().collect(),
            producer_pid: self.producer_pid,
            playlist_ready: render.is_some_and(|render| render.ready),
            media_sequence: render.map(|render| render.media_sequence),
            target_duration: render.map(|render| render.target_duration),
            discontinuity_sequence: render.map(|render| render.discontinuity_sequence),
            latest_published_segment: render
                .and_then(|render| render.shown.last())
                .map(|segment| segment.seq),
            next_media_sequence: self.next_media_seq,
            playlist_body: render
                .filter(|render| render.ready)
                .map(|render| render.body.clone()),
        };
        self.shared.publish(snapshot);
    }
}

fn segments_dir(runtime_dir: &std::path::Path, key: &ChannelKey) -> PathBuf {
    runtime_dir.join("hls").join(key.as_str()).join("segments")
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u128::from(u64::MAX)) as u64
        })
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
    use super::ChannelSnapshot;
    use crate::domain::channel::ChannelState;

    #[test]
    fn playlist_body_is_not_serialized_in_runtime_snapshots() {
        let snapshot = ChannelSnapshot {
            key: "key".to_string(),
            name: "CCTV-1".to_string(),
            category: "央视".to_string(),
            state: ChannelState::Playing,
            profile: Some("copy".to_string()),
            encoder: Some("copy".to_string()),
            hardware_decode: Some(false),
            active_source: None,
            health_score: 100.0,
            switch_count: 0,
            buffer_occupancy_seconds: 6.0,
            idle_remaining_seconds: 50.0,
            idle_timeout_seconds: 60.0,
            last_access_unix_ms: 0,
            last_error: None,
            last_switch_reason: None,
            recent_switches: Vec::new(),
            producer_pid: None,
            playlist_ready: true,
            media_sequence: Some(0),
            target_duration: Some(3),
            discontinuity_sequence: Some(0),
            latest_published_segment: Some(1),
            next_media_sequence: 4,
            playlist_body: Some("#EXTM3U".to_string()),
        };
        let json = serde_json::to_string(&snapshot).expect("snapshot must serialize");
        assert!(!json.contains("#EXTM3U"));
        assert!(json.contains("\"state\":\"playing\""));
    }
}
