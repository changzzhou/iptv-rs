//! Local M4 HTTP compatibility tests: logos, logs, kept M3U logo behavior and
//! loopback read-only status APIs.

use std::fs;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use iptv_rs::app::{AppState, serve_with_shutdown};
use iptv_rs::catalog::Catalog;
use iptv_rs::config::Settings;
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

struct TestApp {
    base_url: String,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl TestApp {
    async fn start(settings: Settings) -> Self {
        let state = AppState::new(settings, Catalog::default())
            .await
            .expect("app state");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let retained_state = state.clone();
        let join = tokio::spawn(async move {
            let _ = serve_with_shutdown(listener, state, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            base_url: format!("http://{address}"),
            state: retained_state,
            shutdown: Some(shutdown_tx),
            join,
        }
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.join.await;
        self.state.shutdown().await;
    }
}

fn base_settings(output_dir: &Path, runtime_dir: &Path) -> Settings {
    Settings {
        output_dir: output_dir.to_path_buf(),
        runtime_dir: Some(runtime_dir.to_path_buf()),
        public_url: Some("http://home.lan:28001".to_string()),
        ..Settings::default()
    }
}

#[tokio::test]
async fn logo_and_m3u_routes_serve_local_files_and_reject_traversal() {
    let directory = tempdir().expect("temp dir");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    let logo_dir = directory.path().join("logo");
    fs::create_dir_all(&output_dir).expect("output");
    fs::create_dir_all(&logo_dir).expect("logo dir");
    fs::write(logo_dir.join("CCTV-1.png"), b"local-png-bytes").expect("logo");
    fs::write(directory.path().join("secret.png"), b"must-not-leak").expect("secret");
    fs::write(
        output_dir.join("result.m3u"),
        "#EXTM3U x-tvg-url=\"http://home.lan:28000/epg/epg.gz\"\n\
         #EXTINF:-1 tvg-id=\"CCTV-1\" tvg-name=\"cctv1\" tvg-logo=\"https://fanmingming.cn/tv/CCTV1.png\" group-title=\"央视\",CCTV-1\n\
         http://example.com/live.m3u8\n",
    )
    .expect("m3u");
    let settings = Settings {
        logo_dir: Some(logo_dir.clone()),
        ..base_settings(&output_dir, &runtime_dir)
    };
    let app = TestApp::start(settings).await;
    let client = reqwest::Client::new();

    let ok = client
        .get(format!("{}/logo/CCTV-1.png", app.base_url))
        .send()
        .await
        .expect("logo request");
    assert_eq!(ok.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        ok.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        ok.bytes().await.expect("logo body").as_ref(),
        b"local-png-bytes"
    );

    let missing = client
        .get(format!("{}/logo/missing.png", app.base_url))
        .send()
        .await
        .expect("missing logo request");
    assert_eq!(missing.status().as_u16(), StatusCode::NOT_FOUND.as_u16());

    for path in [
        "/logo/..%2Fsecret.png",
        "/logo/%2e%2e%2fsecret.png",
        "/logo/..%5Csecret.png",
        "/logo/not-an-image.txt",
    ] {
        let response = client
            .get(format!("{}{path}", app.base_url))
            .send()
            .await
            .expect("traversal request");
        assert_ne!(
            response.status().as_u16(),
            StatusCode::OK.as_u16(),
            "{path} must not serve a file"
        );
        let body = response.bytes().await.expect("error body");
        assert!(!String::from_utf8_lossy(&body).contains("must-not-leak"));
    }

    let m3u = client
        .get(format!("{}/m3u", app.base_url))
        .send()
        .await
        .expect("m3u request")
        .text()
        .await
        .expect("m3u body");
    assert!(m3u.contains("tvg-logo=\"http://home.lan:28001/logo/CCTV-1.png\""));
    assert!(!m3u.contains("fanmingming.cn"));
    app.stop().await;

    // The explicit legacy switch preserves the previously rewritten external logo.
    let mut legacy = base_settings(&output_dir, &runtime_dir);
    legacy.logo_dir = Some(logo_dir);
    legacy.logo_legacy_external = true;
    let app = TestApp::start(legacy).await;
    let legacy_m3u = client
        .get(format!("{}/m3u", app.base_url))
        .send()
        .await
        .expect("legacy m3u request")
        .text()
        .await
        .expect("legacy m3u body");
    assert!(legacy_m3u.contains("https://fanmingming.cn/tv/CCTV1.png"));
    assert!(!legacy_m3u.contains("http://home.lan:28001/logo/CCTV-1.png"));
    app.stop().await;
}

#[tokio::test]
async fn log_routes_map_content_and_run_states_to_expected_statuses() {
    let directory = tempdir().expect("temp dir");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(output_dir.join("log")).expect("log dir");
    fs::create_dir_all(output_dir.join("data")).expect("data dir");
    let app = TestApp::start(base_settings(&output_dir, &runtime_dir)).await;
    let client = reqwest::Client::new();

    for path in [
        "/log/result",
        "/log/speed-test?format=json",
        "/log/statistic",
        "/log/unmatch?format=jsonl",
    ] {
        let response = client
            .get(format!("{}{path}", app.base_url))
            .send()
            .await
            .expect("never-run log request");
        assert_eq!(
            response.status().as_u16(),
            StatusCode::NOT_FOUND.as_u16(),
            "{path} before any run"
        );
        let body: Value = response.json().await.expect("status JSON");
        assert_eq!(body["status"], "never_run");
    }

    fs::write(output_dir.join("log").join("result.log"), "ok line\n").expect("result log");
    fs::write(
        output_dir.join("log").join("result.jsonl"),
        "{\"event\":\"speed_test.valid_result\"}\n",
    )
    .expect("result jsonl");
    let text = client
        .get(format!("{}/log/result", app.base_url))
        .send()
        .await
        .expect("text log request");
    assert_eq!(text.status().as_u16(), StatusCode::OK.as_u16());
    assert!(text.text().await.expect("text body").contains("ok line"));
    let json = client
        .get(format!("{}/log/result?format=json", app.base_url))
        .send()
        .await
        .expect("json log request");
    assert_eq!(json.status().as_u16(), StatusCode::OK.as_u16());
    assert_eq!(
        json.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/x-ndjson")
    );
    assert!(
        json.text()
            .await
            .expect("json body")
            .contains("valid_result")
    );

    fs::write(output_dir.join("log").join("result.log"), b"").expect("empty log");
    fs::create_dir_all(output_dir.join("data")).expect("data dir");
    for (state, expected) in [
        ("running", StatusCode::ACCEPTED),
        ("failed", StatusCode::SERVICE_UNAVAILABLE),
        ("cancelled", StatusCode::CONFLICT),
        ("completed_empty", StatusCode::NOT_FOUND),
    ] {
        fs::write(
            output_dir.join("data").join("run_state.json"),
            format!("{{\"status\":\"{state}\",\"run_id\":\"r-{state}\"}}"),
        )
        .expect("run state");
        let response = client
            .get(format!("{}/log/result", app.base_url))
            .send()
            .await
            .expect("state log request");
        assert_eq!(
            response.status().as_u16(),
            expected.as_u16(),
            "state={state}"
        );
        let body: Value = response.json().await.expect("state JSON");
        assert_eq!(body["status"], state);
    }

    // The remaining path aliases share the same file/state logic.
    fs::write(output_dir.join("log").join("speed_test.log"), "speed\n").expect("speed log");
    let response = client
        .get(format!("{}/log/speed-test", app.base_url))
        .send()
        .await
        .expect("speed log");
    assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
    assert!(response.text().await.unwrap().contains("speed"));

    app.stop().await;
}

#[tokio::test]
async fn loopback_apis_expose_health_runtime_epg_update_and_switch_fields() {
    let directory = tempdir().expect("temp dir");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(output_dir.join("data")).expect("data dir");
    fs::create_dir_all(output_dir.join("epg")).expect("epg dir");
    fs::write(
        output_dir.join("data").join("run_state.json"),
        "{\"status\":\"completed\",\"run_id\":\"run-42\",\"updated_at\":\"2026-12-30T12:00:00.000Z\"}",
    )
    .expect("run state");
    fs::write(
        output_dir.join("epg").join("status.json"),
        "{\"status\":\"completed\",\"channels\":1,\"programmes\":2}",
    )
    .expect("epg status");
    let app = TestApp::start(base_settings(&output_dir, &runtime_dir)).await;
    let client = reqwest::Client::new();

    let health = client
        .get(format!("{}/api/health", app.base_url))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status().as_u16(), StatusCode::OK.as_u16());
    let health: Value = health.json().await.expect("health JSON");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["update"]["run_id"], "run-42");
    assert_eq!(health["epg"]["programmes"], 2);
    assert_eq!(health["scheduler"]["mode"], "interval");

    let runtime = client
        .get(format!("{}/api/runtime", app.base_url))
        .send()
        .await
        .expect("runtime")
        .json::<Value>()
        .await
        .expect("runtime JSON");
    assert!(runtime["recent_switches"].is_array());
    assert!(runtime["scheduler"].is_object());

    let epg = client
        .get(format!("{}/api/epg/status", app.base_url))
        .send()
        .await
        .expect("epg status")
        .json::<Value>()
        .await
        .expect("epg JSON");
    assert_eq!(epg["status"], "completed");

    let update = client
        .get(format!("{}/api/update/status", app.base_url))
        .send()
        .await
        .expect("update status")
        .json::<Value>()
        .await
        .expect("update JSON");
    assert_eq!(update["status"], "completed");
    assert_eq!(update["run_id"], "run-42");
    assert_eq!(update["scheduler"]["mode"], "interval");

    let remote = client
        .get(format!("{}/api/health", app.base_url))
        .header("x-real-ip", "203.0.113.50")
        .send()
        .await
        .expect("remote health");
    assert_eq!(remote.status().as_u16(), StatusCode::FORBIDDEN.as_u16());

    tokio::time::sleep(Duration::from_millis(1)).await;
    app.stop().await;
}

#[tokio::test]
async fn ipv4_and_ipv6_compat_routes_serve_family_files_with_rewritten_urls() {
    let directory = tempdir().expect("temp dir");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(output_dir.join("ipv4")).expect("ipv4 dir");
    fs::create_dir_all(output_dir.join("ipv6")).expect("ipv6 dir");

    let ipv4_m3u = "#EXTM3U x-tvg-url=\"http://home.lan:28000/epg/epg.gz\"\n\
         #EXTINF:-1 tvg-id=\"CCTV-1\" group-title=\"央视\",CCTV-1\n\
         http://home.lan:28000/hls/aaaaaaaaaaaaaaaaaaaaaaaa.m3u8\n";
    let ipv4_txt =
        "📺央视频道,#genre#\nCCTV-1,http://home.lan:28000/hls/aaaaaaaaaaaaaaaaaaaaaaaa.m3u8\n";
    let ipv6_txt =
        "📺央视频道,#genre#\nCCTV-1,http://home.lan:28000/hls/bbbbbbbbbbbbbbbbbbbbbbbb.m3u8\n";
    fs::write(output_dir.join("ipv4/result.m3u"), ipv4_m3u).expect("ipv4 result m3u");
    fs::write(output_dir.join("ipv4/result.txt"), ipv4_txt).expect("ipv4 result txt");
    fs::write(output_dir.join("ipv4/hls.m3u"), ipv4_m3u).expect("ipv4 hls m3u");
    fs::write(output_dir.join("ipv4/hls.txt"), ipv4_txt).expect("ipv4 hls txt");
    // IPv6 only has txt files: `/ipv6` and `/hls/ipv6` must fall back to txt.
    fs::write(output_dir.join("ipv6/result.txt"), ipv6_txt).expect("ipv6 result txt");
    fs::write(output_dir.join("ipv6/hls.txt"), ipv6_txt).expect("ipv6 hls txt");

    let app = TestApp::start(base_settings(&output_dir, &runtime_dir)).await;
    let client = reqwest::Client::new();

    let cases = [
        (
            "/ipv4",
            "application/vnd.apple.mpegurl; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/ipv4/m3u",
            "application/vnd.apple.mpegurl; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/ipv4/txt",
            "text/plain; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/hls/ipv4",
            "application/vnd.apple.mpegurl; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/hls/ipv4/m3u",
            "application/vnd.apple.mpegurl; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/hls/ipv4/txt",
            "text/plain; charset=utf-8",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        (
            "/ipv6",
            "text/plain; charset=utf-8",
            "bbbbbbbbbbbbbbbbbbbbbbbb",
        ),
        (
            "/ipv6/txt",
            "text/plain; charset=utf-8",
            "bbbbbbbbbbbbbbbbbbbbbbbb",
        ),
        (
            "/hls/ipv6",
            "text/plain; charset=utf-8",
            "bbbbbbbbbbbbbbbbbbbbbbbb",
        ),
        (
            "/hls/ipv6/txt",
            "text/plain; charset=utf-8",
            "bbbbbbbbbbbbbbbbbbbbbbbb",
        ),
    ];
    for (path, expected_type, marker) in cases {
        let response = client
            .get(format!("{}{path}", app.base_url))
            .send()
            .await
            .expect("family compat request");
        assert_eq!(
            response.status().as_u16(),
            StatusCode::OK.as_u16(),
            "{path} must be 200"
        );
        assert_eq!(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(expected_type),
            "{path} content-type"
        );
        let body = response.text().await.expect("family compat body");
        assert!(body.contains(marker), "{path} body must contain {marker}");
        assert!(
            body.contains("http://home.lan:28001"),
            "{path} must rewrite PUBLIC_URL"
        );
        assert!(
            !body.contains("http://home.lan:28000"),
            "{path} must not keep legacy origin"
        );
    }

    // Missing per-family m3u files still return 404 instead of falling back.
    for path in ["/ipv6/m3u", "/hls/ipv6/m3u"] {
        let response = client
            .get(format!("{}{path}", app.base_url))
            .send()
            .await
            .expect("missing family m3u request");
        assert_eq!(
            response.status().as_u16(),
            StatusCode::NOT_FOUND.as_u16(),
            "{path} must be 404"
        );
    }
    app.stop().await;
}

#[tokio::test]
async fn ipv4_and_ipv6_compat_routes_return_404_without_family_files() {
    let directory = tempdir().expect("temp dir");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(&output_dir).expect("output dir");
    let app = TestApp::start(base_settings(&output_dir, &runtime_dir)).await;
    let client = reqwest::Client::new();

    for path in [
        "/ipv4",
        "/ipv4/m3u",
        "/ipv4/txt",
        "/ipv6",
        "/ipv6/m3u",
        "/ipv6/txt",
        "/hls/ipv4",
        "/hls/ipv4/m3u",
        "/hls/ipv4/txt",
        "/hls/ipv6",
        "/hls/ipv6/m3u",
        "/hls/ipv6/txt",
    ] {
        let response = client
            .get(format!("{}{path}", app.base_url))
            .send()
            .await
            .expect("missing family request");
        assert_eq!(
            response.status().as_u16(),
            StatusCode::NOT_FOUND.as_u16(),
            "{path} must be 404 when family files are absent"
        );
    }
    app.stop().await;
}
