//! Gate A output fingerprint and MPEG-TS/H.264/AAC validation tests.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use iptv_rs::config::Settings;
use iptv_rs::hls::error::{ErrorClass, probe_source_http};
use iptv_rs::hls::output_profile::{OutputFingerprint, RationalFps};
use iptv_rs::hls::ts_validate::{
    SegmentProbe, TsRequirements, decode_smoke, probe_segment, validate_ts_bytes,
};
use tokio::net::TcpListener;

const FFMPEG: &str = "/usr/local/bin/ffmpeg";
const FFPROBE: &str = "/usr/local/bin/ffprobe";

fn run_ffmpeg(args: &[&str]) {
    let output = std::process::Command::new(FFMPEG)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .args(args)
        .output()
        .expect("ffmpeg must start");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}\nargs={args:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Generates one H.264+AAC MPEG-TS file with the supplied output parameters.
fn generate_normalize_fixture(
    path: &Path,
    width: u32,
    height: u32,
    fps: &str,
    profile: &str,
    level: &str,
    duration: &str,
) {
    let size = format!("{width}x{height}");
    let gop = if fps.contains('/') { "30" } else { "25" };
    let input_rate = if fps.contains('/') { "30000/1001" } else { fps };
    let mut command = std::process::Command::new(FFMPEG);
    command
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size=160x90:rate={input_rate}"),
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=48000",
            "-t",
            duration,
            "-vf",
            &format!("scale={size}:flags=bicubic,format=yuv420p"),
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-profile:v",
            profile,
            "-level:v",
            level,
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            "3200k",
            "-maxrate",
            "4000k",
            "-bufsize",
            "8000k",
            "-g",
            gop,
            "-keyint_min",
            gop,
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-r",
            fps,
            "-c:a",
            "aac",
            "-profile:a",
            "aac_low",
            "-b:a",
            "128k",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "mpegts",
        ])
        .arg(path);
    let output = command.output().expect("ffmpeg must start");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn normalize_requirements(fingerprint: &OutputFingerprint) -> TsRequirements {
    let mut requirements = TsRequirements::for_normalize(fingerprint);
    requirements.min_duration_seconds = Some(0.2);
    requirements.max_duration_seconds = Some(6.0);
    requirements
}

#[test]
fn valid_h264_aac_ts_passes_lightweight_and_deep_fingerprint_checks() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("valid.ts");
    generate_normalize_fixture(&path, 1280, 720, "25", "main", "3.1", "1.2");

    let fingerprint = OutputFingerprint::normalize(&Settings::default(), &[]);
    let bytes = std::fs::read(&path).expect("read fixture");
    let report = validate_ts_bytes(&bytes, &normalize_requirements(&fingerprint))
        .expect("valid normalize TS must pass");
    assert!(report.has_pat);
    assert!(report.has_pmt);
    assert!(report.has_sps);
    assert!(report.has_pps);
    assert!(report.first_video_is_idr);
    assert!(report.pts_monotonic);
    assert_eq!(report.packet_count * 188, bytes.len());
    let duration = report.duration_seconds.expect("duration");
    assert!(
        (1.0..=1.6).contains(&duration),
        "unexpected duration {duration}"
    );
    let sps = report.sps.as_ref().expect("parsed SPS");
    assert_eq!(sps.profile, "main");
    assert_eq!(sps.level, "3.1");
    assert_eq!((sps.width, sps.height), (1280, 720));
    assert_eq!(sps.fps, Some(RationalFps::new(25, 1)));
    let audio = report.audio.as_ref().expect("parsed ADTS audio");
    assert_eq!(audio.profile, 1, "AAC-LC profile bits");
    assert_eq!(audio.sample_rate, 48_000);
    assert_eq!(audio.channels, 2);

    // Deep ffprobe check matches the pinned 720p Main@3.1 fingerprint.
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let probe = probe_segment(Path::new(FFPROBE), &path, Duration::from_secs(10))
            .await
            .expect("ffprobe deep probe");
        probe
            .check_normalize(&fingerprint)
            .expect("deep probe must match 720p Main@3.1");
        decode_smoke(Path::new(FFMPEG), &path, Duration::from_secs(10))
            .await
            .expect("decode smoke must pass");
    });
}

#[test]
fn explicit_1080p_main40_30000_1001_fingerprint_is_enforced() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("1080.ts");
    generate_normalize_fixture(&path, 1920, 1080, "30000/1001", "main", "4.0", "1.0");

    let settings = Settings {
        normalize_height: 1080,
        normalize_fps: "30000/1001".to_string(),
        ..Settings::default()
    };
    let fingerprint = OutputFingerprint::normalize(&settings, &[]);
    let bytes = std::fs::read(&path).expect("read fixture");
    let report = validate_ts_bytes(&bytes, &normalize_requirements(&fingerprint))
        .expect("1080p Main@4.0 TS must pass");
    let sps = report.sps.expect("sps");
    assert_eq!((sps.width, sps.height), (1920, 1080));
    assert_eq!(sps.profile, "main");
    assert_eq!(sps.level, "4.0");
    assert_eq!(sps.fps, Some(RationalFps::new(30_000, 1001)));

    // The 720p default fingerprint must reject the same segment.
    let default_fingerprint = OutputFingerprint::normalize(&Settings::default(), &[]);
    let error = validate_ts_bytes(&bytes, &normalize_requirements(&default_fingerprint))
        .expect_err("720p fingerprint must reject 1080p segment");
    assert_eq!(error.class, ErrorClass::InvalidTs);
    assert!(
        matches!(
            error.reason,
            "video_level_mismatch" | "width_mismatch" | "height_mismatch" | "fps_mismatch"
        ),
        "unexpected rejection reason: {error}"
    );
}

