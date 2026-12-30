//! ffmpeg producer supervision.
//!
//! One producer corresponds to one source attempt. ffmpeg writes MPEG-TS
//! segments plus a live M3U8 manifest into an attempt directory. This module
//! watches that manifest, forwards completed segment metadata to the channel
//! actor and logs every stderr line instead of sending it to `/dev/null`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::{Settings, TranscodeMode};
use crate::domain::source::{CandidateSource, SourceMetadata};

/// Video encoder selected for normalize/transcode output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    Qsv,
    Libx264,
}

impl EncoderKind {
    /// Returns the ffmpeg encoder name.
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Qsv => "h264_qsv",
            Self::Libx264 => "libx264",
        }
    }
}

/// Concrete normalize pipeline chosen after the startup smoke tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizePipeline {
    /// QSV hardware decode + hardware VPP framerate/format conversion + QSV encode.
    QsvHardwareDecode,
    /// Compatibility path: CPU decode + QSV encode.
    QsvCpuDecode,
    /// Universal fallback: CPU decode + libx264 encode.
    Libx264,
}

impl NormalizePipeline {
    /// Returns the encoder used by this pipeline.
    pub fn encoder_kind(self) -> EncoderKind {
        match self {
            Self::QsvHardwareDecode | Self::QsvCpuDecode => EncoderKind::Qsv,
            Self::Libx264 => EncoderKind::Libx264,
        }
    }

    /// Returns the ffmpeg encoder name.
    pub fn ffmpeg_name(self) -> &'static str {
        self.encoder_kind().ffmpeg_name()
    }

    /// Returns the stable structured-log/API name of the pipeline.
    pub fn pipeline_name(self) -> &'static str {
        match self {
            Self::QsvHardwareDecode => "qsv_hw_decode",
            Self::QsvCpuDecode => "qsv_cpu_decode",
            Self::Libx264 => "libx264",
        }
    }

    /// Returns true when decode and rate/format conversion happen on QSV frames.
    pub fn hardware_decode(self) -> bool {
        matches!(self, Self::QsvHardwareDecode)
    }

    /// Returns the next compatible fallback when a per-source attempt fails.
    pub fn fallback(self) -> Option<Self> {
        match self {
            Self::QsvHardwareDecode => Some(Self::QsvCpuDecode),
            Self::QsvCpuDecode | Self::Libx264 => None,
        }
    }
}

/// Per-channel decision for video handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoStrategy {
    /// Stream-copy the video and only normalize audio to AAC stereo.
    Copy,
    /// Decode and re-encode video to a uniform H.264/AAC output.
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

/// Per-channel video strategy and concrete normalize pipeline for one spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProducerProfile {
    pub video_strategy: VideoStrategy,
    pub normalize_pipeline: NormalizePipeline,
}

/// Resolves a channel's video strategy conservatively.
///
/// `Copy` and `Normalize` are explicit operator overrides. `Auto` only copies
/// when every candidate has complete, uniform H.264 codec/resolution/fps
/// metadata; any missing or conflicting field falls back to normalize.
pub fn resolve_video_strategy(
    mode: TranscodeMode,
    candidates: &[CandidateSource],
) -> VideoStrategy {
    match mode {
        TranscodeMode::Copy => VideoStrategy::Copy,
        TranscodeMode::Normalize => VideoStrategy::Normalize,
        TranscodeMode::Auto if auto_copy_is_safe(candidates) => VideoStrategy::Copy,
        TranscodeMode::Auto => VideoStrategy::Normalize,
    }
}

fn auto_copy_is_safe(candidates: &[CandidateSource]) -> bool {
    let Some((first_codec, first_width, first_height, first_fps)) = candidates
        .first()
        .and_then(|candidate| copy_signature(&candidate.metadata))
    else {
        return false;
    };
    candidates.iter().all(|candidate| {
        copy_signature(&candidate.metadata).is_some_and(|(codec, width, height, fps)| {
            codec == first_codec
                && width == first_width
                && height == first_height
                && (fps - first_fps).abs() <= 0.01
        })
    })
}

