//! IPv6 dual-stack listener and loopback authorization integration tests.
//!
//! Hosts without a usable IPv6 stack print an explicit `skipping ...` line and
//! return early instead of passing silently, so a missing IPv6 environment is
//! always visible in the test output.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use iptv_rs::app::{AppState, bind_listener, serve_with_shutdown};
use iptv_rs::catalog::Catalog;
use iptv_rs::config::Settings;
use iptv_rs::domain::channel::{ChannelDefinition, ChannelKey};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use socket2::SockRef;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Returns true when this host can bind and connect over IPv6 loopback.
async fn ipv6_loopback_available() -> bool {
    let listener = match TcpListener::bind("[::1]:0").await {
        Ok(listener) => listener,
        Err(_) => return false,
    };
    let Ok(addr) = listener.local_addr() else {
        return false;
    };
    match TcpStream::connect(addr).await {
        Ok(stream) => {
            drop(stream);
            true
        }
        Err(_) => false,
    }
}

async fn require_ipv6_loopback(test_name: &str) -> bool {
    if ipv6_loopback_available().await {
        return true;
    }
    eprintln!("skipping {test_name}: IPv6 loopback ([::1]) is not available in this environment");
    false
}

struct TestServer {
    _dir: TempDir,
    port: u16,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(listen: SocketAddr) -> Self {
        Self::start_with_catalog(listen, Catalog::default()).await
    }

    async fn start_with_catalog(listen: SocketAddr, catalog: Catalog) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let output_dir = dir.path().join("output");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&output_dir).expect("create output dir");
        let settings = Settings {
            listen,
            output_dir,
            runtime_dir: Some(runtime_dir),
            public_url: Some("http://home.lan:28001".to_string()),
            ..Settings::default()
        };
        let state = AppState::new(settings, catalog).await.expect("app state");
        let listener = bind_listener(listen).await.expect("bind test listener");
        let port = listener.local_addr().expect("listener address").port();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let retained_state = state.clone();
        let join = tokio::spawn(async move {
            let _ = serve_with_shutdown(listener, state, async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            _dir: dir,
            port,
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

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client")
}

fn v4_url(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}{path}")
}

fn v6_url(port: u16, path: &str) -> String {
    format!("http://[::1]:{port}{path}")
}

#[tokio::test]
async fn unspecified_v4_listen_binds_explicit_dual_stack_and_serves_both_loopbacks() {
    if !require_ipv6_loopback(
        "unspecified_v4_listen_binds_explicit_dual_stack_and_serves_both_loopbacks",
    )
    .await
    {
        return;
    }

    // The production compose command still passes `--listen 0.0.0.0:28001`.
    // Binding it must produce an explicit dual-stack IPv6 socket (`IPV6_V6ONLY=0`).
    let probe = bind_listener("0.0.0.0:0".parse().expect("listen addr"))
        .await
        .expect("dual-stack bind");
    let probe_addr = probe.local_addr().expect("probe address");
    assert!(
        probe_addr.is_ipv6() && probe_addr.ip().is_unspecified(),
        "0.0.0.0 must expand to [::], got {probe_addr}"
    );
    assert!(
        !SockRef::from(&probe).only_v6().expect("read IPV6_V6ONLY"),
        "dual-stack listener must explicitly set IPV6_V6ONLY=0"
    );
    drop(probe);

    let server = TestServer::start("0.0.0.0:0".parse().expect("listen addr")).await;
    let client = client();

    // Existing healthcheck path over IPv4 and the new IPv6 path both work.
    for (label, url) in [
        ("ipv4", v4_url(server.port, "/stat")),
        ("ipv6", v6_url(server.port, "/stat")),
    ] {
        let response = client.get(&url).send().await.expect("stat request");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{label} /stat healthcheck path"
        );
    }

    // Loopback runtime APIs: IPv4 clients reach the dual-stack socket as
    // ::ffff:127.0.0.1 and must still be treated as loopback.
    for (label, base) in [
        ("ipv4", format!("http://127.0.0.1:{}", server.port)),
        ("ipv6", format!("http://[::1]:{}", server.port)),
    ] {
        for path in [
            "/api/runtime",
            "/api/health",
            "/api/runtime/identity",
            "/api/epg/status",
            "/api/update/status",
            "/api/rtmp/runtime",
        ] {
            let response = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .expect("api request");
            assert_eq!(response.status(), StatusCode::OK, "{label} {path}");
        }

        let runtime: Value = client
            .get(format!("{base}/api/runtime"))
            .send()
            .await
            .expect("runtime")
            .json()
            .await
            .expect("runtime JSON");
        assert!(runtime["scheduler"].is_object(), "{label} runtime shape");

        let health: Value = client
            .get(format!("{base}/api/health"))
            .send()
            .await
            .expect("health")
            .json()
            .await
            .expect("health JSON");
        assert_eq!(health["status"], "ok", "{label} health status");

        let reload = client
            .post(format!("{base}/api/reload"))
            .send()
            .await
            .expect("reload");
        assert_eq!(reload.status(), StatusCode::OK, "{label} POST /api/reload");
    }

    server.stop().await;
}

