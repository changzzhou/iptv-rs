//! Compatibility routes, HLS delivery and the loopback runtime API.

use std::net::SocketAddr;
use std::path::Path as FsPath;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, OriginalUri, Path, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    RANGE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::app::AppState;
use crate::domain::channel::ChannelState;
use crate::hls::channel_actor::{EnsureError, PlaylistWaitError};
use crate::hls::registry::{CompatArtifactError, ResolvedChannel};
use crate::hls::segment_store::{SegmentEntry, segment_name};
use crate::http::auth::is_loopback_request;
use crate::http::errors::{json_error, json_error_with};
use crate::logo::{LogoLookupError, content_type as logo_content_type, resolve_logo_file};
use crate::secrets::{display_url, redact_json, redact_text, url_hash};

const LEGACY_PUBLIC_ORIGIN: &str = "http://home.lan:28000";

/// Handles `GET /` by serving `result.m3u` when present, otherwise `result.txt`.
pub async fn serve_root(State(state): State<AppState>) -> Response {
    if has_compat_file(&state, "result.m3u") {
        serve_compat_file(
            &state,
            "result.m3u",
            "application/vnd.apple.mpegurl; charset=utf-8",
            Some("result.m3u"),
        )
        .await
    } else {
        serve_compat_file(&state, "result.txt", "text/plain; charset=utf-8", None).await
    }
}

/// Handles `GET /m3u`.
pub async fn serve_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "result.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("result.m3u"),
    )
    .await
}

/// Handles `GET /txt`.
pub async fn serve_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "result.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `GET /content`.
pub async fn serve_content(State(state): State<AppState>) -> Response {
    if has_compat_file(&state, "result.m3u") {
        serve_compat_file(&state, "result.m3u", "text/plain; charset=utf-8", None).await
    } else {
        serve_compat_file(&state, "result.txt", "text/plain; charset=utf-8", None).await
    }
}

/// Serves `<family>/result.m3u` when present, otherwise `<family>/result.txt`.
async fn serve_family_result_root(state: &AppState, family: &str) -> Response {
    let m3u = format!("{family}/result.m3u");
    if has_compat_file(state, &m3u) {
        serve_compat_file(
            state,
            &m3u,
            "application/vnd.apple.mpegurl; charset=utf-8",
            Some("result.m3u"),
        )
        .await
    } else {
        let txt = format!("{family}/result.txt");
        serve_compat_file(state, &txt, "text/plain; charset=utf-8", None).await
    }
}

/// Serves `<family>/hls.m3u` when present, otherwise `<family>/hls.txt`.
async fn serve_family_hls_root(state: &AppState, family: &str) -> Response {
    let m3u = format!("{family}/hls.m3u");
    if has_compat_file(state, &m3u) {
        serve_compat_file(
            state,
            &m3u,
            "application/vnd.apple.mpegurl; charset=utf-8",
            Some("hls.m3u"),
        )
        .await
    } else {
        let txt = format!("{family}/hls.txt");
        serve_compat_file(state, &txt, "text/plain; charset=utf-8", None).await
    }
}

/// Handles `GET /ipv4` (legacy per-family result endpoint).
pub async fn serve_ipv4_root(State(state): State<AppState>) -> Response {
    serve_family_result_root(&state, "ipv4").await
}

/// Handles `GET /ipv6`.
pub async fn serve_ipv6_root(State(state): State<AppState>) -> Response {
    serve_family_result_root(&state, "ipv6").await
}

/// Handles `GET /ipv4/m3u`.
pub async fn serve_ipv4_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "ipv4/result.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("result.m3u"),
    )
    .await
}

/// Handles `GET /ipv6/m3u`.
pub async fn serve_ipv6_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "ipv6/result.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("result.m3u"),
    )
    .await
}

/// Handles `GET /ipv4/txt`.
pub async fn serve_ipv4_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "ipv4/result.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `GET /ipv6/txt`.
pub async fn serve_ipv6_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "ipv6/result.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `GET /hls/ipv4` (legacy per-family HLS result endpoint).
pub async fn serve_hls_ipv4_root(State(state): State<AppState>) -> Response {
    serve_family_hls_root(&state, "ipv4").await
}

/// Handles `GET /hls/ipv6`.
pub async fn serve_hls_ipv6_root(State(state): State<AppState>) -> Response {
    serve_family_hls_root(&state, "ipv6").await
}

/// Handles `GET /hls/ipv4/m3u`.
pub async fn serve_hls_ipv4_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "ipv4/hls.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("hls.m3u"),
    )
    .await
}

/// Handles `GET /hls/ipv6/m3u`.
pub async fn serve_hls_ipv6_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "ipv6/hls.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("hls.m3u"),
    )
    .await
}

/// Handles `GET /hls/ipv4/txt`.
pub async fn serve_hls_ipv4_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "ipv4/hls.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `GET /hls/ipv6/txt`.
pub async fn serve_hls_ipv6_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "ipv6/hls.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `GET /hls`, preferring `hls.m3u` and falling back to `hls.txt`.
pub async fn serve_hls_root(State(state): State<AppState>) -> Response {
    if has_compat_file(&state, "hls.m3u") {
        serve_compat_file(
            &state,
            "hls.m3u",
            "application/vnd.apple.mpegurl; charset=utf-8",
            Some("hls.m3u"),
        )
        .await
    } else {
        serve_compat_file(&state, "hls.txt", "text/plain; charset=utf-8", None).await
    }
}

/// Handles `GET /hls/m3u`.
pub async fn serve_hls_m3u(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "hls.m3u",
        "application/vnd.apple.mpegurl; charset=utf-8",
        Some("hls.m3u"),
    )
    .await
}

/// Handles `GET /data/candidate-pool.v1.json` from the committed generation.
pub async fn serve_candidate_pool(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "data/candidate-pool.v1.json",
        "application/json",
        Some("candidate-pool.v1.json"),
    )
    .await
}

