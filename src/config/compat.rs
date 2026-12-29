//! Read-only compatibility with the legacy Python INI files.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::NaiveTime;
use chrono_tz::Tz;

use anyhow::{Context, Result, bail};

use super::{Settings, TranscodeMode, UpdateMode};

pub(super) fn apply_ini(settings: &mut Settings, path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read legacy config {}", path.display()))?;
    let values = parse_settings_section(&text)
        .with_context(|| format!("invalid legacy config {}", path.display()))?;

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
