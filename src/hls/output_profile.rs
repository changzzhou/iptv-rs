//! Session output fingerprints, normalize presets and copy-group eligibility.
//!
//! The relay pins one logical output fingerprint per visible playback session:
//! either a fixed H.264/AAC-LC normalize fingerprint or a verified copy
//! fingerprint shared by at least two compatible copy candidates.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::{Settings, TranscodeMode};
use crate::domain::source::{CandidateSource, SourceMetadata};

/// Exact rational frame rate (for example `25/1` or `30000/1001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RationalFps {
    pub num: u32,
    pub den: u32,
}

impl RationalFps {
    /// Builds a reduced rational frame rate.
    pub fn new(num: u32, den: u32) -> Self {
        let den = den.max(1);
        let divisor = gcd(num.max(1), den);
        Self {
            num: (num.max(1) / divisor).max(1),
            den: den / divisor,
        }
    }

    /// Parses `25`, `29.97`, `30000/1001` and similar spellings.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if let Some((num, den)) = value.split_once('/') {
            let num = num.trim().parse::<u32>().ok()?;
            let den = den.trim().parse::<u32>().ok()?;
            if num == 0 || den == 0 {
                return None;
            }
            return Some(Self::new(num, den));
        }
        let fps = value.parse::<f64>().ok()?;
        if !fps.is_finite() || fps <= 0.0 {
            return None;
        }
        if (fps - 29.97).abs() < 0.02 {
            return Some(Self::new(30_000, 1001));
        }
        if (fps - 23.976).abs() < 0.02 {
            return Some(Self::new(24_000, 1001));
        }
        let rounded = fps.round();
        if (fps - rounded).abs() < 0.01 {
            return Some(Self::new(rounded as u32, 1));
        }
        Some(Self::new((fps * 1000.0).round() as u32, 1000))
    }

    /// Returns the frame rate as floating point.
    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den.max(1) as f64
    }

    /// True when two frame rates describe the same rate within tolerance.
    pub fn approx_eq(self, other: Self) -> bool {
        (self.as_f64() - other.as_f64()).abs() <= 0.01
    }

    /// Returns the ffmpeg argument spelling (`25` or `30000/1001`).
    pub fn ffmpeg_arg(self) -> String {
        if self.den == 1 {
            self.num.to_string()
        } else {
            format!("{}/{}", self.num, self.den)
        }
    }

    /// Number of frames in a segment of `seconds` (rounded, at least 1).
    pub fn gop(self, seconds: f64) -> u32 {
        (seconds * self.as_f64()).round().max(1.0) as u32
    }
}

impl fmt::Display for RationalFps {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.num, self.den)
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a.max(1)
}

/// Complete logical output fingerprint pinned for one playback session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFingerprint {
    pub video_codec: String,
    pub video_profile: String,
    pub video_level: String,
    pub width: u32,
    pub height: u32,
    pub fps: RationalFps,
    pub pix_fmt: String,
    pub b_frames: bool,
    pub audio_codec: String,
    pub audio_profile: String,
    pub audio_sample_rate: u32,
    pub audio_channels: u8,
    pub audio_bitrate_kbps: u32,
    pub video_bitrate_kbps: u32,
    pub video_maxrate_kbps: u32,
    pub video_bufsize_kbps: u32,
}

impl OutputFingerprint {
    /// Builds the fixed normalize fingerprint for the configured output tier.
    ///
    /// Default tier is 1280x720 @ 25fps Main@3.1 with 3200k/4000k/8000k.
    /// Explicit 1080p override is 1920x1080 Main@4.0 with 5000k/6000k/12000k.
    pub fn normalize(settings: &Settings, candidates: &[CandidateSource]) -> Self {
        let fps = resolve_target_fps(&settings.normalize_fps, candidates);
        if settings.normalize_height >= 1080 {
            Self {
                video_codec: "h264".to_string(),
                video_profile: "main".to_string(),
                video_level: "4.0".to_string(),
                width: 1920,
                height: 1080,
                fps,
                pix_fmt: "yuv420p".to_string(),
                b_frames: false,
                audio_codec: "aac".to_string(),
                audio_profile: "aac_low".to_string(),
                audio_sample_rate: settings.target_audio_rate,
                audio_channels: settings.target_audio_channels,
                audio_bitrate_kbps: settings.target_audio_bitrate_kbps,
                video_bitrate_kbps: 5000,
                video_maxrate_kbps: 6000,
                video_bufsize_kbps: 12000,
            }
        } else {
            Self {
                video_codec: "h264".to_string(),
                video_profile: "main".to_string(),
                video_level: "3.1".to_string(),
                width: 1280,
                height: 720,
                fps,
                pix_fmt: "yuv420p".to_string(),
                b_frames: false,
                audio_codec: "aac".to_string(),
                audio_profile: "aac_low".to_string(),
                audio_sample_rate: settings.target_audio_rate,
                audio_channels: settings.target_audio_channels,
                audio_bitrate_kbps: settings.target_audio_bitrate_kbps,
                video_bitrate_kbps: 3200,
                video_maxrate_kbps: 4000,
                video_bufsize_kbps: 8000,
            }
        }
    }