/// Handles `GET /data/candidate-metadata.json` from the committed generation.
pub async fn serve_candidate_metadata(State(state): State<AppState>) -> Response {
    serve_compat_file(
        &state,
        "data/candidate-metadata.json",
        "application/json",
        Some("candidate-metadata.json"),
    )
    .await
}

/// Reads an EPG output artifact.
///
/// EPG is produced by the EPG pipeline directly under `<output-dir>/epg/`
/// (outside the immutable generation), which is also what `/epg/epg.gz` and
/// `/api/epg/status` read. If a committed generation mirrors `epg/<file>` the
/// verified generation copy is preferred; otherwise the current output EPG is
/// read directly so `/epg/epg.xml` and `/epg/epg.gz` stay consistent even when
/// a generation pointer exists.
async fn read_epg_output(state: &AppState, filename: &str) -> Result<Vec<u8>, Response> {
    let relative = format!("epg/{filename}");
    if let Ok(Some(loaded)) = state.registry.current_generation()
        && loaded
            .manifest
            .mirror
            .iter()
            .any(|spec| spec.path == relative)
    {
        match state.registry.read_compat_artifact(&relative) {
            Ok(Some(bytes)) => return epg_non_empty(bytes),
            Ok(None) => {}
            Err(CompatArtifactError::NotInGeneration) => {}
            Err(CompatArtifactError::Failed(message)) => {
                return Err(service_unavailable(
                    state,
                    "epg_unavailable",
                    redact_text(&message),
                    json!({ "file": relative }),
                ));
            }
        }
    }
    let path = state
        .registry
        .settings()
        .output_dir
        .join("epg")
        .join(filename);
    match tokio::fs::read(&path).await {
        Ok(bytes) => epg_non_empty(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(json_error(
            StatusCode::NOT_FOUND,
            "epg_not_found",
            "EPG output is not available yet",
        )),
        Err(error) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "epg_read_failed",
            format!("cannot read EPG output: {error}"),
        )),
    }
}

fn epg_non_empty(bytes: Vec<u8>) -> Result<Vec<u8>, Response> {
    if bytes.is_empty() {
        Err(json_error(
            StatusCode::NOT_FOUND,
            "epg_empty",
            "EPG output is empty",
        ))
    } else {
        Ok(bytes)
    }
}

/// Handles `GET /epg/epg.xml`.
pub async fn serve_epg_xml(State(state): State<AppState>) -> Response {
    let bytes = match read_epg_output(&state, "epg.xml").await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let content = String::from_utf8_lossy(&bytes);
    let rewritten = rewrite_public_url(&content, state.registry.settings().public_url.as_deref());
    let mut response = Response::new(Body::from(rewritten));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=epg.xml"),
    );
    response
}

/// Handles `GET /epg/epg.gz` without decoding the gzip payload.
pub async fn serve_epg_gz(State(state): State<AppState>) -> Response {
    let bytes = match read_epg_output(&state, "epg.gz").await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=epg.gz"),
    );
    response
}

/// Handles `GET /logo/<filename>` using a traversal-safe local lookup.
pub async fn serve_logo(State(state): State<AppState>, Path(requested): Path<String>) -> Response {
    let root = state.registry.settings().effective_logo_dir();
    let lookup_name = requested.clone();
    let path =
        match tokio::task::spawn_blocking(move || resolve_logo_file(&root, &lookup_name)).await {
            Ok(result) => result,
            Err(error) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "logo_lookup_failed",
                    format!("logo lookup task failed: {error}"),
                );
            }
        };
    let path = match path {
        Ok(path) => path,
        Err(LogoLookupError::Invalid(message)) => {
            return json_error(StatusCode::BAD_REQUEST, "invalid_logo_filename", message);
        }
        Err(LogoLookupError::NotFound) => {
            return json_error(StatusCode::NOT_FOUND, "logo_not_found", "logo not found");
        }
    };
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json_error(StatusCode::NOT_FOUND, "logo_not_found", "logo not found");
        }
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "logo_read_failed",
                format!("cannot read logo: {error}"),
            );
        }
    };
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(logo_content_type(&requested)),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    if let Ok(disposition) = HeaderValue::from_str(&format!("inline; filename=\"{requested}\"")) {
        headers.insert(CONTENT_DISPOSITION, disposition);
    }
    response
}

#[derive(Debug, Deserialize, Default)]
pub struct LogQuery {
    format: Option<String>,
}

/// Handles the four compatibility log endpoints in text or JSONL form.
pub async fn serve_log(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    Query(query): Query<LogQuery>,
) -> Response {
    let Some(base) = log_file_base(&kind) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "log_not_found",
            "unknown log endpoint",
        );
    };
    let json_format = query.format.as_deref().is_some_and(|format| {
        matches!(
            format.to_ascii_lowercase().as_str(),
            "json" | "jsonl" | "ndjson"
        )
    });
    let filename = if json_format {
        format!("{base}.jsonl")
    } else {
        format!("{base}.log")
    };
    let path = state
        .registry
        .settings()
        .output_dir
        .join("log")
        .join(&filename);
    if let Ok(bytes) = tokio::fs::read(&path).await {
        if !bytes.is_empty() {
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static(if json_format {
                    "application/x-ndjson"
                } else {
                    "text/plain; charset=utf-8"
                }),
            );
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            return response;
        }
    }
    log_status_response(&state).await
}

fn log_file_base(kind: &str) -> Option<&'static str> {
    match kind {
        "result" => Some("result"),
        "speed-test" | "speed_test" => Some("speed_test"),
        "statistic" => Some("statistic"),
        "unmatch" => Some("unmatch"),
        _ => None,
    }
}

