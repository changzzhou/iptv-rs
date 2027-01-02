//! Pure HLS playlist/hold-back writer.
//!
//! ffmpeg owns encoding and segment boundaries. This writer owns the client
//! timeline: media sequence, hold-back publication edge, sliding window,
//! discontinuity markers and the discontinuity sequence header.

use std::collections::VecDeque;
use std::time::Instant;

/// Playlist publication settings.
#[derive(Debug, Clone)]
pub struct PlaylistConfig {
    pub channel_key: String,
    pub segment_seconds: f64,
    /// Steady-state hold-back once the channel has entered Playing.
    pub holdback_seconds: f64,
    /// Startup hold-back. `None` preserves the legacy startup behavior where
    /// `holdback_seconds` also delayed the initial publication edge.
    pub startup_holdback_seconds: Option<f64>,
    pub startup_min_segments: usize,
    /// Minimum visible segments before the first playlist is considered
    /// ready. `1` preserves the legacy behavior.
    pub startup_min_publishable_segments: usize,
    pub window_seconds: f64,
}

/// A completed segment buffered by the writer.
#[derive(Debug, Clone)]
pub struct BufferedSegment {
    pub seq: u64,
    pub duration: f64,
    pub completed_at: Instant,
    pub media_end_seconds: f64,
    pub source_index: usize,
    pub discontinuity_before: bool,
}

/// A segment visible in the rendered playlist.
#[derive(Debug, Clone)]
pub struct PublishedSegment {
    pub seq: u64,
    pub duration: f64,
    pub source_index: usize,
    pub discontinuity_before: bool,
    pub published_at: Instant,
}

/// A segment that fell out of the sliding window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvictedSegment {
    pub seq: u64,
    pub evicted_at: Instant,
}

/// Snapshot returned by [`PlaylistWriter::poll`].
#[derive(Debug, Clone)]
pub struct PlaylistRender {
    pub revision: u64,
    pub body: String,
    pub media_sequence: u64,
    pub discontinuity_sequence: u64,
    pub target_duration: u64,
    pub ready: bool,
    pub shown: Vec<PublishedSegment>,
}

/// Stateful hold-back playlist writer.
#[derive(Debug, Clone)]
pub struct PlaylistWriter {
    config: PlaylistConfig,
    revision: u64,
    started: bool,
    in_steady_state: bool,
    total_received: usize,
    timeline_end_seconds: f64,
    pending: VecDeque<BufferedSegment>,
    shown: VecDeque<PublishedSegment>,
    evicted: VecDeque<EvictedSegment>,
    discontinuity_sequence: u64,
    media_sequence_floor: u64,
    holdback_bypass: bool,
}

impl PlaylistWriter {
    /// Creates an empty writer. `timeline_end_seconds` starts at zero.
    pub fn new(config: PlaylistConfig) -> Self {
        Self {
            config,
            revision: 0,
            started: false,
            in_steady_state: false,
            total_received: 0,
            timeline_end_seconds: 0.0,
            pending: VecDeque::new(),
            shown: VecDeque::new(),
            evicted: VecDeque::new(),
            discontinuity_sequence: 0,
            media_sequence_floor: 0,
            holdback_bypass: false,
        }
    }

    /// Restores persisted sequence high-water marks so a restarted writer
    /// never emits a media or discontinuity sequence below a persisted value.
    pub fn restore_sequences(&mut self, media_sequence_floor: u64, discontinuity_sequence: u64) {
        self.media_sequence_floor = self.media_sequence_floor.max(media_sequence_floor);
        self.discontinuity_sequence = self.discontinuity_sequence.max(discontinuity_sequence);
    }

    /// Switches the publication edge from the startup hold-back to the steady
    /// state hold-back (2 target segments in the Gate A profile).
    pub fn enter_steady_state(&mut self) {
        self.in_steady_state = true;
    }

    /// Returns the effective hold-back currently in use.
    pub fn effective_holdback_seconds(&self) -> f64 {
        if self.in_steady_state {
            self.config.holdback_seconds
        } else {
            self.config
                .startup_holdback_seconds
                .unwrap_or(self.config.holdback_seconds)
        }
    }

    /// Returns the current discontinuity sequence high-water mark.
    pub fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    /// Returns the number of segments currently visible in the playlist.
    pub fn shown_len(&self) -> usize {
        self.shown.len()
    }

