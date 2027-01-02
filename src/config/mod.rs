//! Configuration loading for the M2 relay.
//!
//! Precedence is: built-in defaults, optional `iptv-rs.toml`, legacy
//! `config.ini` + `user_config.ini` (read-only), environment variables, then
//! explicit CLI arguments. New M2 knobs live in the versioned TOML file.

mod compat;
mod new_settings;

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use chrono::NaiveTime;
use chrono_tz::Tz;

use crate::catalog::CatalogLoadOptions;
use crate::identity::AmbiguousLegacyPolicy;

pub use new_settings::CliOverrides;

/// How the M4 scheduler chooses the next update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    Interval,
    Time,
}

impl UpdateMode {
    /// Parses `interval` or `time` from the legacy configuration.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "interval" => Ok(Self::Interval),
            "time" => Ok(Self::Time),
            other => bail!("update_mode must be interval or time, got {other:?}"),
        }
    }
}

impl fmt::Display for UpdateMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Interval => "interval",
            Self::Time => "time",
        })
    }
}

impl FromStr for UpdateMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// How the ffmpeg producer treats video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TranscodeMode {
    /// Legacy-compatible auto mode; M2 normalizes to H.264/AAC for cross-source consistency.
    Auto,
    /// Copy H.264 video and always normalize audio to AAC stereo.
    Copy,
    /// Normalize video to H.264 (QSV when available, libx264 otherwise).
    Normalize,
}

impl TranscodeMode {
    /// Parses a CLI/config value.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "copy" => Ok(Self::Copy),
            "normalize" | "transcode" | "libx264" => Ok(Self::Normalize),
            other => {
                bail!("unsupported transcode mode {other:?}; expected auto, copy or normalize")
            }
        }
    }
}

impl fmt::Display for TranscodeMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Auto => "auto",
            Self::Copy => "copy",
            Self::Normalize => "normalize",
        })
    }
}

impl FromStr for TranscodeMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).map_err(|error| error.to_string())
    }
}

/// Gate A playback profile preset.
///
/// `TvFast` is the recommended Gate A default (2s segments, 4s steady
/// hold-back, startup hold-back 0, 30s/60s retention, adaptive reconnect grace
/// and background FailedIdle recovery). `Compat` restores the pre-Gate-A
/// default behavior (3s/6s, no same-source retries, 30s blocking playlist wait,
/// no-cache segment headers, 409 capacity response) for rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HlsProfile {
    TvFast,
    Compat,
}

impl HlsProfile {
    /// Parses `tv_fast` / `compat` spellings.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "tv_fast" | "gate_a" | "default" | "fast" => Ok(Self::TvFast),
            "compat" | "legacy" | "legacy_compat" => Ok(Self::Compat),
            other => bail!("hls_profile must be tv_fast or compat, got {other:?}"),
        }
    }
}

impl fmt::Display for HlsProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TvFast => "tv_fast",
            Self::Compat => "compat",
        })
    }
}

