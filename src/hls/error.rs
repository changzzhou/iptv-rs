//! Structured upstream/local error classification, retry policy and a small
//! independent HTTP/HLS probe.
//!
//! ffmpeg stderr is only used for local pipeline/TS/codec diagnostics. It is
//! never parsed for an HTTP status code: when ffmpeg reports an upstream HTTP
//! failure we classify it as [`ErrorClass::UpstreamHttp`] and, if a decision
//! needs the real status, run the independent reqwest probe in this module.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Stable error class shared by producer events, actor decisions, logs and
/// runtime snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// The independent HTTP probe observed a concrete upstream status code.
    Http {
        status: u16,
    },
    /// ffmpeg reported an upstream HTTP error but the status is not guessed
    /// from stderr; a probe is needed to learn the real status.
    UpstreamHttp,
    ConnectTimeout,
    ReadTimeout,
    Dns,
    Tls,
    ConnectionReset,
    PartialSegment,
    InvalidPlaylist,
    InvalidTs,
    UnsupportedCodec,
    TooManyRedirects,
    UpstreamEof,
    RateLimited,
    ProbeFailed,
    LocalPipeline,
    LocalSpawn,
    Unknown,
}

/// Action recommended by the error action matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    /// Local pipeline/spawn fault: retry the same source with a pipeline
    /// fallback (copy->normalize or QSV->CPU). Never counted against source
    /// health.
    LocalFallback,
    /// Transient upstream fault: retry the same source within the recovery
    /// deadline before switching.
    RetrySameSource,
    /// Permanent upstream/HTTP failure: switch source immediately.
    SwitchSource,
    /// HLS/TS/codec problem: run local fallback or an independent probe, then
    /// switch if the fallback cannot recover.
    ProbeAndSwitch,
    /// Session cannot continue with the current output fingerprint.
    EndSession,
}

impl ErrorClass {
    /// Returns the stable string representation used in logs, APIs and switch
    /// reasons.
    pub fn as_str(&self) -> String {
        self.to_string()
    }

    /// Classifies an HTTP status code using the error matrix.
    pub fn from_http_status(status: u16) -> Self {
        match status {
            429 => Self::RateLimited,
            400 | 401 | 403 | 404 | 405 | 410 => Self::Http { status },
            500..=599 => Self::Http { status },
            _ => Self::Http { status },
        }
    }

    /// True for local pipeline/spawn failures. These must never be counted
    /// against source health or trigger a source-cooldown record.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::LocalPipeline | Self::LocalSpawn)
    }

    /// True for transient failures that are worth retrying on the same source.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http { status } => *status == 408 || *status == 429 || *status >= 500,
            Self::ConnectTimeout
            | Self::ReadTimeout
            | Self::Dns
            | Self::ConnectionReset
            | Self::PartialSegment
            | Self::UpstreamEof
            | Self::RateLimited
            | Self::UpstreamHttp
            | Self::Unknown => true,
            Self::Tls
            | Self::InvalidPlaylist
            | Self::InvalidTs
            | Self::UnsupportedCodec
            | Self::TooManyRedirects
            | Self::ProbeFailed
            | Self::LocalPipeline
            | Self::LocalSpawn => false,
        }
    }

    /// True for permanent HTTP/protocol failures that should switch source
    /// without spending the same-source retry budget.
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Http { status } => {
                matches!(*status, 400 | 401 | 403 | 404 | 405 | 410)
            }
            Self::Tls | Self::TooManyRedirects => true,
            _ => false,
        }
    }

    /// True when the error should be evaluated immediately instead of waiting
    /// for two generic error lines.
    pub fn is_immediate(&self) -> bool {
        !matches!(
            self,
            Self::ConnectTimeout
                | Self::ReadTimeout
                | Self::ConnectionReset
                | Self::UpstreamEof
                | Self::Unknown
        )
    }

    /// Returns the action matrix entry for this error class.
    pub fn action(&self) -> ErrorAction {
        match self {
            Self::LocalPipeline | Self::LocalSpawn => ErrorAction::LocalFallback,
            Self::ConnectTimeout
            | Self::ReadTimeout
            | Self::Dns
            | Self::ConnectionReset
            | Self::PartialSegment
            | Self::UpstreamEof
            | Self::RateLimited
            | Self::UpstreamHttp
            | Self::Unknown => ErrorAction::RetrySameSource,
            Self::Http { status } if *status == 429 || *status >= 500 => {
                ErrorAction::RetrySameSource
            }
            Self::Http { .. } | Self::Tls | Self::TooManyRedirects | Self::ProbeFailed => {
                ErrorAction::SwitchSource
            }
            Self::InvalidPlaylist | Self::InvalidTs | Self::UnsupportedCodec => {
                ErrorAction::ProbeAndSwitch
            }
        }
    }
}

