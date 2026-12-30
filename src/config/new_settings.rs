//! Optional M2 TOML settings plus environment/CLI override handling.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::compat::{
    normalize_public_url, parse_bool, parse_f64, parse_time_zone, parse_update_times, parse_usize,
};
use super::{Settings, TranscodeMode, UpdateMode};

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub config_dir: Option<std::path::PathBuf>,
    pub output_dir: Option<std::path::PathBuf>,
    pub candidates_file: Option<std::path::PathBuf>,
    pub runtime_dir: Option<std::path::PathBuf>,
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
    segment_seconds: Option<f64>,
    holdback_seconds: Option<f64>,
    startup_min_segments: Option<usize>,
    playlist_window_seconds: Option<f64>,
    idle_seconds: Option<f64>,
    max_active_producers: Option<usize>,
    max_streams: Option<usize>,
    switch_cooldown_seconds: Option<f64>,
    max_auto_switches: Option<usize>,
    auto_switch_window_seconds: Option<f64>,
    segment_retention_seconds: Option<f64>,
    transcode_mode: Option<String>,
    qsv_hw_decode: Option<bool>,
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
    }
    Ok(())
}

pub(super) fn apply_env(settings: &mut Settings) -> Result<()> {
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