impl FromStr for HlsProfile {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Complete runtime settings for the M2 relay.
#[derive(Debug, Clone)]
pub struct Settings {
    pub listen: SocketAddr,
    pub output_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub candidates_file: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    /// Explicit restricted secret store path (`candidate-secrets.v1.json`).
    /// Defaults to the generation's `path_hint` / `IPTV_RS_RUNTIME_DIR`.
    pub secret_store_path: Option<PathBuf>,
    /// Ambiguous legacy identifier resolution policy (`first` or `reject`).
    pub ambiguous_legacy_policy: AmbiguousLegacyPolicy,
    pub public_url: Option<String>,
    pub segment_seconds: f64,
    pub holdback_seconds: f64,
    pub startup_min_segments: usize,
    pub playlist_window_seconds: f64,
    pub idle_seconds: f64,
    pub max_streams: usize,
    pub switch_cooldown_seconds: f64,
    pub max_auto_switches: usize,
    pub auto_switch_window_seconds: f64,
    pub first_segment_timeout_seconds: f64,
    pub stall_timeout_seconds: f64,
    pub warmup_seconds: f64,
    pub health_window_seconds: f64,
    pub segment_retention_seconds: f64,
    pub transcode_mode: TranscodeMode,
    /// Enable QSV hardware decode/convert when Linux smoke tests pass.
    pub qsv_hw_decode: bool,
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub input_realtime: bool,
    pub poll_interval_ms: u64,
    pub startup_timeout_seconds: f64,
    /// Gate A playback profile preset (tv_fast default, compat rollback).
    pub hls_profile: HlsProfile,
    /// Startup hold-back in seconds; 0 publishes the first playlist as soon
    /// as `startup_min_publishable_segments` validated segments exist.
    pub startup_holdback_seconds: f64,
    /// Minimum visible segments before the first playlist is published.
    pub startup_min_publishable_segments: usize,
    /// Retention for segments evicted after a failure or source switch.
    pub failed_session_retention_seconds: f64,
    /// Persist media/discontinuity sequence state across restarts.
    pub persist_sequence_state: bool,
    /// Sequence numbers reserved per write-ahead state update.
    pub sequence_reservation_block: u64,
    /// Optional directory for sequence state; defaults to `<runtime>/state`.
    pub state_dir: Option<PathBuf>,
    /// Normalize output height tier (720 default, 1080 explicit override).
    pub normalize_height: u32,
    /// Normalize output frame rate: `25`, `30000/1001` or `auto`.
    pub normalize_fps: String,
    /// Target audio codec label (default aac_low).
    pub target_audio_codec: String,
    /// Target audio sample rate in Hz.
    pub target_audio_rate: u32,
    /// Target audio channel count.
    pub target_audio_channels: u8,
    /// Target audio bitrate in kbps.
    pub target_audio_bitrate_kbps: u32,
    /// Validate the first copy segment with TS + deep probes.
    pub copy_validate_first_segment: bool,
    /// Maximum accepted copy segment duration in seconds.
    pub copy_max_segment_seconds: f64,
    /// Minimum metadata-uniform copy candidates required in auto mode.
    pub copy_min_verified_candidates: usize,
    /// Force a discontinuity before the first segment of every new session.
    pub discontinuity_on_session_start: bool,
    /// Adaptive reconnect grace lower bound in seconds.
    pub reconnect_grace_min_seconds: f64,
    /// Adaptive reconnect grace hard cap in seconds.
    pub reconnect_grace_max_seconds: f64,
    /// Startup budget term in the adaptive grace formula.
    pub reconnect_grace_startup_budget_seconds: f64,
    /// Same-source runtime recovery total budget in seconds.
    pub source_recovery_deadline_seconds: f64,
    /// Same-source fast retries during runtime recovery.
    pub same_source_retries: usize,
    /// First same-source retry delay in milliseconds.
    pub retry_backoff_initial_ms: u64,
    /// Same-source retry backoff multiplier.
    pub retry_backoff_multiplier: f64,
    /// Same-source retry delay cap in milliseconds.
    pub retry_backoff_max_ms: u64,
    /// Same-source/FailedIdle symmetric jitter percentage.
    pub retry_jitter_pct: f64,
    /// FailedIdle background recovery initial delay in seconds (0 disables).
    pub failed_idle_retry_initial_seconds: f64,
    /// FailedIdle background recovery delay cap in seconds.
    pub failed_idle_retry_max_seconds: f64,
    /// FailedIdle background recovery jitter percentage.
    pub failed_idle_retry_jitter_pct: f64,
    /// Stability window before clearing a source failure streak.
    pub stable_reset_seconds: f64,
    /// Maximum HTTP wait for a playlist before returning 503.
    pub playlist_wait_seconds: f64,
    /// Upstream connect timeout for ffmpeg/probe in seconds.
    pub upstream_connect_timeout_seconds: f64,
    /// Upstream read timeout for ffmpeg/probe in seconds.
    pub upstream_read_timeout_seconds: f64,
    /// ffmpeg -rw_timeout value in milliseconds.
    pub ffmpeg_rw_timeout_ms: u64,
    /// ffmpeg -probesize in bytes.
    pub ffmpeg_probesize_bytes: u64,
    /// ffmpeg -analyzeduration in microseconds.
    pub ffmpeg_analyzeduration_us: u64,
    /// Retain this many ffmpeg stderr tail lines per producer.
    pub error_log_tail_lines: usize,
    /// Playlist Cache-Control header.
    pub playlist_cache_control: String,
    /// Segment Cache-Control header.
    pub segment_cache_control: String,
    /// Retry-After seconds for 503 responses.
    pub retry_after_seconds: u64,
    /// Return 503 for capacity exhaustion (Gate A); false restores legacy 409.
    pub capacity_returns_503: bool,
    pub open_update: bool,
    pub update_startup: bool,
    pub update_mode: UpdateMode,
    pub update_interval_hours: f64,
    pub update_times: Vec<NaiveTime>,
    pub time_zone: Tz,
    pub logo_dir: Option<PathBuf>,
    pub logo_type: String,
    pub logo_legacy_external: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:28001"
                .parse()
                .expect("the default listen address is valid"),
            output_dir: PathBuf::from("output"),
            config_dir: None,
            candidates_file: None,
            runtime_dir: None,
            secret_store_path: None,
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::First,
            public_url: None,
            segment_seconds: 2.0,
            holdback_seconds: 4.0,
            startup_min_segments: 2,
            startup_min_publishable_segments: 2,
            startup_holdback_seconds: 0.0,
            playlist_window_seconds: 60.0,
            idle_seconds: 60.0,
            max_streams: 20,
            switch_cooldown_seconds: 30.0,
            max_auto_switches: 3,
            auto_switch_window_seconds: 600.0,
            first_segment_timeout_seconds: 8.0,
            stall_timeout_seconds: 6.0,
            warmup_seconds: 10.0,
            health_window_seconds: 15.0,
            segment_retention_seconds: 30.0,
            failed_session_retention_seconds: 60.0,
            persist_sequence_state: true,
            sequence_reservation_block: 128,
            state_dir: None,
            normalize_height: 720,
            normalize_fps: "25".to_string(),
            target_audio_codec: "aac_low".to_string(),
            target_audio_rate: 48_000,
            target_audio_channels: 2,
            target_audio_bitrate_kbps: 128,
            copy_validate_first_segment: true,
            copy_max_segment_seconds: 6.0,
            copy_min_verified_candidates: 2,
            discontinuity_on_session_start: true,
            reconnect_grace_min_seconds: 10.0,
            reconnect_grace_max_seconds: 20.0,
            reconnect_grace_startup_budget_seconds: 8.0,
            source_recovery_deadline_seconds: 12.0,
            same_source_retries: 3,
            retry_backoff_initial_ms: 500,
            retry_backoff_multiplier: 2.0,
            retry_backoff_max_ms: 4000,
            retry_jitter_pct: 20.0,
            failed_idle_retry_initial_seconds: 2.0,
            failed_idle_retry_max_seconds: 300.0,
            failed_idle_retry_jitter_pct: 20.0,
            stable_reset_seconds: 60.0,
            playlist_wait_seconds: 10.0,
            upstream_connect_timeout_seconds: 3.0,
            upstream_read_timeout_seconds: 8.0,
            ffmpeg_rw_timeout_ms: 8000,
            ffmpeg_probesize_bytes: 2_097_152,
            ffmpeg_analyzeduration_us: 1_500_000,
            error_log_tail_lines: 16,
            playlist_cache_control: "no-cache, max-age=0, must-revalidate".to_string(),
            segment_cache_control: "public, max-age=60, immutable".to_string(),
            retry_after_seconds: 2,
            capacity_returns_503: true,
            transcode_mode: TranscodeMode::Auto,
            qsv_hw_decode: true,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            ffprobe_path: PathBuf::from("ffprobe"),
            input_realtime: true,
            poll_interval_ms: 100,
            startup_timeout_seconds: 20.0,
            hls_profile: HlsProfile::TvFast,
            open_update: true,
            update_startup: true,
            update_mode: UpdateMode::Interval,
            update_interval_hours: 12.0,
            update_times: Vec::new(),
            time_zone: chrono_tz::Asia::Shanghai,
            logo_dir: None,
            logo_type: "png".to_string(),
            logo_legacy_external: false,
        }
    }
}

