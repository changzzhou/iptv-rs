//! Local M4 EPG integration: gzip fetch/retry, alias matching, time-window
//! filtering, dedup, deterministic output and non-blocking failure behavior.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{Duration as ChronoDuration, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use iptv_rs::update::alias::to_simplified;
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Clone, Default)]
struct MockEpgState {
    retry_requests: Arc<AtomicUsize>,
}

struct MockEpg {
    base_url: String,
    state: MockEpgState,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl MockEpg {
    async fn start() -> Self {
        let state = MockEpgState::default();
        let app = Router::new()
            .route("/retry.xml.gz", get(mock_retry_epg))
            .route("/fail.xml.gz", get(mock_fail_epg))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("EPG listener");
        let address = listener.local_addr().expect("EPG address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let join = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        Self {
            base_url: format!("http://{address}"),
            state,
            shutdown: Some(shutdown_tx),
            join,
        }
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
    }
}

async fn mock_retry_epg(State(state): State<MockEpgState>) -> Response {
    let request = state.retry_requests.fetch_add(1, Ordering::SeqCst) + 1;
    if request == 1 {
        return (StatusCode::INTERNAL_SERVER_ERROR, "temporary EPG failure").into_response();
    }
    gzip_response(sample_epg_xml())
}

async fn mock_fail_epg() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "EPG unavailable").into_response()
}

fn sample_epg_xml() -> String {
    let now = Utc::now();
    let start = (now + ChronoDuration::hours(1)).format("%Y%m%d%H%M%S %z");
    let stop = (now + ChronoDuration::hours(2)).format("%Y%m%d%H%M%S %z");
    let old_start = (now - ChronoDuration::days(10)).format("%Y%m%d%H%M%S %z");
    let old_stop =
        (now - ChronoDuration::days(10) + ChronoDuration::hours(1)).format("%Y%m%d%H%M%S %z");
    format!(
        "<?xml version='1.0' encoding='utf-8'?>\n\
         <tv>\n\
         <channel id='CCTV1'><display-name lang='zh'>CCTV-1 高清</display-name></channel>\n\
         <channel id='UNKNOWN'><display-name lang='zh'>Unknown Channel</display-name></channel>\n\
         <programme channel='CCTV1' start='{start}' stop='{stop}'><title lang='zh'>新聞聯播</title><desc lang='zh'>今日要聞</desc><category lang='zh'>新聞</category></programme>\n\
         <programme channel='CCTV1' start='{start}' stop='{stop}'><title lang='zh'>重复时段</title></programme>\n\
         <programme channel='CCTV1' start='{old_start}' stop='{old_stop}'><title lang='zh'>太早的節目</title></programme>\n\
         </tv>\n",
        start = start,
        stop = stop,
        old_start = old_start,
        old_stop = old_stop,
    )
}

fn gzip_response(xml: String) -> Response {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(xml.as_bytes()).expect("gzip XML");
    let body = encoder.finish().expect("finish gzip");
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/gzip"),
    );
    response
}

fn write_update_config(config_dir: &Path, epg_url: &str, retry_attempts: usize) {
    fs::write(
        config_dir.join("config.ini"),
        format!(
            "[Settings]\n\
             source_file = config/demo.txt\n\
             local_file = config/local.txt\n\
             epg_file = config/epg.txt\n\
             open_local = True\n\
             open_subscribe = False\n\
             open_epg = True\n\
             open_subscribe_epg = False\n\
             open_m3u_result = True\n\
             open_rtmp = True\n\
             speed_test_mode = manual\n\
             request_timeout = 3\n\
             public_url = http://home.lan:28000\n\
             logo_url = http://legacy.example/logo\n\
             logo_type = png\n\
             logo_legacy_external = False\n\
             epg_retry_attempts = {retry_attempts}\n\
             epg_retry_delay_ms = 0\n"
        ),
    )
    .expect("config.ini");
    fs::write(
        config_dir.join("demo.txt"),
        "央视,#genre#\nCCTV-1\nCCTV-5+\n",
    )
    .expect("template");
    fs::write(
        config_dir.join("alias.txt"),
        "CCTV-1,CCTV1,CCTV-1高清\nCCTV-5+,CCTV5+\n",
    )
    .expect("alias");
    fs::write(
        config_dir.join("local.txt"),
        "CCTV-1,http://example.invalid/live/cctv1.m3u8\n\
         CCTV-5+,http://example.invalid/live/cctv5.m3u8\n",
    )
    .expect("local sources");
    fs::write(config_dir.join("epg.txt"), format!("{epg_url}\n")).expect("epg.txt");
    let logo_dir = config_dir.join("logo");
    fs::create_dir_all(&logo_dir).expect("logo dir");
    fs::write(logo_dir.join("CCTV-1.png"), b"epg-logo").expect("logo");
}