    /// Adds one completed segment. The caller allocates a monotonic sequence
    /// and must move the TS file into place before making it visible.
    pub fn push_segment(
        &mut self,
        seq: u64,
        duration: f64,
        completed_at: Instant,
        source_index: usize,
        discontinuity_before: bool,
    ) {
        let duration = duration.max(0.001);
        let media_end_seconds = self.timeline_end_seconds + duration;
        self.timeline_end_seconds = media_end_seconds;
        self.total_received = self.total_received.saturating_add(1);
        if discontinuity_before {
            // A cold switch has no pre-existing server buffer. Holding the new
            // source back would add a second outage, so publish its completed
            // segments immediately for the remainder of this session.
            self.holdback_bypass = true;
        }
        self.pending.push_back(BufferedSegment {
            seq,
            duration,
            completed_at,
            media_end_seconds,
            source_index,
            discontinuity_before,
        });
    }

    /// Advances the publication edge and the sliding window, returning the
    /// current playlist snapshot.
    pub fn poll(&mut self, now: Instant) -> PlaylistRender {
        let before = self.revision;
        let holdback = self.effective_holdback_seconds();

        if !self.started && self.total_received >= self.config.startup_min_segments {
            self.started = true;
            if holdback <= 0.0 {
                while !self.pending.is_empty() {
                    self.release_one(now);
                }
            } else {
                let holdback_segments = if self.config.segment_seconds > 0.0 {
                    (holdback / self.config.segment_seconds).round() as usize
                } else {
                    0
                };
                let initial_release = self
                    .config
                    .startup_min_segments
                    .saturating_sub(holdback_segments)
                    .max(1)
                    .min(self.pending.len());
                for _ in 0..initial_release {
                    self.release_one(now);
                }
            }
        }

        if self.started {
            while let Some(segment) = self.pending.front() {
                if !self.eligible_for_publication(segment, now, holdback) {
                    break;
                }
                self.release_one(now);
            }
            self.evict_window(now);
        }

        if self.revision != before || self.revision == 0 {
            self.revision = self.revision.saturating_add(1);
        }
        self.render(now)
    }

    /// Enables immediate publication after a measured source gap. The bypass
    /// remains active until the channel is stopped and a fresh writer starts.
    pub fn set_holdback_bypass(&mut self) {
        self.holdback_bypass = true;
    }

    /// Returns true while hold-back publication delay is bypassed.
    pub fn holdback_bypassed(&self) -> bool {
        self.holdback_bypass
    }

    /// Returns the number of buffered media seconds not yet published.
    pub fn buffer_occupancy_seconds(&self) -> f64 {
        self.pending.iter().map(|segment| segment.duration).sum()
    }

    /// Returns the number of media seconds currently visible in the playlist.
    pub fn window_media_seconds(&self) -> f64 {
        self.shown.iter().map(|segment| segment.duration).sum()
    }

    /// Returns and clears segment evictions since the last call.
    pub fn take_evicted(&mut self) -> Vec<EvictedSegment> {
        self.evicted.drain(..).collect()
    }

    /// Returns true once the startup threshold has been reached and at least
    /// `startup_min_publishable_segments` segments are visible.
    pub fn is_ready(&self) -> bool {
        self.started && self.shown.len() >= self.config.startup_min_publishable_segments.max(1)
    }

    /// Returns the first visible media sequence, never below the persisted
    /// sequence floor.
    pub fn first_media_sequence(&self) -> u64 {
        self.shown
            .front()
            .map_or(self.media_sequence_floor, |segment| {
                segment.seq.max(self.media_sequence_floor)
            })
    }

    /// Renders a complete RFC 8216 media playlist for the supplied channel key.
    pub fn render(&self, _now: Instant) -> PlaylistRender {
        let media_sequence = self.first_media_sequence();
        let target_duration = self
            .shown
            .iter()
            .map(|segment| segment.duration)
            .fold(0.0_f64, f64::max)
            .ceil()
            .max(1.0) as u64;

        let mut body = String::with_capacity(256 + self.shown.len() * 96);
        body.push_str("#EXTM3U\n");
        body.push_str("#EXT-X-VERSION:3\n");
        body.push_str(&format!("#EXT-X-TARGETDURATION:{target_duration}\n"));
        body.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{media_sequence}\n"));
        body.push_str(&format!(
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            self.discontinuity_sequence
        ));

        for segment in &self.shown {
            if segment.discontinuity_before {
                body.push_str("#EXT-X-DISCONTINUITY\n");
            }
            body.push_str(&format!("#EXTINF:{:.3},\n", segment.duration));
            body.push_str(&format!(
                "/hls/{}-{}.ts\n",
                self.config.channel_key, segment.seq
            ));
        }

        PlaylistRender {
            revision: self.revision,
            body,
            media_sequence,
            discontinuity_sequence: self.discontinuity_sequence,
            target_duration,
            ready: self.is_ready(),
            shown: self.shown.iter().cloned().collect(),
        }
    }