impl fmt::Display for ErrorClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status } => write!(formatter, "http_{status}"),
            Self::UpstreamHttp => formatter.write_str("upstream_http"),
            Self::ConnectTimeout => formatter.write_str("connect_timeout"),
            Self::ReadTimeout => formatter.write_str("read_timeout"),
            Self::Dns => formatter.write_str("dns"),
            Self::Tls => formatter.write_str("tls"),
            Self::ConnectionReset => formatter.write_str("connection_reset"),
            Self::PartialSegment => formatter.write_str("partial_segment"),
            Self::InvalidPlaylist => formatter.write_str("invalid_playlist"),
            Self::InvalidTs => formatter.write_str("invalid_ts"),
            Self::UnsupportedCodec => formatter.write_str("unsupported_codec"),
            Self::TooManyRedirects => formatter.write_str("too_many_redirects"),
            Self::UpstreamEof => formatter.write_str("upstream_eof"),
            Self::RateLimited => formatter.write_str("rate_limited"),
            Self::ProbeFailed => formatter.write_str("probe_failed"),
            Self::LocalPipeline => formatter.write_str("local_pipeline"),
            Self::LocalSpawn => formatter.write_str("local_spawn"),
            Self::Unknown => formatter.write_str("unknown"),
        }
    }
}

/// Classifies a single ffmpeg stderr line into a structured error class.
///
/// HTTP failures reported by ffmpeg are *not* parsed for a status code; they
/// map to [`ErrorClass::UpstreamHttp`] and require an independent probe.
pub fn classify_ffmpeg_line(line: &str) -> Option<ErrorClass> {
    let lower = line.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return None;
    }

    // Local pipeline/disk/encoder diagnostics.
    if lower.contains("no space left on device")
        || lower.contains("read-only file system")
        || lower.contains("disk quota")
        || lower.contains("could not open output")
        || lower.contains("error opening output")
        || lower.contains("failed to open output")
        || lower.contains("could not write header")
        || lower.contains("muxer")
        || lower.contains("unknown encoder")
        || lower.contains("encoder not found")
        || lower.contains("error initializing a qsv")
        || lower.contains("error querying io surface")
        || lower.contains("error submitting packet to decoder")
        || lower.contains("video_get_buffer")
        || lower.contains("failed setup for format qsv")
        || lower.contains("hwaccel format not supported")
        || lower.contains("cannot create producer directory")
        || lower.contains("device creation failed")
        || lower.contains("permission denied")
    {
        return Some(ErrorClass::LocalPipeline);
    }

    // ffmpeg reports HTTP failures with a status but we deliberately do not
    // trust/parse the number from stderr.
    if lower.contains("server returned")
        || lower.contains("http error")
        || lower.contains("http error 4")
        || lower.contains("http error 5")
        || lower.contains("av_http")
    {
        return Some(ErrorClass::UpstreamHttp);
    }
    if lower.contains("too many redirects") {
        return Some(ErrorClass::TooManyRedirects);
    }
    if lower.contains("ssl") || lower.contains("tls") || lower.contains("certificate") {
        return Some(ErrorClass::Tls);
    }
    if lower.contains("failed to resolve hostname")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("could not resolve host")
    {
        return Some(ErrorClass::Dns);
    }
    if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("network is unreachable")
        || lower.contains("no route to host")
    {
        return Some(ErrorClass::ConnectionReset);
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return Some(ErrorClass::ReadTimeout);
    }
    if lower.contains("invalid data found when processing input") {
        return Some(ErrorClass::InvalidTs);
    }
    if lower.contains("invalid playlist")
        || lower.contains("failed to parse playlist")
        || lower.contains("playlist")
        || (lower.contains("m3u8") && lower.contains("error"))
    {
        return Some(ErrorClass::InvalidPlaylist);
    }
    if lower.contains("unsupported codec")
        || lower.contains("decoder not found")
        || lower.contains("could not find codec parameters")
        || lower.contains("unknown decoder")
    {
        return Some(ErrorClass::UnsupportedCodec);
    }
    if lower.contains("end of file") || lower.contains("truncated") {
        return Some(ErrorClass::PartialSegment);
    }
    if lower.contains("failed to open") || lower.contains("error opening input") {
        return Some(ErrorClass::ConnectionReset);
    }
    None
}

