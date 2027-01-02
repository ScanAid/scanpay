//! `/v1/guest`: what a restaurant's guest does from their own phone (04 §8.4;
//! V32, M3, decided by Mwapsam 31 Dec 2026).
//!
//! No sign-in and no permission. A request presents the code its QR held
//! (`Guest-Code`) or the token its phone made for itself (`Guest-Token`), and
//! that alone says which organization and table it is at: nothing in a query
//! or a body can. Both travel in headers, never an address, and are never
//! logged (05 §4).
//!
//! Nothing here starts or records a payment. A guest may hold a share of
//! their table's bill; staff record what was paid (V25).
//!
//! Each request counts against its client address, then against its code or
//! its phone ([`crate::limits::GuestLimits`]), and never against the
//! organization's own quota, so no guest can stop a till.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{db, domain::restaurant_guest::GuestLine};
use scanpay_tx::{
    CommandError, Completed, Guest, GuestCaller, GuestCode, GuestToken, Outcome, TableCode,
    authenticate_guest, find_table_code,
};
use serde::Deserialize;
use sqlx::PgPool;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    client::{TrustedProxies, client_address},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::GuestLimits,
    restaurant_bills::{self, ShareBody},
    restaurant_orders,
};

/// Twenty dishes with their answers and notes; anything larger is refused
/// before parsing.
const BODY_LIMIT: usize = 32 * 1024;

#[derive(Clone)]
pub struct GuestState {
    pub pool: PgPool,
    pub limits: GuestLimits,
    pub trusted_proxies: TrustedProxies,
    /// `POS_RECORDED_TENDERS`: whether a bill can be split at all.
    pub recorded_tenders: bool,
    /// `GUEST_WEB_ORIGIN`: the one web address whose pages may call these
    /// from a browser; none when unset.
    pub web_origin: Option<HeaderValue>,
}

pub fn routes(state: GuestState) -> Router {
    let web_origin = state.web_origin.clone();
    let routes = Router::new()
        .route("/v1/guest/menu", get(menu))
        .route("/v1/guest/orders", post(order))
        .route("/v1/guest/orders/{id}/withdraw", post(withdraw))
        .route("/v1/guest/sitting", get(sitting))
        .route("/v1/guest/bill-shares", post(hold_share))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state);
    match web_origin {
        Some(origin) => routes.layer(from_the_web_app(origin)),
        None => routes,
    }
}