async fn run_update(config_dir: &Path, output_dir: &Path) -> std::process::Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_iptv-rs"))
        .arg("update")
        .arg("--config-dir")
        .arg(config_dir)
        .arg("--output-dir")
        .arg(output_dir)
        .args(["--mode", "manual"])
        .env_remove("PUBLIC_URL")
        .env_remove("IPTV_RS_UPDATE_MODE")
        .env_remove("IPTV_RS_UPDATE_CONCURRENCY")
        .env_remove("IPTV_RS_FFPROBE_PATH")
        .env_remove("IPTV_RS_EPG_MAX_COMPRESSED_BYTES")
        .env_remove("IPTV_RS_EPG_MAX_DECOMPRESSED_BYTES")
        .env_remove("IPTV_RS_EPG_MAX_PROGRAMMES")
        .env_remove("IPTV_RS_EPG_MAX_SOURCES")
        .env_remove("IPTV_RS_EPG_RETRY_ATTEMPTS")
        .env_remove("IPTV_RS_EPG_RETRY_DELAY_MS")
        .env_remove("IPTV_RS_TIME_ZONE")
        .env_remove("IPTV_RS_LOGO_DIR")
        .env_remove("IPTV_RS_LOGO_LEGACY_EXTERNAL")
        .env_remove("IPTV_RS_OPEN_SUBSCRIBE_EPG")
        .output()
        .await
        .expect("update binary")
}

fn assert_valid_xml(xml: &str) {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut buffer = Vec::new();
    loop {
        match reader.read_event_into(&mut buffer).expect("valid EPG XML") {
            quick_xml::events::Event::Eof => break,
            _ => buffer.clear(),
        }
    }
}

#[tokio::test]
async fn epg_update_retries_parses_gzip_matches_alias_and_writes_reproducible_outputs() {
    let mock = MockEpg::start().await;
    let directory = tempdir().expect("temp dir");
    let config_dir = directory.path().join("config");
    let output_dir = directory.path().join("output");
    fs::create_dir_all(&config_dir).expect("config dir");
    write_update_config(&config_dir, &format!("{}/retry.xml.gz", mock.base_url), 1);

    let result = run_update(&config_dir, &output_dir).await;
    assert!(
        result.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        mock.state.retry_requests.load(Ordering::SeqCst),
        2,
        "the first HTTP 500 must be retried once"
    );

    let epg_xml = fs::read_to_string(output_dir.join("epg").join("epg.xml")).expect("epg.xml");
    assert_valid_xml(&epg_xml);
    assert_eq!(epg_xml.matches("<programme ").count(), 1);
    assert!(epg_xml.contains("<channel id='CCTV-1'>"));
    assert!(epg_xml.contains("<icon src='http://home.lan:28000/logo/CCTV-1.png'/>"));
    assert!(epg_xml.contains("<title lang='zh'>新闻联播</title>"));
    assert!(epg_xml.contains("<desc lang='zh'>今日要闻</desc>"));
    assert!(!epg_xml.contains("太早的节目"));
    assert!(!epg_xml.contains("重复时段"));

    let gzip_bytes = fs::read(output_dir.join("epg").join("epg.gz")).expect("epg.gz");
    assert_eq!(&gzip_bytes[..4], &[0x1f, 0x8b, 0x08, 0x00]);
    assert_eq!(&gzip_bytes[4..8], &[0, 0, 0, 0], "gzip mtime must be zero");
    let mut decoder = GzDecoder::new(gzip_bytes.as_slice());
    let mut decompressed = String::new();
    decoder
        .read_to_string(&mut decompressed)
        .expect("valid gzip output");
    assert_eq!(decompressed, epg_xml);

    let status: Value = serde_json::from_slice(
        &fs::read(output_dir.join("epg").join("status.json")).expect("EPG status"),
    )
    .expect("EPG status JSON");
    assert_eq!(status["status"], "completed");
    assert_eq!(status["sources"], 1);
    assert_eq!(status["sources_succeeded"], 1);
    assert_eq!(status["channels"], 1);
    assert_eq!(status["programmes"], 1);
    assert_eq!(status["duplicate_programmes"], 1);
    assert_eq!(status["filtered_by_window"], 1);

    let result_m3u = fs::read_to_string(output_dir.join("result.m3u")).expect("result.m3u");
    assert!(result_m3u.contains("tvg-id=\"CCTV-1\""));
    assert!(result_m3u.contains("tvg-logo=\"http://home.lan:28000/logo/CCTV-1.png\""));

    mock.stop().await;
}

#[tokio::test]
async fn epg_failure_is_logged_but_does_not_fail_the_update_pipeline() {
    let mock = MockEpg::start().await;
    let directory = tempdir().expect("temp dir");
    let config_dir = directory.path().join("config");
    let output_dir = directory.path().join("output");
    fs::create_dir_all(&config_dir).expect("config dir");
    write_update_config(&config_dir, &format!("{}/fail.xml.gz", mock.base_url), 0);

    let result = run_update(&config_dir, &output_dir).await;
    assert!(
        result.status.success(),
        "EPG failure must not fail update: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result_txt = fs::read_to_string(output_dir.join("result.txt")).expect("result.txt");
    assert!(result_txt.contains("CCTV-1"));
    assert!(result_txt.contains("CCTV-5+"));
    let status: Value = serde_json::from_slice(
        &fs::read(output_dir.join("epg").join("status.json")).expect("EPG status"),
    )
    .expect("EPG status JSON");
    assert_eq!(status["status"], "failed");
    assert_eq!(status["sources_failed"], 1);
    assert!(!status["errors"].as_array().unwrap().is_empty());
    assert!(!output_dir.join("epg").join("epg.xml").exists());

    mock.stop().await;
    tokio::time::sleep(Duration::from_millis(1)).await;
}

#[test]
fn title_conversion_keeps_expected_zh_conversion() {
    assert_eq!(to_simplified("新聞聯播"), "新闻联播");
}
