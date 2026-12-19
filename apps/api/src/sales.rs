//! Phase 1 cash sales (04 §8.4; POS-02 to POS-06; CR-V20; 05 §2).
//!
//! With the cashier token (POS requests):
//! - `POST /v1/sales`: create a sale open with its lines, keyed by the
//!   device's sale id; answers the server's payable amount.
//! - `POST /v1/sales/{id}/tenders`: tender it in cash; completes it and
//!   issues its receipt number.
//! - `POST /v1/sales/{id}/void`: void it while open, with a reason.
//!
//! With the cashier token or a member's own token:
//! - `GET /v1/sales`: sale summaries, newest first, paged by cursor.
//! - `GET /v1/sales/{id}`: the sale, its lines, tender and receipt number.
//!
//! Every check runs inside the transaction; the organization comes from the
//! session, never the body (R-01). The handlers authenticate, then parse,
//! then call retail. Lines, amounts, reasons and bodies are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_retail::{
    db::{self, SaleLineRequest, SaleQuery, SaleReader},
    domain::{
        sale::{ClientFigures, SaleState},
        till_session::cash_amount,
    },
};
use scanpay_tx::{
    Cashier, CommandError, Completed, Outcome, SignedIn, authenticate, authenticate_cashier,
};
use serde::Deserialize;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::{bearer, idempotency_key},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// 200 lines with their ids; anything larger is refused before parsing.
const BODY_LIMIT: usize = 32 * 1024;
/// The sales list's page sizes (Proposed, 18 Dec 2026).
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;

pub fn routes(pool: PgPool) -> Router {
    Router::new()
        .route("/v1/sales", get(list).post(create))
        .route("/v1/sales/{id}", get(read))
        .route("/v1/sales/{id}/tenders", post(tender))
        .route("/v1/sales/{id}/void", post(void))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(pool)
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TenderBody {
    currency: String,
    payable_minor: i64,
    cash_received_minor: i64,
    change_minor: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoidBody {
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
    till_session_id: Option<Uuid>,
    state: Option<String>,
}

/// A POS request's cashier, from its cashier token. A user's access token
/// is not one, and gets 401. Boxed: a `Response` is large, and this is only
/// the refusal path.
pub(crate) async fn cashier(pool: &PgPool, headers: &HeaderMap) -> Result<Cashier, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate_cashier(pool, &token).await {
        Ok(Some(cashier)) => Ok(cashier),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}

/// A member's token, or else a till terminal's cashier token.
pub(crate) enum Reader {
    Member(SignedIn),
    Terminal(Cashier),
}

pub(crate) async fn reader(pool: &PgPool, headers: &HeaderMap) -> Result<Reader, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate(pool, &token).await {
        Ok(Some(signed_in)) => return Ok(Reader::Member(signed_in)),
        Ok(None) => {}
        Err(err) => return Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
    match authenticate_cashier(pool, &token).await {
        Ok(Some(cashier)) => Ok(Reader::Terminal(cashier)),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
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
        "product_inactive" => (
            StatusCode::CONFLICT,
            "a product on the sale is not sold any more",
        ),
        "session_closed" => (StatusCode::CONFLICT, "this till has no open session"),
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
            "the cash received is less than the payable amount",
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
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &headers).await {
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
    let created =
        db::create_sale(&pool, &cashier, request_id(&headers), body.sale_id, &lines).await;
    command_response(
        &headers,
        "create_sale",
        body.sale_id,
        created,
        StatusCode::CREATED,
    )
}

async fn tender(
    State(pool): State<PgPool>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<TenderBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let amount = |minor: i64| cash_amount(minor, &body.currency);
    let figures = match (
        amount(body.payable_minor),
        amount(body.cash_received_minor),
        amount(body.change_minor),
    ) {
        (Ok(payable), Ok(cash_received), Ok(change)) => ClientFigures {
            payable,
            cash_received,
            change,
        },
        (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
            return refusal(&headers, err.code());
        }
    };
    let tendered =
        db::tender_sale(&pool, &cashier, key, request_id(&headers), sale_id, figures).await;
    command_response(&headers, "tender_sale", sale_id, tendered, StatusCode::OK)
}

async fn void(
    State(pool): State<PgPool>,
    headers: HeaderMap,
    Path(sale_id): Path<Uuid>,
    body: Result<Json<VoidBody>, JsonRejection>,
) -> Response {
    let cashier = match cashier(&pool, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let voided = db::void_sale(
        &pool,
        &cashier,
        key,
        request_id(&headers),
        sale_id,
        &body.reason,
    )
    .await;
    command_response(&headers, "void_sale", sale_id, voided, StatusCode::OK)
}

async fn list(
    State(pool): State<PgPool>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let reader = match reader(&pool, &headers).await {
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
    let query = SaleQuery {
        after: query.cursor,
        limit,
        till_session_id: query.till_session_id,
        state,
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
    State(pool): State<PgPool>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let reader = match reader(&pool, &headers).await {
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
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use scanpay_shared::domain::auth::AuthKey;
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::{IdempotencyKey, OrganizationId};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    use super::*;
    use crate::pos::{self, PosState};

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

    /// The sales routes, and the till session routes for closing.
    async fn router() -> Router {
        let pool = pool().await;
        let pos = PosState {
            pool: pool.clone(),
            key: AuthKey::new(&[7; 32]).unwrap(),
        };
        crate::app(routes(pool).merge(pos::routes(pos)))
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
}
