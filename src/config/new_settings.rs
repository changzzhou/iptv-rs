//! Optional M2 TOML settings plus environment/CLI override handling.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::compat::{
    normalize_public_url, parse_bool, parse_f64, parse_time_zone, parse_update_times, parse_usize,
};
use super::{HlsProfile, Settings, TranscodeMode, UpdateMode};
use crate::identity::AmbiguousLegacyPolicy;

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub config_dir: Option<std::path::PathBuf>,
    pub output_dir: Option<std::path::PathBuf>,
    pub candidates_file: Option<std::path::PathBuf>,
    pub runtime_dir: Option<std::path::PathBuf>,
    pub secret_store_path: Option<std::path::PathBuf>,
    pub ambiguous_legacy_policy: Option<AmbiguousLegacyPolicy>,
    pub listen: Option<SocketAddr>,
    pub public_url: Option<String>,
    pub segment_seconds: Option<f64>,
    pub holdback_seconds: Option<f64>,
    pub startup_min_segments: Option<usize>,
    pub playlist_window_seconds: Option<f64>,
    pub idle_seconds: Option<f64>,
    pub max_streams: Option<usize>,
    pub switch_cooldown_seconds: Option<f64>,
    pub max_auto_switches: Option<usize>,
    pub auto_switch_window_seconds: Option<f64>,
    pub first_segment_timeout_seconds: Option<f64>,
    pub stall_timeout_seconds: Option<f64>,
    pub warmup_seconds: Option<f64>,
    pub health_window_seconds: Option<f64>,
    pub segment_retention_seconds: Option<f64>,
    pub transcode_mode: Option<TranscodeMode>,
    pub qsv_hw_decode: Option<bool>,
    pub ffmpeg_path: Option<std::path::PathBuf>,
    pub ffprobe_path: Option<std::path::PathBuf>,
    pub input_realtime: Option<bool>,
    pub poll_interval_ms: Option<u64>,
    pub startup_timeout_seconds: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlSettings {
    hls: Option<HlsSection>,
    health: Option<HealthSection>,
    runtime: Option<RuntimeSection>,
}

