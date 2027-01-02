//! The staff side of ordering by a restaurant's guests (04 §8.4; V32, M3,
//! decided by Mwapsam 31 Dec 2026); the guests' own is [`crate::guest`].
//!
//! With a member's access token, holding `table.manage` (Owner and Manager):
//! what each branch's guests can do and at which till
//! (`/v1/restaurant/guest-settings`), and the codes on its tables
//! (`/v1/restaurant/guest-codes`). With a cashier token, holding
//! `sale.create`, at any till of the branch: the orders that wait
//! (`/v1/restaurant/guest-orders`), confirming or refusing one, refusing all of
//! a table's at once, and ending a sitting no one confirmed. An Owner or Manager (`till.manage`) also refuses
//! one with their own token, or at another till with their PIN when its till is
//! disconnected (slice 2c), so that till can close. An organization that doesn't run Restaurant is
//! refused `product_not_enabled` on every route (POS-26); the organization
//! comes from the session, never the body (R-01). A code is never logged, and
//! no cache keeps one.

use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, CodeFor},
    domain::restaurant_guest::GuestSetting,
};
use scanpay_shared::domain::pin::PinPepper;
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    pin::{ApproverBody, Pepper, approver_at_till},
    restaurant_orders::{self, missing_key},
};

const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api, pepper: PinPepper) -> Router {
    Router::new()
        .route("/v1/restaurant/guest-settings", get(settings).put(set))
        .route("/v1/restaurant/guest-codes", get(codes).post(replace_code))
        .route("/v1/restaurant/guest-orders", get(waiting))
        .route("/v1/restaurant/guest-orders/{id}/confirm", post(confirm))
        .route("/v1/restaurant/guest-orders/{id}/refuse", post(deny))
        .route("/v1/restaurant/sittings/{id}/close", post(close))
        .route("/v1/restaurant/sittings/{id}/refuse-orders", post(deny_all))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(Pepper(pepper)))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingBody {
    branch_id: Uuid,
    mode: String,
    till_id: Option<Uuid>,
    /// 0 for a branch never set.
    version: i32,
}

