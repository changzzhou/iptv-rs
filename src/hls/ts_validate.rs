//! Lightweight MPEG-TS / H.264 / AAC validator and ffprobe deep-check helpers.
//!
//! The lightweight validator runs on every segment before it can be published.
//! It verifies TS packet alignment/sync/continuity, PAT/PMT, H.264 SPS/PPS and
//! first-frame IDR, AAC-LC ADTS audio, PTS duration and PTS monotonicity.
//! Deep ffprobe/decode checks are reserved for the first segment of a producer
//! and switch boundaries.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::hls::error::ErrorClass;
use crate::hls::output_profile::{
    CopyFingerprint, OutputFingerprint, RationalFps, level_name, profile_name,
};

/// MPEG-TS packet size in bytes.
pub const TS_PACKET_SIZE: usize = 188;

/// Parsed H.264 SPS fields used by the copy/normalize gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub profile: String,
    pub level: String,
    pub width: u32,
    pub height: u32,
    pub fps: Option<RationalFps>,
    pub chroma_format_idc: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub max_num_reorder_frames: Option<u32>,
}

/// Parsed ADTS AAC audio header summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdtsInfo {
    pub profile: u8,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_count: u32,
}

/// Summary returned by the lightweight TS validator.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TsReport {
    pub packet_count: usize,
    pub pat_pid: Option<u16>,
    pub pmt_pid: Option<u16>,
    pub video_pid: Option<u16>,
    pub video_stream_type: Option<u8>,
    pub audio_pid: Option<u16>,
    pub audio_stream_type: Option<u8>,
    pub has_pat: bool,
    pub has_pmt: bool,
    pub has_sps: bool,
    pub has_pps: bool,
    pub first_video_is_idr: bool,
    pub has_idr: bool,
    /// SPS was present before the first VCL slice (first IDR when valid).
    pub sps_before_first_idr: bool,
    /// PPS was present before the first VCL slice (first IDR when valid).
    pub pps_before_first_idr: bool,
    pub sps: Option<SpsInfo>,
    pub audio: Option<AdtsInfo>,
    pub pts_start: Option<f64>,
    pub pts_end: Option<f64>,
    pub duration_seconds: Option<f64>,
    pub pts_monotonic: bool,
    pub continuity_errors: u32,
}

impl TsReport {
    /// Converts the measured TS stream into a copy fingerprint.
    pub fn copy_fingerprint(&self) -> CopyFingerprint {
        CopyFingerprint {
            video_codec: "h264".to_string(),
            video_profile: self.sps.as_ref().map(|sps| sps.profile.clone()),
            video_level: self.sps.as_ref().map(|sps| sps.level.clone()),
            width: self.sps.as_ref().map(|sps| sps.width),
            height: self.sps.as_ref().map(|sps| sps.height),
            fps: self.sps.as_ref().and_then(|sps| sps.fps),
            pix_fmt: self.sps.as_ref().map(|sps| sps_pix_fmt(sps).to_string()),
            bit_depth: self.sps.as_ref().map(|sps| sps.bit_depth_luma),
            b_frames: self
                .sps
                .as_ref()
                .and_then(|sps| sps.max_num_reorder_frames)
                .map(|reorder| reorder > 0),
            gop_frames: None,
            audio_codec: self.audio.as_ref().map(|audio| {
                if audio.profile == 1 {
                    "aac_low".to_string()
                } else {
                    "aac_other".to_string()
                }
            }),
            audio_sample_rate: self.audio.as_ref().map(|audio| audio.sample_rate),
            audio_channels: self.audio.as_ref().map(|audio| audio.channels),
            audio_bitrate_kbps: None,
            video_bitrate_kbps: None,
        }
    }
}

/// Returns the pixel format label derived from an SPS.
pub fn sps_pix_fmt(sps: &SpsInfo) -> &'static str {
    if sps.chroma_format_idc == 1 && sps.bit_depth_luma == 8 && sps.bit_depth_chroma == 8 {
        "yuv420p"
    } else if sps.chroma_format_idc == 1 {
        "yuv420p10le"
    } else {
        "unknown"
    }
}

/// Validation failure with a structured class and machine-readable reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsError {
    pub class: ErrorClass,
    pub reason: &'static str,
    pub detail: String,
}

impl TsError {
    fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::InvalidTs,
            reason,
            detail: detail.into(),
        }
    }

    fn unsupported(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::UnsupportedCodec,
            reason,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for TsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.reason, self.detail)
    }
}

/// Requirements applied to one segment before publication.
#[derive(Debug, Clone, Default)]
pub struct TsRequirements {
    pub require_h264: bool,
    pub require_sps_pps: bool,
    pub require_first_frame_idr: bool,
    pub require_audio_aac_lc: bool,
    pub min_duration_seconds: Option<f64>,
    pub max_duration_seconds: Option<f64>,
    pub expected_video_profile: Option<String>,
    pub expected_video_level: Option<String>,
    pub expected_width: Option<u32>,
    pub expected_height: Option<u32>,
    pub expected_fps: Option<RationalFps>,
    pub expected_pix_fmt: Option<String>,
    pub require_no_b_frames: bool,
    pub expected_audio_codec: Option<String>,
    pub expected_audio_sample_rate: Option<u32>,
    pub expected_audio_channels: Option<u8>,
}

impl TsRequirements {
    /// Requirements for a normalize segment matching the session fingerprint.
    pub fn for_normalize(fingerprint: &OutputFingerprint) -> Self {
        Self {
            require_h264: true,
            require_sps_pps: true,
            require_first_frame_idr: true,
            require_audio_aac_lc: true,
            min_duration_seconds: None,
            max_duration_seconds: None,
            expected_video_profile: Some(fingerprint.video_profile.clone()),
            expected_video_level: Some(fingerprint.video_level.clone()),
            expected_width: Some(fingerprint.width),
            expected_height: Some(fingerprint.height),
            expected_fps: Some(fingerprint.fps),
            expected_pix_fmt: Some(fingerprint.pix_fmt.clone()),
            require_no_b_frames: !fingerprint.b_frames,
            expected_audio_codec: Some(fingerprint.audio_profile.clone()),
            expected_audio_sample_rate: Some(fingerprint.audio_sample_rate),
            expected_audio_channels: Some(fingerprint.audio_channels),
        }
    }