    fn eligible_for_publication(
        &self,
        segment: &BufferedSegment,
        now: Instant,
        holdback_seconds: f64,
    ) -> bool {
        if self.holdback_bypass || holdback_seconds <= 0.0 {
            return true;
        }
        const EPSILON: f64 = 1e-6;
        let media_eligible =
            self.timeline_end_seconds - segment.media_end_seconds + EPSILON >= holdback_seconds;
        let age_eligible = now
            .saturating_duration_since(segment.completed_at)
            .as_secs_f64()
            + EPSILON
            >= holdback_seconds;
        media_eligible || age_eligible
    }

    fn release_one(&mut self, now: Instant) {
        if let Some(segment) = self.pending.pop_front() {
            self.shown.push_back(PublishedSegment {
                seq: segment.seq,
                duration: segment.duration,
                source_index: segment.source_index,
                discontinuity_before: segment.discontinuity_before,
                published_at: now,
            });
            self.revision = self.revision.saturating_add(1);
        }
    }

    fn evict_window(&mut self, now: Instant) {
        while self.shown.len() > 1
            && self.window_media_seconds() > self.config.window_seconds + 1e-9
        {
            if let Some(evicted) = self.shown.pop_front() {
                if evicted.discontinuity_before {
                    self.discontinuity_sequence = self.discontinuity_sequence.saturating_add(1);
                }
                self.evicted.push_back(EvictedSegment {
                    seq: evicted.seq,
                    evicted_at: now,
                });
                self.revision = self.revision.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PlaylistConfig, PlaylistWriter};
    use std::time::{Duration, Instant};

    const KEY: &str = "channel123";

    fn config() -> PlaylistConfig {
        PlaylistConfig {
            channel_key: KEY.to_string(),
            segment_seconds: 3.0,
            holdback_seconds: 6.0,
            startup_holdback_seconds: None,
            startup_min_segments: 4,
            startup_min_publishable_segments: 1,
            window_seconds: 60.0,
        }
    }

    #[test]
    fn startup_waits_for_four_segments_then_publishes_oldest_two() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(config());

        for index in 0..3 {
            writer.push_segment(
                index,
                3.0,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
            let render = writer.poll(now + Duration::from_secs(9));
            assert!(
                !render.ready,
                "playlist became ready after {} segments",
                index + 1
            );
        }

        writer.push_segment(3, 3.0, now + Duration::from_secs(12), 0, false);
        let render = writer.poll(now + Duration::from_secs(12));
        assert!(render.ready);
        assert_eq!(render.media_sequence, 0);
        assert_eq!(render.discontinuity_sequence, 0);
        assert_eq!(render.target_duration, 3);
        assert_eq!(
            render
                .shown
                .iter()
                .map(|segment| segment.seq)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(render.body.contains("#EXT-X-VERSION:3\n"));
        assert!(render.body.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
        assert!(
            render
                .body
                .contains("#EXTINF:3.000,\n/hls/channel123-0.ts\n")
        );
    }

    #[test]
    fn holdback_edge_advances_with_new_segments_and_drains_while_stalled() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(config());
        for index in 0..4 {
            writer.push_segment(
                index,
                3.0,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
        }
        let startup = writer.poll(now + Duration::from_secs(12));
        assert_eq!(startup.shown.len(), 2);

        // A new segment advances the media-based edge by one segment.
        writer.push_segment(4, 3.0, now + Duration::from_secs(15), 0, false);
        let next = writer.poll(now + Duration::from_secs(15));
        assert_eq!(next.shown.last().map(|segment| segment.seq), Some(2));

        // With no new segments, held-back segments are released by wall clock.
        let drained = writer.poll(now + Duration::from_secs(18));
        assert_eq!(drained.shown.last().map(|segment| segment.seq), Some(3));
        assert_eq!(writer.buffer_occupancy_seconds(), 3.0);
    }

    #[test]
    fn window_slides_and_media_sequence_never_decreases() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            window_seconds: 9.0,
            ..config()
        });
        let mut last_media_sequence = 0;
        for index in 0..16 {
            writer.push_segment(
                index,
                3.0,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
            let render = writer.poll(now + Duration::from_secs(index * 3));
            assert!(render.media_sequence >= last_media_sequence);
            last_media_sequence = render.media_sequence;
            assert!(writer.window_media_seconds() <= 9.0 + 1e-9);
        }
        assert!(
            last_media_sequence >= 7,
            "window did not slide: {last_media_sequence}"
        );
        assert_eq!(writer.take_evicted().len() as u64, last_media_sequence);
    }

    #[test]
    fn discontinuity_marker_and_sequence_follow_switch_and_sliding() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            window_seconds: 9.0,
            holdback_seconds: 0.0,
            ..config()
        });
        for index in 0..4 {
            writer.push_segment(
                index,
                3.0,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
        }
        let initial = writer.poll(now + Duration::from_secs(12));
        assert!(!initial.body.contains("#EXT-X-DISCONTINUITY\n"));

        writer.push_segment(4, 3.0, now + Duration::from_secs(15), 1, true);
        let switched = writer.poll(now + Duration::from_secs(15));
        assert_eq!(
            switched.body.matches("#EXT-X-DISCONTINUITY\n").count(),
            1,
            "switch must emit exactly one discontinuity marker"
        );
        assert_eq!(switched.discontinuity_sequence, 0);

        for index in 5..10 {
            writer.push_segment(index, 3.0, now + Duration::from_secs(index * 3), 1, false);
            writer.poll(now + Duration::from_secs(index * 3));
        }
        let after = writer.poll(now + Duration::from_secs(30));
        assert!(
            !after.body.contains("#EXT-X-DISCONTINUITY\n"),
            "discontinuity marker should have slid out of the window"
        );
        assert_eq!(after.discontinuity_sequence, 1);
    }