/// Deterministic fast retry policy for same-source recovery.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub initial_ms: u64,
    pub multiplier: f64,
    pub max_ms: u64,
    pub jitter_pct: f64,
}

impl RetryPolicy {
    /// Creates a policy from settings values.
    pub fn new(initial_ms: u64, multiplier: f64, max_ms: u64, jitter_pct: f64) -> Self {
        Self {
            initial_ms,
            multiplier,
            max_ms,
            jitter_pct,
        }
    }

    /// Calculates the base (pre-jitter) delay in milliseconds for attempt
    /// `attempt` (1-based).
    pub fn base_delay_ms(&self, attempt: u32) -> u64 {
        let exponent = attempt.saturating_sub(1).min(30);
        let multiplier = self.multiplier.max(1.0).powi(exponent as i32);
        let delay = (self.initial_ms as f64) * multiplier;
        if !delay.is_finite() {
            return self.max_ms;
        }
        delay.round().clamp(0.0, self.max_ms as f64) as u64
    }

    /// Calculates the jittered delay in milliseconds for `attempt`, using the
    /// supplied deterministic unit sample in `[0, 1)`.
    pub fn delay_ms_with_sample(&self, attempt: u32, sample: f64) -> u64 {
        jittered_ms(self.base_delay_ms(attempt), self.jitter_pct, sample)
    }

    /// Calculates the jittered delay in milliseconds for `attempt`.
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        let sample = pseudo_random_unit(
            u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ unix_nanos(),
        );
        self.delay_ms_with_sample(attempt, sample)
    }

    /// Calculates the jittered delay for `attempt`.
    pub fn delay(&self, attempt: u32) -> Duration {
        Duration::from_millis(self.delay_ms(attempt))
    }
}

/// Exponential backoff policy for FailedIdle background recovery.
#[derive(Debug, Clone, Copy)]
pub struct FailedIdlePolicy {
    pub initial_seconds: f64,
    pub max_seconds: f64,
    pub jitter_pct: f64,
}

impl FailedIdlePolicy {
    /// Creates a policy from settings values.
    pub fn new(initial_seconds: f64, max_seconds: f64, jitter_pct: f64) -> Self {
        Self {
            initial_seconds,
            max_seconds,
            jitter_pct,
        }
    }

    /// True when background recovery is disabled (initial <= 0).
    pub fn is_disabled(&self) -> bool {
        !self.initial_seconds.is_finite() || self.initial_seconds <= 0.0
    }

