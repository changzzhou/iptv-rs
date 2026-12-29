//! M4 scheduler integration: configured startup update, status API, graceful
//! SIGTERM and cancellation of an in-flight update.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use iptv_rs::update::{self, SpeedTestMode};
use serde_json::Value;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn write_serve_config(config_dir: &Path, public_url: &str) {
    fs::write(
        config_dir.join("config.ini"),
        format!(
            "[Settings]\n\
             source_file = config/demo.txt\n\
             local_file = config/local.txt\n\
             open_local = True\n\
             open_subscribe = False\n\
             open_update = True\n\
             update_startup = True\n\
             update_mode = interval\n\
             update_interval = 0\n\
             time_zone = Asia/Shanghai\n\
             open_epg = False\n\
             open_m3u_result = True\n\
             open_rtmp = True\n\
             speed_test_mode = manual\n\
             public_url = {public_url}\n\
             logo_type = png\n"
        ),
    )
    .expect("config.ini");
    fs::write(config_dir.join("demo.txt"), "央视,#genre#\nCCTV-1\n").expect("template");
    fs::write(config_dir.join("alias.txt"), "CCTV-1,CCTV1,CCTV-1高清\n").expect("alias");
    fs::write(
        config_dir.join("local.txt"),
        "CCTV-1,http://example.invalid/live/cctv1.m3u8\n",
    )
    .expect("local");
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("temporary listener");
    listener.local_addr().expect("address").port()
}

#[tokio::test]
async fn serve_update_startup_runs_scheduled_update_and_shuts_down_on_sigterm() {
    let directory = tempdir().expect("temp dir");
    let config_dir = directory.path().join("config");
    let output_dir = directory.path().join("output");
    let runtime_dir = directory.path().join("runtime");
    fs::create_dir_all(&config_dir).expect("config dir");
    let port = free_port().await;
    let public_url = format!("http://127.0.0.1:{port}");
    write_serve_config(&config_dir, &public_url);

    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iptv-rs"))
        .arg("serve")
        .arg("--config-dir")
        .arg(&config_dir)
        .arg("--output-dir")
        .arg(&output_dir)
        .arg("--runtime-dir")
        .arg(&runtime_dir)
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--ffmpeg")
        .arg("/usr/local/bin/ffmpeg")
        .arg("--ffprobe")
        .arg("/usr/local/bin/ffprobe")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("serve process");
    let pid = child.id().expect("child pid");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .expect("HTTP client");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_status = Value::Null;
    loop {
        if let Ok(response) = client
            .get(format!("{public_url}/api/update/status"))
            .send()
            .await
        {
            if response.status().as_u16() == StatusCode::OK.as_u16() {
                let value: Value = response.json().await.expect("update status JSON");
                if value["status"] == "completed" || value["status"] == "completed_empty" {
                    last_status = value;
                    break;
                }
                last_status = value;
            }
        }
        assert!(
            Instant::now() < deadline,
            "startup update did not complete; last status={last_status}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(last_status["scheduler"]["last_status"], "completed");
    assert_eq!(last_status["scheduler"]["mode"], "interval");
    assert!(last_status["status"] == "completed");
    let result_txt = fs::read_to_string(output_dir.join("result.txt")).expect("result.txt");
    assert!(result_txt.contains("CCTV-1,http://example.invalid/live/cctv1.m3u8"));

    let health: Value = client
        .get(format!("{public_url}/api/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health JSON");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["scheduler"]["last_status"], "completed");

    let terminate = std::process::Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("send SIGTERM");
    assert!(terminate.success());
    let mut child = child;
    let exit = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("server must stop after SIGTERM")
        .expect("wait for server");
    assert!(
        exit.success(),
        "server should exit cleanly after SIGTERM, got {exit:?}"
    );
}

async fn slow_subscription() -> Response {
    tokio::time::sleep(Duration::from_secs(10)).await;
    (StatusCode::OK, "#EXTM3U\n").into_response()
}

#[tokio::test]
async fn in_flight_update_cancellation_sets_run_state_and_returns_promptly() {
    let directory = tempdir().expect("temp dir");
    let config_dir = directory.path().join("config");
    let output_dir = directory.path().join("output");
    fs::create_dir_all(&config_dir).expect("config dir");
    let app = Router::new().route("/slow.m3u", get(slow_subscription));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("slow listener");
    let address = listener.local_addr().expect("slow address");
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    fs::write(
        config_dir.join("config.ini"),
        "[Settings]\n\
         source_file = config/demo.txt\n\
         open_local = False\n\
         open_subscribe = True\n\
         open_epg = False\n\
         speed_test_mode = manual\n\
         request_timeout = 8\n\
         public_url = http://home.lan:28000\n",
    )
    .expect("config.ini");
    fs::write(config_dir.join("demo.txt"), "央视,#genre#\nCCTV-1\n").expect("template");
    fs::write(
        config_dir.join("user_subscribe.txt"),
        format!("http://{address}/slow.m3u\n"),
    )
    .expect("subscribe list");

    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let task_output_dir = output_dir.clone();
    let task = tokio::spawn(async move {
        update::run_update_cancellable(
            &config_dir,
            &task_output_dir,
            update::UpdateCliOverrides {
                mode: Some(SpeedTestMode::Manual),
                ..update::UpdateCliOverrides::default()
            },
            cancel_rx,
        )
        .await
    });

    let state_path = output_dir.join("data").join("run_state.json");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(text) = fs::read_to_string(&state_path) {
            if text.contains("\"running\"") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "run_state never entered running");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel_tx.send(true).expect("cancel signal");

    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancelled update must finish promptly")
        .expect("update task join");
    assert!(result.expect("cancelled update result").is_none());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation should abort the delayed subscription fetch immediately"
    );
    let run_state: Value =
        serde_json::from_slice(&fs::read(&state_path).expect("run_state after cancellation"))
            .expect("run_state JSON");
    assert_eq!(run_state["status"], "cancelled");

    let _ = shutdown_tx.send(());
    let _ = join.await;
}
