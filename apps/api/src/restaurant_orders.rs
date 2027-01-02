//! `/v1/restaurant/orders`: Restaurant open orders at a till (04 §8.4; V5,
//! decided by Mwapsam 26 Dec 2026).
//!
//! A waiter works with the cashier token of the till the order sits at.
//! `POST /v1/restaurant/orders` opens an order (the device's order id is its
//! key, so a retry returns the same order); lines are added, changed and
//! removed as records (R3); an order is cancelled by its opener with a
//! reason (or, 27 Dec 2026, by an Owner or Manager with their member token); `GET /v1/restaurant/orders` lists the till's branch's open
//! orders. An organization that doesn't run Restaurant is refused
//! `product_not_enabled` (POS-26). The handler authenticates, then parses,
//! then calls retail. Nothing here logs a name or a reason.

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
};
use scanpay_retail::db;
use scanpay_shared::domain::pin::PinPepper;
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    pin::{ApproverBody, Pepper, approver_at_till},
};

/// An id, a product and a quantity, or a reason; anything larger is refused
/// before parsing.
const BODY_LIMIT: usize = 4 * 1024;

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api, pepper: PinPepper) -> Router {
    Router::new()
        .route("/v1/restaurant/orders", post(open).get(list))
        .route("/v1/restaurant/orders/{id}", get(read))
        .route("/v1/restaurant/orders/{id}/lines", post(add_line))
        .route("/v1/restaurant/orders/{id}/lines/{line_no}", patch(change_line))
        .route("/v1/restaurant/orders/{id}/lines/{line_no}", delete(remove_line))
        .route("/v1/restaurant/orders/{id}/cancel", post(cancel))
        .route("/v1/restaurant/orders/{id}/tickets", post(send_ticket).get(tickets))
        .route("/v1/restaurant/tickets", get(feed))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(Pepper(pepper)))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenBody {
    order_id: Uuid,
    /// The table; none is a takeaway order.
    table_id: Option<Uuid>,
}

/// A client never sends a price: the catalogue's is kept on the line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    product_id: Uuid,
    quantity: i64,
    /// From the organization's list; none when absent.
    #[serde(default)]
    modifier_ids: Vec<Uuid>,
    /// One for each question the dish asks (V33); none when absent.
    #[serde(default)]
    option_ids: Vec<Uuid>,
}

/// Exactly one of `quantity`, `modifier_ids` and `option_ids`; a `reason` only with a
/// quantity (a cut of a line the kitchen has needs one). Anything else is
/// `invalid_request`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeBody {
    quantity: Option<i64>,
    modifier_ids: Option<Vec<Uuid>>,
    option_ids: Option<Vec<Uuid>>,
    reason: Option<String>,
}

/// A removal's optional body: the reason a line the kitchen has needs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveBody {
    reason: String,
}

/// The kitchen feed: tickets after feed number `after` (0 by default), at
/// most `limit` (1 to 200, 100 by default).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedQuery {
    after: Option<i64>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    pub(crate) cursor: Option<Uuid>,
    pub(crate) limit: Option<u16>,
}

pub(crate) const LIST_LIMIT: u16 = 50;
pub(crate) const LIST_LIMIT_MAX: u16 = 100;

const FEED_LIMIT: u32 = 100;
const FEED_LIMIT_MAX: u32 = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    reason: String,
    /// The Owner or Manager clearing a disconnected till from another one.
    approver: Option<ApproverBody>,
}

/// A quantity outside `u32` is as invalid as 0; retail refuses both
/// `quantity_invalid`.
fn quantity_of(quantity: i64) -> u32 {
    u32::try_from(quantity).unwrap_or(0)
}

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
        "product_not_enabled" => (
            StatusCode::FORBIDDEN,
            "this organization doesn't run Restaurant",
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
        "order_id_invalid" => (
            StatusCode::BAD_REQUEST,
            "the order id must be a UUID v7 made within the last 10 minutes",
        ),
        "quantity_invalid" => (StatusCode::BAD_REQUEST, "a quantity is 1 to 9,999"),
        "reason_required" => (StatusCode::BAD_REQUEST, "this needs a reason"),
        "nothing_to_send" => (
            StatusCode::CONFLICT,
            "nothing changed since the last ticket",
        ),
        "order_cancelled" => (StatusCode::CONFLICT, "a cancelled order is never sent"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a reason can't contain control characters",
        ),
        "too_many_modifiers" => (
            StatusCode::BAD_REQUEST,
            "a line carries at most 10 modifiers",
        ),
        "modifier_repeated" => (StatusCode::BAD_REQUEST, "a line carries each modifier once"),
        "modifier_not_found" => (StatusCode::NOT_FOUND, "no such active modifier here"),
        "unit_price_too_high" => (
            StatusCode::CONFLICT,
            "a unit with its modifiers and answers costs at most K1,000,000",
        ),
        "too_many_answers" => (StatusCode::BAD_REQUEST, "a line carries at most 5 answers"),
        "answer_repeated" => (StatusCode::BAD_REQUEST, "a line answers each question once"),
        "option_not_found" => (
            StatusCode::NOT_FOUND,
            "this dish doesn't offer that option; read the menu again",
        ),
        "choice_required" => (
            StatusCode::CONFLICT,
            "this dish asks a question that isn't answered; read the menu again",
        ),
        "dish_off_today" => (StatusCode::CONFLICT, "this dish is off today"),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the product is priced in another currency than the order",
        ),
        "table_not_found" => (StatusCode::NOT_FOUND, "no such table here"),
        "order_not_found" => (StatusCode::NOT_FOUND, "no such order at this till"),
        "line_not_found" => (StatusCode::NOT_FOUND, "no such line on this order"),
        "product_not_found" => (StatusCode::NOT_FOUND, "no such product here"),
        "table_closed" => (StatusCode::CONFLICT, "a closed table takes no order"),
        "table_has_open_order" => (StatusCode::CONFLICT, "this table already has an open order"),
        "order_not_open" => (StatusCode::CONFLICT, "this order is no longer open"),
        "too_many_lines" => (StatusCode::CONFLICT, "an order has at most 200 lines"),
        "product_inactive" => (StatusCode::CONFLICT, "this product is not sold any more"),
        "session_closed" => (StatusCode::CONFLICT, "this till has no open session"),
        "cancel_not_allowed" => (
            StatusCode::FORBIDDEN,
            "only the cashier who opened the order can cancel it",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this order id or Idempotency-Key was used for a different request",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; try again",
        ),
    };
    refuse(headers, status, code, message)
}