    /// Requirements for a copy segment. Unknown expected fields are skipped;
    /// the session copy fingerprint fills them in once the first segment is
    /// verified.
    pub fn for_copy(expected: Option<&CopyFingerprint>) -> Self {
        let mut requirements = Self {
            require_h264: true,
            require_sps_pps: true,
            require_first_frame_idr: true,
            require_audio_aac_lc: true,
            min_duration_seconds: None,
            max_duration_seconds: None,
            expected_video_profile: None,
            expected_video_level: None,
            expected_width: None,
            expected_height: None,
            expected_fps: None,
            expected_pix_fmt: None,
            require_no_b_frames: false,
            expected_audio_codec: Some("aac_low".to_string()),
            expected_audio_sample_rate: None,
            expected_audio_channels: None,
        };
        if let Some(expected) = expected {
            requirements.expected_video_profile = expected.video_profile.clone();
            requirements.expected_video_level = expected.video_level.clone();
            requirements.expected_width = expected.width;
            requirements.expected_height = expected.height;
            requirements.expected_fps = expected.fps;
            requirements.expected_pix_fmt = expected.pix_fmt.clone();
            if let Some(b_frames) = expected.b_frames {
                requirements.require_no_b_frames = !b_frames;
            }
            if let Some(audio_codec) = &expected.audio_codec {
                requirements.expected_audio_codec = Some(audio_codec.clone());
            }
            requirements.expected_audio_sample_rate = expected.audio_sample_rate;
            requirements.expected_audio_channels = expected.audio_channels;
        }
        requirements
    }
}

/// Validates a complete MPEG-TS segment read from `bytes`.
pub fn validate_ts_bytes(bytes: &[u8], requirements: &TsRequirements) -> Result<TsReport, TsError> {
    if bytes.is_empty() {
        return Err(TsError::new("empty", "segment is empty"));
    }
    if bytes.len() % TS_PACKET_SIZE != 0 {
        return Err(TsError::new(
            "truncated",
            format!(
                "segment is {} bytes, not a multiple of {TS_PACKET_SIZE}",
                bytes.len()
            ),
        ));
    }

    let mut report = TsReport {
        pts_monotonic: true,
        ..TsReport::default()
    };
    let mut last_cc: HashMap<u16, u8> = HashMap::new();
    let mut pat_payload: Vec<u8> = Vec::new();
    let mut pmt_payload: Vec<u8> = Vec::new();
    let mut pmt_pid: Option<u16> = None;
    let mut pat_pid: Option<u16> = None;
    let mut video_pid: Option<u16> = None;
    let mut video_stream_type: Option<u8> = None;
    let mut audio_pid: Option<u16> = None;
    let mut audio_stream_type: Option<u8> = None;
    let mut video_es: Vec<u8> = Vec::new();
    let mut audio_es: Vec<u8> = Vec::new();
    let mut video_pts: Vec<f64> = Vec::new();
    let mut audio_started = false;

    for (index, packet) in bytes.chunks_exact(TS_PACKET_SIZE).enumerate() {
        report.packet_count += 1;
        if packet[0] != 0x47 {
            return Err(TsError::new(
                "sync_lost",
                format!("packet {index} does not start with sync byte 0x47"),
            ));
        }
        let transport_error = packet[1] & 0x80 != 0;
        if transport_error {
            return Err(TsError::new(
                "transport_error",
                format!("packet {index} has transport_error_indicator set"),
            ));
        }
        let pusi = packet[1] & 0x40 != 0;
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        let scrambling = (packet[3] >> 6) & 0x03;
        if scrambling != 0 {
            return Err(TsError::new(
                "scrambled",
                format!("packet {index} on pid {pid} is scrambled"),
            ));
        }
        let adaptation_control = (packet[3] >> 4) & 0x03;
        if adaptation_control == 0 {
            return Err(TsError::new(
                "invalid_adaptation",
                format!("packet {index} has reserved adaptation_field_control"),
            ));
        }
        let continuity_counter = packet[3] & 0x0f;
        let mut payload_start = 4usize;
        let mut discontinuity = false;
        if adaptation_control & 0x02 != 0 {
            if payload_start >= TS_PACKET_SIZE {
                return Err(TsError::new("truncated", "adaptation field missing"));
            }
            let adaptation_len = packet[4] as usize;
            if 5 + adaptation_len > TS_PACKET_SIZE {
                return Err(TsError::new(
                    "truncated",
                    format!(
                        "packet {index} adaptation field length {adaptation_len} overflows packet"
                    ),
                ));
            }
            if adaptation_len >= 1 && packet[5] & 0x80 != 0 {
                discontinuity = true;
            }
            payload_start = 5 + adaptation_len;
        }
        let has_payload = adaptation_control & 0x01 != 0 && payload_start < TS_PACKET_SIZE;
        let payload = if has_payload {
            &packet[payload_start..]
        } else {
            &[][..]
        };

        if has_payload {
            let previous = last_cc.get(&pid).copied();
            if let Some(previous) = previous {
                let expected = (previous + 1) & 0x0f;
                let duplicate = continuity_counter == previous;
                if !discontinuity && continuity_counter != expected && !duplicate {
                    report.continuity_errors += 1;
                }
            }
            last_cc.insert(pid, continuity_counter);
        }

        // PAT on PID 0.
        if pid == 0 && pusi && !payload.is_empty() {
            pat_pid.get_or_insert(pid);
            let pointer = payload[0] as usize;
            if 1 + pointer < payload.len() {
                let section = &payload[1 + pointer..];
                if let Some(parsed_pmt) = parse_pat_section(section) {
                    pmt_pid = Some(parsed_pmt);
                    report.has_pat = true;
                    report.pat_pid = Some(0);
                }
            }
            pat_payload.clear();
        }

        // PMT on the PID announced by the PAT.
        if pmt_pid.is_some_and(|wanted| pid == wanted) && pusi && !payload.is_empty() {
            let pointer = payload[0] as usize;
            if 1 + pointer < payload.len() {
                let section = &payload[1 + pointer..];
                if let Some(streams) = parse_pmt_section(section) {
                    report.has_pmt = true;
                    report.pmt_pid = Some(pid);
                    report.pat_pid = pat_pid.or(Some(0));
                    video_pid = None;
                    video_stream_type = None;
                    audio_pid = None;
                    audio_stream_type = None;
                    for (stream_type, elementary_pid) in streams {
                        match stream_type {
                            0x1b | 0x24 | 0x02 | 0x01 if video_pid.is_none() => {
                                video_pid = Some(elementary_pid);
                                video_stream_type = Some(stream_type);
                            }
                            0x0f | 0x03 | 0x04 | 0x11 if audio_pid.is_none() => {
                                audio_pid = Some(elementary_pid);
                                audio_stream_type = Some(stream_type);
                            }
                            _ => {}
                        }
                    }
                }
            }
            pmt_payload.clear();
        }

        if let Some(video) = video_pid
            && pid == video
            && has_payload
            && !payload.is_empty()
        {
            if pusi {
                let (pts, es) = parse_pes_payload(payload);
                if let Some(pts) = pts {
                    video_pts.push(pts);
                }
                video_es.extend_from_slice(es);
            } else {
                video_es.extend_from_slice(payload);
            }
        }

        if let Some(audio) = audio_pid
            && pid == audio
            && has_payload
            && !payload.is_empty()
        {
            if pusi {
                let (_, es) = parse_pes_payload(payload);
                audio_es.extend_from_slice(es);
                audio_started = true;
            } else if audio_started {
                audio_es.extend_from_slice(payload);
            }
        }
    }

    report.video_pid = video_pid;
    report.video_stream_type = video_stream_type;
    report.audio_pid = audio_pid;
    report.audio_stream_type = audio_stream_type;

    if report.continuity_errors > 0 {
        return Err(TsError::new(
            "continuity_error",
            format!(
                "{} transport stream continuity errors detected",
                report.continuity_errors
            ),
        ));
    }
    if !report.has_pat {
        return Err(TsError::new("pat_missing", "PAT table not found"));
    }
    if !report.has_pmt {
        return Err(TsError::new("pmt_missing", "PMT table not found"));
    }
    let Some(video_pid) = video_pid else {
        return Err(TsError::new(
            "video_missing",
            "no video elementary stream in PMT",
        ));
    };
    let _ = video_pid;
    if video_es.is_empty() {
        return Err(TsError::new(
            "video_missing",
            "video elementary stream has no payload",
        ));
    }

    let h264 = parse_h264_annexb(&video_es);
    report.has_sps = h264.has_sps;
    report.has_pps = h264.has_pps;
    report.first_video_is_idr = h264.first_vcl_is_idr;
    report.has_idr = h264.has_idr;
    report.sps_before_first_idr = h264.sps_before_first_idr;
    report.pps_before_first_idr = h264.pps_before_first_idr;
    report.sps = h264.sps;

    if !audio_es.is_empty() {
        report.audio = parse_adts(&audio_es);
    }

    // PTS handling: unwrap 33-bit timestamps and compute media duration.
    if video_pts.is_empty() {
        return Err(TsError::new(
            "pts_missing",
            "video PES packets did not contain PTS",
        ));
    }
    const WRAP: f64 = 8_589_934_592.0; // 2^33
    let mut unwrapped: Vec<f64> = Vec::with_capacity(video_pts.len());
    for pts in &video_pts {
        let mut value = *pts;
        if let Some(previous) = unwrapped.last().copied() {
            if value + WRAP * 0.5 < previous {
                value += WRAP;
            }
        }
        unwrapped.push(value);
    }
    for pair in unwrapped.windows(2) {
        if pair[1] + 1e-4 < pair[0] {
            report.pts_monotonic = false;
            break;
        }
    }
    let start = unwrapped[0];
    let last = *unwrapped.last().unwrap_or(&start);
    let frame_delta = median_frame_delta(&unwrapped).unwrap_or_else(|| {
        report
            .sps
            .as_ref()
            .and_then(|sps| sps.fps)
            .map_or(0.04, |fps| 1.0 / fps.as_f64())
    });
    let duration = (last - start + frame_delta).max(frame_delta);
    report.pts_start = Some(start);
    report.pts_end = Some(last + frame_delta);
    report.duration_seconds = Some(duration);

    check_requirements(&report, requirements)?;
    Ok(report)
}

