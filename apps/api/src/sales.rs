//! Cash sales (04 §8.4; POS-02 to POS-06; POS-19, POS-20; CR-V20; V25; 05 §2).
//!
//! With the cashier token (POS requests):
//! - `POST /v1/sales`: create a sale open with its lines, keyed by the
//!   device's sale id; answers the server's payable amount.
//! - `POST /v1/sales/{id}/tenders`: tender it, in cash or as a payment the
//!   cashier records as made outside Scanpay. The tender that covers the
//!   sale completes it and issues its receipt number; an earlier one leaves
//!   it open. Anything but one cash tender for the whole amount needs the
//!   deployment's `POS_RECORDED_TENDERS` setting.
//! - `POST /v1/sales/{id}/void`: void it while open, with a reason; never
//!   once a recorded tender is on it.
//! - `POST /v1/sync/sales`: a cash sale the device made offline, synced
//!   whole in one request (POS-21, POS-23; V17, V28), keyed by its sale id.
//!   One that needs a person's decision is held, not refused (202).
//!
//! With a member's own token (POS-22; permission `sync.review`, Owner and
//! Manager): `GET /v1/sync/held` lists the held sales,
//! `POST /v1/sync/held/{id}/accept` and `/reject` decide one, and
//! `/resolve` settles one held as `sale_exists`.
//!
//! With the cashier token or a member's own token:
//! - `GET /v1/sales`: sale summaries, newest first, paged by cursor;
//!   `mine=true` keeps only the caller's own.
//! - `GET /v1/sales/{id}`: the sale, its lines, tender and receipt number.
//!
//! Every check runs inside the transaction; the organization comes from the
//! session, never the body (R-01). The handlers authenticate, then parse,
//! then call retail. Lines, amounts, reasons and bodies are never logged.

