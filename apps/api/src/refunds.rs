//! Returns and cash refunds (Phase 2; POS-14, POS-15; 05 §2; decided by
//! Mwapsam 19 Dec 2026): three separately audited steps.
//!
//! - `POST /v1/returns` (a member's own token, `return.authorize`): record
//!   the lines and quantities of a completed sale coming back. The return is
//!   authorized as it is recorded and never creates a refund. At a till
//!   (slice 2; ADR-018), the till's cashier token with `approver`, the
//!   authorizing Owner's or Manager's `{user_id, pin}`: the return is theirs.
//! - `POST /v1/cash-refunds` (the cashier token, `refund.request`): ask for
//!   a cash refund against one return. workflow opens its approval; an Owner
//!   or Manager who isn't the requester decides it through `/v1/approvals`.
//! - `POST /v1/cash-refunds/{id}/execute` (the cashier token, the opener of
//!   the till's open session): pay an authorized refund out, once.
//! - `GET /v1/returns/{id}` and `GET /v1/cash-refunds/{id}` (a member with
//!   `sale.read`, or a terminal with `refund.request`).
//!
//! The organization comes from the session, never the body (R-01). Lines,
//! amounts, reasons and bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, SaleReader},
    domain::{refund::ReturnLine, till_session::cash_amount},
};
use scanpay_shared::domain::pin::PinPepper;
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::Value;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    pin::{ApproverBody, approver_at_till},
};

/// 200 lines; anything larger is refused before parsing.
const BODY_LIMIT: usize = 32 * 1024;

#[derive(Clone)]
struct Refunds {
    api: Api,
    pepper: PinPepper,
}