async fn log_status_response(state: &AppState) -> Response {
    let run_state = read_run_state_json(&state.registry.settings().output_dir).await;
    let status = run_state
        .as_ref()
        .and_then(|value| value.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("never_run");
    let (code, message) = match status {
        "running" => (
            StatusCode::ACCEPTED,
            "log is not available while an update is running",
        ),
        "failed" => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the last update failed before producing this log",
        ),
        "cancelled" => (
            StatusCode::CONFLICT,
            "the last update was cancelled before producing this log",
        ),
        "completed" | "completed_empty" => (
            StatusCode::NOT_FOUND,
            "the last update produced no content for this log",
        ),
        _ => (
            StatusCode::NOT_FOUND,
            "the update has never produced this log",
        ),
    };
    (
        code,
        Json(json!({
            "status": status,
            "message": message,
        })),
    )
        .into_response()
}

/// Handles `GET /hls/txt`.
pub async fn serve_hls_txt(State(state): State<AppState>) -> Response {
    serve_compat_file(&state, "hls.txt", "text/plain; charset=utf-8", None).await
}

/// Handles `/hls/<name>` where `<name>` is either a legacy id playlist or a
/// segment generated by the relay.
pub async fn serve_hls_file(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    reload_catalog_if_needed(&state).await;
    if let Some(identifier) = name.strip_suffix(".m3u8") {
        return serve_channel_playlist(&state, identifier, &method).await;
    }
    if let Some(segment_stem) = name.strip_suffix(".ts") {
        if let Some(entry) = state.registry.segment(segment_stem) {
            return serve_segment(&state, entry, &headers, &method).await;
        }
        if let Some(resolved) = state.registry.resolve_detailed(segment_stem) {
            if resolved.rejected {
                return ambiguous_legacy_response(&resolved);
            }
            let handle = resolved.handle;
            handle.touch();
            if let Some(entry) = state.registry.latest_published_segment(&handle) {
                return serve_segment(&state, entry, &headers, &method).await;
            }
            handle.record_segment_request(404, false);
            return json_error(
                StatusCode::NOT_FOUND,
                "segment_not_ready",
                "the channel has not published a segment yet",
            );
        }
        return json_error(
            StatusCode::NOT_FOUND,
            "segment_not_found",
            "requested segment does not exist",
        );
    }
    json_error(
        StatusCode::NOT_FOUND,
        "not_found",
        "only .m3u8 and .ts paths are served under /hls",
    )
}

/// Handles `/hls/<channel_key>/<file>.ts` as an alternate canonical segment
/// path without changing the flat output playlist.
pub async fn serve_hls_nested_file(
    State(state): State<AppState>,
    Path((channel_key, name)): Path<(String, String)>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    reload_catalog_if_needed(&state).await;
    let Some(sequence) = name
        .strip_suffix(".ts")
        .and_then(|stem| stem.parse::<u64>().ok())
    else {
        return json_error(
            StatusCode::NOT_FOUND,
            "segment_not_found",
            "nested segment paths must end in .ts with a numeric sequence",
        );
    };
    let Some(resolved) = state.registry.resolve_detailed(&channel_key) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "channel_not_found",
            "unknown channel",
        );
    };
    if resolved.rejected {
        return ambiguous_legacy_response(&resolved);
    }
    let handle = resolved.handle;
    handle.touch();
    let Some(entry) = state
        .registry
        .segment(&segment_name(&handle.actor_key(), sequence))
    else {
        handle.record_segment_request(404, false);
        return json_error(
            StatusCode::NOT_FOUND,
            "segment_not_found",
            "requested segment does not exist",
        );
    };
    serve_segment(&state, entry, &headers, &method).await
}

async fn reload_catalog_if_needed(state: &AppState) {
    if let Err(error) = state.registry.reload_if_changed().await {
        tracing::warn!(%error, "failed to reload channel catalog from output files");
    }
}

/// Ensures API handlers never mix a fresh generation pointer with a stale
/// catalog: reloads on marker or pointer change, and fails closed with 503
/// when the committed generation is invalid and cannot be recovered.
async fn ensure_catalog_fresh(state: &AppState) -> Option<Response> {
    match state.registry.reload_if_changed().await {
        Ok(_) => None,
        Err(error) => Some(service_unavailable(
            state,
            "generation_unavailable",
            redact_text(&format!(
                "failed to refresh catalog from committed generation: {error:#}"
            )),
            json!({}),
        )),
    }
}

async fn serve_channel_playlist(state: &AppState, identifier: &str, method: &Method) -> Response {
    let Some(resolved) = state.registry.resolve_detailed(identifier) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "channel_not_found",
            "unknown legacy result id, channel key or canonical channel id",
        );
    };
    if resolved.rejected {
        return ambiguous_legacy_response(&resolved);
    }
    let response = serve_resolved_playlist(state, &resolved, method).await;
    annotate_ambiguity(response, &resolved)
}