    /// Calculates the base (pre-jitter) delay in seconds for `attempt`
    /// (1-based): `2s, 4s, 8s, ...` up to `max_seconds`.
    pub fn base_delay_seconds(&self, attempt: u32) -> f64 {
        if self.is_disabled() {
            return 0.0;
        }
        let exponent = attempt.saturating_sub(1).min(30);
        let delay = self.initial_seconds * 2_f64.powi(exponent as i32);
        if !delay.is_finite() {
            return self.max_seconds.max(0.0);
        }
        delay.min(self.max_seconds.max(0.0))
    }

    /// Calculates the jittered delay in seconds using a `[0, 1)` sample.
    pub fn delay_seconds_with_sample(&self, attempt: u32, sample: f64) -> f64 {
        if self.is_disabled() {
            return 0.0;
        }
        let base_ms = (self.base_delay_seconds(attempt) * 1000.0).max(0.0);
        jittered_ms(base_ms.round() as u64, self.jitter_pct, sample) as f64 / 1000.0
    }

    /// Calculates the jittered delay for `attempt`.
    pub fn delay(&self, attempt: u32) -> Duration {
        if self.is_disabled() {
            return Duration::ZERO;
        }
        let sample = pseudo_random_unit(
            u64::from(attempt).wrapping_mul(0xD1B5_4A32_D192_ED03) ^ unix_nanos(),
        );
        Duration::from_secs_f64(self.delay_seconds_with_sample(attempt, sample).max(0.0))
    }
}

/// Applies symmetric ±`jitter_pct` jitter to a base delay in milliseconds.
pub fn jittered_ms(base_ms: u64, jitter_pct: f64, sample: f64) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let pct = jitter_pct.clamp(0.0, 100.0) / 100.0;
    let unit = sample.clamp(0.0, 1.0);
    let factor = 1.0 + pct * (2.0 * unit - 1.0);
    ((base_ms as f64) * factor.max(0.0)).round() as u64
}

/// Deterministic pseudo-random unit sample in `[0, 1)`.
pub fn pseudo_random_unit(seed: u64) -> f64 {
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64)
}

/// Result of the independent HTTP/HLS classification probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpProbeResult {
    /// `None` means the probe observed a healthy HLS playlist response.
    pub class: Option<ErrorClass>,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<u64>,
    pub hls_playlist: bool,
}

impl HttpProbeResult {
    /// Returns a result for a healthy playlist response.
    pub fn healthy(status: u16) -> Self {
        Self {
            class: None,
            status: Some(status),
            retry_after_seconds: None,
            hls_playlist: true,
        }
    }

    /// Returns a result for a failed probe.
    pub fn failed(class: ErrorClass, status: Option<u16>) -> Self {
        Self {
            class: Some(class),
            status,
            retry_after_seconds: None,
            hls_playlist: false,
        }
    }
}

/// Maximum prefix read by the independent HTTP probe. A valid HLS playlist
/// starts with `#EXTM3U`; reading more than this cannot change the verdict and
/// would let an unbounded/chunked upstream grow memory.
pub const PROBE_PREFIX_MAX_BYTES: usize = 64 * 1024;

/// Error returned by the bounded streaming body reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LimitedBodyError {
    /// The response declared or streamed more than the hard byte cap.
    TooLarge,
    /// The deadline elapsed before the body completed.
    Timeout,
    /// The connection failed while reading.
    Transport,
}

