//! Axum application assembly and graceful server startup.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Instant;

use anyhow::{Context, Result};
use axum::Router;
use axum::http::{HeaderName, header};
use axum::routing::{get, post};
use chrono::{SecondsFormat, Utc};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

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

/// Socket plan for a configured listen address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenPlan {
    /// One IPv6 socket with `IPV6_V6ONLY=0` that accepts both IPv4 clients
    /// (reported as `::ffff:a.b.c.d`) and native IPv6 clients on the same port.
    DualStack(SocketAddr),
    /// One IPv6-only socket with `IPV6_V6ONLY=1` for an explicit IPv6 address.
    Ipv6Only(SocketAddr),
    /// One plain IPv4 socket for an explicit IPv4 address.
    Ipv4Only(SocketAddr),
}

/// Chooses the socket plan for a configured `--listen` address.
///
/// Unspecified addresses (`0.0.0.0:port`, used by the production compose
/// command, and `[::]:port`) are bound as a single dual-stack IPv6 socket on
/// `[::]:port` with `IPV6_V6ONLY=0` set explicitly, never relying on the
/// kernel `bindv6only` default. That keeps the `127.0.0.1:28001` health check
/// working while `[::1]:28001` and the container's IPv6 address become
/// reachable.
///
/// Explicit addresses keep their family: `127.0.0.1:port` stays IPv4-only and
/// `[::1]:port` is bound IPv6-only with `IPV6_V6ONLY=1`.
pub fn listen_plan(addr: SocketAddr) -> ListenPlan {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => ListenPlan::DualStack(SocketAddr::new(
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            v4.port(),
        )),
        SocketAddr::V4(_) => ListenPlan::Ipv4Only(addr),
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => ListenPlan::DualStack(addr),
        SocketAddr::V6(_) => ListenPlan::Ipv6Only(addr),
    }
}

/// Binds the configured listen address with explicit socket family options.
///
/// See [`listen_plan`] for how addresses map to socket families. An
/// unspecified IPv4 address expands to dual-stack; when this host has no
/// usable IPv6 stack the bind falls back to IPv4-only with a warning so
/// existing IPv4-only deployments still start.
pub async fn bind_listener(addr: SocketAddr) -> Result<TcpListener> {
    let listener = match listen_plan(addr) {
        ListenPlan::DualStack(v6_addr) => match bind_v6_socket(v6_addr, false) {
            Ok(listener) => {
                info!(%addr, bound = %v6_addr, ipv6_v6only = false, "bound dual-stack listener");
                listener
            }
            Err(error) if addr.is_ipv4() => {
                warn!(%addr, %error, "dual-stack bind failed; falling back to IPv4-only listener");
                bind_v4_socket(addr).with_context(|| {
                    format!("failed to bind listen address {addr} (dual-stack error: {error})")
                })?
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to bind dual-stack listen address {addr}"));
            }
        },
        ListenPlan::Ipv6Only(v6_addr) => bind_v6_socket(v6_addr, true)
            .with_context(|| format!("failed to bind IPv6-only listen address {addr}"))?,
        ListenPlan::Ipv4Only(v4_addr) => bind_v4_socket(v4_addr)
            .with_context(|| format!("failed to bind IPv4-only listen address {addr}"))?,
    };
    TcpListener::from_std(listener).context("failed to register listener with the Tokio reactor")
}

fn bind_v6_socket(addr: SocketAddr, only_v6: bool) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    // Do not rely on net.ipv6.bindv6only: dual-stack listeners set 0 and
    // address-specific IPv6 listeners set 1 explicitly before bind.
    socket.set_only_v6(only_v6)?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

fn bind_v4_socket(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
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
        .route(
            "/data/candidate-pool.v1.json",
            get(routes::serve_candidate_pool),
        )
        .route(
            "/data/candidate-metadata.json",
            get(routes::serve_candidate_metadata),
        )
        .route("/epg/epg.xml", get(routes::serve_epg_xml))
        .route("/epg/epg.gz", get(routes::serve_epg_gz))
        .route("/log/:kind", get(routes::serve_log))
        .route("/api/health", get(routes::api_health))
        .route("/api/runtime", get(routes::api_runtime))
        .route("/api/generation", get(routes::api_generation))
        .route("/api/candidates", get(routes::api_candidates))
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
                .allow_headers(Any)
                // H5/browser verifiers must be able to read Retry-After (and
                // range/ambiguity metadata) from cross-origin responses.
                .expose_headers(vec![
                    header::RETRY_AFTER,
                    header::CONTENT_LENGTH,
                    header::CONTENT_RANGE,
                    header::ACCEPT_RANGES,
                    header::CONTENT_TYPE,
                    HeaderName::from_static("x-iptv-ambiguous"),
                    HeaderName::from_static("x-iptv-canonical-channel-id"),
                ]),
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

#[cfg(test)]
mod tests {
    use super::{ListenPlan, listen_plan};
    use std::net::SocketAddr;

    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("valid socket address")
    }

    #[test]
    fn unspecified_addresses_plan_explicit_dual_stack_and_specific_ones_keep_family() {
        assert_eq!(
            listen_plan(addr("0.0.0.0:28001")),
            ListenPlan::DualStack(addr("[::]:28001"))
        );
        assert_eq!(
            listen_plan(addr("[::]:28001")),
            ListenPlan::DualStack(addr("[::]:28001"))
        );
        assert_eq!(
            listen_plan(addr("127.0.0.1:28001")),
            ListenPlan::Ipv4Only(addr("127.0.0.1:28001"))
        );
        assert_eq!(
            listen_plan(addr("[::1]:28001")),
            ListenPlan::Ipv6Only(addr("[::1]:28001"))
        );
    }
}
