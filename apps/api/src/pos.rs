//! Cashier and till session endpoints (04 §8.0.3–8.0.4, §8.4; POS-01; R-10;
//! 05 §2). A cashier signs in at a till with their own session, or with
//! their PIN (ADR-018, decided by Mwapsam 26 Dec 2026; `crate::pin`).
//!
//! - `POST /v1/devices/{id}/challenges`: a challenge for the terminal to
//!   sign, with a member's access token or with none (a shared till before
//!   anyone signs in, counted against the client address).
//!
//! With the member's own access token (bound to an organization):
//! - `POST /v1/cashier-sessions`: start a cashier session on the terminal;
//!   answers a cashier token.
//! - `GET /v1/cashier-sessions`: the organization's active cashier sessions
//!   (Owner, Manager).
//! - `POST /v1/cashier-sessions/{id}/revoke`: an Owner or Manager ends one,
//!   for example for a lost terminal.
//!
//! With the cashier token (POS requests):
//! - `DELETE /v1/cashier-sessions/current`: sign out.
//! - `POST /v1/tills/{id}/sessions`: open a till session with a float.
//! - `POST /v1/till-sessions/{id}/close`: count and close; a variance holds
//!   the session in `counting` and answers `409 variance_needs_approval`.
//! - `GET /v1/till-sessions/current`: the till's live session.
//! - `GET /v1/till-sessions/disconnected`: sessions left open on tills whose
//!   device was revoked, which an Owner or Manager closes from elsewhere.
//!
//! Tokens, challenges, signatures and bodies are never logged.