fn check_requirements(report: &TsReport, requirements: &TsRequirements) -> Result<(), TsError> {
    if requirements.require_h264 && report.video_stream_type != Some(0x1b) {
        return Err(TsError::unsupported(
            "video_codec",
            format!(
                "video stream type {:?} is not H.264 (0x1b)",
                report.video_stream_type
            ),
        ));
    }
    if requirements.require_sps_pps {
        if !report.has_sps || !report.has_pps {
            return Err(TsError::new(
                "sps_pps_missing",
                "H.264 SPS/PPS were not present in the segment",
            ));
        }
        if !(report.sps_before_first_idr && report.pps_before_first_idr) {
            return Err(TsError::new(
                "sps_pps_after_idr",
                "H.264 SPS/PPS must appear before the first IDR picture",
            ));
        }
    }
    if requirements.require_first_frame_idr && !(report.first_video_is_idr && report.has_idr) {
        return Err(TsError::new(
            "first_frame_not_idr",
            "first H.264 video frame is not an IDR picture",
        ));
    }
    if !report.pts_monotonic {
        return Err(TsError::new(
            "pts_regression",
            "video PTS regressed inside one segment",
        ));
    }
    if let Some(min) = requirements.min_duration_seconds
        && report
            .duration_seconds
            .is_some_and(|duration| duration + 0.05 < min)
    {
        return Err(TsError::new(
            "duration_too_short",
            format!(
                "segment duration {:.3}s is below minimum {:.3}s",
                report.duration_seconds.unwrap_or(0.0),
                min
            ),
        ));
    }
    if let Some(max) = requirements.max_duration_seconds
        && report
            .duration_seconds
            .is_some_and(|duration| duration > max + 0.05)
    {
        return Err(TsError::new(
            "duration_too_long",
            format!(
                "segment duration {:.3}s exceeds maximum {:.3}s",
                report.duration_seconds.unwrap_or(0.0),
                max
            ),
        ));
    }

    if let Some(sps) = &report.sps {
        if let Some(expected) = &requirements.expected_video_profile
            && !profile_matches(&sps.profile, expected)
        {
            return Err(TsError::new(
                "video_profile_mismatch",
                format!(
                    "video profile {} does not match expected {}",
                    sps.profile, expected
                ),
            ));
        }
        if let Some(expected) = &requirements.expected_video_level
            && sps.level != *expected
        {
            return Err(TsError::new(
                "video_level_mismatch",
                format!(
                    "video level {} does not match expected {}",
                    sps.level, expected
                ),
            ));
        }
        if let Some(expected) = requirements.expected_width
            && sps.width != expected
        {
            return Err(TsError::new(
                "width_mismatch",
                format!("width {} does not match expected {}", sps.width, expected),
            ));
        }
        if let Some(expected) = requirements.expected_height
            && sps.height != expected
        {
            return Err(TsError::new(
                "height_mismatch",
                format!("height {} does not match expected {}", sps.height, expected),
            ));
        }
        if let Some(expected) = requirements.expected_fps
            && let Some(actual) = sps.fps
            && !actual.approx_eq(expected)
        {
            return Err(TsError::new(
                "fps_mismatch",
                format!("fps {actual} does not match expected {expected}"),
            ));
        }
        if let Some(expected) = &requirements.expected_pix_fmt {
            let actual = sps_pix_fmt(sps);
            if actual != "unknown" && actual != expected {
                return Err(TsError::new(
                    "pix_fmt_mismatch",
                    format!("pix_fmt {actual} does not match expected {expected}"),
                ));
            }
        }
        if requirements.require_no_b_frames
            && sps
                .max_num_reorder_frames
                .is_some_and(|reorder| reorder > 0)
        {
            return Err(TsError::new(
                "b_frames_present",
                format!(
                    "stream allows {} reorder frames but B frames are forbidden",
                    sps.max_num_reorder_frames.unwrap_or(0)
                ),
            ));
        }
    } else if requirements.require_sps_pps {
        return Err(TsError::new("sps_missing", "H.264 SPS missing"));
    }

    if let Some(audio) = &report.audio {
        if requirements.require_audio_aac_lc && audio.profile != 1 {
            return Err(TsError::new(
                "audio_not_aac_lc",
                format!("ADTS audio profile {} is not AAC-LC", audio.profile),
            ));
        }
        if let Some(expected) = &requirements.expected_audio_codec
            && expected == "aac_low"
            && audio.profile != 1
        {
            return Err(TsError::new(
                "audio_codec_mismatch",
                format!(
                    "audio profile {} does not match expected AAC-LC",
                    audio.profile
                ),
            ));
        }
        if let Some(expected) = requirements.expected_audio_sample_rate
            && audio.sample_rate != expected
        {
            return Err(TsError::new(
                "audio_rate_mismatch",
                format!(
                    "audio sample rate {} does not match expected {}",
                    audio.sample_rate, expected
                ),
            ));
        }
        if let Some(expected) = requirements.expected_audio_channels
            && audio.channels != expected
        {
            return Err(TsError::new(
                "audio_channels_mismatch",
                format!(
                    "audio channels {} does not match expected {}",
                    audio.channels, expected
                ),
            ));
        }
    } else if requirements.require_audio_aac_lc {
        return Err(TsError::new(
            "audio_missing",
            "no AAC-LC audio stream was found in the segment",
        ));
    }
    Ok(())
}