    #[test]
    fn zero_holdback_publishes_all_startup_segments_and_ceil_target_duration() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            holdback_seconds: 0.0,
            ..config()
        });
        for index in 0..4 {
            writer.push_segment(
                index,
                3.021,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
        }
        let render = writer.poll(now + Duration::from_secs(12));
        assert_eq!(render.shown.len(), 4);
        assert_eq!(render.target_duration, 4);
        assert!(render.body.contains("#EXTINF:3.021,\n"));
    }
    #[test]
    fn discontinuity_bypasses_second_holdback_after_cold_switch() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(config());
        for index in 0..4 {
            writer.push_segment(
                index,
                3.0,
                now + Duration::from_secs((index + 1) * 3),
                0,
                false,
            );
        }
        let startup = writer.poll(now + Duration::from_secs(12));
        assert_eq!(startup.shown.len(), 2);

        writer.push_segment(4, 3.0, now + Duration::from_secs(15), 1, true);
        let switched = writer.poll(now + Duration::from_secs(15));
        assert!(writer.holdback_bypassed());
        assert_eq!(switched.shown.last().map(|segment| segment.seq), Some(4));
        assert_eq!(switched.body.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
    }

    #[test]
    fn startup_holdback_zero_publishes_two_validated_segments_then_steady_holdback() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            channel_key: KEY.to_string(),
            segment_seconds: 2.0,
            holdback_seconds: 4.0,
            startup_holdback_seconds: Some(0.0),
            startup_min_segments: 2,
            startup_min_publishable_segments: 2,
            window_seconds: 60.0,
        });
        writer.push_segment(0, 2.0, now, 0, false);
        let first = writer.poll(now);
        assert!(
            !first.ready,
            "one segment must not publish the first playlist"
        );
        assert!(first.shown.is_empty());

        writer.push_segment(1, 2.0, now + Duration::from_secs(2), 0, false);
        let ready = writer.poll(now + Duration::from_secs(2));
        assert!(ready.ready);
        assert_eq!(ready.shown.len(), 2, "startup hold-back 0 shows both");

        // Enter steady state: 2 target segments (4s) of hold-back.
        writer.enter_steady_state();
        writer.push_segment(2, 2.0, now + Duration::from_secs(4), 0, false);
        let held = writer.poll(now + Duration::from_secs(4));
        assert_eq!(
            held.shown.last().map(|segment| segment.seq),
            Some(1),
            "new segment must be held back in steady state"
        );
        writer.push_segment(3, 2.0, now + Duration::from_secs(6), 0, false);
        let still_held = writer.poll(now + Duration::from_secs(6));
        assert_eq!(
            still_held.shown.last().map(|segment| segment.seq),
            Some(1),
            "2 target segments of hold-back means 2 complete segments after the release edge"
        );
        writer.push_segment(4, 2.0, now + Duration::from_secs(8), 0, false);
        let released = writer.poll(now + Duration::from_secs(8));
        assert_eq!(released.shown.last().map(|segment| segment.seq), Some(2));
    }

    #[test]
    fn restore_sequences_never_regresses_media_or_discontinuity_sequence() {
        let now = Instant::now();
        let mut writer = PlaylistWriter::new(PlaylistConfig {
            channel_key: KEY.to_string(),
            segment_seconds: 2.0,
            holdback_seconds: 0.0,
            startup_holdback_seconds: Some(0.0),
            startup_min_segments: 2,
            startup_min_publishable_segments: 2,
            window_seconds: 6.0,
        });
        writer.restore_sequences(128, 3);
        assert_eq!(writer.first_media_sequence(), 128);
        assert_eq!(writer.discontinuity_sequence(), 3);

        writer.push_segment(128, 2.0, now, 0, true);
        writer.push_segment(129, 2.0, now + Duration::from_secs(2), 0, false);
        let render = writer.poll(now + Duration::from_secs(2));
        assert_eq!(render.media_sequence, 128);
        assert!(render.discontinuity_sequence >= 3);
        assert_eq!(render.body.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
    }
}