/// Lets pages served at `origin`, and no others, call these from a browser.
/// The browser enforces it: a page elsewhere can't send a code or a token, or
/// read an answer. It is no access check, which the code and the token are.
/// Without cookies, so no credentials are allowed.
fn from_the_web_app(origin: HeaderValue) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::list([origin]))
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([
            header::CONTENT_TYPE,
            HeaderName::from_static("guest-code"),
            HeaderName::from_static("guest-token"),
            HeaderName::from_static("idempotency-key"),
        ])
        .expose_headers([header::RETRY_AFTER, HeaderName::from_static("x-request-id")])
        .max_age(Duration::from_secs(600))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderBody {
    guest_order_id: Uuid,
    lines: Vec<LineBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineBody {
    product_id: Uuid,
    quantity: u32,
    #[serde(default)]
    modifier_ids: Vec<Uuid>,
    #[serde(default)]
    option_ids: Vec<Uuid>,
    note: Option<String>,
}

impl From<LineBody> for GuestLine {
    fn from(body: LineBody) -> Self {
        GuestLine {
            product: body.product_id,
            quantity: body.quantity,
            modifiers: body.modifier_ids,
            options: body.option_ids,
            note: body.note,
        }
    }
}

/// The refusals a guest gets that staff don't, or reads differently.
fn guest_refusal(headers: &HeaderMap, code: &str) -> Option<Response> {
    let (status, message) = match code {
        "code_not_found" => (
            StatusCode::NOT_FOUND,
            "this code no longer works; ask staff for the table's new one",
        ),
        "guest_menu_off" => (
            StatusCode::CONFLICT,
            "the menu isn't online here; ask staff",
        ),
        "table_code_required" => (
            StatusCode::CONFLICT,
            "this code shows the menu only; scan the one on your table to order",
        ),
        "ordering_closed" => (
            StatusCode::CONFLICT,
            "orders from phones are closed now; ask staff",
        ),
        "table_served_by_staff" => (
            StatusCode::CONFLICT,
            "staff are already serving this table; order with them",
        ),
        "sitting_closed" => (
            StatusCode::CONFLICT,
            "this visit has ended; scan the table's code to start again",
        ),
        "phone_blocked" => (StatusCode::FORBIDDEN, "order with staff, please"),
        "phone_not_confirmed" => (
            StatusCode::CONFLICT,
            "staff haven't confirmed this phone's first order yet",
        ),
        "order_waiting" => (
            StatusCode::CONFLICT,
            "your last order still waits for staff; they confirm it first",
        ),
        "too_many_orders_waiting" => (
            StatusCode::CONFLICT,
            "staff are still answering this table's other orders; ask them, or try again soon",
        ),
        "other_table_code" => (
            StatusCode::CONFLICT,
            "this code is another table's; start again there, or scan your own table's",
        ),
        "guest_order_not_found" => (StatusCode::NOT_FOUND, "this phone sent no such order"),
        "guest_order_decided" => (
            StatusCode::CONFLICT,
            "staff already answered this order; ask them to change it",
        ),
        "order_has_bill" => (
            StatusCode::CONFLICT,
            "the table has its bill; ask staff to order more",
        ),
        "bill_not_found" => (StatusCode::NOT_FOUND, "the table has no bill yet"),
        "share_already_held" => (
            StatusCode::CONFLICT,
            "you already hold a share; pay it, or let it run out",
        ),
        "order_lines_invalid" => (StatusCode::BAD_REQUEST, "an order holds 1 to 20 dishes"),
        "quantity_invalid" => (StatusCode::BAD_REQUEST, "a quantity is 1 to 99"),
        "note_invalid" => (
            StatusCode::BAD_REQUEST,
            "a note is at most 140 characters of plain text",
        ),
        "product_not_enabled" | "organization_inactive" => (
            StatusCode::FORBIDDEN,
            "ordering by phone isn't available here",
        ),
        _ => return None,
    };
    Some(refuse(headers, status, code, message))
}

/// Ordering's refusals: a guest's own, else the ones a dish gets at the till.
fn order_refusal(headers: &HeaderMap, code: &str) -> Response {
    guest_refusal(headers, code).unwrap_or_else(|| restaurant_orders::refusal(headers, code))
}

fn share_refusal(headers: &HeaderMap, code: &str) -> Response {
    guest_refusal(headers, code).unwrap_or_else(|| restaurant_bills::refusal(headers, code))
}

/// What a phone shows is its own; no cache between keeps it.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Counts the request against its client address, before anything is read.
fn admit(state: &GuestState, headers: &HeaderMap, peer: SocketAddr) -> Result<(), Box<Response>> {
    let address =
        client_address(Some(peer), headers, &state.trusted_proxies).unwrap_or_else(|| peer.ip());
    state.limits.address(headers, address)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The working code presented. Anything else, sent or not, is one answer.
async fn scanned(state: &GuestState, headers: &HeaderMap) -> Result<GuestCode, Box<Response>> {
    let unknown = || Box::new(order_refusal(headers, "code_not_found"));
    let code: TableCode = header_text(headers, "guest-code")
        .and_then(|raw| raw.parse().ok())
        .ok_or_else(unknown)?;
    match find_table_code(&state.pool, &code).await {
        Ok(Some(found)) => {
            state.limits.code(headers, found.id())?;
            Ok(found)
        }
        Ok(None) => Err(unknown()),
        Err(err) => Err(Box::new(error::internal(headers, &err, "find_table_code"))),
    }
}

/// The phone whose token this is, if it has ordered.
async fn phone(
    state: &GuestState,
    headers: &HeaderMap,
    token: &GuestToken,
) -> Result<Option<Guest>, Box<Response>> {
    match authenticate_guest(&state.pool, token).await {
        Ok(Some(guest)) => {
            state.limits.phone(headers, guest.phone_id())?;
            Ok(Some(guest))
        }
        Ok(None) => Ok(None),
        Err(err) => Err(Box::new(error::internal(
            headers,
            &err,
            "authenticate_guest",
        ))),
    }
}

/// A phone that has ordered, or 401.
async fn seated(state: &GuestState, headers: &HeaderMap) -> Result<Guest, Box<Response>> {
    let token = header_text(headers, "guest-token").and_then(|raw| raw.parse().ok());
    let guest = match token {
        Some(token) => phone(state, headers, &token).await?,
        None => None,
    };
    guest.ok_or_else(|| Box::new(unauthenticated(headers)))
}

/// A finished command as its response, logged by command and outcome only.
fn respond(
    headers: &HeaderMap,
    command_key: &'static str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
    refusal: fn(&HeaderMap, &str) -> Response,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            no_store((success, Json(result)).into_response())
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

fn shown(
    headers: &HeaderMap,
    what: &'static str,
    read: Result<serde_json::Value, CommandError>,
) -> Response {
    match read {
        Ok(value) => no_store((StatusCode::OK, Json(value)).into_response()),
        Err(CommandError::Refused(code)) => order_refusal(headers, code),
        Err(CommandError::Database(err)) => error::internal(headers, &err, what),
        // A read stores no key, and its credential was just looked up.
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(headers)
        }
    }
}

async fn menu(
    State(state): State<GuestState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, peer) {
        return *response;
    }
    match scanned(&state, &headers).await {
        Ok(code) => shown(
            &headers,
            "read_guest_menu",
            db::read_guest_menu(&state.pool, &code).await,
        ),
        Err(response) => *response,
    }
}

async fn sitting(
    State(state): State<GuestState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = admit(&state, &headers, peer) {
        return *response;
    }
    match seated(&state, &headers).await {
        Ok(guest) => shown(
            &headers,
            "read_guest_sitting",
            db::read_guest_sitting(&state.pool, guest).await,
        ),
        Err(response) => *response,
    }
}

/// The working code sent with a token already used, if any. A missing,
/// malformed, unknown or replaced one is none, and stops no one.
async fn scanned_again(
    state: &GuestState,
    headers: &HeaderMap,
) -> Result<Option<GuestCode>, Box<Response>> {
    let Some(code) = header_text(headers, "guest-code").and_then(|raw| raw.parse().ok()) else {
        return Ok(None);
    };
    find_table_code(&state.pool, &code)
        .await
        .map_err(|err| Box::new(error::internal(headers, &err, "find_table_code")))
}

/// The phone's token says where it sits. Only one that never ordered needs
/// the table's code, so a code replaced mid-meal stops no one; but one that
/// works at another table stops the order, for the guest has moved.
async fn order(
    State(state): State<GuestState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<OrderBody>, JsonRejection>,
) -> Response {
    if let Err(response) = admit(&state, &headers, peer) {
        return *response;
    }
    let Some(token) = header_text(&headers, "guest-token").and_then(|raw| raw.parse().ok()) else {
        return unauthenticated(&headers);
    };
    let (caller, again) = match phone(&state, &headers, &token).await {
        Ok(Some(guest)) => match scanned_again(&state, &headers).await {
            Ok(code) => (GuestCaller::Seated(guest), code),
            Err(response) => return *response,
        },
        Ok(None) => match scanned(&state, &headers).await {
            Ok(code) => (GuestCaller::AtTable(code), None),
            Err(response) => return *response,
        },
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let sent = db::send_guest_order(
        &state.pool,
        &caller,
        again,
        &token,
        request_id(&headers),
        body.guest_order_id,
        body.lines.into_iter().map(GuestLine::from).collect(),
    )
    .await;
    respond(
        &headers,
        "send_guest_order",
        StatusCode::CREATED,
        sent,
        order_refusal,
    )
}

async fn withdraw(
    State(state): State<GuestState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = admit(&state, &headers, peer) {
        return *response;
    }
    let guest = match seated(&state, &headers).await {
        Ok(guest) => guest,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return restaurant_bills::missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return order_refusal(&headers, "guest_order_not_found");
    };
    let back = db::withdraw_guest_order(&state.pool, guest, key, request_id(&headers), id).await;
    respond(
        &headers,
        "withdraw_guest_order",
        StatusCode::OK,
        back,
        order_refusal,
    )
}

async fn hold_share(
    State(state): State<GuestState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<ShareBody>, JsonRejection>,
) -> Response {
    if let Err(response) = admit(&state, &headers, peer) {
        return *response;
    }
    let guest = match seated(&state, &headers).await {
        Ok(guest) => guest,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return restaurant_bills::missing_key(&headers);
    };
    let Some(what) = body.ok().and_then(|Json(body)| body.request()) else {
        return invalid_request(&headers);
    };
    let held = db::hold_guest_share(
        &state.pool,
        guest,
        key,
        request_id(&headers),
        what,
        state.recorded_tenders,
    )
    .await;
    respond(
        &headers,
        "hold_guest_share",
        StatusCode::CREATED,
        held,
        share_refusal,
    )
}