fn profile_matches(actual: &str, expected: &str) -> bool {
    if actual == expected {
        return true;
    }
    // "constrained_baseline" is logically baseline for compatibility.
    matches!(
        (actual, expected),
        ("baseline", "constrained_baseline") | ("constrained_baseline", "baseline")
    )
}

fn parse_pat_section(section: &[u8]) -> Option<u16> {
    if section.len() < 8 || section[0] != 0x00 {
        return None;
    }
    let section_length = (usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]);
    let end = (3 + section_length).min(section.len());
    if end < 12 {
        return None;
    }
    let mut offset = 8;
    while offset + 4 <= end.saturating_sub(4) {
        let program_number = u16::from_be_bytes([section[offset], section[offset + 1]]);
        let pid = (u16::from(section[offset + 2] & 0x1f) << 8) | u16::from(section[offset + 3]);
        if program_number != 0 {
            return Some(pid);
        }
        offset += 4;
    }
    None
}

fn parse_pmt_section(section: &[u8]) -> Option<Vec<(u8, u16)>> {
    if section.len() < 16 || section[0] != 0x02 {
        return None;
    }
    let section_length = (usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]);
    let end = (3 + section_length).min(section.len());
    if end < 16 {
        return None;
    }
    let program_info_length = (usize::from(section[10] & 0x0f) << 8) | usize::from(section[11]);
    let mut offset = 12 + program_info_length;
    let stream_end = end.saturating_sub(4);
    let mut streams = Vec::new();
    while offset + 5 <= stream_end {
        let stream_type = section[offset];
        let elementary_pid =
            (u16::from(section[offset + 1] & 0x1f) << 8) | u16::from(section[offset + 2]);
        let es_info_length =
            (usize::from(section[offset + 3] & 0x0f) << 8) | usize::from(section[offset + 4]);
        streams.push((stream_type, elementary_pid));
        offset += 5 + es_info_length;
    }
    Some(streams)
}

/// Parses the PES header and returns `(pts_seconds, elementary_stream_slice)`.
fn parse_pes_payload(payload: &[u8]) -> (Option<f64>, &[u8]) {
    if payload.len() < 9 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return (None, payload);
    }
    let flags = payload[7];
    let header_len = payload[8] as usize;
    if 9 + header_len > payload.len() {
        return (None, &[]);
    }
    let pts = if flags & 0x80 != 0 && payload.len() >= 14 {
        decode_pts(&payload[9..14]).map(|ticks| ticks as f64 / 90_000.0)
    } else {
        None
    };
    (pts, &payload[9 + header_len..])
}

fn decode_pts(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 5 {
        return None;
    }
    let value = (u64::from((bytes[0] >> 1) & 0x07) << 30)
        | (u64::from(bytes[1]) << 22)
        | (u64::from((bytes[2] >> 1) & 0x7f) << 15)
        | (u64::from(bytes[3]) << 7)
        | u64::from((bytes[4] >> 1) & 0x7f);
    Some(value)
}

fn median_frame_delta(pts: &[f64]) -> Option<f64> {
    if pts.len() < 2 {
        return None;
    }
    let mut deltas: Vec<f64> = pts
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .filter(|delta| *delta > 1e-5 && *delta < 1.0)
        .collect();
    if deltas.is_empty() {
        return None;
    }
    deltas.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(deltas[deltas.len() / 2])
}

#[derive(Debug, Default)]
struct H264Summary {
    has_sps: bool,
    has_pps: bool,
    first_vcl_is_idr: bool,
    has_idr: bool,
    sps_before_first_idr: bool,
    pps_before_first_idr: bool,
    sps: Option<SpsInfo>,
}

fn parse_h264_annexb(es: &[u8]) -> H264Summary {
    let mut summary = H264Summary::default();
    let mut first_vcl_seen = false;
    for nal in split_annexb_nals(es) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1f;
        match nal_type {
            7 => {
                summary.has_sps = true;
                if let Ok(rbsp) = rbsp_from_nal(nal)
                    && let Some(sps) = parse_sps(&rbsp)
                {
                    summary.sps = Some(sps);
                }
            }
            8 => {
                summary.has_pps = true;
            }
            5 => {
                summary.has_idr = true;
                if !first_vcl_seen {
                    first_vcl_seen = true;
                    summary.first_vcl_is_idr = true;
                    summary.sps_before_first_idr = summary.has_sps;
                    summary.pps_before_first_idr = summary.has_pps;
                }
            }
            1..=4 if !first_vcl_seen => {
                first_vcl_seen = true;
                summary.first_vcl_is_idr = false;
                summary.sps_before_first_idr = summary.has_sps;
                summary.pps_before_first_idr = summary.has_pps;
            }
            _ => {}
        }
    }
    summary
}

fn split_annexb_nals(es: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= es.len() {
        if es[index] == 0 && es[index + 1] == 0 && es[index + 2] == 1 {
            starts.push(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (position, start) in starts.iter().enumerate() {
        let end = if position + 1 < starts.len() {
            // Trim the zero bytes belonging to the next start code.
            let mut end = starts[position + 1] - 3;
            while end > *start && es[end - 1] == 0 {
                end -= 1;
            }
            end
        } else {
            let mut end = es.len();
            while end > *start && es[end - 1] == 0 {
                end -= 1;
            }
            end
        };
        if *start < end {
            nals.push(&es[*start..end]);
        }
    }
    nals
}

fn rbsp_from_nal(nal: &[u8]) -> Result<Vec<u8>, ()> {
    if nal.is_empty() {
        return Err(());
    }
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &byte in &nal[1..] {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        rbsp.push(byte);
    }
    Ok(rbsp)
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, ()> {
        if self.bit >= self.data.len() * 8 {
            return Err(());
        }
        let byte = self.data[self.bit / 8];
        let bit = (byte >> (7 - (self.bit % 8))) & 1;
        self.bit += 1;
        Ok(u32::from(bit))
    }

    fn read_bits(&mut self, count: u32) -> Result<u32, ()> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Ok(value)
    }

    fn read_ue(&mut self) -> Result<u32, ()> {
        let mut leading_zeros = 0u32;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return Err(());
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Ok(((1u32 << leading_zeros) - 1) + suffix)
    }

    fn read_se(&mut self) -> Result<i32, ()> {
        let code = self.read_ue()?;
        let magnitude = code.div_ceil(2);
        Ok(if code % 2 == 0 {
            -(magnitude as i32)
        } else {
            magnitude as i32
        })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Result<(), ()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                next_scale = (last_scale + delta + 256) % 256;
            }
            if next_scale != 0 {
                last_scale = next_scale;
            }
        }
        Ok(())
    }
}

