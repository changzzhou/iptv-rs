//! Per-source health scoring, switch decisions and failover damping.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

const EWMA_ALPHA: f64 = 0.2;
const SOFT_SCORE_THRESHOLD: f64 = 55.0;
const SOFT_DELIVERY_THRESHOLD: f64 = 0.85;
const MIN_GOODPUT_MIB_S: f64 = 0.05;

/// Why a source should be replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchReason {
    FirstSegmentTimeout,
    StallTimeout,
    ConsecutiveErrors,
    SourceError,
    OverdueLowBuffer,
    SoftScore,
    SoftDelivery,
    OutputFingerprintMismatch,
    OutputFingerprintUnknown,
    ProbeFailed,
    LocalFallbackExhausted,
    NoUsableCopyCandidate,
}

impl fmt::Display for SwitchReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::FirstSegmentTimeout => "first_segment_timeout",
            Self::StallTimeout => "stall_timeout",
            Self::ConsecutiveErrors => "consecutive_errors",
            Self::SourceError => "source_error",
            Self::OverdueLowBuffer => "overdue_low_buffer",
            Self::SoftScore => "soft_score",
            Self::SoftDelivery => "soft_delivery",
            Self::OutputFingerprintMismatch => "output_fingerprint_mismatch",
            Self::OutputFingerprintUnknown => "output_fingerprint_unknown",
            Self::ProbeFailed => "probe_failed",
            Self::LocalFallbackExhausted => "local_fallback_exhausted",
            Self::NoUsableCopyCandidate => "no_usable_copy_candidate",
        })
    }
}

/// Result of evaluating one producer's health at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchDecision {
    Stay,
    Hard(SwitchReason),
    Soft(SwitchReason),
}

impl SwitchDecision {
    /// Returns the reason when a switch is recommended.
    pub fn reason(self) -> Option<SwitchReason> {
        match self {
            Self::Stay => None,
            Self::Hard(reason) | Self::Soft(reason) => Some(reason),
        }
    }

    /// Returns true for a hard failure that bypasses cooldown.
    pub fn is_hard(self) -> bool {
        matches!(self, Self::Hard(_))
    }
}

/// Health thresholds used by one source evaluation.
#[derive(Debug, Clone, Copy)]
pub struct HealthConfig {
    pub segment_seconds: f64,
    pub warmup_seconds: f64,
    pub window_seconds: f64,
    pub first_segment_timeout_seconds: f64,
    pub stall_timeout_seconds: f64,
    pub holdback_seconds: f64,
}

#[derive(Debug, Clone, Copy)]
struct WindowSample {
    at: Instant,
    media_duration: f64,
    interval: f64,
    bytes: u64,
    error: bool,
}

/// Mutable health state for one active producer/source.
#[derive(Debug, Clone)]
pub struct HealthTracker {
    config: HealthConfig,
    started_at: Instant,
    warmup_until: Instant,
    first_segment_at: Option<Instant>,
    last_segment_at: Option<Instant>,
    last_media_at: Option<Instant>,
    last_progress_at: Option<Instant>,
    last_progress_media_us: i64,
    ewma_interval: f64,
    ewma_delivery: f64,
    ewma_jitter: f64,
    ewma_error: f64,
    ewma_goodput: f64,
    samples: VecDeque<WindowSample>,
    consecutive_errors: u32,
    total_errors: u32,
    total_segments: u64,
    total_bytes: u64,
    low_score_since: Option<Instant>,
    low_delivery_since: Option<Instant>,
}

impl HealthTracker {
    /// Creates a fresh tracker. Warmup starts immediately and only gates soft
    /// decisions; hard timeouts remain active.
    pub fn new(now: Instant, config: HealthConfig) -> Self {
        Self {
            config,
            started_at: now,
            warmup_until: now + Duration::from_secs_f64(config.warmup_seconds),
            first_segment_at: None,
            last_segment_at: None,
            last_media_at: None,
            last_progress_at: None,
            last_progress_media_us: -1,
            ewma_interval: config.segment_seconds,
            ewma_delivery: 1.0,
            ewma_jitter: 0.0,
            ewma_error: 0.0,
            ewma_goodput: 1.0,
            samples: VecDeque::new(),
            consecutive_errors: 0,
            total_errors: 0,
            total_segments: 0,
            total_bytes: 0,
            low_score_since: None,
            low_delivery_since: None,
        }
    }