fn copy_signature(metadata: &SourceMetadata) -> Option<(String, u32, u32, f64)> {
    if !metadata.has_complete_video_info() {
        return None;
    }
    let codec = metadata.canonical_video_codec()?;
    if codec != "h264" {
        return None;
    }
    Some((codec, metadata.width?, metadata.height?, metadata.fps?))
}

/// Immutable settings shared by every producer.
#[derive(Debug, Clone)]
pub struct ProducerConfig {
    pub ffmpeg_path: PathBuf,
    pub segment_seconds: f64,
    pub input_realtime: bool,
    pub transcode_mode: TranscodeMode,
    pub normalize_pipeline: NormalizePipeline,
    pub poll_interval: Duration,
    pub runtime_dir: PathBuf,
}

impl ProducerConfig {
    /// Builds producer settings from the loaded service settings.
    pub fn from_settings(settings: &Settings, runtime_dir: PathBuf) -> Self {
        Self {
            ffmpeg_path: settings.ffmpeg_path.clone(),
            segment_seconds: settings.segment_seconds,
            input_realtime: settings.input_realtime,
            transcode_mode: settings.transcode_mode,
            normalize_pipeline: NormalizePipeline::Libx264,
            poll_interval: Duration::from_millis(settings.poll_interval_ms),
            runtime_dir,
        }
    }
}

/// Events sent from a producer supervisor to its channel actor.
#[derive(Debug)]
pub enum ProducerEvent {
    Started {
        generation: u64,
        pid: Option<u32>,
    },
    SegmentReady {
        generation: u64,
        path: PathBuf,
        duration: f64,
        bytes: u64,
        completed_at: Instant,
    },
    Progress {
        generation: u64,
        out_time_us: i64,
    },
    Error {
        generation: u64,
        immediate: bool,
        message: String,
    },
    PipelineError {
        generation: u64,
        message: String,
    },
    Exited {
        generation: u64,
        success: bool,
        code: Option<i32>,
        last_stderr: Vec<String>,
    },
    Stopped {
        generation: u64,
    },
}

/// Handle to a running producer task. Dropping it cancels and aborts the task;
/// normal stops call [`ProducerHandle::cancel`] and retain the handle until
/// [`ProducerHandle::is_finished`] becomes true so ffmpeg gets a TERM grace
/// period before KILL.
#[derive(Debug)]
pub struct ProducerHandle {
    generation: u64,
    cancel: CancellationToken,
    join: Option<JoinHandle<()>>,
}

impl ProducerHandle {
    /// Returns the generation associated with this producer.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Requests a graceful process-group termination.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Returns true once the supervisor task has finished.
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for ProducerHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

/// Chooses a working normalize pipeline. QSV is only considered on Linux and
/// requires a real QSV encode smoke test; hardware decode is enabled only when
/// a second smoke test decodes QSV-generated H.264 through the same hardware
/// VPP/rate-conversion path.
pub async fn detect_normalize_pipeline(settings: &Settings) -> NormalizePipeline {
    if !cfg!(target_os = "linux") || settings.transcode_mode == TranscodeMode::Copy {
        debug!(
            encoder = "libx264",
            pipeline = "libx264",
            "normalize pipeline selected"
        );
        return NormalizePipeline::Libx264;
    }

    let Some(encoded_sample) = qsv_encode_smoke(&settings.ffmpeg_path).await else {
        warn!(
            encoder = "libx264",
            "h264_qsv unavailable or failed encode smoke test; falling back"
        );
        return NormalizePipeline::Libx264;
    };

    if settings.qsv_hw_decode {
        if qsv_decode_smoke(&settings.ffmpeg_path, &encoded_sample).await {
            info!(
                encoder = "h264_qsv",
                pipeline = "qsv_hw_decode",
                hardware_decode = true,
                filter = "vpp_qsv",
                "normalize pipeline selected after decode+encode smoke test"
            );
            return NormalizePipeline::QsvHardwareDecode;
        }
        warn!(
            encoder = "h264_qsv",
            pipeline = "qsv_cpu_decode",
            hardware_decode = false,
            "QSV hardware decode smoke test failed; using CPU decode + QSV encode"
        );
    } else {
        info!(
            encoder = "h264_qsv",
            pipeline = "qsv_cpu_decode",
            hardware_decode = false,
            "QSV hardware decode disabled by configuration; using CPU decode + QSV encode"
        );
    }
    NormalizePipeline::QsvCpuDecode
}

async fn qsv_encode_smoke(ffmpeg_path: &Path) -> Option<Vec<u8>> {
    let encoders = match tokio::time::timeout(
        Duration::from_secs(4),
        Command::new(ffmpeg_path)
            .args(["-hide_banner", "-encoders"])
            .output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            warn!(%error, "failed to query ffmpeg encoders for QSV");
            return None;
        }
        Err(_) => {
            warn!("timed out querying ffmpeg encoders for QSV");
            return None;
        }
    };
    let listing = String::from_utf8_lossy(&encoders.stdout);
    if !encoders.status.success() || !listing.contains("h264_qsv") {
        return None;
    }