/// Parses an H.264 SPS RBSP (as returned by [`rbsp_from_nal`], i.e. without the
/// NAL header byte).
fn parse_sps(rbsp: &[u8]) -> Option<SpsInfo> {
    if rbsp.len() < 4 {
        return None;
    }
    let profile_idc = rbsp[0];
    let constraint_flags = rbsp[1];
    let level_idc = rbsp[2];
    let mut reader = BitReader::new(&rbsp[3..]);
    let _sps_id = reader.read_ue().ok()?;
    let mut chroma_format_idc = 1u32;
    let mut bit_depth_luma = 8u8;
    let mut bit_depth_chroma = 8u8;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = reader.read_ue().ok()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = reader.read_bit().ok()?;
        }
        bit_depth_luma = 8 + reader.read_ue().ok()? as u8;
        bit_depth_chroma = 8 + reader.read_ue().ok()? as u8;
        let _qpprime = reader.read_bit().ok()?;
        let seq_scaling_matrix_present = reader.read_bit().ok()?;
        if seq_scaling_matrix_present != 0 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for index in 0..count {
                let present = reader.read_bit().ok()?;
                if present != 0 {
                    reader
                        .skip_scaling_list(if index < 6 { 16 } else { 64 })
                        .ok()?;
                }
            }
        }
    }
    let _log2_max_frame_num_minus4 = reader.read_ue().ok()?;
    let pic_order_cnt_type = reader.read_ue().ok()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_pic_order_cnt_lsb_minus4 = reader.read_ue().ok()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = reader.read_bit().ok()?;
        let _offset_for_non_ref_pic = reader.read_se().ok()?;
        let _offset_for_top_to_bottom_field = reader.read_se().ok()?;
        let count = reader.read_ue().ok()?;
        for _ in 0..count.min(256) {
            let _offset = reader.read_se().ok()?;
        }
    }
    let _max_num_ref_frames = reader.read_ue().ok()?;
    let _gaps_in_frame_num_value_allowed = reader.read_bit().ok()?;
    let pic_width_in_mbs_minus1 = reader.read_ue().ok()?;
    let pic_height_in_map_units_minus1 = reader.read_ue().ok()?;
    let frame_mbs_only_flag = reader.read_bit().ok()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field_flag = reader.read_bit().ok()?;
    }
    let _direct_8x8_inference_flag = reader.read_bit().ok()?;
    let frame_cropping_flag = reader.read_bit().ok()?;
    let (mut crop_left, mut crop_right, mut crop_top, mut crop_bottom) = (0u32, 0u32, 0u32, 0u32);
    if frame_cropping_flag != 0 {
        crop_left = reader.read_ue().ok()?;
        crop_right = reader.read_ue().ok()?;
        crop_top = reader.read_ue().ok()?;
        crop_bottom = reader.read_ue().ok()?;
    }
    let vui_present = reader.read_bit().ok()?;
    let mut fps = None;
    let mut max_num_reorder_frames = None;
    if vui_present != 0 {
        parse_vui(&mut reader, &mut fps, &mut max_num_reorder_frames);
    }

    let crop_unit_x = if chroma_format_idc == 0 { 1 } else { 2 };
    let crop_unit_y = if chroma_format_idc == 0 {
        2 - frame_mbs_only_flag
    } else {
        2 * (2 - frame_mbs_only_flag)
    };
    let width =
        ((pic_width_in_mbs_minus1 + 1) * 16).saturating_sub((crop_left + crop_right) * crop_unit_x);
    let height = ((2 - frame_mbs_only_flag) * (pic_height_in_map_units_minus1 + 1) * 16)
        .saturating_sub((crop_top + crop_bottom) * crop_unit_y);

    Some(SpsInfo {
        profile_idc,
        constraint_flags,
        level_idc,
        profile: profile_name(profile_idc).to_string(),
        level: level_name(level_idc),
        width,
        height,
        fps,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma,
        bit_depth_chroma,
        max_num_reorder_frames,
    })
}

fn parse_vui(
    reader: &mut BitReader<'_>,
    fps: &mut Option<RationalFps>,
    max_num_reorder_frames: &mut Option<u32>,
) {
    let Some((parsed_fps, parsed_max_num_reorder_frames)) = parse_vui_fields(reader) else {
        return;
    };
    if parsed_fps.is_some() {
        *fps = parsed_fps;
    }
    if parsed_max_num_reorder_frames.is_some() {
        *max_num_reorder_frames = parsed_max_num_reorder_frames;
    }
}

/// Parses the full H.264 VUI payload, including optional HRD parameters and
/// the bitstream-restriction block, so `max_num_reorder_frames` (the actual
/// B-frame/reorder signal) is no longer ignored by the TS validator.
fn parse_vui_fields(reader: &mut BitReader<'_>) -> Option<(Option<RationalFps>, Option<u32>)> {
    let aspect_ratio_present = reader.read_bit().ok()?;
    if aspect_ratio_present != 0 {
        let aspect_ratio_idc = reader.read_bits(8).ok()?;
        if aspect_ratio_idc == 255 {
            let _ = reader.read_bits(16).ok()?;
            let _ = reader.read_bits(16).ok()?;
        }
    }
    let overscan_present = reader.read_bit().ok()?;
    if overscan_present != 0 {
        let _ = reader.read_bit().ok()?;
    }
    let video_signal_present = reader.read_bit().ok()?;
    if video_signal_present != 0 {
        let _ = reader.read_bits(3).ok()?;
        let _ = reader.read_bit().ok()?;
        let colour_description_present = reader.read_bit().ok()?;
        if colour_description_present != 0 {
            let _ = reader.read_bits(8).ok()?;
            let _ = reader.read_bits(8).ok()?;
            let _ = reader.read_bits(8).ok()?;
        }
    }
    let chroma_loc_present = reader.read_bit().ok()?;
    if chroma_loc_present != 0 {
        let _ = reader.read_ue().ok()?;
        let _ = reader.read_ue().ok()?;
    }
    let timing_present = reader.read_bit().ok()?;
    let mut fps = None;
    if timing_present != 0 {
        let num_units_in_tick = reader.read_bits(32).ok()?;
        let time_scale = reader.read_bits(32).ok()?;
        let _fixed_frame_rate = reader.read_bit().ok()?;
        if num_units_in_tick > 0 && time_scale > 0 {
            fps = Some(RationalFps::new(
                time_scale,
                num_units_in_tick.saturating_mul(2),
            ));
        }
    }
    let nal_hrd_present = reader.read_bit().ok()?;
    if nal_hrd_present != 0 {
        skip_hrd_parameters(reader)?;
    }
    let vcl_hrd_present = reader.read_bit().ok()?;
    if vcl_hrd_present != 0 {
        skip_hrd_parameters(reader)?;
    }
    if nal_hrd_present != 0 || vcl_hrd_present != 0 {
        let _low_delay_hrd_flag = reader.read_bit().ok()?;
    }
    let _pic_struct_present = reader.read_bit().ok()?;
    let bitstream_restriction_present = reader.read_bit().ok()?;
    let mut max_num_reorder_frames = None;
    if bitstream_restriction_present != 0 {
        let _motion_vectors_over_pic_boundaries = reader.read_bit().ok()?;
        let _max_bytes_per_pic_denom = reader.read_ue().ok()?;
        let _max_bits_per_mb_denom = reader.read_ue().ok()?;
        let _log2_max_mv_length_horizontal = reader.read_ue().ok()?;
        let _log2_max_mv_length_vertical = reader.read_ue().ok()?;
        max_num_reorder_frames = Some(reader.read_ue().ok()?);
        let _max_dec_frame_buffering = reader.read_ue().ok()?;
    }
    Some((fps, max_num_reorder_frames))
}