    /// Records one completed MPEG-TS segment.
    pub fn record_segment(&mut self, now: Instant, media_duration: f64, bytes: u64) {
        let media_duration = media_duration.max(0.001);
        let interval = self
            .last_segment_at
            .map_or(media_duration, |last| {
                (now.saturating_duration_since(last)).as_secs_f64()
            })
            .max(0.001);
        let delivery = (media_duration / interval).clamp(0.0, 1.0);
        let jitter = ((interval - media_duration).abs() / media_duration).clamp(0.0, 2.0);
        let throughput = (bytes as f64 / interval / 1_048_576.0).max(0.0);
        let goodput = (throughput / MIN_GOODPUT_MIB_S).clamp(0.0, 1.0);

        self.ewma_interval = ewma(self.ewma_interval, interval);
        self.ewma_delivery = ewma(self.ewma_delivery, delivery);
        self.ewma_jitter = ewma(self.ewma_jitter, jitter);
        self.ewma_goodput = ewma(self.ewma_goodput, goodput);
        self.ewma_error = ewma(self.ewma_error, 0.0);

        self.first_segment_at.get_or_insert(now);
        self.last_segment_at = Some(now);
        self.last_media_at = Some(now);
        self.last_progress_at = Some(now);
        self.consecutive_errors = 0;
        self.total_segments = self.total_segments.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.samples.push_back(WindowSample {
            at: now,
            media_duration,
            interval,
            bytes,
            error: false,
        });
        self.trim_window(now);
    }

    /// Records an ffmpeg `-progress` heartbeat. A stuck `out_time_us` does not
    /// count as forward media progress.
    pub fn record_progress(&mut self, now: Instant, out_time_us: i64) {
        if out_time_us > self.last_progress_media_us {
            self.last_progress_media_us = out_time_us;
            if self.first_segment_at.is_some() {
                self.last_progress_at = Some(now);
            }
        }
    }

    /// Records a source error. Immediate errors (403/404/5xx) bypass the
    /// two-error threshold and trigger a hard switch.
    pub fn record_error(&mut self, now: Instant, immediate: bool) {
        self.total_errors = self.total_errors.saturating_add(1);
        self.consecutive_errors =
            self.consecutive_errors
                .saturating_add(if immediate { 2 } else { 1 });
        self.ewma_error = ewma(self.ewma_error, 1.0);
        self.samples.push_back(WindowSample {
            at: now,
            media_duration: 0.0,
            interval: 0.0,
            bytes: 0,
            error: true,
        });
        self.trim_window(now);
    }

    /// Returns the current EWMA health score in `[0, 100]`.
    pub fn score(&self, now: Instant) -> f64 {
        if self.first_segment_at.is_none() {
            return 0.0;
        }
        let delivery = self.ewma_delivery.clamp(0.0, 1.0);
        let goodput = self.ewma_goodput.clamp(0.0, 1.0);
        let elapsed = self.last_media_at.map_or(0.0, |last| {
            now.saturating_duration_since(last).as_secs_f64()
        });
        let overdue = (elapsed - self.config.segment_seconds).max(0.0);
        let stall = (overdue / 6.0).clamp(0.0, 1.0);
        let jitter = self.ewma_jitter.clamp(0.0, 1.0);
        let errors = self.ewma_error.clamp(0.0, 1.0);
        compute_score(delivery, goodput, stall, jitter, errors)
    }

    /// Returns the fraction of media delivered in the recent window.
    pub fn delivery_ratio(&self, now: Instant) -> f64 {
        let window = Duration::from_secs_f64(self.config.window_seconds);
        let samples: Vec<&WindowSample> = self
            .samples
            .iter()
            .filter(|sample| !sample.error && now.saturating_duration_since(sample.at) <= window)
            .collect();
        if samples.is_empty() {
            return self.ewma_delivery.clamp(0.0, 1.0);
        }
        let mut media = 0.0;
        let mut interval = 0.0;
        for sample in samples {
            media += sample.media_duration;
            interval += sample.interval;
        }
        if interval <= 0.0 {
            0.0
        } else {
            (media / interval).clamp(0.0, 1.0)
        }
    }