use axum::Extension;
use axum::{
    Json, Router,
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
    db::{self, OfflineLine, OfflineSale, SaleLineRequest, SaleQuery, SaleReader},
    domain::{
        offline::is_provisional_reference,
        sale::{
            ClientFigures, RecordedMethod, SaleRefusal, SaleState, TenderIntent, TenderKind,
            tender_reference,
        },
        till_session::cash_amount,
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
};

/// 200 lines with their ids; anything larger is refused before parsing.
const BODY_LIMIT: usize = 32 * 1024;
/// The sales list's page sizes (Proposed, 18 Dec 2026).
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;

/// Whether tenders other than one whole cash tender are accepted
/// (`POS_RECORDED_TENDERS`).
#[derive(Debug, Clone, Copy)]
struct RecordedTenders(bool);

pub fn routes(api: Api, recorded_tenders: bool, pepper: PinPepper) -> Router {
    Router::new()
        .route("/v1/sales", get(list).post(create))
        .route("/v1/sales/{id}", get(read))
        .route("/v1/sales/{id}/tenders", post(tender))
        .route("/v1/sales/{id}/void", post(void))
        .route("/v1/sync/sales", post(sync))
        .route("/v1/sync/held", get(held_list))
        .route("/v1/sync/held/{id}/accept", post(held_accept))
        .route("/v1/sync/held/{id}/reject", post(held_reject))
        .route("/v1/sync/held/{id}/resolve", post(held_resolve))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(Extension(RecordedTenders(recorded_tenders)))
        .layer(Extension(Pepper(pepper)))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineBody {
    product_id: Uuid,
    quantity: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    sale_id: Uuid,
    lines: Vec<LineBody>,
    /// The customer the sale is for (V24); none is a walk-in sale.
    customer_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfflineLineBody {
    product_id: Uuid,
    quantity: u32,
    unit_price_minor: i64,
}

/// A cash sale made offline. `made_at_ms` is when the device made it, in
/// Unix milliseconds; the figures are the cash ones the device showed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncBody {
    sale_id: Uuid,
    made_at_ms: i64,
    /// The session it was made in, as the app kept it with the sale.
    till_session_id: Option<Uuid>,
    provisional_reference: String,
    lines: Vec<OfflineLineBody>,
    currency: String,
    payable_minor: i64,
    cash_received_minor: i64,
    change_minor: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TenderBody {
    currency: String,
    payable_minor: i64,
    /// `cash` (the default) or `recorded_external`.
    origin: Option<String>,
    /// The part of the sale this tender covers; none means all that is left.
    amount_minor: Option<i64>,
    /// Cash tenders only.
    cash_received_minor: Option<i64>,
    change_minor: Option<i64>,
    /// Recorded tenders only.
    method: Option<String>,
    reference: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBody {
    reason: String,
    /// The Owner or Manager clearing a disconnected till from another one.
    approver: Option<ApproverBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
    till_session_id: Option<Uuid>,
    state: Option<String>,
    customer_id: Option<Uuid>,
    provisional_reference: Option<String>,
    mine: Option<bool>,
}

/// Every refusal of these endpoints, with its status and message.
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
        "product_not_enabled" => (
            StatusCode::FORBIDDEN,
            "this organization doesn't run Retail",
        ),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "empty_sale" => (StatusCode::BAD_REQUEST, "a sale needs at least one line"),
        "too_many_lines" => (StatusCode::BAD_REQUEST, "a sale has at most 200 lines"),
        "quantity_invalid" => (StatusCode::BAD_REQUEST, "each quantity is 1 to 9,999"),
        "sale_id_invalid" => (
            StatusCode::BAD_REQUEST,
            "the sale id must be a UUID v7 made within the last 10 minutes",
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
            "a sale with this id already exists here",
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
        "held_sale_not_found" => (StatusCode::NOT_FOUND, "no such held sale here"),
        "held_sale_not_open" => (
            StatusCode::CONFLICT,
            "this held sale was already accepted, rejected or resolved",
        ),
        "stock_decision_required" => (
            StatusCode::CONFLICT,
            "a stock count was recorded after this sale was made: say whether it already holds it, with a new Idempotency-Key",
        ),
        "not_a_collision" => (
            StatusCode::CONFLICT,
            "this sale was not held because its id is taken: accept or reject it",
        ),
        "not_same_transaction" => (
            StatusCode::CONFLICT,
            "the existing sale has other lines or another total than this one",
        ),
        "existing_sale_not_completed" => (
            StatusCode::CONFLICT,
            "only a paid sale can be a duplicate: reconcile an open one, or accept this as a new sale",
        ),
        "existing_sale_not_open" => (
            StatusCode::CONFLICT,
            "only an open sale can be reconciled: close this as a duplicate, or accept it as a new sale",
        ),
        "self_review" => (
            StatusCode::FORBIDDEN,
            "the member who synced a sale can't review it; ask another Owner or Manager",
        ),
        "amount_out_of_range" => (StatusCode::BAD_REQUEST, "the sale is over K10,000,000"),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the amounts are in another currency than the sale",
        ),
        "amount_negative" => (StatusCode::BAD_REQUEST, "an amount is never negative"),
        "unsupported_currency" => (StatusCode::BAD_REQUEST, "only ZMW is accepted"),
        "reason_required" => (StatusCode::BAD_REQUEST, "a void needs a reason"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a void reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a void reason can't contain control characters",
        ),
        "product_not_found" => (StatusCode::NOT_FOUND, "no such product here"),
        "customer_not_found" => (StatusCode::NOT_FOUND, "no such customer here"),
        "customer_erased" => (
            StatusCode::CONFLICT,
            "this customer record was erased and can't be named on a sale",
        ),
        "product_inactive" => (
            StatusCode::CONFLICT,
            "a product on the sale is not sold any more",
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
        "sale_not_found" => (StatusCode::NOT_FOUND, "no such sale here"),
        "sale_not_open" => (
            StatusCode::CONFLICT,
            "this sale is already completed or voided",
        ),
        "sale_has_tender" => (
            StatusCode::CONFLICT,
            "a tendered sale can't be voided; returns come in Phase 2",
        ),
        "total_mismatch" => (
            StatusCode::CONFLICT,
            "the payable amount differs from the server's; read the sale again",
        ),
        "change_mismatch" => (StatusCode::CONFLICT, "the change differs from the server's"),
        "underpaid" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the cash received is less than the amount of this tender",
        ),
        "amount_exceeds_remaining" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "this tender is more than what is left to pay on the sale",
        ),
        "tender_amount_invalid" => (
            StatusCode::BAD_REQUEST,
            "a tender amount must be more than zero",
        ),
        "too_many_tenders" => (StatusCode::CONFLICT, "a sale takes at most 10 tenders"),
        "method_invalid" => (
            StatusCode::BAD_REQUEST,
            "the method is mobile_money, card, bank_transfer or other",
        ),
        "reference_invalid" => (
            StatusCode::BAD_REQUEST,
            "a reference is 1 to 64 characters of plain text",
        ),
        "tender_kind_disabled" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "recorded and split tenders aren't enabled; send one cash tender for the whole amount",
        ),
        "sale_has_recorded_tender" => (
            StatusCode::CONFLICT,
            "a sale with a recorded tender can't be voided; complete it, or return the goods",
        ),
        "insufficient_cash" => (
            StatusCode::CONFLICT,
            "the till no longer holds the cash this sale took, so it can't be handed back",
        ),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this sale id or Idempotency-Key was used for a different request",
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

/// A command's result as a response, logged by command, sale and outcome
/// only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    sale_id: Uuid,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    let aggregate_id = sale_id.to_string();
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
    let lines: Vec<SaleLineRequest> = body
        .lines
        .iter()
        .map(|l| SaleLineRequest {
            product_id: l.product_id,
            quantity: l.quantity,
        })
        .collect();
    let created = db::create_sale_with_customer(
        &pool,
        &cashier,
        request_id(&headers),
        body.sale_id,
        &lines,
        body.customer_id,
    )
    .await;
    command_response(
        &headers,
        "create_sale",
        body.sale_id,
        created,
        StatusCode::CREATED,
    )
}

/// The tender the body asks for, or the response that refuses it before the
/// transaction: fields of the other origin are a malformed request, a bad
/// method, reference or amount has its own code.
#[allow(clippy::result_large_err)]
fn tender_intent(headers: &HeaderMap, body: &TenderBody) -> Result<TenderIntent, Response> {
    tender_intent_with(headers, body, refusal)
}

/// [`tender_intent`], answering refusals with `refusal`: a Restaurant bill's
/// tender takes the same body (V5).
#[allow(clippy::result_large_err)]
pub(crate) fn tender_intent_with(
    headers: &HeaderMap,
    body: &TenderBody,
    refusal: fn(&HeaderMap, &str) -> Response,
) -> Result<TenderIntent, Response> {
    let amount = |minor: i64| cash_amount(minor, &body.currency);
    let refuse_with = |code: &str| refusal(headers, code);
    let payable = amount(body.payable_minor).map_err(|e| refuse_with(e.code()))?;
    let part = match body.amount_minor {
        None => None,
        Some(minor) if minor <= 0 => {
            return Err(refuse_with(SaleRefusal::TenderAmountInvalid.code()));
        }
        Some(minor) => Some(amount(minor).map_err(|e| refuse_with(e.code()))?),
    };
    let kind = match body.origin.as_deref() {
        None | Some("cash") => {
            let (Some(received), Some(change), None, None) = (
                body.cash_received_minor,
                body.change_minor,
                &body.method,
                &body.reference,
            ) else {
                return Err(invalid_request(headers));
            };
            TenderKind::Cash {
                received: amount(received).map_err(|e| refuse_with(e.code()))?,
                change: amount(change).map_err(|e| refuse_with(e.code()))?,
            }
        }
        Some("recorded_external") => {
            if body.cash_received_minor.is_some() || body.change_minor.is_some() {
                return Err(invalid_request(headers));
            }
            let method = body
                .method
                .as_deref()
                .map_or(Err(SaleRefusal::MethodInvalid), RecordedMethod::parse)
                .map_err(|e| refuse_with(e.code()))?;
            let reference = body
                .reference
                .as_deref()
                .map(tender_reference)
                .transpose()
                .map_err(|e| refuse_with(e.code()))?;
            TenderKind::Recorded { method, reference }
        }
        Some(_) => return Err(invalid_request(headers)),
    };
    Ok(TenderIntent {
        payable,
        amount: part,
        kind,
    })
}

async fn tender(
    State(Api { pool, limits }): State<Api>,
    Extension(RecordedTenders(recorded_tenders)): Extension<RecordedTenders>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<TenderBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let intent = match tender_intent(&headers, &body) {
        Ok(intent) => intent,
        Err(response) => return response,
    };
    let tendered = db::record_tender(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        sale_id,
        intent,
        recorded_tenders,
    )
    .await;
    command_response(&headers, "tender_sale", sale_id, tendered, StatusCode::OK)
}

async fn sync(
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
    let (Ok(payable), Ok(received), Ok(change)) = (
        amount(body.payable_minor),
        amount(body.cash_received_minor),
        amount(body.change_minor),
    ) else {
        let code = amount(body.payable_minor)
            .and(amount(body.cash_received_minor))
            .and(amount(body.change_minor))
            .err()
            .map_or("amount_negative", |e| e.code());
        return refusal(&headers, code);
    };
    let sale = OfflineSale {
        sale_id: body.sale_id,
        lines: body
            .lines
            .iter()
            .map(|l| OfflineLine {
                product_id: l.product_id,
                quantity: l.quantity,
                unit_price_minor: l.unit_price_minor,
            })
            .collect(),
        made_at_ms: body.made_at_ms,
        provisional_ref: body.provisional_reference,
        figures: ClientFigures {
            payable,
            cash_received: received,
            change,
        },
        till_session_id: body.till_session_id,
    };
    let synced = db::sync_sale(&pool, &cashier, request_id(&headers), &sale).await;
    let status = match &synced {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            ..
        }) if result["status"] == "held_for_review" => StatusCode::ACCEPTED,
        _ => StatusCode::CREATED,
    };
    command_response(&headers, "sync_sale", sale.sale_id, synced, status)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeldQuery {
    status: Option<String>,
    cursor: Option<Uuid>,
    limit: Option<u16>,
    provisional_reference: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RejectBody {
    reason: String,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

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
    let reference_ok = query
        .provisional_reference
        .as_deref()
        .is_none_or(is_provisional_reference);
    if !(1..=PAGE_MAX).contains(&limit) || !status_ok || !reference_ok {
        return invalid_request(&headers);
    }
    match db::list_held_sales(
        &pool,
        caller.as_sale_reader(),
        query.status.as_deref(),
        query.cursor,
        limit,
        query.provisional_reference.as_deref(),
    )
    .await
    {
        Ok(page) => (
            StatusCode::OK,
            Json(serde_json::json!({ "held": page.held, "next_cursor": page.next_cursor })),
        )
            .into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_held_sales"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// What a reviewer says when accepting, if they must (optional body): whether
/// a count holds the sale, who made it, and at a till who decides.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptBody {
    stock: Option<String>,
    made_by_user_id: Option<Uuid>,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

async fn held_accept(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Bytes,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    // No body at all is no decision; a body holds at least one.
    let (stock, made_by, approver) = if body.is_empty() {
        (None, None, None)
    } else {
        let Ok(body) = serde_json::from_slice::<AcceptBody>(&body) else {
            return invalid_request(&headers);
        };
        let stock = body.stock.as_deref().map(db::StockDecision::parse);
        match (stock, body.made_by_user_id, body.approver) {
            (None, None, None) | (Some(None), ..) => return invalid_request(&headers),
            (stock, made_by, approver) => (stock.flatten(), made_by, approver),
        }
    };
    let deciding = match deciding(
        &pool,
        &pepper,
        caller,
        approver.as_ref(),
        &headers,
        "accept_held_sale",
        refusal,
    )
    .await
    {
        Ok(deciding) => deciding,
        Err(response) => return *response,
    };
    let accepted = db::accept_held_sale(
        &pool,
        deciding.decider(),
        key,
        request_id(&headers),
        sale_id,
        stock,
        made_by,
    )
    .await;
    command_response(
        &headers,
        "accept_held_sale",
        sale_id,
        accepted,
        StatusCode::OK,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveBody {
    resolution: String,
    reason: String,
    stock: Option<String>,
    made_by_user_id: Option<Uuid>,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

async fn held_resolve(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<ResolveBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Some(resolution) = db::Resolution::parse(&body.resolution) else {
        return invalid_request(&headers);
    };
    let stock = match body.stock.as_deref().map(db::StockDecision::parse) {
        None => None,
        Some(Some(decision)) => Some(decision),
        Some(None) => return invalid_request(&headers),
    };
    let deciding = match deciding(
        &pool,
        &pepper,
        caller,
        body.approver.as_ref(),
        &headers,
        "resolve_held_sale",
        refusal,
    )
    .await
    {
        Ok(deciding) => deciding,
        Err(response) => return *response,
    };
    let resolved = db::resolve_held_sale(
        &pool,
        deciding.decider(),
        key,
        request_id(&headers),
        sale_id,
        db::Resolve {
            resolution,
            reason: &body.reason,
            stock,
            made_by: body.made_by_user_id,
        },
    )
    .await;
    command_response(
        &headers,
        "resolve_held_sale",
        sale_id,
        resolved,
        StatusCode::OK,
    )
}

async fn held_reject(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<RejectBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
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
        "reject_held_sale",
        refusal,
    )
    .await
    {
        Ok(deciding) => deciding,
        Err(response) => return *response,
    };
    let rejected = db::reject_held_sale(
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
        "reject_held_sale",
        sale_id,
        rejected,
        StatusCode::OK,
    )
}

async fn void(
    State(Api { pool, limits }): State<Api>,
    Extension(Pepper(pepper)): Extension<Pepper>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<VoidBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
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
        "void_disconnected_sale",
        refusal,
    );
    let (command, voided) = match acting.await {
        Ok(Acting::Cashier(cashier)) => (
            "void_sale",
            db::void_sale(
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
            "void_disconnected_sale",
            db::void_disconnected_sale(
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

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let state = match query.state.as_deref() {
        None => None,
        Some("open") => Some(SaleState::Open),
        Some("completed") => Some(SaleState::Completed),
        Some("voided") => Some(SaleState::Voided),
        Some(_) => return invalid_request(&headers),
    };
    if !query
        .provisional_reference
        .as_deref()
        .is_none_or(is_provisional_reference)
    {
        return invalid_request(&headers);
    }
    let query = SaleQuery {
        after: query.cursor,
        limit,
        till_session_id: query.till_session_id,
        state,
        customer_id: query.customer_id,
        provisional_reference: query.provisional_reference,
        mine: query.mine.unwrap_or(false),
    };
    let page = match &reader {
        Reader::Member(signed_in) => {
            db::list_sales(&pool, SaleReader::Member(signed_in), query).await
        }
        Reader::Terminal(cashier) => {
            db::list_sales(&pool, SaleReader::Terminal(cashier), query).await
        }
    };
    match page {
        Ok(page) => (StatusCode::OK, Json(page)).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_sales"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let Ok(Path(sale_id)) = path else {
        return refusal(&headers, "sale_not_found");
    };
    let sale = match &reader {
        Reader::Member(signed_in) => {
            db::read_sale(&pool, SaleReader::Member(signed_in), sale_id).await
        }
        Reader::Terminal(cashier) => {
            db::read_sale(&pool, SaleReader::Terminal(cashier), sale_id).await
        }
    };
    match sale {
        Ok(Some(sale)) => (StatusCode::OK, Json(sale)).into_response(),
        Ok(None) => refusal(&headers, "sale_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_sale"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[cfg(test)]
mod tests {
    use scanpay_tx::authenticate_cashier;
    use sqlx::PgPool;

    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::{IdempotencyKey, OrganizationId};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    use super::*;
    use crate::pos::{self, PosState};

    use crate::step_up::stepped_up;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_sales_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    /// The sales routes, and the till session routes for closing, with
    /// recorded and split tenders off (the default).
    async fn router() -> Router {
        router_with(false).await
    }

    async fn router_with(recorded_tenders: bool) -> Router {
        let pool = pool().await;
        let pos = PosState::for_tests(pool.clone());
        crate::app(
            routes(
                crate::caller::Api::for_tests(pool),
                recorded_tenders,
                pepper(),
            )
            .merge(pos::routes(pos)),
        )
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
        seeded
    }

    struct Shop {
        org: OrganizationId,
        till: Uuid,
        soda: Uuid,
    }

    /// An organization founded by `owner`, a till and a K15 soda.
    async fn shop(owner: &SeededUser) -> Shop {
        let options = options().await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let till = testing::seed_till(&options, org).await;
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
        Shop { org, till, soda }
    }

    /// `who` at a new terminal of `till`: the cashier bearer.
    async fn at_till(who: &SeededUser, org: OrganizationId, till: Uuid) -> String {
        let options = options().await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        testing::seed_cashier_session(&options, who, org, device)
            .await
            .bearer
    }

    /// Makes a till session 100 hours old, so the offline sales a test made
    /// "hours ago" were made during it (V17). The session's own trigger
    /// refuses other updates, so this connection skips triggers.
    async fn backdate(session: Uuid) {
        let mut admin = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut admin)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE retail.till_sessions SET opened_at = opened_at - interval '100 hours' \
             WHERE id = $1",
        )
        .bind(session)
        .execute(&mut admin)
        .await
        .unwrap();
    }

    /// Opens a till session on `bearer`'s till.
    async fn open_till(bearer: &str) -> Uuid {
        let pool = pool().await;
        let token = bearer.trim_start_matches("Bearer ").parse().unwrap();
        let cashier = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        let key: IdempotencyKey = Uuid::now_v7().to_string().parse().unwrap();
        let opened = db::open_till_session(
            &pool,
            &cashier,
            key,
            "req",
            cashier.till_id(),
            cash_amount(0, "ZMW").unwrap(),
        )
        .await
        .unwrap();
        let Outcome::Succeeded(value) = opened.outcome else {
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
            .header("x-request-id", "req-sales")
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
        assert_eq!(body["request_id"], "req-sales", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn create_sale(router: &Router, bearer: &str, body: Value) -> Response<Body> {
        send(router, "POST", "/v1/sales", Some(bearer), None, Some(body)).await
    }

    fn one_soda(shop: &Shop, sale: Uuid, quantity: i64) -> Value {
        json!({ "sale_id": sale, "lines": [{ "product_id": shop.soda, "quantity": quantity }] })
    }

    async fn tender_sale(
        router: &Router,
        bearer: &str,
        key: &str,
        sale: Uuid,
        figures: (i64, i64, i64),
    ) -> Response<Body> {
        let (payable, received, change) = figures;
        send(
            router,
            "POST",
            &format!("/v1/sales/{sale}/tenders"),
            Some(bearer),
            Some(key),
            Some(json!({
                "currency": "ZMW",
                "payable_minor": payable,
                "cash_received_minor": received,
                "change_minor": change,
            })),
        )
        .await
    }

    async fn void_sale(
        router: &Router,
        bearer: &str,
        key: &str,
        sale: Uuid,
        reason: &str,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/sales/{sale}/void"),
            Some(bearer),
            Some(key),
            Some(json!({ "reason": reason })),
        )
        .await
    }

    /// POS-26 (review finding 4): an organization runs one product, so a
    /// Restaurant organization's till can't ring up a Retail sale.
    #[tokio::test]
    async fn pos_26_a_sale_is_refused_product_not_enabled_outside_retail() {
        let router = router().await;
        let owner = user(980).await;
        let shop = shop(&owner).await;
        testing::seed_product(
            &options().await,
            shop.org,
            scanpay_types::Product::Restaurant,
        )
        .await;
        let cashier_user = member(shop.org, 981, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;

        let sale = Uuid::now_v7();
        let response = create_sale(&router, &cashier, one_soda(&shop, sale, 1)).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let again = create_sale(&router, &cashier, one_soda(&shop, sale, 1)).await;
        assert_eq!(
            refusal(again, StatusCode::FORBIDDEN).await,
            "product_not_enabled",
            "stored under the sale id"
        );
    }

    #[tokio::test]
    async fn pos02_pos04_a_sale_is_created_open_then_tendered_with_a_receipt_number() {
        let router = router().await;
        let owner = user(1).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 2, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;

        let sale = Uuid::now_v7();
        let response = create_sale(&router, &cashier, one_soda(&shop, sale, 2)).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["state"], "open");
        assert_eq!(created["payable_minor"], 3_000);
        assert_eq!(created["receipt_number"], Value::Null);
        let replay = create_sale(&router, &cashier, one_soda(&shop, sale, 2)).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(json_body(replay).await, created);

        let k = key();
        let response = tender_sale(&router, &cashier, &k, sale, (3_000, 5_000, 2_000)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let done = json_body(response).await;
        assert_eq!(done["state"], "completed");
        assert!(
            done["receipt_number"]
                .as_str()
                .unwrap()
                .ends_with("-000001"),
            "{done}"
        );
        let replay = tender_sale(&router, &cashier, &k, sale, (3_000, 5_000, 2_000)).await;
        assert_eq!(json_body(replay).await, done);
        let other_body = tender_sale(&router, &cashier, &k, sale, (3_000, 3_000, 0)).await;
        assert_eq!(
            refusal(other_body, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let response = send(
            &router,
            "GET",
            &format!("/v1/sales/{sale}"),
            Some(&cashier),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, done);
    }

    #[tokio::test]
    async fn pos02_create_refusals() {
        let router = router().await;
        let owner = user(3).await;
        let shop = shop(&owner).await;
        let cashier = at_till(&owner, shop.org, shop.till).await;
        assert_eq!(
            refusal(
                create_sale(&router, &cashier, one_soda(&shop, Uuid::now_v7(), 1)).await,
                StatusCode::CONFLICT
            )
            .await,
            "session_closed"
        );
        open_till(&cashier).await;

        let sale = Uuid::now_v7();
        let cases = [
            (
                json!({ "sale_id": sale, "lines": [] }),
                StatusCode::BAD_REQUEST,
                "empty_sale",
            ),
            (
                one_soda(&shop, sale, 0),
                StatusCode::BAD_REQUEST,
                "quantity_invalid",
            ),
            (
                json!({ "sale_id": sale, "lines": vec![json!({ "product_id": shop.soda, "quantity": 1 }); 201] }),
                StatusCode::BAD_REQUEST,
                "too_many_lines",
            ),
            (
                json!({ "sale_id": "0193b3a0-0000-4000-8000-000000000001", "lines": [{ "product_id": shop.soda, "quantity": 1 }] }),
                StatusCode::BAD_REQUEST,
                "sale_id_invalid",
            ),
            (
                json!({ "sale_id": Uuid::now_v7(), "lines": [{ "product_id": Uuid::now_v7(), "quantity": 1 }] }),
                StatusCode::NOT_FOUND,
                "product_not_found",
            ),
            (
                one_soda(&shop, Uuid::now_v7(), -1),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                json!({ "sale_id": Uuid::now_v7(), "lines": [], "total": 1 }),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ];
        for (body, status, code) in cases {
            assert_eq!(
                refusal(create_sale(&router, &cashier, body).await, status).await,
                code
            );
        }

        succeeded_sale(&router, &cashier, one_soda(&shop, sale, 1)).await;
        assert_eq!(
            refusal(
                create_sale(&router, &cashier, one_soda(&shop, sale, 2)).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        let member_token = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        assert_eq!(
            create_sale(&router, &member_token, one_soda(&shop, Uuid::now_v7(), 1))
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "a member's own token is not a cashier token"
        );
    }

    async fn succeeded_sale(router: &Router, bearer: &str, body: Value) -> Value {
        let response = create_sale(router, bearer, body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await
    }

    #[tokio::test]
    async fn pos04_tender_refusals() {
        let router = router().await;
        let owner = user(4).await;
        let shop = shop(&owner).await;
        let cashier = at_till(&owner, shop.org, shop.till).await;
        open_till(&cashier).await;
        let sale = Uuid::now_v7();
        succeeded_sale(&router, &cashier, one_soda(&shop, sale, 2)).await;

        for (figures, status, code) in [
            (
                (2_000, 5_000, 3_000),
                StatusCode::CONFLICT,
                "total_mismatch",
            ),
            (
                (3_000, 5_000, 1_000),
                StatusCode::CONFLICT,
                "change_mismatch",
            ),
            (
                (3_000, 2_000, 0),
                StatusCode::UNPROCESSABLE_ENTITY,
                "underpaid",
            ),
            ((3_000, -1, 0), StatusCode::BAD_REQUEST, "amount_negative"),
        ] {
            let response = tender_sale(&router, &cashier, &key(), sale, figures).await;
            assert_eq!(refusal(response, status).await, code);
        }
        let no_key = send(
            &router,
            "POST",
            &format!("/v1/sales/{sale}/tenders"),
            Some(&cashier),
            None,
            Some(json!({ "currency": "ZMW", "payable_minor": 3000, "cash_received_minor": 3000, "change_minor": 0 })),
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let unknown =
            tender_sale(&router, &cashier, &key(), Uuid::now_v7(), (3_000, 3_000, 0)).await;
        assert_eq!(
            refusal(unknown, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );

        let takeover_user = member(shop.org, 5, "manager").await;
        let takeover = at_till(&takeover_user, shop.org, shop.till).await;
        let response = tender_sale(&router, &takeover, &key(), sale, (3_000, 3_000, 0)).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );

        let ok = tender_sale(&router, &cashier, &key(), sale, (3_000, 3_000, 0)).await;
        assert_eq!(ok.status(), StatusCode::OK);
        let again = tender_sale(&router, &cashier, &key(), sale, (3_000, 3_000, 0)).await;
        assert_eq!(refusal(again, StatusCode::CONFLICT).await, "sale_not_open");
    }

    #[tokio::test]
    async fn cr_v20_void_and_the_till_session_close_that_waits_for_open_sales() {
        let router = router().await;
        let owner = user(6).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 7, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let session = open_till(&cashier).await;
        let sale = Uuid::now_v7();
        succeeded_sale(&router, &cashier, one_soda(&shop, sale, 1)).await;

        let close = |counted: i64| {
            let router = router.clone();
            let cashier = cashier.clone();
            async move {
                send(
                    &router,
                    "POST",
                    &format!("/v1/till-sessions/{session}/close"),
                    Some(&cashier),
                    Some(&key()),
                    Some(json!({ "currency": "ZMW", "counted_cash_minor": counted })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(close(0).await, StatusCode::CONFLICT).await,
            "open_sales_remain"
        );

        let other_user = member(shop.org, 8, "cashier").await;
        let other = at_till(&other_user, shop.org, shop.till).await;
        let response = void_sale(&router, &other, &key(), sale, "not mine").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        for (reason, code) in [("  ", "reason_required"), ("a\u{7}b", "reason_invalid")] {
            let response = void_sale(&router, &cashier, &key(), sale, reason).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        let long = "x".repeat(201);
        let response = void_sale(&router, &cashier, &key(), sale, &long).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "reason_too_long"
        );

        let k = key();
        let response = void_sale(&router, &cashier, &k, sale, "customer left").await;
        assert_eq!(response.status(), StatusCode::OK);
        let voided = json_body(response).await;
        assert_eq!(voided["state"], "voided");
        let replay = void_sale(&router, &cashier, &k, sale, "customer left").await;
        assert_eq!(json_body(replay).await, voided);
        let other_body = void_sale(&router, &cashier, &k, sale, "other").await;
        assert_eq!(
            refusal(other_body, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let again = void_sale(&router, &cashier, &key(), sale, "again").await;
        assert_eq!(refusal(again, StatusCode::CONFLICT).await, "sale_not_open");

        let done = Uuid::now_v7();
        succeeded_sale(&router, &cashier, one_soda(&shop, done, 1)).await;
        let ok = tender_sale(&router, &cashier, &key(), done, (1_500, 1_500, 0)).await;
        assert_eq!(ok.status(), StatusCode::OK);
        let late = void_sale(&router, &cashier, &key(), done, "late").await;
        assert_eq!(refusal(late, StatusCode::CONFLICT).await, "sale_has_tender");

        assert_eq!(close(1_500).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn r8_and_dec31_who_reads_a_sale() {
        let router = router().await;
        let (owner_a, owner_b) = (user(9).await, user(10).await);
        let (a, b) = (shop(&owner_a).await, shop(&owner_b).await);
        let cashier_user = member(a.org, 11, "cashier").await;
        let viewer = member(a.org, 12, "viewer").await;
        let cashier = at_till(&cashier_user, a.org, a.till).await;
        open_till(&cashier).await;
        let sale = Uuid::now_v7();
        succeeded_sale(&router, &cashier, one_soda(&a, sale, 1)).await;
        let get = |bearer: String| {
            let router = router.clone();
            async move {
                send(
                    &router,
                    "GET",
                    &format!("/v1/sales/{sale}"),
                    Some(&bearer),
                    None,
                    None,
                )
                .await
            }
        };

        let viewer_token = testing::seed_bound_bearer(&options().await, &viewer, a.org).await;
        assert_eq!(get(viewer_token).await.status(), StatusCode::OK);
        let cashier_token =
            testing::seed_bound_bearer(&options().await, &cashier_user, a.org).await;
        assert_eq!(
            refusal(get(cashier_token).await, StatusCode::FORBIDDEN).await,
            "not_permitted",
            "a cashier reads sales at their till"
        );
        let owner_b_token = testing::seed_bound_bearer(&options().await, &owner_b, b.org).await;
        assert_eq!(
            refusal(get(owner_b_token).await, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );
        let cashier_b = at_till(&owner_b, b.org, b.till).await;
        open_till(&cashier_b).await;
        let response = tender_sale(&router, &cashier_b, &key(), sale, (1_500, 1_500, 0)).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );
        let response = void_sale(&router, &cashier_b, &key(), sale, "not ours").await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );
        assert_eq!(
            get("Bearer nonsense".to_owned()).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn the_sales_list_pages_filters_and_keeps_to_the_reader() {
        let router = router().await;
        let owner = user(13).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 14, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let session = open_till(&cashier).await;
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
        succeeded_sale(&router, &cashier, one_soda(&shop, first, 1)).await;
        let ok = tender_sale(&router, &cashier, &key(), first, (1_500, 1_500, 0)).await;
        assert_eq!(ok.status(), StatusCode::OK);
        succeeded_sale(&router, &cashier, one_soda(&shop, second, 1)).await;
        let list = |bearer: String, query: &'static str| {
            let router = router.clone();
            async move {
                send(
                    &router,
                    "GET",
                    &format!("/v1/sales{query}"),
                    Some(&bearer),
                    None,
                    None,
                )
                .await
            }
        };
        let ids = |page: &Value| -> Vec<String> {
            page["sales"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["sale_id"].as_str().unwrap().to_owned())
                .collect()
        };

        let owner_token = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        let response = list(owner_token.clone(), "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let all = json_body(response).await;
        assert_eq!(ids(&all), [second.to_string(), first.to_string()]);
        assert_eq!(all["next_cursor"], Value::Null);
        assert_eq!(all["sales"][1]["state"], "completed");
        assert!(all["sales"][1]["receipt_number"].is_string());

        let page = json_body(list(owner_token.clone(), "?limit=1").await).await;
        assert_eq!(ids(&page), [second.to_string()]);
        assert_eq!(page["next_cursor"], second.to_string());
        let rest = send(
            &router,
            "GET",
            &format!("/v1/sales?limit=1&cursor={second}"),
            Some(&owner_token),
            None,
            None,
        )
        .await;
        let rest = json_body(rest).await;
        assert_eq!(ids(&rest), [first.to_string()]);
        assert_eq!(rest["next_cursor"], Value::Null);

        let open = json_body(list(owner_token.clone(), "?state=open").await).await;
        assert_eq!(ids(&open), [second.to_string()]);
        let by_session = send(
            &router,
            "GET",
            &format!("/v1/sales?till_session_id={session}&state=completed"),
            Some(&owner_token),
            None,
            None,
        )
        .await;
        assert_eq!(ids(&json_body(by_session).await), [first.to_string()]);

        for query in [
            "?limit=0",
            "?limit=201",
            "?limit=x",
            "?cursor=nope",
            "?state=paid",
            "?till_session_id=nope",
            "?other=1",
        ] {
            assert_eq!(
                refusal(
                    list(owner_token.clone(), query).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{query}"
            );
        }

        let at_terminal = json_body(list(cashier.clone(), "").await).await;
        assert_eq!(at_terminal["sales"].as_array().unwrap().len(), 2);
        let cashier_token =
            testing::seed_bound_bearer(&options().await, &cashier_user, shop.org).await;
        assert_eq!(
            refusal(list(cashier_token, "").await, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let owner_b = user(15).await;
        let b = self::shop(&owner_b).await;
        let owner_b_token = testing::seed_bound_bearer(&options().await, &owner_b, b.org).await;
        let theirs = json_body(list(owner_b_token, "").await).await;
        assert_eq!(theirs["sales"], json!([]));
        assert_eq!(
            list("Bearer nonsense".to_owned(), "").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    /// The sales and receipt routes together, for who reads what.
    async fn reading_router() -> Router {
        let api = || async { crate::caller::Api::for_tests(pool().await) };
        crate::app(routes(api().await, false, pepper()).merge(crate::receipts::routes(api().await)))
    }

    /// A page of `GET /v1/sales` as its sale ids, newest first, and cursor.
    async fn listed(router: &Router, bearer: &str, query: &str) -> (Vec<Uuid>, Option<Uuid>) {
        let uri = format!("/v1/sales{query}");
        let response = send(router, "GET", &uri, Some(bearer), None, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        let page = json_body(response).await;
        let uuid = |v: &Value| v.as_str().map(|s| s.parse().unwrap());
        let sales = page["sales"].as_array().unwrap();
        let ids = sales.iter().map(|s| uuid(&s["sale_id"]).unwrap());
        (ids.collect(), uuid(&page["next_cursor"]))
    }

    /// A drawer two cashiers sold on.
    struct SharedDrawer {
        shop: Shop,
        owner: SeededUser,
        /// Opened the drawer, and made the sale `ann_sale`.
        ann: String,
        ann_session: Uuid,
        ann_sale: Uuid,
        /// Made `ben_sales` (oldest first) on Ann's drawer.
        ben_user: SeededUser,
        ben: String,
        ben_sales: [Uuid; 2],
    }

    /// Ann opens a till and sells, two of them offline. Those two are then
    /// recorded as made by Ben, as a held sale accepted onto her session was
    /// before 1 Jan 2027; nothing makes one now (`session_not_makers`).
    async fn shared_drawer(router: &Router, n: u32) -> SharedDrawer {
        let owner = user(n).await;
        let shop = shop(&owner).await;
        let ann_user = member(shop.org, n + 1, "cashier").await;
        let ben_user = member(shop.org, n + 2, "cashier").await;
        let ann = at_till(&ann_user, shop.org, shop.till).await;
        let ann_session = open_till(&ann).await;
        let ann_sale = Uuid::now_v7();
        succeeded_sale(router, &ann, one_soda(&shop, ann_sale, 1)).await;
        let paid = tender_sale(router, &ann, &key(), ann_sale, (1_500, 1_500, 0)).await;
        assert_eq!(paid.status(), StatusCode::OK);

        let ben = at_till(&ben_user, shop.org, shop.till).await;
        let code = till_code(shop.till).await;
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut conn)
            .await
            .unwrap();
        let mut ben_sales = [Uuid::nil(); 2];
        for (counter, slot) in (1..).zip(&mut ben_sales) {
            let made = now_ms();
            let sale = id_at(made);
            let mut body = offline_body(sale, made, &format!("P-{code}-{counter:06}"), 1_500);
            body["lines"][0]["product_id"] = json!(shop.soda);
            let synced = sync_sale(router, Some(&ann), body).await;
            assert_eq!(synced.status(), StatusCode::CREATED);
            sqlx::query("UPDATE retail.pos_sales SET created_by_user_id = $2 WHERE id = $1")
                .bind(sale)
                .bind(ben_user.user_id)
                .execute(&mut conn)
                .await
                .unwrap();
            *slot = sale;
        }
        SharedDrawer {
            shop,
            owner,
            ann,
            ann_session,
            ann_sale,
            ben_user,
            ben,
            ben_sales,
        }
    }

    #[tokio::test]
    async fn slice_2c_a_cashier_sees_their_own_sales_on_a_colleagues_drawer() {
        let router = reading_router().await;
        let drawer = shared_drawer(&router, 700).await;
        let [first, second] = drawer.ben_sales;
        let receipt_of = |bearer: String, sale: Uuid| {
            let (router, owner) = (router.clone(), &drawer.owner);
            let org = drawer.shop.org;
            async move {
                let owner = testing::seed_bound_bearer(&options().await, owner, org).await;
                let uri = format!("/v1/sales/{sale}");
                let sale = json_body(send(&router, "GET", &uri, Some(&owner), None, None).await);
                let number = sale.await["receipt_number"].as_str().unwrap().to_owned();
                let uri = format!("/v1/receipts/{number}");
                let read = send(&router, "GET", &uri, Some(&bearer), None, None).await;
                let uri = format!("/v1/receipts/{number}/reprints");
                let reprint = send(&router, "POST", &uri, Some(&bearer), Some(&key()), None).await;
                (read, reprint)
            }
        };
        let read = async |bearer: &str, sale: Uuid| {
            let uri = format!("/v1/sales/{sale}");
            send(&router, "GET", &uri, Some(bearer), None, None).await
        };

        // Ben: his own two, not Ann's.
        assert_eq!(
            listed(&router, &drawer.ben, "").await,
            (vec![second, first], None)
        );
        assert_eq!(read(&drawer.ben, first).await.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                read(&drawer.ben, drawer.ann_sale).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "sale_not_found"
        );
        let (own, reprint) = receipt_of(drawer.ben.clone(), first).await;
        assert_eq!(own.status(), StatusCode::OK);
        assert_eq!(
            refusal(reprint, StatusCode::FORBIDDEN).await,
            "not_permitted",
            "read, not reprinted (Mwapsam, 1 Jan 2027)"
        );
        let (anns, _) = receipt_of(drawer.ben.clone(), drawer.ann_sale).await;
        assert_eq!(
            refusal(anns, StatusCode::NOT_FOUND).await,
            "receipt_not_found"
        );

        // Nor does he sell on it: only its opener does (Mwapsam, 1 Jan 2027).
        let body = one_soda(&drawer.shop, Uuid::now_v7(), 1);
        let sold = send(
            &router,
            "POST",
            "/v1/sales",
            Some(&drawer.ben),
            None,
            Some(body),
        )
        .await;
        assert_eq!(refusal(sold, StatusCode::FORBIDDEN).await, "not_permitted");

        // Ann opened the drawer: every sale on it, as before.
        assert_eq!(
            listed(&router, &drawer.ann, "").await.0,
            [second, first, drawer.ann_sale]
        );
        assert_eq!(read(&drawer.ann, first).await.status(), StatusCode::OK);
        let (bens, _) = receipt_of(drawer.ann.clone(), first).await;
        assert_eq!(bens.status(), StatusCode::OK);

        // A third cashier, who made none and opened nothing, sees nothing.
        let cat_user = member(drawer.shop.org, 703, "cashier").await;
        let cat = at_till(&cat_user, drawer.shop.org, drawer.shop.till).await;
        assert_eq!(listed(&router, &cat, "").await, (vec![], None));
        assert_eq!(
            refusal(read(&cat, first).await, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );

        // Ben's own sales follow him to another till of the organization.
        let options = options().await;
        let other_till = testing::seed_till(&options, drawer.shop.org).await;
        let ben_elsewhere = at_till(&drawer.ben_user, drawer.shop.org, other_till).await;
        open_till(&ben_elsewhere).await;
        let there = Uuid::now_v7();
        succeeded_sale(&router, &ben_elsewhere, one_soda(&drawer.shop, there, 1)).await;
        assert_eq!(
            listed(&router, &ben_elsewhere, "").await.0,
            [there, second, first]
        );

        // His own phone is no till: that still needs `sale.read`.
        let phone = testing::seed_bound_bearer(&options, &drawer.ben_user, drawer.shop.org).await;
        assert_eq!(
            refusal(read(&phone, first).await, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
    }

    #[tokio::test]
    async fn slice_2c_mine_lists_only_the_callers_sales_with_every_other_filter() {
        let router = reading_router().await;
        let drawer = shared_drawer(&router, 710).await;
        let [first, second] = drawer.ben_sales;
        let (ann, ben) = (&drawer.ann, &drawer.ben);

        assert_eq!(
            listed(&router, ann, "?mine=true").await.0,
            [drawer.ann_sale]
        );
        assert_eq!(listed(&router, ben, "?mine=true").await.0, [second, first]);
        assert_eq!(
            listed(&router, ann, "?mine=false").await.0,
            [second, first, drawer.ann_sale],
            "false is the same as leaving it out"
        );

        // Across pages, and with the other filters.
        let (page, cursor) = listed(&router, ben, "?mine=true&limit=1").await;
        assert_eq!((page, cursor), (vec![second], Some(second)));
        let next = format!("?mine=true&limit=1&cursor={second}");
        assert_eq!(listed(&router, ben, &next).await, (vec![first], None));
        let session = drawer.ann_session;
        let on_the_drawer = format!("?mine=true&state=completed&till_session_id={session}");
        assert_eq!(
            listed(&router, ben, &on_the_drawer).await.0,
            [second, first]
        );
        assert!(
            listed(&router, ben, "?mine=true&state=open")
                .await
                .0
                .is_empty()
        );
        let code = till_code(drawer.shop.till).await;
        let by_reference = format!("?mine=true&provisional_reference=P-{code}-000001");
        assert_eq!(listed(&router, ben, &by_reference).await.0, [first]);
        assert!(listed(&router, ann, &by_reference).await.0.is_empty());

        // `sale.read` sees every sale without it, and its own with it, at a
        // till and on a phone.
        let owner = &drawer.owner;
        let phone = testing::seed_bound_bearer(&options().await, owner, drawer.shop.org).await;
        let till = at_till(owner, drawer.shop.org, drawer.shop.till).await;
        for bearer in [&phone, &till] {
            assert_eq!(
                listed(&router, bearer, "").await.0,
                [second, first, drawer.ann_sale]
            );
            assert!(listed(&router, bearer, "?mine=true").await.0.is_empty());
        }

        for query in ["?mine=yes", "?mine=", "?mine=1"] {
            let uri = format!("/v1/sales{query}");
            let response = send(&router, "GET", &uri, Some(ben), None, None).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{query}"
            );
        }
    }

    #[tokio::test]
    async fn r8_slice_2c_own_sales_stay_inside_the_organization() {
        let router = reading_router().await;
        let drawer = shared_drawer(&router, 720).await;
        // Ben also works as a cashier for another business.
        let other_owner = user(723).await;
        let other = shop(&other_owner).await;
        testing::seed_member(
            &options().await,
            other.org,
            drawer.ben_user.user_id,
            "cashier",
            "active",
        )
        .await;
        let ben_there = at_till(&drawer.ben_user, other.org, other.till).await;
        for query in ["", "?mine=true"] {
            assert!(listed(&router, &ben_there, query).await.0.is_empty());
        }
        let uri = format!("/v1/sales/{}", drawer.ben_sales[0]);
        let response = send(&router, "GET", &uri, Some(&ben_there), None, None).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );
    }

    /// A tender body for the V25 tests: only the fields given are sent.
    async fn tender_body(
        router: &Router,
        bearer: &str,
        key: &str,
        sale: Uuid,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/sales/{sale}/tenders"),
            Some(bearer),
            Some(key),
            Some(body),
        )
        .await
    }

    fn recorded(amount: Option<i64>, payable: i64) -> Value {
        let mut body = json!({
            "currency": "ZMW", "payable_minor": payable, "origin": "recorded_external",
            "method": "mobile_money", "reference": "MM-4471",
        });
        if let Some(amount) = amount {
            body["amount_minor"] = json!(amount);
        }
        body
    }

    /// A cashier at an open till with a K30 sale (two sodas).
    async fn sale_of_two_sodas(router: &Router, n: u32) -> (String, Uuid) {
        let owner = user(n).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, n + 1, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;
        let sale = Uuid::now_v7();
        succeeded_sale(router, &cashier, one_soda(&shop, sale, 2)).await;
        (cashier, sale)
    }

    #[tokio::test]
    async fn pos20_v25_a_sale_takes_a_recorded_tender_then_cash_and_completes_on_the_last() {
        let router = router_with(true).await;
        let (cashier, sale) = sale_of_two_sodas(&router, 30).await;

        let k1 = key();
        let first = tender_body(&router, &cashier, &k1, sale, recorded(Some(1_000), 3_000)).await;
        assert_eq!(first.status(), StatusCode::OK);
        let first = json_body(first).await;
        assert_eq!(first["state"], "open");
        assert_eq!(first["paid_minor"], 1_000);
        assert_eq!(first["remaining_minor"], 2_000);
        assert_eq!(first["receipt_number"], Value::Null);
        assert_eq!(first["tenders"][0]["origin"], "recorded_external");
        assert_eq!(first["tenders"][0]["label"], "recorded_by_cashier");
        assert_eq!(first["tenders"][0]["method"], "mobile_money");
        assert_eq!(first["tenders"][0]["reference"], "MM-4471");
        // A retry with the same key and body returns the stored answer.
        let again = tender_body(&router, &cashier, &k1, sale, recorded(Some(1_000), 3_000)).await;
        assert_eq!(json_body(again).await, first);
        // The same key with another amount is another request.
        let changed = tender_body(&router, &cashier, &k1, sale, recorded(Some(1_500), 3_000)).await;
        assert_eq!(
            refusal(changed, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        // The K20 left in cash: K50 given, K30 change.
        let last = tender_body(
            &router,
            &cashier,
            &key(),
            sale,
            json!({ "currency": "ZMW", "payable_minor": 3_000, "cash_received_minor": 5_000,
                    "change_minor": 3_000 }),
        )
        .await;
        assert_eq!(last.status(), StatusCode::OK);
        let last = json_body(last).await;
        assert_eq!(last["state"], "completed");
        assert_eq!(last["paid_minor"], 3_000);
        assert_eq!(last["remaining_minor"], 0);
        assert!(last["receipt_number"].is_string());
        assert_eq!(last["tenders"].as_array().unwrap().len(), 2);
        assert_eq!(last["tenders"][1]["origin"], "cash");
        assert_eq!(last["tenders"][1]["amount_minor"], 2_000);
        assert_eq!(
            last["tender"],
            Value::Null,
            "no one tender for a split sale"
        );

        let read = send(
            &router,
            "GET",
            &format!("/v1/sales/{sale}"),
            Some(&cashier),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(read).await, last);
    }

    #[tokio::test]
    async fn v25_tender_refusals_and_validation() {
        let router = router_with(true).await;
        let (cashier, sale) = sale_of_two_sodas(&router, 32).await;
        let cash = |extra: Value| {
            let mut body = json!({ "currency": "ZMW", "payable_minor": 3_000,
                                   "cash_received_minor": 3_000, "change_minor": 0 });
            for (field, value) in extra.as_object().unwrap() {
                body[field] = value.clone();
            }
            body
        };
        let without = |body: Value, field: &str| {
            let mut body = body;
            body.as_object_mut().unwrap().remove(field);
            body
        };
        let cases = [
            // Fields that belong to the other origin.
            (
                cash(json!({ "method": "card" })),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                cash(json!({ "reference": "x" })),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                cash(json!({ "origin": "provider" })),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                without(cash(json!({})), "cash_received_minor"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                {
                    let mut body = recorded(None, 3_000);
                    body["cash_received_minor"] = json!(3_000);
                    body
                },
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                {
                    let mut body = recorded(None, 3_000);
                    body["change_minor"] = json!(0);
                    body
                },
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                without(recorded(None, 3_000), "method"),
                StatusCode::BAD_REQUEST,
                "method_invalid",
            ),
            (
                {
                    let mut body = recorded(None, 3_000);
                    body["method"] = json!("cash");
                    body
                },
                StatusCode::BAD_REQUEST,
                "method_invalid",
            ),
            (
                {
                    let mut body = recorded(None, 3_000);
                    body["reference"] = json!("a\nb");
                    body
                },
                StatusCode::BAD_REQUEST,
                "reference_invalid",
            ),
            (
                recorded(Some(0), 3_000),
                StatusCode::BAD_REQUEST,
                "tender_amount_invalid",
            ),
            (
                recorded(Some(-5), 3_000),
                StatusCode::BAD_REQUEST,
                "tender_amount_invalid",
            ),
            (
                recorded(Some(3_001), 3_000),
                StatusCode::UNPROCESSABLE_ENTITY,
                "amount_exceeds_remaining",
            ),
            (
                recorded(None, 2_999),
                StatusCode::CONFLICT,
                "total_mismatch",
            ),
            (
                cash(json!({ "amount_minor": 1_000, "cash_received_minor": 900 })),
                StatusCode::UNPROCESSABLE_ENTITY,
                "underpaid",
            ),
            (
                cash(json!({ "amount_minor": 1_000, "cash_received_minor": 1_500,
                             "change_minor": 0 })),
                StatusCode::CONFLICT,
                "change_mismatch",
            ),
        ];
        for (body, status, code) in cases {
            let response = tender_body(&router, &cashier, &key(), sale, body.clone()).await;
            assert_eq!(refusal(response, status).await, code, "{body}");
        }
        // Nothing above recorded a tender: the sale is still unpaid.
        let read = send(
            &router,
            "GET",
            &format!("/v1/sales/{sale}"),
            Some(&cashier),
            None,
            None,
        )
        .await;
        let read = json_body(read).await;
        assert_eq!(read["paid_minor"], 0);
        assert_eq!(read["tenders"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn v25_a_sale_with_a_recorded_tender_cannot_be_voided() {
        let router = router_with(true).await;
        let (cashier, sale) = sale_of_two_sodas(&router, 34).await;
        let done = tender_body(
            &router,
            &cashier,
            &key(),
            sale,
            recorded(Some(1_000), 3_000),
        )
        .await;
        assert_eq!(done.status(), StatusCode::OK);
        let voided = void_sale(&router, &cashier, &key(), sale, "left").await;
        assert_eq!(
            refusal(voided, StatusCode::CONFLICT).await,
            "sale_has_recorded_tender"
        );
        // Cash only is abandoned: a second sale, K10 in cash, then void.
        let (cashier, sale) = sale_of_two_sodas(&router, 36).await;
        let part = tender_body(
            &router,
            &cashier,
            &key(),
            sale,
            json!({ "currency": "ZMW", "payable_minor": 3_000, "amount_minor": 1_000,
                    "cash_received_minor": 1_000, "change_minor": 0 }),
        )
        .await;
        assert_eq!(part.status(), StatusCode::OK);
        // The till pays out all it holds (a refund for an earlier session's
        // sale): the cash can't go back to the customer.
        let mut superuser = PgConnection::connect_with(&options().await).await.unwrap();
        let session: Uuid =
            sqlx::query_scalar("SELECT till_session_id FROM retail.pos_sales WHERE id = $1")
                .bind(sale)
                .fetch_one(&mut superuser)
                .await
                .unwrap();
        let held: i64 = sqlx::query_scalar(
            "SELECT sum(CASE WHEN kind IN ('change_out', 'refund_out', 'abandon_out') \
                        THEN -amount_minor ELSE amount_minor END)::bigint \
             FROM retail.cash_movements WHERE till_session_id = $1",
        )
        .bind(session)
        .fetch_one(&mut superuser)
        .await
        .unwrap();
        let drain = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO retail.cash_movements \
             (id, organization_id, till_session_id, kind, amount_minor, source_ref, occurred_at) \
             SELECT $1, organization_id, id, 'refund_out', $2, $1, clock_timestamp() \
             FROM retail.till_sessions WHERE id = $3",
        )
        .bind(drain)
        .bind(held)
        .bind(session)
        .execute(&mut superuser)
        .await
        .unwrap();
        let short = void_sale(&router, &cashier, &key(), sale, "left").await;
        assert_eq!(
            refusal(short, StatusCode::CONFLICT).await,
            "insufficient_cash"
        );
        sqlx::query("DELETE FROM retail.cash_movements WHERE id = $1")
            .bind(drain)
            .execute(&mut superuser)
            .await
            .unwrap();
        let voided = void_sale(&router, &cashier, &key(), sale, "left").await;
        assert_eq!(voided.status(), StatusCode::OK);
        assert_eq!(json_body(voided).await["state"], "voided");
    }

    #[tokio::test]
    async fn v25_with_the_setting_off_only_a_whole_cash_tender_is_accepted() {
        let router = router().await;
        let (cashier, sale) = sale_of_two_sodas(&router, 38).await;
        for body in [
            recorded(None, 3_000),
            json!({ "currency": "ZMW", "payable_minor": 3_000, "amount_minor": 1_000,
                    "cash_received_minor": 1_000, "change_minor": 0 }),
        ] {
            let response = tender_body(&router, &cashier, &key(), sale, body).await;
            assert_eq!(
                refusal(response, StatusCode::UNPROCESSABLE_ENTITY).await,
                "tender_kind_disabled"
            );
        }
        // Today's call is unchanged, and an explicit whole amount is the same.
        let done = tender_body(
            &router,
            &cashier,
            &key(),
            sale,
            json!({ "currency": "ZMW", "payable_minor": 3_000, "amount_minor": 3_000,
                    "origin": "cash", "cash_received_minor": 5_000, "change_minor": 2_000 }),
        )
        .await;
        assert_eq!(done.status(), StatusCode::OK);
        let done = json_body(done).await;
        assert_eq!(done["state"], "completed");
        assert_eq!(done["tender"]["origin"], "cash");
        assert_eq!(done["tender"]["amount_minor"], 3_000);
    }

    #[tokio::test]
    async fn v25_only_the_till_sessions_opener_records_a_tender() {
        let router = router_with(true).await;
        let owner = user(40).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 41, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;
        let sale = Uuid::now_v7();
        succeeded_sale(&router, &cashier, one_soda(&shop, sale, 2)).await;
        let takeover_user = member(shop.org, 42, "manager").await;
        let takeover = at_till(&takeover_user, shop.org, shop.till).await;
        let response = tender_body(
            &router,
            &takeover,
            &key(),
            sale,
            recorded(Some(1_000), 3_000),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        // A member's own token is not a cashier token.
        let member_token = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        let response = tender_body(
            &router,
            &member_token,
            &key(),
            sale,
            recorded(Some(1_000), 3_000),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    async fn customer_of(org: OrganizationId, name: &str, erased: bool) -> Uuid {
        let id = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO commerce.customers \
               (id, organization_id, display_name, status, customer_informed, \
                created_by_user_id, created_at, version) \
             VALUES ($1, $2, $3, 'active', true, $1, clock_timestamp(), 1)",
        )
        .bind(id)
        .bind(org.as_uuid())
        .bind(name)
        .execute(&mut conn)
        .await
        .unwrap();
        if erased {
            sqlx::query(
                "UPDATE commerce.customers SET display_name = 'Erased customer', \
                   status = 'erased', erased_at = clock_timestamp(), erased_by_user_id = id, \
                   version = 2 WHERE id = $1",
            )
            .bind(id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        id
    }

    #[tokio::test]
    async fn v24_a_sale_names_a_customer_and_the_list_filters_by_them() {
        let router = router().await;
        let owner = user(90).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 91, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;
        let mulenga = customer_of(shop.org, "Mulenga", false).await;

        let named = Uuid::now_v7();
        let mut body = one_soda(&shop, named, 1);
        body["customer_id"] = json!(mulenga);
        let response = create_sale(&router, &cashier, body.clone()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["customer_id"], mulenga.to_string());
        assert_eq!(
            created["customer_name"],
            Value::Null,
            "the stored answer holds the id only; read the sale for the name"
        );
        // A retry with the same body replays it.
        let again = create_sale(&router, &cashier, body).await;
        assert_eq!(json_body(again).await, created);

        let walk_in = Uuid::now_v7();
        let response = create_sale(&router, &cashier, one_soda(&shop, walk_in, 1)).await;
        let walk_in_sale = json_body(response).await;
        assert_eq!(walk_in_sale["customer_id"], Value::Null);
        assert_eq!(walk_in_sale["customer_name"], Value::Null);

        let owner_token = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        let read = send(
            &router,
            "GET",
            &format!("/v1/sales/{named}"),
            Some(&owner_token),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(read).await["customer_name"], "Mulenga");
        let list = send(
            &router,
            "GET",
            &format!("/v1/sales?customer_id={mulenga}"),
            Some(&owner_token),
            None,
            None,
        )
        .await;
        assert_eq!(list.status(), StatusCode::OK);
        let page = json_body(list).await;
        let sales = page["sales"].as_array().unwrap();
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0]["sale_id"], named.to_string());
        assert_eq!(sales[0]["customer_id"], mulenga.to_string());
        let bad = send(
            &router,
            "GET",
            "/v1/sales?customer_id=not-a-uuid",
            Some(&owner_token),
            None,
            None,
        )
        .await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn v24_naming_a_customer_has_its_own_refusals() {
        let router = router().await;
        let owner = user(92).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 93, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        open_till(&cashier).await;
        let other_owner = user(94).await;
        let other = self::shop(&other_owner).await;
        let erased = customer_of(shop.org, "Gone", true).await;
        let theirs = customer_of(other.org, "Chanda", false).await;
        let mulenga = customer_of(shop.org, "Mulenga", false).await;

        for (customer, status, code) in [
            (
                json!(Uuid::now_v7()),
                StatusCode::NOT_FOUND,
                "customer_not_found",
            ),
            (json!(theirs), StatusCode::NOT_FOUND, "customer_not_found"),
            (json!(erased), StatusCode::CONFLICT, "customer_erased"),
            (json!("walk-in"), StatusCode::BAD_REQUEST, "invalid_request"),
        ] {
            let mut body = one_soda(&shop, Uuid::now_v7(), 1);
            body["customer_id"] = customer;
            let response = create_sale(&router, &cashier, body).await;
            assert_eq!(refusal(response, status).await, code);
        }

        // The same sale id with another customer, or none, is a conflict.
        let sale = Uuid::now_v7();
        let mut body = one_soda(&shop, sale, 1);
        body["customer_id"] = json!(mulenga);
        assert_eq!(
            create_sale(&router, &cashier, body).await.status(),
            StatusCode::CREATED
        );
        let response = create_sale(&router, &cashier, one_soda(&shop, sale, 1)).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    async fn till_code(till: Uuid) -> String {
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
            .bind(till)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    fn id_at(ms: i64) -> Uuid {
        let ts = u128::try_from(ms).unwrap();
        let low = Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff;
        Uuid::from_u128((ts << 80) | (0x7u128 << 76) | (0x2u128 << 62) | low)
    }

    fn now_ms() -> i64 {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    async fn sync_sale(router: &Router, bearer: Option<&str>, body: Value) -> Response<Body> {
        send(router, "POST", "/v1/sync/sales", bearer, None, Some(body)).await
    }

    fn offline_body(sale: Uuid, made: i64, reference: &str, price: i64) -> Value {
        json!({
            "sale_id": sale,
            "made_at_ms": made,
            "provisional_reference": reference,
            "lines": [{ "product_id": null, "quantity": 2, "unit_price_minor": price }],
            "currency": "ZMW",
            "payable_minor": 3_000,
            "cash_received_minor": 5_000,
            "change_minor": 2_000,
        })
    }

    #[tokio::test]
    async fn pos21_an_offline_sale_syncs_once_with_its_provisional_reference() {
        let router = router().await;
        let owner = user(900).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 901, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let code = till_code(shop.till).await;
        let made = now_ms() - 3 * 60 * 60 * 1000;
        let sale = id_at(made);
        let reference = format!("P-{code}-000017");
        let mut body = offline_body(sale, made, &reference, 1_500);
        body["lines"][0]["product_id"] = json!(shop.soda);

        assert_eq!(
            refusal(
                sync_sale(&router, None, body.clone()).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
        let response = sync_sale(&router, Some(&cashier), body.clone()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let done = json_body(response).await;
        assert_eq!(done["state"], "completed");
        assert_eq!(done["provisional_reference"], reference.as_str());
        assert_eq!(done["made_at_ms"], made);
        assert!(
            done["receipt_number"]
                .as_str()
                .unwrap()
                .ends_with("-000001")
        );
        let replay = sync_sale(&router, Some(&cashier), body.clone()).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(json_body(replay).await, done, "a retry replays");

        let mut other = body.clone();
        other["lines"][0]["quantity"] = json!(3);
        assert_eq!(
            refusal(
                sync_sale(&router, Some(&cashier), other).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn accountability_an_offline_sale_names_its_session_and_waiting_stops_the_close() {
        let router = router().await;
        let owner = user(9_060).await;
        let shop = shop(&owner).await;
        let bearer = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        let cashier_user = member(shop.org, 9_061, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        let session = open_till(&cashier).await;
        backdate(session).await;
        let code = till_code(shop.till).await;
        let made = now_ms() - 60 * 60 * 1000;
        let body = |counter: u32, price: i64, session: Value| {
            let reference = format!("P-{code}-{counter:06}");
            let mut body = offline_body(id_at(made), made, &reference, price);
            body["lines"][0]["product_id"] = json!(shop.soda);
            body["payable_minor"] = json!(2 * price);
            body["change_minor"] = json!(5_000 - 2 * price);
            body["till_session_id"] = session;
            body
        };
        let own = sync_sale(&router, Some(&cashier), body(1, 1_500, json!(session))).await;
        assert_eq!(own.status(), StatusCode::CREATED);
        assert_eq!(json_body(own).await["till_session_id"], json!(session));
        let bad = sync_sale(&router, Some(&cashier), body(2, 1_500, json!("mine"))).await;
        assert_eq!(
            refusal(bad, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );

        let (named, unknown) = (
            body(3, 1_400, json!(session)),
            body(4, 1_500, json!(Uuid::now_v7())),
        );
        for (sale, reason) in [(&named, "price_changed"), (&unknown, "made_by_unverified")] {
            let held = sync_sale(&router, Some(&cashier), sale.clone()).await;
            assert_eq!(held.status(), StatusCode::ACCEPTED);
            assert_eq!(json_body(held).await["reasons"], json!([reason]));
        }
        let list = send(&router, "GET", "/v1/sync/held", Some(&bearer), None, None).await;
        let list = json_body(list).await;
        let row = |sale: &Value| {
            let rows = list["held"].as_array().unwrap();
            let row = rows.iter().find(|r| r["sale_id"] == sale["sale_id"]);
            let row = row.unwrap();
            (row["till_session_id"].clone(), row["maker_user_id"].clone())
        };
        assert_eq!(row(&named), (json!(session), json!(cashier_user.user_id)));
        assert_eq!(row(&unknown), (Value::Null, Value::Null));

        let uri = format!("/v1/till-sessions/{session}/close");
        let count = async |counted: i64| {
            let body = json!({ "currency": "ZMW", "counted_cash_minor": counted });
            send(
                &router,
                "POST",
                &uri,
                Some(&cashier),
                Some(&key()),
                Some(body),
            )
            .await
        };
        assert_eq!(
            refusal(count(3_000).await, StatusCode::CONFLICT).await,
            "held_sales_remain"
        );
        let accept = format!(
            "/v1/sync/held/{}/accept",
            named["sale_id"].as_str().unwrap()
        );
        let accept_key = key();
        stepped_up(&options().await, &bearer, "accept_held_sale", &accept_key).await;
        let accepted = send(
            &router,
            "POST",
            &accept,
            Some(&bearer),
            Some(&accept_key),
            None,
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        // The unverified one is nobody's, so it stops nobody.
        assert_eq!(count(5_800).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn v17_v28_a_malformed_offline_sale_is_refused_with_its_code_and_an_old_one_is_held() {
        let router = router().await;
        let owner = user(910).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 911, "cashier").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let code = till_code(shop.till).await;
        let case = |ago_ms: i64, counter: u32, reference: Option<String>| {
            let made = now_ms() - ago_ms;
            let mut body = offline_body(
                id_at(made),
                made,
                &reference.unwrap_or_else(|| format!("P-{code}-{counter:06}")),
                1_500,
            );
            body["lines"][0]["product_id"] = json!(shop.soda);
            body
        };
        let hour = 60 * 60 * 1000;
        let cases = [
            (
                case(-10 * 60_000, 2, None),
                StatusCode::BAD_REQUEST,
                "made_at_invalid",
            ),
            (
                case(hour, 4, Some("P-XX-000004".to_owned())),
                StatusCode::BAD_REQUEST,
                "provisional_reference_invalid",
            ),
        ];
        for (body, status, code) in cases {
            assert_eq!(
                refusal(sync_sale(&router, Some(&cashier), body).await, status).await,
                code
            );
        }
        let first = case(hour, 5, None);
        assert_eq!(
            sync_sale(&router, Some(&cashier), first.clone())
                .await
                .status(),
            StatusCode::CREATED
        );
        let mut second = case(hour, 5, None);
        second["provisional_reference"] = first["provisional_reference"].clone();
        assert_eq!(
            refusal(
                sync_sale(&router, Some(&cashier), second).await,
                StatusCode::CONFLICT
            )
            .await,
            "provisional_reference_taken"
        );

        let old = case(73 * hour, 6, None);
        let response = sync_sale(&router, Some(&cashier), old.clone()).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let held = json_body(response).await;
        assert_eq!(held["status"], "held_for_review");
        assert_eq!(held["reasons"], json!(["too_old"]));
        let replay = sync_sale(&router, Some(&cashier), old).await;
        assert_eq!(replay.status(), StatusCode::ACCEPTED);
        assert_eq!(json_body(replay).await, held);
    }

    fn pepper() -> PinPepper {
        PinPepper::new(&[8; 32]).unwrap()
    }

    /// Sets `who`'s PIN from a fresh session of theirs.
    async fn with_pin(who: &SeededUser, org: OrganizationId, value: &str) {
        let (pool, options) = (pool().await, options().await);
        let token = testing::seed_bound_session(&options, who, org).await;
        let signed_in = scanpay_tx::authenticate(&pool, &token).await;
        let set = scanpay_shared::db::pin::set_pin(
            &pool,
            &signed_in.unwrap().unwrap(),
            key().parse().unwrap(),
            "req-sales",
            &value.parse().unwrap(),
            &pepper(),
            &scanpay_shared::domain::auth::AuthKey::new(&[7; 32]).unwrap(),
        )
        .await;
        assert!(matches!(set.unwrap().outcome, Outcome::Succeeded(_)));
    }

    /// Every stored request, answer and audit record of `org`, as text.
    async fn stored(org: OrganizationId) -> String {
        sqlx::query_scalar(
            "SELECT concat( \
               (SELECT string_agg(k::text, ' ') FROM shared.command_keys k \
                WHERE k.organization_id = $1), \
               (SELECT string_agg(a::text, ' ') FROM shared.audit_records a \
                WHERE a.organization_id = $1), \
               (SELECT string_agg(o::text, ' ') FROM shared.outbox_events o \
                WHERE o.organization_id = $1))",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap()
    }

    /// The phones alerted that a till can't close, or a failure to text them.
    struct Alerted {
        phones: std::sync::Mutex<Vec<String>>,
        fails: bool,
    }

    impl crate::sign_in::CodeSender for Alerted {
        fn send<'a>(
            &'a self,
            _: &'a scanpay_types::PhoneE164,
            _: &'a scanpay_shared::domain::auth::OtpCode,
        ) -> crate::sign_in::SendFuture<'a> {
            unreachable!("nobody signs in here")
        }

        fn alert<'a>(
            &'a self,
            phone: &'a scanpay_types::PhoneE164,
        ) -> crate::sign_in::SendFuture<'a> {
            self.phones.lock().unwrap().push(phone.as_str().to_owned());
            let sent = if self.fails {
                Err(crate::sign_in::CodeNotSent)
            } else {
                Ok(())
            };
            Box::pin(async move { sent })
        }

        fn number_moved<'a>(
            &'a self,
            _: &'a scanpay_types::PhoneE164,
            _: crate::sign_in::MovedNumber,
        ) -> crate::sign_in::SendFuture<'a> {
            unreachable!("no number moves here")
        }
    }

    /// Slice 2f: the first close refused for a held sale texts each Owner and
    /// Manager, once; a text that fails changes nothing.
    #[tokio::test]
    async fn slice_2f_managers_are_texted_once_when_held_sales_stop_a_close() {
        for (n, fails) in [(5990_u32, false), (5995, true)] {
            let alerted = std::sync::Arc::new(Alerted {
                phones: std::sync::Mutex::default(),
                fails,
            });
            let pool = pool().await;
            let pos = pos::PosState {
                delivery: crate::sign_in::OtpDelivery::Sender(alerted.clone()),
                ..pos::PosState::for_tests(pool.clone())
            };
            let api = crate::caller::Api::for_tests(pool);
            let router = crate::app(routes(api, false, pepper()).merge(pos::routes(pos)));
            let owner = user(n).await;
            let shop = shop(&owner).await;
            let cashier_user = member(shop.org, n + 1, "cashier").await;
            member(shop.org, n + 2, "manager").await;
            let cashier = at_till(&cashier_user, shop.org, shop.till).await;
            let session = open_till(&cashier).await;
            backdate(session).await;
            let code = till_code(shop.till).await;
            let made = now_ms() - 60_000;
            let mut body = offline_body(id_at(made), made, &format!("P-{code}-000001"), 1_400);
            body["lines"][0]["product_id"] = json!(shop.soda);
            body["payable_minor"] = json!(2_800);
            body["change_minor"] = json!(2_200);
            let held = sync_sale(&router, Some(&cashier), body).await;
            assert_eq!(held.status(), StatusCode::ACCEPTED);
            let uri = format!("/v1/till-sessions/{session}/close");
            let close = async || {
                let count = json!({ "currency": "ZMW", "counted_cash_minor": 0 });
                let answer = send(
                    &router,
                    "POST",
                    &uri,
                    Some(&cashier),
                    Some(&key()),
                    Some(count),
                )
                .await;
                refusal(answer, StatusCode::CONFLICT).await
            };
            assert_eq!(close().await, "held_sales_remain");
            // Sent after the answer, so wait for it.
            for _ in 0..100 {
                if alerted.phones.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(close().await, "held_sales_remain", "fails: {fails}");
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let mut phones = alerted.phones.lock().unwrap().clone();
            phones.sort();
            let mut expected = [n, n + 2].map(|n| format!("+26097{n:07}"));
            expected.sort();
            assert_eq!(phones, expected, "once each, and no cashier");
        }
    }

    /// Slice 2c: a lost till's sale is voided and its session closed, at another
    /// till with a manager's PIN or on their own phone with a step-up.
    #[tokio::test]
    async fn slice_2c_a_disconnected_till_is_cleared_and_closed_from_elsewhere() {
        let pool = pool().await;
        let pos = pos::routes(pos::PosState::for_tests(pool.clone()));
        let api = crate::caller::Api::for_tests(pool);
        let router = crate::app(routes(api, false, pepper()).merge(pos));
        let owner = user(5970).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 5971, "cashier").await;
        let manager = member(shop.org, 5972, "manager").await;
        let other_user = member(shop.org, 5973, "cashier").await;
        let lost = at_till(&cashier_user, shop.org, shop.till).await;
        let session = open_till(&lost).await;
        let other_till = testing::seed_till(&options().await, shop.org).await;
        let other = at_till(&other_user, shop.org, other_till).await;
        with_pin(&manager, shop.org, "8305").await;
        let phone = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
        for sale in [first, second] {
            let made = create_sale(&router, &lost, one_soda(&shop, sale, 1)).await;
            assert_eq!(made.status(), StatusCode::CREATED);
        }
        let close_uri = format!("/v1/till-sessions/{session}/close");
        let post = async |uri: &str, bearer: &str, key: &str, body: Value| {
            send(&router, "POST", uri, Some(bearer), Some(key), Some(body)).await
        };
        let by = |mut body: Value, pin: &str| {
            body["approver"] = json!({ "user_id": manager.user_id, "pin": pin });
            body
        };
        let count = || json!({ "currency": "ZMW", "counted_cash_minor": 0 });
        let reason = || json!({ "reason": "till lost" });
        let void_uri = |sale: Uuid| format!("/v1/sales/{sale}/void");

        for (uri, body) in [(close_uri.clone(), count()), (void_uri(first), reason())] {
            let answer = post(&uri, &other, &key(), by(body, "8305")).await;
            assert_eq!(
                refusal(answer, StatusCode::CONFLICT).await,
                "till_still_connected"
            );
        }
        let lists = "/v1/till-sessions/disconnected";
        let listed = send(&router, "GET", lists, Some(&phone), None, None).await;
        assert_eq!(json_body(listed).await["till_sessions"], json!([]));
        sqlx::query(
            "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
             revoked_by_user_id = $1, version = version + 1 WHERE till_ref = $2",
        )
        .bind(manager.user_id)
        .bind(shop.till)
        .execute(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap();
        for bearer in [&phone, &other] {
            let listed = send(&router, "GET", lists, Some(bearer), None, None).await;
            assert_eq!(listed.status(), StatusCode::OK);
            let listed = json_body(listed).await;
            assert_eq!(
                listed["till_sessions"][0]["till_session_id"],
                json!(session)
            );
            let open = listed["till_sessions"][0]["open_items"].as_array().unwrap();
            assert_eq!(open.len(), 2, "{listed}");
        }

        for (uri, body) in [(close_uri.clone(), count()), (void_uri(first), reason())] {
            let wrong = post(&uri, &other, &key(), by(body.clone(), "1379")).await;
            assert_eq!(
                refusal(wrong, StatusCode::UNAUTHORIZED).await,
                "pin_invalid"
            );
            let on_phone = post(&uri, &phone, &key(), by(body, "8305")).await;
            assert_eq!(
                refusal(on_phone, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
        let blocked = post(&close_uri, &other, &key(), by(count(), "8305")).await;
        assert_eq!(
            refusal(blocked, StatusCode::CONFLICT).await,
            "open_sales_remain"
        );
        let voided = post(&void_uri(first), &other, &key(), by(reason(), "8305")).await;
        assert_eq!(voided.status(), StatusCode::OK);
        let unconfirmed = post(&void_uri(second), &phone, &key(), reason()).await;
        assert_eq!(
            refusal(unconfirmed, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );
        let confirmed = key();
        let action = "void_disconnected_sale";
        stepped_up(&options().await, &phone, action, &confirmed).await;
        let voided = post(&void_uri(second), &phone, &confirmed, reason()).await;
        assert_eq!(voided.status(), StatusCode::OK);

        let unconfirmed = post(&close_uri, &phone, &key(), count()).await;
        assert_eq!(
            refusal(unconfirmed, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );
        let same = key();
        let closed = post(&close_uri, &other, &same, by(count(), "8305")).await;
        assert_eq!(closed.status(), StatusCode::OK);
        let closed = json_body(closed).await;
        assert_eq!(closed["state"], "closed");
        let again = post(&close_uri, &other, &same, by(count(), "8305")).await;
        assert_eq!(json_body(again).await, closed);
        let mut different = by(count(), "8305");
        different["counted_cash_minor"] = json!(5);
        let different = post(&close_uri, &other, &same, different).await;
        assert_eq!(
            refusal(different, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let stored = stored(shop.org).await;
        for shape in ["\"8305\"", ":8305", "=8305"] {
            assert!(!stored.contains(shape), "{stored}");
        }
    }

    /// Slice 2f (ADR-018): at the till, a manager's PIN in the request decides
    /// a held sale, and is kept nowhere.
    #[tokio::test]
    async fn slice_2f_a_managers_pin_decides_a_held_sale_at_the_till() {
        let router = router().await;
        let owner = user(5980).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 5981, "cashier").await;
        let manager = member(shop.org, 5982, "manager").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        with_pin(&manager, shop.org, "8305").await;
        with_pin(&cashier_user, shop.org, "6142").await;
        let bearer = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let code = till_code(shop.till).await;
        let made = now_ms() - 60_000;
        let held = async |counter: u32| {
            let sale = id_at(made);
            let mut body = offline_body(sale, made, &format!("P-{code}-{counter:06}"), 1_400);
            body["lines"][0]["product_id"] = json!(shop.soda);
            body["payable_minor"] = json!(2_800);
            body["change_minor"] = json!(2_200);
            let synced = sync_sale(&router, Some(&cashier), body).await;
            assert_eq!(synced.status(), StatusCode::ACCEPTED);
            sale
        };
        let (kept, dropped) = (held(1).await, held(2).await);

        let queue = held_list(&router, Some(&cashier), "?status=held").await;
        assert_eq!(queue.status(), StatusCode::OK);
        let queue = json_body(queue).await;
        assert_eq!(queue["held"].as_array().unwrap().len(), 2, "{queue}");

        let by = |who: Uuid, pin: &str| json!({ "approver": { "user_id": who, "pin": pin } });
        let decide = async |what: &str, sale: Uuid, bearer: &str, key: &str, body: Value| {
            let uri = format!("/v1/sync/held/{sale}/{what}");
            send(&router, "POST", &uri, Some(bearer), Some(key), Some(body)).await
        };
        let right = by(manager.user_id, "8305");
        for (bearer, body, status, code) in [
            (
                &cashier,
                by(manager.user_id, "1379"),
                StatusCode::UNAUTHORIZED,
                "pin_invalid",
            ),
            (
                &cashier,
                by(manager.user_id, "83"),
                StatusCode::BAD_REQUEST,
                "invalid_pin",
            ),
            (
                &cashier,
                by(cashier_user.user_id, "6142"),
                StatusCode::FORBIDDEN,
                "not_permitted",
            ),
            (
                &cashier,
                by(owner.user_id, "8305"),
                StatusCode::FORBIDDEN,
                "pin_not_set",
            ),
            (
                &bearer,
                right.clone(),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let answer = decide("accept", kept, bearer, &key(), body).await;
            assert_eq!(refusal(answer, status).await, code);
        }
        let none = send(
            &router,
            "POST",
            &format!("/v1/sync/held/{kept}/accept"),
            Some(&cashier),
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            refusal(none, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let unconfirmed = accept_held(&router, Some(&bearer), Some(&key()), kept).await;
        assert_eq!(
            refusal(unconfirmed, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );

        let same = key();
        let accepted = decide("accept", kept, &cashier, &same, right.clone()).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted = json_body(accepted).await;
        assert_eq!(accepted["state"], "completed");
        // The reply was lost: the same key, with the PIN typed again.
        let again = decide("accept", kept, &cashier, &same, right.clone()).await;
        assert_eq!(json_body(again).await, accepted);
        let other = decide("accept", dropped, &cashier, &same, right.clone()).await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let mut reason = right;
        reason["reason"] = json!("sold twice");
        let rejected = decide("reject", dropped, &cashier, &key(), reason).await;
        assert_eq!(rejected.status(), StatusCode::OK);

        let stored = stored(shop.org).await;
        assert!(stored.contains("accept_held_sale"), "{stored}");
        for pin in ["8305", "1379", "6142"] {
            for shape in [format!("\"{pin}\""), format!(":{pin}"), format!("={pin}")] {
                assert!(!stored.contains(&shape), "a PIN was stored");
            }
        }
    }

    async fn held_list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/sync/held{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    async fn accept_held(
        router: &Router,
        bearer: Option<&str>,
        key: Option<&str>,
        sale: Uuid,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/sync/held/{sale}/accept"),
            bearer,
            key,
            None,
        )
        .await
    }

    async fn reject_held(
        router: &Router,
        bearer: &str,
        sale: Uuid,
        reason: &str,
    ) -> Response<Body> {
        let key = key();
        stepped_up(&options().await, bearer, "reject_held_sale", &key).await;
        send(
            router,
            "POST",
            &format!("/v1/sync/held/{sale}/reject"),
            Some(bearer),
            Some(&key),
            Some(json!({ "reason": reason })),
        )
        .await
    }

    async fn resolve_held(
        router: &Router,
        bearer: &str,
        key: Option<&str>,
        sale: Uuid,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/sync/held/{sale}/resolve"),
            Some(bearer),
            key,
            Some(body),
        )
        .await
    }

    #[tokio::test]
    async fn v17_a_sale_exists_hold_is_resolved_over_the_api() {
        let router = router().await;
        let owner = user(940).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 941, "cashier").await;
        let manager = member(shop.org, 942, "manager").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let manager_bearer = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let cashier_member =
            testing::seed_bound_bearer(&options().await, &cashier_user, shop.org).await;
        let code = till_code(shop.till).await;

        // The online sale took the id; the device finished it offline.
        let made = now_ms() - 60_000;
        let sale = id_at(made);
        assert_eq!(
            create_sale(
                &router,
                &cashier,
                json!({ "sale_id": sale, "lines": [{ "product_id": shop.soda, "quantity": 2 }] })
            )
            .await
            .status(),
            StatusCode::CREATED
        );
        let mut body = offline_body(sale, made, &format!("P-{code}-000001"), 1_500);
        body["lines"][0]["product_id"] = json!(shop.soda);
        let held = json_body(sync_sale(&router, Some(&cashier), body).await).await;
        assert_eq!(held["reasons"], json!(["sale_exists"]));

        let good = json!({ "resolution": "reconcile", "reason": "same sale, lost reply" });
        assert_eq!(
            refusal(
                resolve_held(&router, &manager_bearer, None, sale, good.clone()).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                resolve_held(&router, &cashier_member, Some(&key()), sale, good.clone()).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        for bad in [
            json!({ "resolution": "void", "reason": "x" }),
            json!({ "resolution": "reconcile" }),
            json!({ "resolution": "reconcile", "reason": "x", "extra": 1 }),
        ] {
            assert_eq!(
                refusal(
                    resolve_held(&router, &manager_bearer, Some(&key()), sale, bad).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request"
            );
        }
        assert_eq!(
            refusal(
                resolve_held(
                    &router,
                    &manager_bearer,
                    Some(&key()),
                    sale,
                    json!({ "resolution": "reconcile", "reason": " " })
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        assert_eq!(
            refusal(
                resolve_held(
                    &router,
                    &manager_bearer,
                    Some(&key()),
                    Uuid::now_v7(),
                    good.clone()
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "held_sale_not_found"
        );
        assert_eq!(
            refusal(
                resolve_held(
                    &router,
                    &manager_bearer,
                    Some(&key()),
                    sale,
                    json!({ "resolution": "duplicate", "reason": "dup?" })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "existing_sale_not_completed"
        );

        let k1 = key();
        stepped_up(&options().await, &manager_bearer, "resolve_held_sale", &k1).await;
        let response = resolve_held(&router, &manager_bearer, Some(&k1), sale, good.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let done = json_body(response).await;
        assert_eq!(done["resolution"], "reconciled");
        assert_eq!(done["state"], "completed");
        assert_eq!(
            json_body(resolve_held(&router, &manager_bearer, Some(&k1), sale, good.clone()).await)
                .await,
            done,
            "a retry replays"
        );
        assert_eq!(
            refusal(
                resolve_held(
                    &router,
                    &manager_bearer,
                    Some(&k1),
                    sale,
                    json!({ "resolution": "new_sale", "reason": "other" })
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                resolve_held(&router, &manager_bearer, Some(&key()), sale, good).await,
                StatusCode::CONFLICT
            )
            .await,
            "held_sale_not_open"
        );
    }

    #[tokio::test]
    async fn v17_a_sale_a_count_may_cover_is_held_and_accepted_with_a_stock_decision() {
        let router = router().await;
        let owner = user(960).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 961, "cashier").await;
        let manager = member(shop.org, 962, "manager").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let manager_bearer = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let code = till_code(shop.till).await;

        // A sale made a minute ago; then the soda's opening count is recorded.
        let made = now_ms() - 60_000;
        let sale = id_at(made);
        let mut body = offline_body(sale, made, &format!("P-{code}-000001"), 1_500);
        body["lines"][0]["product_id"] = json!(shop.soda);
        let owner_token = testing::seed_bound_session(&options().await, &owner, shop.org).await;
        let owner_in = scanpay_tx::authenticate(&pool().await, &owner_token)
            .await
            .unwrap()
            .unwrap();
        let tracking = scanpay_retail::db::start_stock_tracking(
            &pool().await,
            &owner_in,
            key().parse().unwrap(),
            "req-sales",
            shop.soda,
            50,
        )
        .await;
        assert!(tracking.is_ok(), "{tracking:?}");
        let response = sync_sale(&router, Some(&cashier), body).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let held = json_body(response).await;
        assert_eq!(held["reasons"], json!(["stock_count_unclear"]));

        let decide = |stock: Option<Value>| {
            let (router, bearer) = (router.clone(), manager_bearer.clone());
            async move {
                let key = key();
                stepped_up(&options().await, &bearer, "accept_held_sale", &key).await;
                send(
                    &router,
                    "POST",
                    &format!("/v1/sync/held/{sale}/accept"),
                    Some(&bearer),
                    Some(&key),
                    stock.map(|s| json!({ "stock": s })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(decide(None).await, StatusCode::CONFLICT).await,
            "stock_decision_required"
        );
        assert_eq!(
            refusal(decide(Some(json!("maybe"))).await, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let accepted = decide(Some(json!("skip"))).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(json_body(accepted).await["state"], "completed");
        let on_hand: i64 =
            sqlx::query_scalar("SELECT on_hand FROM retail.stock_levels WHERE product_id = $1")
                .bind(shop.soda)
                .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
                .await
                .unwrap();
        assert_eq!(on_hand, 50, "the count already held the sale");
    }

    #[tokio::test]
    async fn pos23_a_sale_is_found_by_the_reference_on_its_provisional_receipt() {
        let router = router().await;
        let owner = user(970).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 971, "cashier").await;
        let manager = member(shop.org, 972, "manager").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let manager_bearer = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let cashier_member =
            testing::seed_bound_bearer(&options().await, &cashier_user, shop.org).await;
        let code = till_code(shop.till).await;

        // One sale synced whole, one held for its age.
        let made = now_ms() - 60_000;
        let (done_ref, held_ref) = (format!("P-{code}-000001"), format!("P-{code}-000002"));
        let mut done = offline_body(id_at(made), made, &done_ref, 1_500);
        done["lines"][0]["product_id"] = json!(shop.soda);
        assert_eq!(
            sync_sale(&router, Some(&cashier), done).await.status(),
            StatusCode::CREATED
        );
        let old = now_ms() - 80 * 60 * 60 * 1000;
        let mut late = offline_body(id_at(old), old, &held_ref, 1_500);
        late["lines"][0]["product_id"] = json!(shop.soda);
        assert_eq!(
            sync_sale(&router, Some(&cashier), late).await.status(),
            StatusCode::ACCEPTED
        );

        let get = |uri: String, bearer: String| {
            let router = router.clone();
            async move { send(&router, "GET", &uri, Some(&bearer), None, None).await }
        };
        // The sales list finds the completed sale, with its final number.
        let found = json_body(
            get(
                format!("/v1/sales?provisional_reference={done_ref}"),
                manager_bearer.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(found["sales"].as_array().unwrap().len(), 1);
        assert_eq!(found["sales"][0]["provisional_reference"], done_ref);
        assert!(found["sales"][0]["receipt_number"].is_string());
        // At the till, the cashier's terminal token finds the sales of their own
        // session (the sales list's own rule); a Cashier's member token reads none.
        let at_till_found = json_body(
            get(
                format!("/v1/sales?provisional_reference={done_ref}"),
                cashier.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(at_till_found["sales"].as_array().unwrap().len(), 1);
        assert_eq!(
            refusal(
                get(
                    format!("/v1/sales?provisional_reference={done_ref}"),
                    cashier_member.clone()
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        // The held sale is not a sale; the review queue finds it.
        let none = json_body(
            get(
                format!("/v1/sales?provisional_reference={held_ref}"),
                manager_bearer.clone(),
            )
            .await,
        )
        .await;
        assert!(none["sales"].as_array().unwrap().is_empty());
        let held = json_body(
            get(
                format!("/v1/sync/held?provisional_reference={held_ref}"),
                manager_bearer.clone(),
            )
            .await,
        )
        .await;
        assert_eq!(held["held"].as_array().unwrap().len(), 1);
        assert_eq!(held["held"][0]["provisional_reference"], held_ref);
        assert_eq!(
            json_body(
                get(
                    format!("/v1/sync/held?provisional_reference={done_ref}"),
                    manager_bearer.clone()
                )
                .await
            )
            .await["held"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        // Only the review queue's own permission reads the queue.
        assert_eq!(
            refusal(
                get(
                    format!("/v1/sync/held?provisional_reference={held_ref}"),
                    cashier_member
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        // Not a reference: refused, not an empty page.
        for bad in ["nope", "P-T01", "p-t01-000001", "B01-T01-000001"] {
            for path in ["/v1/sales", "/v1/sync/held"] {
                assert_eq!(
                    refusal(
                        get(
                            format!("{path}?provisional_reference={bad}"),
                            manager_bearer.clone()
                        )
                        .await,
                        StatusCode::BAD_REQUEST
                    )
                    .await,
                    "invalid_request",
                    "{path} {bad}"
                );
            }
        }
    }

    /// Mwapsam, 1 Jan 2027: one cashier's cash never lands on another's, so
    /// when two may have made a sale the reviewer says who did.
    #[tokio::test]
    async fn accountability_a_reviewer_names_who_made_a_held_sale() {
        let router = reading_router().await;
        let owner = user(740).await;
        let shop = shop(&owner).await;
        let ann_user = member(shop.org, 741, "cashier").await;
        let ben_user = member(shop.org, 742, "cashier").await;
        let ann = at_till(&ann_user, shop.org, shop.till).await;
        let session = open_till(&ann).await;
        let ben = at_till(&ben_user, shop.org, shop.till).await;
        let code = till_code(shop.till).await;
        let made = now_ms();
        let sale = id_at(made);
        let mut body = offline_body(sale, made, &format!("P-{code}-000001"), 1_500);
        body["lines"][0]["product_id"] = json!(shop.soda);
        // Ben uploads what was sold while Ann had the till.
        let held = sync_sale(&router, Some(&ben), body).await;
        assert_eq!(held.status(), StatusCode::ACCEPTED);

        let reviewer = testing::seed_bound_bearer(&options().await, &owner, shop.org).await;
        let queue = json_body(held_list(&router, Some(&reviewer), "").await).await;
        let makers = queue["held"][0]["possible_maker_user_ids"]
            .as_array()
            .unwrap();
        assert_eq!(makers.len(), 2, "{queue}");
        for who in [&ann_user, &ben_user] {
            assert!(makers.contains(&json!(who.user_id)), "{queue}");
        }

        let uri = format!("/v1/sync/held/{sale}/accept");
        let accept = async |key: &str, body: Option<Value>| {
            send(&router, "POST", &uri, Some(&reviewer), Some(key), body).await
        };
        let by = |who: Uuid| Some(json!({ "made_by_user_id": who }));
        for (body, status, code) in [
            (None, StatusCode::CONFLICT, "maker_unclear"),
            (
                by(owner.user_id),
                StatusCode::CONFLICT,
                "not_a_possible_maker",
            ),
            (
                by(ben_user.user_id),
                StatusCode::CONFLICT,
                "session_not_makers",
            ),
            (Some(json!({})), StatusCode::BAD_REQUEST, "invalid_request"),
            (
                Some(json!({ "made_by_user_id": "Ann" })),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            assert_eq!(refusal(accept(&key(), body).await, status).await, code);
        }
        let same = key();
        stepped_up(&options().await, &reviewer, "accept_held_sale", &same).await;
        let accepted = accept(&same, by(ann_user.user_id)).await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted = json_body(accepted).await;
        assert_eq!(accepted["till_session_id"], session.to_string());
        assert_eq!(accepted["created_by_user_id"], json!(ann_user.user_id));
        let again = accept(&same, by(ann_user.user_id)).await;
        assert_eq!(json_body(again).await, accepted, "a retry replays");
        assert_eq!(
            refusal(
                accept(&same, by(ben_user.user_id)).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn pos22_an_owner_or_manager_lists_accepts_and_rejects_held_sales() {
        let router = router().await;
        let owner = user(920).await;
        let shop = shop(&owner).await;
        let cashier_user = member(shop.org, 921, "cashier").await;
        let manager = member(shop.org, 922, "manager").await;
        let cashier = at_till(&cashier_user, shop.org, shop.till).await;
        backdate(open_till(&cashier).await).await;
        let manager_bearer = testing::seed_bound_bearer(&options().await, &manager, shop.org).await;
        let cashier_member =
            testing::seed_bound_bearer(&options().await, &cashier_user, shop.org).await;
        let code = till_code(shop.till).await;
        let hour = 60 * 60 * 1000;
        let mut held_ids = vec![];
        for counter in 1..=2u32 {
            let made = now_ms() - 80 * hour;
            let sale = id_at(made);
            let mut body = offline_body(sale, made, &format!("P-{code}-{counter:06}"), 1_500);
            body["lines"][0]["product_id"] = json!(shop.soda);
            assert_eq!(
                sync_sale(&router, Some(&cashier), body).await.status(),
                StatusCode::ACCEPTED
            );
            held_ids.push(sale);
        }

        assert_eq!(
            refusal(held_list(&router, None, "").await, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        assert_eq!(
            refusal(
                held_list(&router, Some(&cashier_member), "").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                held_list(&router, Some(&manager_bearer), "?status=bogus").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        let page = json_body(held_list(&router, Some(&manager_bearer), "?limit=1").await).await;
        assert_eq!(page["held"].as_array().unwrap().len(), 1);
        assert!(page["next_cursor"].is_string());
        let all = json_body(held_list(&router, Some(&manager_bearer), "").await).await;
        assert_eq!(all["held"].as_array().unwrap().len(), 2);
        assert_eq!(all["held"][0]["reasons"], json!(["too_old"]));

        let sale = held_ids[0];
        assert_eq!(
            refusal(
                accept_held(&router, Some(&manager_bearer), None, sale).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                accept_held(&router, Some(&cashier_member), Some(&key()), sale).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let k1 = key();
        stepped_up(&options().await, &manager_bearer, "accept_held_sale", &k1).await;
        let response = accept_held(&router, Some(&manager_bearer), Some(&k1), sale).await;
        assert_eq!(response.status(), StatusCode::OK);
        let done = json_body(response).await;
        assert_eq!(done["state"], "completed");
        assert_eq!(done["review_flags"], json!(["too_old"]));
        assert_eq!(
            json_body(accept_held(&router, Some(&manager_bearer), Some(&k1), sale).await).await,
            done,
            "a retry replays"
        );
        assert_eq!(
            refusal(
                accept_held(&router, Some(&manager_bearer), Some(&key()), sale).await,
                StatusCode::CONFLICT
            )
            .await,
            "held_sale_not_open"
        );
        assert_eq!(
            refusal(
                accept_held(&router, Some(&manager_bearer), Some(&key()), Uuid::now_v7()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "held_sale_not_found"
        );

        assert_eq!(
            refusal(
                reject_held(&router, &manager_bearer, held_ids[1], " ").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        let response = reject_held(&router, &manager_bearer, held_ids[1], "not ours").await;
        assert_eq!(response.status(), StatusCode::OK);
        let rejected = json_body(response).await;
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["reject_reason"], "not ours");
        let still =
            json_body(held_list(&router, Some(&manager_bearer), "?status=held").await).await;
        assert!(still["held"].as_array().unwrap().is_empty());
    }
}
