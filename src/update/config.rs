//! M3 configuration loaded from the legacy INI files plus update CLI flags.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

use crate::config::read_legacy_settings;
use crate::domain::source::SourceOrigin;
use crate::identity::AmbiguousLegacyPolicy;

const DEFAULT_PUBLIC_URL: &str = "http://home.lan:28000";

/// Speed-test mode selected by `--mode` or `speed_test_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SpeedTestMode {
    Full,
    Quick,
    Manual,
}

impl SpeedTestMode {
    /// Parses a legacy INI or CLI value.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "quick" => Ok(Self::Quick),
            "manual" => Ok(Self::Manual),
            other => bail!("unsupported speed test mode {other:?}; expected full, quick or manual"),
        }
    }
}

impl fmt::Display for SpeedTestMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Full => "full",
            Self::Quick => "quick",
            Self::Manual => "manual",
        })
    }
}

impl FromStr for SpeedTestMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

/// IPv4/IPv6 classification for a source URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IpFamily {
    Ipv4,
    Ipv6,
}

impl IpFamily {
    /// Returns the JSON/log string for this family.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        }
    }

    /// Classifies a URL host as IPv6 when it contains an IPv6 literal.
    pub fn from_url(url: &str) -> Self {
        if let Ok(parsed) = reqwest::Url::parse(url) {
            if parsed.host_str().is_some_and(|host| host.contains(':')) {
                return Self::Ipv6;
            }
        }
        Self::Ipv4
    }
}

