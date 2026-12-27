//! `/v1/transit/ticket-sales`, `/v1/transit/tickets` and
//! `/v1/transit/ticket-refunds`: Transit ticket sales and refunds at a till
//! (04 §8.4; V2, decided by Mwapsam 27 Dec 2026).
//!
//! A cashier creates an open ticket sale for one scheduled trip, keyed by
//! the device's sale id; only the till session's opener takes its tenders,
//! with a sale tender's body and rules; its creator, or anyone at the till
//! holding `till.manage`, voids it before any tender. Any till of the
//! organization validates a valid ticket once. A paid ticket is cancelled
//! before departure by an approved refund: a cashier at any till asks for
//! it, workflow's approval decides it, and the opener of an open till
//! session pays it out. An organization that doesn't
//! run Transit is refused `product_not_enabled` (POS-26). The handler
//! authenticates, then parses, then calls retail. Nothing here logs an
//! amount, a reference or a reason.

use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, SaleReader},
    domain::transit::Leg,
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    sales::{TenderBody, tender_intent_with},
};

/// Twenty stop pairs, a tender's figures or a reason; anything larger is
/// refused before parsing.
const BODY_LIMIT: usize = 8 * 1024;

/// Whether tenders other than one whole cash tender are accepted
/// (`POS_RECORDED_TENDERS`).
#[derive(Debug, Clone, Copy)]
struct RecordedTenders(bool);

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api, recorded_tenders: bool) -> Router {
    Router::new()
        .route("/v1/transit/ticket-sales", post(create))
        .route("/v1/transit/ticket-sales/{id}", get(read))
        .route("/v1/transit/ticket-sales/{id}/tenders", post(tender))
        .route("/v1/transit/ticket-sales/{id}/void", post(void))
        .route("/v1/transit/tickets/{id}", get(read_ticket))
        .route("/v1/transit/tickets/{id}/validate", post(validate))
        .route("/v1/transit/tickets/{id}/refunds", post(request_refund))
        .route("/v1/transit/ticket-refunds/{id}", get(read_refund))
        .route("/v1/transit/ticket-refunds/{id}/execute", post(execute_refund))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(RecordedTenders(recorded_tenders)))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    sale_id: Uuid,
    trip_id: Uuid,
    tickets: Vec<TicketBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketBody {
    origin: i64,
    destination: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBody {
    reason: String,
}

fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "product_not_enabled" => (
            StatusCode::FORBIDDEN,
            "this organization doesn't run Transit",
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
        "void_not_allowed" => (
            StatusCode::FORBIDDEN,
            "only the cashier who created the sale, or a manager at this till, can void it",
        ),
        "ticket_sale_id_invalid" => (
            StatusCode::BAD_REQUEST,
            "the sale id is the device's UUID v7, made now",
        ),
        "ticket_count_invalid" => (StatusCode::BAD_REQUEST, "a sale has 1 to 20 tickets"),
        "stop_position_invalid" => (StatusCode::BAD_REQUEST, "a stop is a position from 1 to 50"),
        "stops_not_forward" => (
            StatusCode::BAD_REQUEST,
            "a ticket goes forward: its origin comes before its destination",
        ),
        "stop_not_on_route" => (
            StatusCode::BAD_REQUEST,
            "a stop is past the end of the trip's route",
        ),
        "amount_out_of_range" => (StatusCode::BAD_REQUEST, "an amount is over K10,000,000"),
        "amount_negative" => (StatusCode::BAD_REQUEST, "an amount is never negative"),
        "unsupported_currency" => (StatusCode::BAD_REQUEST, "only ZMW is accepted"),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the amounts are in another currency than the sale",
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
        "reason_required" => (StatusCode::BAD_REQUEST, "a void needs a reason"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a void reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a void reason can't contain control characters",
        ),
        "trip_not_found" => (StatusCode::NOT_FOUND, "no such trip here"),
        "ticket_sale_not_found" => (StatusCode::NOT_FOUND, "no such ticket sale at this till"),
        "ticket_not_found" => (StatusCode::NOT_FOUND, "no such ticket here"),
        "refund_not_found" => (StatusCode::NOT_FOUND, "no such refund here"),
        "ticket_refund_pending" => (
            StatusCode::CONFLICT,
            "a refund of this ticket is waiting for approval or payout",
        ),
        "exceeds_cash_paid" => (
            StatusCode::CONFLICT,
            "no cash of this sale is left to give back; refund the rest outside Scanpay",
        ),
        "refund_not_authorized" => (
            StatusCode::CONFLICT,
            "this refund isn't authorized, or was already paid out",
        ),
        "insufficient_cash" => (
            StatusCode::CONFLICT,
            "the till doesn't hold enough cash for this refund",
        ),
        "session_closed" => (StatusCode::CONFLICT, "this till has no open session"),
        "trip_departed" => (StatusCode::CONFLICT, "this trip has departed"),
        "trip_cancelled" => (StatusCode::CONFLICT, "this trip was cancelled"),
        "fare_not_set" => (
            StatusCode::CONFLICT,
            "no fare is in force for these stops on this route",
        ),
        "trip_full" => (StatusCode::CONFLICT, "not enough seats left on this trip"),
        "ticket_sale_not_open" => (StatusCode::CONFLICT, "this ticket sale is paid or voided"),
        "ticket_sale_has_tender" => (
            StatusCode::CONFLICT,
            "a tender is on this sale, so it can't be voided",
        ),
        "ticket_already_validated" => (StatusCode::CONFLICT, "this ticket was already validated"),
        "ticket_not_valid" => (
            StatusCode::CONFLICT,
            "this ticket isn't paid for, or was cancelled",
        ),
        "ticket_expired" => (StatusCode::CONFLICT, "this ticket's trip has departed"),
        "total_mismatch" => (
            StatusCode::CONFLICT,
            "the total differs from the sale's; read the sale again",
        ),
        "change_mismatch" => (StatusCode::CONFLICT, "the change differs from the server's"),
        "too_many_tenders" => (StatusCode::CONFLICT, "a sale takes at most 10 tenders"),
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
            "only one cash tender for the whole sale is accepted here",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this key was used for a different request",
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

async fn create(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let legs: Result<Vec<Leg>, _> = body
        .tickets
        .iter()
        .map(|t| Leg::parse(t.origin, t.destination))
        .collect();
    let legs = match legs {
        Ok(legs) => legs,
        Err(e) => return refusal(&headers, e.code()),
    };
    let created = db::create_ticket_sale(
        &pool,
        &cashier,
        request_id(&headers),
        body.sale_id,
        body.trip_id,
        legs,
    )
    .await;
    command_response(
        &headers,
        "create_ticket_sale",
        body.sale_id,
        created,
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
    let Ok(Path(sale_id)) = path else {
        return refusal(&headers, "ticket_sale_not_found");
    };
    match db::get_ticket_sale(&pool, &cashier, sale_id).await {
        Ok(Some(sale)) => (StatusCode::OK, Json(sale)).into_response(),
        Ok(None) => refusal(&headers, "ticket_sale_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_ticket_sale"),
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
    let Ok(Path(sale_id)) = path else {
        return refusal(&headers, "ticket_sale_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let intent = match tender_intent_with(&headers, &body, refusal) {
        Ok(intent) => intent,
        Err(response) => return response,
    };
    let tendered = db::tender_ticket_sale(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        sale_id,
        intent,
        recorded_tenders,
    )
    .await;
    command_response(
        &headers,
        "tender_ticket_sale",
        sale_id,
        tendered,
        StatusCode::OK,
    )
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
    let Ok(Path(sale_id)) = path else {
        return refusal(&headers, "ticket_sale_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let voided = db::void_ticket_sale(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        sale_id,
        &body.reason,
    )
    .await;
    command_response(
        &headers,
        "void_ticket_sale",
        sale_id,
        voided,
        StatusCode::OK,
    )
}

async fn read_ticket(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let who = match reader(&pool, &limits, &headers).await {
        Ok(who) => who,
        Err(response) => return *response,
    };
    let Ok(Path(ticket_id)) = path else {
        return refusal(&headers, "ticket_not_found");
    };
    let as_reader = match &who {
        Reader::Member(signed_in) => SaleReader::Member(signed_in),
        Reader::Terminal(cashier) => SaleReader::Terminal(cashier),
    };
    match db::read_ticket(&pool, as_reader, ticket_id).await {
        Ok(ticket) => (StatusCode::OK, Json(ticket)).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_ticket"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn validate(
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
    let Ok(Path(ticket_id)) = path else {
        return refusal(&headers, "ticket_not_found");
    };
    let validated =
        db::validate_ticket(&pool, &cashier, key, request_id(&headers), ticket_id).await;
    command_response(
        &headers,
        "validate_ticket",
        ticket_id,
        validated,
        StatusCode::OK,
    )
}

/// `POST /v1/transit/tickets/{id}/refunds`: a cashier at any till asks to
/// cancel a paid ticket; workflow's approval decides it (V2).
async fn request_refund(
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
    let Ok(Path(ticket_id)) = path else {
        return refusal(&headers, "ticket_not_found");
    };
    let requested =
        db::request_ticket_refund(&pool, &cashier, key, request_id(&headers), ticket_id).await;
    command_response(
        &headers,
        "request_ticket_refund",
        ticket_id,
        requested,
        StatusCode::CREATED,
    )
}

/// `GET /v1/transit/ticket-refunds/{id}`: `sale.read` for a member,
/// `refund.request` at a till.
async fn read_refund(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let who = match reader(&pool, &limits, &headers).await {
        Ok(who) => who,
        Err(response) => return *response,
    };
    let Ok(Path(refund_id)) = path else {
        return refusal(&headers, "refund_not_found");
    };
    let as_reader = match &who {
        Reader::Member(signed_in) => SaleReader::Member(signed_in),
        Reader::Terminal(cashier) => SaleReader::Terminal(cashier),
    };
    match db::read_ticket_refund(&pool, as_reader, refund_id).await {
        Ok(Some(refund)) => (StatusCode::OK, Json(refund)).into_response(),
        Ok(None) => refusal(&headers, "refund_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_ticket_refund"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// `POST /v1/transit/ticket-refunds/{id}/execute`: the opener of an open till
/// session pays an authorized refund out; the ticket is cancelled.
async fn execute_refund(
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
    let Ok(Path(refund_id)) = path else {
        return refusal(&headers, "refund_not_found");
    };
    let executed =
        db::execute_ticket_refund(&pool, &cashier, key, request_id(&headers), refund_id).await;
    command_response(
        &headers,
        "execute_ticket_refund",
        refund_id,
        executed,
        StatusCode::OK,
    )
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

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_transit_tickets_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    async fn router() -> Router {
        crate::app(super::routes(
            crate::caller::Api::for_tests(pool().await),
            false,
        ))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    struct Depot {
        org: OrganizationId,
        owner: String,
        /// A Cashier's member bearer: no `sale.read`.
        cashier_member: String,
        /// Opened the till session, so takes tenders.
        host: String,
        /// Another cashier at the till: sells tickets.
        seller: String,
        /// A two-seat trip with a K150 fare from stop 1 to stop 2.
        trip: Uuid,
    }

    /// An organization running `product` with an Owner, two cashiers at a
    /// till with an open session (the first opened it), a three-stop route,
    /// a two-seat trip and a fare from stop 1 to stop 2.
    async fn depot(n: u32, product: Product) -> Depot {
        let options = options().await;
        let owner_user = user(n).await;
        let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
        testing::seed_product(&options, org, product).await;
        let owner = testing::seed_bound_bearer(&options, &owner_user, org).await;
        let till = testing::seed_till(&options, org).await;
        let mut at_till = Vec::new();
        let mut cashier_member = String::new();
        for offset in 1..=2 {
            let who = user(n + offset).await;
            testing::seed_member(&options, org, who.user_id, "cashier", "active").await;
            if offset == 1 {
                cashier_member = testing::seed_bound_bearer(&options, &who, org).await;
            }
            let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
            at_till.push(
                testing::seed_cashier_session(&options, &who, org, device)
                    .await
                    .bearer,
            );
        }
        let seller = at_till.pop().unwrap();
        let host = at_till.pop().unwrap();
        let (route, trip, fare) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut conn = PgConnection::connect_with(&options).await.unwrap();
        // One transaction: a route's stops are checked at commit.
        let mut tx = conn.begin().await.unwrap();
        for statement in [
            "INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, status, \
               version, created_by_user_id, created_at) \
             VALUES ($1, $4, 'Lusaka - Kitwe', 3, 'active', 1, $1, clock_timestamp())",
            "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
             SELECT $4, $1, p, 'Stop ' || p FROM generate_series(1, 3) AS p",
            "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
               status, version, created_by_user_id, created_at) \
             VALUES ($2, $4, $1, '2099-01-01 08:00:00+00', 2, 'scheduled', 1, $1, now())",
            "INSERT INTO retail.transit_fares (id, organization_id, route_id, origin, \
               destination, amount_minor, currency, effective_from, created_by_user_id, \
               created_at) \
             VALUES ($3, $4, $1, 1, 2, 15000, 'ZMW', now() - interval '1 minute', $1, \
               now() - interval '1 minute')",
        ] {
            sqlx::query(statement)
                .bind(route)
                .bind(trip)
                .bind(fare)
                .bind(org.as_uuid())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        open_till(&host).await;
        Depot {
            org,
            owner,
            cashier_member,
            host,
            seller,
            trip,
        }
    }

    async fn transit(n: u32) -> Depot {
        depot(n, Product::Transit).await
    }

    async fn open_till(bearer: &str) {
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
        assert!(matches!(opened.outcome, scanpay_tx::Outcome::Succeeded(_)));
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
            .header("x-request-id", "req-tickets")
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
        assert_eq!(body["request_id"], "req-tickets", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    fn sale_body(sale: Uuid, trip: Uuid, pairs: &[(i64, i64)]) -> Value {
        json!({
            "sale_id": sale,
            "trip_id": trip,
            "tickets": pairs
                .iter()
                .map(|&(o, d)| json!({ "origin": o, "destination": d }))
                .collect::<Vec<_>>(),
        })
    }

    async fn sell(
        router: &Router,
        bearer: &str,
        sale: Uuid,
        trip: Uuid,
        pairs: &[(i64, i64)],
    ) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/transit/ticket-sales",
            Some(bearer),
            None,
            Some(sale_body(sale, trip, pairs)),
        )
        .await
    }

    fn cash(payable: i64) -> Value {
        json!({
            "currency": "ZMW",
            "payable_minor": payable,
            "cash_received_minor": payable,
            "change_minor": 0,
        })
    }

    #[tokio::test]
    async fn v2_a_ticket_sale_is_created_paid_and_its_ticket_validated() {
        let router = router().await;
        let depot = transit(30_000).await;
        let sale = Uuid::now_v7();
        let created = sell(&router, &depot.seller, sale, depot.trip, &[(1, 2)]).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let created = json_body(created).await;
        assert_eq!(created["total_minor"], 15_000);
        assert_eq!(created["tickets"][0]["status"], "pending");
        let ticket = created["tickets"][0]["ticket_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // The sale id is the key: the same body replays, another is refused.
        let again = sell(&router, &depot.seller, sale, depot.trip, &[(1, 2)]).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await["sale_id"], created["sale_id"]);
        assert_eq!(
            refusal(
                sell(&router, &depot.seller, sale, depot.trip, &[(1, 2), (1, 2)]).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        let uri = format!("/v1/transit/ticket-sales/{sale}/tenders");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&depot.seller),
                    Some(&key()),
                    Some(cash(15_000))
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
                    "POST",
                    &uri,
                    Some(&depot.host),
                    None,
                    Some(cash(15_000))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        let tender_key = key();
        let paid = send(
            &router,
            "POST",
            &uri,
            Some(&depot.host),
            Some(&tender_key),
            Some(cash(15_000)),
        )
        .await;
        assert_eq!(paid.status(), StatusCode::OK);
        let paid = json_body(paid).await;
        assert_eq!(paid["status"], "paid");
        assert_eq!(paid["tickets"][0]["status"], "valid");
        let replay = send(
            &router,
            "POST",
            &uri,
            Some(&depot.host),
            Some(&tender_key),
            Some(cash(15_000)),
        )
        .await;
        assert_eq!(
            json_body(replay).await["receipt_number"],
            paid["receipt_number"]
        );

        let read = send(
            &router,
            "GET",
            &format!("/v1/transit/ticket-sales/{sale}"),
            Some(&depot.seller),
            None,
            None,
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);

        let validate = format!("/v1/transit/tickets/{ticket}/validate");
        let boarded = send(
            &router,
            "POST",
            &validate,
            Some(&depot.seller),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(boarded.status(), StatusCode::OK);
        assert_eq!(json_body(boarded).await["status"], "validated");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &validate,
                    Some(&depot.seller),
                    Some(&key()),
                    None
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "ticket_already_validated"
        );
        let seen = send(
            &router,
            "GET",
            &format!("/v1/transit/tickets/{ticket}"),
            Some(&depot.owner),
            None,
            None,
        )
        .await;
        assert_eq!(seen.status(), StatusCode::OK);
        assert_eq!(json_body(seen).await["status"], "validated");
    }

    #[tokio::test]
    async fn v2_ticket_sales_are_refused_as_documented() {
        let router = router().await;
        let depot = transit(30_010).await;
        for (pairs, status, code) in [
            (vec![(2, 1)], StatusCode::BAD_REQUEST, "stops_not_forward"),
            (vec![(1, 4)], StatusCode::BAD_REQUEST, "stop_not_on_route"),
            (vec![], StatusCode::BAD_REQUEST, "ticket_count_invalid"),
            (vec![(1, 3)], StatusCode::CONFLICT, "fare_not_set"),
            (vec![(1, 2); 3], StatusCode::CONFLICT, "trip_full"),
        ] {
            assert_eq!(
                refusal(
                    sell(&router, &depot.seller, Uuid::now_v7(), depot.trip, &pairs).await,
                    status
                )
                .await,
                code
            );
        }
        assert_eq!(
            refusal(
                sell(
                    &router,
                    &depot.seller,
                    Uuid::now_v7(),
                    Uuid::now_v7(),
                    &[(1, 2)]
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/transit/ticket-sales",
                    Some(&depot.seller),
                    None,
                    Some(json!({ "sale_id": "x" }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );

        let sale = Uuid::now_v7();
        assert_eq!(
            sell(&router, &depot.seller, sale, depot.trip, &[(1, 2)])
                .await
                .status(),
            StatusCode::CREATED
        );
        let void = format!("/v1/transit/ticket-sales/{sale}/void");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &void,
                    Some(&depot.host),
                    Some(&key()),
                    Some(json!({ "reason": "no" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "void_not_allowed"
        );
        let voided = send(
            &router,
            "POST",
            &void,
            Some(&depot.seller),
            Some(&key()),
            Some(json!({ "reason": "wrong trip" })),
        )
        .await;
        assert_eq!(voided.status(), StatusCode::OK);
        assert_eq!(json_body(voided).await["tickets"][0]["status"], "voided");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/ticket-sales/{sale}/tenders"),
                    Some(&depot.host),
                    Some(&key()),
                    Some(cash(15_000))
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "ticket_sale_not_open"
        );
        let voided_ticket = Uuid::now_v7();
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/tickets/{voided_ticket}/validate"),
                    Some(&depot.seller),
                    Some(&key()),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_not_found"
        );
    }

    #[tokio::test]
    async fn v2_a_ticket_needs_sale_read_or_a_till_and_another_organizations_is_unknown() {
        let router = router().await;
        let depot = transit(30_020).await;
        let stranger = transit(30_030).await;
        let sale = Uuid::now_v7();
        let created =
            json_body(sell(&router, &depot.seller, sale, depot.trip, &[(1, 2)]).await).await;
        let ticket = created["tickets"][0]["ticket_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ticket_uri = format!("/v1/transit/tickets/{ticket}");

        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &ticket_uri,
                    Some(&depot.cashier_member),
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
                send(
                    &router,
                    "GET",
                    &ticket_uri,
                    Some(&stranger.owner),
                    None,
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &format!("/v1/transit/ticket-sales/{sale}"),
                    Some(&stranger.seller),
                    None,
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_sale_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/ticket-sales/{sale}/tenders"),
                    Some(&stranger.host),
                    Some(&key()),
                    Some(cash(15_000))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_sale_not_found"
        );
        assert_eq!(
            refusal(
                sell(
                    &router,
                    &stranger.seller,
                    Uuid::now_v7(),
                    depot.trip,
                    &[(1, 2)]
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
        assert_eq!(
            refusal(
                send(&router, "GET", &ticket_uri, None, None, None).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn v2_ticket_routes_are_refused_outside_transit() {
        let router = router().await;
        let shop = depot(30_040, Product::Retail).await;
        assert_eq!(
            refusal(
                sell(&router, &shop.seller, Uuid::now_v7(), shop.trip, &[(1, 2)]).await,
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
                    &format!("/v1/transit/tickets/{}", Uuid::now_v7()),
                    Some(&shop.owner),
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
                ask_refund(&router, &shop.seller, &Uuid::now_v7().to_string(), &key()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "product_not_enabled"
        );
    }

    /// Sells one ticket from stop 1 to 2 and pays for it in cash; its id.
    async fn paid_ticket(router: &Router, depot: &Depot) -> String {
        let sale = Uuid::now_v7();
        let created =
            json_body(sell(router, &depot.seller, sale, depot.trip, &[(1, 2)]).await).await;
        let paid = send(
            router,
            "POST",
            &format!("/v1/transit/ticket-sales/{sale}/tenders"),
            Some(&depot.host),
            Some(&key()),
            Some(cash(15_000)),
        )
        .await;
        assert_eq!(paid.status(), StatusCode::OK);
        created["tickets"][0]["ticket_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn ask_refund(router: &Router, bearer: &str, ticket: &str, key: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/tickets/{ticket}/refunds"),
            Some(bearer),
            Some(key),
            None,
        )
        .await
    }

    async fn execute(router: &Router, bearer: &str, refund: &str, key: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/transit/ticket-refunds/{refund}/execute"),
            Some(bearer),
            Some(key),
            None,
        )
        .await
    }

    /// workflow's decision, as retail receives it.
    async fn decide(depot: &Depot, refund: &str, approved: bool) {
        let decided = scanpay_retail::db::record_ticket_refund_decision(
            &pool().await,
            depot.org,
            Uuid::now_v7(),
            "req",
            scanpay_retail::db::DecidedRefund {
                approval_id: Uuid::now_v7(),
                refund_id: refund.parse().unwrap(),
                approved,
                approver_user_id: Uuid::now_v7(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(decided.outcome, scanpay_tx::Outcome::Succeeded(_)));
    }

    #[tokio::test]
    async fn v2_a_ticket_refund_is_requested_decided_and_paid_out() {
        let router = router().await;
        let depot = transit(30_050).await;
        let ticket = paid_ticket(&router, &depot).await;
        let uri = format!("/v1/transit/tickets/{ticket}/refunds");
        assert_eq!(
            refusal(
                send(&router, "POST", &uri, Some(&depot.seller), None, None).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        let ask_key = key();
        let asked = ask_refund(&router, &depot.seller, &ticket, &ask_key).await;
        assert_eq!(asked.status(), StatusCode::CREATED);
        let asked = json_body(asked).await;
        assert_eq!(asked["state"], "requested");
        assert_eq!(asked["amount_minor"], 15_000);
        assert_eq!(asked["ticket_id"], ticket.as_str());
        let refund = asked["refund_id"].as_str().unwrap().to_owned();

        // The same key replays; for another ticket it is refused.
        let replay = ask_refund(&router, &depot.seller, &ticket, &ask_key).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(json_body(replay).await["refund_id"], refund.as_str());
        assert_eq!(
            refusal(
                ask_refund(
                    &router,
                    &depot.seller,
                    &Uuid::now_v7().to_string(),
                    &ask_key
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                ask_refund(&router, &depot.seller, &ticket, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "ticket_refund_pending"
        );

        let read_uri = format!("/v1/transit/ticket-refunds/{refund}");
        for bearer in [&depot.owner, &depot.seller] {
            let read = send(&router, "GET", &read_uri, Some(bearer), None, None).await;
            assert_eq!(read.status(), StatusCode::OK);
            assert_eq!(json_body(read).await["state"], "requested");
        }
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &read_uri,
                    Some(&depot.cashier_member),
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
                execute(&router, &depot.host, &refund, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "refund_not_authorized"
        );
        decide(&depot, &refund, true).await;
        assert_eq!(
            refusal(
                execute(&router, &depot.seller, &refund, &key()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let pay_key = key();
        let executed = execute(&router, &depot.host, &refund, &pay_key).await;
        assert_eq!(executed.status(), StatusCode::OK);
        assert_eq!(json_body(executed).await["state"], "executed");
        let replay = execute(&router, &depot.host, &refund, &pay_key).await;
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(json_body(replay).await["state"], "executed");
        let ticket_read = send(
            &router,
            "GET",
            &format!("/v1/transit/tickets/{ticket}"),
            Some(&depot.owner),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(ticket_read).await["status"], "cancelled");
    }

    #[tokio::test]
    async fn v2_ticket_refunds_are_refused_as_documented() {
        let router = router().await;
        let depot = transit(30_060).await;
        assert_eq!(
            refusal(
                ask_refund(&router, &depot.seller, &Uuid::now_v7().to_string(), &key()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_not_found"
        );
        let unknown = Uuid::now_v7().to_string();
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &format!("/v1/transit/ticket-refunds/{unknown}"),
                    Some(&depot.owner),
                    None,
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "refund_not_found"
        );
        assert_eq!(
            refusal(
                execute(&router, &depot.host, &unknown, &key()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "refund_not_found"
        );

        let open = json_body(
            sell(
                &router,
                &depot.seller,
                Uuid::now_v7(),
                depot.trip,
                &[(1, 2)],
            )
            .await,
        )
        .await;
        let pending = open["tickets"][0]["ticket_id"].as_str().unwrap().to_owned();
        assert_eq!(
            refusal(
                ask_refund(&router, &depot.seller, &pending, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "ticket_not_valid"
        );
        let sale = open["sale_id"].as_str().unwrap().to_owned();
        let voided = send(
            &router,
            "POST",
            &format!("/v1/transit/ticket-sales/{sale}/void"),
            Some(&depot.seller),
            Some(&key()),
            Some(json!({ "reason": "left" })),
        )
        .await;
        assert_eq!(voided.status(), StatusCode::OK);

        let boarded = paid_ticket(&router, &depot).await;
        let validated = send(
            &router,
            "POST",
            &format!("/v1/transit/tickets/{boarded}/validate"),
            Some(&depot.seller),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(validated.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                ask_refund(&router, &depot.seller, &boarded, &key()).await,
                StatusCode::CONFLICT
            )
            .await,
            "ticket_already_validated"
        );
    }

    #[tokio::test]
    async fn r08_another_organizations_ticket_refund_is_unknown() {
        let router = router().await;
        let depot = transit(30_070).await;
        let elsewhere = transit(30_080).await;
        let ticket = paid_ticket(&router, &depot).await;
        assert_eq!(
            refusal(
                ask_refund(&router, &elsewhere.seller, &ticket, &key()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "ticket_not_found"
        );
        let refund =
            json_body(ask_refund(&router, &depot.seller, &ticket, &key()).await).await["refund_id"]
                .as_str()
                .unwrap()
                .to_owned();
        decide(&depot, &refund, true).await;
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    &format!("/v1/transit/ticket-refunds/{refund}"),
                    Some(&elsewhere.owner),
                    None,
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "refund_not_found"
        );
        assert_eq!(
            refusal(
                execute(&router, &elsewhere.host, &refund, &key()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "refund_not_found"
        );
    }
}