    /// Logical equality used for QSV->CPU fallback: the encoder is not part of
    /// the fingerprint, so any fallback that keeps these fields identical is
    /// allowed to continue the same session after revalidation.
    pub fn logical_eq(&self, other: &Self) -> bool {
        self == other
    }

    /// Returns the video profile/level pair in `Main@3.1` style.
    pub fn profile_level_label(&self) -> String {
        format!("{}@{}", self.video_profile, self.video_level)
    }

    /// Returns the ffmpeg `-level` argument (`3.1` / `4.0`).
    pub fn ffmpeg_level(&self) -> &str {
        &self.video_level
    }
}

/// Resolves the target normalize frame rate: `25`, `30000/1001`, or `auto`.
pub fn resolve_target_fps(setting: &str, candidates: &[CandidateSource]) -> RationalFps {
    match setting.trim().to_ascii_lowercase().as_str() {
        "30000/1001" | "29.97" | "ntsc" => RationalFps::new(30_000, 1001),
        "auto" => {
            let source_fps = candidates
                .iter()
                .filter_map(|candidate| candidate.metadata.fps)
                .find(|fps| fps.is_finite() && *fps > 0.0);
            match source_fps {
                Some(fps) if (fps - 29.97).abs() < 0.05 || (fps - 30.0).abs() < 0.01 => {
                    RationalFps::new(30_000, 1001)
                }
                _ => RationalFps::new(25, 1),
            }
        }
        _ => RationalFps::new(25, 1),
    }
}

/// Prefilter fingerprint derived from candidate metadata.
///
/// `SourceMetadata` (CandidateRecord/CandidateSource) may carry optional
/// profile/level/pix_fmt/bit depth/B-frames/GOP/bitrates filled by `update`
/// from ffprobe or the HLS manifest. Fields that are unknown stay `None`; the
/// runtime TS validation fills them in from the first actually verified
/// segment. Metadata that is too incomplete to qualify causes the session to
/// fall back to normalize conservatively (`from_source_metadata` returns
/// `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyFingerprint {
    pub video_codec: String,
    pub video_profile: Option<String>,
    pub video_level: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<RationalFps>,
    pub pix_fmt: Option<String>,
    pub bit_depth: Option<u8>,
    pub b_frames: Option<bool>,
    /// Closed GOP / keyframe interval in frames (informational for copy).
    pub gop_frames: Option<u32>,
    pub audio_codec: Option<String>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u8>,
    /// Audio bitrate in kbps (informational: copy always re-encodes audio).
    pub audio_bitrate_kbps: Option<u32>,
    /// Video bitrate in kbps (informational for copy compatibility).
    pub video_bitrate_kbps: Option<u32>,
}

