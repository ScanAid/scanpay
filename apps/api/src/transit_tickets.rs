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
//! session pays it out. A paid sale's receipt is read by its number and
//! reprinted at a till (`/v1/transit/receipts`), by a sale receipt's rules.
//! A device syncs a cash ticket sale it made offline
//! (`/v1/transit/sync/ticket-sales`): paid on arrival, or held for an Owner
//! or Manager to accept or reject (`/v1/transit/sync/held`; V17).
//! An organization that doesn't
//! run Transit is refused `product_not_enabled` (POS-26). The handler
//! authenticates, then parses, then calls retail. Nothing here logs an
//! amount, a reference or a reason.

use axum::{
    Extension, Json, Router,
    body::Bytes,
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
    domain::{
        sale::ClientFigures,
        till_session::cash_amount,
        transit::{Leg, SeatNo, TicketRequest, TransitError},
    },
};
use scanpay_shared::domain::pin::PinPepper;
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    pin::{Acting, ApproverBody, Pepper, acting, deciding},
    sales::{TenderBody, tender_intent_with},
};

/// Twenty stop pairs, a tender's figures or a reason; anything larger is
/// refused before parsing.
const BODY_LIMIT: usize = 8 * 1024;

/// The held-sales page size when none is asked for, and the most a page holds.
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;

/// A receipt number longer than this is no number Scanpay issued.
const NUMBER_MAX: usize = 40;

/// Whether tenders other than one whole cash tender are accepted
/// (`POS_RECORDED_TENDERS`).
#[derive(Debug, Clone, Copy)]
struct RecordedTenders(bool);

// Kept one route a line: `every_route_is_documented_in_the_openapi_document`
// reads each path from the line that mounts it.
#[rustfmt::skip]
pub fn routes(api: Api, recorded_tenders: bool, pepper: PinPepper) -> Router {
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
        .route("/v1/transit/receipts/{number}", get(receipt))
        .route("/v1/transit/receipts/{number}/reprints", post(reprint))
        .route("/v1/transit/sync/ticket-sales", post(sync_sale))
        .route("/v1/transit/sync/held", get(held_list))
        .route("/v1/transit/sync/held/{id}/accept", post(held_accept))
        .route("/v1/transit/sync/held/{id}/reject", post(held_reject))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(RecordedTenders(recorded_tenders)))
        .layer(Extension(Pepper(pepper)))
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
    /// A seat on a trip whose seats are numbered; none otherwise.
    #[serde(default)]
    seat: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBody {
    reason: String,
    /// The Owner or Manager clearing a disconnected till from another one.
    approver: Option<ApproverBody>,
}