pub(crate) fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A command's result as a response, logged by command, order and outcome
/// only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    order_id: Uuid,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    let aggregate_id = order_id.to_string();
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, aggregate_id, outcome = "succeeded", replayed);
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key, aggregate_id, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key, aggregate_id, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key, aggregate_id, refusal = "idempotency_conflict");
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

async fn open(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<OpenBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let opened = db::open_order(
        &pool,
        &cashier,
        request_id(&headers),
        body.order_id,
        body.table_id,
    )
    .await;
    command_response(
        &headers,
        "open_order",
        body.order_id,
        opened,
        StatusCode::CREATED,
    )
}

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Path(order_id)) = path else {
        return refusal(&headers, "order_not_found");
    };
    match db::get_order(&pool, &cashier, order_id).await {
        Ok(Some(order)) => (StatusCode::OK, Json(order)).into_response(),
        Ok(None) => refusal(&headers, "order_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_order"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn add_line(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<AddBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(order_id)) = path else {
        return refusal(&headers, "order_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let added = db::add_order_line_with_choices(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        order_id,
        body.product_id,
        quantity_of(body.quantity),
        &body.modifier_ids,
        &body.option_ids,
    )
    .await;
    command_response(
        &headers,
        "add_order_line",
        order_id,
        added,
        StatusCode::CREATED,
    )
}

async fn change_line(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, i16)>, PathRejection>,
    body: Result<Json<ChangeBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path((order_id, line_no))) = path else {
        return refusal(&headers, "line_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let (command_key, changed) = match (
        body.quantity,
        body.modifier_ids,
        body.option_ids,
        body.reason,
    ) {
        (Some(quantity), None, None, reason) => (
            "set_order_line_quantity",
            db::set_order_line_quantity_with_reason(
                &pool,
                &cashier,
                key,
                request_id(&headers),
                order_id,
                line_no,
                quantity_of(quantity),
                reason.as_deref(),
            )
            .await,
        ),
        (None, Some(modifiers), None, None) => (
            "set_order_line_modifiers",
            db::set_order_line_modifiers(
                &pool,
                &cashier,
                key,
                request_id(&headers),
                order_id,
                line_no,
                &modifiers,
            )
            .await,
        ),
        (None, None, Some(options), None) => (
            "set_order_line_choices",
            db::set_order_line_choices(
                &pool,
                &cashier,
                key,
                request_id(&headers),
                order_id,
                line_no,
                &options,
            )
            .await,
        ),
        _ => return invalid_request(&headers),
    };
    command_response(&headers, command_key, order_id, changed, StatusCode::OK)
}

async fn remove_line(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, i16)>, PathRejection>,
    body: Bytes,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path((order_id, line_no))) = path else {
        return refusal(&headers, "line_not_found");
    };
    // No body, or `{"reason": ...}`.
    let reason = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<RemoveBody>(&body) {
            Ok(body) => Some(body.reason),
            Err(_) => return invalid_request(&headers),
        }
    };
    let removed = db::remove_order_line_with_reason(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        order_id,
        line_no,
        reason.as_deref(),
    )
    .await;
    command_response(
        &headers,
        "remove_order_line",
        order_id,
        removed,
        StatusCode::OK,
    )
}

async fn cancel(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CancelBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(order_id)) = path else {
        return refusal(&headers, "order_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    // At the till with a cashier token, or (V5, 27 Dec 2026) from the
    // workspace with a member's own token holding `till.manage`.
    // Or (slice 2c) from another till, for one that is disconnected, with an
    // Owner's or Manager's PIN.
    let cancelled = match (&caller, &body.approver) {
        (Reader::Terminal(cashier), Some(approver)) => {
            let at_till = approver_at_till(
                &pool,
                &pepper,
                cashier,
                approver,
                &headers,
                "cancel_disconnected_order",
                refusal,
            );
            let at_till = match at_till.await {
                Ok(at_till) => at_till,
                Err(response) => return *response,
            };
            db::cancel_disconnected_order(
                &pool,
                &at_till,
                key,
                request_id(&headers),
                order_id,
                &body.reason,
            )
            .await
        }
        (Reader::Member(_), Some(_)) => return invalid_request(&headers),
        (Reader::Terminal(cashier), None) => {
            db::cancel_order(
                &pool,
                cashier,
                key,
                request_id(&headers),
                order_id,
                &body.reason,
            )
            .await
        }
        (Reader::Member(signed_in), None) => {
            db::cancel_order_as_member(
                &pool,
                signed_in,
                key,
                request_id(&headers),
                order_id,
                &body.reason,
            )
            .await
        }
    };
    command_response(
        &headers,
        "cancel_order",
        order_id,
        cancelled,
        StatusCode::OK,
    )
}

async fn send_ticket(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(order_id)) = path else {
        return refusal(&headers, "order_not_found");
    };
    let sent = db::send_order(&pool, &cashier, key, request_id(&headers), order_id).await;
    command_response(&headers, "send_order", order_id, sent, StatusCode::CREATED)
}