/// Exactly one: a table's code, or a branch's for the menu alone.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeBody {
    table_id: Option<Uuid>,
    menu_branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodesQuery {
    branch_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefuseBody {
    reason: String,
    #[serde(default)]
    block_phone: bool,
    /// At another till only (slice 2c): who decides for a disconnected one.
    approver: Option<ApproverBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseBody {
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefuseAllBody {
    reason: String,
    #[serde(default)]
    block_phones: bool,
}

fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "guest_till_required" => (
            StatusCode::BAD_REQUEST,
            "ordering names the till that takes guests' orders, and nothing else does",
        ),
        "branch_not_found" => (StatusCode::NOT_FOUND, "no such active branch here"),
        "till_not_found" => (StatusCode::NOT_FOUND, "no such till in this branch"),
        "till_inactive" => (StatusCode::CONFLICT, "this till is closed for good"),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "these settings changed; read them again and retry",
        ),
        "table_closed" => (StatusCode::CONFLICT, "a closed table has no code"),
        "guest_order_not_found" => (StatusCode::NOT_FOUND, "no such guest order in this branch"),
        "guest_order_decided" => (StatusCode::CONFLICT, "this order was already answered"),
        "guest_order_changed" => (
            StatusCode::CONFLICT,
            "a dish changed since the guest ordered; refuse it so they order again",
        ),
        "session_closed" => (
            StatusCode::CONFLICT,
            "the till that takes guests' orders is being counted or closed",
        ),
        "sitting_not_found" => (StatusCode::NOT_FOUND, "no such sitting in this branch"),
        "sitting_closed" => (StatusCode::CONFLICT, "this sitting has already ended"),
        "sitting_has_order" => (
            StatusCode::CONFLICT,
            "this table has an order; pay or cancel that",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => return restaurant_orders::refusal(headers, code),
    };
    refuse(headers, status, code, message)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// A finished command as its response, logged by command and outcome only.
fn respond(
    headers: &HeaderMap,
    command_key: &'static str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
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

/// A list as `{ name: rows }`.
fn listed(
    headers: &HeaderMap,
    name: &'static str,
    rows: Result<Vec<Value>, CommandError>,
) -> Response {
    match rows {
        Ok(rows) => no_store((StatusCode::OK, Json(json!({ name: rows }))).into_response()),
        Err(CommandError::Refused(code)) => refusal(headers, code),
        Err(CommandError::Database(err)) => error::internal(headers, &err, name),
        // A read stores no key and checks no session state beyond the token.
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(headers)
        }
    }
}

async fn settings(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => listed(
            &headers,
            "settings",
            db::list_guest_settings(&pool, &signed_in).await,
        ),
        Err(response) => *response,
    }
}

async fn set(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<SettingBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let setting = match GuestSetting::parse(&body.mode, body.till_id) {
        Some(Ok(setting)) => setting,
        Some(Err(err)) => return refusal(&headers, err.code()),
        None => return invalid_request(&headers),
    };
    let result = db::set_guest_settings(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        body.branch_id,
        body.version,
        setting,
    )
    .await;
    respond(&headers, "set_guest_settings", StatusCode::OK, result)
}

async fn codes(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<CodesQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    listed(
        &headers,
        "codes",
        db::list_table_codes(&pool, &signed_in, query.branch_id).await,
    )
}

async fn replace_code(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<CodeBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let code_for = match body {
        Ok(Json(CodeBody {
            table_id: Some(table),
            menu_branch_id: None,
        })) => CodeFor::Table(table),
        Ok(Json(CodeBody {
            table_id: None,
            menu_branch_id: Some(branch),
        })) => CodeFor::Menu { branch },
        _ => return invalid_request(&headers),
    };
    let result =
        db::replace_table_code(&pool, &signed_in, key, request_id(&headers), code_for).await;
    respond(&headers, "replace_table_code", StatusCode::CREATED, result)
}

async fn waiting(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => listed(
            &headers,
            "orders",
            db::list_waiting_guest_orders(&pool, &cashier).await,
        ),
        Err(response) => *response,
    }
}

async fn confirm(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "guest_order_not_found");
    };
    let result = db::confirm_guest_order(&pool, &cashier, key, request_id(&headers), id).await;
    respond(&headers, "confirm_guest_order", StatusCode::OK, result)
}

async fn deny(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RefuseBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "guest_order_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let (correlation, reason, block) = (request_id(&headers), &body.reason, body.block_phone);
    let result = match (&caller, &body.approver) {
        (Reader::Terminal(cashier), None) => {
            db::refuse_guest_order(&pool, cashier, key, correlation, id, reason, block).await
        }
        (Reader::Member(signed_in), None) => {
            db::refuse_guest_order_as_member(&pool, signed_in, key, correlation, id, reason, block)
                .await
        }
        (Reader::Member(_), Some(_)) => return invalid_request(&headers),
        (Reader::Terminal(cashier), Some(approver)) => {
            let at_till = approver_at_till(
                &pool,
                &pepper,
                cashier,
                approver,
                &headers,
                "refuse_disconnected_guest_order",
                refusal,
            );
            let at_till = match at_till.await {
                Ok(at_till) => at_till,
                Err(response) => return *response,
            };
            db::refuse_disconnected_guest_order(
                &pool,
                &at_till,
                key,
                correlation,
                id,
                reason,
                block,
            )
            .await
        }
    };
    respond(&headers, "refuse_guest_order", StatusCode::OK, result)
}

async fn close(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CloseBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "sitting_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result =
        db::close_sitting(&pool, &cashier, key, request_id(&headers), id, &body.reason).await;
    respond(&headers, "close_sitting", StatusCode::OK, result)
}

async fn deny_all(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RefuseAllBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "sitting_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let (correlation, reason, block) = (request_id(&headers), &body.reason, body.block_phones);
    let result =
        db::refuse_waiting_orders(&pool, &cashier, key, correlation, id, reason, block).await;
    respond(&headers, "refuse_waiting_orders", StatusCode::OK, result)
}