async fn serve_resolved_playlist(
    state: &AppState,
    resolved: &ResolvedChannel,
    method: &Method,
) -> Response {
    let handle = resolved.handle.clone();
    handle.touch();

    // Fast path: a servable playlist already exists (Playing, or the shared
    // channel-level reconnect grace window).
    let snapshot = handle.snapshot();
    if let Some(body) = snapshot.playlist_body.clone() {
        handle.record_playlist_request(200);
        return playlist_response(state, &body, method);
    }

    if let Err(error) = handle.ensure_playing().await {
        let response = ensure_error_response(state, error);
        handle.record_playlist_request(response.status().as_u16());
        return response;
    }

    let wait = Duration::from_secs_f64(state.registry.settings().playlist_wait_seconds.max(0.0));
    match handle.wait_for_playlist(wait).await {
        Ok(snapshot) => {
            if let Some(body) = snapshot.playlist_body.clone() {
                handle.record_playlist_request(200);
                playlist_response(state, &body, method)
            } else {
                handle.record_playlist_request(503);
                service_unavailable(
                    state,
                    "playlist_not_ready",
                    "playlist is still buffering",
                    json!({
                        "channel_state": snapshot.state,
                        "playlist_wait_seconds": wait.as_secs_f64(),
                    }),
                )
            }
        }
        Err(PlaylistWaitError::Unavailable(message)) => {
            handle.record_playlist_request(503);
            let snapshot = handle.snapshot();
            service_unavailable(
                state,
                "stream_unavailable",
                redact_text(&message),
                json!({
                    "channel_state": snapshot.state,
                    "last_error_class": snapshot.last_error_class,
                }),
            )
        }
        Err(PlaylistWaitError::Timeout {
            state: channel_state,
            last_error,
        }) => {
            handle.record_playlist_request(503);
            service_unavailable(
                state,
                "startup_timeout",
                "timed out waiting for a publishable playlist",
                json!({
                    "channel_state": channel_state,
                    "last_error": last_error.as_deref().map(redact_text),
                    "last_error_class": handle.snapshot().last_error_class,
                    "playlist_wait_seconds": wait.as_secs_f64(),
                }),
            )
        }
    }
}

/// Explicit non-misrouting response for an ambiguous legacy identifier when
/// `ambiguous_legacy_policy=reject` is configured.
fn ambiguous_legacy_response(resolved: &ResolvedChannel) -> Response {
    let canonical_paths: Vec<String> = resolved
        .affected_channel_ids
        .iter()
        .map(|channel_id| format!("/hls/{channel_id}.m3u8"))
        .collect();
    let mut response = json_error_with(
        StatusCode::GONE,
        "ambiguous_legacy_id",
        "this legacy identifier maps to more than one channel; use a canonical channel URL",
        json!({
            "ambiguous": true,
            "policy": "reject",
            "channel_key": resolved.channel_key.as_str(),
            "canonical_channel_id": resolved.canonical_channel_id,
            "affected_channel_ids": resolved.affected_channel_ids,
            "canonical_paths": canonical_paths,
            "migration_hint": "replace /hls/<legacy_id>.m3u8 with the canonical /hls/<channel_id>.m3u8 listed in hls.m3u",
        }),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Adds ambiguity/identity metadata headers for `ambiguous_legacy_policy=first`
/// resolutions without changing the playlist body.
fn annotate_ambiguity(mut response: Response, resolved: &ResolvedChannel) -> Response {
    if resolved.ambiguous {
        response.headers_mut().insert(
            HeaderName::from_static("x-iptv-ambiguous"),
            HeaderValue::from_static("true"),
        );
    }
    if let Some(canonical) = &resolved.canonical_channel_id
        && let Ok(value) = HeaderValue::from_str(canonical)
    {
        response.headers_mut().insert(
            HeaderName::from_static("x-iptv-canonical-channel-id"),
            value,
        );
    }
    response
}

fn playlist_response(state: &AppState, body: &str, method: &Method) -> Response {
    let settings = state.registry.settings();
    let length = body.len();
    let response_body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body.to_owned())
    };
    let mut response = Response::new(response_body);
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apple.mpegurl; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_str(&settings.playlist_cache_control)
            .unwrap_or_else(|_| HeaderValue::from_static("no-cache, max-age=0, must-revalidate")),
    );
    headers.insert(
        HeaderName::from_static("pragma"),
        HeaderValue::from_static("no-cache"),
    );
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(CONTENT_LENGTH, value);
    }
    response
}

/// Builds a 503 response with `Retry-After` and `Cache-Control: no-store`.
fn service_unavailable(
    state: &AppState,
    code: &str,
    message: impl Into<String>,
    extra: Value,
) -> Response {
    let settings = state.registry.settings();
    let mut response = json_error_with(
        StatusCode::SERVICE_UNAVAILABLE,
        code,
        redact_text(&message.into()),
        extra,
    );
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&settings.retry_after_seconds.to_string()) {
        headers.insert(HeaderName::from_static("retry-after"), value);
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn ensure_error_response(state: &AppState, error: EnsureError) -> Response {
    match error {
        EnsureError::NoCandidates => service_unavailable(
            state,
            "no_candidates",
            "no source candidates are configured for this channel",
            json!({}),
        ),
        EnsureError::CapacityReached { max_streams, used } => {
            let settings = state.registry.settings();
            let extra = json!({
                "max_streams": max_streams,
                "active_count": used,
                "available_slots": max_streams.saturating_sub(used),
            });
            if settings.capacity_returns_503 {
                service_unavailable(
                    state,
                    "capacity_reached",
                    "maximum number of active streams has been reached",
                    extra,
                )
            } else {
                json_error_with(
                    StatusCode::CONFLICT,
                    "capacity_reached",
                    "maximum number of active streams has been reached",
                    extra,
                )
            }
        }
        EnsureError::Unavailable(message) => {
            service_unavailable(state, "stream_unavailable", message, json!({}))
        }
    }
}

async fn serve_segment(
    state: &AppState,
    entry: SegmentEntry,
    request_headers: &HeaderMap,
    method: &Method,
) -> Response {
    let handle = state.registry.channel(&entry.channel_key);
    if let Some(handle) = &handle {
        handle.touch();
    }
    let is_range = request_headers.contains_key(RANGE);
    let record = |status: u16| {
        if let Some(handle) = &handle {
            handle.record_segment_request(status, is_range);
        }
    };

    let metadata = match tokio::fs::metadata(&entry.path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            record(404);
            return json_error(
                StatusCode::NOT_FOUND,
                "segment_not_found",
                "segment file has expired",
            );
        }
        Err(error) => {
            record(500);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "segment_read_failed",
                format!("cannot stat segment: {error}"),
            );
        }
    };
    let total_length = metadata.len();

    let byte_range = match request_headers.get(RANGE) {
        None => None,
        Some(value) => {
            let Some(value) = value.to_str().ok() else {
                record(416);
                return range_not_satisfiable(total_length);
            };
            match parse_range(value, total_length) {
                Some(range) => Some(range),
                None => {
                    record(416);
                    return range_not_satisfiable(total_length);
                }
            }
        }
    };

    let (start, end, partial) = match byte_range {
        Some(range) => (range.start, range.end, true),
        None if total_length == 0 => (0, 0, false),
        None => (0, total_length - 1, false),
    };
    let response_length = if total_length == 0 {
        0
    } else {
        end - start + 1
    };

    let mut file = match tokio::fs::File::open(&entry.path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            record(404);
            return json_error(
                StatusCode::NOT_FOUND,
                "segment_not_found",
                "segment file has expired",
            );
        }
        Err(error) => {
            record(500);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "segment_read_failed",
                format!("cannot open segment: {error}"),
            );
        }
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        record(500);
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "segment_read_failed",
            "cannot seek segment",
        );
    }

    let status = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let limited = file.take(response_length);
        Body::from_stream(ReaderStream::new(limited))
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let settings = state.registry.settings();
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_str(&settings.segment_cache_control)
            .unwrap_or_else(|_| HeaderValue::from_static("public, max-age=60, immutable")),
    );
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&response_length.to_string()) {
        headers.insert(CONTENT_LENGTH, value);
    }
    if partial {
        let content_range = format!("bytes {start}-{end}/{total_length}");
        if let Ok(value) = HeaderValue::from_str(&content_range) {
            headers.insert(CONTENT_RANGE, value);
        }
    }
    record(status.as_u16());
    response
}