    let smoke = Command::new(ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-init_hw_device",
            "qsv=hw",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:r=25:d=0.4",
            "-vf",
            "format=nv12,hwupload=extra_hw_frames=64",
            "-frames:v",
            "2",
            "-c:v",
            "h264_qsv",
            "-g",
            "25",
            "-bf",
            "0",
            "-forced_idr",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(5), smoke).await {
        Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => {
            Some(output.stdout)
        }
        _ => None,
    }
}

async fn qsv_decode_smoke(ffmpeg_path: &Path, sample: &[u8]) -> bool {
    let attempt = async {
        let mut child = Command::new(ffmpeg_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-init_hw_device",
                "qsv=hw",
                "-hwaccel",
                "qsv",
                "-hwaccel_output_format",
                "qsv",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-vf",
                "vpp_qsv=framerate=25:format=nv12",
                "-c:v",
                "h264_qsv",
                "-g",
                "25",
                "-bf",
                "0",
                "-forced_idr",
                "1",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "missing qsv smoke stdin")
        })?;
        stdin.write_all(sample).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        Ok::<bool, std::io::Error>(output.status.success())
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), attempt).await,
        Ok(Ok(true))
    )
}

/// Spawns one ffmpeg producer and its manifest/stderr/progress supervisors.
pub fn spawn_producer(
    generation: u64,
    channel_key: &str,
    source_index: usize,
    source: &CandidateSource,
    config: &ProducerConfig,
    profile: ProducerProfile,
    event_tx: mpsc::Sender<ProducerEvent>,
) -> ProducerHandle {
    let cancel = CancellationToken::new();
    let handle_cancel = cancel.clone();
    let channel_key = channel_key.to_string();
    let config = config.clone();
    let source = source.clone();
    let join = tokio::spawn(async move {
        run_producer(
            generation,
            &channel_key,
            source_index,
            &source,
            &config,
            profile,
            event_tx,
            handle_cancel,
        )
        .await;
    });
    ProducerHandle {
        generation,
        cancel,
        join: Some(join),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_producer(
    generation: u64,
    channel_key: &str,
    source_index: usize,
    source: &CandidateSource,
    config: &ProducerConfig,
    profile: ProducerProfile,
    event_tx: mpsc::Sender<ProducerEvent>,
    cancel: CancellationToken,
) {
    let attempt_dir = config
        .runtime_dir
        .join("hls")
        .join(channel_key)
        .join(format!("attempt-{generation}-source-{source_index}"));
    if let Err(error) = tokio::fs::create_dir_all(&attempt_dir).await {
        let message = format!(
            "cannot create producer directory {}: {error}",
            attempt_dir.display()
        );
        let _ = event_tx
            .send(ProducerEvent::Exited {
                generation,
                success: false,
                code: None,
                last_stderr: vec![message],
            })
            .await;
        return;
    }

    let list_path = attempt_dir.join("producer.m3u8");
    let segment_pattern = attempt_dir.join("seg-%06d.ts");
    let mut command = build_ffmpeg_command(source, config, profile, &list_path, &segment_pattern);

    #[cfg(unix)]
    command.process_group(0);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!(
                "failed to spawn ffmpeg {}: {error}",
                config.ffmpeg_path.display()
            );
            warn!(channel = %channel_key, generation, %error, "ffmpeg spawn failed");
            let _ = event_tx
                .send(ProducerEvent::Error {
                    generation,
                    immediate: false,
                    message: message.clone(),
                })
                .await;
            let _ = event_tx
                .send(ProducerEvent::Exited {
                    generation,
                    success: false,
                    code: None,
                    last_stderr: vec![message],
                })
                .await;
            return;
        }
    };

    let pid = child.id();
    let _ = event_tx
        .send(ProducerEvent::Started { generation, pid })
        .await;
    let mut process_guard = ProcessGroupGuard::new(pid);
    let recent_stderr: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));

    let stdout_task = child
        .stdout
        .take()
        .map(|stdout| spawn_progress_reader(stdout, generation, event_tx.clone()));
    let stderr_task = child.stderr.take().map(|stderr| {
        spawn_stderr_reader(
            stderr,
            channel_key.to_string(),
            generation,
            recent_stderr.clone(),
            event_tx.clone(),
        )
    });

    let mut seen_segments = 0_usize;
    let mut poll = tokio::time::interval(config.poll_interval);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    enum End {
        Cancelled,
        Exited(std::io::Result<std::process::ExitStatus>),
    }

    let end = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                terminate_process_group(&mut child, &mut process_guard).await;
                break End::Cancelled;
            }
            status = child.wait() => {
                poll_segment_list(
                    &list_path,
                    generation,
                    &mut seen_segments,
                    &event_tx,
                ).await;
                process_guard.disarm();
                break End::Exited(status);
            }
            _ = poll.tick() => {
                poll_segment_list(
                    &list_path,
                    generation,
                    &mut seen_segments,
                    &event_tx,
                ).await;
            }
        }
    };

    // Let the pipe readers drain final stderr/progress lines before the actor
    // is told the producer stopped. This is best-effort and bounded.
    finish_reader(stdout_task).await;
    finish_reader(stderr_task).await;

    match end {
        End::Cancelled => {
            let _ = event_tx.send(ProducerEvent::Stopped { generation }).await;
        }
        End::Exited(status) => {
            let (success, code) = match status {
                Ok(status) => (status.success(), status.code()),
                Err(_) => (false, None),
            };
            let last_stderr = snapshot_stderr(&recent_stderr);
            let _ = event_tx
                .send(ProducerEvent::Exited {
                    generation,
                    success,
                    code,
                    last_stderr,
                })
                .await;
        }
    }
}

