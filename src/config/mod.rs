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

pub use new_settings::CliOverrides;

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

/// Complete runtime settings for the M2 relay.
#[derive(Debug, Clone)]
pub struct Settings {
    pub listen: SocketAddr,
    pub output_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub candidates_file: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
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
    pub ffmpeg_path: PathBuf,
    pub ffprobe_path: PathBuf,
    pub input_realtime: bool,
    pub poll_interval_ms: u64,
    pub startup_timeout_seconds: f64,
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
            public_url: None,
            segment_seconds: 3.0,
            holdback_seconds: 6.0,
            startup_min_segments: 4,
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
            segment_retention_seconds: 10.0,
            transcode_mode: TranscodeMode::Auto,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            ffprobe_path: PathBuf::from("ffprobe"),
            input_realtime: true,
            poll_interval_ms: 100,
            startup_timeout_seconds: 30.0,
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
        Ok(())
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

    use super::{CliOverrides, Settings, TranscodeMode};

    #[test]
    fn loads_toml_ini_env_and_cli_in_precedence_order() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("iptv-rs.toml"),
            "[hls]\nholdback_seconds = 4.0\nsegment_seconds = 2.0\n\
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
    fn defaults_match_m2_design() {
        let settings = Settings::default();
        assert!((settings.segment_seconds - 3.0).abs() < f64::EPSILON);
        assert!((settings.holdback_seconds - 6.0).abs() < f64::EPSILON);
        assert_eq!(settings.startup_min_segments, 4);
        assert!((settings.playlist_window_seconds - 60.0).abs() < f64::EPSILON);
        assert!((settings.idle_seconds - 60.0).abs() < f64::EPSILON);
        assert_eq!(settings.max_streams, 20);
        assert!((settings.switch_cooldown_seconds - 30.0).abs() < f64::EPSILON);
        assert_eq!(settings.max_auto_switches, 3);
        assert!((settings.first_segment_timeout_seconds - 8.0).abs() < f64::EPSILON);
        assert!((settings.stall_timeout_seconds - 6.0).abs() < f64::EPSILON);
        assert!((settings.warmup_seconds - 10.0).abs() < f64::EPSILON);
    }
}