#[derive(Debug, Deserialize, Default)]
struct HlsSection {
    profile: Option<String>,
    segment_seconds: Option<f64>,
    holdback_seconds: Option<f64>,
    startup_min_segments: Option<usize>,
    startup_min_publishable_segments: Option<usize>,
    startup_holdback_seconds: Option<f64>,
    playlist_window_seconds: Option<f64>,
    idle_seconds: Option<f64>,
    max_active_producers: Option<usize>,
    max_streams: Option<usize>,
    switch_cooldown_seconds: Option<f64>,
    max_auto_switches: Option<usize>,
    auto_switch_window_seconds: Option<f64>,
    segment_retention_seconds: Option<f64>,
    failed_session_retention_seconds: Option<f64>,
    persist_sequence_state: Option<bool>,
    sequence_reservation_block: Option<u64>,
    state_dir: Option<String>,
    transcode_mode: Option<String>,
    qsv_hw_decode: Option<bool>,
    normalize_height: Option<u32>,
    normalize_fps: Option<String>,
    target_audio_codec: Option<String>,
    target_audio_rate: Option<u32>,
    target_audio_channels: Option<u8>,
    target_audio_bitrate_kbps: Option<u32>,
    copy_validate_first_segment: Option<bool>,
    copy_max_segment_seconds: Option<f64>,
    copy_min_verified_candidates: Option<usize>,
    discontinuity_on_session_start: Option<bool>,
    reconnect_grace_min_seconds: Option<f64>,
    reconnect_grace_max_seconds: Option<f64>,
    reconnect_grace_startup_budget_seconds: Option<f64>,
    source_recovery_deadline_seconds: Option<f64>,
    same_source_retries: Option<usize>,
    retry_backoff_initial_ms: Option<u64>,
    retry_backoff_multiplier: Option<f64>,
    retry_backoff_max_ms: Option<u64>,
    retry_jitter_pct: Option<f64>,
    failed_idle_retry_initial_seconds: Option<f64>,
    failed_idle_retry_max_seconds: Option<f64>,
    failed_idle_retry_jitter_pct: Option<f64>,
    stable_reset_seconds: Option<f64>,
    playlist_wait_seconds: Option<f64>,
    playlist_cache_control: Option<String>,
    segment_cache_control: Option<String>,
    retry_after_seconds: Option<u64>,
    capacity_returns_503: Option<bool>,
    ambiguous_legacy_policy: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct HealthSection {
    first_segment_timeout_seconds: Option<f64>,
    stall_timeout_seconds: Option<f64>,
    warmup_seconds: Option<f64>,
    health_window_seconds: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct RuntimeSection {
    ffmpeg_path: Option<String>,
    ffprobe_path: Option<String>,
    input_realtime: Option<bool>,
    poll_interval_ms: Option<u64>,
    startup_timeout_seconds: Option<f64>,
    upstream_connect_timeout_seconds: Option<f64>,
    upstream_read_timeout_seconds: Option<f64>,
    ffmpeg_rw_timeout_ms: Option<u64>,
    ffmpeg_probesize_bytes: Option<u64>,
    ffmpeg_analyzeduration_us: Option<u64>,
    error_log_tail_lines: Option<usize>,
    secret_store_path: Option<String>,
}

pub(super) fn apply_toml(settings: &mut Settings, path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: TomlSettings =
        toml::from_str(&text).with_context(|| format!("invalid TOML in {}", path.display()))?;
    if let Some(hls) = parsed.hls {
        if let Some(profile) = hls.profile.as_deref() {
            settings.hls_profile = HlsProfile::parse(profile)?;
            if settings.hls_profile == HlsProfile::Compat {
                settings.apply_compat_profile();
            } else {
                settings.apply_tv_fast_profile();
            }
        }
        set_if_some(&mut settings.segment_seconds, hls.segment_seconds);
        set_if_some(&mut settings.holdback_seconds, hls.holdback_seconds);
        set_if_some(&mut settings.startup_min_segments, hls.startup_min_segments);
        set_if_some(
            &mut settings.playlist_window_seconds,
            hls.playlist_window_seconds,
        );
        set_if_some(&mut settings.idle_seconds, hls.idle_seconds);
        if let Some(value) = hls.max_active_producers.or(hls.max_streams) {
            settings.max_streams = value;
        }
        set_if_some(
            &mut settings.switch_cooldown_seconds,
            hls.switch_cooldown_seconds,
        );
        set_if_some(&mut settings.max_auto_switches, hls.max_auto_switches);
        set_if_some(
            &mut settings.auto_switch_window_seconds,
            hls.auto_switch_window_seconds,
        );
        set_if_some(
            &mut settings.segment_retention_seconds,
            hls.segment_retention_seconds,
        );
        if let Some(value) = hls.transcode_mode {
            settings.transcode_mode = TranscodeMode::parse(&value)?;
        }
        set_if_some(&mut settings.qsv_hw_decode, hls.qsv_hw_decode);
        set_if_some(
            &mut settings.startup_min_publishable_segments,
            hls.startup_min_publishable_segments,
        );
        set_if_some(
            &mut settings.startup_holdback_seconds,
            hls.startup_holdback_seconds,
        );
        set_if_some(
            &mut settings.failed_session_retention_seconds,
            hls.failed_session_retention_seconds,
        );
        set_if_some(
            &mut settings.persist_sequence_state,
            hls.persist_sequence_state,
        );
        set_if_some(
            &mut settings.sequence_reservation_block,
            hls.sequence_reservation_block,
        );
        if let Some(value) = hls.state_dir {
            settings.state_dir = Some(value.into());
        }
        set_if_some(&mut settings.normalize_height, hls.normalize_height);
        if let Some(value) = hls.normalize_fps {
            settings.normalize_fps = value;
        }
        if let Some(value) = hls.target_audio_codec {
            settings.target_audio_codec = value;
        }
        set_if_some(&mut settings.target_audio_rate, hls.target_audio_rate);
        set_if_some(
            &mut settings.target_audio_channels,
            hls.target_audio_channels,
        );
        set_if_some(
            &mut settings.target_audio_bitrate_kbps,
            hls.target_audio_bitrate_kbps,
        );
        set_if_some(
            &mut settings.copy_validate_first_segment,
            hls.copy_validate_first_segment,
        );
        set_if_some(
            &mut settings.copy_max_segment_seconds,
            hls.copy_max_segment_seconds,
        );
        set_if_some(
            &mut settings.copy_min_verified_candidates,
            hls.copy_min_verified_candidates,
        );
        set_if_some(
            &mut settings.discontinuity_on_session_start,
            hls.discontinuity_on_session_start,
        );
        set_if_some(
            &mut settings.reconnect_grace_min_seconds,
            hls.reconnect_grace_min_seconds,
        );
        set_if_some(
            &mut settings.reconnect_grace_max_seconds,
            hls.reconnect_grace_max_seconds,
        );
        set_if_some(
            &mut settings.reconnect_grace_startup_budget_seconds,
            hls.reconnect_grace_startup_budget_seconds,
        );
        set_if_some(
            &mut settings.source_recovery_deadline_seconds,
            hls.source_recovery_deadline_seconds,
        );
        set_if_some(&mut settings.same_source_retries, hls.same_source_retries);
        set_if_some(
            &mut settings.retry_backoff_initial_ms,
            hls.retry_backoff_initial_ms,
        );
        set_if_some(
            &mut settings.retry_backoff_multiplier,
            hls.retry_backoff_multiplier,
        );
        set_if_some(&mut settings.retry_backoff_max_ms, hls.retry_backoff_max_ms);
        set_if_some(&mut settings.retry_jitter_pct, hls.retry_jitter_pct);
        set_if_some(
            &mut settings.failed_idle_retry_initial_seconds,
            hls.failed_idle_retry_initial_seconds,
        );
        set_if_some(
            &mut settings.failed_idle_retry_max_seconds,
            hls.failed_idle_retry_max_seconds,
        );
        set_if_some(
            &mut settings.failed_idle_retry_jitter_pct,
            hls.failed_idle_retry_jitter_pct,
        );
        set_if_some(&mut settings.stable_reset_seconds, hls.stable_reset_seconds);
        set_if_some(
            &mut settings.playlist_wait_seconds,
            hls.playlist_wait_seconds,
        );
        if let Some(value) = hls.playlist_cache_control {
            settings.playlist_cache_control = value;
        }
        if let Some(value) = hls.segment_cache_control {
            settings.segment_cache_control = value;
        }
        set_if_some(&mut settings.retry_after_seconds, hls.retry_after_seconds);
        set_if_some(&mut settings.capacity_returns_503, hls.capacity_returns_503);
        if let Some(value) = hls.ambiguous_legacy_policy {
            settings.ambiguous_legacy_policy = value.trim().parse().map_err(anyhow::Error::msg)?;
        }
    }
    if let Some(health) = parsed.health {
        set_if_some(
            &mut settings.first_segment_timeout_seconds,
            health.first_segment_timeout_seconds,
        );
        set_if_some(
            &mut settings.stall_timeout_seconds,
            health.stall_timeout_seconds,
        );
        set_if_some(&mut settings.warmup_seconds, health.warmup_seconds);
        set_if_some(
            &mut settings.health_window_seconds,
            health.health_window_seconds,
        );
    }
    if let Some(runtime) = parsed.runtime {
        if let Some(value) = runtime.ffmpeg_path {
            settings.ffmpeg_path = value.into();
        }
        if let Some(value) = runtime.ffprobe_path {
            settings.ffprobe_path = value.into();
        }
        set_if_some(&mut settings.input_realtime, runtime.input_realtime);
        set_if_some(&mut settings.poll_interval_ms, runtime.poll_interval_ms);
        set_if_some(
            &mut settings.startup_timeout_seconds,
            runtime.startup_timeout_seconds,
        );
        set_if_some(
            &mut settings.upstream_connect_timeout_seconds,
            runtime.upstream_connect_timeout_seconds,
        );
        set_if_some(
            &mut settings.upstream_read_timeout_seconds,
            runtime.upstream_read_timeout_seconds,
        );
        set_if_some(
            &mut settings.ffmpeg_rw_timeout_ms,
            runtime.ffmpeg_rw_timeout_ms,
        );
        set_if_some(
            &mut settings.ffmpeg_probesize_bytes,
            runtime.ffmpeg_probesize_bytes,
        );
        set_if_some(
            &mut settings.ffmpeg_analyzeduration_us,
            runtime.ffmpeg_analyzeduration_us,
        );
        set_if_some(
            &mut settings.error_log_tail_lines,
            runtime.error_log_tail_lines,
        );
        if let Some(value) = runtime
            .secret_store_path
            .filter(|value| !value.trim().is_empty())
        {
            settings.secret_store_path = Some(value.into());
        }
    }
    Ok(())
}

pub(super) fn apply_env(settings: &mut Settings) -> Result<()> {
    if let Some(value) =
        non_empty_env("IPTV_RS_HLS_PROFILE").or_else(|| non_empty_env("HLS_PROFILE"))
    {
        settings.hls_profile = HlsProfile::parse(&value)?;
        if settings.hls_profile == HlsProfile::Compat {
            settings.apply_compat_profile();
        } else {
            settings.apply_tv_fast_profile();
        }
    }
    apply_short_env_aliases(settings)?;
    if let Some(value) = non_empty_env("RTMP_IDLE_TIMEOUT") {
        settings.idle_seconds = parse_f64(&value, "RTMP_IDLE_TIMEOUT")?;
    }
    if let Some(value) = non_empty_env("RTMP_MAX_STREAMS") {
        settings.max_streams = parse_usize(&value, "RTMP_MAX_STREAMS")?;
    }

    if let Some(value) = non_empty_env("PUBLIC_URL") {
        settings.public_url = Some(normalize_public_url(&value));
    } else if let Some(domain) = non_empty_env("PUBLIC_DOMAIN") {
        let port = non_empty_env("PUBLIC_PORT").unwrap_or_else(|| "28000".to_string());
        if !domain.contains("://") {
            settings.public_url = Some(format!("http://{domain}:{port}"));
        }
    }

    env_f64(
        "IPTV_RS_SEGMENT_SECONDS",
        "segment_seconds",
        &mut settings.segment_seconds,
    )?;
    env_f64(
        "IPTV_RS_HOLDBACK_SECONDS",
        "holdback_seconds",
        &mut settings.holdback_seconds,
    )?;
    env_usize(
        "IPTV_RS_STARTUP_MIN_SEGMENTS",
        "startup_min_segments",
        &mut settings.startup_min_segments,
    )?;
    env_f64(
        "IPTV_RS_PLAYLIST_WINDOW_SECONDS",
        "playlist_window_seconds",
        &mut settings.playlist_window_seconds,
    )?;
    env_f64(
        "IPTV_RS_IDLE_SECONDS",
        "idle_seconds",
        &mut settings.idle_seconds,
    )?;
    env_usize(
        "IPTV_RS_MAX_ACTIVE_PRODUCERS",
        "max_active_producers",
        &mut settings.max_streams,
    )?;
    env_f64(
        "IPTV_RS_SWITCH_COOLDOWN_SECONDS",
        "switch_cooldown_seconds",
        &mut settings.switch_cooldown_seconds,
    )?;
    env_usize(
        "IPTV_RS_MAX_AUTO_SWITCHES",
        "max_auto_switches",
        &mut settings.max_auto_switches,
    )?;
    env_f64(
        "IPTV_RS_AUTO_SWITCH_WINDOW_SECONDS",
        "auto_switch_window_seconds",
        &mut settings.auto_switch_window_seconds,
    )?;
    env_f64(
        "IPTV_RS_FIRST_SEGMENT_TIMEOUT_SECONDS",
        "first_segment_timeout_seconds",
        &mut settings.first_segment_timeout_seconds,
    )?;
    env_f64(
        "IPTV_RS_STALL_TIMEOUT_SECONDS",
        "stall_timeout_seconds",
        &mut settings.stall_timeout_seconds,
    )?;
    env_f64(
        "IPTV_RS_WARMUP_SECONDS",
        "warmup_seconds",
        &mut settings.warmup_seconds,
    )?;
    env_f64(
        "IPTV_RS_HEALTH_WINDOW_SECONDS",
        "health_window_seconds",
        &mut settings.health_window_seconds,
    )?;
    env_f64(
        "IPTV_RS_SEGMENT_RETENTION_SECONDS",
        "segment_retention_seconds",
        &mut settings.segment_retention_seconds,
    )?;
    env_optional_path("IPTV_RS_RUNTIME_DIR", &mut settings.runtime_dir)?;
    env_optional_path("IPTV_RS_SECRET_STORE_PATH", &mut settings.secret_store_path)?;
    if let Some(value) = non_empty_env("IPTV_RS_AMBIGUOUS_LEGACY_POLICY") {
        settings.ambiguous_legacy_policy = value.trim().parse().map_err(anyhow::Error::msg)?;
    }
    env_path("IPTV_RS_FFMPEG_PATH", &mut settings.ffmpeg_path)?;
    env_path("IPTV_RS_FFPROBE_PATH", &mut settings.ffprobe_path)?;
    env_bool(
        "IPTV_RS_INPUT_REALTIME",
        "input_realtime",
        &mut settings.input_realtime,
    )?;
    env_bool(
        "IPTV_RS_QSV_HW_DECODE",
        "qsv_hw_decode",
        &mut settings.qsv_hw_decode,
    )?;
    env_u64_env(
        "IPTV_RS_POLL_INTERVAL_MS",
        "poll_interval_ms",
        &mut settings.poll_interval_ms,
    )?;
    env_f64(
        "IPTV_RS_STARTUP_TIMEOUT_SECONDS",
        "startup_timeout_seconds",
        &mut settings.startup_timeout_seconds,
    )?;
    env_bool(
        "IPTV_RS_OPEN_UPDATE",
        "open_update",
        &mut settings.open_update,
    )?;
    env_bool(
        "IPTV_RS_UPDATE_STARTUP",
        "update_startup",
        &mut settings.update_startup,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_UPDATE_MODE") {
        settings.update_mode = UpdateMode::parse(&value)?;
    }
    env_f64(
        "IPTV_RS_UPDATE_INTERVAL_HOURS",
        "update_interval",
        &mut settings.update_interval_hours,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_UPDATE_INTERVAL") {
        settings.update_interval_hours = parse_f64(&value, "IPTV_RS_UPDATE_INTERVAL")?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_UPDATE_TIMES") {
        settings.update_times = parse_update_times(&value)?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_TIME_ZONE") {
        settings.time_zone = parse_time_zone(&value)?;
    }
    env_optional_path("IPTV_RS_LOGO_DIR", &mut settings.logo_dir)?;
    if let Some(value) = non_empty_env("IPTV_RS_LOGO_TYPE") {
        settings.logo_type = value.trim().trim_start_matches('.').to_string();
    }
    env_bool(
        "IPTV_RS_LOGO_LEGACY_EXTERNAL",
        "logo_legacy_external",
        &mut settings.logo_legacy_external,
    )?;

    env_f64(
        "IPTV_RS_STARTUP_HOLDBACK_SECONDS",
        "startup_holdback_seconds",
        &mut settings.startup_holdback_seconds,
    )?;
    env_usize(
        "IPTV_RS_STARTUP_MIN_PUBLISHABLE_SEGMENTS",
        "startup_min_publishable_segments",
        &mut settings.startup_min_publishable_segments,
    )?;
    env_f64(
        "IPTV_RS_FAILED_SESSION_RETENTION_SECONDS",
        "failed_session_retention_seconds",
        &mut settings.failed_session_retention_seconds,
    )?;
    env_bool(
        "IPTV_RS_PERSIST_SEQUENCE_STATE",
        "persist_sequence_state",
        &mut settings.persist_sequence_state,
    )?;
    env_u64_env(
        "IPTV_RS_SEQUENCE_RESERVATION_BLOCK",
        "sequence_reservation_block",
        &mut settings.sequence_reservation_block,
    )?;
    env_optional_path("IPTV_RS_STATE_DIR", &mut settings.state_dir)?;
    if let Some(value) = non_empty_env("IPTV_RS_NORMALIZE_HEIGHT") {
        settings.normalize_height = value.trim().parse::<u32>().with_context(|| {
            format!("IPTV_RS_NORMALIZE_HEIGHT must be an integer, got {value:?}")
        })?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_NORMALIZE_FPS") {
        settings.normalize_fps = value.trim().to_string();
    }
    if let Some(value) = non_empty_env("IPTV_RS_TARGET_AUDIO_CODEC") {
        settings.target_audio_codec = value.trim().to_string();
    }
    if let Some(value) = non_empty_env("IPTV_RS_TARGET_AUDIO_RATE") {
        settings.target_audio_rate = value.trim().parse::<u32>().with_context(|| {
            format!("IPTV_RS_TARGET_AUDIO_RATE must be an integer, got {value:?}")
        })?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_TARGET_AUDIO_CHANNELS") {
        settings.target_audio_channels = value.trim().parse::<u8>().with_context(|| {
            format!("IPTV_RS_TARGET_AUDIO_CHANNELS must be an integer, got {value:?}")
        })?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_TARGET_AUDIO_BITRATE_KBPS") {
        settings.target_audio_bitrate_kbps = value.trim().parse::<u32>().with_context(|| {
            format!("IPTV_RS_TARGET_AUDIO_BITRATE_KBPS must be an integer, got {value:?}")
        })?;
    }
    env_bool(
        "IPTV_RS_COPY_VALIDATE_FIRST_SEGMENT",
        "copy_validate_first_segment",
        &mut settings.copy_validate_first_segment,
    )?;
    env_f64(
        "IPTV_RS_COPY_MAX_SEGMENT_SECONDS",
        "copy_max_segment_seconds",
        &mut settings.copy_max_segment_seconds,
    )?;
    env_usize(
        "IPTV_RS_COPY_MIN_VERIFIED_CANDIDATES",
        "copy_min_verified_candidates",
        &mut settings.copy_min_verified_candidates,
    )?;
    env_bool(
        "IPTV_RS_DISCONTINUITY_ON_SESSION_START",
        "discontinuity_on_session_start",
        &mut settings.discontinuity_on_session_start,
    )?;
    env_f64(
        "IPTV_RS_RECONNECT_GRACE_MIN_SECONDS",
        "reconnect_grace_min_seconds",
        &mut settings.reconnect_grace_min_seconds,
    )?;
    env_f64(
        "IPTV_RS_RECONNECT_GRACE_MAX_SECONDS",
        "reconnect_grace_max_seconds",
        &mut settings.reconnect_grace_max_seconds,
    )?;
    env_f64(
        "IPTV_RS_RECONNECT_GRACE_STARTUP_BUDGET_SECONDS",
        "reconnect_grace_startup_budget_seconds",
        &mut settings.reconnect_grace_startup_budget_seconds,
    )?;
    env_f64(
        "IPTV_RS_SOURCE_RECOVERY_DEADLINE_SECONDS",
        "source_recovery_deadline_seconds",
        &mut settings.source_recovery_deadline_seconds,
    )?;
    env_usize(
        "IPTV_RS_SAME_SOURCE_RETRIES",
        "same_source_retries",
        &mut settings.same_source_retries,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_RETRY_BACKOFF_INITIAL_MS") {
        settings.retry_backoff_initial_ms = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_RETRY_BACKOFF_INITIAL_MS must be an integer, got {value:?}")
        })?;
    }
    env_f64(
        "IPTV_RS_RETRY_BACKOFF_MULTIPLIER",
        "retry_backoff_multiplier",
        &mut settings.retry_backoff_multiplier,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_RETRY_BACKOFF_MAX_MS") {
        settings.retry_backoff_max_ms = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_RETRY_BACKOFF_MAX_MS must be an integer, got {value:?}")
        })?;
    }
    env_f64(
        "IPTV_RS_RETRY_JITTER_PCT",
        "retry_jitter_pct",
        &mut settings.retry_jitter_pct,
    )?;
    env_f64(
        "IPTV_RS_FAILED_IDLE_RETRY_INITIAL_SECONDS",
        "failed_idle_retry_initial_seconds",
        &mut settings.failed_idle_retry_initial_seconds,
    )?;
    env_f64(
        "IPTV_RS_FAILED_IDLE_RETRY_MAX_SECONDS",
        "failed_idle_retry_max_seconds",
        &mut settings.failed_idle_retry_max_seconds,
    )?;
    env_f64(
        "IPTV_RS_FAILED_IDLE_RETRY_JITTER_PCT",
        "failed_idle_retry_jitter_pct",
        &mut settings.failed_idle_retry_jitter_pct,
    )?;
    env_f64(
        "IPTV_RS_STABLE_RESET_SECONDS",
        "stable_reset_seconds",
        &mut settings.stable_reset_seconds,
    )?;
    env_f64(
        "IPTV_RS_PLAYLIST_WAIT_SECONDS",
        "playlist_wait_seconds",
        &mut settings.playlist_wait_seconds,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_PLAYLIST_CACHE_CONTROL") {
        settings.playlist_cache_control = value.trim().to_string();
    }
    if let Some(value) = non_empty_env("IPTV_RS_SEGMENT_CACHE_CONTROL") {
        settings.segment_cache_control = value.trim().to_string();
    }
    if let Some(value) = non_empty_env("IPTV_RS_RETRY_AFTER_SECONDS") {
        settings.retry_after_seconds = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_RETRY_AFTER_SECONDS must be an integer, got {value:?}")
        })?;
    }
    env_bool(
        "IPTV_RS_CAPACITY_RETURNS_503",
        "capacity_returns_503",
        &mut settings.capacity_returns_503,
    )?;
    env_f64(
        "IPTV_RS_UPSTREAM_CONNECT_TIMEOUT_SECONDS",
        "upstream_connect_timeout_seconds",
        &mut settings.upstream_connect_timeout_seconds,
    )?;
    env_f64(
        "IPTV_RS_UPSTREAM_READ_TIMEOUT_SECONDS",
        "upstream_read_timeout_seconds",
        &mut settings.upstream_read_timeout_seconds,
    )?;
    if let Some(value) = non_empty_env("IPTV_RS_FFMPEG_RW_TIMEOUT_MS") {
        settings.ffmpeg_rw_timeout_ms = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_FFMPEG_RW_TIMEOUT_MS must be an integer, got {value:?}")
        })?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_FFMPEG_PROBESIZE_BYTES") {
        settings.ffmpeg_probesize_bytes = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_FFMPEG_PROBESIZE_BYTES must be an integer, got {value:?}")
        })?;
    }
    if let Some(value) = non_empty_env("IPTV_RS_FFMPEG_ANALYZEDURATION_US") {
        settings.ffmpeg_analyzeduration_us = value.trim().parse::<u64>().with_context(|| {
            format!("IPTV_RS_FFMPEG_ANALYZEDURATION_US must be an integer, got {value:?}")
        })?;
    }
    env_usize(
        "IPTV_RS_ERROR_LOG_TAIL_LINES",
        "error_log_tail_lines",
        &mut settings.error_log_tail_lines,
    )?;
    if let Some(value) =
        non_empty_env("IPTV_RS_TRANSCODE_MODE").or_else(|| non_empty_env("RTMP_TRANSCODE_MODE"))
    {
        settings.transcode_mode = TranscodeMode::parse(&value)?;
    }
    Ok(())
}