fn range_not_satisfiable(total_length: u64) -> Response {
    let mut response = json_error(
        StatusCode::RANGE_NOT_SATISFIABLE,
        "range_not_satisfiable",
        "requested byte range is not satisfiable",
    );
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total_length}")) {
        response.headers_mut().insert(CONTENT_RANGE, value);
    }
    response
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: u64,
    end: u64,
}

fn parse_range(value: &str, total_length: u64) -> Option<ByteRange> {
    if total_length == 0 {
        return None;
    }
    let spec = value.strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start_text, end_text) = spec.split_once('-')?;
    let start_text = start_text.trim();
    let end_text = end_text.trim();
    if start_text.is_empty() {
        let suffix = end_text.parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        let length = suffix.min(total_length);
        return Some(ByteRange {
            start: total_length - length,
            end: total_length - 1,
        });
    }
    let start = start_text.parse::<u64>().ok()?;
    if start >= total_length {
        return None;
    }
    let end = if end_text.is_empty() {
        total_length - 1
    } else {
        end_text.parse::<u64>().ok()?.min(total_length - 1)
    };
    if start > end {
        return None;
    }
    Some(ByteRange { start, end })
}

/// Returns true when `filename` exists in the committed generation (or, only
/// without a generation pointer, as a legacy top-level mirror file).
fn has_compat_file(state: &AppState, filename: &str) -> bool {
    state.registry.has_compat_artifact(filename)
}

async fn serve_compat_file(
    state: &AppState,
    filename: &str,
    content_type: &'static str,
    disposition_filename: Option<&'static str>,
) -> Response {
    let bytes = match state.registry.read_compat_artifact(filename) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return json_error_with(
                StatusCode::NOT_FOUND,
                "file_not_found",
                "output file is not available yet",
                json!({ "file": filename }),
            );
        }
        Err(CompatArtifactError::NotInGeneration) => {
            return json_error_with(
                StatusCode::NOT_FOUND,
                "file_not_found",
                "the committed generation does not contain this output file",
                json!({ "file": filename }),
            );
        }
        Err(CompatArtifactError::Failed(message)) => {
            return service_unavailable(
                state,
                "generation_unavailable",
                redact_text(&message),
                json!({ "file": filename }),
            );
        }
    };
    let content = String::from_utf8_lossy(&bytes);
    let mut rewritten =
        rewrite_public_url(&content, state.registry.settings().public_url.as_deref());
    let settings = state.registry.settings();
    if filename.ends_with(".m3u") && !settings.logo_legacy_external {
        let public_url = settings
            .public_url
            .as_deref()
            .unwrap_or(LEGACY_PUBLIC_ORIGIN);
        rewritten = crate::logo::rewrite_m3u_local_logos(
            &rewritten,
            &settings.effective_logo_dir(),
            public_url,
            &settings.logo_type,
        );
    }
    let mut response = Response::new(Body::from(rewritten));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Some(filename) = disposition_filename {
        let value = format!("attachment; filename={filename}");
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(CONTENT_DISPOSITION, value);
        }
    }
    response
}

fn rewrite_public_url(content: &str, public_url: Option<&str>) -> String {
    let Some(public_url) = public_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/'))
    else {
        return content.to_string();
    };
    if public_url == LEGACY_PUBLIC_ORIGIN {
        return content.to_string();
    }
    content.replace(LEGACY_PUBLIC_ORIGIN, public_url)
}

/// Handles `/api/runtime` and `/api/rtmp/runtime`.
pub async fn api_runtime(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    if let Some(response) = ensure_catalog_fresh(&state).await {
        return response;
    }
    Json(build_runtime_json(&state)).into_response()
}