pub fn routes(api: Api, pepper: PinPepper) -> Router {
    Router::new()
        .route("/v1/returns", post(record))
        .route("/v1/returns/{id}", get(read_return))
        .route("/v1/cash-refunds", post(request))
        .route("/v1/cash-refunds/{id}", get(read_refund))
        .route("/v1/cash-refunds/{id}/execute", post(execute))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Refunds { api, pepper })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LineBody {
    line_no: u16,
    quantity: u32,
    /// Put the goods back on the shelf (POS-13); left out, they are not.
    #[serde(default)]
    restock: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReturnBody {
    sale_id: Uuid,
    lines: Vec<LineBody>,
    reason: String,
    /// At a till only: the member authorizing the return, and their PIN.
    approver: Option<ApproverBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefundBody {
    return_id: Uuid,
    currency: String,
    amount_minor: i64,
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "product_not_enabled" => (
            StatusCode::FORBIDDEN,
            "this organization doesn't run Retail",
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
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "empty_return" => (StatusCode::BAD_REQUEST, "a return needs at least one line"),
        "too_many_lines" => (StatusCode::BAD_REQUEST, "a return has at most 200 lines"),
        "quantity_invalid" => (StatusCode::BAD_REQUEST, "each quantity is 1 to 9,999"),
        "duplicate_line" => (StatusCode::BAD_REQUEST, "a sale line appears twice"),
        "reason_required" => (StatusCode::BAD_REQUEST, "a return needs a reason"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a reason can't contain control characters",
        ),
        "amount_invalid" => (StatusCode::BAD_REQUEST, "a refund is more than zero"),
        "amount_negative" => (StatusCode::BAD_REQUEST, "an amount is never negative"),
        "unsupported_currency" => (StatusCode::BAD_REQUEST, "only ZMW is accepted"),
        "currency_mismatch" => (
            StatusCode::BAD_REQUEST,
            "the refund is in another currency than the return",
        ),
        "sale_not_found" => (StatusCode::NOT_FOUND, "no such sale here"),
        "line_not_found" => (StatusCode::NOT_FOUND, "no such line on this sale"),
        "return_not_found" => (StatusCode::NOT_FOUND, "no such return here"),
        "refund_not_found" => (StatusCode::NOT_FOUND, "no such refund here"),
        "sale_not_completed" => (
            StatusCode::CONFLICT,
            "only a completed sale can be returned",
        ),
        "exceeds_returnable" => (
            StatusCode::CONFLICT,
            "more would come back than was sold, counting earlier returns",
        ),
        "exceeds_cash_paid" => (
            StatusCode::CONFLICT,
            "cash goes back only up to the cash the sale kept; refund the rest outside Scanpay",
        ),
        "exceeds_refundable" => (
            StatusCode::CONFLICT,
            "the refund would exceed what the return is worth, counting other refunds",
        ),
        "refund_not_authorized" => (
            StatusCode::CONFLICT,
            "this refund isn't authorized, or was already paid out",
        ),
        "session_closed" => (StatusCode::CONFLICT, "this till has no open session"),
        "insufficient_cash" => (
            StatusCode::CONFLICT,
            "the till doesn't hold enough cash for this refund",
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

/// A command's result as a response, logged by command and outcome only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            (status, Json(result)).into_response()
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

async fn record(
    State(Refunds {
        api: Api { pool, limits },
        pepper,
    }): State<Refunds>,
    headers: HeaderMap,
    body: Result<Json<ReturnBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "record_return";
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
    let lines: Vec<ReturnLine> = body
        .lines
        .iter()
        .map(|l| ReturnLine {
            line_no: l.line_no,
            quantity: l.quantity,
            restock: l.restock,
        })
        .collect();
    let recorded = match (caller, &body.approver) {
        (Reader::Member(signed_in), None) => {
            db::record_return(
                &pool,
                &signed_in,
                key,
                request_id(&headers),
                body.sale_id,
                &lines,
                &body.reason,
            )
            .await
        }
        (Reader::Terminal(cashier), Some(approver)) => {
            let at_till = match approver_at_till(
                &pool, &pepper, &cashier, approver, &headers, COMMAND, refusal,
            )
            .await
            {
                Ok(at_till) => at_till,
                Err(response) => return *response,
            };
            db::record_return_at_till(
                &pool,
                &at_till,
                key,
                request_id(&headers),
                body.sale_id,
                &lines,
                &body.reason,
            )
            .await
        }
        _ => return invalid_request(&headers),
    };
    command_response(&headers, COMMAND, recorded, StatusCode::CREATED)
}

async fn request(
    State(Refunds {
        api: Api { pool, limits },
        ..
    }): State<Refunds>,
    headers: HeaderMap,
    body: Result<Json<RefundBody>, JsonRejection>,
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
    let amount = match cash_amount(body.amount_minor, &body.currency) {
        Ok(amount) => amount,
        Err(err) => return refusal(&headers, err.code()),
    };
    let requested = db::request_cash_refund(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        body.return_id,
        amount,
    )
    .await;
    command_response(
        &headers,
        "request_cash_refund",
        requested,
        StatusCode::CREATED,
    )
}

async fn execute(
    State(Refunds {
        api: Api { pool, limits },
        ..
    }): State<Refunds>,
    headers: HeaderMap,
    Path(refund_id): Path<Uuid>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let executed =
        db::execute_cash_refund(&pool, &cashier, key, request_id(&headers), refund_id).await;
    command_response(&headers, "execute_cash_refund", executed, StatusCode::OK)
}

/// A read through either kind of token, or `missing` when there is none the
/// reader may see.
fn read_response(
    headers: &HeaderMap,
    what: &'static str,
    missing: &'static str,
    read: Result<Option<Value>, CommandError>,
) -> Response {
    match read {
        Ok(Some(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(None) => refusal(headers, missing),
        Err(CommandError::Refused(code)) => refusal(headers, code),
        Err(CommandError::Database(err)) => error::internal(headers, &err, what),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(headers)
        }
    }
}

async fn read_return(
    State(Refunds {
        api: Api { pool, limits },
        ..
    }): State<Refunds>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let Ok(Path(id)) = path else {
        return refusal(&headers, "return_not_found");
    };
    let read = match &reader {
        Reader::Member(signed_in) => {
            db::read_return(&pool, SaleReader::Member(signed_in), id).await
        }
        Reader::Terminal(cashier) => {
            db::read_return(&pool, SaleReader::Terminal(cashier), id).await
        }
    };
    read_response(&headers, "read_return", "return_not_found", read)
}

async fn read_refund(
    State(Refunds {
        api: Api { pool, limits },
        ..
    }): State<Refunds>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Response {
    let reader = match reader(&pool, &limits, &headers).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let Ok(Path(id)) = path else {
        return refusal(&headers, "refund_not_found");
    };
    let read = match &reader {
        Reader::Member(signed_in) => {
            db::read_cash_refund(&pool, SaleReader::Member(signed_in), id).await
        }
        Reader::Terminal(cashier) => {
            db::read_cash_refund(&pool, SaleReader::Terminal(cashier), id).await
        }
    };
    read_response(&headers, "read_cash_refund", "refund_not_found", read)
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_retail::db::{DecidedRefund, SaleLineRequest};
    use scanpay_retail::domain::sale::ClientFigures;
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_tx::{Outcome, authenticate_cashier};
    use scanpay_types::{IdempotencyKey, OrganizationId};
    use serde_json::{Value, json};
    use sqlx::{PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_refunds_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    /// Returns, with the catalogue and stock a restocked return is read back
    /// through.
    async fn router() -> Router {
        let api = crate::caller::Api::for_tests(pool().await);
        crate::app(
            routes(api.clone(), pepper())
                .merge(crate::products::routes(api.clone()))
                .merge(crate::stock::routes(api.clone()))
                .merge(crate::sales::routes(api.clone(), false, pepper()))
                .merge(crate::receipts::routes(api)),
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

    async fn bearer(who: &SeededUser, org: OrganizationId) -> String {
        testing::seed_bound_bearer(&options().await, who, org).await
    }

    async fn at_till(who: &SeededUser, org: OrganizationId, till: Uuid) -> String {
        let options = options().await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        testing::seed_cashier_session(&options, who, org, device)
            .await
            .bearer
    }

    fn pepper() -> scanpay_shared::domain::pin::PinPepper {
        scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap()
    }

    fn idem() -> IdempotencyKey {
        Uuid::now_v7().to_string().parse().unwrap()
    }

    fn ok(completed: Result<scanpay_tx::Completed, CommandError>) -> Value {
        match completed.map(|c| c.outcome) {
            Ok(Outcome::Succeeded(value)) => value,
            other => panic!("{other:?}"),
        }
    }

    /// A shop with an owner, a manager and a cashier (bearers), the
    /// cashier's till open, and a completed sale of two sodas (K30).
    struct Shop {
        org: OrganizationId,
        owner: String,
        manager: String,
        manager_id: Uuid,
        manager_user: SeededUser,
        cashier_member: String,
        cashier: String,
        sale: Uuid,
    }

    async fn shop(n: u32) -> Shop {
        let options = options().await;
        let pool = pool().await;
        let owner = user(n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let till = testing::seed_till(&options, org).await;
        let manager = member(org, n + 1, "manager").await;
        let cashier_user = member(org, n + 2, "cashier").await;
        let cashier = at_till(&cashier_user, org, till).await;
        let soda = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1)",
        )
        .bind(soda)
        .bind(org.as_uuid())
        .execute(
            &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        let token = cashier.trim_start_matches("Bearer ").parse().unwrap();
        let at = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        ok(db::open_till_session(
            &pool,
            &at,
            idem(),
            "req",
            till,
            cash_amount(0, "ZMW").unwrap(),
        )
        .await);
        let sale = Uuid::now_v7();
        ok(db::create_sale(
            &pool,
            &at,
            "req",
            sale,
            &[SaleLineRequest {
                product_id: soda,
                quantity: 2,
            }],
        )
        .await);
        let k = |m| cash_amount(m, "ZMW").unwrap();
        ok(db::tender_sale(
            &pool,
            &at,
            idem(),
            "req",
            sale,
            ClientFigures {
                payable: k(3_000),
                cash_received: k(3_000),
                change: k(0),
            },
        )
        .await);
        Shop {
            org,
            owner: bearer(&owner, org).await,
            manager: bearer(&manager, org).await,
            manager_id: manager.user_id,
            manager_user: manager,
            cashier_member: bearer(&cashier_user, org).await,
            cashier,
            sale,
        }
    }

    /// A completed cash sale of `quantity` sodas at the till, as the cashier.
    async fn sell_soda(cashier: &str, soda: Uuid, quantity: u32, total: i64) -> Uuid {
        let pool = pool().await;
        let token = cashier.trim_start_matches("Bearer ").parse().unwrap();
        let at = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        let sale = Uuid::now_v7();
        ok(db::create_sale(
            &pool,
            &at,
            "req",
            sale,
            &[SaleLineRequest {
                product_id: soda,
                quantity,
            }],
        )
        .await);
        let k = |m| cash_amount(m, "ZMW").unwrap();
        ok(db::tender_sale(
            &pool,
            &at,
            idem(),
            "req",
            sale,
            ClientFigures {
                payable: k(total),
                cash_received: k(total),
                change: k(0),
            },
        )
        .await);
        sale
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-refunds")
            .header("content-type", "application/json")
            .header("authorization", bearer);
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

    async fn code(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-refunds", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    fn key() -> String {
        Uuid::now_v7().to_string()
    }

    fn a_return(sale: Uuid, quantity: u32) -> Value {
        json!({ "sale_id": sale, "lines": [{ "line_no": 1, "quantity": quantity }], "reason": "Damaged" })
    }

    fn a_refund(ret: &str, amount: i64) -> Value {
        json!({ "return_id": ret, "currency": "ZMW", "amount_minor": amount })
    }

    /// workflow's approval reaching retail, as the worker delivers it.
    async fn approve(org: OrganizationId, refund: &str, approver: Uuid) {
        ok(db::record_refund_decision(
            &pool().await,
            org,
            Uuid::now_v7(),
            "req",
            DecidedRefund {
                approval_id: Uuid::now_v7(),
                refund_id: refund.parse().unwrap(),
                approved: true,
                approver_user_id: approver,
            },
        )
        .await);
    }

    /// POS-26 (review finding 4): returns and cash refunds are Retail's
    /// lifecycle, refused `product_not_enabled` once the organization runs
    /// another product.
    #[tokio::test]
    async fn pos_26_returns_and_refunds_are_refused_outside_retail() {
        let router = router().await;
        let shop = shop(90).await;
        testing::seed_product(
            &options().await,
            shop.org,
            scanpay_types::Product::Restaurant,
        )
        .await;
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&key()),
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(
            code(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let response = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{}/execute", Uuid::now_v7()),
            &shop.cashier,
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            code(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
    }

    #[tokio::test]
    async fn pos14_pos15_a_return_then_a_refund_requested_approved_and_paid_out() {
        let router = router().await;
        let shop = shop(1).await;

        let k = key();
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(a_return(shop.sale, 2)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let returned = json_body(response).await;
        assert_eq!(returned["amount_minor"], 3_000);
        let replay = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(a_return(shop.sale, 2)),
        )
        .await;
        assert_eq!(json_body(replay).await, returned);
        let other = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(
            code(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let ret = returned["return_id"].as_str().unwrap().to_owned();
        let read = send(
            &router,
            "GET",
            &format!("/v1/returns/{ret}"),
            &shop.owner,
            None,
            None,
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);
        assert_eq!(json_body(read).await, returned);

        let k = key();
        let response = send(
            &router,
            "POST",
            "/v1/cash-refunds",
            &shop.cashier,
            Some(&k),
            Some(a_refund(&ret, 3_000)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let requested = json_body(response).await;
        assert_eq!(requested["state"], "requested");
        let replay = send(
            &router,
            "POST",
            "/v1/cash-refunds",
            &shop.cashier,
            Some(&k),
            Some(a_refund(&ret, 3_000)),
        )
        .await;
        assert_eq!(json_body(replay).await, requested);
        let refund = requested["refund_id"].as_str().unwrap().to_owned();

        let early = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{refund}/execute"),
            &shop.cashier,
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            code(early, StatusCode::CONFLICT).await,
            "refund_not_authorized"
        );
        approve(shop.org, &refund, shop.manager_id).await;

        let k = key();
        let paid = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{refund}/execute"),
            &shop.cashier,
            Some(&k),
            None,
        )
        .await;
        assert_eq!(paid.status(), StatusCode::OK);
        let paid = json_body(paid).await;
        assert_eq!(paid["state"], "executed");
        let replay = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{refund}/execute"),
            &shop.cashier,
            Some(&k),
            None,
        )
        .await;
        assert_eq!(json_body(replay).await, paid);
        let read = send(
            &router,
            "GET",
            &format!("/v1/cash-refunds/{refund}"),
            &shop.cashier,
            None,
            None,
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);
        assert_eq!(json_body(read).await, paid);

        // The list and the receipt say what came back, at the till and on a phone.
        for token in [&shop.cashier, &shop.owner] {
            let list = send(&router, "GET", "/v1/sales", token, None, None).await;
            assert_eq!(list.status(), StatusCode::OK);
            let row = json_body(list).await["sales"][0].clone();
            assert_eq!(row["sale_id"], shop.sale.to_string());
            assert_eq!(row["refunded_minor"], 3_000);
            let number = row["receipt_number"].as_str().unwrap();
            let receipt = send(
                &router,
                "GET",
                &format!("/v1/receipts/{number}"),
                token,
                None,
                None,
            )
            .await;
            assert_eq!(receipt.status(), StatusCode::OK);
            let receipt = json_body(receipt).await;
            assert_eq!(receipt["refunded_minor"], 3_000);
            assert_eq!(receipt["lines"][0]["returned_quantity"], 2);
        }
    }

    #[tokio::test]
    async fn pos13_a_return_puts_back_only_the_lines_marked_restock() {
        let router = router().await;
        let shop = shop(50).await;
        let soda: Uuid =
            sqlx::query_scalar("SELECT id FROM retail.products WHERE organization_id = $1")
                .bind(shop.org.as_uuid())
                .fetch_one(
                    &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
                        .await
                        .unwrap(),
                )
                .await
                .unwrap();
        let tracked = send(
            &router,
            "POST",
            &format!("/v1/products/{soda}/stock/tracking"),
            &shop.owner,
            Some(&key()),
            Some(json!({ "count": 10 })),
        )
        .await;
        assert_eq!(tracked.status(), StatusCode::OK);
        let on_hand = async || -> Value {
            let page = send(&router, "GET", "/v1/products", &shop.owner, None, None).await;
            json_body(page).await["products"][0]["stock_on_hand"].clone()
        };

        // Sold before tracking began: the count was taken without these, so
        // putting them back on the shelf adds to it, and the return says so.
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&key()),
            Some(json!({
                "sale_id": shop.sale,
                "lines": [{ "line_no": 1, "quantity": 1, "restock": true }],
                "reason": "Unopened"
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(json_body(response).await["lines"][0]["restock"], true);
        assert_eq!(on_hand().await, 11);

        // Sold while tracked: two sodas leave the shelf.
        let sale = sell_soda(&shop.cashier, soda, 2, 3_000).await;
        assert_eq!(on_hand().await, 9);

        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&key()),
            Some(a_return(sale, 1)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(response).await["lines"][0]["restock"],
            false,
            "left out means the goods are not put back"
        );
        assert_eq!(on_hand().await, 9);

        let k = key();
        let restocked = json!({
            "sale_id": sale,
            "lines": [{ "line_no": 1, "quantity": 1, "restock": true }],
            "reason": "Unopened"
        });
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(restocked.clone()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let returned = json_body(response).await;
        assert_eq!(returned["lines"][0]["restock"], true);
        assert_eq!(on_hand().await, 10);

        let replay = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(restocked),
        )
        .await;
        assert_eq!(json_body(replay).await, returned);
        assert_eq!(on_hand().await, 10, "a retry puts them back once");
        let flipped = json!({
            "sale_id": sale,
            "lines": [{ "line_no": 1, "quantity": 1, "restock": false }],
            "reason": "Unopened"
        });
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&k),
            Some(flipped),
        )
        .await;
        assert_eq!(
            code(response, StatusCode::CONFLICT).await,
            "idempotency_conflict",
            "restock is part of what the key stands for"
        );
        let bad = json!({
            "sale_id": sale,
            "lines": [{ "line_no": 1, "quantity": 1, "restock": "yes" }],
            "reason": "Unopened"
        });
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.manager,
            Some(&key()),
            Some(bad),
        )
        .await;
        assert_eq!(
            code(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn returns_and_refunds_answer_their_refusal_codes() {
        let router = router().await;
        let shop = shop(10).await;
        for (body, status, expected) in [
            (
                json!({ "sale_id": shop.sale, "lines": [], "reason": "x" }),
                StatusCode::BAD_REQUEST,
                "empty_return",
            ),
            (
                json!({ "sale_id": shop.sale, "lines": [{ "line_no": 1, "quantity": 1 }, { "line_no": 1, "quantity": 1 }], "reason": "x" }),
                StatusCode::BAD_REQUEST,
                "duplicate_line",
            ),
            (
                json!({ "sale_id": shop.sale, "lines": [{ "line_no": 1, "quantity": 1 }], "reason": " " }),
                StatusCode::BAD_REQUEST,
                "reason_required",
            ),
            (
                json!({ "sale_id": shop.sale, "lines": [{ "line_no": 7, "quantity": 1 }], "reason": "x" }),
                StatusCode::NOT_FOUND,
                "line_not_found",
            ),
            (
                a_return(Uuid::now_v7(), 1),
                StatusCode::NOT_FOUND,
                "sale_not_found",
            ),
            (
                a_return(shop.sale, 3),
                StatusCode::CONFLICT,
                "exceeds_returnable",
            ),
            (
                json!({ "sale_id": shop.sale }),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/returns",
                &shop.owner,
                Some(&key()),
                Some(body),
            )
            .await;
            assert_eq!(code(response, status).await, expected);
        }
        let no_key = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.owner,
            None,
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(
            code(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let cashier = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.cashier_member,
            Some(&key()),
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(code(cashier, StatusCode::FORBIDDEN).await, "not_permitted");
        let till_token = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.cashier,
            Some(&key()),
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(
            code(till_token, StatusCode::BAD_REQUEST).await,
            "invalid_request",
            "a till's token records a return only with a manager's PIN (slice 2)"
        );

        let returned = json_body(
            send(
                &router,
                "POST",
                "/v1/returns",
                &shop.owner,
                Some(&key()),
                Some(a_return(shop.sale, 1)),
            )
            .await,
        )
        .await;
        let ret = returned["return_id"].as_str().unwrap().to_owned();
        for (body, status, expected) in [
            (
                a_refund(&ret, 1_501),
                StatusCode::CONFLICT,
                "exceeds_refundable",
            ),
            (a_refund(&ret, 0), StatusCode::BAD_REQUEST, "amount_invalid"),
            (
                a_refund(&ret, -1),
                StatusCode::BAD_REQUEST,
                "amount_negative",
            ),
            (
                json!({ "return_id": ret, "currency": "USD", "amount_minor": 1 }),
                StatusCode::BAD_REQUEST,
                "unsupported_currency",
            ),
            (
                a_refund(&Uuid::now_v7().to_string(), 1),
                StatusCode::NOT_FOUND,
                "return_not_found",
            ),
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/cash-refunds",
                &shop.cashier,
                Some(&key()),
                Some(body),
            )
            .await;
            assert_eq!(code(response, status).await, expected);
        }
        let unknown = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{}/execute", Uuid::now_v7()),
            &shop.cashier,
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(
            code(unknown, StatusCode::NOT_FOUND).await,
            "refund_not_found"
        );
        let read = send(
            &router,
            "GET",
            &format!("/v1/cash-refunds/{}", Uuid::now_v7()),
            &shop.owner,
            None,
            None,
        )
        .await;
        assert_eq!(code(read, StatusCode::NOT_FOUND).await, "refund_not_found");
    }

    #[tokio::test]
    async fn pos15_a_payout_the_till_cant_cover_is_refused_insufficient_cash() {
        let router = router().await;
        let pool = pool().await;
        let shop = shop(40).await;
        // Cash up the sale's K30 and reopen the till with no float.
        let token = shop.cashier.trim_start_matches("Bearer ").parse().unwrap();
        let at = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
        let live = db::current_till_session(&pool, &at).await.unwrap().unwrap();
        let k = |m| cash_amount(m, "ZMW").unwrap();
        ok(db::close_till_session(&pool, &at, idem(), "req", live.till_session_id, k(3_000)).await);
        ok(db::open_till_session(&pool, &at, idem(), "req", live.till_id, k(0)).await);

        let returned = json_body(
            send(
                &router,
                "POST",
                "/v1/returns",
                &shop.owner,
                Some(&key()),
                Some(a_return(shop.sale, 1)),
            )
            .await,
        )
        .await;
        let ret = returned["return_id"].as_str().unwrap().to_owned();
        let requested = json_body(
            send(
                &router,
                "POST",
                "/v1/cash-refunds",
                &shop.cashier,
                Some(&key()),
                Some(a_refund(&ret, 1_500)),
            )
            .await,
        )
        .await;
        let refund = requested["refund_id"].as_str().unwrap().to_owned();
        approve(shop.org, &refund, shop.manager_id).await;

        let short = send(
            &router,
            "POST",
            &format!("/v1/cash-refunds/{refund}/execute"),
            &shop.cashier,
            Some(&key()),
            None,
        )
        .await;
        assert_eq!(code(short, StatusCode::CONFLICT).await, "insufficient_cash");
        let read = json_body(
            send(
                &router,
                "GET",
                &format!("/v1/cash-refunds/{refund}"),
                &shop.owner,
                None,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(read["state"], "authorized", "still unpaid");
    }

    #[tokio::test]
    async fn r08_another_organization_finds_no_sale_return_or_refund() {
        let router = router().await;
        let other = shop(30).await;
        let shop = shop(20).await;
        let returned = json_body(
            send(
                &router,
                "POST",
                "/v1/returns",
                &shop.owner,
                Some(&key()),
                Some(a_return(shop.sale, 1)),
            )
            .await,
        )
        .await;
        let ret = returned["return_id"].as_str().unwrap().to_owned();
        let response = send(
            &router,
            "POST",
            "/v1/returns",
            &other.owner,
            Some(&key()),
            Some(a_return(shop.sale, 1)),
        )
        .await;
        assert_eq!(
            code(response, StatusCode::NOT_FOUND).await,
            "sale_not_found"
        );
        let read = send(
            &router,
            "GET",
            &format!("/v1/returns/{ret}"),
            &other.owner,
            None,
            None,
        )
        .await;
        assert_eq!(code(read, StatusCode::NOT_FOUND).await, "return_not_found");
        let refund = send(
            &router,
            "POST",
            "/v1/cash-refunds",
            &other.cashier,
            Some(&key()),
            Some(a_refund(&ret, 1)),
        )
        .await;
        assert_eq!(
            code(refund, StatusCode::NOT_FOUND).await,
            "return_not_found"
        );
    }

    /// Slice 2 (ADR-018): at the till, the manager's PIN authorizes the
    /// return the cashier rings up, with the till's cashier token; a
    /// member's own token never carries someone's PIN.
    #[tokio::test]
    async fn slice_2_a_managers_pin_at_the_till_authorizes_a_return() {
        let router = router().await;
        let shop = shop(400).await;
        let pool = pool().await;
        let signed_in = scanpay_tx::authenticate(&pool, &shop.manager_user.token)
            .await
            .unwrap()
            .unwrap();
        ok(scanpay_shared::db::pin::set_pin(
            &pool,
            &signed_in,
            idem(),
            "req-pin",
            &"2580".parse().unwrap(),
            &pepper(),
            &scanpay_shared::domain::auth::AuthKey::new(&[7; 32]).unwrap(),
        )
        .await);
        let with_pin = |pin: &str| {
            let mut body = a_return(shop.sale, 1);
            body["approver"] = json!({ "user_id": shop.manager_id, "pin": pin });
            body
        };

        for (bearer, body, status, expected) in [
            (
                &shop.cashier,
                a_return(shop.sale, 1),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                &shop.cashier,
                with_pin("12"),
                StatusCode::BAD_REQUEST,
                "invalid_pin",
            ),
            (
                &shop.cashier,
                with_pin("1357"),
                StatusCode::UNAUTHORIZED,
                "pin_invalid",
            ),
            (
                &shop.manager,
                with_pin("2580"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/returns",
                bearer,
                Some(&key()),
                Some(body),
            )
            .await;
            assert_eq!(code(response, status).await, expected);
        }

        let k = key();
        let recorded = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.cashier,
            Some(&k),
            Some(with_pin("2580")),
        )
        .await;
        assert_eq!(recorded.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(recorded).await["authorized_by_user_id"],
            shop.manager_id.to_string()
        );
        let again = send(
            &router,
            "POST",
            "/v1/returns",
            &shop.cashier,
            Some(&k),
            Some(with_pin("2580")),
        )
        .await;
        assert_eq!(again.status(), StatusCode::CREATED, "a retry replays");
    }
}