impl CopyFingerprint {
    /// Extracts a metadata prefilter fingerprint. Only H.264 candidates with
    /// complete resolution/fps metadata qualify.
    pub fn from_source_metadata(metadata: &SourceMetadata) -> Option<Self> {
        if !metadata.has_complete_video_info() {
            return None;
        }
        let codec = metadata.canonical_video_codec()?;
        if codec != "h264" {
            return None;
        }
        // Copy eligibility is conservative: 8-bit 4:2:0 only. Anything else
        // (or unknown pixel format mismatch) falls back to normalize.
        if metadata.bit_depth.is_some_and(|depth| depth != 8) {
            return None;
        }
        if let Some(pix_fmt) = metadata.pix_fmt.as_deref() {
            let lower = pix_fmt.to_ascii_lowercase();
            if !lower.starts_with("yuv420p") || lower.contains("10") || lower.contains("12") {
                return None;
            }
        }
        let (parsed_profile, parsed_level) = metadata
            .video_codec
            .as_deref()
            .and_then(parse_avc1_profile_level)
            .map_or((None, None), |(profile, level)| {
                (Some(profile), Some(level))
            });
        let video_profile = metadata.video_profile.clone().or(parsed_profile);
        let video_level = metadata.video_level.clone().or(parsed_level);
        let audio_codec = metadata.audio_codec.as_deref().map(canonical_audio_codec);
        let fps = metadata.fps.and_then(|fps| {
            if (fps - 29.97).abs() < 0.02 {
                Some(RationalFps::new(30_000, 1001))
            } else {
                RationalFps::parse(&format!("{fps}"))
            }
        });
        Some(Self {
            video_codec: "h264".to_string(),
            video_profile,
            video_level,
            width: metadata.width,
            height: metadata.height,
            fps,
            pix_fmt: metadata.pix_fmt.clone(),
            bit_depth: metadata.bit_depth,
            b_frames: metadata.b_frames,
            gop_frames: metadata.gop_frames,
            audio_codec,
            audio_sample_rate: metadata.audio_sample_rate,
            audio_channels: metadata.audio_channels,
            audio_bitrate_kbps: metadata.audio_bitrate_kbps,
            video_bitrate_kbps: metadata.video_bitrate_kbps,
        })
    }

    /// True when two metadata prefilters describe the same copy group. Fields
    /// that are unknown on either side do not conflict during prefiltering;
    /// the runtime validation is the final authority.
    pub fn compatible_with(&self, other: &Self) -> bool {
        if self.video_codec != other.video_codec {
            return false;
        }
        fn conflict<T: PartialEq>(left: &Option<T>, right: &Option<T>) -> bool {
            matches!((left, right), (Some(a), Some(b)) if a != b)
        }
        !(conflict(&self.video_profile, &other.video_profile)
            || conflict(&self.video_level, &other.video_level)
            || conflict(&self.width, &other.width)
            || conflict(&self.height, &other.height)
            || conflict(&self.pix_fmt, &other.pix_fmt)
            || conflict(&self.bit_depth, &other.bit_depth)
            || conflict(&self.b_frames, &other.b_frames)
            || conflict(&self.audio_codec, &other.audio_codec)
            || conflict(&self.audio_sample_rate, &other.audio_sample_rate)
            || conflict(&self.audio_channels, &other.audio_channels))
            && match (self.fps, other.fps) {
                (Some(a), Some(b)) => a.approx_eq(b),
                _ => true,
            }
    }
}

/// Parses `avc1.PPCCLL` / `avc3.PPCCLL` into profile and level labels.
pub fn parse_avc1_profile_level(codec: &str) -> Option<(String, String)> {
    let lower = codec.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("avc1.")
        .or_else(|| lower.strip_prefix("avc3."))?;
    if rest.len() < 6 {
        return None;
    }
    let profile_idc = u8::from_str_radix(&rest[0..2], 16).ok()?;
    let level_idc = u8::from_str_radix(&rest[4..6], 16).ok()?;
    Some((profile_name(profile_idc).to_string(), level_name(level_idc)))
}

/// Canonical audio codec label from metadata spellings.
pub fn canonical_audio_codec(codec: &str) -> String {
    let lower = codec.trim().to_ascii_lowercase();
    if lower == "aac"
        || lower == "aac_low"
        || lower == "aac-lc"
        || lower.starts_with("mp4a.40.2")
        || lower.starts_with("mp4a.40")
    {
        if lower.starts_with("mp4a.40") && !lower.starts_with("mp4a.40.2") && lower != "mp4a.40" {
            return "aac_other".to_string();
        }
        return "aac_low".to_string();
    }
    lower
}

/// Maps an H.264 profile_idc to the canonical lower-case profile label.
pub fn profile_name(profile_idc: u8) -> &'static str {
    match profile_idc {
        66 => "baseline",
        77 => "main",
        88 => "extended",
        100 => "high",
        110 => "high10",
        122 => "high422",
        244 => "high444",
        _ => "unknown",
    }
}

/// Maps an H.264 level_idc (for example 31) to `3.1`.
pub fn level_name(level_idc: u8) -> String {
    if level_idc == 9 {
        return "1b".to_string();
    }
    format!("{}.{}", level_idc / 10, level_idc % 10)
}

