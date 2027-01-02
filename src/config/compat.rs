//! Read-only compatibility with the legacy Python INI files.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::NaiveTime;
use chrono_tz::Tz;

use anyhow::{Context, Result, bail};

use super::{HlsProfile, Settings, TranscodeMode, UpdateMode};

pub(super) fn apply_ini(settings: &mut Settings, path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read legacy config {}", path.display()))?;
    let values = parse_settings_section(&text)
        .with_context(|| format!("invalid legacy config {}", path.display()))?;

    if let Some(value) = values.get("hls_profile") {
        settings.hls_profile = HlsProfile::parse(value)?;
        if settings.hls_profile == HlsProfile::Compat {
            settings.apply_compat_profile();
        } else {
            settings.apply_tv_fast_profile();
        }
    }

    if let Some(value) = values.get("rtmp_idle_timeout") {
        settings.idle_seconds = parse_f64(value, "rtmp_idle_timeout")?;
    }
    if let Some(value) = values.get("rtmp_max_streams") {
        settings.max_streams = parse_usize(value, "rtmp_max_streams")?;
    }
    if let Some(value) = values.get("rtmp_transcode_mode") {
        settings.transcode_mode = TranscodeMode::parse(value)?;
    }
    if let Some(value) = values.get("public_url").filter(|value| !value.is_empty()) {
        settings.public_url = Some(normalize_public_url(value));
    }
    if let Some(value) = values.get("open_update") {
        settings.open_update = parse_bool(value, "open_update")?;
    }
    if let Some(value) = values.get("update_startup") {
        settings.update_startup = parse_bool(value, "update_startup")?;
    }
    if let Some(value) = values.get("update_mode") {
        settings.update_mode = UpdateMode::parse(value)?;
    }
    if let Some(value) = values.get("update_interval") {
        let value = value.trim();
        settings.update_interval_hours = if value.is_empty() {
            0.0
        } else {
            parse_f64(value, "update_interval")
                .with_context(|| "update_interval must be a number of hours")?
        };
    }
    if let Some(value) = values.get("update_times") {
        settings.update_times = parse_update_times(value)?;
    }
    if let Some(value) = values
        .get("time_zone")
        .filter(|value| !value.trim().is_empty())
    {
        settings.time_zone = parse_time_zone(value)?;
    }
    if let Some(value) = values
        .get("logo_dir")
        .filter(|value| !value.trim().is_empty())
    {
        settings.logo_dir = Some(resolve_path(settings, value));
    }
    if let Some(value) = values
        .get("logo_type")
        .filter(|value| !value.trim().is_empty())
    {
        settings.logo_type = value.trim().trim_start_matches('.').to_string();
    }
    if let Some(value) = values.get("logo_legacy_external") {
        settings.logo_legacy_external = parse_bool(value, "logo_legacy_external")?;
    }
    // Optional Gate A keys; legacy INI files without them keep the loaded
    // profile defaults, preserving existing behavior.
    if let Some(value) = values.get("segment_seconds") {
        settings.segment_seconds = parse_f64(value, "segment_seconds")?;
    }
    if let Some(value) = values.get("holdback_seconds") {
        settings.holdback_seconds = parse_f64(value, "holdback_seconds")?;
    }
    if let Some(value) = values.get("startup_min_segments") {
        settings.startup_min_segments = parse_usize(value, "startup_min_segments")?;
    }
    if let Some(value) = values.get("startup_holdback_seconds") {
        settings.startup_holdback_seconds = parse_f64(value, "startup_holdback_seconds")?;
    }
    if let Some(value) = values.get("startup_min_publishable_segments") {
        settings.startup_min_publishable_segments =
            parse_usize(value, "startup_min_publishable_segments")?;
    }
    if let Some(value) = values.get("failed_session_retention_seconds") {
        settings.failed_session_retention_seconds =
            parse_f64(value, "failed_session_retention_seconds")?;
    }
    if let Some(value) = values.get("normalize_height") {
        settings.normalize_height = parse_usize(value, "normalize_height")? as u32;
    }
    if let Some(value) = values.get("normalize_fps") {
        settings.normalize_fps = value.trim().to_string();
    }
    if let Some(value) = values.get("copy_min_verified_candidates") {
        settings.copy_min_verified_candidates = parse_usize(value, "copy_min_verified_candidates")?;
    }
    if let Some(value) = values.get("copy_max_segment_seconds") {
        settings.copy_max_segment_seconds = parse_f64(value, "copy_max_segment_seconds")?;
    }
    if let Some(value) = values.get("copy_validate_first_segment") {
        settings.copy_validate_first_segment = parse_bool(value, "copy_validate_first_segment")?;
    }
    if let Some(value) = values.get("discontinuity_on_session_start") {
        settings.discontinuity_on_session_start =
            parse_bool(value, "discontinuity_on_session_start")?;
    }
    if let Some(value) = values.get("persist_sequence_state") {
        settings.persist_sequence_state = parse_bool(value, "persist_sequence_state")?;
    }
    if let Some(value) = values.get("sequence_reservation_block") {
        settings.sequence_reservation_block = value
            .trim()
            .parse::<u64>()
            .with_context(|| "sequence_reservation_block must be an integer")?;
    }
    if let Some(value) = values.get("reconnect_grace_min_seconds") {
        settings.reconnect_grace_min_seconds = parse_f64(value, "reconnect_grace_min_seconds")?;
    }
    if let Some(value) = values.get("reconnect_grace_max_seconds") {
        settings.reconnect_grace_max_seconds = parse_f64(value, "reconnect_grace_max_seconds")?;
    }
    if let Some(value) = values.get("source_recovery_deadline_seconds") {
        settings.source_recovery_deadline_seconds =
            parse_f64(value, "source_recovery_deadline_seconds")?;
    }
    if let Some(value) = values.get("same_source_retries") {
        settings.same_source_retries = parse_usize(value, "same_source_retries")?;
    }
    if let Some(value) = values.get("failed_idle_retry_initial_seconds") {
        settings.failed_idle_retry_initial_seconds =
            parse_f64(value, "failed_idle_retry_initial_seconds")?;
    }
    if let Some(value) = values.get("failed_idle_retry_max_seconds") {
        settings.failed_idle_retry_max_seconds = parse_f64(value, "failed_idle_retry_max_seconds")?;
    }
    if let Some(value) = values.get("playlist_wait_seconds") {
        settings.playlist_wait_seconds = parse_f64(value, "playlist_wait_seconds")?;
    }
    if let Some(value) = values.get("segment_cache_control") {
        settings.segment_cache_control = value.trim().to_string();
    }
    if let Some(value) = values.get("playlist_cache_control") {
        settings.playlist_cache_control = value.trim().to_string();
    }
    if let Some(value) = values.get("capacity_returns_503") {
        settings.capacity_returns_503 = parse_bool(value, "capacity_returns_503")?;
    }
    if let Some(value) = values
        .get("ambiguous_legacy_policy")
        .filter(|value| !value.trim().is_empty())
    {
        settings.ambiguous_legacy_policy = value.trim().parse().map_err(anyhow::Error::msg)?;
    }
    if let Some(value) = values
        .get("secret_store_path")
        .filter(|value| !value.trim().is_empty())
    {
        settings.secret_store_path = Some(resolve_path(settings, value));
    }
    Ok(())
}