    /// Evaluates hard and soft failures. Buffer occupancy is measured in
    /// media seconds that are available to the client ahead of the play edge.
    pub fn evaluate(&mut self, now: Instant, buffer_occupancy_seconds: f64) -> SwitchDecision {
        if self.consecutive_errors >= 2 {
            return SwitchDecision::Hard(SwitchReason::ConsecutiveErrors);
        }

        if self.first_segment_at.is_none() {
            let elapsed = now.saturating_duration_since(self.started_at).as_secs_f64();
            if elapsed >= self.config.first_segment_timeout_seconds {
                return SwitchDecision::Hard(SwitchReason::FirstSegmentTimeout);
            }
            return SwitchDecision::Stay;
        }

        let last_activity = self
            .last_media_at
            .unwrap_or(self.started_at)
            .max(self.last_progress_at.unwrap_or(self.started_at));
        if now.saturating_duration_since(last_activity).as_secs_f64()
            >= self.config.stall_timeout_seconds
        {
            return SwitchDecision::Hard(SwitchReason::StallTimeout);
        }

        let expected_next = self.last_media_at.unwrap_or(self.started_at)
            + Duration::from_secs_f64(self.config.segment_seconds);
        let overdue = now.saturating_duration_since(expected_next).as_secs_f64();
        if overdue > self.config.stall_timeout_seconds
            && buffer_occupancy_seconds < self.config.holdback_seconds + self.config.segment_seconds
        {
            return SwitchDecision::Hard(SwitchReason::OverdueLowBuffer);
        }

        if now < self.warmup_until {
            return SwitchDecision::Stay;
        }

        let score = self.window_score(now);
        if score < SOFT_SCORE_THRESHOLD {
            let since = *self.low_score_since.get_or_insert(now);
            if now.saturating_duration_since(since).as_secs_f64()
                >= 2.0 * self.config.window_seconds
            {
                return SwitchDecision::Soft(SwitchReason::SoftScore);
            }
        } else {
            self.low_score_since = None;
        }

        let delivery = self.delivery_ratio(now);
        if delivery < SOFT_DELIVERY_THRESHOLD {
            let since = *self.low_delivery_since.get_or_insert(now);
            if now.saturating_duration_since(since).as_secs_f64() >= self.config.window_seconds {
                return SwitchDecision::Soft(SwitchReason::SoftDelivery);
            }
        } else {
            self.low_delivery_since = None;
        }

        SwitchDecision::Stay
    }

    /// Rolling-window score used for soft failure decisions.
    pub fn window_score(&self, now: Instant) -> f64 {
        let window = Duration::from_secs_f64(self.config.window_seconds);
        let mut media = 0.0;
        let mut interval = 0.0;
        let mut jitter = 0.0;
        let mut bytes = 0.0;
        let mut samples = 0_u32;
        let mut errors = 0_u32;
        for sample in &self.samples {
            if now.saturating_duration_since(sample.at) > window {
                continue;
            }
            if sample.error {
                errors += 1;
                continue;
            }
            media += sample.media_duration;
            interval += sample.interval;
            jitter += ((sample.interval - sample.media_duration).abs()
                / sample.media_duration.max(0.001))
            .clamp(0.0, 1.0);
            bytes += sample.bytes as f64;
            samples += 1;
        }
        if samples == 0 {
            return 0.0;
        }
        let delivery = if interval > 0.0 {
            (media / interval).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let throughput = (bytes / interval.max(0.001) / 1_048_576.0).clamp(0.0, 1.0);
        let goodput = (throughput / MIN_GOODPUT_MIB_S).clamp(0.0, 1.0);
        let jitter = (jitter / samples as f64).clamp(0.0, 1.0);
        let error_rate = (errors as f64 / (samples + errors) as f64).clamp(0.0, 1.0);
        let overdue = self.last_media_at.map_or(0.0, |last| {
            now.saturating_duration_since(last).as_secs_f64()
        });
        let stall = ((overdue - self.config.segment_seconds).max(0.0) / 6.0).clamp(0.0, 1.0);
        compute_score(delivery, goodput, stall, jitter, error_rate)
    }

    fn trim_window(&mut self, now: Instant) {
        let keep = Duration::from_secs_f64(self.config.window_seconds.max(1.0) * 3.0);
        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > keep)
        {
            self.samples.pop_front();
        }
    }
}

/// Computes the DESIGN §3.2 weighted score from normalized terms.
pub fn compute_score(delivery: f64, goodput: f64, stall: f64, jitter: f64, errors: f64) -> f64 {
    100.0
        * (0.40 * delivery.clamp(0.0, 1.0)
            + 0.20 * goodput.clamp(0.0, 1.0)
            + 0.20 * (1.0 - stall.clamp(0.0, 1.0))
            + 0.10 * (1.0 - jitter.clamp(0.0, 1.0))
            + 0.10 * (1.0 - errors.clamp(0.0, 1.0)))
}

/// Soft-switch hysteresis: cooldown and rolling cap. Hard failures bypass it.
#[derive(Debug, Clone)]
pub struct SwitchGuard {
    cooldown: Duration,
    max_switches: usize,
    window: Duration,
    switches: VecDeque<Instant>,
}