impl fmt::Display for IpFamily {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Global protocol filter from `ipv_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpTypeFilter {
    All,
    Ipv4,
    Ipv6,
}

impl IpTypeFilter {
    /// Returns whether a candidate family is permitted by the filter.
    pub fn allows(self, family: IpFamily) -> bool {
        match self {
            Self::All => true,
            Self::Ipv4 => family == IpFamily::Ipv4,
            Self::Ipv6 => family == IpFamily::Ipv6,
        }
    }
}

/// Pixel resolution used for filtering and sorting.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Resolution {
    pub width: u64,
    pub height: u64,
}

impl Resolution {
    /// Parses `WIDTHxHEIGHT`.
    pub fn parse(value: &str) -> Result<Self> {
        let normalized = value.trim().replace(['X', '*'], "x");
        let (width, height) = normalized
            .split_once('x')
            .with_context(|| format!("resolution must be WIDTHxHEIGHT, got {value:?}"))?;
        let width = width
            .trim()
            .parse::<u64>()
            .with_context(|| format!("invalid resolution width in {value:?}"))?;
        let height = height
            .trim()
            .parse::<u64>()
            .with_context(|| format!("invalid resolution height in {value:?}"))?;
        if width == 0 || height == 0 {
            bail!("resolution dimensions must be positive, got {value:?}");
        }
        Ok(Self { width, height })
    }

    /// Returns width × height, using a wider integer to avoid overflow.
    pub fn pixels(self) -> u128 {
        u128::from(self.width) * u128::from(self.height)
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}x{}", self.width, self.height)
    }
}

/// Candidate sorting dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Speed,
    Delay,
    Resolution,
}

/// Explicit CLI overrides for one update run.
#[derive(Debug, Clone, Default)]
pub struct UpdateCliOverrides {
    pub mode: Option<SpeedTestMode>,
    pub concurrency: Option<usize>,
    pub channels: Option<String>,
    pub dry_run: bool,
    pub public_url: Option<String>,
}

/// Fully resolved M3 update settings.
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub config_dir: PathBuf,
    pub output_dir: PathBuf,
    pub public_url: String,
    pub time_zone: chrono_tz::Tz,
    pub source_file: PathBuf,
    pub local_file: PathBuf,
    pub subscribe_file: PathBuf,
    pub alias_file: PathBuf,
    pub whitelist_file: PathBuf,
    pub blacklist_file: PathBuf,
    pub open_local: bool,
    pub open_subscribe: bool,
    pub open_unmatch_category: bool,
    pub open_empty_category: bool,
    pub open_update_time: bool,
    pub update_time_position: String,
    pub open_url_info: bool,
    pub open_m3u_result: bool,
    pub output_urls_limit: usize,
    pub mode: SpeedTestMode,
    pub concurrency: usize,
    pub channel_glob: Option<String>,
    pub dry_run: bool,
    pub speed_test_target: usize,
    pub speed_test_timeout: f64,
    pub open_filter_resolution: bool,
    pub open_filter_speed: bool,
    pub open_filter_ad: bool,
    pub open_supply: bool,
    pub min_resolution: Resolution,
    pub max_resolution: Resolution,
    pub min_speed: f64,
    pub resolution_speed_map: BTreeMap<Resolution, f64>,
    pub sort_by: Vec<SortKey>,
    pub ipv6_support: bool,
    pub ipv_type: IpTypeFilter,
    pub ipv_type_prefer: Vec<IpFamily>,
    pub origin_type_prefer: Vec<SourceOrigin>,
    pub open_epg: bool,
    pub open_subscribe_epg: bool,
    pub epg_file: PathBuf,
    pub logo_url: String,
    pub logo_type: String,
    pub logo_dir: PathBuf,
    pub open_subscribe_logo: bool,
    pub logo_legacy_external: bool,
    pub epg_max_compressed_bytes: u64,
    pub epg_max_decompressed_bytes: u64,
    pub epg_max_programmes: usize,
    pub epg_max_sources: usize,
    pub epg_retry_attempts: usize,
    pub epg_retry_delay_ms: u64,
    pub open_rtmp: bool,
    pub open_headers: bool,
    pub user_agent: String,
    pub request_timeout: f64,
    pub ffprobe_path: PathBuf,
    /// Keep legacy `/hls/<legacy_id>.m3u8` URLs in `hls.txt`/`hls.m3u` when
    /// the legacy id is globally unique. When `false`, one canonical
    /// `/hls/<channel_id>.m3u8` line per channel is emitted.
    pub legacy_hls_listing: bool,
    /// Resolution policy for ambiguous legacy identifiers.
    pub ambiguous_legacy_policy: AmbiguousLegacyPolicy,
    /// Optional runtime directory override. The restricted candidate secret
    /// store lives here (`candidate-secrets.v1.json`); when unset the sibling
    /// `<output_dir>/../runtime` directory is used.
    pub runtime_dir: Option<PathBuf>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        let mut resolution_speed_map = BTreeMap::new();
        resolution_speed_map.insert(
            Resolution {
                width: 1280,
                height: 720,
            },
            0.6,
        );
        resolution_speed_map.insert(
            Resolution {
                width: 1920,
                height: 1080,
            },
            0.9,
        );
        resolution_speed_map.insert(
            Resolution {
                width: 3840,
                height: 2160,
            },
            1.5,
        );
        Self {
            config_dir: PathBuf::from("config"),
            output_dir: PathBuf::from("output"),
            public_url: DEFAULT_PUBLIC_URL.to_string(),
            time_zone: chrono_tz::Asia::Shanghai,
            source_file: PathBuf::from("config/user_demo.txt"),
            local_file: PathBuf::from("config/local.txt"),
            subscribe_file: PathBuf::from("config/user_subscribe.txt"),
            alias_file: PathBuf::from("config/alias.txt"),
            whitelist_file: PathBuf::from("config/whitelist.txt"),
            blacklist_file: PathBuf::from("config/blacklist.txt"),
            open_local: true,
            open_subscribe: true,
            open_unmatch_category: false,
            open_empty_category: false,
            open_update_time: false,
            update_time_position: "top".to_string(),
            open_url_info: false,
            open_m3u_result: true,
            output_urls_limit: 5,
            mode: SpeedTestMode::Full,
            concurrency: 16,
            channel_glob: None,
            dry_run: false,
            speed_test_target: 0,
            speed_test_timeout: 10.0,
            open_filter_resolution: true,
            open_filter_speed: true,
            open_filter_ad: true,
            open_supply: false,
            min_resolution: Resolution {
                width: 1280,
                height: 720,
            },
            max_resolution: Resolution {
                width: 3840,
                height: 2160,
            },
            min_speed: 0.7,
            resolution_speed_map,
            sort_by: vec![SortKey::Speed, SortKey::Delay],
            ipv6_support: false,
            ipv_type: IpTypeFilter::All,
            ipv_type_prefer: Vec::new(),
            origin_type_prefer: Vec::new(),
            open_epg: true,
            open_subscribe_epg: false,
            epg_file: PathBuf::from("config/epg.txt"),
            logo_url: String::new(),
            logo_type: "png".to_string(),
            logo_dir: PathBuf::from("config/logo"),
            open_subscribe_logo: false,
            logo_legacy_external: false,
            epg_max_compressed_bytes: crate::epg::DEFAULT_MAX_COMPRESSED_BYTES,
            epg_max_decompressed_bytes: crate::epg::DEFAULT_MAX_DECOMPRESSED_BYTES,
            epg_max_programmes: crate::epg::DEFAULT_MAX_PROGRAMMES,
            epg_max_sources: 16,
            epg_retry_attempts: 2,
            epg_retry_delay_ms: 500,
            open_rtmp: true,
            open_headers: true,
            user_agent: String::new(),
            request_timeout: 10.0,
            ffprobe_path: PathBuf::from("ffprobe"),
            legacy_hls_listing: true,
            ambiguous_legacy_policy: AmbiguousLegacyPolicy::First,
            runtime_dir: None,
        }
    }
}

impl UpdateConfig {
    /// Returns the runtime directory that hosts the restricted secret store.
    ///
    /// Explicit `IPTV_RS_RUNTIME_DIR`/`runtime_dir` wins; otherwise the
    /// sibling `<output_dir>/../runtime` directory is used so the update and
    /// relay processes share it in the production `/output` + `/runtime`
    /// mount layout.
    pub fn effective_runtime_dir(&self) -> PathBuf {
        if let Some(dir) = &self.runtime_dir {
            return dir.clone();
        }
        match self.output_dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("runtime"),
            Some(_) => PathBuf::from("runtime"),
            None => self.output_dir.join("runtime"),
        }
    }

    /// Loads `config.ini` then `user_config.ini`, applies environment overrides,
    /// and finally applies explicit CLI overrides.
    pub fn load(
        config_dir: &Path,
        output_dir: &Path,
        overrides: UpdateCliOverrides,
    ) -> Result<Self> {
        if !config_dir.is_dir() {
            bail!(
                "config directory does not exist or is not a directory: {}",
                config_dir.display()
            );
        }
        let mut values = read_legacy_settings(&config_dir.join("config.ini"))?;
        for (key, value) in read_legacy_settings(&config_dir.join("user_config.ini"))? {
            values.insert(key, value);
        }

        let mut config = Self::from_values(config_dir, output_dir, &values)?;
        if let Ok(runtime) = std::env::var("IPTV_RS_RUNTIME_DIR") {
            let runtime = runtime.trim();
            if !runtime.is_empty() {
                config.runtime_dir = Some(PathBuf::from(runtime));
            }
        }
        config.apply_env()?;
        config.apply_overrides(overrides)?;
        config.validate()?;
        Ok(config)
    }

    fn from_values(
        config_dir: &Path,
        output_dir: &Path,
        values: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut config = Self {
            config_dir: config_dir.to_path_buf(),
            output_dir: output_dir.to_path_buf(),
            public_url: DEFAULT_PUBLIC_URL.to_string(),
            ..Self::default()
        };

        if let Some(value) = value(values, "public_url") {
            config.public_url = normalize_url(&value);
        }
        if let Some(value) = value(values, "time_zone") {
            config.time_zone = value
                .parse::<chrono_tz::Tz>()
                .with_context(|| format!("time_zone must be an IANA time zone, got {value:?}"))?;
        }
        let configured_source =
            value(values, "source_file").unwrap_or_else(|| "config/demo.txt".to_string());
        config.source_file = resolve_config_path(config_dir, &configured_source, true);
        let configured_local =
            value(values, "local_file").unwrap_or_else(|| "config/local.txt".to_string());
        config.local_file = resolve_config_path(config_dir, &configured_local, true);
        let configured_epg =
            value(values, "epg_file").unwrap_or_else(|| "config/epg.txt".to_string());
        config.epg_file = resolve_config_path(config_dir, &configured_epg, true);
        config.alias_file = preferred_config_file(config_dir, "alias.txt");
        config.whitelist_file = preferred_config_file(config_dir, "whitelist.txt");
        config.blacklist_file = preferred_config_file(config_dir, "blacklist.txt");
        config.subscribe_file = if config_dir.join("user_subscribe.txt").is_file() {
            config_dir.join("user_subscribe.txt")
        } else {
            config_dir.join("subscribe.txt")
        };

        config.open_local = bool_value(values, "open_local", config.open_local)?;
        config.open_subscribe = bool_value(values, "open_subscribe", config.open_subscribe)?;
        config.open_unmatch_category = bool_value(
            values,
            "open_unmatch_category",
            config.open_unmatch_category,
        )?;
        config.open_empty_category =
            bool_value(values, "open_empty_category", config.open_empty_category)?;
        config.open_update_time = bool_value(values, "open_update_time", config.open_update_time)?;
        config.update_time_position = value(values, "update_time_position")
            .unwrap_or_else(|| config.update_time_position.clone())
            .to_ascii_lowercase();
        config.open_url_info = bool_value(values, "open_url_info", config.open_url_info)?;
        config.open_m3u_result = bool_value(values, "open_m3u_result", config.open_m3u_result)?;

        if let Some(limit) = value(values, "output_urls_limit")
            .or_else(|| value(values, "urls_limit"))
            .and_then(|value| value.trim().parse::<usize>().ok())
        {
            config.output_urls_limit = limit.max(1);
        }

        let open_speed_test = bool_value(values, "open_speed_test", true)?;
        config.mode = match value(values, "speed_test_mode") {
            Some(value) => SpeedTestMode::parse(&value)?,
            None if open_speed_test => SpeedTestMode::Full,
            None => SpeedTestMode::Manual,
        };

        let speed_limit = value(values, "speed_test_limit")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        config.concurrency = if speed_limit > 0 { speed_limit } else { 16 };

        config.speed_test_target = value(values, "quick_test_target")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|target| *target > 0)
            .or_else(|| {
                value(values, "speed_test_target")
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .filter(|target| *target > 0)
            })
            .unwrap_or(0);
        config.speed_test_timeout =
            f64_value(values, "speed_test_timeout", config.speed_test_timeout)?;

        config.open_filter_resolution = bool_value(
            values,
            "open_filter_resolution",
            config.open_filter_resolution,
        )?;
        config.open_filter_speed =
            bool_value(values, "open_filter_speed", config.open_filter_speed)?;
        config.open_filter_ad = bool_value(values, "open_filter_ad", config.open_filter_ad)?;
        config.open_supply = bool_value(values, "open_supply", config.open_supply)?;

        if let Some(value) = value(values, "min_resolution") {
            config.min_resolution = Resolution::parse(&value)?;
        }
        if let Some(value) = value(values, "max_resolution") {
            config.max_resolution = Resolution::parse(&value)?;
        }
        config.min_speed = f64_value(values, "min_speed", config.min_speed)?;
        if let Some(value) = value(values, "resolution_speed_map") {
            config.resolution_speed_map = parse_resolution_speed_map(&value)?;
        }
        if let Some(value) = value(values, "sort_by") {
            config.sort_by = parse_sort_keys(&value);
        }

        config.ipv6_support = bool_value(values, "ipv6_support", config.ipv6_support)?;
        config.ipv_type = parse_ip_type(value(values, "ipv_type").as_deref().unwrap_or("all"))?;
        let ip_prefer = value(values, "ipv_type_prefer").unwrap_or_default();
        config.ipv_type_prefer = parse_ip_prefer(&ip_prefer, config.ipv6_support, config.ipv_type)?;
        config.origin_type_prefer = value(values, "origin_type_prefer")
            .map(|value| parse_origin_prefer(&value))
            .unwrap_or_default();

        config.open_epg = bool_value(values, "open_epg", config.open_epg)?;
        config.open_subscribe_epg =
            bool_value(values, "open_subscribe_epg", config.open_subscribe_epg)?;
        config.logo_url = value(values, "logo_url").unwrap_or_default();
        config.logo_type = value(values, "logo_type").unwrap_or_else(|| "png".to_string());
        config.logo_dir = match value(values, "logo_dir") {
            Some(path) => resolve_config_path(config_dir, &path, false),
            None => config_dir.join("logo"),
        };
        config.open_subscribe_logo =
            bool_value(values, "open_subscribe_logo", config.open_subscribe_logo)?;
        config.logo_legacy_external =
            bool_value(values, "logo_legacy_external", config.logo_legacy_external)?;
        config.epg_max_compressed_bytes = u64_value(
            values,
            "epg_max_compressed_bytes",
            config.epg_max_compressed_bytes,
        )?;
        config.epg_max_decompressed_bytes = u64_value(
            values,
            "epg_max_decompressed_bytes",
            config.epg_max_decompressed_bytes,
        )?;
        config.epg_max_programmes = u64_value(
            values,
            "epg_max_programmes",
            config.epg_max_programmes as u64,
        )?
        .try_into()
        .context("epg_max_programmes is too large")?;
        config.epg_max_sources =
            u64_value(values, "epg_max_sources", config.epg_max_sources as u64)?
                .try_into()
                .context("epg_max_sources is too large")?;
        config.epg_retry_attempts = u64_value(
            values,
            "epg_retry_attempts",
            config.epg_retry_attempts as u64,
        )?
        .try_into()
        .context("epg_retry_attempts is too large")?;
        config.epg_retry_delay_ms =
            u64_value(values, "epg_retry_delay_ms", config.epg_retry_delay_ms)?;
        config.open_rtmp = bool_value(values, "open_rtmp", config.open_rtmp)?;
        config.open_headers = bool_value(values, "open_headers", config.open_headers)?;
        config.legacy_hls_listing =
            bool_value(values, "legacy_hls_listing", config.legacy_hls_listing)?;
        if let Some(value) = value(values, "ambiguous_legacy_policy") {
            config.ambiguous_legacy_policy =
                AmbiguousLegacyPolicy::parse(&value).with_context(|| {
                    format!("ambiguous_legacy_policy must be first or reject, got {value:?}")
                })?;
        }
        config.user_agent = value(values, "user_agent").unwrap_or_default();
        config.request_timeout = f64_value(values, "request_timeout", config.request_timeout)?;
        if let Some(path) = std::env::var_os("IPTV_RS_FFPROBE_PATH") {
            if !path.is_empty() {
                config.ffprobe_path = PathBuf::from(path);
            }
        }
        Ok(config)
    }

    fn apply_env(&mut self) -> Result<()> {
        if let Ok(value) = std::env::var("PUBLIC_URL") {
            if !value.trim().is_empty() {
                self.public_url = normalize_url(&value);
            }
        }
        if let Ok(value) = std::env::var("IPTV_RS_TIME_ZONE") {
            if !value.trim().is_empty() {
                self.time_zone = value.trim().parse::<chrono_tz::Tz>().with_context(|| {
                    format!("IPTV_RS_TIME_ZONE is not an IANA time zone: {value:?}")
                })?;
            }
        }
        if let Ok(value) = std::env::var("IPTV_RS_UPDATE_MODE") {
            if !value.trim().is_empty() {
                self.mode = SpeedTestMode::parse(&value)?;
            }
        }
        if let Ok(value) = std::env::var("IPTV_RS_UPDATE_CONCURRENCY") {
            if !value.trim().is_empty() {
                let concurrency = value
                    .trim()
                    .parse::<usize>()
                    .with_context(|| format!("concurrency must be an integer, got {value:?}"))?;
                if concurrency == 0 {
                    bail!("concurrency must be at least 1");
                }
                self.concurrency = concurrency;
            }
        }
        if let Ok(value) = std::env::var("IPTV_RS_OPEN_SUBSCRIBE_EPG") {
            self.open_subscribe_epg = parse_env_bool("IPTV_RS_OPEN_SUBSCRIBE_EPG", &value)?;
        }
        if let Ok(value) = std::env::var("IPTV_RS_LOGO_DIR") {
            if !value.trim().is_empty() {
                self.logo_dir = PathBuf::from(value.trim());
            }
        }
        if let Ok(value) = std::env::var("IPTV_RS_LOGO_LEGACY_EXTERNAL") {
            self.logo_legacy_external = parse_env_bool("IPTV_RS_LOGO_LEGACY_EXTERNAL", &value)?;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_MAX_COMPRESSED_BYTES") {
            self.epg_max_compressed_bytes =
                parse_env_u64("IPTV_RS_EPG_MAX_COMPRESSED_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_MAX_DECOMPRESSED_BYTES") {
            self.epg_max_decompressed_bytes =
                parse_env_u64("IPTV_RS_EPG_MAX_DECOMPRESSED_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_MAX_PROGRAMMES") {
            self.epg_max_programmes = parse_env_u64("IPTV_RS_EPG_MAX_PROGRAMMES", &value)? as usize;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_MAX_SOURCES") {
            self.epg_max_sources = parse_env_u64("IPTV_RS_EPG_MAX_SOURCES", &value)? as usize;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_RETRY_ATTEMPTS") {
            self.epg_retry_attempts = parse_env_u64("IPTV_RS_EPG_RETRY_ATTEMPTS", &value)? as usize;
        }
        if let Ok(value) = std::env::var("IPTV_RS_EPG_RETRY_DELAY_MS") {
            self.epg_retry_delay_ms = parse_env_u64("IPTV_RS_EPG_RETRY_DELAY_MS", &value)?;
        }
        Ok(())
    }

    fn apply_overrides(&mut self, overrides: UpdateCliOverrides) -> Result<()> {
        if let Some(mode) = overrides.mode {
            self.mode = mode;
        }
        if let Some(concurrency) = overrides.concurrency {
            if concurrency == 0 {
                bail!("concurrency must be at least 1");
            }
            self.concurrency = concurrency;
        }
        if let Some(channels) = overrides.channels {
            let channels = channels.trim();
            self.channel_glob = (!channels.is_empty()).then_some(channels.to_string());
        }
        self.dry_run = overrides.dry_run;
        if let Some(public_url) = overrides.public_url {
            let normalized = normalize_url(&public_url);
            if !normalized.is_empty() {
                self.public_url = normalized;
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if self.concurrency == 0 {
            bail!("concurrency must be at least 1");
        }
        if self.output_urls_limit == 0 {
            bail!("output_urls_limit must be at least 1");
        }
        if !self.speed_test_timeout.is_finite() || self.speed_test_timeout <= 0.0 {
            bail!("speed_test_timeout must be a positive finite number");
        }
        if !self.request_timeout.is_finite() || self.request_timeout <= 0.0 {
            bail!("request_timeout must be a positive finite number");
        }
        if !self.min_speed.is_finite() || self.min_speed < 0.0 {
            bail!("min_speed must be a non-negative finite number");
        }
        if self.min_resolution.pixels() > self.max_resolution.pixels() {
            bail!(
                "min_resolution {} must not exceed max_resolution {}",
                self.min_resolution,
                self.max_resolution
            );
        }
        if self.public_url.is_empty() {
            bail!("public_url must not be empty");
        }
        if self.epg_max_compressed_bytes == 0 {
            bail!("epg_max_compressed_bytes must be at least 1");
        }
        if self.epg_max_decompressed_bytes == 0 {
            bail!("epg_max_decompressed_bytes must be at least 1");
        }
        if self.epg_max_programmes == 0 {
            bail!("epg_max_programmes must be at least 1");
        }
        if self.epg_max_sources == 0 {
            bail!("epg_max_sources must be at least 1");
        }
        Ok(())
    }

    /// Returns the effective speed threshold for one candidate resolution.
    pub fn required_speed(&self, resolution: Option<Resolution>) -> f64 {
        resolution
            .and_then(|resolution| self.resolution_speed_map.get(&resolution).copied())
            .unwrap_or(self.min_speed)
    }

    /// Returns the default target for `quick` mode.
    pub fn quick_target(&self) -> usize {
        if self.speed_test_target > 0 {
            self.speed_test_target
        } else {
            self.output_urls_limit
        }
    }
}

fn value(values: &HashMap<String, String>, key: &str) -> Option<String> {
    values
        .get(key)
        .map(|value| clean_value(value))
        .filter(|value| !value.is_empty())
}

fn clean_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let first = trimmed.as_bytes()[0] as char;
        let last = trimmed.as_bytes()[trimmed.len() - 1] as char;
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return trimmed[1..trimmed.len() - 1].trim().to_string();
        }
    }
    trimmed.to_string()
}

fn normalize_url(value: &str) -> String {
    clean_value(value).trim_end_matches('/').to_string()
}

fn bool_value(values: &HashMap<String, String>, key: &str, default: bool) -> Result<bool> {
    let Some(value) = value(values, key) else {
        return Ok(default);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => bail!("{key} must be a boolean, got {value:?}"),
    }
}

fn f64_value(values: &HashMap<String, String>, key: &str, default: f64) -> Result<f64> {
    value(values, key).map_or(Ok(default), |value| {
        value
            .trim()
            .parse::<f64>()
            .with_context(|| format!("{key} must be a number, got {value:?}"))
    })
}

fn u64_value(values: &HashMap<String, String>, key: &str, default: u64) -> Result<u64> {
    value(values, key).map_or(Ok(default), |value| {
        value
            .trim()
            .parse::<u64>()
            .with_context(|| format!("{key} must be a non-negative integer, got {value:?}"))
    })
}

fn parse_env_bool(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => bail!("{name} must be a boolean, got {value:?}"),
    }
}

fn parse_env_u64(name: &str, value: &str) -> Result<u64> {
    value
        .trim()
        .parse::<u64>()
        .with_context(|| format!("{name} must be a non-negative integer, got {value:?}"))
}

fn parse_resolution_speed_map(value: &str) -> Result<BTreeMap<Resolution, f64>> {
    let mut map = BTreeMap::new();
    for entry in value.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (resolution, speed) = entry.split_once(':').with_context(|| {
            format!("resolution_speed_map entry must be WxH:speed, got {entry:?}")
        })?;
        let resolution = Resolution::parse(resolution)?;
        let speed = speed
            .trim()
            .parse::<f64>()
            .with_context(|| format!("invalid minimum speed in {entry:?}"))?;
        if !speed.is_finite() || speed < 0.0 {
            bail!("resolution speed must be non-negative and finite, got {entry:?}");
        }
        map.insert(resolution, speed);
    }
    Ok(map)
}

fn parse_sort_keys(value: &str) -> Vec<SortKey> {
    let mut keys = Vec::new();
    for entry in value.split(',') {
        let key = match entry.trim().to_ascii_lowercase().as_str() {
            "speed" => Some(SortKey::Speed),
            "delay" => Some(SortKey::Delay),
            "resolution" => Some(SortKey::Resolution),
            _ => None,
        };
        if let Some(key) = key {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    if keys.is_empty() {
        keys.push(SortKey::Speed);
        keys.push(SortKey::Delay);
    }
    keys
}

fn parse_ip_type(value: &str) -> Result<IpTypeFilter> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "all" | "全部" => Ok(IpTypeFilter::All),
        "ipv4" | "v4" => Ok(IpTypeFilter::Ipv4),
        "ipv6" | "v6" => Ok(IpTypeFilter::Ipv6),
        other => bail!("ipv_type must be all/ipv4/ipv6, got {other:?}"),
    }
}

fn parse_ip_prefer(
    value: &str,
    ipv6_support: bool,
    ipv_type: IpTypeFilter,
) -> Result<Vec<IpFamily>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(Vec::new());
    }
    if value.eq_ignore_ascii_case("auto") {
        let mut families = Vec::new();
        if ipv6_support && ipv_type != IpTypeFilter::Ipv4 {
            families.push(IpFamily::Ipv6);
        }
        if ipv_type != IpTypeFilter::Ipv6 {
            families.push(IpFamily::Ipv4);
        }
        return Ok(families);
    }
    let mut families = Vec::new();
    for token in value.split(',') {
        match token.trim().to_ascii_lowercase().as_str() {
            "" | "all" | "全部" => return Ok(Vec::new()),
            "ipv4" | "v4" => push_unique(&mut families, IpFamily::Ipv4),
            "ipv6" | "v6" => push_unique(&mut families, IpFamily::Ipv6),
            _ => {}
        }
    }
    Ok(families)
}

fn push_unique(families: &mut Vec<IpFamily>, family: IpFamily) {
    if !families.contains(&family) {
        families.push(family);
    }
}

fn parse_origin_prefer(value: &str) -> Vec<SourceOrigin> {
    let mut origins = Vec::new();
    for token in value.split(',') {
        let origin = match token.trim().to_ascii_lowercase().as_str() {
            "local" => Some(SourceOrigin::Local),
            "subscribe" => Some(SourceOrigin::Subscribe),
            "whitelist" => Some(SourceOrigin::Whitelist),
            "hls" => Some(SourceOrigin::Hls),
            "candidates" => Some(SourceOrigin::Candidates),
            _ => None,
        };
        if let Some(origin) = origin {
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    origins
}

fn preferred_config_file(config_dir: &Path, filename: &str) -> PathBuf {
    let user_file = config_dir.join(format!("user_{filename}"));
    if user_file.is_file() {
        user_file
    } else {
        config_dir.join(filename)
    }
}

fn resolve_config_path(config_dir: &Path, configured: &str, prefer_user: bool) -> PathBuf {
    let configured = clean_value(configured);
    let raw = Path::new(&configured);
    if raw.is_absolute() {
        return raw.to_path_buf();
    }
    let relative = configured
        .strip_prefix("config/")
        .or_else(|| configured.strip_prefix("config\\"))
        .unwrap_or(&configured);
    let direct = config_dir.join(relative);
    if prefer_user {
        if let (Some(parent), Some(name)) = (direct.parent(), direct.file_name()) {
            let name = name.to_string_lossy();
            if !name.starts_with("user_") {
                let user_candidate = parent.join(format!("user_{name}"));
                if user_candidate.is_file() {
                    return user_candidate;
                }
            } else if !direct.is_file() {
                let fallback = parent.join(name.trim_start_matches("user_"));
                if fallback.is_file() {
                    return fallback;
                }
            }
        }
    }
    direct
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{IpFamily, IpTypeFilter, SortKey, SpeedTestMode, UpdateCliOverrides, UpdateConfig};

    #[test]
    fn loads_config_user_config_and_cli_overrides() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\npublic_url = http://config.lan:28000/\n\
             source_file = config/demo.txt\nopen_filter_speed = True\n\
             speed_test_mode = quick\nspeed_test_limit = 4\n\
             urls_limit = 3\nresolution_speed_map = 1280x720:0.5,1920x1080:0.8\n\
             sort_by = delay,speed\nipv6_support = True\nipv_type_prefer = auto\n",
        )
        .expect("config fixture must be written");
        fs::write(
            directory.path().join("user_config.ini"),
            "[Settings]\nmin_speed = 0.9\noutput_urls_limit = 2\n",
        )
        .expect("user config fixture must be written");

        let config = UpdateConfig::load(
            directory.path(),
            &directory.path().join("out"),
            UpdateCliOverrides {
                mode: Some(SpeedTestMode::Manual),
                concurrency: Some(2),
                channels: Some("CCTV-*".to_string()),
                dry_run: true,
                public_url: Some("http://cli.lan:28001/".to_string()),
            },
        )
        .expect("M3 config must load");

        assert_eq!(config.public_url, "http://cli.lan:28001");
        assert_eq!(config.mode, SpeedTestMode::Manual);
        assert_eq!(config.concurrency, 2);
        assert_eq!(config.output_urls_limit, 2);
        assert_eq!(config.sort_by, vec![SortKey::Delay, SortKey::Speed]);
        assert_eq!(config.ipv_type_prefer, vec![IpFamily::Ipv6, IpFamily::Ipv4]);
        assert_eq!(config.ipv_type, IpTypeFilter::All);
        assert!(config.dry_run);
        assert_eq!(config.channel_glob.as_deref(), Some("CCTV-*"));
    }

    #[test]
    fn loads_m4_epg_limits_logo_and_time_zone_configuration() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\n\
             open_epg = True\nopen_subscribe_epg = True\n\
             epg_max_compressed_bytes = 1024\n\
             epg_max_decompressed_bytes = 2048\n\
             epg_max_programmes = 12\nepg_max_sources = 3\n\
             epg_retry_attempts = 1\nepg_retry_delay_ms = 0\n\
             logo_dir = config/my-logos\nlogo_type = svg\n\
             open_subscribe_logo = True\nlogo_legacy_external = True\n\
             time_zone = UTC\n",
        )
        .expect("config fixture");

        let config = UpdateConfig::load(
            directory.path(),
            &directory.path().join("out"),
            UpdateCliOverrides::default(),
        )
        .expect("M4 update config");
        assert!(config.open_epg);
        assert!(config.open_subscribe_epg);
        assert_eq!(config.epg_max_compressed_bytes, 1024);
        assert_eq!(config.epg_max_decompressed_bytes, 2048);
        assert_eq!(config.epg_max_programmes, 12);
        assert_eq!(config.epg_max_sources, 3);
        assert_eq!(config.epg_retry_attempts, 1);
        assert_eq!(config.epg_retry_delay_ms, 0);
        assert_eq!(config.logo_dir, directory.path().join("my-logos"));
        assert_eq!(config.logo_type, "svg");
        assert!(config.open_subscribe_logo);
        assert!(config.logo_legacy_external);
        assert_eq!(config.time_zone, chrono_tz::UTC);
    }

    #[test]
    fn rejects_bad_epg_limit_values() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nepg_max_programmes = not-a-number\n",
        )
        .expect("config fixture");
        let error = UpdateConfig::load(
            directory.path(),
            &directory.path().join("out"),
            UpdateCliOverrides::default(),
        )
        .expect_err("bad EPG limit");
        assert!(format!("{error:#}").contains("epg_max_programmes"));
    }

    #[test]
    fn defaults_match_m3_baseline() {
        let config = UpdateConfig::default();
        assert_eq!(config.public_url, "http://home.lan:28000");
        assert_eq!(config.output_urls_limit, 5);
        assert_eq!(config.sort_by, vec![SortKey::Speed, SortKey::Delay]);
        assert_eq!(config.quick_target(), 5);
        assert_eq!(config.required_speed(None), 0.7);
        assert_eq!(config.concurrency, 16);
    }

    #[test]
    fn speed_test_limit_zero_defaults_to_sixteen_and_explicit_limit_wins() {
        let directory = tempdir().expect("temp dir must be created");
        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nspeed_test_limit = 0\n",
        )
        .expect("config fixture");
        let config = UpdateConfig::load(
            directory.path(),
            &directory.path().join("out"),
            UpdateCliOverrides::default(),
        )
        .expect("auto concurrency config");
        assert_eq!(config.concurrency, 16);

        fs::write(
            directory.path().join("config.ini"),
            "[Settings]\nspeed_test_limit = 24\n",
        )
        .expect("explicit limit fixture");
        let config = UpdateConfig::load(
            directory.path(),
            &directory.path().join("out"),
            UpdateCliOverrides::default(),
        )
        .expect("explicit concurrency config");
        assert_eq!(config.concurrency, 24);
    }
}
