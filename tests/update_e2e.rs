//! Local-only M3 update integration tests. A small axum server provides a
//! subscription, a master/media HLS pair and fake TS segments; no NAS or
//! external network access is used.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header as axum_header};
use axum::response::Response;
use axum::routing::get;
use iptv_rs::app::{AppState, serve_with_shutdown};
use iptv_rs::catalog::Catalog;
use iptv_rs::compat::ids::stable_result_id;
use iptv_rs::config::Settings;
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Clone, Default)]
struct MockState {
    blocked_requests: Arc<AtomicUsize>,
}

struct MockServer {
    base_url: String,
    state: MockState,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start() -> Self {
        let state = MockState::default();
        let app = Router::new()
            .route("/subscribe.m3u", get(mock_subscription))
            .route("/live/cctv1/master.m3u8", get(mock_master))
            .route("/live/cctv1/master2.m3u8", get(mock_master))
            .route("/live/cctv1/high.m3u8", get(mock_media))
            .route("/seg/:name", get(mock_segment))
            .route("/blocked/cctv2.m3u8", get(mock_blocked))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock listener must bind");
        let address = listener.local_addr().expect("mock listener address");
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

async fn mock_subscription(State(_state): State<MockState>) -> Response {
    let body = "#EXTM3U\n\
        #EXTINF:-1 http-user-agent=\"okhttp/4.12\" tvg-logo=\"http://logo.example/cctv1.png\" group-title=\"央视频道\",CCTV-1 高清\n\
        /live/cctv1/master.m3u8\n\
        #EXTINF:-1,CCTV-1 HD\n\
        /live/cctv1/master2.m3u8\n\
        #EXTINF:-1,CCTV-2 HD\n\
        /blocked/cctv2.m3u8\n\
        #EXTINF:-1,Unknown TV\n\
        /unknown.m3u8\n";
    m3u_response(body)
}

async fn mock_master() -> Response {
    let body = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\n\
        /live/cctv1/low.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1280x720,FRAME-RATE=25.0,CODECS=\"avc1.64001f,mp4a.40.2\"\n\
        /live/cctv1/high.m3u8\n";
    m3u_response(body)
}

async fn mock_media() -> Response {
    let body = "#EXTM3U\n\
        #EXT-X-VERSION:3\n\
        #EXT-X-TARGETDURATION:1\n\
        #EXT-X-MEDIA-SEQUENCE:100\n\
        #EXTINF:1.0,\n\
        /seg/100.ts\n\
        #EXTINF:1.0,\n\
        /seg/101.ts\n\
        #EXTINF:1.0,\n\
        /seg/102.ts\n\
        #EXTINF:1.0,\n\
        /seg/103.ts\n";
    m3u_response(body)
}

fn m3u_response(body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        axum_header::CONTENT_TYPE,
        axum_header::HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    response
}

async fn mock_segment(AxumPath(_name): AxumPath<String>) -> Response {
    let mut response = Response::new(Body::from(vec![0u8; 256 * 1024]));
    response.headers_mut().insert(
        axum_header::CONTENT_TYPE,
        axum_header::HeaderValue::from_static("video/mp2t"),
    );
    response
}

async fn mock_blocked(State(state): State<MockState>) -> StatusCode {
    state.blocked_requests.fetch_add(1, Ordering::SeqCst);
    StatusCode::INTERNAL_SERVER_ERROR
}

fn write_m3_config(config_dir: &Path, mock_base: &str) {
    fs::write(
        config_dir.join("config.ini"),
        "[Settings]\n\
         source_file = config/demo.txt\n\
         open_local = True\n\
         open_subscribe = True\n\
         open_epg = True\n\
         open_rtmp = True\n\
         open_m3u_result = True\n\
         open_filter_resolution = True\n\
         open_filter_speed = True\n\
         min_resolution = 1280x720\n\
         max_resolution = 1920x1080\n\
         min_speed = 0.01\n\
         resolution_speed_map = 1280x720:0.01,1920x1080:0.02\n\
         sort_by = speed,delay\n\
         output_urls_limit = 5\n\
         speed_test_mode = full\n\
         speed_test_target = 1\n\
         speed_test_timeout = 10\n\
         speed_test_limit = 4\n\
         request_timeout = 5\n\
         ipv6_support = False\n\
         ipv_type = all\n\
         ipv_type_prefer = all\n\
         logo_url = http://home.lan:28000/logo\n\
         logo_type = png\n\
         open_update_time = False\n\
         public_url = http://home.lan:28000\n",
    )
    .expect("config.ini must be written");
    fs::write(
        config_dir.join("user_config.ini"),
        "[Settings]\npublic_url = http://home.lan:28000\n",
    )
    .expect("user_config.ini must be written");
    fs::write(
        config_dir.join("user_demo.txt"),
        "央视,#genre#\nCCTV-1\nCCTV-2\nCCTV-5+\n",
    )
    .expect("template must be written");
    fs::write(
        config_dir.join("alias.txt"),
        "CCTV-1,CCTV1,CCTV-1高清\nCCTV-2,CCTV2\nCCTV-5+,CCTV5+\n",
    )
    .expect("alias.txt must be written");
    fs::write(
        config_dir.join("user_subscribe.txt"),
        format!("{mock_base}/subscribe.m3u\n"),
    )
    .expect("subscribe list must be written");
    fs::write(
        config_dir.join("whitelist.txt"),
        format!("CCTV-1,{mock_base}/whitelist.m3u8\n"),
    )
    .expect("whitelist must be written");
    fs::write(config_dir.join("blacklist.txt"), "/blocked/\n").expect("blacklist must be written");
    fs::write(
        config_dir.join("local.txt"),
        format!("CCTV-1,{mock_base}/local.m3u8\n"),
    )
    .expect("local source must be written");
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("JSONL line must parse"))
        .collect()
}

async fn run_update_binary(
    config_dir: &Path,
    output_dir: &Path,
    extra_args: &[&str],
) -> std::process::Output {
    let executable = env!("CARGO_BIN_EXE_iptv-rs");
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("update")
        .arg("--config-dir")
        .arg(config_dir)
        .arg("--output-dir")
        .arg(output_dir)
        .env_remove("PUBLIC_URL")
        .env_remove("IPTV_RS_UPDATE_MODE")
        .env_remove("IPTV_RS_UPDATE_CONCURRENCY")
        .env_remove("IPTV_RS_FFPROBE_PATH");
    command.args(extra_args);
    command.output().await.expect("update binary must run")
}

async fn spawn_app(state: AppState) -> (String, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("app listener must bind");
    let address = listener.local_addr().expect("app listener address");
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let join = tokio::spawn(async move {
        let _ = serve_with_shutdown(listener, state, async move {
            let _ = shutdown_rx.await;
        })
        .await;
    });
    (format!("http://{address}"), shutdown_tx, join)
}

#[tokio::test]
async fn update_command_runs_full_quick_and_manual_modes_locally() {
    let mock = MockServer::start().await;
    let directory = tempdir().expect("temp dir must be created");
    let config_dir = directory.path().join("config");
    fs::create_dir_all(&config_dir).expect("config dir must be created");
    write_m3_config(&config_dir, &mock.base_url);

    let full_output = directory.path().join("out-full");
    let result = run_update_binary(
        &config_dir,
        &full_output,
        &["--mode", "full", "--concurrency", "3"],
    )
    .await;
    assert!(
        result.status.success(),
        "full update failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let high_url = format!("{}/live/cctv1/master.m3u8", mock.base_url);
    let high2_url = format!("{}/live/cctv1/master2.m3u8", mock.base_url);
    let whitelist_url = format!("{}/whitelist.m3u8", mock.base_url);
    let high_id = stable_result_id(
        &high_url,
        vec![("User-Agent".to_string(), Some("okhttp/4.12".to_string()))],
    );
    let whitelist_id = stable_result_id(&whitelist_url, Vec::<(String, Option<String>)>::new());

    let result_txt =
        fs::read_to_string(full_output.join("result.txt")).expect("result.txt must exist");
    assert!(result_txt.contains("央视,#genre#"));
    let cctv1_urls: Vec<&str> = result_txt
        .lines()
        .filter_map(|line| line.strip_prefix("CCTV-1,"))
        .collect();
    assert_eq!(
        cctv1_urls.len(),
        3,
        "whitelist + two valid subscription URLs"
    );
    assert_eq!(cctv1_urls[0], whitelist_url, "whitelist must be first");
    assert!(cctv1_urls.contains(&high_url.as_str()));
    assert!(cctv1_urls.contains(&high2_url.as_str()));
    assert!(!result_txt.contains("blocked"));
    assert!(!result_txt.contains("CCTV-2"));
    assert_eq!(
        mock.state.blocked_requests.load(Ordering::SeqCst),
        0,
        "blacklisted URL must never be requested"
    );

    let result_m3u =
        fs::read_to_string(full_output.join("result.m3u")).expect("result.m3u must exist");
    assert!(result_m3u.starts_with("#EXTM3U x-tvg-url=\"http://home.lan:28000/epg/epg.gz\"\n"));
    assert!(result_m3u.contains(
        "#EXTINF:-1 tvg-id=\"CCTV-1\" tvg-name=\"cctv1\" tvg-logo=\"http://home.lan:28000/logo/CCTV-1.png\" group-title=\"央视\",CCTV-1"
    ));
    assert!(result_m3u.contains("#EXTVLCOPT:http-user-agent=okhttp/4.12"));

    let hls_txt = fs::read_to_string(full_output.join("hls.txt")).expect("hls.txt must exist");
    let hls_m3u = fs::read_to_string(full_output.join("hls.m3u")).expect("hls.m3u must exist");
    let high_hls = format!("http://home.lan:28000/hls/{high_id}.m3u8");
    let whitelist_hls = format!("http://home.lan:28000/hls/{whitelist_id}.m3u8");
    assert!(hls_txt.contains(&high_hls));
    assert!(hls_txt.contains(&whitelist_hls));
    assert!(hls_m3u.contains(&high_hls));
    assert!(hls_m3u.contains(&whitelist_hls));
    assert!(hls_m3u.contains("http://home.lan:28000/hls/"));
    assert!(full_output.join("ipv4").join("result.txt").is_file());

    let loaded = Catalog::load(&full_output, None).expect("update output must reload as a catalog");
    assert!(
        loaded.channel_key_for_legacy_id(&high_id).is_some(),
        "header-based HLS id must survive serve reload"
    );

    let serve_settings = Settings {
        output_dir: full_output.clone(),
        runtime_dir: Some(directory.path().join("serve-runtime")),
        ..Settings::default()
    };
    let serve_state = AppState::new(serve_settings, loaded)
        .await
        .expect("serve state must initialize from update output");
    let (serve_base, serve_shutdown, serve_join) = spawn_app(serve_state.clone()).await;
    let client = reqwest::Client::new();
    let served_m3u = client
        .get(format!("{serve_base}/m3u"))
        .send()
        .await
        .expect("GET /m3u")
        .text()
        .await
        .expect("m3u body");
    assert!(served_m3u.contains("tvg-id=\"CCTV-1\""));
    let served_hls_m3u = client
        .get(format!("{serve_base}/hls/m3u"))
        .send()
        .await
        .expect("GET /hls/m3u")
        .text()
        .await
        .expect("hls m3u body");
    assert!(served_hls_m3u.contains(&high_hls));
    let served_txt = client
        .get(format!("{serve_base}/txt"))
        .send()
        .await
        .expect("GET /txt")
        .text()
        .await
        .expect("txt body");
    assert!(served_txt.contains("CCTV-1,"));
    let _ = serve_shutdown.send(());
    let _ = serve_join.await;
    serve_state.shutdown().await;

    let run_state: Value = serde_json::from_str(
        &fs::read_to_string(full_output.join("data").join("run_state.json"))
            .expect("run_state must exist"),
    )
    .expect("run_state must be JSON");
    assert_eq!(run_state["status"], "completed");
    assert!(
        run_state["run_id"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    let run_id = run_state["run_id"].as_str().expect("run id");
    let marker = fs::read_to_string(full_output.join("data").join("catalog.reload"))
        .expect("reload marker must exist");
    assert_eq!(marker.trim(), run_id);

    let speed_records = read_jsonl(&full_output.join("log").join("speed_test.jsonl"));
    let high_record = speed_records
        .iter()
        .find(|record| record["url"] == high_url)
        .expect("high candidate must have a speed record");
    assert_eq!(high_record["status"], "valid");
    assert_eq!(high_record["resolution"], "1280x720");
    assert_eq!(high_record["fps"], 25.0);
    assert_eq!(high_record["video_codec"], "avc1.64001f");
    assert_eq!(high_record["audio_codec"], "mp4a.40.2");
    assert!(
        full_output
            .join("data")
            .join("candidate-metadata.json")
            .is_file(),
        "update must persist candidate metadata for the relay catalog"
    );
    let catalog = Catalog::load(&full_output, None).expect("served catalog must load metadata");
    let high_candidate = catalog
        .channels()
        .iter()
        .flat_map(|channel| &channel.candidates)
        .find(|candidate| candidate.url == high_url)
        .expect("high candidate must be in the served catalog");
    assert_eq!(
        high_candidate.metadata.canonical_video_codec().as_deref(),
        Some("h264")
    );
    assert_eq!(high_candidate.metadata.width, Some(1280));
    assert_eq!(high_candidate.metadata.height, Some(720));
    assert_eq!(high_candidate.metadata.fps, Some(25.0));
    assert!(
        speed_records
            .iter()
            .all(|record| record["url"] != whitelist_url),
        "whitelist must not be speed tested"
    );
    assert!(
        speed_records
            .iter()
            .all(|record| record["url"] != format!("{}/blocked/cctv2.m3u8", mock.base_url))
    );

    let valid_records = read_jsonl(&full_output.join("log").join("result.jsonl"));
    assert!(valid_records.iter().any(|record| record["url"] == high_url));
    assert!(
        valid_records
            .iter()
            .all(|record| record["url"] != whitelist_url)
    );

    let statistics = read_jsonl(&full_output.join("log").join("statistic.jsonl"));
    let cctv1_stat = statistics
        .iter()
        .find(|record| record["name"] == "CCTV-1")
        .expect("CCTV-1 statistic must exist");
    assert!(cctv1_stat["tested"].as_u64().unwrap_or_default() >= 3);
    assert!(cctv1_stat["valid"].as_u64().unwrap_or_default() >= 2);

    let unmatched = read_jsonl(&full_output.join("log").join("unmatch.jsonl"));
    assert!(
        unmatched
            .iter()
            .any(|record| record["name"] == "Unknown TV")
    );
    assert!(full_output.join("log").join("statistic.log").is_file());
    assert!(full_output.join("log").join("unmatch.log").is_file());
    let subscribe_logs: Vec<PathBuf> = fs::read_dir(full_output.join("log").join("subscribe"))
        .expect("subscribe log dir must exist")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert_eq!(subscribe_logs.len(), 1);

    // Quick mode stops a channel after one valid candidate (target=1).
    let quick_output = directory.path().join("out-quick");
    let result = run_update_binary(
        &config_dir,
        &quick_output,
        &["--mode", "quick", "--concurrency", "3"],
    )
    .await;
    assert!(
        result.status.success(),
        "quick update failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let quick_records = read_jsonl(&quick_output.join("log").join("speed_test.jsonl"));
    assert!(
        quick_records.iter().any(|record| record["url"] == high_url),
        "quick mode must test until the first valid candidate"
    );
    assert!(
        quick_records
            .iter()
            .all(|record| record["url"] != high2_url),
        "quick mode must skip remaining candidates after reaching target"
    );

    // Manual mode collects candidates without making any speed-test requests.
    let manual_output = directory.path().join("out-manual");
    let result = run_update_binary(
        &config_dir,
        &manual_output,
        &["--mode", "manual", "--channels", "CCTV-1"],
    )
    .await;
    assert!(
        result.status.success(),
        "manual update failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let manual_speed = fs::read_to_string(manual_output.join("log").join("speed_test.jsonl"))
        .expect("manual speed log must exist");
    assert!(manual_speed.trim().is_empty());
    let manual_result =
        fs::read_to_string(manual_output.join("result.txt")).expect("manual result must exist");
    let manual_urls: Vec<&str> = manual_result
        .lines()
        .filter_map(|line| line.strip_prefix("CCTV-1,"))
        .collect();
    assert_eq!(manual_urls.len(), 4);
    assert_eq!(manual_urls[0], whitelist_url);
    assert!(manual_result.contains(&format!("{}/local.m3u8", mock.base_url)));

    // Dry-run performs the pipeline but must not create any output artifacts.
    let dry_output = directory.path().join("out-dry");
    let result = run_update_binary(
        &config_dir,
        &dry_output,
        &["--mode", "manual", "--channels", "CCTV-1", "--dry-run"],
    )
    .await;
    assert!(
        result.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!dry_output.exists(), "dry-run must not write output files");

    // PUBLIC_URL has priority over config.ini/user_config.ini.
    let env_output = directory.path().join("out-env");
    let result = tokio::process::Command::new(env!("CARGO_BIN_EXE_iptv-rs"))
        .arg("update")
        .arg("--config-dir")
        .arg(&config_dir)
        .arg("--output-dir")
        .arg(&env_output)
        .args(["--mode", "manual", "--channels", "CCTV-1"])
        .env("PUBLIC_URL", "http://env.example:9000/")
        .env_remove("IPTV_RS_UPDATE_MODE")
        .env_remove("IPTV_RS_UPDATE_CONCURRENCY")
        .env_remove("IPTV_RS_FFPROBE_PATH")
        .output()
        .await
        .expect("update with PUBLIC_URL must run");
    assert!(
        result.status.success(),
        "PUBLIC_URL update failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let env_hls = fs::read_to_string(env_output.join("hls.m3u")).expect("env hls.m3u must exist");
    assert!(env_hls.contains("x-tvg-url=\"http://env.example:9000/epg/epg.gz\""));
    assert!(env_hls.contains("http://env.example:9000/hls/"));

    mock.stop().await;
}

#[tokio::test]
async fn hls_request_reloads_catalog_when_update_marker_changes() {
    let directory = tempdir().expect("temp dir must be created");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(&output_dir).expect("output dir must be created");
    let settings = Settings {
        output_dir: output_dir.clone(),
        runtime_dir: Some(runtime_dir),
        idle_seconds: 0.01,
        ..Settings::default()
    };
    let state = AppState::new(settings, Catalog::default())
        .await
        .expect("app state must initialize");
    let (base_url, shutdown, join) = spawn_app(state.clone()).await;

    let live_url = "http://example.com/live/reload.m3u8";
    let id = stable_result_id(live_url, Vec::<(String, Option<String>)>::new());
    fs::write(
        output_dir.join("result.txt"),
        format!("测试,#genre#\n测试台,{live_url}\n"),
    )
    .expect("result fixture must be written");
    fs::write(
        output_dir.join("hls.txt"),
        format!("测试台,http://home.lan:28000/hls/{id}.m3u8\n"),
    )
    .expect("hls fixture must be written");
    fs::create_dir_all(output_dir.join("data")).expect("data dir must be created");
    fs::write(
        output_dir.join("data").join("catalog.reload"),
        "run-reload-1\n",
    )
    .expect("reload marker must be written");

    assert!(state.registry.resolve(&id).is_none());
    let response = reqwest::Client::new()
        .get(format!("{base_url}/hls/not-a-channel.m3u8"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("reload request must complete");
    assert_eq!(response.status().as_u16(), StatusCode::NOT_FOUND.as_u16());
    assert!(
        state.registry.resolve(&id).is_some(),
        "next /hls request must reload the updated catalog"
    );
    assert_eq!(state.registry.catalog().candidate_count(), 1);

    let _ = shutdown.send(());
    let _ = join.await;
    state.shutdown().await;
}