fn skip_hrd_parameters(reader: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt_minus1 = reader.read_ue().ok()?;
    // H.264 limits cpb_cnt_minus1 to 31; reject malformed streams instead of
    // looping a huge count.
    if cpb_cnt_minus1 > 31 {
        return None;
    }
    let _bit_rate_scale = reader.read_bits(4).ok()?;
    let _cpb_size_scale = reader.read_bits(4).ok()?;
    for _ in 0..=cpb_cnt_minus1 {
        let _bit_rate_value_minus1 = reader.read_ue().ok()?;
        let _cpb_size_value_minus1 = reader.read_ue().ok()?;
        let _cbr_flag = reader.read_bit().ok()?;
    }
    let _initial_cpb_removal_delay_length_minus1 = reader.read_bits(5).ok()?;
    let _cpb_removal_delay_length_minus1 = reader.read_bits(5).ok()?;
    let _dpb_output_delay_length_minus1 = reader.read_bits(5).ok()?;
    let _time_offset_length = reader.read_bits(5).ok()?;
    Some(())
}

fn parse_adts(es: &[u8]) -> Option<AdtsInfo> {
    const SAMPLE_RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let mut index = 0usize;
    // Allow up to two bytes of alignment padding before the first ADTS sync.
    while index + 7 <= es.len() && !(es[index] == 0xff && es[index + 1] & 0xf0 == 0xf0) {
        index += 1;
        if index > 8 {
            return None;
        }
    }
    if index + 7 > es.len() {
        return None;
    }
    let b0 = es[index];
    let b1 = es[index + 1];
    let b2 = es[index + 2];
    let b3 = es[index + 3];
    if b0 != 0xff || b1 & 0xf0 != 0xf0 {
        return None;
    }
    // layer must be 0 for ADTS.
    if (b1 >> 1) & 0x03 != 0 {
        return None;
    }
    let profile = (b2 >> 6) & 0x03;
    let sample_rate_index = ((b2 >> 2) & 0x0f) as usize;
    let sample_rate = *SAMPLE_RATES.get(sample_rate_index)?;
    let channels = ((b2 & 0x01) << 2) | (b3 >> 6);
    let mut frame_count = 0u32;
    let mut cursor = index;
    while cursor + 7 <= es.len() {
        if es[cursor] != 0xff || es[cursor + 1] & 0xf0 != 0xf0 {
            break;
        }
        let frame_length = ((usize::from(es[cursor + 3] & 0x03)) << 11)
            | (usize::from(es[cursor + 4]) << 3)
            | usize::from(es[cursor + 5] >> 5);
        if frame_length < 7 || cursor + frame_length > es.len() {
            break;
        }
        frame_count += 1;
        cursor += frame_length;
    }
    Some(AdtsInfo {
        profile,
        sample_rate,
        channels,
        frame_count: frame_count.max(1),
    })
}

/// Parsed ffprobe stream/format details for the first segment deep check.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SegmentProbe {
    pub video_codec: Option<String>,
    pub video_profile: Option<String>,
    pub video_level: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub pix_fmt: Option<String>,
    pub bit_depth: Option<u8>,
    pub fps: Option<RationalFps>,
    pub has_b_frames: Option<u32>,
    pub video_bitrate_kbps: Option<u32>,
    pub audio_codec: Option<String>,
    pub audio_profile: Option<String>,
    pub audio_sample_rate: Option<u32>,
    pub audio_channels: Option<u32>,
    pub audio_bitrate_kbps: Option<u32>,
    pub duration_seconds: Option<f64>,
}