impl SwitchGuard {
    /// Creates a guard from the configured cooldown, cap and rolling window.
    pub fn new(cooldown_seconds: f64, max_switches: usize, window_seconds: f64) -> Self {
        Self {
            cooldown: Duration::from_secs_f64(cooldown_seconds),
            max_switches,
            window: Duration::from_secs_f64(window_seconds),
            switches: VecDeque::new(),
        }
    }

    /// Returns true if a soft switch is currently allowed.
    pub fn can_soft_switch(&mut self, now: Instant) -> bool {
        self.prune(now);
        let cooldown_elapsed = self
            .switches
            .back()
            .is_none_or(|last| now.saturating_duration_since(*last) >= self.cooldown);
        cooldown_elapsed && self.switches.len() < self.max_switches
    }

    /// Records an automatic switch, hard or soft, for the rolling 10m cap.
    pub fn record_switch(&mut self, now: Instant) {
        self.switches.push_back(now);
        self.prune(now);
    }

    /// Number of switches recorded in the rolling window.
    pub fn recent_count(&mut self, now: Instant) -> usize {
        self.prune(now);
        self.switches.len()
    }

    fn prune(&mut self, now: Instant) {
        while self
            .switches
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > self.window)
        {
            self.switches.pop_front();
        }
    }
}

/// Exponential failure freeze for an unavailable candidate.
#[derive(Debug, Clone, Default)]
pub struct SourceBackoff {
    consecutive_failures: u32,
    frozen_until: Option<Instant>,
}

impl SourceBackoff {
    /// Records a failure and applies 5s, 15s, 60s, 120s ... up to 24h.
    pub fn record_failure(&mut self, now: Instant) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let seconds = match self.consecutive_failures {
            1 => 5.0,
            2 => 15.0,
            count => {
                let exponent = count.saturating_sub(3).min(10);
                (60.0 * 2_f64.powi(exponent as i32)).min(86_400.0)
            }
        };
        let duration = Duration::from_secs_f64(seconds);
        self.frozen_until = Some(now + duration);
        duration
    }

    /// Returns true while the candidate is frozen.
    pub fn is_frozen(&self, now: Instant) -> bool {
        self.frozen_until.is_some_and(|until| now < until)
    }

    /// Clears the failure streak after a successful first segment.
    pub fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.frozen_until = None;
    }

    /// Returns the number of consecutive failures.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Clears only the freeze window (used by FailedIdle background recovery
    /// so its own 2s..300s backoff is not blocked by a longer source cooldown).
    pub fn clear_freeze(&mut self) {
        self.frozen_until = None;
    }

    /// Records a failure with an explicit cap, used by FailedIdle recovery so
    /// its backoff never exceeds the configured FailedIdle ceiling.
    pub fn record_failure_capped(&mut self, now: Instant, cap_seconds: f64) -> Duration {
        let duration = self.record_failure(now);
        let cap = Duration::from_secs_f64(cap_seconds.max(0.0));
        if duration > cap {
            self.frozen_until = Some(now + cap);
            cap
        } else {
            duration
        }
    }
}

fn ewma(previous: f64, sample: f64) -> f64 {
    EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * previous
}

#[cfg(test)]
mod tests {
    use super::{
        HealthConfig, HealthTracker, SourceBackoff, SwitchDecision, SwitchGuard, SwitchReason,
        compute_score,
    };
    use std::time::{Duration, Instant};

    fn config() -> HealthConfig {
        HealthConfig {
            segment_seconds: 1.0,
            warmup_seconds: 0.0,
            window_seconds: 2.0,
            first_segment_timeout_seconds: 4.0,
            stall_timeout_seconds: 3.0,
            holdback_seconds: 2.0,
        }
    }

    fn base() -> Instant {
        Instant::now()
    }

    #[test]
    fn first_segment_and_stall_are_hard_failures() {
        let now = base();
        let mut tracker = HealthTracker::new(now, config());
        assert_eq!(
            tracker.evaluate(now + Duration::from_secs(3), 0.0),
            SwitchDecision::Stay
        );
        assert_eq!(
            tracker.evaluate(now + Duration::from_secs(4), 0.0),
            SwitchDecision::Hard(SwitchReason::FirstSegmentTimeout)
        );

        tracker.record_segment(now + Duration::from_secs(4), 1.0, 100_000);
        assert_eq!(
            tracker.evaluate(now + Duration::from_secs(7), 0.0),
            SwitchDecision::Hard(SwitchReason::StallTimeout)
        );
    }