use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_retail::{db as retail, domain::till_session::cash_amount};
use scanpay_shared::{
    db::{cashier, review_alert::review_alert_phones},
    domain::{
        auth::AuthKey,
        cashier::{CHALLENGE_VALID_FOR, CashierChallenge},
        pin::PinPepper,
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{cashier, reader, signed_in},
    client::TrustedProxies,
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::{Limits, SignInLimits},
    pin::{Acting, ApproverBody, acting},
    sign_in::OtpDelivery,
};

/// A challenge and a signature, or an amount; anything larger is refused.
const BODY_LIMIT: usize = 8 * 1024;

#[derive(Clone)]
pub struct PosState {
    pub pool: PgPool,
    pub key: AuthKey,
    pub limits: Limits,
    /// `PIN_PEPPER`: keys every PIN hash (ADR-018).
    pub pepper: PinPepper,
    /// Requests from a till with no token, per client address.
    pub till_limits: SignInLimits,
    pub trusted_proxies: TrustedProxies,
    /// Texts managers when a till can't close (slice 2f).
    pub delivery: OtpDelivery,
}

pub fn routes(state: PosState) -> Router {
    Router::new()
        .merge(crate::pin::routes())
        .route("/v1/devices/{id}/challenges", post(challenge))
        .route("/v1/cashier-sessions", get(list).post(start))
        .route("/v1/cashier-sessions/{id}/revoke", post(revoke))
        .route("/v1/cashier-sessions/current", delete(sign_out))
        .route("/v1/tills/{id}/sessions", post(open))
        .route("/v1/till-sessions/{id}/close", post(close))
        .route("/v1/till-sessions/current", get(current))
        .route("/v1/till-sessions/disconnected", get(disconnected))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

pub(crate) fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// Every refusal of these endpoints, with its status and message.
pub(crate) fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "till_still_connected" => (
            StatusCode::CONFLICT,
            "that till is still connected; finish there, or revoke its device first",
        ),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "pin_invalid" => (StatusCode::UNAUTHORIZED, "that PIN isn't right"),
        "pin_locked" => (
            StatusCode::FORBIDDEN,
            "this PIN is locked; sign in on your own phone and set it again, or ask a manager",
        ),
        "pin_not_set" => (
            StatusCode::FORBIDDEN,
            "no PIN yet; set one on your own phone first",
        ),
        "pin_rate_limited" => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong PINs at this till; try again later",
        ),
        "own_pin" => (
            StatusCode::FORBIDDEN,
            "nobody unlocks their own PIN: ask a manager",
        ),
        "pin_not_locked" => (StatusCode::CONFLICT, "that PIN is not locked"),
        "member_not_found" => (StatusCode::NOT_FOUND, "no such member here"),
        "pin_too_easy" => (
            StatusCode::BAD_REQUEST,
            "that PIN is too easy to guess; choose another",
        ),
        "fresh_sign_in_required" => (
            StatusCode::FORBIDDEN,
            "sign in again with a code, then set your PIN",
        ),
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "challenge_invalid" => (
            StatusCode::BAD_REQUEST,
            "the challenge or its signature is not valid",
        ),
        "challenge_expired" => (
            StatusCode::BAD_REQUEST,
            "the challenge has expired; ask for a new one",
        ),
        "challenge_used" => (
            StatusCode::CONFLICT,
            "this challenge has been used; ask for a new one",
        ),
        "till_session_open" => (
            StatusCode::CONFLICT,
            "another cashier's till session is open; it must be counted and closed first",
        ),
        "till_not_found" => (StatusCode::NOT_FOUND, "no such till for this device"),
        "cashier_session_not_found" => (StatusCode::NOT_FOUND, "no such cashier session"),
        "cashier_session_ended" => (
            StatusCode::CONFLICT,
            "this cashier session has already ended",
        ),
        "till_session_not_found" => (
            StatusCode::NOT_FOUND,
            "no such till session for this device",
        ),
        "session_already_open" => (StatusCode::CONFLICT, "this till already has a session open"),
        "session_closed" => (StatusCode::CONFLICT, "this till session is closed"),
        "open_sales_remain" => (
            StatusCode::CONFLICT,
            "this till session has open sales; tender or void each one first",
        ),
        "open_orders_remain" => (
            StatusCode::CONFLICT,
            "this till session has open restaurant orders; cancel each one first",
        ),
        "guest_orders_waiting" => (
            StatusCode::CONFLICT,
            "a guest's order waits to be confirmed; confirm or refuse each one first",
        ),
        "open_bills_remain" => (
            StatusCode::CONFLICT,
            "this till session has unpaid restaurant bills; pay or void each one first",
        ),
        "open_ticket_sales_remain" => (
            StatusCode::CONFLICT,
            "this till session has open ticket sales; pay or void each one first",
        ),
        "held_sales_remain" => (
            StatusCode::CONFLICT,
            "offline sales of this cashier wait for review; an Owner or Manager decides each one first",
        ),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the count is in another currency than the session",
        ),
        "amount_negative" => (StatusCode::BAD_REQUEST, "an amount is never negative"),
        "unsupported_currency" => (StatusCode::BAD_REQUEST, "only ZMW is accepted"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; try again",
        ),
    };
    refuse(headers, status, code, message)
}