#[tokio::test]
async fn dual_stack_loopback_api_normalizes_mapped_peers_and_forwarding_headers() {
    if !require_ipv6_loopback(
        "dual_stack_loopback_api_normalizes_mapped_peers_and_forwarding_headers",
    )
    .await
    {
        return;
    }

    let server = TestServer::start("0.0.0.0:0".parse().expect("listen addr")).await;
    let client = client();
    let v4_runtime = v4_url(server.port, "/api/runtime");
    let v6_runtime = v6_url(server.port, "/api/runtime");

    // IPv4-mapped loopback and native IPv6 loopback in forwarding headers are
    // loopback clients.
    for (header, value) in [
        ("x-real-ip", "::ffff:127.0.0.1"),
        ("x-forwarded-for", "::ffff:127.0.0.1"),
        ("x-real-ip", "::1"),
        ("x-forwarded-for", "::1"),
    ] {
        let response = client
            .get(&v4_runtime)
            .header(header, value)
            .send()
            .await
            .expect("loopback forwarding header");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{header}: {value} must remain loopback"
        );
    }

    // IPv4-mapped non-loopback addresses must not be misread as native IPv6.
    for (header, value) in [
        ("x-real-ip", "::ffff:192.168.2.50"),
        ("x-forwarded-for", "::ffff:192.168.2.50"),
        ("x-forwarded-for", "::ffff:203.0.113.10"),
        ("x-forwarded-for", "192.168.2.50"),
        ("x-forwarded-for", "2001:db8::1"),
    ] {
        let response = client
            .get(&v4_runtime)
            .header(header, value)
            .send()
            .await
            .expect("remote forwarding header");
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{header}: {value} must be rejected"
        );
        let body: Value = response.json().await.expect("error JSON");
        assert_eq!(body["error"], "loopback_only", "{header}: {value}");
    }

    // POST /api/reload shares the same loopback authorization.
    let reload = client
        .post(v4_url(server.port, "/api/reload"))
        .header("x-forwarded-for", "::ffff:192.168.2.50")
        .send()
        .await
        .expect("remote reload");
    assert_eq!(reload.status(), StatusCode::FORBIDDEN);
    let reload = client
        .post(v4_url(server.port, "/api/reload"))
        .header("x-forwarded-for", "::ffff:127.0.0.1")
        .send()
        .await
        .expect("loopback reload");
    assert_eq!(reload.status(), StatusCode::OK);

    // Native IPv6 peers follow the same mapped-normalization rules.
    let response = client
        .get(&v6_runtime)
        .header("x-forwarded-for", "::ffff:127.0.0.1")
        .send()
        .await
        .expect("v6 mapped loopback header");
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .get(&v6_runtime)
        .header("x-forwarded-for", "::ffff:192.168.2.50")
        .send()
        .await
        .expect("v6 mapped remote header");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    server.stop().await;
}