    #[test]
    fn two_errors_trigger_hard_and_immediate_error_bypasses_threshold() {
        let now = base();
        let mut tracker = HealthTracker::new(now, config());
        tracker.record_segment(now + Duration::from_millis(100), 1.0, 100_000);
        tracker.record_error(now + Duration::from_millis(200), false);
        assert_eq!(
            tracker.evaluate(now + Duration::from_millis(250), 0.0),
            SwitchDecision::Stay
        );
        tracker.record_error(now + Duration::from_millis(300), false);
        assert_eq!(
            tracker.evaluate(now + Duration::from_millis(350), 0.0),
            SwitchDecision::Hard(SwitchReason::ConsecutiveErrors)
        );

        let mut immediate = HealthTracker::new(now, config());
        immediate.record_error(now + Duration::from_millis(50), true);
        assert_eq!(
            immediate.evaluate(now + Duration::from_millis(60), 0.0),
            SwitchDecision::Hard(SwitchReason::ConsecutiveErrors)
        );
    }

    #[test]
    fn warmup_suppresses_soft_decisions_until_it_expires() {
        let now = base();
        let mut cfg = config();
        cfg.warmup_seconds = 10.0;
        cfg.window_seconds = 1.0;
        let mut tracker = HealthTracker::new(now, cfg);
        tracker.record_segment(now + Duration::from_secs(1), 0.2, 1_000);
        // Hard timeout must still work during warmup, but soft score does not.
        for offset in 2..10 {
            assert!(
                !matches!(
                    tracker.evaluate(now + Duration::from_secs(offset), 0.0),
                    SwitchDecision::Soft(_)
                ),
                "soft switch fired during warmup at {offset}s"
            );
        }
    }

    #[test]
    fn sustained_low_delivery_triggers_soft_failure_after_two_windows() {
        let now = base();
        let mut cfg = config();
        cfg.segment_seconds = 1.0;
        cfg.warmup_seconds = 0.0;
        cfg.window_seconds = 2.0;
        cfg.stall_timeout_seconds = 100.0;
        let mut tracker = HealthTracker::new(now, cfg);
        tracker.record_segment(now, 1.0, 5_000);
        tracker.record_segment(now + Duration::from_secs(4), 1.0, 5_000);
        let first = tracker.evaluate(now + Duration::from_secs(4), 10.0);
        assert_eq!(first, SwitchDecision::Stay);
        let decision = tracker.evaluate(now + Duration::from_secs(8), 10.0);
        assert!(
            matches!(
                decision,
                SwitchDecision::Soft(SwitchReason::SoftScore | SwitchReason::SoftDelivery)
            ),
            "unexpected decision: {decision:?}"
        );
    }

    #[test]
    fn switch_guard_enforces_cooldown_and_ten_minute_cap() {
        let now = base();
        let mut guard = SwitchGuard::new(30.0, 3, 600.0);
        assert!(guard.can_soft_switch(now));
        guard.record_switch(now);
        assert!(!guard.can_soft_switch(now + Duration::from_secs(29)));
        assert!(guard.can_soft_switch(now + Duration::from_secs(30)));
        guard.record_switch(now + Duration::from_secs(31));
        guard.record_switch(now + Duration::from_secs(62));
        assert!(!guard.can_soft_switch(now + Duration::from_secs(100)));
        assert!(guard.can_soft_switch(now + Duration::from_secs(631)));
    }

    #[test]
    fn backoff_freezes_and_eventually_resets() {
        let now = base();
        let mut backoff = SourceBackoff::default();
        assert_eq!(backoff.record_failure(now), Duration::from_secs(5));
        assert!(backoff.is_frozen(now + Duration::from_secs(4)));
        assert!(!backoff.is_frozen(now + Duration::from_secs(5)));
        assert_eq!(backoff.record_failure(now), Duration::from_secs(15));
        assert_eq!(backoff.record_failure(now), Duration::from_secs(60));
        assert_eq!(backoff.record_failure(now), Duration::from_secs(120));
        backoff.reset();
        assert_eq!(backoff.consecutive_failures(), 0);
        assert!(!backoff.is_frozen(now));
    }

    #[test]
    fn score_weights_mark_a_healthy_stream_at_one_hundred() {
        assert_eq!(compute_score(1.0, 1.0, 0.0, 0.0, 0.0), 100.0);
        assert!(compute_score(0.5, 0.5, 0.5, 0.5, 0.5) < 70.0);
    }
}
