//! Read-only compatibility with the legacy Python INI files.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::{Settings, TranscodeMode};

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

pub(super) fn normalize_public_url(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}