fn apply_short_env_aliases(settings: &mut Settings) -> Result<()> {
    env_alias_f64("SEGMENT_SECONDS", &mut settings.segment_seconds)?;
    env_alias_f64("HOLDBACK_SECONDS", &mut settings.holdback_seconds)?;
    env_alias_usize("STARTUP_MIN_SEGMENTS", &mut settings.startup_min_segments)?;
    env_alias_f64(
        "PLAYLIST_WINDOW_SECONDS",
        &mut settings.playlist_window_seconds,
    )?;
    env_alias_f64("IDLE_SECONDS", &mut settings.idle_seconds)?;
    env_alias_usize("MAX_STREAMS", &mut settings.max_streams)?;
    env_alias_usize("MAX_ACTIVE_PRODUCERS", &mut settings.max_streams)?;
    env_alias_f64(
        "SWITCH_COOLDOWN_SECONDS",
        &mut settings.switch_cooldown_seconds,
    )?;
    env_alias_usize("MAX_AUTO_SWITCHES", &mut settings.max_auto_switches)?;
    env_alias_f64(
        "AUTO_SWITCH_WINDOW_SECONDS",
        &mut settings.auto_switch_window_seconds,
    )?;
    env_alias_f64(
        "FIRST_SEGMENT_TIMEOUT_SECONDS",
        &mut settings.first_segment_timeout_seconds,
    )?;
    env_alias_f64("STALL_TIMEOUT_SECONDS", &mut settings.stall_timeout_seconds)?;
    env_alias_f64("WARMUP_SECONDS", &mut settings.warmup_seconds)?;
    env_alias_f64("HEALTH_WINDOW_SECONDS", &mut settings.health_window_seconds)?;
    if let Some(value) = non_empty_env("TRANSCODE_MODE") {
        settings.transcode_mode = TranscodeMode::parse(&value)?;
    }
    env_alias_bool("QSV_HW_DECODE", &mut settings.qsv_hw_decode)?;
    if let Some(value) = non_empty_env("FFMPEG_PATH") {
        settings.ffmpeg_path = value.trim().into();
    }
    if let Some(value) = non_empty_env("FFPROBE_PATH") {
        settings.ffprobe_path = value.trim().into();
    }
    if let Some(value) = non_empty_env("STARTUP_TIMEOUT_SECONDS") {
        settings.startup_timeout_seconds = parse_f64(&value, "STARTUP_TIMEOUT_SECONDS")?;
    }
    Ok(())
}

