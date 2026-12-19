//! The `Authorization` header.

use axum::http::HeaderMap;
use scanpay_tx::AccessToken;

/// `Authorization: Bearer <token>`, the scheme in any case. Anything else,
/// including a malformed token, is `None`.
pub fn bearer(headers: &HeaderMap) -> Option<AccessToken> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.parse().ok())
        .flatten()
}

/// `Idempotency-Key: <lower-case UUID>` (05 §2); anything else is `None`.
pub fn idempotency_key(headers: &HeaderMap) -> Option<scanpay_types::IdempotencyKey> {
    headers.get("idempotency-key")?.to_str().ok()?.parse().ok()
}