fn build_runtime_json(state: &AppState) -> Value {
    let snapshots = state.registry.snapshots();
    let mut streams = Map::new();
    let mut channels = Map::new();
    let mut active_streams = Map::new();
    let mut starting_streams = Map::new();
    let mut recent_switches = Vec::new();

    let catalog = state.registry.catalog();
    for snapshot in snapshots {
        let key = snapshot.key.clone();
        let canonical_channel_id = crate::domain::channel::ChannelKey::from_trusted(key.clone());
        let canonical_channel_id = catalog
            .channel_id_for_key(&canonical_channel_id)
            .map(ToOwned::to_owned);
        for event in &snapshot.recent_switches {
            if let Ok(mut value) = serde_json::to_value(event) {
                if let Some(object) = value.as_object_mut() {
                    object.insert("channel".to_string(), Value::String(key.clone()));
                }
                recent_switches.push(value);
            }
        }
        let mut value = serde_json::to_value(snapshot.as_ref()).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            // Compatibility aliases for older local dashboards that used the
            // shorter unit-less names.
            if let Some(value) = object.get("buffer_occupancy_seconds").cloned() {
                object.insert("buffer_occupancy".to_string(), value);
            }
            if let Some(value) = object.get("idle_remaining_seconds").cloned() {
                object.insert("idle_remaining".to_string(), value);
            }
            if let Some(value) = object.get("idle_timeout_seconds").cloned() {
                object.insert("idle_timeout".to_string(), value);
            }
            if let Some(channel_id) = &canonical_channel_id {
                object.insert(
                    "canonical_channel_id".to_string(),
                    Value::String(channel_id.clone()),
                );
            }
        }
        channels.insert(key.clone(), value.clone());
        if snapshot.state == ChannelState::Idle {
            continue;
        }
        streams.insert(key.clone(), value.clone());
        match snapshot.state {
            ChannelState::Starting | ChannelState::Buffering => {
                starting_streams.insert(key, value);
            }
            ChannelState::Playing | ChannelState::Switching | ChannelState::Stopping => {
                active_streams.insert(key, value);
            }
            ChannelState::Idle | ChannelState::FailedIdle => {}
        }
    }

    recent_switches.sort_by(|left, right| {
        right
            .get("at")
            .and_then(Value::as_str)
            .cmp(&left.get("at").and_then(Value::as_str))
    });
    recent_switches.truncate(50);

    let active_count = active_streams.len();
    let starting_count = starting_streams.len();
    let max_streams = state.registry.settings().max_streams;
    let ambiguous_legacy_ids: Vec<Value> = catalog
        .ambiguous_legacy_entries()
        .into_iter()
        .map(|(legacy_id, owners)| {
            let selected = owners
                .first()
                .and_then(|key| catalog.channel_id_for_key(key));
            let affected_channel_ids: Vec<String> = owners
                .iter()
                .map(|key| {
                    catalog
                        .channel_id_for_key(key)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| key.as_str().to_string())
                })
                .collect();
            let rejected =
                catalog.ambiguous_legacy_policy() == crate::identity::AmbiguousLegacyPolicy::Reject;
            json!({
                "legacy_id": legacy_id,
                "channel_keys": owners.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
                "canonical_channel_id": selected,
                "selected_channel_key": owners.first().map(|key| key.as_str()),
                "affected_channel_ids": affected_channel_ids,
                "ambiguous": true,
                "rejected": rejected,
            })
        })
        .collect();
    let catalog_json = json!({
        "ambiguous_legacy_policy": catalog.ambiguous_legacy_policy().to_string(),
        "ambiguous_legacy_ids": ambiguous_legacy_ids,
        "secret_missing": catalog.secret_missing(),
        "loaded_generation": catalog.loaded_generation(),
        "channels": catalog
            .channels()
            .iter()
            .map(|channel| {
                json!({
                    "channel_key": channel.key.as_str(),
                    "canonical_channel_id": catalog.channel_id_for_key(&channel.key),
                    "name": channel.name,
                    "category": channel.category,
                    "candidates": channel.candidates.len(),
                })
            })
            .collect::<Vec<_>>(),
    });
    let value = json!({
        "sampled_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "service": "iptv-rs",
        "version": state.version,
        "uptime_seconds": state.uptime_seconds(),
        "idle_timeout": state.registry.settings().idle_seconds,
        "profile": state.registry.profile_name(),
        "encoder": state.registry.encoder_name(),
        "normalize_pipeline": state.registry.normalize_pipeline().pipeline_name(),
        "qsv_hw_decode": state.registry.normalize_pipeline().hardware_decode(),
        "max_streams": max_streams,
        "active_count": active_count,
        "starting_count": starting_count,
        "available_slots": max_streams.saturating_sub(active_count + starting_count),
        "active_streams": active_streams,
        "starting_streams": starting_streams,
        "streams": streams,
        "channels": channels,
        "recent_switches": recent_switches,
        "scheduler": state.scheduler.snapshot(),
        "catalog": catalog_json,
    });
    // Defense in depth: URLs and header values must never leave the process
    // through the runtime API, regardless of how a snapshot was assembled.
    redact_json(&value)
}

/// Handles `GET /api/generation` (loopback only): metadata about the
/// committed generation that `output/current.json` points at.
pub async fn api_generation(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    if let Some(response) = ensure_catalog_fresh(&state).await {
        return response;
    }
    match state.registry.current_generation() {
        Ok(Some(loaded)) => {
            let manifest = &loaded.manifest;
            Json(json!({
                "mode": "generation",
                "run_id": manifest.run_id,
                "sequence": manifest.sequence,
                "manifest_checksum": manifest.checksum,
                "generated_at": manifest.generated_at,
                "created_at": manifest.created_at,
                "channels": manifest.channels,
                "candidates": manifest.candidates,
                "selected_candidates": manifest.selected_candidates,
                "fallback_from": loaded.fallback_from,
                "secret_store": {
                    "schema": manifest.secret_store.schema,
                    "revision": manifest.secret_store.revision,
                    "checksum": manifest.secret_store.checksum,
                },
                "catalog": state.registry.catalog().loaded_generation(),
                "secret_missing": state.registry.catalog().secret_missing().len(),
            }))
            .into_response()
        }
        Ok(None) => Json(json!({
            "mode": "legacy_mirror",
            "run_id": Value::Null,
            "catalog": state.registry.catalog().loaded_generation(),
        }))
        .into_response(),
        Err(error) => service_unavailable(
            &state,
            "generation_unavailable",
            redact_text(&format!("committed generation is unavailable: {error:#}")),
            json!({}),
        ),
    }
}