async fn finish_reader(task: Option<JoinHandle<()>>) {
    let Some(mut task) = task else {
        return;
    };
    if tokio::time::timeout(Duration::from_millis(300), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

fn build_ffmpeg_command(
    source: &CandidateSource,
    config: &ProducerConfig,
    profile: ProducerProfile,
    list_path: &Path,
    segment_pattern: &Path,
) -> Command {
    let mut command = Command::new(&config.ffmpeg_path);
    command
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning")
        .arg("-nostdin")
        .arg("-y")
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats");

    if profile.video_strategy == VideoStrategy::Normalize
        && profile.normalize_pipeline.hardware_decode()
    {
        command
            .arg("-init_hw_device")
            .arg("qsv=hw")
            .arg("-hwaccel")
            .arg("qsv")
            .arg("-hwaccel_output_format")
            .arg("qsv");
    }
    if config.input_realtime {
        command.arg("-re");
    }
    if !source.headers.is_empty() {
        let mut headers = String::new();
        for (key, value) in &source.headers {
            headers.push_str(key);
            headers.push_str(": ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
        command.arg("-headers").arg(headers);
    }
    command.arg("-i").arg(&source.url);
    command.arg("-map").arg("0:v:0?").arg("-map").arg("0:a:0?");

    let gop = (config.segment_seconds * 25.0).round().max(1.0) as u32;
    let force_key_frames = format!("expr:gte(t,n_forced*{:.3})", config.segment_seconds);
    match profile.video_strategy {
        VideoStrategy::Copy => {
            command
                .arg("-c:v")
                .arg("copy")
                .arg("-bsf:v")
                .arg("dump_extra");
        }
        VideoStrategy::Normalize => match profile.normalize_pipeline {
            NormalizePipeline::QsvHardwareDecode => {
                command
                    .arg("-vf")
                    .arg("vpp_qsv=framerate=25:format=nv12")
                    .arg("-c:v")
                    .arg("h264_qsv")
                    .arg("-g")
                    .arg(gop.to_string())
                    .arg("-bf")
                    .arg("0")
                    .arg("-forced_idr")
                    .arg("1")
                    .arg("-force_key_frames")
                    .arg(&force_key_frames);
            }
            NormalizePipeline::QsvCpuDecode => {
                command
                    .arg("-c:v")
                    .arg("h264_qsv")
                    .arg("-g")
                    .arg(gop.to_string())
                    .arg("-bf")
                    .arg("0")
                    .arg("-forced_idr")
                    .arg("1")
                    .arg("-r")
                    .arg("25")
                    .arg("-force_key_frames")
                    .arg(&force_key_frames);
            }
            NormalizePipeline::Libx264 => {
                command
                    .arg("-c:v")
                    .arg("libx264")
                    .arg("-preset")
                    .arg("veryfast")
                    .arg("-tune")
                    .arg("zerolatency")
                    .arg("-pix_fmt")
                    .arg("yuv420p")
                    .arg("-g")
                    .arg(gop.to_string())
                    .arg("-keyint_min")
                    .arg(gop.to_string())
                    .arg("-sc_threshold")
                    .arg("0")
                    .arg("-bf")
                    .arg("0")
                    .arg("-r")
                    .arg("25")
                    .arg("-force_key_frames")
                    .arg(&force_key_frames);
            }
        },
    }

    command
        .arg("-c:a")
        .arg("aac")
        .arg("-b:a")
        .arg("128k")
        .arg("-ac")
        .arg("2")
        .arg("-max_muxing_queue_size")
        .arg("2048")
        .arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(format!("{:.6}", config.segment_seconds))
        .arg("-segment_time_delta")
        .arg("0.05")
        .arg("-segment_format")
        .arg("mpegts")
        .arg("-reset_timestamps")
        .arg("1")
        .arg("-segment_list")
        .arg(list_path)
        .arg("-segment_list_type")
        .arg("m3u8")
        .arg("-segment_list_flags")
        .arg("+live")
        .arg("-segment_list_size")
        .arg("0")
        .arg("-segment_start_number")
        .arg("0")
        .arg(segment_pattern);
    command
}

fn spawn_progress_reader(
    stdout: tokio::process::ChildStdout,
    generation: u64,
    event_tx: mpsc::Sender<ProducerEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout).lines();
        let mut last_out_time = -1_i64;
        // Keep draining stdout until ffmpeg closes it. The process supervisor
        // terminates ffmpeg first, so this avoids closing the progress pipe
        // early (which makes ffmpeg log a broken-pipe warning on idle stop).
        while let Ok(Some(line)) = reader.next_line().await {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() != "out_time_us" {
                continue;
            }
            let Ok(out_time_us) = value.trim().parse::<i64>() else {
                continue;
            };
            if out_time_us > last_out_time {
                last_out_time = out_time_us;
                if event_tx
                    .send(ProducerEvent::Progress {
                        generation,
                        out_time_us,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    })
}

fn spawn_stderr_reader(
    stderr: tokio::process::ChildStderr,
    channel_key: String,
    generation: u64,
    recent_stderr: Arc<Mutex<VecDeque<String>>>,
    event_tx: mpsc::Sender<ProducerEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut reported_immediate_error = false;
        let mut reported_pipeline_error = false;
        while let Ok(Some(line)) = reader.next_line().await {
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            {
                let mut recent = recent_stderr
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                recent.push_back(line.clone());
                while recent.len() > 16 {
                    recent.pop_front();
                }
            }
            if is_error_line(&line) {
                warn!(target: "iptv_rs::ffmpeg", channel = %channel_key, generation, stderr = %line, "ffmpeg stderr");
            } else {
                info!(target: "iptv_rs::ffmpeg", channel = %channel_key, generation, stderr = %line, "ffmpeg stderr");
            }

            if !reported_pipeline_error && is_qsv_hw_decode_error(&line) {
                reported_pipeline_error = true;
                if event_tx
                    .send(ProducerEvent::PipelineError {
                        generation,
                        message: line.clone(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            if let Some(immediate) = classify_error(&line) {
                if !immediate || !reported_immediate_error {
                    reported_immediate_error |= immediate;
                    if event_tx
                        .send(ProducerEvent::Error {
                            generation,
                            immediate,
                            message: line.clone(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    })
}

fn is_qsv_hw_decode_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let qsv_decoder_context =
        lower.contains("qsv") || lower.contains("dec:h264_qsv") || lower.contains("dec:hevc_qsv");
    qsv_decoder_context
        && (lower.contains("error submitting packet to decoder")
            || lower.contains("error querying io surface")
            || lower.contains("video_get_buffer")
            || lower.contains("error initializing a qsv decoder")
            || lower.contains("decoding error")
            || lower.contains("failed setup for format qsv")
            || lower.contains("hwaccel format not supported"))
}

fn classify_error(line: &str) -> Option<bool> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("server returned 4")
        || lower.contains("server returned 5")
        || lower.contains("http error 4")
        || lower.contains("http error 5")
    {
        return Some(true);
    }
    if lower.contains("error opening input")
        || lower.contains("invalid data found when processing input")
        || lower.contains("connection refused")
        || lower.contains("no such file or directory")
        || lower.contains("failed to open")
    {
        return Some(false);
    }
    None
}

fn is_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error") || lower.contains("failed") || lower.contains("invalid")
}

fn snapshot_stderr(recent: &Arc<Mutex<VecDeque<String>>>) -> Vec<String> {
    recent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

async fn poll_segment_list(
    list_path: &Path,
    generation: u64,
    seen: &mut usize,
    event_tx: &mpsc::Sender<ProducerEvent>,
) {
    let Ok(contents) = tokio::fs::read_to_string(list_path).await else {
        return;
    };
    let parsed = parse_segment_list(&contents);
    if parsed.len() <= *seen {
        return;
    }
    for (index, (duration, filename)) in parsed.into_iter().enumerate().skip(*seen) {
        let safe_name = Path::new(&filename)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if safe_name.is_empty() {
            continue;
        }
        let path = list_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(safe_name);
        let Ok(metadata) = tokio::fs::metadata(&path).await else {
            break;
        };
        if metadata.len() == 0 {
            break;
        }
        if event_tx
            .send(ProducerEvent::SegmentReady {
                generation,
                path,
                duration,
                bytes: metadata.len(),
                completed_at: Instant::now(),
            })
            .await
            .is_err()
        {
            return;
        }
        *seen = index + 1;
    }
}

fn parse_segment_list(contents: &str) -> Vec<(f64, String)> {
    let mut segments = Vec::new();
    let mut pending_duration = None;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let duration = rest
                .split_once(',')
                .map_or(rest, |(duration, _)| duration)
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            pending_duration = Some(duration);
        } else if line.starts_with('#') {
            continue;
        } else if let Some(duration) = pending_duration.take() {
            segments.push((duration, line.to_string()));
        }
    }
    segments
}

#[cfg(unix)]
struct ProcessGroupGuard {
    pid: Option<i32>,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pid: pid.and_then(|pid| i32::try_from(pid).ok()),
        }
    }

    fn signal(&self, signal: i32) {
        if let Some(pid) = self.pid {
            // SAFETY: the producer was spawned with process_group(0), so -pid
            // names its own process group. ESRCH/EPERM are ignored on teardown.
            unsafe {
                libc::kill(-pid, signal);
            }
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            // SAFETY: this guard owns the process group until it is disarmed.
            // SIGKILL is used only as a last-resort guard on task/runtime drop.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
struct ProcessGroupGuard;

#[cfg(not(unix))]
impl ProcessGroupGuard {
    fn new(_pid: Option<u32>) -> Self {
        Self
    }

    fn signal(&self, _signal: i32) {}

    fn disarm(&mut self) {}
}

async fn terminate_process_group(child: &mut Child, guard: &mut ProcessGroupGuard) {
    guard.signal(libc_sigterm());
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(_) => {
            guard.disarm();
        }
        Err(_) => {
            guard.signal(libc_sigkill());
            let _ = child.wait().await;
            guard.disarm();
        }
    }
}

#[cfg(unix)]
fn libc_sigterm() -> i32 {
    libc::SIGTERM
}

#[cfg(not(unix))]
fn libc_sigterm() -> i32 {
    0
}

#[cfg(unix)]
fn libc_sigkill() -> i32 {
    libc::SIGKILL
}

#[cfg(not(unix))]
fn libc_sigkill() -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{
        NormalizePipeline, ProducerConfig, ProducerProfile, VideoStrategy, build_ffmpeg_command,
        is_qsv_hw_decode_error, parse_segment_list, resolve_video_strategy,
    };
    use crate::config::TranscodeMode;
    use crate::domain::source::{CandidateSource, SourceMetadata, SourceOrigin};

    fn candidate(id: &str, metadata: SourceMetadata) -> CandidateSource {
        CandidateSource {
            id: id.to_string(),
            url: format!("http://example.com/{id}.m3u8"),
            headers: BTreeMap::new(),
            origin: SourceOrigin::Subscribe,
            metadata,
        }
    }

    fn h264_metadata(width: u32, height: u32, fps: f64) -> SourceMetadata {
        SourceMetadata {
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
            width: Some(width),
            height: Some(height),
            fps: Some(fps),
        }
    }

    fn producer_config() -> ProducerConfig {
        ProducerConfig {
            ffmpeg_path: PathBuf::from("ffmpeg"),
            segment_seconds: 3.0,
            input_realtime: false,
            transcode_mode: TranscodeMode::Normalize,
            normalize_pipeline: NormalizePipeline::QsvHardwareDecode,
            poll_interval: Duration::from_millis(100),
            runtime_dir: PathBuf::from("/tmp/iptv-rs-test"),
        }
    }

    fn command_args(strategy: VideoStrategy, pipeline: NormalizePipeline) -> Vec<String> {
        let source = candidate("one", SourceMetadata::default());
        let config = producer_config();
        let command = build_ffmpeg_command(
            &source,
            &config,
            ProducerProfile {
                video_strategy: strategy,
                normalize_pipeline: pipeline,
            },
            std::path::Path::new("/tmp/list.m3u8"),
            std::path::Path::new("/tmp/seg-%06d.ts"),
        );
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
    }

    #[test]
    fn parses_live_ffmpeg_segment_list() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.021333,\nseg-000000.ts\n#EXTINF:1.000000,\nseg-000001.ts\n";
        let parsed = parse_segment_list(text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].1, "seg-000000.ts");
        assert!((parsed[0].0 - 1.021333).abs() < 1e-9);
    }

    #[test]
    fn auto_copy_requires_complete_uniform_h264_metadata() {
        let candidates = vec![
            candidate("a", h264_metadata(1920, 1080, 25.0)),
            candidate("b", h264_metadata(1920, 1080, 25.0)),
        ];
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Auto, &candidates),
            VideoStrategy::Copy
        );

        let mut mixed_resolution = candidates.clone();
        mixed_resolution[1].metadata = h264_metadata(1280, 720, 25.0);
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Auto, &mixed_resolution),
            VideoStrategy::Normalize
        );

        let mut missing = candidates.clone();
        missing[1].metadata.video_codec = None;
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Auto, &missing),
            VideoStrategy::Normalize
        );

        let mut hevc = candidates;
        hevc[1].metadata.video_codec = Some("hevc".to_string());
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Auto, &hevc),
            VideoStrategy::Normalize
        );
    }

    #[test]
    fn explicit_copy_and_normalize_modes_override_metadata() {
        let missing = vec![candidate("a", SourceMetadata::default())];
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Copy, &missing),
            VideoStrategy::Copy
        );
        let uniform = vec![
            candidate("a", h264_metadata(1920, 1080, 25.0)),
            candidate("b", h264_metadata(1920, 1080, 25.0)),
        ];
        assert_eq!(
            resolve_video_strategy(TranscodeMode::Normalize, &uniform),
            VideoStrategy::Normalize
        );
    }

    #[test]
    fn qsv_hardware_decode_uses_vpp_and_keeps_three_second_keyframes() {
        let args = command_args(
            VideoStrategy::Normalize,
            NormalizePipeline::QsvHardwareDecode,
        );
        assert_eq!(value_after(&args, "-init_hw_device"), Some("qsv=hw"));
        assert_eq!(value_after(&args, "-hwaccel"), Some("qsv"));
        assert_eq!(value_after(&args, "-hwaccel_output_format"), Some("qsv"));
        assert_eq!(
            value_after(&args, "-vf"),
            Some("vpp_qsv=framerate=25:format=nv12")
        );
        assert_eq!(value_after(&args, "-c:v"), Some("h264_qsv"));
        assert_eq!(value_after(&args, "-g"), Some("75"));
        assert_eq!(value_after(&args, "-bf"), Some("0"));
        assert_eq!(value_after(&args, "-forced_idr"), Some("1"));
        assert_eq!(
            value_after(&args, "-force_key_frames"),
            Some("expr:gte(t,n_forced*3.000)")
        );
        assert!(
            args.iter().position(|arg| arg == "-init_hw_device")
                < args.iter().position(|arg| arg == "-i"),
            "hardware device must be initialized before the input: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == "-r"),
            "unexpected -r: {args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("hwdownload") || arg.contains("scale")),
            "hardware frames must not drop to CPU filters: {args:?}"
        );
    }

    #[test]
    fn recognizes_qsv_hardware_decode_failures_without_matching_encoder_warnings() {
        assert!(is_qsv_hw_decode_error(
            "[h264_qsv] Error querying IO surface: unsupported (-3)"
        ));
        assert!(is_qsv_hw_decode_error(
            "[vist#0:0/h264] [dec:h264_qsv] Error submitting packet to decoder: Function not implemented"
        ));
        assert!(is_qsv_hw_decode_error(
            "[h264_qsv] video_get_buffer: image parameters invalid"
        ));
        assert!(!is_qsv_hw_decode_error(
            "[h264_qsv] Warning during encoding: incompatible video parameters (5)"
        ));
        assert!(!is_qsv_hw_decode_error(
            "[vist#0:0/aac] Error submitting packet to decoder: Invalid data found"
        ));
    }

    #[test]
    fn qsv_cpu_decode_fallback_keeps_existing_software_rate_conversion() {
        let args = command_args(VideoStrategy::Normalize, NormalizePipeline::QsvCpuDecode);
        assert!(!args.iter().any(|arg| arg == "-hwaccel"));
        assert_eq!(value_after(&args, "-c:v"), Some("h264_qsv"));
        assert_eq!(value_after(&args, "-r"), Some("25"));
        assert_eq!(
            value_after(&args, "-force_key_frames"),
            Some("expr:gte(t,n_forced*3.000)")
        );
    }
}