#[tokio::test]
async fn dual_stack_accept_reports_mapped_ipv4_peer_and_specific_v6_is_v6only() {
    if !require_ipv6_loopback(
        "dual_stack_accept_reports_mapped_ipv4_peer_and_specific_v6_is_v6only",
    )
    .await
    {
        return;
    }

    // The dual-stack socket reports an IPv4 client as ::ffff:127.0.0.1, which
    // is exactly why loopback authorization normalizes mapped addresses.
    let listener = bind_listener("0.0.0.0:0".parse().expect("listen addr"))
        .await
        .expect("dual-stack bind");
    let port = listener.local_addr().expect("listener address").port();
    let accept = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.expect("accept");
        drop(stream);
        peer
    });
    let v4_client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("IPv4 connect to dual-stack listener");
    drop(v4_client);
    let peer = accept.await.expect("accept task");
    assert_eq!(
        peer.ip(),
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
        "IPv4 peer on dual-stack socket must be IPv4-mapped, got {peer}"
    );

    // An explicit IPv6 loopback address is bound IPv6-only with IPV6_V6ONLY=1.
    let v6_listener = bind_listener("[::1]:0".parse().expect("listen addr"))
        .await
        .expect("IPv6-only bind");
    let v6_addr = v6_listener.local_addr().expect("IPv6 listener address");
    assert_eq!(v6_addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    assert!(
        SockRef::from(&v6_listener)
            .only_v6()
            .expect("read IPV6_V6ONLY"),
        "explicit IPv6 listener must set IPV6_V6ONLY=1"
    );
    drop(v6_listener);

    let server = TestServer::start("[::1]:0".parse().expect("listen addr")).await;
    let client = client();
    let stat = client
        .get(v6_url(server.port, "/stat"))
        .send()
        .await
        .expect("IPv6 stat");
    assert_eq!(stat.status(), StatusCode::OK);
    let runtime = client
        .get(v6_url(server.port, "/api/runtime"))
        .send()
        .await
        .expect("IPv6 runtime");
    assert_eq!(runtime.status(), StatusCode::OK);
    let v4_connect = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).await;
    assert!(
        v4_connect.is_err(),
        "IPv6-only listener must not accept IPv4 connections"
    );
    server.stop().await;
}

/// Gate A HTTP semantics over the explicit dual-stack listener from both
/// IPv4-mapped (127.0.0.1) and native IPv6 (::1) loopback clients.
#[tokio::test]
async fn dual_stack_loopback_serves_gate_a_http_semantics() {
    if !require_ipv6_loopback("dual_stack_loopback_serves_gate_a_http_semantics").await {
        return;
    }
    let channel = ChannelDefinition {
        key: ChannelKey::from_names("GateA", "NoSource"),
        name: "NoSource".to_string(),
        category: "GateA".to_string(),
        candidates: Vec::new(),
    };
    let channel_key = channel.key.as_str().to_string();
    let server = TestServer::start_with_catalog(
        "0.0.0.0:0".parse().expect("listen addr"),
        Catalog::from_channels(vec![channel]),
    )
    .await;
    let client = client();

    for (label, base) in [
        ("ipv4", format!("http://127.0.0.1:{}", server.port)),
        ("ipv6", format!("http://[::1]:{}", server.port)),
    ] {
        // Loopback-only Gate A metadata APIs work on both socket families.
        for path in [
            "/api/runtime",
            "/api/generation",
            "/api/candidates",
            "/stat",
        ] {
            let response = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .expect("gate a api request");
            assert_eq!(response.status(), StatusCode::OK, "{label} {path}");
        }
        let runtime: Value = client
            .get(format!("{base}/api/runtime"))
            .send()
            .await
            .expect("runtime")
            .json()
            .await
            .expect("runtime JSON");
        assert!(
            runtime["catalog"]["ambiguous_legacy_policy"].is_string(),
            "{label} runtime catalog: {runtime}"
        );
        let candidates: Value = client
            .get(format!("{base}/api/candidates"))
            .send()
            .await
            .expect("candidates")
            .json()
            .await
            .expect("candidates JSON");
        assert_eq!(
            candidates["channels"][0]["channel_key"],
            channel_key.as_str()
        );

        // A known channel without candidates returns the Gate A 503 shape
        // (Retry-After + Cache-Control: no-store + JSON error_code).
        let unavailable = client
            .get(format!("{base}/hls/{channel_key}.m3u8"))
            .send()
            .await
            .expect("no-candidate playlist");
        assert_eq!(
            unavailable.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{label} no-candidate playlist status"
        );
        assert_eq!(
            unavailable
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok()),
            Some("2"),
            "{label} Retry-After"
        );
        assert_eq!(
            unavailable
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store"),
            "{label} Cache-Control"
        );
        let body: Value = unavailable.json().await.expect("503 JSON");
        assert_eq!(body["error_code"], "no_candidates", "{label} {body}");

        // Unknown channel is a JSON 404, not an unrelated HTML/empty response.
        let missing = client
            .get(format!("{base}/hls/unknown-channel.m3u8"))
            .send()
            .await
            .expect("unknown playlist");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body: Value = missing.json().await.expect("404 JSON");
        assert_eq!(body["error_code"], "channel_not_found", "{label} {body}");
    }

    server.stop().await;
}