/// Handles `GET /api/candidates` (loopback only): the redacted candidate pool
/// with canonical channel ids and ambiguity metadata.
pub async fn api_candidates(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    if let Some(response) = ensure_catalog_fresh(&state).await {
        return response;
    }
    let catalog = state.registry.catalog();
    let public_base = state
        .registry
        .settings()
        .public_url
        .clone()
        .unwrap_or_else(|| LEGACY_PUBLIC_ORIGIN.to_string());
    let public_base = public_base.trim_end_matches('/').to_string();
    let mut channels: Vec<Value> = Vec::new();
    if let Some(pool) = catalog.full_pool() {
        for pool_channel in &pool.channels {
            let channel_key = if pool_channel.channel_key.trim().is_empty() {
                crate::domain::channel::ChannelKey::from_names(
                    &pool_channel.category,
                    &pool_channel.name,
                )
            } else {
                crate::domain::channel::ChannelKey::from_trusted(pool_channel.channel_key.clone())
            };
            let canonical = pool_channel.channel_id.clone().or_else(|| {
                catalog
                    .channel_id_for_key(&channel_key)
                    .map(ToOwned::to_owned)
            });
            let ambiguous = catalog
                .ambiguous_legacy_entries()
                .into_iter()
                .filter(|(_, owners)| owners.contains(&channel_key))
                .map(|(legacy_id, _)| legacy_id)
                .collect::<Vec<_>>();
            let candidates: Vec<Value> = pool_channel
                .candidates
                .iter()
                .map(|record| {
                    json!({
                        "candidate_id": record.candidate_id,
                        "legacy_id": record.legacy_id,
                        "public_url": record.public_url,
                        "legacy_url": record.legacy_url,
                        "url_display": record.url_display,
                        "url_hash": record.url_hash,
                        "secret_ref": record.secret_ref,
                        "origin": record.origin,
                        "literal_family": record.literal_family,
                        "transport_families": record.transport_families,
                        "fingerprint": record.fingerprint,
                        "header_names": record.header_names,
                        "selectable": record.selectable,
                        "filter_reason": record.filter_reason,
                        "published_rank": record.published_rank,
                        "status": record.status,
                        "metadata": record.metadata,
                        "delay_ms": record.delay_ms,
                        "speed_mib_s": record.speed_mib_s,
                        "extra_info": record.extra_info,
                    })
                })
                .collect();
            channels.push(json!({
                "channel_key": channel_key.as_str(),
                "canonical_channel_id": canonical,
                "name": pool_channel.name,
                "category": pool_channel.category,
                "primary": pool_channel.primary,
                "normalized": pool_channel.normalized,
                "logo": pool_channel.logo,
                "ambiguous_legacy_ids": ambiguous,
                "candidates": candidates,
            }));
        }
    } else {
        for channel in catalog.channels() {
            let canonical = catalog
                .channel_id_for_key(&channel.key)
                .map(ToOwned::to_owned);
            let ambiguous = catalog
                .ambiguous_legacy_entries()
                .into_iter()
                .filter(|(_, owners)| owners.contains(&channel.key))
                .map(|(legacy_id, _)| legacy_id)
                .collect::<Vec<_>>();
            let public_url = canonical
                .as_deref()
                .map(|channel_id| format!("{public_base}/hls/{channel_id}.m3u8"));
            let candidates: Vec<Value> = channel
                .candidates
                .iter()
                .map(|candidate| {
                    json!({
                        "candidate_id": candidate.id,
                        "legacy_id": candidate.id,
                        "public_url": public_url,
                        "legacy_url": format!("{public_base}/hls/{}.m3u8", candidate.id),
                        "url_display": display_url(&candidate.url),
                        "url_hash": url_hash(&candidate.url),
                        "secret_ref": crate::secrets::SecretStore::secret_ref(&candidate.id),
                        "origin": candidate.origin,
                        "metadata": candidate.metadata,
                    })
                })
                .collect();
            channels.push(json!({
                "channel_key": channel.key.as_str(),
                "canonical_channel_id": canonical,
                "name": channel.name,
                "category": channel.category,
                "ambiguous_legacy_ids": ambiguous,
                "candidates": candidates,
            }));
        }
    }
    let ambiguous_legacy_ids: Vec<Value> = catalog
        .ambiguous_legacy_entries()
        .into_iter()
        .map(|(legacy_id, owners)| {
            let selected = owners.first();
            json!({
                "legacy_id": legacy_id,
                "channel_keys": owners.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
                "canonical_channel_id": selected.and_then(|key| catalog.channel_id_for_key(key)),
                "selected_channel_key": selected.map(|key| key.as_str()),
                "affected_channel_ids": owners
                    .iter()
                    .map(|key| catalog.channel_id_for_key(key).map(ToOwned::to_owned).unwrap_or_else(|| key.as_str().to_string()))
                    .collect::<Vec<_>>(),
                "ambiguous": true,
                "rejected": catalog.ambiguous_legacy_policy() == crate::identity::AmbiguousLegacyPolicy::Reject,
            })
        })
        .collect();
    let payload = json!({
        "generation": catalog.loaded_generation(),
        "ambiguous_legacy_policy": catalog.ambiguous_legacy_policy().to_string(),
        "ambiguous_legacy_ids": ambiguous_legacy_ids,
        "secret_missing": catalog.secret_missing(),
        "channels": channels,
    });
    Json(redact_json(&payload)).into_response()
}

