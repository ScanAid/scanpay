//! Refunds of a paid Restaurant bill at a till (04 §8.4; V5; POS-14, POS-15;
//! 2 Jan 2027): `GET /v1/restaurant/receipts/{number}/refundable` finds what
//! can go back; `POST /v1/restaurant/bills/{id}/refunds` names dishes of the
//! bill and why; workflow's approval decides it (`/v1/approvals`, also with a
//! manager's PIN at the till); `POST /v1/restaurant/bill-refunds/{id}/execute`
//! pays it out of the open drawer. An organization that doesn't run
//! Restaurant is refused `product_not_enabled` (POS-26). The handler
//! authenticates, then parses, then calls retail. Nothing here logs an
//! amount or a reason.

use axum::{
    Json, Router,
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
    domain::restaurant_bill_refund::RefundedDish,
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, cashier, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    restaurant_bills::{self, NUMBER_MAX, missing_key},
};

/// 200 dishes and a reason; anything larger is refused before parsing.
const BODY_LIMIT: usize = 32 * 1024;

#[rustfmt::skip] // The documentation check reads one route a line.
pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/restaurant/receipts/{number}/refundable", get(refundable))
        .route("/v1/restaurant/bills/{id}/refunds", post(request))
        .route("/v1/restaurant/bill-refunds/{id}", get(read))
        .route("/v1/restaurant/bill-refunds/{id}/execute", post(execute))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DishBody {
    line_no: u16,
    quantity: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefundBody {
    lines: Vec<DishBody>,
    reason: String,
}

/// The refusals of a refund; the others are those of every bill endpoint.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "empty_return" => (StatusCode::BAD_REQUEST, "a refund names at least one dish"),
        "too_many_lines" => (StatusCode::BAD_REQUEST, "a refund has at most 200 lines"),
        "quantity_invalid" => (StatusCode::BAD_REQUEST, "each quantity is 1 to 9,999"),
        "duplicate_line" => (StatusCode::BAD_REQUEST, "a line of the bill appears twice"),
        "reason_required" => (StatusCode::BAD_REQUEST, "a refund needs a reason"),
        "reason_too_long" => (
            StatusCode::BAD_REQUEST,
            "a reason is at most 200 characters",
        ),
        "reason_invalid" => (
            StatusCode::BAD_REQUEST,
            "a reason can't contain control characters",
        ),
        "bill_not_found" => (StatusCode::NOT_FOUND, "no such bill here"),
        "line_not_found" => (StatusCode::NOT_FOUND, "no such line on this bill"),
        "refund_not_found" => (StatusCode::NOT_FOUND, "no such refund here"),
        "bill_not_paid" => (
            StatusCode::CONFLICT,
            "only a paid bill is refunded; every part of an equal split is paid first",
        ),
        "exceeds_returnable" => (
            StatusCode::CONFLICT,
            "more of a dish than was billed, counting other refunds",
        ),
        "exceeds_cash_paid" => (
            StatusCode::CONFLICT,
            "no cash of this bill is left to give back; refund the rest outside Scanpay",
        ),
        "other_refund_pending" => (
            StatusCode::CONFLICT,
            "another refund of this bill holds cash this one needs; ask again once it is decided",
        ),
        "refund_not_authorized" => (
            StatusCode::CONFLICT,
            "this refund isn't authorized, or was already paid out",
        ),
        "insufficient_cash" => (
            StatusCode::CONFLICT,
            "the till doesn't hold enough cash for this refund",
        ),
        _ => return restaurant_bills::refusal(headers, code),
    };
    refuse(headers, status, code, message)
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
    let code = match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, aggregate_id, outcome = "succeeded", replayed);
            return (status, Json(result)).into_response();
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        Err(CommandError::IdempotencyConflict) => "idempotency_conflict".to_owned(),
        Err(CommandError::Unauthenticated) => return unauthenticated(headers),
        Err(CommandError::Database(err)) => return error::internal(headers, &err, command_key),
    };
    info!(command_key, aggregate_id, refusal = code.as_str());
    refusal(headers, &code)
}

async fn request(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RefundBody>, JsonRejection>,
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
    let dishes = body
        .lines
        .iter()
        .map(|line| RefundedDish {
            line_no: line.line_no,
            quantity: line.quantity,
        })
        .collect();
    let requested = db::request_bill_refund(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        bill_id,
        dishes,
        &body.reason,
    )
    .await;
    command_response(
        &headers,
        "request_bill_refund",
        bill_id,
        requested,
        StatusCode::CREATED,
    )
}