/// Parses an H.264 level label (`3.1`, `4.0`, `31`) into level_idc.
pub fn level_idc_from_name(value: &str) -> Option<u8> {
    let cleaned = value
        .trim()
        .trim_start_matches("level_")
        .trim_start_matches('L');
    if let Some((major, minor)) = cleaned.split_once('.') {
        let major = major.parse::<u8>().ok()?;
        let minor = minor.parse::<u8>().ok()?;
        return Some(major * 10 + minor);
    }
    if cleaned.eq_ignore_ascii_case("1b") {
        return Some(9);
    }
    cleaned.parse::<u8>().ok()
}

/// Copy-group resolution result for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyGroup {
    pub candidate_indices: Vec<usize>,
    pub fingerprint: CopyFingerprint,
}

/// Returns the first uniform copy group when at least `min_candidates`
/// candidates pass the metadata prefilter.
pub fn resolve_copy_group(
    candidates: &[CandidateSource],
    min_candidates: usize,
) -> Option<CopyGroup> {
    let fingerprints: Vec<Option<CopyFingerprint>> = candidates
        .iter()
        .map(|candidate| CopyFingerprint::from_source_metadata(&candidate.metadata))
        .collect();
    let mut best: Option<CopyGroup> = None;
    for (anchor_index, anchor) in fingerprints.iter().enumerate() {
        let Some(anchor) = anchor else {
            continue;
        };
        let group: Vec<usize> = fingerprints
            .iter()
            .enumerate()
            .filter_map(|(index, fingerprint)| {
                fingerprint
                    .as_ref()
                    .filter(|fingerprint| anchor.compatible_with(fingerprint))
                    .map(|_| index)
            })
            .collect();
        if group.len() >= min_candidates.max(1)
            && best
                .as_ref()
                .is_none_or(|current| group.len() > current.candidate_indices.len())
        {
            let mut group_set = group;
            group_set.sort_unstable();
            let _ = anchor_index;
            best = Some(CopyGroup {
                candidate_indices: group_set,
                fingerprint: anchor.clone(),
            });
        }
    }
    best
}

/// Resolves the session-level video strategy.
///
/// * `Copy` is an explicit operator override (single-candidate copy is marked
///   as a no-failover override).
/// * `Normalize` always normalizes.
/// * `Auto` only copies when a uniform copy group of at least `min_candidates`
///   candidates exists; otherwise the whole session normalizes.
pub fn resolve_session_strategy(
    mode: TranscodeMode,
    candidates: &[CandidateSource],
    min_candidates: usize,
) -> VideoStrategy {
    match mode {
        TranscodeMode::Copy => VideoStrategy::Copy,
        TranscodeMode::Normalize => VideoStrategy::Normalize,
        TranscodeMode::Auto => {
            if resolve_copy_group(candidates, min_candidates).is_some() {
                VideoStrategy::Copy
            } else {
                VideoStrategy::Normalize
            }
        }
    }
}

/// Video handling strategy for one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoStrategy {
    /// Stream-copy the video and normalize audio to AAC-LC.
    Copy,
    /// Decode and re-encode video to the fixed H.264/AAC output.
    Normalize,
}