/// A read's answer: the value, `order_not_found` for none, or a refusal.
fn read_response(
    headers: &HeaderMap,
    operation: &'static str,
    result: Result<Option<serde_json::Value>, CommandError>,
) -> Response {
    match result {
        Ok(Some(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(None) => refusal(headers, "order_not_found"),
        Err(CommandError::Refused(code)) => refusal(headers, code),
        Err(CommandError::Database(err)) => error::internal(headers, &err, operation),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(headers)
        }
    }
}

async fn tickets(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Path(order_id)) = path else {
        return refusal(&headers, "order_not_found");
    };
    let listed = db::list_order_tickets(&pool, &cashier, order_id).await;
    read_response(&headers, "list_order_tickets", listed)
}

/// `GET /v1/restaurant/orders`: the till's branch's open orders, oldest
/// first, as summaries, a page at a time.
async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(LIST_LIMIT);
    if !(1..=LIST_LIMIT_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let page = db::list_open_orders(&pool, &cashier, query.cursor, limit)
        .await
        .map(|page| {
            Some(serde_json::json!({ "orders": page.orders, "next_cursor": page.next_cursor }))
        });
    read_response(&headers, "list_open_orders", page)
}

async fn feed(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<FeedQuery>, QueryRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let after = query.after.unwrap_or(0);
    let limit = query.limit.unwrap_or(FEED_LIMIT);
    if after < 0 || !(1..=FEED_LIMIT_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let page = db::kitchen_feed(&pool, &cashier, after, limit)
        .await
        .map(Some);
    read_response(&headers, "kitchen_feed", page)
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_tx::{
        authenticate_cashier,
        testing::{self, SeededUser},
    };
    use scanpay_types::{IdempotencyKey, OrganizationId, Product};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::pos::{self, PosState};

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_restaurant_orders_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    /// The order routes, the table routes (to close a table) and the till
    /// session routes (to close a session).
    async fn router() -> Router {
        let pool = pool().await;
        let pos = PosState::for_tests(pool.clone());
        let api = crate::caller::Api::for_tests(pool);
        crate::app(
            super::routes(api.clone(), pos.pepper.clone())
                .merge(crate::restaurant_menu::routes(api.clone()))
                .merge(crate::restaurant_tables::routes(api))
                .merge(pos::routes(pos)),
        )
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    struct Cafe {
        org: OrganizationId,
        till: Uuid,
        owner: String,
        waiter: String,
        colleague: String,
        soda: Uuid,
        till_session: Uuid,
    }

    /// An organization with a till and an open session, an Owner, two
    /// cashiers at the till, a K15 soda; `product` is its product setting.
    async fn cafe(n: u32, product: Option<Product>) -> Cafe {
        let options = options().await;
        let owner_user = user(n).await;
        let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
        if let Some(product) = product {
            testing::seed_product(&options, org, product).await;
        }
        let till = testing::seed_till(&options, org).await;
        let owner = testing::seed_bound_bearer(&options, &owner_user, org).await;
        let mut at_till = Vec::new();
        for offset in 1..=2 {
            let who = user(n + offset).await;
            testing::seed_member(&options, org, who.user_id, "cashier", "active").await;
            let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
            at_till.push(
                testing::seed_cashier_session(&options, &who, org, device)
                    .await
                    .bearer,
            );
        }
        let colleague = at_till.pop().unwrap();
        let waiter = at_till.pop().unwrap();
        let soda = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1)",
        )
        .bind(soda)
        .bind(org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        let till_session = open_till(&waiter).await;
        Cafe {
            org,
            till,
            owner,
            waiter,
            colleague,
            soda,
            till_session,
        }
    }

    async fn restaurant(n: u32) -> Cafe {
        cafe(n, Some(Product::Restaurant)).await
    }

    async fn open_till(bearer: &str) -> Uuid {
        let pool = pool().await;
        let token = bearer.trim_start_matches("Bearer ").parse().unwrap();
        let cashier = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        let key: IdempotencyKey = Uuid::now_v7().to_string().parse().unwrap();
        let opened = scanpay_retail::db::open_till_session(
            &pool,
            &cashier,
            key,
            "req",
            cashier.till_id(),
            scanpay_retail::domain::till_session::cash_amount(0, "ZMW").unwrap(),
        )
        .await
        .unwrap();
        let scanpay_tx::Outcome::Succeeded(value) = opened.outcome else {
            panic!("{:?}", opened.outcome)
        };
        value["till_session_id"].as_str().unwrap().parse().unwrap()
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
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
            .header("x-request-id", "req-orders")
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
        assert_eq!(body["request_id"], "req-orders", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    /// A table in the default branch, made by the Owner.
    async fn table(router: &Router, cafe: &Cafe, name: &str) -> Uuid {
        let response = send(
            router,
            "POST",
            "/v1/restaurant/tables",
            Some(&cafe.owner),
            Some(&key()),
            Some(json!({ "name": name })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["table_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn open(
        router: &Router,
        bearer: &str,
        order: Uuid,
        table: Option<Uuid>,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/restaurant/orders",
            Some(bearer),
            None,
            Some(json!({ "order_id": order, "table_id": table })),
        )
        .await
    }

    async fn opened(router: &Router, bearer: &str) -> Uuid {
        let order = Uuid::now_v7();
        assert_eq!(
            open(router, bearer, order, None).await.status(),
            StatusCode::CREATED
        );
        order
    }

    async fn add(
        router: &Router,
        bearer: &str,
        order: Uuid,
        product: Uuid,
        quantity: i64,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/lines"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "product_id": product, "quantity": quantity })),
        )
        .await
    }

    async fn cancel(router: &Router, bearer: &str, order: Uuid, reason: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/cancel"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "reason": reason })),
        )
        .await
    }

    #[tokio::test]
    async fn v5_a_cashier_opens_an_order_and_a_retry_returns_it() {
        let router = router().await;
        let cafe = restaurant(600).await;
        let table = table(&router, &cafe, "T1").await;
        let order = Uuid::now_v7();
        let first = open(&router, &cafe.waiter, order, Some(table)).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["order_id"], order.to_string());
        assert_eq!(first["status"], "open");
        assert_eq!(first["call_number"], 1);
        assert_eq!(first["table_id"], table.to_string());
        assert_eq!(first["till_session_id"], cafe.till_session.to_string());
        assert_eq!(first["lines"], json!([]));
        assert_eq!(first["total_minor"], 0);

        let again = open(&router, &cafe.waiter, order, Some(table)).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(again).await,
            first,
            "a retry returns the stored order"
        );

        let other = open(&router, &cafe.waiter, order, None).await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn v5_orders_need_a_cashier_token() {
        let router = router().await;
        let cafe = restaurant(610).await;
        let order = Uuid::now_v7();
        assert_eq!(
            open(&router, "Bearer nope", order, None).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = send(
            &router,
            "POST",
            "/v1/restaurant/orders",
            None,
            None,
            Some(json!({ "order_id": order })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            open(&router, &cafe.owner, order, None).await.status(),
            StatusCode::UNAUTHORIZED,
            "a member's own token is not a cashier token"
        );
    }

    #[tokio::test]
    async fn v5_open_refusals() {
        let router = router().await;
        let cafe = restaurant(620).await;
        let v4 = Uuid::parse_str("3f2b8c1e-5d4a-4b6c-9e7f-1a2b3c4d5e6f").unwrap();
        assert_eq!(
            refusal(
                open(&router, &cafe.waiter, v4, None).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "order_id_invalid"
        );
        assert_eq!(
            refusal(
                open(&router, &cafe.waiter, Uuid::now_v7(), Some(Uuid::now_v7())).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "table_not_found"
        );
        let t1 = table(&router, &cafe, "T1").await;
        opened_at(&router, &cafe, t1).await;
        assert_eq!(
            refusal(
                open(&router, &cafe.colleague, Uuid::now_v7(), Some(t1)).await,
                StatusCode::CONFLICT
            )
            .await,
            "table_has_open_order"
        );
        let malformed = send(
            &router,
            "POST",
            "/v1/restaurant/orders",
            Some(&cafe.waiter),
            None,
            Some(json!({ "order_id": "not-a-uuid" })),
        )
        .await;
        assert_eq!(
            refusal(malformed, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }

    async fn opened_at(router: &Router, cafe: &Cafe, table: Uuid) -> Uuid {
        let order = Uuid::now_v7();
        assert_eq!(
            open(router, &cafe.waiter, order, Some(table))
                .await
                .status(),
            StatusCode::CREATED
        );
        order
    }

    #[tokio::test]
    async fn v5_a_closed_table_takes_no_order_and_a_table_with_one_cannot_close() {
        let router = router().await;
        let cafe = restaurant(630).await;
        let t1 = table(&router, &cafe, "T1").await;
        let order = opened_at(&router, &cafe, t1).await;
        let close = |version: i64| {
            let router = router.clone();
            let owner = cafe.owner.clone();
            async move {
                send(
                    &router,
                    "POST",
                    &format!("/v1/restaurant/tables/{t1}/close"),
                    Some(&owner),
                    Some(&key()),
                    Some(json!({ "version": version })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(close(1).await, StatusCode::CONFLICT).await,
            "table_has_open_order"
        );
        assert_eq!(
            cancel(&router, &cafe.waiter, order, "guests left")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(close(1).await.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                open(&router, &cafe.waiter, Uuid::now_v7(), Some(t1)).await,
                StatusCode::CONFLICT
            )
            .await,
            "table_closed"
        );
    }

    #[tokio::test]
    async fn v5_orders_are_refused_outside_restaurant() {
        let router = router().await;
        for (n, product) in [(640, None), (650, Some(Product::Retail))] {
            let cafe = cafe(n, product).await;
            assert_eq!(
                refusal(
                    open(&router, &cafe.waiter, Uuid::now_v7(), None).await,
                    StatusCode::FORBIDDEN
                )
                .await,
                "product_not_enabled"
            );
        }
    }

    #[tokio::test]
    async fn v5_a_line_is_added_changed_and_removed() {
        let router = router().await;
        let cafe = restaurant(660).await;
        let order = opened(&router, &cafe.waiter).await;
        let lines_uri = format!("/v1/restaurant/orders/{order}/lines");

        let added_key = key();
        let body = json!({ "product_id": cafe.soda, "quantity": 2 });
        let first = send(
            &router,
            "POST",
            &lines_uri,
            Some(&cafe.waiter),
            Some(&added_key),
            Some(body.clone()),
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["lines"][0]["line_no"], 1);
        assert_eq!(first["lines"][0]["unit_price_minor"], 1500);
        assert_eq!(first["total_minor"], 3000);
        let again = send(
            &router,
            "POST",
            &lines_uri,
            Some(&cafe.waiter),
            Some(&added_key),
            Some(body),
        )
        .await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first, "a retry adds no second line");

        let changed = send(
            &router,
            "PATCH",
            &format!("{lines_uri}/1"),
            Some(&cafe.colleague),
            Some(&key()),
            Some(json!({ "quantity": 5 })),
        )
        .await;
        assert_eq!(changed.status(), StatusCode::OK);
        let changed = json_body(changed).await;
        assert_eq!(changed["lines"][0]["quantity"], 5);
        assert_eq!(changed["total_minor"], 7500);

        let removed = send(
            &router,
            "DELETE",
            &format!("{lines_uri}/1"),
            Some(&cafe.waiter),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(removed.status(), StatusCode::OK);
        let removed = json_body(removed).await;
        assert_eq!(removed["lines"], json!([]));
        assert_eq!(removed["total_minor"], 0);

        let gone = send(
            &router,
            "PATCH",
            &format!("{lines_uri}/1"),
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "quantity": 1 })),
        )
        .await;
        assert_eq!(refusal(gone, StatusCode::NOT_FOUND).await, "line_not_found");
    }

    #[tokio::test]
    async fn v5_line_refusals() {
        let router = router().await;
        let cafe = restaurant(670).await;
        let order = opened(&router, &cafe.waiter).await;
        for quantity in [0, 10_000] {
            assert_eq!(
                refusal(
                    add(&router, &cafe.waiter, order, cafe.soda, quantity).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "quantity_invalid"
            );
        }
        assert_eq!(
            refusal(
                add(&router, &cafe.waiter, order, Uuid::now_v7(), 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "product_not_found"
        );
        assert_eq!(
            refusal(
                add(&router, &cafe.waiter, Uuid::now_v7(), cafe.soda, 1).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );
        let no_key = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/lines"),
            Some(&cafe.waiter),
            None,
            Some(json!({ "product_id": cafe.soda, "quantity": 1 })),
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let extra = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/lines"),
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "product_id": cafe.soda, "quantity": 1, "price": 1 })),
        )
        .await;
        assert_eq!(
            refusal(extra, StatusCode::BAD_REQUEST).await,
            "invalid_request",
            "a client never sends a price"
        );
        cancel(&router, &cafe.waiter, order, "mistake").await;
        assert_eq!(
            refusal(
                add(&router, &cafe.waiter, order, cafe.soda, 1).await,
                StatusCode::CONFLICT
            )
            .await,
            "order_not_open"
        );
    }

    #[tokio::test]
    async fn v5_an_order_is_cancelled_by_its_opener_with_a_reason() {
        let router = router().await;
        let cafe = restaurant(680).await;
        let order = opened(&router, &cafe.waiter).await;
        assert_eq!(
            refusal(
                cancel(&router, &cafe.waiter, order, "  ").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        assert_eq!(
            refusal(
                cancel(&router, &cafe.colleague, order, "not mine").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "cancel_not_allowed"
        );
        let cancelled = cancel(&router, &cafe.waiter, order, " changed their mind ").await;
        assert_eq!(cancelled.status(), StatusCode::OK);
        let cancelled = json_body(cancelled).await;
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["cancel_reason"], "changed their mind");
        assert_eq!(
            refusal(
                cancel(&router, &cafe.waiter, order, "again").await,
                StatusCode::CONFLICT
            )
            .await,
            "order_not_open"
        );
    }

    #[tokio::test]
    async fn v5_an_order_is_read_at_its_till_only() {
        let router = router().await;
        let cafe = restaurant(690).await;
        let theirs = restaurant(700).await;
        let order = opened(&router, &cafe.waiter).await;
        add(&router, &cafe.waiter, order, cafe.soda, 2).await;
        let uri = format!("/v1/restaurant/orders/{order}");
        let read = send(&router, "GET", &uri, Some(&cafe.colleague), None, None).await;
        assert_eq!(read.status(), StatusCode::OK);
        let read = json_body(read).await;
        assert_eq!(read["order_id"], order.to_string());
        assert_eq!(read["total_minor"], 3000);
        assert_eq!(
            refusal(
                send(&router, "GET", &uri, Some(&theirs.waiter), None, None).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );
        assert_eq!(
            send(&router, "GET", &uri, None, None, None).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let _ = (cafe.org, cafe.till);
    }

    #[tokio::test]
    async fn v5_a_till_session_with_an_open_order_cannot_close() {
        let router = router().await;
        let cafe = restaurant(710).await;
        let order = opened(&router, &cafe.waiter).await;
        let close = || {
            let router = router.clone();
            let waiter = cafe.waiter.clone();
            let session = cafe.till_session;
            async move {
                send(
                    &router,
                    "POST",
                    &format!("/v1/till-sessions/{session}/close"),
                    Some(&waiter),
                    Some(&key()),
                    Some(json!({ "currency": "ZMW", "counted_cash_minor": 0 })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(close().await, StatusCode::CONFLICT).await,
            "open_orders_remain"
        );
        cancel(&router, &cafe.waiter, order, "none today").await;
        assert_eq!(close().await.status(), StatusCode::OK);
    }

    /// A modifier on `cafe`'s list, straight into the table (its commands
    /// are another module's).
    async fn modifier(cafe: &Cafe, name: &str, change: i64) -> Uuid {
        let id = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.restaurant_modifiers (id, organization_id, name, \
               price_change_minor, currency, status, created_by_user_id, created_at, version) \
             VALUES ($1, $2, $3, $4, 'ZMW', 'active', $1, clock_timestamp(), 1)",
        )
        .bind(id)
        .bind(cafe.org.as_uuid())
        .bind(name)
        .bind(change)
        .execute(&mut conn)
        .await
        .unwrap();
        id
    }

    #[tokio::test]
    async fn v5_a_line_carries_modifiers_and_a_change_replaces_them() {
        let router = router().await;
        let cafe = restaurant(720).await;
        let ice = modifier(&cafe, "Extra ice", 0).await;
        let lemon = modifier(&cafe, "Lemon", 200).await;
        let order = opened(&router, &cafe.waiter).await;
        let lines_uri = format!("/v1/restaurant/orders/{order}/lines");
        let added = send(
            &router,
            "POST",
            &lines_uri,
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "product_id": cafe.soda, "quantity": 2, "modifier_ids": [lemon, ice] })),
        )
        .await;
        assert_eq!(added.status(), StatusCode::CREATED);
        let added = json_body(added).await;
        let line = &added["lines"][0];
        assert_eq!(line["base_price_minor"], 1_500);
        assert_eq!(line["unit_price_minor"], 1_700);
        assert_eq!(line["modifiers"][0]["name"], "Lemon");
        assert_eq!(line["modifiers"][1]["name"], "Extra ice");
        assert_eq!(added["total_minor"], 3_400);

        let changed = send(
            &router,
            "PATCH",
            &format!("{lines_uri}/1"),
            Some(&cafe.colleague),
            Some(&key()),
            Some(json!({ "modifier_ids": [ice] })),
        )
        .await;
        assert_eq!(changed.status(), StatusCode::OK);
        let changed = json_body(changed).await;
        assert_eq!(changed["lines"][0]["unit_price_minor"], 1_500);
        assert_eq!(changed["lines"][0]["quantity"], 2);
        let more = send(
            &router,
            "PATCH",
            &format!("{lines_uri}/1"),
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "quantity": 3 })),
        )
        .await;
        let more = json_body(more).await;
        assert_eq!(
            more["lines"][0]["modifiers"][0]["name"], "Extra ice",
            "a quantity change keeps them"
        );
    }

    #[tokio::test]
    async fn v5_modifier_refusals_on_a_line() {
        let router = router().await;
        let cafe = restaurant(730).await;
        let lemon = modifier(&cafe, "Lemon", 200).await;
        let order = opened(&router, &cafe.waiter).await;
        let lines_uri = format!("/v1/restaurant/orders/{order}/lines");
        let add_with = |ids: Value| {
            let router = router.clone();
            let waiter = cafe.waiter.clone();
            let uri = lines_uri.clone();
            let soda = cafe.soda;
            async move {
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&waiter),
                    Some(&key()),
                    Some(json!({ "product_id": soda, "quantity": 1, "modifier_ids": ids })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(
                add_with(json!([lemon, lemon])).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "modifier_repeated"
        );
        let eleven: Vec<Uuid> = (0..11).map(|_| Uuid::now_v7()).collect();
        assert_eq!(
            refusal(add_with(json!(eleven)).await, StatusCode::BAD_REQUEST).await,
            "too_many_modifiers"
        );
        assert_eq!(
            refusal(
                add_with(json!([Uuid::now_v7()])).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "modifier_not_found"
        );

        // A dear product with a modifier goes over K1,000,000 a unit.
        let dear = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($1, $2, 'Wagyu', true, 99999900, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1)",
        )
        .bind(dear)
        .bind(cafe.org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        let too_dear = send(
            &router,
            "POST",
            &lines_uri,
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "product_id": dear, "quantity": 1, "modifier_ids": [lemon] })),
        )
        .await;
        assert_eq!(
            refusal(too_dear, StatusCode::CONFLICT).await,
            "unit_price_too_high"
        );

        assert_eq!(add_with(json!([])).await.status(), StatusCode::CREATED);
        for body in [json!({}), json!({ "quantity": 2, "modifier_ids": [lemon] })] {
            let change = send(
                &router,
                "PATCH",
                &format!("{lines_uri}/1"),
                Some(&cafe.waiter),
                Some(&key()),
                Some(body.clone()),
            )
            .await;
            assert_eq!(
                refusal(change, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{body}"
            );
        }
    }

    /// A Manager at `cafe`'s till: their cashier token.
    async fn manager_at_till(cafe: &Cafe, n: u32) -> String {
        let options = options().await;
        let who = user(n).await;
        testing::seed_member(&options, cafe.org, who.user_id, "manager", "active").await;
        let device =
            testing::seed_device(&options, cafe.org, cafe.till, Uuid::now_v7().as_bytes()).await;
        testing::seed_cashier_session(&options, &who, cafe.org, device)
            .await
            .bearer
    }

    async fn send_ticket(router: &Router, bearer: &str, order: Uuid, key: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/tickets"),
            Some(bearer),
            Some(key),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn v5_an_order_is_sent_to_the_kitchen_and_its_tickets_read() {
        let router = router().await;
        let cafe = restaurant(740).await;
        let order = opened(&router, &cafe.waiter).await;
        assert_eq!(
            add(&router, &cafe.waiter, order, cafe.soda, 2)
                .await
                .status(),
            StatusCode::CREATED
        );
        let same = key();
        let first = send_ticket(&router, &cafe.waiter, order, &same).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["ticket_no"], 1);
        assert_eq!(first["feed_no"], 1);
        assert_eq!(first["lines"][0]["change"], "new");
        assert_eq!(first["lines"][0]["quantity"], 2);
        let again = send_ticket(&router, &cafe.waiter, order, &same).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        let other = opened(&router, &cafe.waiter).await;
        assert_eq!(
            refusal(
                send_ticket(&router, &cafe.waiter, other, &same).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                send_ticket(&router, &cafe.waiter, order, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "nothing_to_send"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/restaurant/orders/{order}/tickets"),
                    Some(&cafe.waiter),
                    None,
                    None
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );

        let listed = send(
            &router,
            "GET",
            &format!("/v1/restaurant/orders/{order}/tickets"),
            Some(&cafe.colleague),
            None,
            None,
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        assert_eq!(json_body(listed).await["tickets"], json!([first]));
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &format!("/v1/restaurant/orders/{}/tickets", Uuid::now_v7()),
                    Some(&cafe.waiter),
                    None,
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );

        let feed = send(
            &router,
            "GET",
            "/v1/restaurant/tickets",
            Some(&cafe.colleague),
            None,
            None,
        )
        .await;
        assert_eq!(feed.status(), StatusCode::OK);
        assert_eq!(json_body(feed).await["tickets"], json!([first]));
        let after = send(
            &router,
            "GET",
            "/v1/restaurant/tickets?after=1&limit=10",
            Some(&cafe.colleague),
            None,
            None,
        )
        .await;
        assert_eq!(after.status(), StatusCode::OK);
        assert_eq!(json_body(after).await["tickets"], json!([]));
        for bad in ["?limit=0", "?limit=201", "?after=-1", "?since=1"] {
            assert_eq!(
                refusal(
                    send(
                        &router,
                        "GET",
                        &format!("/v1/restaurant/tickets{bad}"),
                        Some(&cafe.colleague),
                        None,
                        None
                    )
                    .await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn v5_cutting_a_line_the_kitchen_has_needs_a_manager_and_a_reason() {
        let router = router().await;
        let cafe = restaurant(750).await;
        let manager = manager_at_till(&cafe, 753).await;
        let order = opened(&router, &cafe.waiter).await;
        add(&router, &cafe.waiter, order, cafe.soda, 2).await;
        add(&router, &cafe.waiter, order, cafe.soda, 1).await;
        assert_eq!(
            send_ticket(&router, &cafe.waiter, order, &key())
                .await
                .status(),
            StatusCode::CREATED
        );
        let line = |n: u8| format!("/v1/restaurant/orders/{order}/lines/{n}");

        assert_eq!(
            refusal(
                send(
                    &router,
                    "PATCH",
                    &line(1),
                    Some(&cafe.waiter),
                    Some(&key()),
                    Some(json!({ "quantity": 1, "reason": "one back" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "PATCH",
                    &line(1),
                    Some(&manager),
                    Some(&key()),
                    Some(json!({ "quantity": 1 }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        let cut = send(
            &router,
            "PATCH",
            &line(1),
            Some(&manager),
            Some(&key()),
            Some(json!({ "quantity": 1, "reason": "one back" })),
        )
        .await;
        assert_eq!(cut.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                send(
                    &router,
                    "DELETE",
                    &line(2),
                    Some(&cafe.waiter),
                    Some(&key()),
                    Some(json!({ "reason": "spilled" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "DELETE",
                    &line(2),
                    Some(&manager),
                    Some(&key()),
                    None
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        let removed = send(
            &router,
            "DELETE",
            &line(2),
            Some(&manager),
            Some(&key()),
            Some(json!({ "reason": "spilled" })),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::OK);
        for (method, body) in [
            ("PATCH", json!({ "modifier_ids": [], "reason": "x" })),
            ("PATCH", json!({ "reason": "x" })),
            ("DELETE", json!({ "why": "x" })),
            ("DELETE", json!({ "reason": "  " })),
        ] {
            let response = send(
                &router,
                method,
                &line(1),
                Some(&manager),
                Some(&key()),
                Some(body.clone()),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{method} {body}"
            );
        }

        let ticket = json_body(send_ticket(&router, &cafe.waiter, order, &key()).await).await;
        assert_eq!(ticket["lines"][0]["change"], "changed");
        assert_eq!(ticket["lines"][0]["previous_quantity"], 2);
        assert_eq!(ticket["lines"][0]["reason"], "one back");
        assert_eq!(ticket["lines"][1]["change"], "removed");
        assert_eq!(ticket["lines"][1]["reason"], "spilled");
    }

    #[tokio::test]
    async fn v5_tickets_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = cafe(760, Some(Product::Retail)).await;
        assert_eq!(
            refusal(
                send_ticket(&router, &shop.waiter, Uuid::now_v7(), &key()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    "/v1/restaurant/tickets",
                    Some(&shop.waiter),
                    None,
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &format!("/v1/restaurant/orders/{}/tickets", Uuid::now_v7()),
                    Some(&shop.waiter),
                    None,
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }

    async fn list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/restaurant/orders{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn v5_a_till_lists_its_branchs_open_orders_a_page_at_a_time() {
        let router = router().await;
        let cafe = restaurant(800).await;
        let theirs = restaurant(810).await;
        let first = opened(&router, &cafe.waiter).await;
        add(&router, &cafe.waiter, first, cafe.soda, 2).await;
        let second = opened(&router, &cafe.colleague).await;
        let cancelled = opened(&router, &cafe.waiter).await;
        cancel(&router, &cafe.waiter, cancelled, "mistake").await;

        let all = list(&router, Some(&cafe.colleague), "").await;
        assert_eq!(all.status(), StatusCode::OK);
        let all = json_body(all).await;
        let orders = all["orders"].as_array().unwrap();
        assert_eq!(orders.len(), 2);
        assert_eq!(orders[0]["order_id"], first.to_string());
        assert_eq!(orders[0]["line_count"], 1);
        assert_eq!(orders[0]["total_minor"], 3000);
        assert_eq!(orders[0]["till_session_id"], cafe.till_session.to_string());
        assert_eq!(orders[1]["order_id"], second.to_string());
        assert_eq!(all["next_cursor"], Value::Null);

        let page = json_body(list(&router, Some(&cafe.waiter), "?limit=1").await).await;
        assert_eq!(page["orders"].as_array().unwrap().len(), 1);
        assert_eq!(page["next_cursor"], first.to_string());
        let rest = json_body(
            list(
                &router,
                Some(&cafe.waiter),
                &format!("?limit=1&cursor={first}"),
            )
            .await,
        )
        .await;
        assert_eq!(rest["orders"][0]["order_id"], second.to_string());
        assert_eq!(rest["next_cursor"], Value::Null);

        let other = json_body(list(&router, Some(&theirs.waiter), "").await).await;
        assert_eq!(other["orders"], json!([]));
        assert_eq!(
            list(&router, None, "").await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            list(&router, Some(&cafe.owner), "").await.status(),
            StatusCode::UNAUTHORIZED
        );
        let _ = (cafe.org, cafe.till);
    }

    #[tokio::test]
    async fn v5_open_order_list_refusals() {
        let router = router().await;
        let ours = restaurant(820).await;
        for query in ["?limit=0", "?limit=101", "?cursor=nope", "?status=open"] {
            assert_eq!(
                refusal(
                    list(&router, Some(&ours.waiter), query).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{query}"
            );
        }
        let shop = cafe(830, Some(Product::Retail)).await;
        assert_eq!(
            refusal(
                list(&router, Some(&shop.waiter), "").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }

    /// A member's own token for a new member of `cafe` with `role`.
    async fn member_bearer(cafe: &Cafe, n: u32, role: &str) -> String {
        let options = options().await;
        let who = user(n).await;
        testing::seed_member(&options, cafe.org, who.user_id, role, "active").await;
        testing::seed_bound_bearer(&options, &who, cafe.org).await
    }

    #[tokio::test]
    async fn v5_an_owner_cancels_an_order_from_the_workspace_and_the_kitchen_is_told() {
        let router = router().await;
        let cafe = restaurant(840).await;
        let order = opened(&router, &cafe.waiter).await;
        add(&router, &cafe.waiter, order, cafe.soda, 2).await;
        assert_eq!(
            send_ticket(&router, &cafe.waiter, order, &key())
                .await
                .status(),
            StatusCode::CREATED
        );
        let retry = key();
        let uri = format!("/v1/restaurant/orders/{order}/cancel");
        let body = json!({ "reason": "stuck" });
        let cancelled = send(
            &router,
            "POST",
            &uri,
            Some(&cafe.owner),
            Some(&retry),
            Some(body.clone()),
        )
        .await;
        assert_eq!(cancelled.status(), StatusCode::OK);
        let cancelled = json_body(cancelled).await;
        assert_eq!(cancelled["status"], "cancelled");
        let again = send(
            &router,
            "POST",
            &uri,
            Some(&cafe.owner),
            Some(&retry),
            Some(body),
        )
        .await;
        assert_eq!(json_body(again).await, cancelled);
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&cafe.owner),
                    Some(&retry),
                    Some(json!({ "reason": "other" }))
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        let tickets = send(
            &router,
            "GET",
            &format!("/v1/restaurant/orders/{order}/tickets"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        let tickets = json_body(tickets).await;
        let last = &tickets["tickets"][1];
        assert_eq!(last["kind"], "cancel");
        assert_eq!(last["cancel_reason"], "stuck");
        assert_eq!(last["lines"][0]["change"], "removed");
        assert_eq!(last["lines"][0]["previous_quantity"], 2);
        let _ = cafe.till_session;
    }

    #[tokio::test]
    async fn v5_member_cancel_refusals() {
        let router = router().await;
        let ours = restaurant(850).await;
        let theirs = restaurant(860).await;
        let order = opened(&router, &ours.waiter).await;
        let cashier_member = member_bearer(&ours, 857, "cashier").await;
        assert_eq!(
            refusal(
                cancel(&router, &cashier_member, order, "mine now").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                cancel(&router, &theirs.owner, order, "not ours").await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );
        assert_eq!(
            refusal(
                cancel(&router, &ours.owner, order, " ").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        let shop = cafe(870, Some(Product::Retail)).await;
        assert_eq!(
            refusal(
                cancel(&router, &shop.owner, Uuid::now_v7(), "no").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        let manager = member_bearer(&ours, 858, "manager").await;
        assert_eq!(
            cancel(&router, &manager, order, "duplicate").await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn v33_a_line_answers_its_dishs_questions_or_is_refused() {
        let router = router().await;
        let cafe = restaurant(900).await;
        let soda = cafe.soda;
        let menu = async |method: &str, path: String, body: Value| {
            let uri = format!("/v1/restaurant/{path}");
            let done = send(
                &router,
                method,
                &uri,
                Some(&cafe.owner),
                Some(&key()),
                Some(body),
            )
            .await;
            assert!(done.status().is_success(), "{path}: {}", done.status());
            json_body(done).await
        };
        let ice = menu(
            "POST",
            "choices".into(),
            json!({ "name": "Ice?", "options": [
                { "name": "Yes", "price_change_minor": 0 },
                { "name": "Crushed", "price_change_minor": 200 } ] }),
        )
        .await;
        let (yes, crushed) = (
            ice["options"][0]["option_id"].clone(),
            ice["options"][1]["option_id"].clone(),
        );
        menu(
            "PUT",
            format!("menu/dishes/{soda}"),
            json!({ "version": 0, "group_id": null, "station": "bar",
                    "choice_ids": [ice["choice_id"]] }),
        )
        .await;
        let order = opened(&router, &cafe.waiter).await;
        let lines = format!("/v1/restaurant/orders/{order}/lines");
        let line = async |options: Value| {
            let body = json!({ "product_id": soda, "quantity": 2, "option_ids": options });
            send(
                &router,
                "POST",
                &lines,
                Some(&cafe.waiter),
                Some(&key()),
                Some(body),
            )
            .await
        };
        for (options, status, code) in [
            (json!([]), StatusCode::CONFLICT, "choice_required"),
            (
                json!([yes, crushed]),
                StatusCode::BAD_REQUEST,
                "answer_repeated",
            ),
            (json!([key()]), StatusCode::NOT_FOUND, "option_not_found"),
            (
                (0..6).map(|_| key()).collect(),
                StatusCode::BAD_REQUEST,
                "too_many_answers",
            ),
        ] {
            assert_eq!(refusal(line(options).await, status).await, code);
        }
        let added = line(json!([crushed])).await;
        assert_eq!(added.status(), StatusCode::CREATED);
        let added = json_body(added).await;
        assert_eq!(added["lines"][0]["choices"][0]["option_name"], "Crushed");
        assert_eq!(added["total_minor"], 3_400);

        let change = async |key: &str, body: Value| {
            let uri = format!("{lines}/1");
            send(
                &router,
                "PATCH",
                &uri,
                Some(&cafe.waiter),
                Some(key),
                Some(body),
            )
            .await
        };
        let same = key();
        let first = json_body(change(&same, json!({ "option_ids": [yes] })).await).await;
        assert_eq!(first["total_minor"], 3_000);
        let again = change(&same, json!({ "option_ids": [yes] })).await;
        assert_eq!(json_body(again).await, first);
        assert_eq!(
            refusal(
                change(&same, json!({ "option_ids": [crushed] })).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        for body in [
            json!({ "option_ids": [yes], "quantity": 1 }),
            json!({ "option_ids": [yes], "modifier_ids": [] }),
            json!({ "option_ids": [yes], "reason": "x" }),
        ] {
            assert_eq!(
                refusal(change(&key(), body).await, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }

        let ticket = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/tickets"),
            Some(&cafe.waiter),
            Some(&key()),
            None,
        )
        .await;
        let ticket = json_body(ticket).await;
        assert_eq!(ticket["lines"][0]["station"], "bar");
        assert_eq!(ticket["lines"][0]["choices"][0]["option_name"], "Yes");

        menu("POST", format!("menu/dishes/{soda}/off-today"), json!({})).await;
        assert_eq!(
            refusal(line(json!([yes])).await, StatusCode::CONFLICT).await,
            "dish_off_today"
        );
    }
}