/// A command's result as a response, logged by command and outcome only.
/// `success` builds the response for a stored success.
pub(crate) fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    result: Result<Completed, CommandError>,
    success: impl FnOnce(Value) -> Response,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            success(result)
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key, refusal = "idempotency_conflict");
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// No database work: the challenge is sealed with the server key, and the
/// device is checked when it is used. A caller with a token must be signed
/// in; one with none is a shared till, counted against its address.
async fn challenge(
    State(state): State<PosState>,
    // Always present: the server is built with connect info (main.rs).
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(device_id): Path<Uuid>,
) -> Response {
    let checked = if headers.contains_key(header::AUTHORIZATION) {
        signed_in(&state.pool, &state.limits, &headers)
            .await
            .map(|_| ())
    } else {
        crate::pin::admit_till(&state, &headers, peer)
    };
    if let Err(response) = checked {
        return *response;
    }
    let challenge = CashierChallenge::issue(&state.key, device_id, now_unix());
    let mut response = (
        StatusCode::CREATED,
        Json(json!({
            "challenge": challenge.as_str(),
            "expires_in": CHALLENGE_VALID_FOR.as_secs(),
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    device_id: Uuid,
    challenge: String,
    signature: String,
}

async fn start(
    State(state): State<PosState>,
    headers: HeaderMap,
    body: Result<Json<StartBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(signature) = STANDARD.decode(&body.signature) else {
        return invalid_request(&headers);
    };
    let started = cashier::start_cashier_session(
        &state.pool,
        &signed_in,
        key,
        request_id(&headers),
        body.device_id,
        &body.challenge,
        &signature,
        &state.key,
    )
    .await;
    let (result, token) = match started {
        Ok(started) => (Ok(started.completed), started.token),
        Err(err) => (Err(err), None),
    };
    if let Ok(Completed {
        outcome: Outcome::Refused(code),
        ..
    }) = &result
        && code.starts_with("challenge_")
    {
        warn!(target: "security", command_key = "start_cashier_session", refusal = code.as_str());
    }
    let mut response = command_response(&headers, "start_cashier_session", result, |mut result| {
        if let Some(token) = &token {
            result["cashier_token"] = json!(token.as_str());
        }
        (StatusCode::CREATED, Json(result)).into_response()
    });
    // The body carries a credential.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn sign_out(State(state): State<PosState>, headers: HeaderMap) -> Response {
    let cashier = match cashier(&state.pool, &state.limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let ended =
        cashier::end_cashier_session(&state.pool, &cashier, key, request_id(&headers)).await;
    command_response(&headers, "end_cashier_session", ended, |result| {
        (StatusCode::OK, Json(result)).into_response()
    })
}

async fn list(State(state): State<PosState>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match cashier::list_cashier_sessions(&state.pool, &signed_in).await {
        Ok(sessions) => (
            StatusCode::OK,
            Json(json!({ "cashier_sessions": sessions })),
        )
            .into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "list_cashier_sessions")
        }
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn revoke(
    State(state): State<PosState>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Response {
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "cashier_session_not_found");
    };
    let revoked =
        cashier::revoke_cashier_session(&state.pool, &signed_in, key, request_id(&headers), id)
            .await;
    command_response(&headers, "revoke_cashier_session", revoked, |result| {
        (StatusCode::OK, Json(result)).into_response()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenBody {
    currency: String,
    float_minor: i64,
}

async fn open(
    State(state): State<PosState>,
    headers: HeaderMap,
    Path(till_id): Path<Uuid>,
    body: Result<Json<OpenBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&state.pool, &state.limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let float = match cash_amount(body.float_minor, &body.currency) {
        Ok(float) => float,
        Err(err) => return refusal(&headers, err.code()),
    };
    let opened = retail::open_till_session(
        &state.pool,
        &cashier,
        key,
        request_id(&headers),
        till_id,
        float,
    )
    .await;
    command_response(&headers, "open_till_session", opened, |result| {
        (StatusCode::CREATED, Json(result)).into_response()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseBody {
    currency: String,
    counted_cash_minor: i64,
    /// The Owner or Manager closing a disconnected till from another one.
    approver: Option<ApproverBody>,
}

async fn close(
    State(state): State<PosState>,
    headers: HeaderMap,
    Path(till_session_id): Path<Uuid>,
    body: Result<Json<CloseBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&state.pool, &state.limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let counted = match cash_amount(body.counted_cash_minor, &body.currency) {
        Ok(counted) => counted,
        Err(err) => return refusal(&headers, err.code()),
    };
    let acting = acting(
        &state.pool,
        &state.pepper,
        caller,
        body.approver.as_ref(),
        &headers,
        "close_disconnected_till",
        refusal,
    );
    let (command, closed) = match acting.await {
        Ok(Acting::Cashier(cashier)) => {
            let closed = retail::close_till_session(
                &state.pool,
                &cashier,
                key,
                request_id(&headers),
                till_session_id,
                counted,
            )
            .await;
            if let Ok(Completed {
                outcome: Outcome::Refused(code),
                ..
            }) = &closed
                && code == "held_sales_remain"
            {
                alert_managers(&state, cashier, request_id(&headers), till_session_id);
            }
            ("close_till_session", closed)
        }
        Ok(Acting::Elsewhere(by)) => (
            "close_disconnected_till",
            retail::close_disconnected_till(
                &state.pool,
                by.decider(),
                key,
                request_id(&headers),
                till_session_id,
                counted,
            )
            .await,
        ),
        Err(response) => return *response,
    };
    command_response(&headers, command, closed, |result| {
        if result["state"] == "closed" {
            return (StatusCode::OK, Json(result)).into_response();
        }
        // The count is recorded and the session held for approval (DEC-37).
        let mut body = result;
        body["code"] = json!("variance_needs_approval");
        body["message"] =
            json!("the count doesn't match; count again, or a supervisor approves it");
        body["request_id"] = json!(request_id(&headers));
        (StatusCode::CONFLICT, Json(body)).into_response()
    })
}

/// Texts each Owner and Manager, once a session, that its cashier can't close
/// until their offline sales are decided. In its own task, so the answer never
/// waits on it or changes with it; a failure, or a shutdown, loses the text
/// only: the sales stay in the review queue.
fn alert_managers(state: &PosState, cashier: Cashier, request_id: &str, session: Uuid) {
    let OtpDelivery::Sender(sender) = &state.delivery else {
        return;
    };
    let (pool, sender, request_id) = (state.pool.clone(), sender.clone(), request_id.to_owned());
    tokio::spawn(async move {
        let phones = async {
            if !retail::first_held_sales_refusal(&pool, &cashier, &request_id, session).await? {
                return Ok(vec![]);
            }
            review_alert_phones(&pool, &cashier).await
        };
        match phones.await {
            Ok(phones) => {
                for phone in &phones {
                    // The sender logs a failure, without the number.
                    let _ = sender.alert(phone).await;
                }
            }
            Err::<_, CommandError>(_) => warn!("managers not told of a till's held sales"),
        }
    });
}

async fn disconnected(State(state): State<PosState>, headers: HeaderMap) -> Response {
    let caller = match reader(&state.pool, &state.limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let listed = retail::disconnected_till_sessions(&state.pool, caller.as_disconnected_reader());
    match listed.await {
        Ok(sessions) => {
            (StatusCode::OK, Json(json!({ "till_sessions": sessions }))).into_response()
        }
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "disconnected_till_sessions")
        }
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn current(State(state): State<PosState>, headers: HeaderMap) -> Response {
    let cashier = match cashier(&state.pool, &state.limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    match retail::current_till_session(&state.pool, &cashier).await {
        Ok(Some(session)) => (StatusCode::OK, Json(json!(session))).into_response(),
        Ok(None) => refusal(&headers, "till_session_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "current_till_session"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[cfg(test)]
impl PosState {
    /// For other modules' tests: no limits, test keys.
    pub fn for_tests(pool: PgPool) -> Self {
        PosState {
            pool,
            key: AuthKey::new(&[7; 32]).unwrap(),
            limits: Limits::unlimited(),
            pepper: PinPepper::new(&[8; 32]).unwrap(),
            till_limits: SignInLimits::unlimited(),
            trusted_proxies: TrustedProxies::default(),
            delivery: OtpDelivery::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use p256::{
        ecdsa::{DerSignature, SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_pos_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        let state = PosState {
            pool: testing::app_pool(&options().await, 2).await,
            key: AuthKey::new(&[7; 32]).unwrap(),
            limits: crate::limits::Limits::unlimited(),
            pepper: PinPepper::new(&[8; 32]).unwrap(),
            till_limits: SignInLimits::unlimited(),
            trusted_proxies: TrustedProxies::default(),
            delivery: OtpDelivery::Unavailable,
        };
        crate::app(routes(state)).layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([10, 8, 0, 1], 4000)),
        ))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
        seeded
    }

    async fn bound(user: &SeededUser, org: OrganizationId) -> String {
        testing::seed_bound_bearer(&options().await, user, org).await
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    /// An organization, a till and an enrolled terminal holding its key.
    struct Shop {
        org: OrganizationId,
        till: Uuid,
        device: Uuid,
        signing: SigningKey,
    }

    async fn shop(owner: &SeededUser, seed: u8) -> Shop {
        let options = options().await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let till = testing::seed_till(&options, org).await;
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = signing.verifying_key().to_public_key_der().unwrap();
        let device = testing::seed_device(&options, org, till, spki.as_bytes()).await;
        Shop {
            org,
            till,
            device,
            signing,
        }
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-pos")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-pos", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    /// A challenge for the shop's terminal, signed by it: the start body.
    async fn signed_start(router: &Router, bearer: &str, shop: &Shop) -> Value {
        let response = send(
            router,
            "POST",
            &format!("/v1/devices/{}/challenges", shop.device),
            Some(bearer),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert_eq!(body["expires_in"], 120);
        let challenge = body["challenge"].as_str().unwrap().to_owned();
        let signature: DerSignature = shop
            .signing
            .sign(&CashierChallenge::signed_message(&challenge));
        json!({
            "device_id": shop.device,
            "challenge": challenge,
            "signature": STANDARD.encode(signature.as_bytes()),
        })
    }

    async fn start_session(router: &Router, bearer: &str, n: u32, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/cashier-sessions",
            Some(bearer),
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    /// Signs `who` in at the shop's terminal: the cashier bearer.
    async fn at_till(router: &Router, who: &SeededUser, shop: &Shop, n: u32) -> String {
        let bearer = bound(who, shop.org).await;
        let body = signed_start(router, &bearer, shop).await;
        let response = start_session(router, &bearer, n, body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        format!("Bearer {}", body["cashier_token"].as_str().unwrap())
    }

    async fn open(
        router: &Router,
        cashier: &str,
        n: u32,
        till: Uuid,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/tills/{till}/sessions"),
            Some(cashier),
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    async fn close(
        router: &Router,
        cashier: &str,
        n: u32,
        session: &str,
        counted: i64,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/till-sessions/{session}/close"),
            Some(cashier),
            Some(&key(n)),
            Some(json!({ "currency": "ZMW", "counted_cash_minor": counted })),
        )
        .await
    }

    /// Mwapsam, 1 Jan 2027: a cashier counts without being told what to find,
    /// or by how much they are out.
    #[tokio::test]
    async fn accountability_a_cashier_counts_without_the_expected_cash() {
        let router = router().await;
        let owner = user(980).await;
        let shop = shop(&owner, 98).await;
        let cashier = member(shop.org, 981, "cashier").await;
        let cashier = at_till(&router, &cashier, &shop, 981).await;
        let float = json!({ "currency": "ZMW", "float_minor": 50_000 });
        let opened = json_body(open(&router, &cashier, 982, shop.till, float).await).await;
        let session = opened["till_session_id"].as_str().unwrap().to_owned();

        let uri = "/v1/till-sessions/current";
        let current = json_body(send(&router, "GET", uri, Some(&cashier), None, None).await).await;
        assert_eq!(current["state"], "open");
        assert!(current["expected_cash_minor"].is_null(), "{current}");

        let response = close(&router, &cashier, 983, &session, 49_500).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let held = json_body(response).await;
        assert_eq!(held["code"], "variance_needs_approval");
        assert_eq!(held["counted_cash_minor"], 49_500);
        assert!(held["expected_cash_minor"].is_null(), "{held}");
        assert!(held["variance_minor"].is_null(), "{held}");

        let response = close(&router, &cashier, 984, &session, 50_000).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["variance_minor"], 0);
    }

    #[tokio::test]
    async fn pos01_sign_in_open_count_close_and_sign_out() {
        let router = router().await;
        let owner = user(1).await;
        let shop = shop(&owner, 1).await;
        let bearer = bound(&owner, shop.org).await;

        let body = signed_start(&router, &bearer, &shop).await;
        let response = start_session(&router, &bearer, 1, body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let started = json_body(response).await;
        assert_eq!(started["till_id"], shop.till.to_string());
        assert_eq!(started["takeover"], false);
        let cashier = format!("Bearer {}", started["cashier_token"].as_str().unwrap());

        let response = open(
            &router,
            &cashier,
            2,
            shop.till,
            json!({ "currency": "ZMW", "float_minor": 50_000 }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let opened = json_body(response).await;
        assert_eq!(opened["state"], "open");
        let session = opened["till_session_id"].as_str().unwrap().to_owned();

        let response = send(
            &router,
            "GET",
            "/v1/till-sessions/current",
            Some(&cashier),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let current = json_body(response).await;
        assert_eq!(current["expected_cash_minor"], 50_000, "the Owner sees it");
        // U6: the session carries its till's branch, the same in both answers.
        assert!(opened["branch_id"].is_string());
        assert_eq!(current["branch_id"], opened["branch_id"]);

        let response = close(&router, &cashier, 3, &session, 49_500).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let held = json_body(response).await;
        assert_eq!(held["code"], "variance_needs_approval");
        assert_eq!(held["variance_minor"], -500);
        assert_eq!(held["state"], "counting");
        assert_eq!(held["request_id"], "req-pos");

        let response = close(&router, &cashier, 4, &session, 50_000).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["state"], "closed");
        let none = send(
            &router,
            "GET",
            "/v1/till-sessions/current",
            Some(&cashier),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(none, StatusCode::NOT_FOUND).await,
            "till_session_not_found"
        );

        let response = send(
            &router,
            "DELETE",
            "/v1/cashier-sessions/current",
            Some(&cashier),
            Some(&key(5)),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let after = open(
            &router,
            &cashier,
            6,
            shop.till,
            json!({ "currency": "ZMW", "float_minor": 0 }),
        )
        .await;
        assert_eq!(
            refusal(after, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn retries_replay_and_a_changed_body_under_the_same_key_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let shop = shop(&owner, 2).await;
        let bearer = bound(&owner, shop.org).await;

        let body = signed_start(&router, &bearer, &shop).await;
        let first = json_body(start_session(&router, &bearer, 7, body.clone()).await).await;
        let again = start_session(&router, &bearer, 7, body).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(again).await["cashier_token"],
            first["cashier_token"],
            "the same token"
        );
        let other = signed_start(&router, &bearer, &shop).await;
        let changed = start_session(&router, &bearer, 7, other).await;
        assert_eq!(
            refusal(changed, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let cashier = format!("Bearer {}", first["cashier_token"].as_str().unwrap());
        let float = json!({ "currency": "ZMW", "float_minor": 1_000 });
        let opened = json_body(open(&router, &cashier, 8, shop.till, float.clone()).await).await;
        let replay = open(&router, &cashier, 8, shop.till, float).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(replay).await["till_session_id"],
            opened["till_session_id"]
        );
        let changed = open(
            &router,
            &cashier,
            8,
            shop.till,
            json!({ "currency": "ZMW", "float_minor": 2_000 }),
        )
        .await;
        assert_eq!(
            refusal(changed, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let second = open(
            &router,
            &cashier,
            9,
            shop.till,
            json!({ "currency": "ZMW", "float_minor": 0 }),
        )
        .await;
        assert_eq!(
            refusal(second, StatusCode::CONFLICT).await,
            "session_already_open"
        );
    }

    #[tokio::test]
    async fn tokens_keys_and_bodies_are_checked_at_the_edge() {
        let router = router().await;
        let owner = user(3).await;
        let shop = shop(&owner, 3).await;
        let bearer = bound(&owner, shop.org).await;
        let cashier = at_till(&router, &owner, &shop, 10).await;
        let till_path = format!("/v1/tills/{}/sessions", shop.till);
        let float = json!({ "currency": "ZMW", "float_minor": 0 });

        // A challenge with no token is a shared till's (slice 1), but a token
        // that isn't a live access token is still refused.
        let stale = send(
            &router,
            "POST",
            &format!("/v1/devices/{}/challenges", shop.device),
            Some("Bearer not-a-live-token-0000000000000000"),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(stale, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        for (method, uri) in [
            ("POST", "/v1/cashier-sessions".to_owned()),
            ("DELETE", "/v1/cashier-sessions/current".to_owned()),
            ("POST", till_path.clone()),
            ("GET", "/v1/till-sessions/current".to_owned()),
        ] {
            let response = send(
                &router,
                method,
                &uri,
                None,
                Some(&key(11)),
                Some(float.clone()),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{uri}"
            );
        }
        let user_token = send(
            &router,
            "POST",
            &till_path,
            Some(&bearer),
            Some(&key(12)),
            Some(float.clone()),
        )
        .await;
        assert_eq!(
            refusal(user_token, StatusCode::UNAUTHORIZED).await,
            "unauthenticated",
            "a user's token is not a cashier token"
        );
        let cashier_token = send(
            &router,
            "POST",
            &format!("/v1/devices/{}/challenges", shop.device),
            Some(&cashier),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(cashier_token, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );

        let no_key = send(
            &router,
            "POST",
            &till_path,
            Some(&cashier),
            None,
            Some(float),
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        for (body, code) in [
            (
                json!({ "currency": "ZMW", "float_minor": -1 }),
                "amount_negative",
            ),
            (
                json!({ "currency": "USD", "float_minor": 0 }),
                "unsupported_currency",
            ),
            (json!({ "currency": "ZMW" }), "invalid_request"),
        ] {
            let response = open(&router, &cashier, 13, shop.till, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        let mut forged = signed_start(&router, &bearer, &shop).await;
        forged["signature"] = json!(STANDARD.encode(b"not a signature"));
        let response = start_session(&router, &bearer, 14, forged).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "challenge_invalid"
        );
    }

    #[tokio::test]
    async fn r10_dec31_and_r08_refusals_reach_the_client_with_their_codes() {
        let router = router().await;
        let owner = user(4).await;
        let shop = shop(&owner, 4).await;
        let opener = member(shop.org, 5, "cashier").await;
        let next = member(shop.org, 6, "cashier").await;
        let viewer = member(shop.org, 7, "viewer").await;

        let opening = at_till(&router, &opener, &shop, 15).await;
        let opened = open(
            &router,
            &opening,
            16,
            shop.till,
            json!({ "currency": "ZMW", "float_minor": 0 }),
        )
        .await;
        assert_eq!(opened.status(), StatusCode::CREATED);
        let next_bearer = bound(&next, shop.org).await;
        let body = signed_start(&router, &next_bearer, &shop).await;
        let switch = start_session(&router, &next_bearer, 17, body).await;
        assert_eq!(
            refusal(switch, StatusCode::CONFLICT).await,
            "till_session_open"
        );

        let viewer_bearer = bound(&viewer, shop.org).await;
        let body = signed_start(&router, &viewer_bearer, &shop).await;
        let viewing = start_session(&router, &viewer_bearer, 18, body).await;
        assert_eq!(
            refusal(viewing, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );

        let stranger = user(8).await;
        let elsewhere = crate::pos::tests::shop(&stranger, 8).await;
        let foreign_bearer = bound(&owner, shop.org).await;
        let body = signed_start(&router, &foreign_bearer, &elsewhere).await;
        let foreign = start_session(&router, &foreign_bearer, 19, body).await;
        assert_eq!(
            refusal(foreign, StatusCode::FORBIDDEN).await,
            "device_not_bound"
        );

        let theirs = at_till(&router, &stranger, &elsewhere, 20).await;
        let their_session = json_body(
            open(
                &router,
                &theirs,
                21,
                elsewhere.till,
                json!({ "currency": "ZMW", "float_minor": 0 }),
            )
            .await,
        )
        .await;
        let cross = close(
            &router,
            &opening,
            22,
            their_session["till_session_id"].as_str().unwrap(),
            0,
        )
        .await;
        assert_eq!(
            refusal(cross, StatusCode::NOT_FOUND).await,
            "till_session_not_found"
        );
        let other_till = open(
            &router,
            &opening,
            23,
            elsewhere.till,
            json!({ "currency": "ZMW", "float_minor": 0 }),
        )
        .await;
        assert_eq!(
            refusal(other_till, StatusCode::NOT_FOUND).await,
            "till_not_found"
        );
    }

    #[tokio::test]
    async fn owners_and_managers_list_and_revoke_cashier_sessions_in_their_organization() {
        let router = router().await;
        let owner = user(60).await;
        let shop = shop(&owner, 60).await;
        let manager = member(shop.org, 61, "manager").await;
        let cashier = member(shop.org, 62, "cashier").await;
        let options = options().await;
        let seeded = testing::seed_cashier_session(&options, &cashier, shop.org, shop.device).await;
        let as_manager = bound(&manager, shop.org).await;
        let as_cashier = bound(&cashier, shop.org).await;

        let listed = send(
            &router,
            "GET",
            "/v1/cashier-sessions",
            Some(&as_manager),
            None,
            None,
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let body = json_body(listed).await;
        let sessions = body["cashier_sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{body}");
        assert_eq!(
            sessions[0]["cashier_session_id"],
            seeded.cashier_session_id.to_string()
        );
        assert_eq!(sessions[0]["user_id"], cashier.user_id.to_string());
        assert_eq!(sessions[0]["live"], true);
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    "/v1/cashier-sessions",
                    Some(&as_cashier),
                    None,
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                send(&router, "GET", "/v1/cashier-sessions", None, None, None).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );

        let uri = format!("/v1/cashier-sessions/{}/revoke", seeded.cashier_session_id);
        assert_eq!(
            refusal(
                send(&router, "POST", &uri, Some(&as_manager), None, None).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_cashier),
                    Some(&key(60)),
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let other_owner = user(63).await;
        let other = shop_of(&other_owner).await;
        assert_eq!(
            refusal(
                send(&router, "POST", &uri, Some(&other), Some(&key(61)), None).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "cashier_session_not_found"
        );
        let revoked = send(
            &router,
            "POST",
            &uri,
            Some(&as_manager),
            Some(&key(62)),
            None,
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(json_body(revoked).await["state"], "revoked");
        let replay = send(
            &router,
            "POST",
            &uri,
            Some(&as_manager),
            Some(&key(62)),
            None,
        )
        .await;
        assert_eq!(replay.status(), StatusCode::OK);
        let other_uri = format!("/v1/cashier-sessions/{}/revoke", Uuid::now_v7());
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &other_uri,
                    Some(&as_manager),
                    Some(&key(62)),
                    None
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_manager),
                    Some(&key(63)),
                    None
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "cashier_session_ended"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "DELETE",
                    "/v1/cashier-sessions/current",
                    Some(&seeded.bearer),
                    Some(&key(64)),
                    None
                )
                .await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated",
            "a revoked session's token no longer works"
        );
        let after = send(
            &router,
            "GET",
            "/v1/cashier-sessions",
            Some(&as_manager),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(after).await["cashier_sessions"], json!([]));
    }

    /// The bearer of a new organization's owner, for cross-organization checks.
    async fn shop_of(owner: &SeededUser) -> String {
        let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
        bound(owner, org).await
    }
}
