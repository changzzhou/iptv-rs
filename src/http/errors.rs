//! Stable JSON error responses for compatibility endpoints.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// Builds a JSON error response with an error code and human message.
pub fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": code,
            "error_code": code,
            "message": message.into(),
        })),
    )
        .into_response()
}

/// Builds a JSON error response with extra structured fields.
pub fn json_error_with(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
    extra: serde_json::Value,
) -> Response {
    let mut body = json!({
        "error": code,
        "error_code": code,
        "message": message.into(),
    });
    if let (Some(object), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    (status, Json(body)).into_response()
}
