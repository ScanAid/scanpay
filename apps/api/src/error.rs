//! The API's stable error shape (05 §2): `{ code, message, request_id }`.
//! Codes are documented and stable; clients never parse messages.

use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tracing::error;

/// The request's `x-request-id`, set for every request by the router.
pub fn request_id(headers: &HeaderMap) -> &str {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

pub fn refuse(headers: &HeaderMap, status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({ "code": code, "message": message, "request_id": request_id(headers) })),
    )
        .into_response()
}

pub fn invalid_request(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "the request body is not valid",
    )
}

pub fn unauthenticated(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::UNAUTHORIZED,
        "unauthenticated",
        "sign in again",
    )
}

/// 500. Logged by SQLSTATE only: a database message can carry values.
pub fn internal(headers: &HeaderMap, err: &sqlx::Error, what: &'static str) -> Response {
    let sqlstate = err
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    error!(
        sqlstate = sqlstate.as_deref().unwrap_or("none"),
        "{what} failed"
    );
    refuse(
        headers,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "something went wrong; try again",
    )
}