/// Reads a legacy INI file's `[Settings]` section without applying M2 mappings.
/// M3 reuses this parser so `config.ini` and `user_config.ini` have one grammar.
pub(crate) fn read_legacy_settings(
    path: &std::path::Path,
) -> Result<std::collections::HashMap<String, String>> {
    if !path.exists() {
        return Ok(std::collections::HashMap::new());
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read legacy config {}", path.display()))?;
    compat::parse_settings_section(&text)
        .with_context(|| format!("invalid legacy config {}", path.display()))
}

impl Settings {
    /// Loads defaults, optional files, environment and explicit CLI overrides.
    pub fn load(overrides: CliOverrides) -> Result<Self> {
        let mut settings = Self::default();
        if let Some(config_dir) = overrides.config_dir.as_deref() {
            if !config_dir.is_dir() {
                bail!(
                    "config directory does not exist or is not a directory: {}",
                    config_dir.display()
                );
            }
            settings.config_dir = Some(config_dir.to_path_buf());
            new_settings::apply_toml(&mut settings, &config_dir.join("iptv-rs.toml"))?;
            compat::apply_ini(&mut settings, &config_dir.join("config.ini"))?;
            compat::apply_ini(&mut settings, &config_dir.join("user_config.ini"))?;
        }
        new_settings::apply_env(&mut settings)?;
        new_settings::apply_cli(&mut settings, overrides)?;
        settings.validate()?;
        Ok(settings)
    }

    /// Restores the pre-Gate-A default behavior for rollback. Called when
    /// `hls_profile=compat` is selected before explicit per-key overrides.
    pub fn apply_compat_profile(&mut self) {
        self.hls_profile = HlsProfile::Compat;
        self.segment_seconds = 3.0;
        self.holdback_seconds = 6.0;
        self.startup_min_segments = 4;
        self.startup_min_publishable_segments = 1;
        self.startup_holdback_seconds = 6.0;
        self.segment_retention_seconds = 10.0;
        self.failed_session_retention_seconds = 30.0;
        self.reconnect_grace_min_seconds = 0.0;
        self.reconnect_grace_max_seconds = 0.0;
        self.source_recovery_deadline_seconds = 12.0;
        self.same_source_retries = 0;
        self.failed_idle_retry_initial_seconds = 0.0;
        self.failed_idle_retry_max_seconds = 0.0;
        self.stable_reset_seconds = 60.0;
        self.playlist_wait_seconds = 30.0;
        self.startup_timeout_seconds = 30.0;
        self.copy_min_verified_candidates = 1;
        self.discontinuity_on_session_start = false;
        self.playlist_cache_control = "no-cache".to_string();
        self.segment_cache_control = "no-cache".to_string();
        self.capacity_returns_503 = false;
    }

    /// Applies the tv_fast preset (used by tests and explicit profile reset).
    pub fn apply_tv_fast_profile(&mut self) {
        self.hls_profile = HlsProfile::TvFast;
        self.segment_seconds = 2.0;
        self.holdback_seconds = 4.0;
        self.startup_min_segments = 2;
        self.startup_min_publishable_segments = 2;
        self.startup_holdback_seconds = 0.0;
        self.segment_retention_seconds = 30.0;
        self.failed_session_retention_seconds = 60.0;
        self.reconnect_grace_min_seconds = 10.0;
        self.reconnect_grace_max_seconds = 20.0;
        self.source_recovery_deadline_seconds = 12.0;
        self.same_source_retries = 3;
        self.failed_idle_retry_initial_seconds = 2.0;
        self.failed_idle_retry_max_seconds = 300.0;
        // Cold first play needs ffmpeg startup + two 2s segments (plus a
        // possible one-shot pipeline fallback); 1.5s returned 503 on every
        // cold /hls request. Keep the wait bounded but long enough for a
        // healthy first playlist to become publishable.
        self.playlist_wait_seconds = 10.0;
        self.startup_timeout_seconds = 20.0;
        self.copy_min_verified_candidates = 2;
        self.discontinuity_on_session_start = true;
        self.playlist_cache_control = "no-cache, max-age=0, must-revalidate".to_string();
        self.segment_cache_control = "public, max-age=60, immutable".to_string();
        self.capacity_returns_503 = true;
    }

    /// Validates cross-field constraints once, before the server starts.
    pub fn validate(&self) -> Result<()> {
        let positive = [
            ("segment_seconds", self.segment_seconds),
            ("playlist_window_seconds", self.playlist_window_seconds),
            ("idle_seconds", self.idle_seconds),
            ("switch_cooldown_seconds", self.switch_cooldown_seconds),
            (
                "auto_switch_window_seconds",
                self.auto_switch_window_seconds,
            ),
            (
                "first_segment_timeout_seconds",
                self.first_segment_timeout_seconds,
            ),
            ("stall_timeout_seconds", self.stall_timeout_seconds),
            ("warmup_seconds", self.warmup_seconds),
            ("health_window_seconds", self.health_window_seconds),
            ("startup_timeout_seconds", self.startup_timeout_seconds),
        ];
        for (name, value) in positive {
            if !value.is_finite() || value <= 0.0 {
                bail!("{name} must be a positive finite number, got {value}");
            }
        }
        if !self.holdback_seconds.is_finite() || self.holdback_seconds < 0.0 {
            bail!("holdback_seconds must be a non-negative finite number");
        }
        if !self.segment_retention_seconds.is_finite() || self.segment_retention_seconds < 0.0 {
            bail!("segment_retention_seconds must be a non-negative finite number");
        }
        if !self.failed_session_retention_seconds.is_finite()
            || self.failed_session_retention_seconds < 0.0
        {
            bail!("failed_session_retention_seconds must be a non-negative finite number");
        }
        if self.failed_session_retention_seconds < self.segment_retention_seconds {
            bail!(
                "failed_session_retention_seconds ({}) must be >= segment_retention_seconds ({})",
                self.failed_session_retention_seconds,
                self.segment_retention_seconds
            );
        }
        if !self.startup_holdback_seconds.is_finite() || self.startup_holdback_seconds < 0.0 {
            bail!("startup_holdback_seconds must be a non-negative finite number");
        }
        if self.startup_min_publishable_segments == 0 {
            bail!("startup_min_publishable_segments must be at least 1");
        }
        if self.sequence_reservation_block == 0 {
            bail!("sequence_reservation_block must be at least 1");
        }
        if self.normalize_height != 720 && self.normalize_height != 1080 {
            bail!(
                "normalize_height must be 720 or 1080, got {}",
                self.normalize_height
            );
        }
        if !matches!(
            self.normalize_fps.trim().to_ascii_lowercase().as_str(),
            "25" | "30000/1001" | "29.97" | "auto"
        ) {
            bail!(
                "normalize_fps must be 25, 30000/1001 or auto, got {:?}",
                self.normalize_fps
            );
        }
        if self.target_audio_codec.trim().is_empty() {
            bail!("target_audio_codec must not be empty");
        }
        if self.target_audio_rate == 0 {
            bail!("target_audio_rate must be positive");
        }
        if self.target_audio_channels == 0 || self.target_audio_channels > 8 {
            bail!("target_audio_channels must be between 1 and 8");
        }
        if self.target_audio_bitrate_kbps == 0 {
            bail!("target_audio_bitrate_kbps must be positive");
        }
        if !self.copy_max_segment_seconds.is_finite() || self.copy_max_segment_seconds <= 0.0 {
            bail!("copy_max_segment_seconds must be a positive finite number");
        }
        if self.copy_min_verified_candidates == 0 {
            bail!("copy_min_verified_candidates must be at least 1");
        }
        if !self.reconnect_grace_min_seconds.is_finite() || self.reconnect_grace_min_seconds < 0.0 {
            bail!("reconnect_grace_min_seconds must be a non-negative finite number");
        }
        if !self.reconnect_grace_max_seconds.is_finite() || self.reconnect_grace_max_seconds < 0.0 {
            bail!("reconnect_grace_max_seconds must be a non-negative finite number");
        }
        if self.reconnect_grace_min_seconds > self.reconnect_grace_max_seconds {
            bail!(
                "reconnect_grace_min_seconds ({}) must be <= reconnect_grace_max_seconds ({})",
                self.reconnect_grace_min_seconds,
                self.reconnect_grace_max_seconds
            );
        }
        if !self.reconnect_grace_startup_budget_seconds.is_finite()
            || self.reconnect_grace_startup_budget_seconds < 0.0
        {
            bail!("reconnect_grace_startup_budget_seconds must be a non-negative finite number");
        }
        if !self.source_recovery_deadline_seconds.is_finite()
            || self.source_recovery_deadline_seconds <= 0.0
        {
            bail!("source_recovery_deadline_seconds must be a positive finite number");
        }
        if self.retry_backoff_initial_ms == 0 {
            bail!("retry_backoff_initial_ms must be positive");
        }
        if !self.retry_backoff_multiplier.is_finite() || self.retry_backoff_multiplier < 1.0 {
            bail!("retry_backoff_multiplier must be >= 1.0");
        }
        if self.retry_backoff_max_ms < self.retry_backoff_initial_ms {
            bail!("retry_backoff_max_ms must be >= retry_backoff_initial_ms");
        }
        if !(0.0..=100.0).contains(&self.retry_jitter_pct) || !self.retry_jitter_pct.is_finite() {
            bail!("retry_jitter_pct must be between 0 and 100");
        }
        if self.failed_idle_retry_initial_seconds < 0.0
            || !self.failed_idle_retry_initial_seconds.is_finite()
        {
            bail!("failed_idle_retry_initial_seconds must be a non-negative finite number");
        }
        if self.failed_idle_retry_max_seconds < self.failed_idle_retry_initial_seconds
            || !self.failed_idle_retry_max_seconds.is_finite()
        {
            bail!("failed_idle_retry_max_seconds must be >= failed_idle_retry_initial_seconds");
        }
        if !(0.0..=100.0).contains(&self.failed_idle_retry_jitter_pct)
            || !self.failed_idle_retry_jitter_pct.is_finite()
        {
            bail!("failed_idle_retry_jitter_pct must be between 0 and 100");
        }
        if !self.stable_reset_seconds.is_finite() || self.stable_reset_seconds <= 0.0 {
            bail!("stable_reset_seconds must be a positive finite number");
        }
        if !self.playlist_wait_seconds.is_finite() || self.playlist_wait_seconds < 0.0 {
            bail!("playlist_wait_seconds must be a non-negative finite number");
        }
        if !self.upstream_connect_timeout_seconds.is_finite()
            || self.upstream_connect_timeout_seconds <= 0.0
        {
            bail!("upstream_connect_timeout_seconds must be a positive finite number");
        }
        if !self.upstream_read_timeout_seconds.is_finite()
            || self.upstream_read_timeout_seconds <= 0.0
        {
            bail!("upstream_read_timeout_seconds must be a positive finite number");
        }
        if self.ffmpeg_rw_timeout_ms == 0 {
            bail!("ffmpeg_rw_timeout_ms must be positive");
        }
        if self.ffmpeg_probesize_bytes == 0 {
            bail!("ffmpeg_probesize_bytes must be positive");
        }
        if self.ffmpeg_analyzeduration_us == 0 {
            bail!("ffmpeg_analyzeduration_us must be positive");
        }
        if self.error_log_tail_lines == 0 {
            bail!("error_log_tail_lines must be positive");
        }
        if self.playlist_cache_control.trim().is_empty() {
            bail!("playlist_cache_control must not be empty");
        }
        if self.segment_cache_control.trim().is_empty() {
            bail!("segment_cache_control must not be empty");
        }
        if self.retry_after_seconds == 0 {
            bail!("retry_after_seconds must be at least 1");
        }
        if self.startup_min_segments == 0 {
            bail!("startup_min_segments must be at least 1");
        }
        if self.max_streams == 0 {
            bail!("max_streams must be at least 1");
        }
        if self.max_auto_switches == 0 {
            bail!("max_auto_switches must be at least 1");
        }
        if self.poll_interval_ms == 0 {
            bail!("poll_interval_ms must be at least 1");
        }
        if self.playlist_window_seconds < self.segment_seconds {
            bail!(
                "playlist_window_seconds ({}) must be at least segment_seconds ({})",
                self.playlist_window_seconds,
                self.segment_seconds
            );
        }
        if self.output_dir.as_os_str().is_empty() {
            bail!("output_dir must not be empty");
        }
        if !self.update_interval_hours.is_finite() || self.update_interval_hours < 0.0 {
            bail!("update_interval must be a non-negative finite number of hours");
        }
        if let Err(error) =
            std::time::Duration::try_from_secs_f64(self.update_interval_hours * 3600.0)
        {
            bail!("update_interval is out of range: {error}");
        }
        if self.logo_type.trim().is_empty() {
            bail!("logo_type must not be empty");
        }
        Ok(())
    }

    /// Returns the configured logo directory or `config/logo` beside the config dir.
    pub fn effective_logo_dir(&self) -> PathBuf {
        self.logo_dir.clone().unwrap_or_else(|| {
            self.config_dir
                .as_ref()
                .map_or_else(|| PathBuf::from("config/logo"), |dir| dir.join("logo"))
        })
    }

    /// Returns the catalog load options derived from the serve settings.
    pub fn catalog_load_options(&self) -> CatalogLoadOptions {
        CatalogLoadOptions {
            ambiguous_legacy_policy: self.ambiguous_legacy_policy,
            secret_store_path: self.secret_store_path.clone(),
        }
    }

    /// Returns the configured runtime directory or a unique temporary path.
    pub fn effective_runtime_dir(&self) -> PathBuf {
        self.runtime_dir.clone().unwrap_or_else(|| {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            std::env::temp_dir().join(format!("iptv-rs-{}-{unique}", std::process::id()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use std::path::{Path, PathBuf};

    use crate::identity::AmbiguousLegacyPolicy;

    use super::{CliOverrides, HlsProfile, Settings, TranscodeMode};

    #[test]
    fn loads_toml_ini_env_and_cli_in_precedence_order() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("iptv-rs.toml"),
            "[hls]\nholdback_seconds = 4.0\nsegment_seconds = 2.0\nqsv_hw_decode = false\n\
             [health]\nstall_timeout_seconds = 5.0\n",
        )
        .expect("toml fixture must be written");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nrtmp_idle_timeout = 70\nrtmp_max_streams = 12\n",
        )
        .expect("ini fixture must be written");
        fs::write(
            directory.path().join("user_config.ini"),
            "[Settings]\nrtmp_max_streams = 14\nrtmp_transcode_mode = normalize\n",
        )
        .expect("user ini fixture must be written");

        let settings = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            output_dir: Some(directory.path().join("out")),
            idle_seconds: Some(9.0),
            ..CliOverrides::default()
        })
        .expect("configuration must load");

        assert!((settings.holdback_seconds - 4.0).abs() < f64::EPSILON);
        assert!((settings.stall_timeout_seconds - 5.0).abs() < f64::EPSILON);
        assert_eq!(settings.max_streams, 14);
        assert!((settings.idle_seconds - 9.0).abs() < f64::EPSILON);
        assert_eq!(settings.transcode_mode, TranscodeMode::Normalize);
        assert!(!settings.qsv_hw_decode);
    }

    #[test]
    fn parses_scheduler_and_logo_ini_with_user_override() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nupdate_mode = interval\nupdate_interval = 12\n\
             update_startup = True\nupdate_times = 03:00, 01:30\n\
             time_zone = UTC\nopen_update = True\n\
             logo_dir = config/assets/logo\nlogo_type = svg\n\
             logo_legacy_external = False\n",
        )
        .expect("config fixture");
        fs::write(
            directory.path().join("user_config.ini"),
            "[Settings]\nupdate_mode = time\nupdate_startup = False\n\
             update_times = 23:45, 00:15\nlogo_legacy_external = True\n",
        )
        .expect("user config fixture");

        let settings = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            output_dir: Some(directory.path().join("out")),
            ..CliOverrides::default()
        })
        .expect("scheduler config must load");
        assert_eq!(settings.update_mode, super::UpdateMode::Time);
        assert!(!settings.update_startup);
        assert_eq!(
            settings
                .update_times
                .iter()
                .map(|time| time.format("%H:%M").to_string())
                .collect::<Vec<_>>(),
            vec!["00:15", "23:45"]
        );
        assert_eq!(settings.time_zone, chrono_tz::UTC);
        assert_eq!(
            settings.logo_dir,
            Some(directory.path().join("assets/logo"))
        );
        assert_eq!(settings.logo_type, "svg");
        assert!(settings.logo_legacy_external);
    }

    #[test]
    fn rejects_bad_scheduler_values_with_clear_errors() {
        for (line, expected) in [
            ("update_mode = sometimes", "update_mode"),
            ("update_interval = abc", "update_interval"),
            ("update_interval = -1", "update_interval"),
            ("update_interval = 1e300", "update_interval"),
            ("update_times = 25:00", "update_times"),
            ("time_zone = Mars/Olympus", "time_zone"),
            ("open_update = maybe", "open_update"),
            ("logo_legacy_external = perhaps", "logo_legacy_external"),
        ] {
            let directory = tempdir().expect("temp dir must be created");
            fs::write(
                directory.path().join("config.ini"),
                format!("[Settings]\n{line}\n"),
            )
            .expect("config fixture");
            let error = Settings::load(CliOverrides {
                config_dir: Some(directory.path().to_path_buf()),
                output_dir: Some(directory.path().join("out")),
                ..CliOverrides::default()
            })
            .expect_err("invalid config must be rejected");
            let error = format!("{error:#}");
            assert!(
                error.contains(expected),
                "expected {expected:?} in error for {line:?}, got {error}"
            );
        }
    }

    #[test]
    fn rejects_ini_without_settings_section() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(directory.path().join("config.ini"), "[Other]\nfoo = 1\n")
            .expect("ini fixture must be written");
        let result = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            output_dir: Some(directory.path().join("out")),
            ..CliOverrides::default()
        });
        let error = format!("{:#}", result.expect_err("missing [Settings] must fail"));
        assert!(error.contains("[Settings]"), "unexpected error: {error}");
    }
    #[test]
    fn defaults_match_gate_a_tv_fast_profile() {
        let settings = Settings::default();
        assert_eq!(settings.hls_profile, HlsProfile::TvFast);
        assert!((settings.segment_seconds - 2.0).abs() < f64::EPSILON);
        assert!((settings.holdback_seconds - 4.0).abs() < f64::EPSILON);
        assert_eq!(settings.startup_min_segments, 2);
        assert_eq!(settings.startup_min_publishable_segments, 2);
        assert!((settings.startup_holdback_seconds).abs() < f64::EPSILON);
        assert!((settings.playlist_window_seconds - 60.0).abs() < f64::EPSILON);
        assert!((settings.idle_seconds - 60.0).abs() < f64::EPSILON);
        assert_eq!(settings.max_streams, 20);
        assert!((settings.switch_cooldown_seconds - 30.0).abs() < f64::EPSILON);
        assert_eq!(settings.max_auto_switches, 3);
        assert!((settings.first_segment_timeout_seconds - 8.0).abs() < f64::EPSILON);
        assert!((settings.stall_timeout_seconds - 6.0).abs() < f64::EPSILON);
        assert!((settings.warmup_seconds - 10.0).abs() < f64::EPSILON);
        assert!((settings.segment_retention_seconds - 30.0).abs() < f64::EPSILON);
        assert!((settings.failed_session_retention_seconds - 60.0).abs() < f64::EPSILON);
        assert!(settings.persist_sequence_state);
        assert_eq!(settings.sequence_reservation_block, 128);
        assert_eq!(settings.normalize_height, 720);
        assert_eq!(settings.normalize_fps, "25");
        assert_eq!(settings.copy_min_verified_candidates, 2);
        assert!((settings.reconnect_grace_min_seconds - 10.0).abs() < f64::EPSILON);
        assert!((settings.reconnect_grace_max_seconds - 20.0).abs() < f64::EPSILON);
        assert!((settings.source_recovery_deadline_seconds - 12.0).abs() < f64::EPSILON);
        assert_eq!(settings.same_source_retries, 3);
        assert_eq!(settings.retry_backoff_initial_ms, 500);
        assert!((settings.failed_idle_retry_initial_seconds - 2.0).abs() < f64::EPSILON);
        assert!((settings.failed_idle_retry_max_seconds - 300.0).abs() < f64::EPSILON);
        assert!((settings.playlist_wait_seconds - 10.0).abs() < f64::EPSILON);
        assert!(
            settings.playlist_wait_seconds >= settings.segment_seconds * 2.0,
            "tv_fast cold start must wait for at least two segments"
        );
        assert_eq!(settings.retry_after_seconds, 2);
        assert!(settings.capacity_returns_503);
        assert_eq!(
            settings.playlist_cache_control,
            "no-cache, max-age=0, must-revalidate"
        );
        assert_eq!(
            settings.segment_cache_control,
            "public, max-age=60, immutable"
        );
    }

    #[test]
    fn compat_profile_restores_legacy_defaults() {
        let mut settings = Settings::default();
        settings.apply_compat_profile();
        assert_eq!(settings.hls_profile, HlsProfile::Compat);
        assert!((settings.segment_seconds - 3.0).abs() < f64::EPSILON);
        assert!((settings.holdback_seconds - 6.0).abs() < f64::EPSILON);
        assert_eq!(settings.startup_min_segments, 4);
        assert_eq!(settings.startup_min_publishable_segments, 1);
        assert!((settings.segment_retention_seconds - 10.0).abs() < f64::EPSILON);
        assert!((settings.failed_session_retention_seconds - 30.0).abs() < f64::EPSILON);
        assert_eq!(settings.same_source_retries, 0);
        assert!((settings.failed_idle_retry_initial_seconds).abs() < f64::EPSILON);
        assert!((settings.playlist_wait_seconds - 30.0).abs() < f64::EPSILON);
        assert_eq!(settings.playlist_cache_control, "no-cache");
        assert_eq!(settings.segment_cache_control, "no-cache");
        assert!(!settings.capacity_returns_503);
        settings.validate().expect("compat profile must validate");
    }

    #[test]
    fn parses_gate_a_toml_and_compat_ini() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("iptv-rs.toml"),
            "[hls]\nprofile = \"tv_fast\"\nnormalize_height = 1080\nnormalize_fps = \"30000/1001\"\n\
             startup_min_publishable_segments = 2\nstartup_holdback_seconds = 0.0\n\
             failed_session_retention_seconds = 90.0\nsequence_reservation_block = 256\n\
             copy_min_verified_candidates = 2\ncopy_max_segment_seconds = 7.5\n\
             same_source_retries = 3\nfailed_idle_retry_initial_seconds = 2.0\n\
             failed_idle_retry_max_seconds = 300.0\nplaylist_wait_seconds = 1.5\n\
             reconnect_grace_min_seconds = 10.0\nreconnect_grace_max_seconds = 20.0\n\
             [runtime]\nffmpeg_rw_timeout_ms = 8000\nffmpeg_probesize_bytes = 2097152\n",
        )
        .expect("gate a toml");
        let settings = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            output_dir: Some(directory.path().join("out")),
            ..CliOverrides::default()
        })
        .expect("gate a toml must load");
        assert_eq!(settings.normalize_height, 1080);
        assert_eq!(settings.normalize_fps, "30000/1001");
        assert_eq!(settings.sequence_reservation_block, 256);
        assert!((settings.copy_max_segment_seconds - 7.5).abs() < f64::EPSILON);
        assert_eq!(settings.ffmpeg_rw_timeout_ms, 8000);
        assert_eq!(settings.ffmpeg_probesize_bytes, 2_097_152);

        let compat_dir = tempdir().expect("compat temp dir");
        fs::write(
            compat_dir.path().join("config.ini"),
            "[Settings]\nhls_profile = compat\nsame_source_retries = 1\nsegment_seconds = 2.5\n",
        )
        .expect("compat ini");
        let compat = Settings::load(CliOverrides {
            config_dir: Some(compat_dir.path().to_path_buf()),
            output_dir: Some(compat_dir.path().join("out")),
            ..CliOverrides::default()
        })
        .expect("compat ini must load");
        assert_eq!(compat.hls_profile, HlsProfile::Compat);
        // Explicit keys override the compat preset even in the same INI file.
        assert_eq!(compat.same_source_retries, 1);
        assert!((compat.segment_seconds - 2.5).abs() < f64::EPSILON);
        // Unspecified knobs keep the legacy compat defaults.
        assert!((compat.holdback_seconds - 6.0).abs() < f64::EPSILON);
        assert_eq!(compat.startup_min_segments, 4);
        assert_eq!(compat.playlist_cache_control, "no-cache");
    }

    #[test]
    fn validates_gate_a_knobs() {
        assert!(
            Settings {
                normalize_height: 480,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Settings {
                normalize_fps: "60".to_string(),
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Settings {
                failed_session_retention_seconds: 5.0,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Settings {
                retry_jitter_pct: 150.0,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Settings {
                reconnect_grace_min_seconds: 25.0,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Settings {
                copy_min_verified_candidates: 0,
                ..Settings::default()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn ambiguous_policy_and_secret_store_load_from_toml_ini_and_cli() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("iptv-rs.toml"),
            "[hls]\nambiguous_legacy_policy = \"reject\"\n\
             [runtime]\nsecret_store_path = \"/run/secrets/iptv-rs/candidate-secrets.v1.json\"\n",
        )
        .expect("toml fixture must be written");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nambiguous_legacy_policy = first\n",
        )
        .expect("ini fixture must be written");

        // config.ini overrides iptv-rs.toml; runtime.secret_store_path from TOML
        // remains unless overridden.
        let settings = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            ..CliOverrides::default()
        })
        .expect("settings");
        assert_eq!(
            settings.ambiguous_legacy_policy,
            AmbiguousLegacyPolicy::First
        );
        assert_eq!(
            settings.secret_store_path.as_deref(),
            Some(Path::new("/run/secrets/iptv-rs/candidate-secrets.v1.json"))
        );
        let options = settings.catalog_load_options();
        assert_eq!(
            options.ambiguous_legacy_policy,
            AmbiguousLegacyPolicy::First
        );
        assert_eq!(options.secret_store_path, settings.secret_store_path);

        // CLI overrides both files.
        let settings = Settings::load(CliOverrides {
            config_dir: Some(directory.path().to_path_buf()),
            ambiguous_legacy_policy: Some(AmbiguousLegacyPolicy::Reject),
            secret_store_path: Some(PathBuf::from("/tmp/override-secrets.json")),
            ..CliOverrides::default()
        })
        .expect("settings with cli overrides");
        assert_eq!(
            settings.ambiguous_legacy_policy,
            AmbiguousLegacyPolicy::Reject
        );
        assert_eq!(
            settings.secret_store_path,
            Some(PathBuf::from("/tmp/override-secrets.json"))
        );
    }
}