fn env_alias_f64(name: &str, target: &mut f64) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = parse_f64(&value, name)?;
    }
    Ok(())
}

fn env_alias_usize(name: &str, target: &mut usize) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = parse_usize(&value, name)?;
    }
    Ok(())
}

fn env_alias_bool(name: &str, target: &mut bool) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = parse_bool(&value, name)?;
    }
    Ok(())
}

pub(super) fn apply_cli(settings: &mut Settings, overrides: CliOverrides) -> Result<()> {
    if let Some(value) = overrides.output_dir {
        settings.output_dir = value;
    }
    settings.config_dir = overrides.config_dir.or_else(|| settings.config_dir.clone());
    settings.candidates_file = overrides.candidates_file;
    if let Some(value) = overrides.runtime_dir {
        settings.runtime_dir = Some(value);
    }
    if let Some(value) = overrides.secret_store_path {
        settings.secret_store_path = Some(value);
    }
    if let Some(value) = overrides.ambiguous_legacy_policy {
        settings.ambiguous_legacy_policy = value;
    }
    if let Some(value) = overrides.listen {
        settings.listen = value;
    }
    if let Some(value) = overrides.public_url {
        let normalized = normalize_public_url(&value);
        settings.public_url = (!normalized.is_empty()).then_some(normalized);
    }
    set_if_some(&mut settings.segment_seconds, overrides.segment_seconds);
    set_if_some(&mut settings.holdback_seconds, overrides.holdback_seconds);
    set_if_some(
        &mut settings.startup_min_segments,
        overrides.startup_min_segments,
    );
    set_if_some(
        &mut settings.playlist_window_seconds,
        overrides.playlist_window_seconds,
    );
    set_if_some(&mut settings.idle_seconds, overrides.idle_seconds);
    set_if_some(&mut settings.max_streams, overrides.max_streams);
    set_if_some(
        &mut settings.switch_cooldown_seconds,
        overrides.switch_cooldown_seconds,
    );
    set_if_some(&mut settings.max_auto_switches, overrides.max_auto_switches);
    set_if_some(
        &mut settings.auto_switch_window_seconds,
        overrides.auto_switch_window_seconds,
    );
    set_if_some(
        &mut settings.first_segment_timeout_seconds,
        overrides.first_segment_timeout_seconds,
    );
    set_if_some(
        &mut settings.stall_timeout_seconds,
        overrides.stall_timeout_seconds,
    );
    set_if_some(&mut settings.warmup_seconds, overrides.warmup_seconds);
    set_if_some(
        &mut settings.health_window_seconds,
        overrides.health_window_seconds,
    );
    set_if_some(
        &mut settings.segment_retention_seconds,
        overrides.segment_retention_seconds,
    );
    if let Some(value) = overrides.transcode_mode {
        settings.transcode_mode = value;
    }
    set_if_some(&mut settings.qsv_hw_decode, overrides.qsv_hw_decode);
    if let Some(value) = overrides.ffmpeg_path {
        settings.ffmpeg_path = value;
    }
    if let Some(value) = overrides.ffprobe_path {
        settings.ffprobe_path = value;
    }
    set_if_some(&mut settings.input_realtime, overrides.input_realtime);
    set_if_some(&mut settings.poll_interval_ms, overrides.poll_interval_ms);
    set_if_some(
        &mut settings.startup_timeout_seconds,
        overrides.startup_timeout_seconds,
    );
    Ok(())
}

fn set_if_some<T>(target: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *target = value;
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn env_f64(name: &str, field: &str, target: &mut f64) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = parse_f64(&value, name).with_context(|| format!("invalid {field} override"))?;
    }
    Ok(())
}

fn env_usize(name: &str, field: &str, target: &mut usize) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = parse_usize(&value, name).with_context(|| format!("invalid {field} override"))?;
    }
    Ok(())
}

fn env_u64_env(name: &str, field: &str, target: &mut u64) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = value
            .trim()
            .parse::<u64>()
            .with_context(|| format!("{name} must be an integer, got {value:?}"))?;
        if *target == 0 {
            bail!("{field} must be at least 1");
        }
    }
    Ok(())
}

fn env_bool(name: &str, field: &str, target: &mut bool) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => bail!("{field} must be a boolean, got {value:?}"),
        };
    }
    Ok(())
}

fn env_path(name: &str, target: &mut std::path::PathBuf) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = std::path::PathBuf::from(value.trim());
    }
    Ok(())
}

fn env_optional_path(name: &str, target: &mut Option<std::path::PathBuf>) -> Result<()> {
    if let Some(value) = non_empty_env(name) {
        *target = Some(std::path::PathBuf::from(value.trim()));
    }
    Ok(())
}