/// What can go back of the bill on a customer's receipt, at any till.
async fn refundable(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    if number.len() > NUMBER_MAX {
        return refusal(&headers, "receipt_not_found");
    }
    match db::read_refundable_bill(&pool, &cashier, &number).await {
        Ok(Some(bill)) => (StatusCode::OK, Json(bill)).into_response(),
        Ok(None) => refusal(&headers, "receipt_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_refundable_bill"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// `sale.read` for a member, `refund.request` at a till.
async fn read(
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
    match db::read_bill_refund(&pool, as_reader, refund_id).await {
        Ok(Some(refund)) => (StatusCode::OK, Json(refund)).into_response(),
        Ok(None) => refusal(&headers, "refund_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_bill_refund"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn execute(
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
        db::execute_bill_refund(&pool, &cashier, key, request_id(&headers), refund_id).await;
    command_response(
        &headers,
        "execute_bill_refund",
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
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::{OrganizationId, Product};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::pos::{self, PosState};

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_restaurant_bill_refunds_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    async fn router() -> Router {
        let pool = pool().await;
        let pos = PosState::for_tests(pool.clone());
        let api = crate::caller::Api::for_tests(pool);
        crate::app(
            super::routes(api.clone())
                .merge(crate::restaurant_bills::routes(
                    api.clone(),
                    false,
                    pos.pepper.clone(),
                ))
                .merge(crate::restaurant_orders::routes(api, pos.pepper.clone()))
                .merge(pos::routes(pos)),
        )
    }

    struct Cafe {
        org: OrganizationId,
        owner: String,
        owner_user: Uuid,
        /// Opened the till session.
        host: String,
        waiter: String,
        /// A Viewer signed in at the till: asks for and pays out nothing.
        viewer: String,
        soda: Uuid,
    }

    async fn at_till(org: OrganizationId, till: Uuid, n: u32, role: &str) -> (SeededUser, String) {
        let options = options().await;
        let who = testing::seed_user(&options, n).await;
        testing::seed_member(&options, org, who.user_id, role, "active").await;
        let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
        let bearer = testing::seed_cashier_session(&options, &who, org, device)
            .await
            .bearer;
        (who, bearer)
    }

    async fn cafe(n: u32, product: Product) -> Cafe {
        let options = options().await;
        let owner_user = testing::seed_user(&options, n).await;
        let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
        testing::seed_product(&options, org, product).await;
        let till = testing::seed_till(&options, org).await;
        let owner = testing::seed_bound_bearer(&options, &owner_user, org).await;
        let (_, host) = at_till(org, till, n + 1, "cashier").await;
        let (_, waiter) = at_till(org, till, n + 2, "cashier").await;
        let (_, viewer) = at_till(org, till, n + 3, "viewer").await;
        let soda = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), \
               clock_timestamp(), 1)",
        )
        .bind(soda)
        .bind(org.as_uuid())
        .execute(&mut PgConnection::connect_with(&options).await.unwrap())
        .await
        .unwrap();
        let token = host.trim_start_matches("Bearer ").parse().unwrap();
        let cashier = scanpay_tx::authenticate_cashier(&pool().await, &token)
            .await
            .unwrap()
            .unwrap();
        scanpay_retail::db::open_till_session(
            &pool().await,
            &cashier,
            key().parse().unwrap(),
            "req",
            till,
            scanpay_retail::domain::till_session::cash_amount(0, "ZMW").unwrap(),
        )
        .await
        .unwrap();
        Cafe {
            org,
            owner,
            owner_user: owner_user.user_id,
            host,
            waiter,
            viewer,
            soda,
        }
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
            .header("x-request-id", "req-bill-refunds")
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

    async fn refused(response: Response<Body>, status: u16, code: &str) {
        let got = response.status();
        let body = json_body(response).await;
        assert_eq!((got.as_u16(), body["code"].as_str()), (status, Some(code)));
    }

    async fn made(response: Response<Body>, field: &str) -> String {
        let status = response.status();
        let body = json_body(response).await;
        assert!(status.is_success(), "{status}: {body}");
        body[field].as_str().unwrap().to_owned()
    }

    /// A bill of two sodas, K30, not yet paid.
    async fn billed(router: &Router, cafe: &Cafe) -> String {
        let order = Uuid::now_v7();
        let waiter = Some(cafe.waiter.as_str());
        let uri = "/v1/restaurant/orders";
        let opened = json!({ "order_id": order });
        made(
            send(router, "POST", uri, waiter, None, Some(opened)).await,
            "order_id",
        )
        .await;
        let lines = json!({ "product_id": cafe.soda, "quantity": 2 });
        let added = send(
            router,
            "POST",
            &format!("{uri}/{order}/lines"),
            waiter,
            Some(&key()),
            Some(lines),
        )
        .await;
        assert_eq!(added.status(), StatusCode::CREATED);
        let bill = send(
            router,
            "POST",
            &format!("{uri}/{order}/bill"),
            waiter,
            Some(&key()),
            None,
        )
        .await;
        made(bill, "bill_id").await
    }

    async fn paid(router: &Router, cafe: &Cafe) -> String {
        let bill = billed(router, cafe).await;
        let cash = json!({ "currency": "ZMW", "payable_minor": 3000,
                           "cash_received_minor": 3000, "change_minor": 0 });
        let tendered = send(
            router,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/tenders"),
            Some(&cafe.host),
            Some(&key()),
            Some(cash),
        )
        .await;
        assert_eq!(tendered.status(), StatusCode::OK);
        bill
    }

    fn one_soda() -> Value {
        json!({ "lines": [{ "line_no": 1, "quantity": 1 }], "reason": "flat" })
    }

    async fn ask(router: &Router, who: &str, bill: &str, key: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/refunds"),
            Some(who),
            Some(key),
            Some(body),
        )
        .await
    }

    async fn execute(router: &Router, who: &str, refund: &str, key: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/bill-refunds/{refund}/execute"),
            Some(who),
            Some(key),
            None,
        )
        .await
    }

    async fn read(router: &Router, who: &str, refund: &str) -> Response<Body> {
        let uri = format!("/v1/restaurant/bill-refunds/{refund}");
        send(router, "GET", &uri, Some(who), None, None).await
    }

    async fn approve(cafe: &Cafe, refund: &str) {
        scanpay_retail::db::record_bill_refund_decision(
            &pool().await,
            cafe.org,
            Uuid::now_v7(),
            "req",
            scanpay_retail::db::DecidedRefund {
                approval_id: Uuid::now_v7(),
                refund_id: refund.parse().unwrap(),
                approved: true,
                approver_user_id: cafe.owner_user,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pos14_a_bill_refund_is_requested_decided_and_paid_out() {
        let router = router().await;
        let cafe = cafe(40_000, Product::Restaurant).await;
        let bill = paid(&router, &cafe).await;
        let same = key();
        let first = ask(&router, &cafe.waiter, &bill, &same, one_soda()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["state"], "requested");
        assert_eq!(first["amount_minor"], 1_500);
        let again = ask(&router, &cafe.waiter, &bill, &same, one_soda()).await;
        assert_eq!(json_body(again).await, first, "the same key asks once");
        let other = json!({ "lines": [{ "line_no": 1, "quantity": 2 }], "reason": "flat" });
        refused(
            ask(&router, &cafe.waiter, &bill, &same, other).await,
            409,
            "idempotency_conflict",
        )
        .await;

        let refund = first["refund_id"].as_str().unwrap();
        refused(
            execute(&router, &cafe.host, refund, &key()).await,
            409,
            "refund_not_authorized",
        )
        .await;
        approve(&cafe, refund).await;
        refused(
            execute(&router, &cafe.waiter, refund, &key()).await,
            403,
            "not_permitted",
        )
        .await;
        let once = key();
        let out = execute(&router, &cafe.host, refund, &once).await;
        assert_eq!(out.status(), StatusCode::OK);
        let out = json_body(out).await;
        assert_eq!(out["state"], "executed");
        let replay = execute(&router, &cafe.host, refund, &once).await;
        assert_eq!(json_body(replay).await, out, "paid out once");
        refused(
            execute(&router, &cafe.host, &Uuid::now_v7().to_string(), &once).await,
            409,
            "idempotency_conflict",
        )
        .await;
        for who in [&cafe.owner, &cafe.waiter] {
            assert_eq!(json_body(read(&router, who, refund).await).await, out);
        }
        let uri = format!("/v1/restaurant/bills/{bill}");
        let shown = send(&router, "GET", &uri, Some(&cafe.waiter), None, None).await;
        assert_eq!(json_body(shown).await["refunds"], json!([out]));
    }

    #[test]
    fn pos15_a_refund_that_waits_for_another_is_a_conflict() {
        let answer = super::refusal(&axum::http::HeaderMap::new(), "other_refund_pending");
        assert_eq!(answer.status(), StatusCode::CONFLICT);
    }

    /// Any till of the organization refunds a bill, so a cashier there finds
    /// it from the customer's receipt (review of task 47, 2 Jan 2027). They
    /// learn what a refund names and nothing else of a colleague's bill.
    #[tokio::test]
    async fn pos14_a_cashier_at_another_till_finds_what_to_refund_by_the_receipt() {
        let router = router().await;
        let cafe = cafe(40_060, Product::Restaurant).await;
        let bill = paid(&router, &cafe).await;
        let uri = format!("/v1/restaurant/bills/{bill}");
        let shown = json_body(send(&router, "GET", &uri, Some(&cafe.host), None, None).await).await;
        let number = shown["receipt_number"].as_str().unwrap();
        let till = testing::seed_till(&options().await, cafe.org).await;
        let (_, other) = at_till(cafe.org, till, 40_065, "cashier").await;

        let receipt = format!("/v1/restaurant/receipts/{number}");
        refused(
            send(&router, "GET", &receipt, Some(&other), None, None).await,
            404,
            "receipt_not_found",
        )
        .await;
        let refundable = format!("{receipt}/refundable");
        let found = send(&router, "GET", &refundable, Some(&other), None, None).await;
        assert_eq!(found.status(), StatusCode::OK);
        let found = json_body(found).await;
        assert_eq!(
            found,
            json!({
                "bill_id": bill,
                "receipt_number": number,
                "currency": "ZMW",
                "refundable_lines": [{
                    "line_no": 1, "product_id": cafe.soda, "product_name": "Soda",
                    "unit_price_minor": 1_500, "quantity": 2, "refundable_quantity": 2,
                }],
            })
        );
        let asked = ask(&router, &other, &bill, &key(), one_soda()).await;
        assert_eq!(asked.status(), StatusCode::CREATED);
        let after = send(&router, "GET", &refundable, Some(&other), None, None).await;
        let after = json_body(after).await;
        assert_eq!(after["refundable_lines"][0]["refundable_quantity"], 1);

        // Another organization's till, a number nobody has, a Viewer, and a
        // member's own token.
        let stranger = self::cafe(40_070, Product::Restaurant).await;
        let none = "/v1/restaurant/receipts/B01-T99-000001/refundable";
        let long = format!("/v1/restaurant/receipts/{}/refundable", "9".repeat(200));
        for (who, uri, status, code) in [
            (
                &stranger.waiter,
                refundable.as_str(),
                404,
                "receipt_not_found",
            ),
            (&other, none, 404, "receipt_not_found"),
            (&other, long.as_str(), 404, "receipt_not_found"),
            (&cafe.viewer, refundable.as_str(), 403, "not_permitted"),
            (&cafe.owner, refundable.as_str(), 401, "unauthenticated"),
        ] {
            refused(
                send(&router, "GET", uri, Some(who), None, None).await,
                status,
                code,
            )
            .await;
        }
        let shop = self::cafe(40_080, Product::Retail).await;
        refused(
            send(&router, "GET", none, Some(&shop.waiter), None, None).await,
            403,
            "product_not_enabled",
        )
        .await;
    }

    #[tokio::test]
    async fn pos14_bill_refunds_are_refused_as_documented() {
        let router = router().await;
        let cafe = cafe(40_010, Product::Restaurant).await;
        let bill = paid(&router, &cafe).await;
        let unpaid = billed(&router, &cafe).await;
        let nothing = Uuid::now_v7().to_string();
        let line =
            |line_no: u32, quantity: u32| json!({ "line_no": line_no, "quantity": quantity });
        let body = |lines: Value, reason: &str| json!({ "lines": lines, "reason": reason });
        for (bill, body, status, code) in [
            (&bill, json!({ "reason": "flat" }), 400, "invalid_request"),
            (&bill, body(json!([]), "flat"), 400, "empty_return"),
            (
                &bill,
                body(json!([line(1, 0)]), "flat"),
                400,
                "quantity_invalid",
            ),
            (
                &bill,
                body(json!([line(1, 1), line(1, 1)]), "flat"),
                400,
                "duplicate_line",
            ),
            (
                &bill,
                body(json!(vec![line(1, 1); 201]), "flat"),
                400,
                "too_many_lines",
            ),
            (
                &bill,
                body(json!([line(1, 1)]), " "),
                400,
                "reason_required",
            ),
            (
                &bill,
                body(json!([line(1, 1)]), &"x".repeat(201)),
                400,
                "reason_too_long",
            ),
            (
                &bill,
                body(json!([line(1, 1)]), "a\u{7}"),
                400,
                "reason_invalid",
            ),
            (
                &bill,
                body(json!([line(2, 1)]), "flat"),
                404,
                "line_not_found",
            ),
            (
                &bill,
                body(json!([line(1, 3)]), "flat"),
                409,
                "exceeds_returnable",
            ),
            (&unpaid, one_soda(), 409, "bill_not_paid"),
            (&nothing, one_soda(), 404, "bill_not_found"),
        ] {
            refused(
                ask(&router, &cafe.waiter, bill, &key(), body).await,
                status,
                code,
            )
            .await;
        }
        refused(
            ask(&router, &cafe.viewer, &bill, &key(), one_soda()).await,
            403,
            "not_permitted",
        )
        .await;
        refused(
            execute(&router, &cafe.viewer, &nothing, &key()).await,
            403,
            "not_permitted",
        )
        .await;
        refused(
            execute(&router, &cafe.host, &nothing, &key()).await,
            404,
            "refund_not_found",
        )
        .await;
        refused(
            read(&router, &cafe.owner, &nothing).await,
            404,
            "refund_not_found",
        )
        .await;
        for uri in [
            format!("/v1/restaurant/bills/{bill}/refunds"),
            format!("/v1/restaurant/bill-refunds/{nothing}/execute"),
        ] {
            let body = uri.ends_with("refunds").then(one_soda);
            refused(
                send(&router, "POST", &uri, Some(&cafe.host), None, body.clone()).await,
                400,
                "invalid_idempotency_key",
            )
            .await;
            let anyone = send(&router, "POST", &uri, None, Some(&key()), body).await;
            assert_eq!(anyone.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn pos15_a_payout_needs_the_cash_and_an_open_session() {
        let router = router().await;
        let cafe = cafe(40_020, Product::Restaurant).await;
        let bill = paid(&router, &cafe).await;
        let asked = ask(&router, &cafe.waiter, &bill, &key(), one_soda()).await;
        let refund = made(asked, "refund_id").await;
        approve(&cafe, &refund).await;
        let till = testing::seed_till(&options().await, cafe.org).await;
        let (_, other) = at_till(cafe.org, till, 40_025, "cashier").await;
        refused(
            execute(&router, &other, &refund, &key()).await,
            409,
            "session_closed",
        )
        .await;
        let token = other.trim_start_matches("Bearer ").parse().unwrap();
        let cashier = scanpay_tx::authenticate_cashier(&pool().await, &token)
            .await
            .unwrap()
            .unwrap();
        scanpay_retail::db::open_till_session(
            &pool().await,
            &cashier,
            key().parse().unwrap(),
            "req",
            till,
            scanpay_retail::domain::till_session::cash_amount(0, "ZMW").unwrap(),
        )
        .await
        .unwrap();
        refused(
            execute(&router, &other, &refund, &key()).await,
            409,
            "insufficient_cash",
        )
        .await;
    }

    #[tokio::test]
    async fn r08_another_organizations_bill_and_refund_are_unknown() {
        let router = router().await;
        let cafe_a = cafe(40_030, Product::Restaurant).await;
        let cafe_b = cafe(40_040, Product::Restaurant).await;
        let bill = paid(&router, &cafe_a).await;
        refused(
            ask(&router, &cafe_b.waiter, &bill, &key(), one_soda()).await,
            404,
            "bill_not_found",
        )
        .await;
        let asked = ask(&router, &cafe_a.waiter, &bill, &key(), one_soda()).await;
        let refund = made(asked, "refund_id").await;
        approve(&cafe_a, &refund).await;
        for answer in [
            read(&router, &cafe_b.owner, &refund).await,
            execute(&router, &cafe_b.host, &refund, &key()).await,
        ] {
            refused(answer, 404, "refund_not_found").await;
        }
    }

    #[tokio::test]
    async fn pos26_bill_refunds_are_refused_outside_restaurant() {
        let router = router().await;
        let shop = cafe(40_050, Product::Retail).await;
        let nothing = Uuid::now_v7().to_string();
        for answer in [
            ask(&router, &shop.waiter, &nothing, &key(), one_soda()).await,
            read(&router, &shop.owner, &nothing).await,
            execute(&router, &shop.host, &nothing, &key()).await,
        ] {
            refused(answer, 403, "product_not_enabled").await;
        }
    }
}