impl SegmentProbe {
    /// Parses ffprobe JSON output.
    pub fn from_json(value: &Value) -> Self {
        let mut probe = SegmentProbe::default();
        if let Some(streams) = value.get("streams").and_then(Value::as_array) {
            for stream in streams {
                let codec_type = stream.get("codec_type").and_then(Value::as_str);
                if codec_type == Some("video") && probe.video_codec.is_none() {
                    probe.video_codec = string_value(stream, "codec_name");
                    probe.video_profile = string_value(stream, "profile")
                        .map(|profile| canonical_ffprobe_profile(&profile));
                    probe.video_level = stream
                        .get("level")
                        .and_then(Value::as_i64)
                        .and_then(|level| u8::try_from(level).ok())
                        .map(level_name);
                    probe.width = stream
                        .get("width")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32);
                    probe.height = stream
                        .get("height")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32);
                    probe.pix_fmt = string_value(stream, "pix_fmt");
                    probe.bit_depth = string_value(stream, "bits_per_raw_sample")
                        .and_then(|value| value.trim().parse::<u8>().ok())
                        .or_else(|| {
                            probe.pix_fmt.as_deref().map(|pix_fmt| {
                                if pix_fmt.contains("10") {
                                    10
                                } else if pix_fmt.contains("12") {
                                    12
                                } else {
                                    8
                                }
                            })
                        });
                    probe.video_bitrate_kbps = string_value(stream, "bit_rate")
                        .and_then(|value| value.parse::<u64>().ok())
                        .map(|bps| (bps / 1000) as u32);
                    probe.fps = string_value(stream, "avg_frame_rate")
                        .and_then(|value| RationalFps::parse(&value))
                        .or_else(|| {
                            string_value(stream, "r_frame_rate")
                                .and_then(|value| RationalFps::parse(&value))
                        });
                    probe.has_b_frames = stream
                        .get("has_b_frames")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32);
                } else if codec_type == Some("audio") && probe.audio_codec.is_none() {
                    probe.audio_codec = string_value(stream, "codec_name");
                    probe.audio_profile = string_value(stream, "profile");
                    probe.audio_sample_rate = string_value(stream, "sample_rate")
                        .and_then(|value| value.parse::<u32>().ok());
                    probe.audio_channels = stream
                        .get("channels")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32);
                    probe.audio_bitrate_kbps = string_value(stream, "bit_rate")
                        .and_then(|value| value.parse::<u64>().ok())
                        .map(|bps| (bps / 1000) as u32);
                }
            }
        }
        probe.duration_seconds = value
            .get("format")
            .and_then(|format| format.get("duration"))
            .and_then(|duration| duration.as_str())
            .and_then(|duration| duration.parse::<f64>().ok());
        probe
    }

    /// Validates only the video half of the pinned normalize fingerprint.
    /// Used by the startup QSV smoke test, where the smoke source has no
    /// audio stream.
    pub fn check_video_normalize(&self, fingerprint: &OutputFingerprint) -> Result<(), String> {
        if self.video_codec.as_deref() != Some("h264") {
            return Err(format!("video codec {:?} is not h264", self.video_codec));
        }
        if self.video_profile.as_deref() != Some(fingerprint.video_profile.as_str()) {
            return Err(format!(
                "video profile {:?} does not match {}",
                self.video_profile, fingerprint.video_profile
            ));
        }
        if self.video_level.as_deref() != Some(fingerprint.video_level.as_str()) {
            return Err(format!(
                "video level {:?} does not match {}",
                self.video_level, fingerprint.video_level
            ));
        }
        if self.width != Some(fingerprint.width) || self.height != Some(fingerprint.height) {
            return Err(format!(
                "resolution {:?}x{:?} does not match {}x{}",
                self.width, self.height, fingerprint.width, fingerprint.height
            ));
        }
        if let Some(fps) = self.fps
            && !fps.approx_eq(fingerprint.fps)
        {
            return Err(format!("fps {fps} does not match {}", fingerprint.fps));
        }
        if self.pix_fmt.as_deref() != Some(fingerprint.pix_fmt.as_str()) {
            return Err(format!(
                "pix_fmt {:?} does not match {}",
                self.pix_fmt, fingerprint.pix_fmt
            ));
        }
        if !fingerprint.b_frames && self.has_b_frames.unwrap_or(1) != 0 {
            return Err(format!("has_b_frames {:?} must be 0", self.has_b_frames));
        }
        Ok(())
    }

    /// Validates a normalize segment against the pinned output fingerprint.
    pub fn check_normalize(&self, fingerprint: &OutputFingerprint) -> Result<(), String> {
        self.check_video_normalize(fingerprint)?;
        if fingerprint.audio_codec == "aac" {
            if self.audio_codec.as_deref() != Some("aac") {
                return Err(format!("audio codec {:?} is not aac", self.audio_codec));
            }
            if let Some(profile) = &self.audio_profile
                && !profile.eq_ignore_ascii_case("LC")
            {
                return Err(format!("audio profile {profile:?} is not AAC-LC"));
            }
            if self.audio_sample_rate != Some(fingerprint.audio_sample_rate) {
                return Err(format!(
                    "audio sample rate {:?} does not match {}",
                    self.audio_sample_rate, fingerprint.audio_sample_rate
                ));
            }
            if self.audio_channels != Some(u32::from(fingerprint.audio_channels)) {
                return Err(format!(
                    "audio channels {:?} do not match {}",
                    self.audio_channels, fingerprint.audio_channels
                ));
            }
        }
        Ok(())
    }

    /// Validates a copy segment against known copy fingerprint fields.
    pub fn check_copy(&self, fingerprint: &CopyFingerprint) -> Result<(), String> {
        if self.video_codec.as_deref() != Some("h264") {
            return Err(format!("video codec {:?} is not h264", self.video_codec));
        }
        // Copy output always re-encodes audio to AAC-LC; a video-only TS (or
        // a non-AAC-LC track) must never be published.
        if self.audio_codec.as_deref() != Some("aac") {
            return Err(format!("audio codec {:?} is not aac", self.audio_codec));
        }
        if let Some(profile) = &self.audio_profile
            && !profile.eq_ignore_ascii_case("LC")
        {
            return Err(format!("audio profile {profile:?} is not AAC-LC"));
        }
        if let Some(expected) = &fingerprint.video_profile
            && self.video_profile.as_deref() != Some(expected.as_str())
        {
            return Err(format!(
                "video profile {:?} does not match {expected}",
                self.video_profile
            ));
        }
        if let Some(expected) = &fingerprint.video_level
            && self.video_level.as_deref() != Some(expected.as_str())
        {
            return Err(format!(
                "video level {:?} does not match {expected}",
                self.video_level
            ));
        }
        if let Some(expected) = fingerprint.width
            && self.width != Some(expected)
        {
            return Err(format!("width {:?} does not match {expected}", self.width));
        }
        if let Some(expected) = fingerprint.height
            && self.height != Some(expected)
        {
            return Err(format!(
                "height {:?} does not match {expected}",
                self.height
            ));
        }
        if let Some(expected) = fingerprint.fps
            && let Some(actual) = self.fps
            && !actual.approx_eq(expected)
        {
            return Err(format!("fps {actual} does not match {expected}"));
        }
        if let Some(expected) = &fingerprint.pix_fmt
            && self.pix_fmt.as_deref() != Some(expected.as_str())
        {
            return Err(format!(
                "pix_fmt {:?} does not match {expected}",
                self.pix_fmt
            ));
        }
        if let Some(b_frames) = fingerprint.b_frames
            && b_frames
            && self.has_b_frames.unwrap_or(0) != 0
        {
            return Err("copy fingerprint allows B frames but source has none".to_string());
        }
        if let Some(expected) = fingerprint.audio_sample_rate
            && self.audio_sample_rate != Some(expected)
        {
            return Err(format!(
                "audio sample rate {:?} does not match {expected}",
                self.audio_sample_rate
            ));
        }
        if let Some(expected) = fingerprint.audio_channels
            && self.audio_channels != Some(u32::from(expected))
        {
            return Err(format!(
                "audio channels {:?} do not match {expected}",
                self.audio_channels
            ));
        }
        Ok(())
    }

    /// Converts a deep probe into a copy fingerprint.
    pub fn copy_fingerprint(&self) -> CopyFingerprint {
        CopyFingerprint {
            video_codec: self
                .video_codec
                .clone()
                .unwrap_or_else(|| "h264".to_string()),
            video_profile: self.video_profile.clone(),
            video_level: self.video_level.clone(),
            width: self.width,
            height: self.height,
            fps: self.fps,
            pix_fmt: self.pix_fmt.clone(),
            bit_depth: self.bit_depth,
            b_frames: self.has_b_frames.map(|count| count > 0),
            gop_frames: None,
            audio_codec: self.audio_codec.as_ref().map(|codec| {
                if codec == "aac" {
                    "aac_low".to_string()
                } else {
                    codec.clone()
                }
            }),
            audio_sample_rate: self.audio_sample_rate,
            audio_channels: self
                .audio_channels
                .and_then(|value| u8::try_from(value).ok()),
            audio_bitrate_kbps: self.audio_bitrate_kbps,
            video_bitrate_kbps: self.video_bitrate_kbps,
        }
    }
}