pub(super) fn parse_settings_section(text: &str) -> Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    let mut in_settings = false;
    let mut saw_settings = false;

    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_settings = section.eq_ignore_ascii_case("Settings");
            saw_settings |= in_settings;
            continue;
        }
        if !in_settings {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            bail!("line {} is not a key=value pair", index + 1);
        };
        values.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
    }

    if !saw_settings {
        bail!("the [Settings] section is required");
    }
    Ok(values)
}

pub(super) fn parse_f64(value: &str, name: &str) -> Result<f64> {
    value
        .trim()
        .parse::<f64>()
        .with_context(|| format!("{name} must be a number, got {value:?}"))
}

pub(super) fn parse_usize(value: &str, name: &str) -> Result<usize> {
    value
        .trim()
        .parse::<usize>()
        .with_context(|| format!("{name} must be a non-negative integer, got {value:?}"))
}

pub(super) fn parse_bool(value: &str, name: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => bail!("{name} must be a boolean, got {other:?}"),
    }
}

pub(super) fn parse_update_times(value: &str) -> Result<Vec<NaiveTime>> {
    let mut times = Vec::new();
    for token in value
        .split(|character: char| character == ',' || character == ';' || character.is_whitespace())
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        let (hour, minute) = token
            .split_once(':')
            .with_context(|| format!("update_times entries must be HH:MM, got {token:?}"))?;
        let hour = hour
            .trim()
            .parse::<u32>()
            .with_context(|| format!("invalid hour in update_times entry {token:?}"))?;
        let minute = minute
            .trim()
            .parse::<u32>()
            .with_context(|| format!("invalid minute in update_times entry {token:?}"))?;
        if hour > 23 || minute > 59 {
            bail!("update_times entry {token:?} is outside 00:00..23:59");
        }
        times.push(
            NaiveTime::from_hms_opt(hour, minute, 0)
                .with_context(|| format!("invalid update_times entry {token:?}"))?,
        );
    }
    times.sort();
    times.dedup();
    Ok(times)
}

pub(super) fn parse_time_zone(value: &str) -> Result<Tz> {
    value
        .trim()
        .parse::<Tz>()
        .with_context(|| format!("time_zone must be an IANA time zone, got {value:?}"))
}

fn resolve_path(settings: &Settings, value: &str) -> PathBuf {
    let trim = value
        .trim()
        .trim_matches(|character| character == '"' || character == '\'');
    let path = PathBuf::from(trim);
    if path.is_absolute() {
        return path;
    }
    let relative = trim
        .strip_prefix("config/")
        .or_else(|| trim.strip_prefix("config\\"))
        .unwrap_or(trim);
    settings
        .config_dir
        .as_ref()
        .map_or_else(|| PathBuf::from(relative), |dir| dir.join(relative))
}

pub(super) fn normalize_public_url(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}
