//! Axum application assembly and graceful server startup.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Instant;

use anyhow::{Context, Result};
use axum::Router;
use axum::routing::{get, post};
use chrono::{SecondsFormat, Utc};
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::catalog::Catalog;
use crate::config::Settings;
use crate::hls::Registry;
use crate::http::routes;
use crate::scheduler::{SchedulerConfig, SchedulerStatus};

/// Shared immutable HTTP application state.
#[derive(Clone)]
pub struct AppState {
    pub registry: Registry,
    pub scheduler: SchedulerStatus,
    pub started_at: String,
    pub version: &'static str,
    started_instant: Instant,
}

impl AppState {
    /// Builds the channel registry and capture startup metadata.
    pub async fn new(settings: Settings, catalog: Catalog) -> Result<Self> {
        let scheduler = SchedulerStatus::for_config(&SchedulerConfig::from_settings(&settings));
        let registry = Registry::new(settings, catalog).await?;
        Ok(Self {
            registry,
            scheduler,
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            version: env!("CARGO_PKG_VERSION"),
            started_instant: Instant::now(),
        })
    }

    /// Returns process uptime in seconds.
    pub fn uptime_seconds(&self) -> f64 {
        self.started_instant.elapsed().as_secs_f64()
    }

    /// Stops all channel actors and cleans runtime HLS files.
    pub async fn shutdown(&self) {
        self.registry.shutdown_all().await;
    }
}

/// Builds the complete compatibility router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(routes::serve_root))
        .route("/m3u", get(routes::serve_m3u))
        .route("/txt", get(routes::serve_txt))
        .route("/content", get(routes::serve_content))
        .route("/hls", get(routes::serve_hls_root))
        .route("/ipv4", get(routes::serve_ipv4_root))
        .route("/ipv6", get(routes::serve_ipv6_root))
        .route("/ipv4/m3u", get(routes::serve_ipv4_m3u))
        .route("/ipv4/txt", get(routes::serve_ipv4_txt))
        .route("/ipv6/m3u", get(routes::serve_ipv6_m3u))
        .route("/ipv6/txt", get(routes::serve_ipv6_txt))
        .route("/hls/m3u", get(routes::serve_hls_m3u))
        .route("/hls/txt", get(routes::serve_hls_txt))
        .route("/hls/ipv4", get(routes::serve_hls_ipv4_root))
        .route("/hls/ipv6", get(routes::serve_hls_ipv6_root))
        .route("/hls/ipv4/m3u", get(routes::serve_hls_ipv4_m3u))
        .route("/hls/ipv4/txt", get(routes::serve_hls_ipv4_txt))
        .route("/hls/ipv6/m3u", get(routes::serve_hls_ipv6_m3u))
        .route("/hls/ipv6/txt", get(routes::serve_hls_ipv6_txt))
        .route("/hls/:name", get(routes::serve_hls_file))
        .route("/hls/:channel/:file", get(routes::serve_hls_nested_file))
        .route("/logo/*filename", get(routes::serve_logo))
        .route("/epg/epg.xml", get(routes::serve_epg_xml))
        .route("/epg/epg.gz", get(routes::serve_epg_gz))
        .route("/log/:kind", get(routes::serve_log))
        .route("/api/health", get(routes::api_health))
        .route("/api/runtime", get(routes::api_runtime))
        .route("/api/rtmp/runtime", get(routes::api_runtime))
        .route("/api/runtime/identity", get(routes::api_identity))
        .route("/api/epg/status", get(routes::api_epg_status))
        .route("/api/update/status", get(routes::api_update_status))
        .route("/api/reload", post(routes::api_reload))
        .route("/stat", get(routes::stat_xml))
        .route("/on_done", post(routes::on_done))
        .fallback(routes::not_found)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Serves the router with `ConnectInfo` attached for loopback checks.
pub async fn serve_with_shutdown(
    listener: TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let app = router(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .context("axum server failed")
}

/// Waits for SIGINT or SIGTERM for graceful shutdown.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(error) => {
                    tracing::warn!(%error, "failed to install SIGTERM handler");
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
