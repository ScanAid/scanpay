//! `/v1/restaurant/orders/{id}/bill` and `/v1/restaurant/bills`: Restaurant
//! bills at a till (04 §8.4; V5, decided by Mwapsam 26 Dec 2026).
//!
//! Any cashier at an order's till produces its bill, which freezes the
//! order's lines, or bills it as a split of 2 to 20 parts, each its own
//! bill; only the till session's opener takes its tenders, with a
//! sale tender's body and rules; the bill's producer, or anyone at the till
//! holding `till.manage`, voids it before any tender. An organization that
//! doesn't run Restaurant is refused `product_not_enabled` (POS-26).
//! Any till lists its branch's unpaid bills, order by order.
//! A paid bill's receipt is read by its number (`/v1/restaurant/receipts`)
//! and reprinted at a till, by the same rule as a sale's receipt (POS-08,
//! POS-09; decided by Mwapsam 27 Dec 2026); receipt numbers are never logged. The
//! handler authenticates, then parses, then calls retail. Nothing here logs
//! an amount, a reference or a reason.

use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, SaleReader},
    domain::restaurant_bill::BillSplit,
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    restaurant_orders::{LIST_LIMIT, LIST_LIMIT_MAX, ListQuery},
    sales::{TenderBody, tender_intent_with},
};

/// Longer than any receipt number; refused unread.
const NUMBER_MAX: usize = 40;

/// A tender's figures or a reason; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

/// Whether tenders other than one whole cash tender are accepted
/// (`POS_RECORDED_TENDERS`).
#[derive(Debug, Clone, Copy)]
struct RecordedTenders(bool);

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api, recorded_tenders: bool) -> Router {
    Router::new()
        .route("/v1/restaurant/orders/{id}/bill", post(produce))
        .route("/v1/restaurant/orders/{id}/split-bill", post(split))
        .route("/v1/restaurant/bills", get(list))
        .route("/v1/restaurant/bills/{id}", get(read))
        .route("/v1/restaurant/bills/{id}/tenders", post(tender))
        .route("/v1/restaurant/bills/{id}/void", post(void))
        .route("/v1/restaurant/receipts/{number}", get(receipt))
        .route("/v1/restaurant/receipts/{number}/reprints", post(reprint))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(RecordedTenders(recorded_tenders)))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBody {
    reason: String,
}

/// Exactly one of the two; anything else is `invalid_request`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SplitBody {
    equal_parts: Option<u32>,
    line_parts: Option<Vec<Vec<i16>>>,
}

impl SplitBody {
    fn split(self) -> Option<BillSplit> {
        match (self.equal_parts, self.line_parts) {
            (Some(parts), None) => usize::try_from(parts).ok().map(BillSplit::Equal),
            (None, Some(parts)) => Some(BillSplit::Lines(parts)),
            _ => None,
        }
    }
}

fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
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
        "receipt_not_found" => (StatusCode::NOT_FOUND, "no such receipt here"),
        "void_not_allowed" => (
            StatusCode::FORBIDDEN,
            "only the cashier who produced the bill, or a manager at this till, can void it",
        ),
        "amount_out_of_range" => (StatusCode::BAD_REQUEST, "an amount is over K10,000,000"),
        "amount_negative" => (StatusCode::BAD_REQUEST, "an amount is never negative"),
        "unsupported_currency" => (StatusCode::BAD_REQUEST, "only ZMW is accepted"),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the amounts are in another currency than the bill",
        ),
        "tender_amount_invalid" => (
            StatusCode::BAD_REQUEST,
            "a tender's amount is more than zero",
        ),
        "method_invalid" => (
            StatusCode::BAD_REQUEST,
            "the method is mobile_money, card, bank_transfer or other",
        ),
        "reference_invalid" => (
            StatusCode::BAD_REQUEST,
            "a reference is 1 to 64 characters of plain text",
        ),
        "split_parts_invalid" => (StatusCode::BAD_REQUEST, "a split has 2 to 20 parts"),
        "split_too_small" => (
            StatusCode::CONFLICT,
            "the total is too small for that many parts of at least 1 ngwee",
        ),
        "split_lines_mismatch" => (
            StatusCode::CONFLICT,
            "each live line of the order goes whole in exactly one part, and no part is empty",
        ),
        "reason_required" => (StatusCode::BAD_REQUEST, "a void needs a reason"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a void reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a void reason can't contain control characters",
        ),
        "order_not_found" => (StatusCode::NOT_FOUND, "no such order at this till"),
        "bill_not_found" => (StatusCode::NOT_FOUND, "no such bill at this till"),
        "order_not_open" => (StatusCode::CONFLICT, "this order is no longer open"),
        "order_empty" => (StatusCode::CONFLICT, "this order has no line to bill"),
        "session_closed" => (StatusCode::CONFLICT, "this till has no open session"),
        "bill_not_open" => (StatusCode::CONFLICT, "this bill is paid or voided"),
        "bill_has_tender" => (
            StatusCode::CONFLICT,
            "a tender is on this bill, so it can't be voided",
        ),
        "total_mismatch" => (
            StatusCode::CONFLICT,
            "the total differs from the bill's; read the bill again",
        ),
        "change_mismatch" => (StatusCode::CONFLICT, "the change differs from the server's"),
        "too_many_tenders" => (StatusCode::CONFLICT, "a bill takes at most 10 tenders"),
        "underpaid" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "less cash than this tender's amount",
        ),
        "amount_exceeds_remaining" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "more than what is left to pay",
        ),
        "tender_kind_disabled" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "only one cash tender for the whole bill is accepted here",
        ),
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

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A command's result as a response, logged by command, aggregate and
/// outcome only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    aggregate: Uuid,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    let aggregate_id = aggregate.to_string();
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

async fn produce(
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
    let produced = db::produce_bill(&pool, &cashier, key, request_id(&headers), order_id).await;
    command_response(
        &headers,
        "produce_bill",
        order_id,
        produced,
        StatusCode::CREATED,
    )
}