#[test]
fn non_idr_truncated_corrupt_and_wrong_duration_segments_are_rejected() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("valid.ts");
    generate_normalize_fixture(&path, 1280, 720, "25", "main", "3.1", "1.2");
    let first = std::fs::read(&path).expect("read valid fixture");
    let req = TsRequirements {
        require_h264: true,
        require_sps_pps: true,
        require_first_frame_idr: true,
        ..TsRequirements::default()
    };
    assert!(validate_ts_bytes(&first, &req).is_ok());

    // Flip the first IDR NAL unit type (0x65) into a non-IDR slice (0x41).
    let mut non_idr = first.clone();
    let idr = non_idr
        .windows(5)
        .position(|window| window == [0, 0, 0, 1, 0x65])
        .map(|position| position + 4)
        .or_else(|| {
            non_idr
                .windows(4)
                .position(|window| window == [0, 0, 1, 0x65])
                .map(|position| position + 3)
        })
        .expect("fixture must contain an IDR NAL with a start code");
    non_idr[idr] = 0x41;
    assert_eq!(
        validate_ts_bytes(&non_idr, &req).unwrap_err().reason,
        "first_frame_not_idr"
    );

    // Truncated copy (not a 188-byte multiple).
    let truncated = &first[..first.len() - 10];
    assert_eq!(
        validate_ts_bytes(truncated, &req).unwrap_err().reason,
        "truncated"
    );

    // Corrupted sync byte.
    let mut corrupt = first.clone();
    corrupt[0] = 0x00;
    assert_eq!(
        validate_ts_bytes(&corrupt, &req).unwrap_err().reason,
        "sync_lost"
    );

    // Missing PAT/PMT/garbage-only packet.
    let mut empty_packet = vec![0u8; 188];
    empty_packet[0] = 0x47;
    empty_packet[3] = 0x10;
    assert_eq!(
        validate_ts_bytes(&empty_packet, &req).unwrap_err().reason,
        "pat_missing"
    );

    // Wrong expected fingerprint.
    let mut wrong_width = req.clone();
    wrong_width.expected_width = Some(1920);
    assert_eq!(
        validate_ts_bytes(&first, &wrong_width).unwrap_err().reason,
        "width_mismatch"
    );
    let mut wrong_profile = req.clone();
    wrong_profile.expected_video_profile = Some("high".to_string());
    assert_eq!(
        validate_ts_bytes(&first, &wrong_profile)
            .unwrap_err()
            .reason,
        "video_profile_mismatch"
    );
    let mut wrong_duration = req.clone();
    wrong_duration.min_duration_seconds = Some(3.0);
    assert_eq!(
        validate_ts_bytes(&first, &wrong_duration)
            .unwrap_err()
            .reason,
        "duration_too_short"
    );
    let mut too_long = req;
    too_long.max_duration_seconds = Some(0.1);
    assert_eq!(
        validate_ts_bytes(&first, &too_long).unwrap_err().reason,
        "duration_too_long"
    );
}

#[test]
fn non_h264_or_non_aac_audio_is_rejected() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mpeg2 = dir.path().join("mpeg2.ts");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x90:rate=20",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000",
        "-t",
        "1",
        "-c:v",
        "mpeg2video",
        "-q:v",
        "5",
        "-g",
        "10",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-ac",
        "2",
        "-f",
        "mpegts",
        &mpeg2.to_string_lossy(),
    ]);
    let bytes = std::fs::read(&mpeg2).expect("read mpeg2");
    let req = TsRequirements {
        require_h264: true,
        ..TsRequirements::default()
    };
    let error = validate_ts_bytes(&bytes, &req).expect_err("mpeg2 must be rejected");
    assert_eq!(error.reason, "video_codec");
    assert_eq!(error.class, ErrorClass::UnsupportedCodec);

    let mp2 = dir.path().join("mp2.ts");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x90:rate=20",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:sample_rate=48000",
        "-t",
        "1",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "20",
        "-c:a",
        "mp2",
        "-b:a",
        "128k",
        "-f",
        "mpegts",
        &mp2.to_string_lossy(),
    ]);
    let bytes = std::fs::read(&mp2).expect("read mp2");
    let req = TsRequirements {
        require_h264: true,
        require_audio_aac_lc: true,
        require_sps_pps: false,
        require_first_frame_idr: false,
        ..TsRequirements::default()
    };
    let error = validate_ts_bytes(&bytes, &req).expect_err("mp2 audio must be rejected");
    assert_eq!(error.class, ErrorClass::InvalidTs);
}