fn string_value(stream: &Value, key: &str) -> Option<String> {
    stream
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

pub fn canonical_ffprobe_profile(profile: &str) -> String {
    let lower = profile.trim().to_ascii_lowercase();
    match lower.as_str() {
        "constrained baseline" => "baseline".to_string(),
        "baseline" => "baseline".to_string(),
        "main" => "main".to_string(),
        "high" => "high".to_string(),
        "high 10" => "high10".to_string(),
        "high 4:2:2" => "high422".to_string(),
        "high 4:4:4 predictive" => "high444".to_string(),
        other => other.replace(' ', "_"),
    }
}

/// Runs ffprobe on one segment with a bounded timeout.
pub async fn probe_segment(
    ffprobe_path: &Path,
    segment_path: &Path,
    timeout: Duration,
) -> Result<SegmentProbe, ErrorClass> {
    let output = tokio::process::Command::new(ffprobe_path)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,profile,level,width,height,pix_fmt,r_frame_rate,avg_frame_rate,has_b_frames,sample_rate,channels,bit_rate",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
        ])
        .arg(segment_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(timeout.max(Duration::from_millis(500)), output).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ErrorClass::LocalPipeline);
        }
        Ok(Err(_)) => return Err(ErrorClass::LocalPipeline),
        Err(_) => return Err(ErrorClass::ReadTimeout),
    };
    if !output.status.success() {
        return Err(ErrorClass::InvalidTs);
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| ErrorClass::InvalidTs)?;
    Ok(SegmentProbe::from_json(&value))
}

/// Runs a bounded full decode smoke test with ffmpeg.
pub async fn decode_smoke(
    ffmpeg_path: &Path,
    segment_path: &Path,
    timeout: Duration,
) -> Result<(), ErrorClass> {
    let output = tokio::process::Command::new(ffmpeg_path)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
        .arg(segment_path)
        .args(["-f", "null", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(timeout.max(Duration::from_millis(500)), output).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return Err(ErrorClass::LocalPipeline),
        Err(_) => return Err(ErrorClass::LocalPipeline),
    };
    if output.status.success() {
        Ok(())
    } else {
        Err(ErrorClass::InvalidTs)
    }
}

#[cfg(test)]
mod tests {
    use super::{SegmentProbe, SpsInfo, TsRequirements, level_name, parse_sps, validate_ts_bytes};
    use crate::config::Settings;
    use crate::hls::output_profile::{OutputFingerprint, RationalFps};

    // PPS/SPS/IDR from a tiny baseline H.264 stream would normally be produced
    // by ffmpeg; here we exercise the SPS parser directly with a Main@3.1
    // 1280x720 25fps SPS generated by libx264.
    const MAIN_31_720P_SPS: &[u8] = &[
        0x67, 0x4d, 0x40, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0c, 0x83, 0xc6, 0x0c, 0xa8, 0x00,
    ];

    #[test]
    fn parses_libx264_main31_720p_sps() {
        let rbsp = super::rbsp_from_nal(MAIN_31_720P_SPS).expect("valid nal");
        let sps = parse_sps(&rbsp).expect("sps must parse");
        assert_eq!(sps.profile_idc, 77);
        assert_eq!(sps.profile, "main");
        assert_eq!(sps.level_idc, 31);
        assert_eq!(sps.level, "3.1");
        assert_eq!(sps.width, 1280);
        assert_eq!(sps.height, 720);
        assert_eq!(sps.chroma_format_idc, 1);
        let fps = sps.fps.expect("VUI timing info");
        assert_eq!((fps.num, fps.den), (25, 1));
    }

    #[test]
    fn levels_render_conventionally() {
        assert_eq!(level_name(31), "3.1");
        assert_eq!(level_name(40), "4.0");
        assert_eq!(level_name(9), "1b");
    }

    #[test]
    fn rejects_empty_truncated_and_garbage_segments() {
        let req = TsRequirements::default();
        assert_eq!(validate_ts_bytes(&[], &req).unwrap_err().reason, "empty");
        assert_eq!(
            validate_ts_bytes(&[0u8; 100], &req).unwrap_err().reason,
            "truncated"
        );
        let mut packet = vec![0u8; 188];
        packet[0] = 0x47;
        packet[3] = 0x10;
        assert_eq!(
            validate_ts_bytes(&packet, &req).unwrap_err().reason,
            "pat_missing"
        );
    }

    #[test]
    fn sps_info_pix_fmt_is_yuv420p() {
        let rbsp = super::rbsp_from_nal(MAIN_31_720P_SPS).unwrap();
        let sps: SpsInfo = parse_sps(&rbsp).unwrap();
        assert_eq!(super::sps_pix_fmt(&sps), "yuv420p");
    }

    // Main@3.1 1280x720 25fps libx264 SPS with `-bf 2`: VUI contains HRD
    // parameters and a bitstream-restriction block with
    // max_num_reorder_frames = 2.
    const MAIN_31_720P_BF2_SPS: &[u8] = &[
        0x67, 0x4d, 0x40, 0x1f, 0xec, 0xa0, 0x28, 0x02, 0xdd, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00,
        0x08, 0x00, 0x00, 0x03, 0x01, 0x90, 0x78, 0xc1, 0x8c, 0xb0,
    ];

    #[test]
    fn video_normalize_probe_rejects_qsv_fps_and_b_frame_mismatches() {
        let fingerprint = OutputFingerprint::normalize(&Settings::default(), &[]);
        let mut probe = SegmentProbe {
            video_codec: Some("h264".to_string()),
            video_profile: Some("main".to_string()),
            video_level: Some("3.1".to_string()),
            width: Some(1280),
            height: Some(720),
            pix_fmt: Some("yuv420p".to_string()),
            fps: Some(RationalFps::new(25, 1)),
            has_b_frames: Some(0),
            ..SegmentProbe::default()
        };
        probe
            .check_video_normalize(&fingerprint)
            .expect("matching video fingerprint");

        // The production QSV regression produced source/30fps VUI timing
        // instead of the pinned 25fps fingerprint.
        probe.fps = Some(RationalFps::new(30, 1));
        assert!(
            probe
                .check_video_normalize(&fingerprint)
                .expect_err("fps mismatch must be rejected")
                .contains("fps")
        );
        probe.fps = Some(RationalFps::new(25, 1));
        probe.has_b_frames = Some(2);
        assert!(
            probe
                .check_video_normalize(&fingerprint)
                .expect_err("B-frame mismatch must be rejected")
                .contains("has_b_frames")
        );
    }

    #[test]
    fn parses_vui_bitstream_restriction_max_num_reorder_frames() {
        let rbsp = super::rbsp_from_nal(MAIN_31_720P_BF2_SPS).expect("valid nal");
        let sps = parse_sps(&rbsp).expect("sps must parse");
        let fps = sps.fps.expect("VUI timing info");
        assert_eq!((fps.num, fps.den), (25, 1));
        assert_eq!(
            sps.max_num_reorder_frames,
            Some(2),
            "VUI bitstream restriction must be parsed through optional HRD fields"
        );
    }
}