/// Handles `GET /api/health`.
pub async fn api_health(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    let snapshots = state.registry.snapshots();
    let active = snapshots
        .iter()
        .filter(|snapshot| {
            matches!(
                snapshot.state,
                ChannelState::Playing | ChannelState::Switching | ChannelState::Stopping
            )
        })
        .count();
    let starting = snapshots
        .iter()
        .filter(|snapshot| {
            matches!(
                snapshot.state,
                ChannelState::Starting | ChannelState::Buffering
            )
        })
        .count();
    let run_state = read_run_state_json(&state.registry.settings().output_dir).await;
    let epg_status = read_epg_status_json(&state.registry.settings().output_dir).await;
    let scheduler = state.scheduler.snapshot();
    let degraded = scheduler.last_status.as_deref() == Some("failed")
        || run_state
            .as_ref()
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            == Some("failed");
    Json(json!({
        "status": if degraded { "degraded" } else { "ok" },
        "service": "iptv-rs",
        "version": state.version,
        "uptime_seconds": state.uptime_seconds(),
        "active_count": active,
        "starting_count": starting,
        "max_streams": state.registry.settings().max_streams,
        "available_slots": state
            .registry
            .settings()
            .max_streams
            .saturating_sub(active + starting),
        "update": run_state.unwrap_or_else(|| json!({"status": "never_run"})),
        "epg": epg_status.unwrap_or_else(|| json!({"status": "never_run"})),
        "scheduler": scheduler,
    }))
    .into_response()
}

/// Handles `GET /api/epg/status` (loopback only).
pub async fn api_epg_status(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    let status = read_epg_status_json(&state.registry.settings().output_dir)
        .await
        .unwrap_or_else(|| json!({"status": "never_run"}));
    Json(status).into_response()
}

/// Handles `GET /api/update/status` (loopback only).
pub async fn api_update_status(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    let mut run_state = read_run_state_json(&state.registry.settings().output_dir)
        .await
        .unwrap_or_else(|| json!({"status": "never_run"}));
    let scheduler = state.scheduler.snapshot();
    if let Some(object) = run_state.as_object_mut() {
        object.insert(
            "scheduler".to_string(),
            serde_json::to_value(&scheduler).unwrap_or(Value::Null),
        );
        object.insert("running".to_string(), Value::Bool(scheduler.running));
    }
    Json(run_state).into_response()
}

async fn read_run_state_json(output_dir: &FsPath) -> Option<Value> {
    read_json_file(&output_dir.join("data").join("run_state.json")).await
}

async fn read_epg_status_json(output_dir: &FsPath) -> Option<Value> {
    read_json_file(&output_dir.join("epg").join("status.json")).await
}

async fn read_json_file(path: &FsPath) -> Option<Value> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Handles `GET /api/runtime/identity`.
pub async fn api_identity(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    Json(json!({
        "service": "iptv-rs",
        "pid": std::process::id(),
        "parent_pid": std::os::unix::process::parent_id(),
        "started_at": state.started_at,
        "version": state.version,
        "build_revision": option_env!("IPTV_RS_BUILD_REVISION").unwrap_or("dev"),
    }))
    .into_response()
}

/// Handles `POST /api/reload` for loopback operators and local test harnesses.
pub async fn api_reload(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_request(peer, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "runtime API is restricted to loopback clients",
        );
    }
    match state.registry.reload_now().await {
        Ok(changed) => Json(json!({
            "ok": true,
            "reloaded": changed,
            "channels": state.registry.catalog().channels().len(),
            "candidates": state.registry.catalog().candidate_count(),
        }))
        .into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "reload_failed",
            format!("failed to reload output catalog: {error:#}"),
        ),
    }
}

/// Handles `GET /stat` with the empty nginx-rtmp XML compatibility shape.
pub async fn stat_xml() -> Response {
    let mut response = Response::new(Body::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rtmp/>\n",
    ));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
}

/// Handles `POST /on_done` as a no-op compatibility endpoint.
pub async fn on_done() -> StatusCode {
    StatusCode::OK
}

/// JSON fallback for every unimplemented route.
pub async fn not_found(OriginalUri(uri): OriginalUri) -> Response {
    json_error_with(
        StatusCode::NOT_FOUND,
        "not_found",
        "route is not implemented in M2",
        json!({ "path": uri.path() }),
    )
}

/// Checks whether a path exists below the configured output directory.
pub fn output_file_exists(state: &AppState, filename: &str) -> bool {
    FsPath::new(&state.registry.settings().output_dir)
        .join(filename)
        .is_file()
}

#[cfg(test)]
mod tests {
    use super::{ByteRange, parse_range, rewrite_public_url};

    #[test]
    fn rewrites_only_the_legacy_public_origin() {
        let content = "http://home.lan:28000/hls/a.m3u8 and http://example.com/a";
        assert_eq!(
            rewrite_public_url(content, Some("http://home.lan:28001/")),
            "http://home.lan:28001/hls/a.m3u8 and http://example.com/a"
        );
        assert_eq!(
            rewrite_public_url(content, Some("http://home.lan:28000")),
            content
        );
    }

    #[test]
    fn parses_open_closed_and_suffix_ranges() {
        assert_eq!(
            parse_range("bytes=0-9", 100),
            Some(ByteRange { start: 0, end: 9 })
        );
        assert_eq!(
            parse_range("bytes=90-", 100),
            Some(ByteRange { start: 90, end: 99 })
        );
        assert_eq!(
            parse_range("bytes=-10", 100),
            Some(ByteRange { start: 90, end: 99 })
        );
        assert_eq!(
            parse_range("bytes=90-999", 100),
            Some(ByteRange { start: 90, end: 99 })
        );
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=0-1,3-4", 100), None);
        assert_eq!(parse_range("bytes=-0", 100), None);
    }
}