async fn split(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<SplitBody>, JsonRejection>,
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
    let Some(how) = body.ok().and_then(|Json(body)| body.split()) else {
        return invalid_request(&headers);
    };
    let produced =
        db::produce_split_bill(&pool, &cashier, key, request_id(&headers), order_id, how).await;
    command_response(
        &headers,
        "produce_split_bill",
        order_id,
        produced,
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
    let Ok(Path(bill_id)) = path else {
        return refusal(&headers, "bill_not_found");
    };
    match db::get_bill(&pool, &cashier, bill_id).await {
        Ok(Some(bill)) => (StatusCode::OK, Json(bill)).into_response(),
        Ok(None) => refusal(&headers, "bill_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_bill"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// `GET /v1/restaurant/bills`: the till's branch's billed, unpaid orders with
/// the parts of their bills, oldest first, a page at a time.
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
    match db::list_unpaid_bills(&pool, &cashier, query.cursor, limit).await {
        Ok(page) => {
            let body =
                serde_json::json!({ "orders": page.orders, "next_cursor": page.next_cursor });
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_unpaid_bills"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn tender(
    State(Api { pool, limits }): State<Api>,
    Extension(RecordedTenders(recorded_tenders)): Extension<RecordedTenders>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<TenderBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(bill_id)) = path else {
        return refusal(&headers, "bill_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let intent = match tender_intent_with(&headers, &body, refusal) {
        Ok(intent) => intent,
        Err(response) => return response,
    };
    let tendered = db::tender_bill(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        bill_id,
        intent,
        recorded_tenders,
    )
    .await;
    command_response(&headers, "tender_bill", bill_id, tendered, StatusCode::OK)
}

async fn void(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<VoidBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(bill_id)) = path else {
        return refusal(&headers, "bill_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let voided = db::void_bill(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        bill_id,
        &body.reason,
    )
    .await;
    command_response(&headers, "void_bill", bill_id, voided, StatusCode::OK)
}

async fn receipt(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    if number.len() > NUMBER_MAX {
        return refusal(&headers, "receipt_not_found");
    }
    let found = match &reader {
        Reader::Member(signed_in) => {
            db::read_bill_receipt(&pool, SaleReader::Member(signed_in), &number).await
        }
        Reader::Terminal(cashier) => {
            db::read_bill_receipt(&pool, SaleReader::Terminal(cashier), &number).await
        }
    };
    match found {
        Ok(Some(receipt)) => (StatusCode::OK, Json(receipt)).into_response(),
        Ok(None) => refusal(&headers, "receipt_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_bill_receipt"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn reprint(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    const COMMAND_KEY: &str = "reprint_bill_receipt";
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    if number.len() > NUMBER_MAX {
        return refusal(&headers, "receipt_not_found");
    }
    let result =
        db::reprint_bill_receipt(&pool, &cashier, key, request_id(&headers), &number).await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key = COMMAND_KEY, outcome = "succeeded", replayed);
            (StatusCode::CREATED, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = COMMAND_KEY, refusal = code.as_str());
            refusal(&headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key = COMMAND_KEY, refusal = code);
            refusal(&headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key = COMMAND_KEY, refusal = "idempotency_conflict");
            refusal(&headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, COMMAND_KEY),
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
    use scanpay_tx::{
        authenticate_cashier,
        testing::{self, SeededUser},
    };
    use scanpay_types::{IdempotencyKey, Product};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::pos::{self, PosState};

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_restaurant_bills_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    /// The bill routes, the order routes and the till session routes, with
    /// recorded and split tenders on or off.
    async fn router_with(recorded_tenders: bool) -> Router {
        let pool = pool().await;
        let pos = PosState::for_tests(pool.clone());
        let api = crate::caller::Api::for_tests(pool);
        crate::app(
            super::routes(api.clone(), recorded_tenders)
                .merge(crate::restaurant_orders::routes(api))
                .merge(pos::routes(pos)),
        )
    }

    async fn router() -> Router {
        router_with(false).await
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    struct Cafe {
        owner: String,
        /// Opened the till session, so takes tenders.
        host: String,
        /// Another cashier at the till: takes orders and produces bills.
        waiter: String,
        soda: Uuid,
        till_session: Uuid,
    }

    /// An organization with a till and an open session, an Owner, two
    /// cashiers at the till and a K15 soda; `product` is its product setting.
    async fn cafe(n: u32, product: Product) -> Cafe {
        let options = options().await;
        let owner_user = user(n).await;
        let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
        testing::seed_product(&options, org, product).await;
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
        let waiter = at_till.pop().unwrap();
        let host = at_till.pop().unwrap();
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
        let till_session = open_till(&host).await;
        Cafe {
            owner,
            host,
            waiter,
            soda,
            till_session,
        }
    }

    async fn restaurant(n: u32) -> Cafe {
        cafe(n, Product::Restaurant).await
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
            .header("x-request-id", "req-bills")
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
        assert_eq!(body["request_id"], "req-bills", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    /// An open takeaway order with `sodas` sodas, by the waiter.
    async fn ordered(router: &Router, cafe: &Cafe, sodas: i64) -> Uuid {
        let order = Uuid::now_v7();
        let opened = send(
            router,
            "POST",
            "/v1/restaurant/orders",
            Some(&cafe.waiter),
            None,
            Some(json!({ "order_id": order })),
        )
        .await;
        assert_eq!(opened.status(), StatusCode::CREATED);
        if sodas > 0 {
            let added = send(
                router,
                "POST",
                &format!("/v1/restaurant/orders/{order}/lines"),
                Some(&cafe.waiter),
                Some(&key()),
                Some(json!({ "product_id": cafe.soda, "quantity": sodas })),
            )
            .await;
            assert_eq!(added.status(), StatusCode::CREATED);
        }
        order
    }

    async fn produce(router: &Router, bearer: &str, order: Uuid, key: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/bill"),
            Some(bearer),
            Some(key),
            None,
        )
        .await
    }

    /// The bill of a new order of `sodas` sodas, produced by the waiter.
    async fn billed(router: &Router, cafe: &Cafe, sodas: i64) -> Uuid {
        let order = ordered(router, cafe, sodas).await;
        let response = produce(router, &cafe.waiter, order, &key()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["bill_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn tender(router: &Router, bearer: &str, bill: Uuid, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/tenders"),
            Some(bearer),
            Some(&key()),
            Some(body),
        )
        .await
    }

    fn cash(payable: i64, received: i64, change: i64) -> Value {
        json!({
            "currency": "ZMW",
            "payable_minor": payable,
            "cash_received_minor": received,
            "change_minor": change,
        })
    }

    async fn void(router: &Router, bearer: &str, bill: Uuid, reason: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/void"),
            Some(bearer),
            Some(&key()),
            Some(json!({ "reason": reason })),
        )
        .await
    }

    #[tokio::test]
    async fn v5_a_bill_is_produced_and_one_cash_tender_pays_it() {
        let router = router().await;
        let cafe = restaurant(600).await;
        let order = ordered(&router, &cafe, 2).await;
        let same = key();
        let first = produce(&router, &cafe.waiter, order, &same).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["status"], "open");
        assert_eq!(first["total_minor"], 3_000);
        let again = produce(&router, &cafe.waiter, order, &same).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(again).await,
            first,
            "a retry returns the same bill"
        );
        let bill = first["bill_id"].as_str().unwrap();

        let read = send(
            &router,
            "GET",
            &format!("/v1/restaurant/bills/{bill}"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);

        let paid = tender(
            &router,
            &cafe.host,
            bill.parse().unwrap(),
            cash(3_000, 5_000, 2_000),
        )
        .await;
        assert_eq!(paid.status(), StatusCode::OK);
        let paid = json_body(paid).await;
        assert_eq!(paid["status"], "paid");
        assert!(paid["receipt_number"].as_str().unwrap().starts_with("B01-"));
        let order = send(
            &router,
            "GET",
            &format!("/v1/restaurant/orders/{order}"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(order).await["status"], "closed");
    }

    #[tokio::test]
    async fn v5_bills_need_a_cashier_token() {
        let router = router().await;
        let cafe = restaurant(610).await;
        let order = ordered(&router, &cafe, 1).await;
        assert_eq!(
            produce(&router, "Bearer nope", order, &key())
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            produce(&router, &cafe.owner, order, &key()).await.status(),
            StatusCode::UNAUTHORIZED,
            "a member's own token is not a cashier token"
        );
    }

    #[tokio::test]
    async fn v5_producing_refusals() {
        let router = router().await;
        let cafe = restaurant(620).await;
        let empty = ordered(&router, &cafe, 0).await;
        assert_eq!(
            refusal(
                produce(&router, &cafe.waiter, empty, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "order_empty"
        );
        assert_eq!(
            refusal(
                produce(&router, &cafe.waiter, Uuid::now_v7(), &key()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );
        let order = ordered(&router, &cafe, 1).await;
        let missing = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/bill"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(missing, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let first = produce(&router, &cafe.waiter, order, &key()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        assert_eq!(
            refusal(
                produce(&router, &cafe.waiter, order, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "order_not_open"
        );
        let other = ordered(&router, &cafe, 1).await;
        let reused = key();
        assert_eq!(
            produce(&router, &cafe.waiter, other, &reused)
                .await
                .status(),
            StatusCode::CREATED
        );
        let third = ordered(&router, &cafe, 1).await;
        assert_eq!(
            refusal(
                produce(&router, &cafe.waiter, third, &reused).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn v5_tender_refusals() {
        let router = router().await;
        let cafe = restaurant(630).await;
        let bill = billed(&router, &cafe, 2).await;
        assert_eq!(
            refusal(
                tender(&router, &cafe.waiter, bill, cash(3_000, 3_000, 0)).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted",
            "only the till session's opener takes tenders"
        );
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, bill, cash(2_000, 3_000, 1_000)).await,
                StatusCode::CONFLICT
            )
            .await,
            "total_mismatch"
        );
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, bill, cash(3_000, 2_000, 0)).await,
                StatusCode::UNPROCESSABLE_ENTITY
            )
            .await,
            "underpaid"
        );
        let card = json!({
            "currency": "ZMW", "payable_minor": 3_000,
            "origin": "recorded_external", "method": "card",
        });
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, bill, card).await,
                StatusCode::UNPROCESSABLE_ENTITY
            )
            .await,
            "tender_kind_disabled"
        );
        let mixed = json!({
            "currency": "ZMW", "payable_minor": 3_000, "origin": "recorded_external",
            "method": "card", "cash_received_minor": 3_000,
        });
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, bill, mixed).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, Uuid::now_v7(), cash(3_000, 3_000, 0)).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "bill_not_found"
        );
        let paid = tender(&router, &cafe.host, bill, cash(3_000, 3_000, 0)).await;
        assert_eq!(paid.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                tender(&router, &cafe.host, bill, cash(3_000, 3_000, 0)).await,
                StatusCode::CONFLICT
            )
            .await,
            "bill_not_open"
        );
    }

    #[tokio::test]
    async fn v5_with_split_tenders_on_a_recorded_part_and_cash_pay_a_bill() {
        let router = router_with(true).await;
        let cafe = restaurant(640).await;
        let bill = billed(&router, &cafe, 2).await;
        let card = json!({
            "currency": "ZMW", "payable_minor": 3_000, "amount_minor": 1_000,
            "origin": "recorded_external", "method": "card", "reference": "AUTH-1",
        });
        let part = tender(&router, &cafe.host, bill, card).await;
        assert_eq!(part.status(), StatusCode::OK);
        assert_eq!(json_body(part).await["remaining_minor"], 2_000);
        assert_eq!(
            refusal(
                void(&router, &cafe.waiter, bill, "too late").await,
                StatusCode::CONFLICT
            )
            .await,
            "bill_has_tender"
        );
        let rest = tender(&router, &cafe.host, bill, cash(3_000, 2_000, 0)).await;
        assert_eq!(rest.status(), StatusCode::OK);
        assert_eq!(json_body(rest).await["status"], "paid");
    }

    #[tokio::test]
    async fn v5_a_bill_is_voided_by_its_producer_with_a_reason() {
        let router = router().await;
        let cafe = restaurant(650).await;
        let bill = billed(&router, &cafe, 1).await;
        assert_eq!(
            refusal(
                void(&router, &cafe.waiter, bill, " ").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        assert_eq!(
            refusal(
                void(&router, &cafe.host, bill, "not mine").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "void_not_allowed"
        );
        let voided = void(&router, &cafe.waiter, bill, "wrong order").await;
        assert_eq!(voided.status(), StatusCode::OK);
        assert_eq!(json_body(voided).await["status"], "voided");
        assert_eq!(
            refusal(
                void(&router, &cafe.waiter, bill, "again").await,
                StatusCode::CONFLICT
            )
            .await,
            "bill_not_open"
        );
        assert_eq!(
            refusal(
                void(&router, &cafe.waiter, Uuid::now_v7(), "none").await,
                StatusCode::NOT_FOUND
            )
            .await,
            "bill_not_found"
        );
    }

    #[tokio::test]
    async fn v5_bills_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = cafe(660, Product::Retail).await;
        assert_eq!(
            refusal(
                produce(&router, &shop.waiter, Uuid::now_v7(), &key()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
        let read = send(
            &router,
            "GET",
            &format!("/v1/restaurant/bills/{}", Uuid::now_v7()),
            Some(&shop.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(read, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
    }

    #[tokio::test]
    async fn v5_a_bill_is_read_at_its_till_only() {
        let router = router().await;
        let cafe = restaurant(670).await;
        let read = send(
            &router,
            "GET",
            &format!("/v1/restaurant/bills/{}", Uuid::now_v7()),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(refusal(read, StatusCode::NOT_FOUND).await, "bill_not_found");
    }

    async fn split(
        router: &Router,
        bearer: &str,
        order: Uuid,
        key: &str,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/split-bill"),
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    #[tokio::test]
    async fn v5_a_split_bill_makes_one_bill_a_part_each_paid_on_its_own() {
        let router = router().await;
        let cafe = restaurant(700).await;
        let order = ordered(&router, &cafe, 2).await;
        let same = key();
        let first = split(
            &router,
            &cafe.waiter,
            order,
            &same,
            json!({ "equal_parts": 2 }),
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["kind"], "equal");
        let bills = first["bills"].as_array().unwrap().clone();
        assert_eq!(bills.len(), 2);
        assert_eq!(bills[0]["total_minor"], 1_500);
        assert_eq!(bills[1]["split"]["part_no"], 2);
        let again = split(
            &router,
            &cafe.waiter,
            order,
            &same,
            json!({ "equal_parts": 2 }),
        )
        .await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(again).await,
            first,
            "a retry returns the same split"
        );
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    order,
                    &same,
                    json!({ "equal_parts": 3 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        for (n, bill) in bills.iter().enumerate() {
            let id = bill["bill_id"].as_str().unwrap().parse().unwrap();
            let paid = tender(&router, &cafe.host, id, cash(1_500, 1_500, 0)).await;
            assert_eq!(paid.status(), StatusCode::OK);
            let paid = json_body(paid).await;
            let number = paid["receipt_number"].as_str().unwrap();
            assert!(number.ends_with(&format!("-00000{}", n + 1)), "{number}");
        }
        let order = send(
            &router,
            "GET",
            &format!("/v1/restaurant/orders/{order}"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(order).await["status"], "closed");
    }

    #[tokio::test]
    async fn v5_a_split_part_voids_the_whole_split() {
        let router = router().await;
        let cafe = restaurant(710).await;
        let order = ordered(&router, &cafe, 2).await;
        let added = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/lines"),
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "product_id": cafe.soda, "quantity": 1 })),
        )
        .await;
        assert_eq!(added.status(), StatusCode::CREATED);
        let parts = split(
            &router,
            &cafe.waiter,
            order,
            &key(),
            json!({ "line_parts": [[2], [1]] }),
        )
        .await;
        assert_eq!(parts.status(), StatusCode::CREATED);
        let parts = json_body(parts).await;
        assert_eq!(parts["kind"], "lines");
        assert_eq!(parts["bills"][0]["total_minor"], 1_500);
        assert_eq!(parts["bills"][1]["total_minor"], 3_000);
        let part: Uuid = parts["bills"][0]["bill_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let voided = void(&router, &cafe.waiter, part, "split differently").await;
        assert_eq!(voided.status(), StatusCode::OK);
        let other = parts["bills"][1]["bill_id"].as_str().unwrap();
        let read = send(
            &router,
            "GET",
            &format!("/v1/restaurant/bills/{other}"),
            Some(&cafe.waiter),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(read).await["status"], "voided");
    }

    #[tokio::test]
    async fn v5_split_refusals() {
        let router = router().await;
        let cafe = restaurant(720).await;
        let order = ordered(&router, &cafe, 1).await;
        for body in [
            json!({}),
            json!({ "equal_parts": 2, "line_parts": [[1], [1]] }),
            json!({ "equal_parts": -1 }),
            json!({ "parts": 2 }),
        ] {
            assert_eq!(
                refusal(
                    split(&router, &cafe.waiter, order, &key(), body.clone()).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{body}"
            );
        }
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    order,
                    &key(),
                    json!({ "equal_parts": 21 })
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "split_parts_invalid"
        );
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    order,
                    &key(),
                    json!({ "line_parts": [[1], [2]] })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "split_lines_mismatch"
        );
        let missing = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{order}/split-bill"),
            Some(&cafe.waiter),
            None,
            Some(json!({ "equal_parts": 2 })),
        )
        .await;
        assert_eq!(
            refusal(missing, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    Uuid::now_v7(),
                    &key(),
                    json!({ "equal_parts": 2 })
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "order_not_found"
        );
        let empty = ordered(&router, &cafe, 0).await;
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    empty,
                    &key(),
                    json!({ "equal_parts": 2 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "order_empty"
        );

        // K0.19 doesn't go into 20 parts of at least 1 ngwee.
        let mint = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             SELECT $1, organization_id, 'Mint', true, 19, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1 FROM retail.products WHERE id = $2",
        )
        .bind(mint)
        .bind(cafe.soda)
        .execute(&mut conn)
        .await
        .unwrap();
        let small = ordered(&router, &cafe, 0).await;
        let added = send(
            &router,
            "POST",
            &format!("/v1/restaurant/orders/{small}/lines"),
            Some(&cafe.waiter),
            Some(&key()),
            Some(json!({ "product_id": mint, "quantity": 1 })),
        )
        .await;
        assert_eq!(added.status(), StatusCode::CREATED);
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    small,
                    &key(),
                    json!({ "equal_parts": 20 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "split_too_small"
        );

        let first = split(
            &router,
            &cafe.waiter,
            order,
            &key(),
            json!({ "equal_parts": 2 }),
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);
        assert_eq!(
            refusal(
                split(
                    &router,
                    &cafe.waiter,
                    order,
                    &key(),
                    json!({ "equal_parts": 2 })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "order_not_open"
        );
        assert_eq!(
            split(
                &router,
                "Bearer nope",
                order,
                &key(),
                json!({ "equal_parts": 2 })
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            split(
                &router,
                &cafe.owner,
                order,
                &key(),
                json!({ "equal_parts": 2 })
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED,
            "a member's own token is not a cashier token"
        );
    }

    #[tokio::test]
    async fn v5_splits_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = cafe(730, Product::Retail).await;
        assert_eq!(
            refusal(
                split(
                    &router,
                    &shop.waiter,
                    Uuid::now_v7(),
                    &key(),
                    json!({ "equal_parts": 2 })
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }

    #[tokio::test]
    async fn v5_a_till_session_with_an_unpaid_bill_cannot_close() {
        let router = router().await;
        let cafe = restaurant(680).await;
        let bill = billed(&router, &cafe, 1).await;
        let close = || {
            let router = router.clone();
            let host = cafe.host.clone();
            let session = cafe.till_session;
            async move {
                send(
                    &router,
                    "POST",
                    &format!("/v1/till-sessions/{session}/close"),
                    Some(&host),
                    Some(&key()),
                    Some(json!({ "currency": "ZMW", "counted_cash_minor": 1_500 })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(close().await, StatusCode::CONFLICT).await,
            "open_bills_remain"
        );
        assert_eq!(
            tender(&router, &cafe.host, bill, cash(1_500, 1_500, 0))
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(close().await.status(), StatusCode::OK);
    }

    /// Pays a new bill of two sodas at the host's till: its receipt number.
    async fn paid_number(router: &Router, cafe: &Cafe) -> String {
        let bill = billed(router, cafe, 2).await;
        let paid = tender(router, &cafe.host, bill, cash(3_000, 3_000, 0)).await;
        assert_eq!(paid.status(), StatusCode::OK);
        json_body(paid).await["receipt_number"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn pos08_a_paid_bills_receipt_is_read_by_its_number() {
        let router = router().await;
        let cafe = restaurant(740).await;
        let number = paid_number(&router, &cafe).await;
        let uri = format!("/v1/restaurant/receipts/{number}");
        for bearer in [&cafe.owner, &cafe.host] {
            let read = send(&router, "GET", &uri, Some(bearer), None, None).await;
            assert_eq!(read.status(), StatusCode::OK);
            let receipt = json_body(read).await;
            assert_eq!(receipt["receipt_number"], number.as_str());
            assert_eq!(receipt["reprint_count"], 0);
        }
        // The waiter didn't open the session: nothing to see.
        let theirs = send(&router, "GET", &uri, Some(&cafe.waiter), None, None).await;
        assert_eq!(
            refusal(theirs, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        let unknown = send(
            &router,
            "GET",
            "/v1/restaurant/receipts/B01-T99-000001",
            Some(&cafe.owner),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(unknown, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        let nobody = send(&router, "GET", &uri, None, None, None).await;
        assert_eq!(
            refusal(nobody, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn pos09_a_bills_receipt_is_reprinted_at_the_till() {
        let router = router().await;
        let cafe = restaurant(750).await;
        let number = paid_number(&router, &cafe).await;
        let uri = format!("/v1/restaurant/receipts/{number}/reprints");
        let same = key();
        let first = send(&router, "POST", &uri, Some(&cafe.host), Some(&same), None).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["reprint"]["reprint_no"], 1);
        let again = send(&router, "POST", &uri, Some(&cafe.host), Some(&same), None).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first, "a retry replays");

        let no_key = send(&router, "POST", &uri, Some(&cafe.host), None, None).await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let waiter = send(
            &router,
            "POST",
            &uri,
            Some(&cafe.waiter),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(waiter, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let unknown = send(
            &router,
            "POST",
            "/v1/restaurant/receipts/B01-T99-000001/reprints",
            Some(&cafe.host),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(unknown, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        // A member's own token is not a till.
        let member = send(&router, "POST", &uri, Some(&cafe.owner), Some(&key()), None).await;
        assert_eq!(
            refusal(member, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn v5_bill_receipts_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = cafe(760, Product::Retail).await;
        let read = send(
            &router,
            "GET",
            "/v1/restaurant/receipts/B01-T01-000001",
            Some(&shop.owner),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(read, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let reprint = send(
            &router,
            "POST",
            "/v1/restaurant/receipts/B01-T01-000001/reprints",
            Some(&shop.host),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(reprint, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
    }

    async fn unpaid(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/restaurant/bills{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn v5_a_till_lists_its_branchs_unpaid_bills_a_page_at_a_time() {
        let router = router().await;
        let cafe = restaurant(860).await;
        let theirs = restaurant(870).await;
        ordered(&router, &cafe, 1).await;
        let paid = billed(&router, &cafe, 1).await;
        tender(&router, &cafe.host, paid, cash(1_500, 1_500, 0)).await;
        let shared = ordered(&router, &cafe, 2).await;
        let parts = split(
            &router,
            &cafe.waiter,
            shared,
            &key(),
            json!({ "equal_parts": 2 }),
        )
        .await;
        let parts = json_body(parts).await;
        let first_part = parts["bills"][0]["bill_id"].clone();
        let whole = billed(&router, &cafe, 3).await;

        let all = unpaid(&router, Some(&cafe.waiter), "").await;
        assert_eq!(all.status(), StatusCode::OK);
        let all = json_body(all).await;
        let orders = all["orders"].as_array().unwrap();
        assert_eq!(orders.len(), 2, "open and paid orders are left out: {all}");
        assert_eq!(orders[0]["order_id"], shared.to_string());
        assert_eq!(orders[0]["table_id"], Value::Null);
        assert_eq!(orders[0]["till_session_id"], cafe.till_session.to_string());
        assert_eq!(orders[0]["total_minor"], 3_000);
        assert_eq!(orders[0]["remaining_minor"], 3_000);
        assert_eq!(
            orders[1]["bills"],
            json!([{ "bill_id": whole, "part_no": null, "status": "open",
                     "total_minor": 4_500, "remaining_minor": 4_500 }])
        );
        assert_eq!(all["next_cursor"], Value::Null);

        // A paid part stays with its split until every part is paid.
        let id = first_part.as_str().unwrap().parse().unwrap();
        tender(&router, &cafe.host, id, cash(1_500, 1_500, 0)).await;
        let page = json_body(unpaid(&router, Some(&cafe.host), "?limit=1").await).await;
        assert_eq!(page["orders"].as_array().unwrap().len(), 1);
        let split_order = &page["orders"][0];
        assert_eq!(split_order["total_minor"], 3_000);
        assert_eq!(split_order["remaining_minor"], 1_500);
        assert_eq!(split_order["bills"][0]["bill_id"], first_part);
        assert_eq!(split_order["bills"][0]["part_no"], 1);
        assert_eq!(split_order["bills"][0]["status"], "paid");
        assert_eq!(split_order["bills"][0]["remaining_minor"], 0);
        assert_eq!(split_order["bills"][1]["status"], "open");
        assert_eq!(page["next_cursor"], shared.to_string());
        let rest = unpaid(
            &router,
            Some(&cafe.host),
            &format!("?limit=1&cursor={shared}"),
        )
        .await;
        let rest = json_body(rest).await;
        assert_eq!(rest["orders"][0]["bills"][0]["bill_id"], whole.to_string());
        assert_eq!(rest["next_cursor"], Value::Null);

        // A voided bill leaves the list; its order is open again.
        void(&router, &cafe.waiter, whole, "wrong table").await;
        let after = json_body(unpaid(&router, Some(&cafe.host), "").await).await;
        assert_eq!(after["orders"].as_array().unwrap().len(), 1);

        let other = json_body(unpaid(&router, Some(&theirs.waiter), "").await).await;
        assert_eq!(other["orders"], json!([]));
        for bearer in [None, Some(cafe.owner.as_str())] {
            assert_eq!(
                unpaid(&router, bearer, "").await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
    }

    #[tokio::test]
    async fn v5_unpaid_bill_list_refusals() {
        let router = router().await;
        let ours = restaurant(880).await;
        for query in ["?limit=0", "?limit=101", "?cursor=nope", "?status=open"] {
            assert_eq!(
                refusal(
                    unpaid(&router, Some(&ours.waiter), query).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{query}"
            );
        }
        let shop = cafe(890, Product::Retail).await;
        assert_eq!(
            refusal(
                unpaid(&router, Some(&shop.waiter), "").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }
}