/// Streams a response body into memory while enforcing a hard byte cap.
///
/// `Content-Length` is only an early-reject optimization: chunked responses or
/// responses without a length are capped while reading, so a hostile upstream
/// cannot make the relay allocate an unbounded body before checking the limit.
pub(crate) async fn read_response_limited(
    response: &mut reqwest::Response,
    max_bytes: usize,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u8>, LimitedBodyError> {
    let deadline = deadline.map(tokio::time::Instant::from_std);
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(LimitedBodyError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        let chunk = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, response.chunk()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(_)) => return Err(LimitedBodyError::Transport),
                Err(_) => return Err(LimitedBodyError::Timeout),
            },
            None => response
                .chunk()
                .await
                .map_err(|_| LimitedBodyError::Transport)?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }
        let next_len = body
            .len()
            .checked_add(chunk.len())
            .ok_or(LimitedBodyError::TooLarge)?;
        if next_len > max_bytes {
            return Err(LimitedBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn prefix_is_hls_playlist(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with("#EXTM3U")
}

/// Reads only a bounded prefix of a response to decide whether it starts with
/// `#EXTM3U`. The response is dropped as soon as the prefix is known (or the
/// prefix cap is reached), so chunked/long responses are never fully read.
async fn probe_prefix_is_hls_playlist(
    response: &mut reqwest::Response,
) -> Result<bool, LimitedBodyError> {
    let mut body = Vec::with_capacity(1024);
    loop {
        let chunk = response.chunk().await.map_err(|error| {
            if error.is_timeout() {
                LimitedBodyError::Timeout
            } else {
                LimitedBodyError::Transport
            }
        })?;
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }
        let remaining = PROBE_PREFIX_MAX_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if prefix_is_hls_playlist(&body) {
            return Ok(true);
        }
        if body.len() >= PROBE_PREFIX_MAX_BYTES {
            break;
        }
    }
    Ok(prefix_is_hls_playlist(&body))
}

/// Runs an independent HTTP/HLS classification probe against a candidate URL.
///
/// It never returns the URL or headers in the result, so callers cannot leak
/// credentials through errors or snapshots.
pub async fn probe_source_http(
    url: &str,
    headers: &BTreeMap<String, String>,
    timeout: Duration,
) -> HttpProbeResult {
    let client = match reqwest::Client::builder()
        .timeout(timeout.max(Duration::from_millis(100)))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
    {
        Ok(client) => client,
        Err(_) => return HttpProbeResult::failed(ErrorClass::ProbeFailed, None),
    };
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            if error.is_timeout() {
                if error.is_connect() {
                    return HttpProbeResult::failed(ErrorClass::ConnectTimeout, None);
                }
                return HttpProbeResult::failed(ErrorClass::ReadTimeout, None);
            }
            if error.is_connect() {
                let text = error.to_string().to_ascii_lowercase();
                if text.contains("dns") || text.contains("resolve") || text.contains("name") {
                    return HttpProbeResult::failed(ErrorClass::Dns, None);
                }
                if text.contains("tls") || text.contains("ssl") || text.contains("certificate") {
                    return HttpProbeResult::failed(ErrorClass::Tls, None);
                }
                return HttpProbeResult::failed(ErrorClass::ConnectionReset, None);
            }
            if error.is_redirect() {
                return HttpProbeResult::failed(ErrorClass::TooManyRedirects, None);
            }
            return HttpProbeResult::failed(ErrorClass::ConnectionReset, None);
        }
    };
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if (200..300).contains(&status) {
        // 200 without an HLS prefix is a fake-online/error page, not a healthy
        // source. Only a bounded prefix is read: never buffer the full body.
        let looks_like_hls = match probe_prefix_is_hls_playlist(&mut response).await {
            Ok(looks_like_hls) => looks_like_hls,
            Err(LimitedBodyError::Timeout) => {
                return HttpProbeResult::failed(ErrorClass::ReadTimeout, Some(status));
            }
            Err(LimitedBodyError::TooLarge | LimitedBodyError::Transport) => {
                return HttpProbeResult::failed(ErrorClass::ConnectionReset, Some(status));
            }
        };
        if looks_like_hls {
            return HttpProbeResult {
                class: None,
                status: Some(status),
                retry_after_seconds: None,
                hls_playlist: true,
            };
        }
        return HttpProbeResult {
            class: Some(ErrorClass::InvalidPlaylist),
            status: Some(status),
            retry_after_seconds: None,
            hls_playlist: false,
        };
    }
    if status == 429 {
        return HttpProbeResult {
            class: Some(ErrorClass::RateLimited),
            status: Some(status),
            retry_after_seconds: retry_after,
            hls_playlist: false,
        };
    }
    HttpProbeResult {
        class: Some(ErrorClass::from_http_status(status)),
        status: Some(status),
        retry_after_seconds: retry_after,
        hls_playlist: false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::{
        ErrorAction, ErrorClass, FailedIdlePolicy, RetryPolicy, classify_ffmpeg_line, jittered_ms,
    };

    #[test]
    fn stderr_classification_never_guesses_http_status() {
        assert_eq!(
            classify_ffmpeg_line(
                "http://example.com/live.m3u8: Server returned 503 Service Unavailable"
            ),
            Some(ErrorClass::UpstreamHttp)
        );
        assert_eq!(
            classify_ffmpeg_line("[http @ 0x1] HTTP error 404 Not Found"),
            Some(ErrorClass::UpstreamHttp)
        );
        assert_eq!(
            classify_ffmpeg_line("Connection reset by peer"),
            Some(ErrorClass::ConnectionReset)
        );
        assert_eq!(
            classify_ffmpeg_line("[h264_qsv] Error querying IO surface: unsupported (-3)"),
            Some(ErrorClass::LocalPipeline)
        );
        assert_eq!(
            classify_ffmpeg_line("No space left on device"),
            Some(ErrorClass::LocalPipeline)
        );
        assert_eq!(classify_ffmpeg_line("frame=  100 fps=25"), None);
    }

    #[test]
    fn error_action_matrix_matches_gate_a_contract() {
        assert_eq!(
            ErrorClass::LocalPipeline.action(),
            ErrorAction::LocalFallback
        );
        assert_eq!(ErrorClass::LocalSpawn.action(), ErrorAction::LocalFallback);
        assert_eq!(
            ErrorClass::ConnectionReset.action(),
            ErrorAction::RetrySameSource
        );
        assert_eq!(
            ErrorClass::Http { status: 503 }.action(),
            ErrorAction::RetrySameSource
        );
        assert_eq!(
            ErrorClass::Http { status: 404 }.action(),
            ErrorAction::SwitchSource
        );
        assert_eq!(ErrorClass::Tls.action(), ErrorAction::SwitchSource);
        assert_eq!(ErrorClass::InvalidTs.action(), ErrorAction::ProbeAndSwitch);
        assert_eq!(
            ErrorClass::UnsupportedCodec.action(),
            ErrorAction::ProbeAndSwitch
        );
        assert_eq!(ErrorClass::Unknown.action(), ErrorAction::RetrySameSource);
        assert!(ErrorClass::LocalPipeline.is_local());
        assert!(!ErrorClass::InvalidTs.is_local());
        assert!(!ErrorClass::Http { status: 404 }.is_retryable());
        assert!(ErrorClass::Http { status: 503 }.is_retryable());
        assert!(ErrorClass::UpstreamHttp.is_immediate());
        assert!(ErrorClass::InvalidTs.is_immediate());
    }

    #[test]
    fn retry_policy_follows_500_1000_2000_with_jitter_bounds() {
        let policy = RetryPolicy::new(500, 2.0, 4000, 20.0);
        assert_eq!(policy.base_delay_ms(1), 500);
        assert_eq!(policy.base_delay_ms(2), 1000);
        assert_eq!(policy.base_delay_ms(3), 2000);
        assert_eq!(policy.base_delay_ms(4), 4000);
        assert_eq!(policy.base_delay_ms(5), 4000);
        // Jitter is ±20%: 500ms => [400, 600].
        assert_eq!(policy.delay_ms_with_sample(1, 0.0), 400);
        assert_eq!(policy.delay_ms_with_sample(1, 0.5), 500);
        assert_eq!(policy.delay_ms_with_sample(1, 1.0 - f64::EPSILON), 600);
    }

    #[test]
    fn failed_idle_policy_doubles_to_300_seconds() {
        let policy = FailedIdlePolicy::new(2.0, 300.0, 20.0);
        assert_eq!(policy.base_delay_seconds(1), 2.0);
        assert_eq!(policy.base_delay_seconds(2), 4.0);
        assert_eq!(policy.base_delay_seconds(3), 8.0);
        assert_eq!(policy.base_delay_seconds(20), 300.0);
        assert_eq!(policy.delay_seconds_with_sample(1, 0.0), 1.6);
        assert_eq!(policy.delay_seconds_with_sample(1, 0.5), 2.0);
        assert!((policy.delay_seconds_with_sample(1, 0.999) - 2.4).abs() < 0.01);
        assert!(FailedIdlePolicy::new(0.0, 300.0, 20.0).is_disabled());
    }

    #[test]
    fn jitter_helper_is_bounded() {
        assert_eq!(jittered_ms(1000, 20.0, 0.0), 800);
        assert_eq!(jittered_ms(1000, 20.0, 1.0), 1200);
        assert_eq!(jittered_ms(0, 20.0, 0.5), 0);
    }

    async fn spawn_streaming_response(
        prefix: &'static [u8],
        total_body_bytes: usize,
        chunk_delay: Duration,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let written = Arc::new(AtomicU64::new(0));
        let written_task = written.clone();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nConnection: close\r\n\r\n";
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            written_task.fetch_add(header.len() as u64, Ordering::SeqCst);
            if socket.write_all(prefix).await.is_err() {
                return;
            }
            written_task.fetch_add(prefix.len() as u64, Ordering::SeqCst);
            let chunk = vec![b'x'; 64 * 1024];
            let mut sent = 0usize;
            while sent < total_body_bytes {
                if socket.write_all(&chunk).await.is_err() {
                    break;
                }
                written_task.fetch_add(chunk.len() as u64, Ordering::SeqCst);
                sent += chunk.len();
                if !chunk_delay.is_zero() {
                    tokio::time::sleep(chunk_delay).await;
                }
            }
        });
        (format!("http://{addr}/live.m3u8"), written, handle)
    }

    #[tokio::test]
    async fn probe_streams_only_a_bounded_prefix_for_chunked_huge_body() {
        use std::sync::atomic::Ordering;

        // 32 MiB at 5ms per 64 KiB chunk would take ~2.5s if fully read: the
        // probe must return as soon as `#EXTM3U` is seen and never read the
        // whole chunked/length-less response.
        let (url, written, server) =
            spawn_streaming_response(b"#EXTM3U\n", 32 * 1024 * 1024, Duration::from_millis(5))
                .await;
        let started = std::time::Instant::now();
        let result = super::probe_source_http(&url, &BTreeMap::new(), Duration::from_secs(5)).await;
        let elapsed = started.elapsed();
        server.abort();
        assert!(
            result.hls_playlist,
            "prefix must classify as HLS: {result:?}"
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "probe waited for the full chunked body: {elapsed:?}"
        );
        assert!(
            written.load(Ordering::SeqCst) < 8 * 1024 * 1024,
            "probe read too much of the chunked body: {} bytes",
            written.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn probe_rejects_non_playlist_chunked_body_after_prefix_cap() {
        use std::sync::atomic::Ordering;

        let (url, written, server) = spawn_streaming_response(
            b"<html>error page</html>\n",
            32 * 1024 * 1024,
            Duration::from_millis(5),
        )
        .await;
        let started = std::time::Instant::now();
        let result = super::probe_source_http(&url, &BTreeMap::new(), Duration::from_secs(5)).await;
        let elapsed = started.elapsed();
        server.abort();
        assert!(!result.hls_playlist);
        assert_eq!(result.class, Some(ErrorClass::InvalidPlaylist));
        assert!(
            elapsed < Duration::from_millis(800),
            "probe waited for the full chunked body: {elapsed:?}"
        );
        assert!(
            written.load(Ordering::SeqCst) < 8 * 1024 * 1024,
            "probe read too much of the chunked body: {} bytes",
            written.load(Ordering::SeqCst)
        );
    }
}