impl VideoStrategy {
    /// Returns the profile name used by logs and runtime snapshots.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Normalize => "normalize",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        CopyFingerprint, RationalFps, VideoStrategy, level_idc_from_name, parse_avc1_profile_level,
        resolve_copy_group, resolve_session_strategy,
    };
    use crate::config::{Settings, TranscodeMode};
    use crate::domain::source::{CandidateSource, SourceMetadata, SourceOrigin};

    fn candidate(id: &str, metadata: SourceMetadata) -> CandidateSource {
        CandidateSource {
            id: id.to_string(),
            url: format!("http://example.com/{id}.m3u8"),
            headers: BTreeMap::new(),
            origin: SourceOrigin::Hls,
            metadata,
        }
    }

    fn h264(width: u32, height: u32, fps: f64) -> SourceMetadata {
        SourceMetadata {
            video_codec: Some("avc1.64001f".to_string()),
            audio_codec: Some("mp4a.40.2".to_string()),
            width: Some(width),
            height: Some(height),
            fps: Some(fps),
            ..SourceMetadata::default()
        }
    }

    #[test]
    fn normalize_defaults_to_720p_main31_and_1080_override() {
        let settings = Settings::default();
        let fp = super::OutputFingerprint::normalize(&settings, &[]);
        assert_eq!((fp.width, fp.height), (1280, 720));
        assert_eq!(fp.video_profile, "main");
        assert_eq!(fp.video_level, "3.1");
        assert_eq!(fp.fps, RationalFps::new(25, 1));
        assert_eq!(fp.pix_fmt, "yuv420p");
        assert_eq!(
            (
                fp.video_bitrate_kbps,
                fp.video_maxrate_kbps,
                fp.video_bufsize_kbps
            ),
            (3200, 4000, 8000)
        );
        assert_eq!((fp.audio_sample_rate, fp.audio_channels), (48_000, 2));
        assert_eq!(fp.audio_bitrate_kbps, 128);

        let explicit = Settings {
            normalize_height: 1080,
            normalize_fps: "30000/1001".to_string(),
            ..Settings::default()
        };
        let fp = super::OutputFingerprint::normalize(&explicit, &[]);
        assert_eq!((fp.width, fp.height), (1920, 1080));
        assert_eq!(fp.video_profile, "main");
        assert_eq!(fp.video_level, "4.0");
        assert_eq!(fp.fps, RationalFps::new(30_000, 1001));
        assert_eq!(
            (
                fp.video_bitrate_kbps,
                fp.video_maxrate_kbps,
                fp.video_bufsize_kbps
            ),
            (5000, 6000, 12000)
        );
    }

    #[test]
    fn avc1_profile_and_level_parsing() {
        assert_eq!(
            parse_avc1_profile_level("avc1.64001f"),
            Some(("high".to_string(), "3.1".to_string()))
        );
        assert_eq!(
            parse_avc1_profile_level("avc1.4d4028"),
            Some(("main".to_string(), "4.0".to_string()))
        );
        assert_eq!(level_idc_from_name("3.1"), Some(31));
        assert_eq!(level_idc_from_name("4.0"), Some(40));
    }

    #[test]
    fn auto_copy_requires_two_uniform_candidates() {
        let uniform = vec![
            candidate("a", h264(1920, 1080, 25.0)),
            candidate("b", h264(1920, 1080, 25.0)),
        ];
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Auto, &uniform, 2),
            VideoStrategy::Copy
        );
        assert!(resolve_copy_group(&uniform, 2).is_some());

        let single = vec![candidate("a", h264(1920, 1080, 25.0))];
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Auto, &single, 2),
            VideoStrategy::Normalize
        );

        let mut mixed = uniform.clone();
        mixed[1].metadata = h264(1280, 720, 25.0);
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Auto, &mixed, 2),
            VideoStrategy::Normalize
        );

        let mut hevc = uniform;
        hevc[1].metadata.video_codec = Some("hevc".to_string());
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Auto, &hevc, 2),
            VideoStrategy::Normalize
        );
    }

    #[test]
    fn explicit_copy_works_without_metadata_and_normalize_always_wins() {
        let missing = vec![candidate("a", SourceMetadata::default())];
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Copy, &missing, 2),
            VideoStrategy::Copy
        );
        let uniform = vec![
            candidate("a", h264(1280, 720, 25.0)),
            candidate("b", h264(1280, 720, 25.0)),
        ];
        assert_eq!(
            resolve_session_strategy(TranscodeMode::Normalize, &uniform, 2),
            VideoStrategy::Normalize
        );
    }

    #[test]
    fn copy_fingerprints_reject_conflicting_known_fields_only() {
        let a = CopyFingerprint::from_source_metadata(&h264(1280, 720, 25.0)).unwrap();
        let b = CopyFingerprint::from_source_metadata(&h264(1280, 720, 25.0)).unwrap();
        assert!(a.compatible_with(&b));
        let mut conflict = b.clone();
        conflict.width = Some(1920);
        assert!(!a.compatible_with(&conflict));
        let mut unknown = b;
        unknown.fps = None;
        unknown.width = None;
        assert!(a.compatible_with(&unknown));
    }

    #[test]
    fn logical_fingerprint_equality_ignores_encoder_but_not_output() {
        let settings = Settings::default();
        let a = super::OutputFingerprint::normalize(&settings, &[]);
        let b = a.clone();
        assert!(a.logical_eq(&b));
        let mut c = a.clone();
        c.video_bitrate_kbps = 3500;
        assert!(!a.logical_eq(&c));
    }
}