fn refusal(headers: &HeaderMap, code: &str) -> Response {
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
        "receipt_not_found" => (StatusCode::NOT_FOUND, "no paid ticket sale has this number"),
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
        "session_not_makers" => (
            StatusCode::CONFLICT,
            "only a till session opened by the cashier who made this sale can take its cash",
        ),
        "till_in_another_branch" => (
            StatusCode::CONFLICT,
            "this till was in another branch when the sale was made; move it back to accept it",
        ),
        "maker_unclear" => (
            StatusCode::CONFLICT,
            "more than one cashier may have made this sale; say who did",
        ),
        "not_a_possible_maker" => (
            StatusCode::CONFLICT,
            "that person didn't have this till when the sale was made",
        ),
        "trip_departed" => (StatusCode::CONFLICT, "this trip has departed"),
        "trip_cancelled" => (StatusCode::CONFLICT, "this trip was cancelled"),
        "fare_not_set" => (
            StatusCode::CONFLICT,
            "no fare is in force for these stops on this route",
        ),
        "trip_full" => (StatusCode::CONFLICT, "not enough seats left on this trip"),
        "seat_invalid" => (StatusCode::BAD_REQUEST, "a seat is numbered 1 to 200"),
        "seat_required" => (
            StatusCode::BAD_REQUEST,
            "this trip's seats are numbered: give each ticket a seat",
        ),
        "seat_not_numbered" => (
            StatusCode::BAD_REQUEST,
            "this trip's seats aren't numbered: leave the seat out",
        ),
        "seat_out_of_range" => (
            StatusCode::BAD_REQUEST,
            "the trip has fewer seats than that",
        ),
        "seat_repeated" => (StatusCode::BAD_REQUEST, "a seat is taken once in a sale"),
        "seat_taken" => (StatusCode::CONFLICT, "another ticket holds that seat"),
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
        "sale_id_invalid" => (
            StatusCode::BAD_REQUEST,
            "the sale id is the UUID v7 the device made with the sale",
        ),
        "made_at_invalid" => (
            StatusCode::BAD_REQUEST,
            "the time the sale was made is in the future",
        ),
        "provisional_reference_invalid" => (
            StatusCode::BAD_REQUEST,
            "the provisional reference is P-, this till's code, - and the device's counter",
        ),
        "provisional_reference_taken" => (
            StatusCode::CONFLICT,
            "another sale of this device already holds this provisional reference",
        ),
        "sale_exists" => (
            StatusCode::CONFLICT,
            "a ticket sale with this id already exists here; reject this one",
        ),
        "owner_required" => (
            StatusCode::FORBIDDEN,
            "a Manager's own sale is for an Owner to decide",
        ),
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
        "held_sale_not_found" => (StatusCode::NOT_FOUND, "no such held ticket sale here"),
        "held_sale_not_open" => (
            StatusCode::CONFLICT,
            "this held ticket sale was already accepted or rejected",
        ),
        "self_review" => (
            StatusCode::FORBIDDEN,
            "the member who synced a sale can't review it; ask another Owner or Manager",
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
    let tickets: Result<Vec<TicketRequest>, _> = body
        .tickets
        .iter()
        .map(|t| {
            let leg = Leg::parse(t.origin, t.destination)?;
            let seat = t.seat.map(SeatNo::parse).transpose()?;
            Ok::<_, TransitError>(TicketRequest::new(leg, seat))
        })
        .collect();
    let tickets = match tickets {
        Ok(tickets) => tickets,
        Err(e) => return refusal(&headers, e.code()),
    };
    let created = db::create_ticket_sale(
        &pool,
        &cashier,
        request_id(&headers),
        body.sale_id,
        body.trip_id,
        tickets,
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
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<VoidBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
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
    let approver = body.approver.as_ref();
    let acting = acting(
        &pool,
        &pepper,
        caller,
        approver,
        &headers,
        "void_disconnected_ticket_sale",
        refusal,
    );
    let (command, voided) = match acting.await {
        Ok(Acting::Cashier(cashier)) => (
            "void_ticket_sale",
            db::void_ticket_sale(
                &pool,
                &cashier,
                key,
                request_id(&headers),
                sale_id,
                &body.reason,
            )
            .await,
        ),
        Ok(Acting::Elsewhere(by)) => (
            "void_disconnected_ticket_sale",
            db::void_disconnected_ticket_sale(
                &pool,
                by.decider(),
                key,
                request_id(&headers),
                sale_id,
                &body.reason,
            )
            .await,
        ),
        Err(response) => return *response,
    };
    command_response(&headers, command, sale_id, voided, StatusCode::OK)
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

/// `GET /v1/transit/receipts/{number}`: a paid ticket sale's receipt, for a
/// member with `sale.read`, or at a till for `sale.read` or the session's
/// opener (POS-08).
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
            db::read_ticket_receipt(&pool, SaleReader::Member(signed_in), &number).await
        }
        Reader::Terminal(cashier) => {
            db::read_ticket_receipt(&pool, SaleReader::Terminal(cashier), &number).await
        }
    };
    match found {
        Ok(Some(receipt)) => (StatusCode::OK, Json(receipt)).into_response(),
        Ok(None) => refusal(&headers, "receipt_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_ticket_receipt"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// `POST /v1/transit/receipts/{number}/reprints`: records a reprint at a
/// till (POS-09).
async fn reprint(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    const COMMAND_KEY: &str = "reprint_ticket_receipt";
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
        db::reprint_ticket_receipt(&pool, &cashier, key, request_id(&headers), &number).await;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineTicketBody {
    origin: i64,
    destination: i64,
    #[serde(default)]
    seat: Option<i64>,
    amount_minor: i64,
    boarded: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncBody {
    sale_id: Uuid,
    trip_id: Uuid,
    made_at_ms: i64,
    /// The session it was made in, as the app kept it with the sale.
    till_session_id: Option<Uuid>,
    provisional_reference: String,
    tickets: Vec<OfflineTicketBody>,
    currency: String,
    payable_minor: i64,
    cash_received_minor: i64,
    change_minor: i64,
}

/// `POST /v1/transit/sync/ticket-sales`: a cash ticket sale a device made
/// offline (V17). 201 with the paid sale, or 202 when it is held for review.
async fn sync_sale(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<SyncBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let amount = |minor: i64| cash_amount(minor, &body.currency);
    let (payable, received, change) = match (
        amount(body.payable_minor),
        amount(body.cash_received_minor),
        amount(body.change_minor),
    ) {
        (Ok(payable), Ok(received), Ok(change)) => (payable, received, change),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return refusal(&headers, e.code()),
    };
    let mut tickets = Vec::with_capacity(body.tickets.len());
    for t in &body.tickets {
        let leg = match Leg::parse(t.origin, t.destination) {
            Ok(leg) => leg,
            Err(e) => return refusal(&headers, e.code()),
        };
        let seat = match t.seat.map(SeatNo::parse).transpose() {
            Ok(seat) => seat,
            Err(e) => return refusal(&headers, e.code()),
        };
        tickets.push(db::OfflineTicket {
            leg,
            seat,
            amount_minor: t.amount_minor,
            boarded: t.boarded,
        });
    }
    let sale = db::OfflineTicketSale {
        sale_id: body.sale_id,
        trip_id: body.trip_id,
        tickets,
        made_at_ms: body.made_at_ms,
        provisional_ref: body.provisional_reference,
        till_session_id: body.till_session_id,
        figures: ClientFigures {
            payable,
            cash_received: received,
            change,
        },
    };
    let synced = db::sync_ticket_sale(&pool, &cashier, request_id(&headers), &sale).await;
    let status = match &synced {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            ..
        }) if result["status"] == "held_for_review" => StatusCode::ACCEPTED,
        _ => StatusCode::CREATED,
    };
    command_response(&headers, "sync_ticket_sale", sale.sale_id, synced, status)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeldQuery {
    status: Option<String>,
    cursor: Option<Uuid>,
    limit: Option<u16>,
}

/// `GET /v1/transit/sync/held`: the held ticket sales, newest first.
async fn held_list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<HeldQuery>, QueryRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    let status_ok = query
        .status
        .as_deref()
        .is_none_or(|s| matches!(s, "held" | "accepted" | "rejected"));
    if !(1..=PAGE_MAX).contains(&limit) || !status_ok {
        return invalid_request(&headers);
    }
    match db::list_held_ticket_sales(
        &pool,
        caller.as_sale_reader(),
        query.status.as_deref(),
        query.cursor,
        limit,
    )
    .await
    {
        Ok(page) => (
            StatusCode::OK,
            Json(serde_json::json!({ "held": page.held, "next_cursor": page.next_cursor })),
        )
            .into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "list_held_ticket_sales")
        }
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// Who made a held ticket sale, when that isn't clear, and at a till who
/// decides (optional body).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptBody {
    made_by_user_id: Option<Uuid>,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

/// Why a held ticket sale is rejected.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectBody {
    reason: String,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

/// `POST /v1/transit/sync/held/{id}/accept`: makes a held ticket sale a
/// paid sale (V17).
async fn held_accept(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Bytes,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Path(sale_id)) = id else {
        return refusal(&headers, "held_sale_not_found");
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    // No body at all is no decision; a body holds at least one.
    let (made_by, approver) = if body.is_empty() {
        (None, None)
    } else {
        match serde_json::from_slice::<AcceptBody>(&body) {
            Ok(AcceptBody {
                made_by_user_id: None,
                approver: None,
            })
            | Err(_) => return invalid_request(&headers),
            Ok(body) => (body.made_by_user_id, body.approver),
        }
    };
    let deciding = match deciding(
        &pool,
        &pepper,
        caller,
        approver.as_ref(),
        &headers,
        "accept_held_ticket_sale",
        refusal,
    )
    .await
    {
        Ok(deciding) => deciding,
        Err(response) => return *response,
    };
    let accepted = db::accept_held_ticket_sale(
        &pool,
        deciding.decider(),
        key,
        request_id(&headers),
        sale_id,
        made_by,
    )
    .await;
    command_response(
        &headers,
        "accept_held_ticket_sale",
        sale_id,
        accepted,
        StatusCode::OK,
    )
}

/// `POST /v1/transit/sync/held/{id}/reject`: rejects a held ticket sale with
/// a reason; it never becomes a sale (V17).
async fn held_reject(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RejectBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Path(sale_id)) = id else {
        return refusal(&headers, "held_sale_not_found");
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let deciding = match deciding(
        &pool,
        &pepper,
        caller,
        body.approver.as_ref(),
        &headers,
        "reject_held_ticket_sale",
        refusal,
    )
    .await
    {
        Ok(deciding) => deciding,
        Err(response) => return *response,
    };
    let rejected = db::reject_held_ticket_sale(
        &pool,
        deciding.decider(),
        key,
        request_id(&headers),
        sale_id,
        &body.reason,
    )
    .await;
    command_response(
        &headers,
        "reject_held_ticket_sale",
        sale_id,
        rejected,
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

    use crate::step_up::stepped_up;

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
            scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap(),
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

    /// A numbered ten-seat trip on the depot's route, departing an hour
    /// after its other trip; its id.
    async fn numbered_trip(depot: &Depot) -> Uuid {
        let trip = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
               numbered_seats, status, version, created_by_user_id, created_at) \
             SELECT $1, organization_id, route_id, departs_at + interval '1 hour', 10, true, \
               'scheduled', 1, created_by_user_id, now() \
             FROM retail.transit_trips WHERE id = $2",
        )
        .bind(trip)
        .bind(depot.trip)
        .execute(&mut conn)
        .await
        .unwrap();
        trip
    }

    fn seated(sale: Uuid, trip: Uuid, seats: &[Value]) -> Value {
        let tickets: Vec<Value> = seats
            .iter()
            .map(|seat| json!({ "origin": 1, "destination": 2, "seat": seat }))
            .collect();
        json!({ "sale_id": sale, "trip_id": trip, "tickets": tickets })
    }

    #[tokio::test]
    async fn v2_a_numbered_trips_tickets_take_seats_and_refusals_are_documented() {
        let router = router().await;
        let depot = transit(30_120).await;
        let trip = numbered_trip(&depot).await;
        let post = |body: Value| {
            let router = router.clone();
            let seller = depot.seller.clone();
            async move {
                send(
                    &router,
                    "POST",
                    "/v1/transit/ticket-sales",
                    Some(&seller),
                    None,
                    Some(body),
                )
                .await
            }
        };
        let sold = post(seated(Uuid::now_v7(), trip, &[json!(4), json!(5)])).await;
        assert_eq!(sold.status(), StatusCode::CREATED);
        let sold = json_body(sold).await;
        assert_eq!(sold["tickets"][0]["seat_no"], 4);
        assert_eq!(sold["tickets"][1]["seat_no"], 5);
        for (body, status, code) in [
            (
                seated(Uuid::now_v7(), trip, &[json!(0)]),
                StatusCode::BAD_REQUEST,
                "seat_invalid",
            ),
            (
                seated(Uuid::now_v7(), trip, &[Value::Null]),
                StatusCode::BAD_REQUEST,
                "seat_required",
            ),
            (
                seated(Uuid::now_v7(), trip, &[json!(11)]),
                StatusCode::BAD_REQUEST,
                "seat_out_of_range",
            ),
            (
                seated(Uuid::now_v7(), trip, &[json!(6), json!(6)]),
                StatusCode::BAD_REQUEST,
                "seat_repeated",
            ),
            (
                seated(Uuid::now_v7(), trip, &[json!(4)]),
                StatusCode::CONFLICT,
                "seat_taken",
            ),
            (
                seated(Uuid::now_v7(), depot.trip, &[json!(1)]),
                StatusCode::BAD_REQUEST,
                "seat_not_numbered",
            ),
        ] {
            assert_eq!(refusal(post(body).await, status).await, code);
        }
    }

    /// Sells one ticket from stop 1 to 2 and pays for it in cash; its
    /// receipt number.
    async fn paid_number(router: &Router, depot: &Depot) -> String {
        let sale = Uuid::now_v7();
        sell(router, &depot.seller, sale, depot.trip, &[(1, 2)]).await;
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
        json_body(paid).await["receipt_number"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn pos08_a_paid_ticket_sales_receipt_is_read_by_its_number() {
        let router = router().await;
        let depot = transit(30_090).await;
        let number = paid_number(&router, &depot).await;
        let uri = format!("/v1/transit/receipts/{number}");
        for bearer in [&depot.owner, &depot.host] {
            let read = send(&router, "GET", &uri, Some(bearer), None, None).await;
            assert_eq!(read.status(), StatusCode::OK);
            let receipt = json_body(read).await;
            assert_eq!(receipt["receipt_number"], number.as_str());
            assert_eq!(receipt["tickets"][0]["origin"], 1);
            assert_eq!(receipt["reprint_count"], 0);
        }
        // The seller didn't open the session: nothing to see. A Cashier's
        // member token has no sale.read.
        let theirs = send(&router, "GET", &uri, Some(&depot.seller), None, None).await;
        assert_eq!(
            refusal(theirs, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        let member = send(
            &router,
            "GET",
            &uri,
            Some(&depot.cashier_member),
            None,
            None,
        )
        .await;
        assert_eq!(
            refusal(member, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let unknown = send(
            &router,
            "GET",
            "/v1/transit/receipts/B01-T99-000001",
            Some(&depot.owner),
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
    async fn pos09_a_ticket_sales_receipt_is_reprinted_at_the_till() {
        let router = router().await;
        let depot = transit(30_100).await;
        let number = paid_number(&router, &depot).await;
        let uri = format!("/v1/transit/receipts/{number}/reprints");
        let same = key();
        let first = send(&router, "POST", &uri, Some(&depot.host), Some(&same), None).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["reprint"]["reprint_no"], 1);
        let again = send(&router, "POST", &uri, Some(&depot.host), Some(&same), None).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first, "a retry replays");

        let no_key = send(&router, "POST", &uri, Some(&depot.host), None, None).await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let seller = send(
            &router,
            "POST",
            &uri,
            Some(&depot.seller),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(seller, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let unknown = send(
            &router,
            "POST",
            "/v1/transit/receipts/B01-T99-000001/reprints",
            Some(&depot.host),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(unknown, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );
        // A member's own token is not a till.
        let member = send(
            &router,
            "POST",
            &uri,
            Some(&depot.owner),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(member, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn v2_ticket_receipts_are_refused_outside_transit() {
        let router = router().await;
        let shop = depot(30_110, Product::Retail).await;
        let read = send(
            &router,
            "GET",
            "/v1/transit/receipts/B01-T01-000001",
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
            "/v1/transit/receipts/B01-T01-000001/reprints",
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

    /// Slice 2c: a lost till's open ticket sale is voided from a manager's own
    /// phone, and only once they've confirmed it's them.
    #[tokio::test]
    async fn slice_2c_voiding_a_disconnected_tills_ticket_sale_needs_a_step_up() {
        let router = router().await;
        let depot = transit(30_700).await;
        let sale = Uuid::now_v7();
        let made = sell(&router, &depot.host, sale, depot.trip, &[(1, 2)]).await;
        assert_eq!(made.status(), StatusCode::CREATED);
        let uri = format!("/v1/transit/ticket-sales/{sale}/void");
        let void = async |key: &str| {
            let body = json!({ "reason": "till lost" });
            send(
                &router,
                "POST",
                &uri,
                Some(&depot.owner),
                Some(key),
                Some(body),
            )
            .await
        };
        sqlx::query(
            "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
             revoked_by_user_id = id, version = version + 1 WHERE organization_id = $1",
        )
        .bind(depot.org.as_uuid())
        .execute(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap();

        assert_eq!(
            refusal(void(&key()).await, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );
        let confirmed = key();
        let action = "void_disconnected_ticket_sale";
        stepped_up(&options().await, &depot.owner, action, &confirmed).await;
        let voided = void(&confirmed).await;
        assert_eq!(voided.status(), StatusCode::OK);
        let voided = json_body(voided).await;
        assert_eq!(voided["status"], "voided", "{voided}");
        assert_eq!(json_body(void(&confirmed).await).await, voided);
    }

    /// The depot's till code and the database's clock, in Unix milliseconds.
    async fn till_and_clock(org: OrganizationId) -> (String, i64) {
        sqlx::query_as(
            "SELECT code, (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
             FROM retail.tills WHERE organization_id = $1",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap()
    }

    /// A UUID v7 made at `ms`.
    fn id_at(ms: i64) -> Uuid {
        let random = Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff;
        Uuid::from_u128(
            (u128::try_from(ms).unwrap() << 80) | (0x7u128 << 76) | (0x2u128 << 62) | random,
        )
    }

    /// An offline sale made at `made` of one ticket from stop 1 to 2.
    fn offline_body(trip: Uuid, made: i64, reference: &str, amount: i64, boarded: bool) -> Value {
        json!({
            "sale_id": id_at(made),
            "trip_id": trip,
            "made_at_ms": made,
            "provisional_reference": reference,
            "tickets": [{ "origin": 1, "destination": 2, "amount_minor": amount, "boarded": boarded }],
            "currency": "ZMW",
            "payable_minor": amount,
            "cash_received_minor": amount,
            "change_minor": 0,
        })
    }

    async fn sync(router: &Router, bearer: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/transit/sync/ticket-sales",
            Some(bearer),
            None,
            Some(body),
        )
        .await
    }

    #[tokio::test]
    async fn v17_an_offline_ticket_sale_syncs_paid_or_held_and_a_manager_reviews_it() {
        let router = router().await;
        let depot = transit(30_300).await;
        let (code, now) = till_and_clock(depot.org).await;

        let clean = offline_body(depot.trip, now, &format!("P-{code}-1"), 15_000, true);
        let paid = sync(&router, &depot.host, clean.clone()).await;
        assert_eq!(paid.status(), StatusCode::CREATED);
        let paid = json_body(paid).await;
        assert_eq!(paid["status"], "paid", "{paid}");
        assert_eq!(paid["tickets"][0]["status"], "validated");
        let replay = sync(&router, &depot.host, clean).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(json_body(replay).await, paid, "a retry replays");

        let cheap = offline_body(depot.trip, now, &format!("P-{code}-2"), 12_000, false);
        let held = sync(&router, &depot.host, cheap.clone()).await;
        assert_eq!(held.status(), StatusCode::ACCEPTED);
        let held = json_body(held).await;
        assert_eq!(held["status"], "held_for_review", "{held}");
        assert_eq!(held["reasons"], json!(["fare_changed"]));
        let second = offline_body(depot.trip, now, &format!("P-{code}-3"), 11_000, false);
        assert_eq!(
            sync(&router, &depot.host, second.clone()).await.status(),
            StatusCode::ACCEPTED
        );

        // One that names a session nobody has is nobody's.
        let mut unknown = offline_body(depot.trip, now, &format!("P-{code}-9"), 15_000, false);
        unknown["till_session_id"] = json!(Uuid::now_v7());
        let unknown = sync(&router, &depot.host, unknown).await;
        assert_eq!(unknown.status(), StatusCode::ACCEPTED);
        let unknown = json_body(unknown).await;
        assert_eq!(unknown["reasons"], json!(["made_by_unverified"]));
        let reject = format!(
            "/v1/transit/sync/held/{}/reject",
            unknown["sale_id"].as_str().unwrap()
        );
        let body = json!({ "reason": "not ours" });
        let owner = Some(depot.owner.as_str());
        let unconfirmed = send(
            &router,
            "POST",
            &reject,
            owner,
            Some(&key()),
            Some(body.clone()),
        )
        .await;
        assert_eq!(
            refusal(unconfirmed, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );
        let reject_key = key();
        stepped_up(
            &options().await,
            &depot.owner,
            "reject_held_ticket_sale",
            &reject_key,
        )
        .await;
        let rejected = send(
            &router,
            "POST",
            &reject,
            owner,
            Some(&reject_key),
            Some(body),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::OK);

        let mut bad_ref = offline_body(depot.trip, now, "P-NOPE-1", 15_000, false);
        bad_ref["sale_id"] = json!(id_at(now));
        assert_eq!(
            refusal(
                sync(&router, &depot.host, bad_ref).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "provisional_reference_invalid"
        );
        let ahead = offline_body(
            depot.trip,
            now + 600_000,
            &format!("P-{code}-4"),
            15_000,
            false,
        );
        assert_eq!(
            refusal(
                sync(&router, &depot.host, ahead).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "made_at_invalid"
        );
        let mut nowhere = offline_body(depot.trip, now, &format!("P-{code}-5"), 15_000, false);
        nowhere["trip_id"] = json!(Uuid::now_v7());
        assert_eq!(
            refusal(
                sync(&router, &depot.host, nowhere).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "trip_not_found"
        );
        assert_eq!(
            sync(&router, &depot.host, json!({ "sale_id": Uuid::now_v7() }))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        let list = send(
            &router,
            "GET",
            "/v1/transit/sync/held?status=held&limit=1",
            Some(&depot.owner),
            None,
            None,
        )
        .await;
        assert_eq!(list.status(), StatusCode::OK);
        let list = json_body(list).await;
        assert_eq!(list["held"].as_array().unwrap().len(), 1);
        assert!(list["next_cursor"].is_string(), "{list}");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    "/v1/transit/sync/held",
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

        // Naming who made it (Mwapsam, 1 Jan 2027): only one who may have.
        let third = offline_body(depot.trip, now, &format!("P-{code}-6"), 11_000, false);
        assert_eq!(
            sync(&router, &depot.host, third.clone()).await.status(),
            StatusCode::ACCEPTED
        );
        let named = format!(
            "/v1/transit/sync/held/{}/accept",
            third["sale_id"].as_str().unwrap()
        );
        let maker = list["held"][0]["possible_maker_user_ids"][0].clone();
        let name = async |body: Value| {
            let (owner, key) = (Some(depot.owner.as_str()), key());
            stepped_up(
                &options().await,
                &depot.owner,
                "accept_held_ticket_sale",
                &key,
            )
            .await;
            send(&router, "POST", &named, owner, Some(&key), Some(body)).await
        };
        assert_eq!(
            refusal(name(json!({})).await, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let stranger = json!({ "made_by_user_id": Uuid::now_v7() });
        assert_eq!(
            refusal(name(stranger).await, StatusCode::CONFLICT).await,
            "not_a_possible_maker"
        );
        let accepted = name(json!({ "made_by_user_id": maker })).await;
        assert_eq!(accepted.status(), StatusCode::OK);

        let accept = format!(
            "/v1/transit/sync/held/{}/accept",
            cheap["sale_id"].as_str().unwrap()
        );
        assert_eq!(
            refusal(
                send(&router, "POST", &accept, Some(&depot.owner), None, None).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        let (owner, unconfirmed) = (Some(depot.owner.as_str()), key());
        // The refusal is stored, so a retry with the key answers the same.
        for _ in 0..2 {
            let answer = send(&router, "POST", &accept, owner, Some(&unconfirmed), None).await;
            assert_eq!(
                refusal(answer, StatusCode::FORBIDDEN).await,
                "step_up_required"
            );
        }
        let accept_key = key();
        stepped_up(
            &options().await,
            &depot.owner,
            "accept_held_ticket_sale",
            &accept_key,
        )
        .await;
        let accepted = send(
            &router,
            "POST",
            &accept,
            Some(&depot.owner),
            Some(&accept_key),
            None,
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted = json_body(accepted).await;
        assert_eq!(accepted["status"], "paid", "{accepted}");
        assert_eq!(accepted["total_minor"], 12_000);
        let replay = send(
            &router,
            "POST",
            &accept,
            Some(&depot.owner),
            Some(&accept_key),
            None,
        )
        .await;
        assert_eq!(json_body(replay).await, accepted, "a retry replays");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &accept,
                    Some(&depot.owner),
                    Some(&key()),
                    None
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "held_sale_not_open"
        );

        let reject = format!(
            "/v1/transit/sync/held/{}/reject",
            second["sale_id"].as_str().unwrap()
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &reject,
                    Some(&depot.owner),
                    Some(&key()),
                    Some(json!({ "reason": " " }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        let reject_key = key();
        stepped_up(
            &options().await,
            &depot.owner,
            "reject_held_ticket_sale",
            &reject_key,
        )
        .await;
        let rejected = send(
            &router,
            "POST",
            &reject,
            Some(&depot.owner),
            Some(&reject_key),
            Some(json!({ "reason": "duplicate" })),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::OK);
        assert_eq!(json_body(rejected).await["status"], "rejected");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/transit/sync/held/{}/accept", Uuid::now_v7()),
                    Some(&depot.owner),
                    Some(&key()),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "held_sale_not_found"
        );
    }

    #[tokio::test]
    async fn v2_offline_ticket_sales_are_refused_outside_transit() {
        let router = router().await;
        let depot = depot(30_320, Product::Retail).await;
        let (code, now) = till_and_clock(depot.org).await;
        let body = offline_body(depot.trip, now, &format!("P-{code}-1"), 15_000, false);
        assert_eq!(
            refusal(
                sync(&router, &depot.host, body).await,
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
                    "/v1/transit/sync/held",
                    Some(&depot.owner),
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
}