#[test]
fn deep_probe_rejects_wrong_profile_or_resolution() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path: PathBuf = dir.path().join("baseline.ts");
    generate_normalize_fixture(&path, 160, 90, "20", "baseline", "1.0", "0.8");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let probe = probe_segment(Path::new(FFPROBE), &path, Duration::from_secs(10))
            .await
            .expect("ffprobe");
        let default_fp = OutputFingerprint::normalize(&Settings::default(), &[]);
        assert!(probe.check_normalize(&default_fp).is_err());
        let probe_json: serde_json::Value = serde_json::from_slice(&{
            let output = std::process::Command::new(FFPROBE)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,profile,level,width,height",
                    "-of",
                    "json",
                ])
                .arg(&path)
                .output()
                .expect("ffprobe");
            output.stdout
        })
        .expect("json");
        let parsed = SegmentProbe::from_json(&probe_json);
        assert_eq!(parsed.video_codec.as_deref(), Some("h264"));
        assert_eq!(parsed.video_profile.as_deref(), Some("baseline"));
        assert_eq!(parsed.width, Some(160));
        assert_eq!(parsed.height, Some(90));
    });
}

async fn probe_test_handler(kind: &'static str) -> Response {
    match kind {
        "ok" => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "application/vnd.apple.mpegurl",
            )],
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n",
        )
            .into_response(),
        "html" => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<html><body>fake</body></html>",
        )
            .into_response(),
        "503" => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "7")],
            "unavailable",
        )
            .into_response(),
        "429" => (
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, "3")],
            "slow down",
        )
            .into_response(),
        "404" => (StatusCode::NOT_FOUND, "missing").into_response(),
        "403" => (StatusCode::FORBIDDEN, "denied").into_response(),
        "slow" => {
            tokio::time::sleep(Duration::from_millis(800)).await;
            (StatusCode::OK, "#EXTM3U\n").into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::test]
async fn independent_http_probe_classifies_status_retry_after_and_fake_online() {
    let app = Router::new()
        .route("/ok.m3u8", get(|| probe_test_handler("ok")))
        .route("/html", get(|| probe_test_handler("html")))
        .route("/503", get(|| probe_test_handler("503")))
        .route("/429", get(|| probe_test_handler("429")))
        .route("/404", get(|| probe_test_handler("404")))
        .route("/403", get(|| probe_test_handler("403")))
        .route("/slow", get(|| probe_test_handler("slow")));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    let base = format!("http://{address}");
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let headers = std::collections::BTreeMap::new();
    let timeout = Duration::from_secs(2);

    let ok = probe_source_http(&format!("{base}/ok.m3u8"), &headers, timeout).await;
    assert_eq!(ok.class, None);
    assert!(ok.hls_playlist);
    assert_eq!(ok.status, Some(200));

    let html = probe_source_http(&format!("{base}/html"), &headers, timeout).await;
    assert_eq!(html.class, Some(ErrorClass::InvalidPlaylist));
    assert!(!html.hls_playlist);

    let unavailable = probe_source_http(&format!("{base}/503"), &headers, timeout).await;
    assert_eq!(unavailable.class, Some(ErrorClass::Http { status: 503 }));
    assert_eq!(unavailable.retry_after_seconds, Some(7));
    assert_eq!(
        unavailable.class.unwrap().action(),
        iptv_rs::hls::error::ErrorAction::RetrySameSource
    );

    let limited = probe_source_http(&format!("{base}/429"), &headers, timeout).await;
    assert_eq!(limited.class, Some(ErrorClass::RateLimited));
    assert_eq!(limited.retry_after_seconds, Some(3));

    let missing = probe_source_http(&format!("{base}/404"), &headers, timeout).await;
    assert_eq!(missing.class, Some(ErrorClass::Http { status: 404 }));
    assert_eq!(
        missing.class.unwrap().action(),
        iptv_rs::hls::error::ErrorAction::SwitchSource
    );

    let forbidden = probe_source_http(&format!("{base}/403"), &headers, timeout).await;
    assert_eq!(forbidden.class, Some(ErrorClass::Http { status: 403 }));

    let slow = probe_source_http(
        &format!("{base}/slow"),
        &headers,
        Duration::from_millis(120),
    )
    .await;
    assert!(
        matches!(
            slow.class,
            Some(ErrorClass::ConnectTimeout | ErrorClass::ReadTimeout)
        ),
        "unexpected slow probe: {slow:?}"
    );

    // Closed port classification.
    let temp = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_address = temp.local_addr().expect("addr");
    drop(temp);
    let refused = probe_source_http(
        &format!("http://{closed_address}/live.m3u8"),
        &headers,
        Duration::from_millis(500),
    )
    .await;
    assert!(refused.class.is_some());
    join.abort();
}
