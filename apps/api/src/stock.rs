//! Stock (POS-13; decided by Mwapsam 21 Dec 2026): `POST` and `DELETE
//! /v1/products/{id}/stock/tracking` start and stop tracking, and `POST` and
//! `GET /v1/products/{id}/stock/movements` record goods received or an
//! adjustment and read the history. Sales and returns move stock by
//! themselves; there is no endpoint for that. `GET /v1/stock` reads the
//! levels, branch by branch.
//!
//! Each branch has its own stock (decided by Mwapsam 1 Jan 2027). A till works
//! on its own; a member names one with `branch_id`, unless the business has
//! only one (`branch_required`).
//!
//! Changing stock needs `stock.manage` (Owner, Manager). The opening count
//! also takes a till terminal's cashier token, so a Manager's PIN sign-in at
//! a till is enough (decided 27 Dec 2026, slice 2e); the rest take a
//! member's token only. The history needs
//! `sale.read` (every role but Cashier); the levels need `catalogue.read`, every
//! role, and also take a till terminal's token. Every check runs inside the transaction and the organization
//! comes from the session (R-01). Handlers authenticate, then check the key,
//! the id and the body, then call retail, so an unauthenticated caller learns
//! nothing. Reasons and bodies are never logged.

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
    db::{self, LevelCursor, ProductReader, StockFilter},
    domain::stock::{RecordedKind, RecordedMovement, StockRefusal, opening_count},
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn};
use serde::Deserialize;
use serde_json::json;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A count, or a quantity and a reason of at most 200 characters.
const BODY_LIMIT: usize = 4 * 1024;
/// Movements per page when none is asked for, and the most a page holds
/// (Proposed, 05 §2).
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;
/// Levels per page, as for products.
const LEVELS_DEFAULT: u16 = 100;
const LEVELS_MAX: u16 = 500;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/stock", get(levels))
        .route("/v1/products/{id}/stock/tracking", post(start).delete(stop))
        .route("/v1/products/{id}/stock/movements", post(record).get(list))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    count: i64,
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchQuery {
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LevelsQuery {
    branch_id: Option<Uuid>,
    /// An `as_of` this list returned.
    changed_since: Option<String>,
    cursor: Option<String>,
    limit: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Received,
    Adjustment,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovementBody {
    kind: Kind,
    quantity: i64,
    reason: Option<String>,
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQuery {
    branch_id: Option<Uuid>,
    before: Option<i64>,
    limit: Option<u16>,
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "session_not_active" => (
            StatusCode::UNAUTHORIZED,
            "this cashier session has ended; sign in at the till again",
        ),
        "device_not_bound" => (
            StatusCode::FORBIDDEN,
            "this device isn't enrolled in this organization",
        ),
        "device_revoked" => (StatusCode::FORBIDDEN, "this device has been revoked"),
        "product_not_found" => (StatusCode::NOT_FOUND, "no such product here"),
        "branch_not_found" => (
            StatusCode::NOT_FOUND,
            "no such branch here, or not this till's",
        ),
        "full_read_needed" => (
            StatusCode::CONFLICT,
            "that was read for another branch; read this one in full",
        ),
        "branch_required" => (
            StatusCode::CONFLICT,
            "this business has several branches; say which one",
        ),
        "stock_already_tracked" => (
            StatusCode::CONFLICT,
            "this product's stock is already tracked",
        ),
        "stock_not_tracked" => (StatusCode::CONFLICT, "this product's stock isn't tracked"),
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

fn invalid(headers: &HeaderMap, err: StockRefusal) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        err.code(),
        &err.to_string(),
    )
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A command's result as a response, logged by command, product and
/// organization ids and outcome only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    organization_id: &str,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key,
                aggregate_id = result["product_id"].as_str().unwrap_or_default(),
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key, organization_id, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key, organization_id, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(
                command_key,
                organization_id,
                refusal = "idempotency_conflict"
            );
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

fn organization_of(signed_in: &SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

/// A malformed id is no product here.
fn product_id(id: Result<Path<Uuid>, PathRejection>) -> Option<Uuid> {
    id.ok().map(|Path(id)| id)
}

async fn start(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<StartBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Some(product_id) = product_id(id) else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let count = match opening_count(body.count) {
        Ok(count) => count,
        Err(err) => return invalid(&headers, err),
    };
    let stock = (product_id, body.branch_id);
    let result =
        db::start_stock_tracking(&pool, &caller, key, request_id(&headers), stock, count).await;
    command_response(
        &headers,
        "start_stock_tracking",
        &caller.organization_id(),
        result,
        StatusCode::OK,
    )
}

async fn stop(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<BranchQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Some(product_id) = product_id(id) else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Query(BranchQuery { branch_id })) = query else {
        return invalid_request(&headers);
    };
    let stock = (product_id, branch_id);
    let result = db::stop_stock_tracking(&pool, &signed_in, key, request_id(&headers), stock).await;
    command_response(
        &headers,
        "stop_stock_tracking",
        &organization_of(&signed_in),
        result,
        StatusCode::OK,
    )
}

async fn record(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<MovementBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Some(product_id) = product_id(id) else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let kind = match body.kind {
        Kind::Received => RecordedKind::Received,
        Kind::Adjustment => RecordedKind::Adjustment,
    };
    let movement = match RecordedMovement::parse(kind, body.quantity, body.reason.as_deref()) {
        Ok(movement) => movement,
        Err(err) => return invalid(&headers, err),
    };
    let result = db::record_stock_movement(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        (product_id, body.branch_id),
        &movement,
    )
    .await;
    command_response(
        &headers,
        "record_stock_movement",
        &organization_of(&signed_in),
        result,
        StatusCode::CREATED,
    )
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(product_id) = product_id(id) else {
        return refusal(&headers, "product_not_found");
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let stock = (product_id, query.branch_id);
    match db::list_stock_movements(&pool, &signed_in, stock, query.before, limit).await {
        Ok(page) => (StatusCode::OK, Json(json!(page))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_stock_movements"),
        // A read stores no key.
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// `GET /v1/stock`: the levels of a till's own branch, or for a member of one
/// branch or all of them, by product then branch.
async fn levels(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<LevelsQuery>, QueryRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(LEVELS_DEFAULT);
    let Ok(after) = query
        .cursor
        .as_deref()
        .map(str::parse::<LevelCursor>)
        .transpose()
    else {
        return invalid_request(&headers);
    };
    if !(1..=LEVELS_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    let filter = match StockFilter::parse(query.branch_id, query.changed_since.as_deref()) {
        Ok(filter) => filter,
        Err(err) => return invalid(&headers, err),
    };
    let who = match &caller {
        Reader::Member(signed_in) => ProductReader::Member(signed_in),
        Reader::Terminal(cashier) => ProductReader::Terminal(cashier),
    };
    match db::list_stock_levels(&pool, who, &filter, after, limit).await {
        Ok(page) => (StatusCode::OK, Json(json!(page))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_stock_levels"),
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
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::caller::Api;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_stock_test"))
            .await
            .clone()
    }

    /// Products and stock together: the router a till and an office share.
    async fn router() -> Router {
        let api = Api::for_tests(testing::app_pool(&options().await, 2).await);
        crate::app(super::routes(api.clone()).merge(crate::products::routes(api)))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn organization(owner: &SeededUser) -> OrganizationId {
        testing::seed_organization(&options().await, owner.user_id, "active").await
    }

    async fn bound(user: &SeededUser, org: OrganizationId) -> String {
        testing::seed_bound_bearer(&options().await, user, org).await
    }

    /// `role`'s member token in `org`.
    async fn member(org: OrganizationId, n: u32, role: &str) -> String {
        let who = user(n).await;
        testing::seed_member(&options().await, org, who.user_id, role, "active").await;
        bound(&who, org).await
    }

    /// A till terminal's cashier token.
    async fn terminal(who: &SeededUser, org: OrganizationId, seed: u8) -> String {
        let options = options().await;
        let till = testing::seed_till(&options, org).await;
        let device = testing::seed_device(&options, org, till, &[seed; 8]).await;
        testing::seed_cashier_session(&options, who, org, device)
            .await
            .bearer
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
        body: Option<&str>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-stock")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_owned()));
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

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-stock", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn new_product(router: &Router, bearer: &str, n: u32, name: &str) -> String {
        let body = json!({ "name": name, "unit_price_minor": 1500, "currency": "ZMW" });
        let response = send(
            router,
            "POST",
            "/v1/products",
            Some(bearer),
            Some(&key(n)),
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["product_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn track(
        router: &Router,
        bearer: &str,
        n: u32,
        product: &str,
        body: Value,
    ) -> Response<Body> {
        let uri = format!("/v1/products/{product}/stock/tracking");
        send(
            router,
            "POST",
            &uri,
            Some(bearer),
            Some(&key(n)),
            Some(&body.to_string()),
        )
        .await
    }

    async fn untrack(router: &Router, bearer: &str, n: u32, product: &str) -> Response<Body> {
        let uri = format!("/v1/products/{product}/stock/tracking");
        send(router, "DELETE", &uri, Some(bearer), Some(&key(n)), None).await
    }

    async fn record(
        router: &Router,
        bearer: &str,
        n: u32,
        product: &str,
        body: Value,
    ) -> Response<Body> {
        let uri = format!("/v1/products/{product}/stock/movements");
        send(
            router,
            "POST",
            &uri,
            Some(bearer),
            Some(&key(n)),
            Some(&body.to_string()),
        )
        .await
    }

    async fn history(
        router: &Router,
        bearer: Option<&str>,
        product: &str,
        query: &str,
    ) -> Response<Body> {
        let uri = format!("/v1/products/{product}/stock/movements{query}");
        send(router, "GET", &uri, bearer, None, None).await
    }

    async fn on_hand(router: &Router, bearer: &str, product: &str) -> Value {
        let response = send(router, "GET", "/v1/products", Some(bearer), None, None).await;
        let page = json_body(response).await;
        page["products"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["product_id"] == product)
            .map(|p| p["stock_on_hand"].clone())
            .unwrap()
    }

    #[tokio::test]
    async fn pos13_an_owner_tracks_receives_adjusts_reads_the_history_and_stops() {
        let router = router().await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 1, "Soda").await;
        assert_eq!(on_hand(&router, &bearer, &soda).await, Value::Null);

        let response = track(&router, &bearer, 2, &soda, json!({ "count": 5 })).await;
        assert_eq!(response.status(), StatusCode::OK);
        let product = json_body(response).await;
        assert_eq!(product["product_id"], soda.as_str());
        assert_eq!(product["stock_on_hand"], 5);

        let response = record(
            &router,
            &bearer,
            3,
            &soda,
            json!({ "kind": "received", "quantity": 10, "reason": "Delivery 12" }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let received = json_body(response).await;
        assert_eq!(received["kind"], "received");
        assert_eq!(
            (received["quantity"].as_i64(), received["on_hand"].as_i64()),
            (Some(10), Some(15))
        );
        assert_eq!(received["reason"], "Delivery 12");

        let response = record(
            &router,
            &bearer,
            4,
            &soda,
            json!({ "kind": "adjustment", "quantity": -20, "reason": "Stock take" }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            json_body(response).await["on_hand"],
            -5,
            "the level may go below zero"
        );
        assert_eq!(on_hand(&router, &bearer, &soda).await, -5);

        let response = history(&router, Some(&bearer), &soda, "").await;
        assert_eq!(response.status(), StatusCode::OK);
        let page = json_body(response).await;
        let kinds: Vec<_> = page["movements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["kind"].as_str().unwrap(), m["quantity"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            kinds,
            [("adjustment", -20), ("received", 10), ("opening_count", 5)],
            "newest first"
        );
        assert_eq!(page["next_cursor"], Value::Null);

        let response = untrack(&router, &bearer, 5, &soda).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["stock_on_hand"], Value::Null);
        let response = history(&router, Some(&bearer), &soda, "").await;
        assert_eq!(
            json_body(response).await["movements"]
                .as_array()
                .unwrap()
                .len(),
            3,
            "the history is kept"
        );
    }

    #[tokio::test]
    async fn pos13_a_retry_returns_the_same_result_and_another_body_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 10, "Soda").await;

        let first =
            json_body(track(&router, &bearer, 11, &soda, json!({ "count": 5 })).await).await;
        let again = track(&router, &bearer, 11, &soda, json!({ "count": 5 })).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(json_body(again).await, first);
        let response = track(&router, &bearer, 11, &soda, json!({ "count": 6 })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let body = json!({ "kind": "received", "quantity": 3 });
        let first = json_body(record(&router, &bearer, 12, &soda, body.clone()).await).await;
        let again = record(&router, &bearer, 12, &soda, body).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        let other = json!({ "kind": "received", "quantity": 4 });
        let response = record(&router, &bearer, 12, &soda, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(on_hand(&router, &bearer, &soda).await, 8, "counted once");
        let replay = track(&router, &bearer, 11, &soda, json!({ "count": 5 })).await;
        assert_eq!(
            json_body(replay).await["stock_on_hand"],
            5,
            "a replay is the answer first given, not the level now"
        );

        let first = json_body(untrack(&router, &bearer, 13, &soda).await).await;
        let again = untrack(&router, &bearer, 13, &soda).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(json_body(again).await, first);
        let other = new_product(&router, &bearer, 14, "Bread").await;
        let response = untrack(&router, &bearer, 13, &other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn pos13_bad_requests_and_stored_refusals_each_have_a_code() {
        let router = router().await;
        let owner = user(3).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 20, "Soda").await;

        let long = "x".repeat(201);
        for (n, count) in (21..).zip([-1_i64, 1_000_001]) {
            let response = track(&router, &bearer, n, &soda, json!({ "count": count })).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "quantity_invalid",
                "count {count}"
            );
        }
        for (n, body) in (30..).zip([
            json!({}),
            json!({ "count": "5" }),
            json!({ "count": 5, "extra": 1 }),
        ]) {
            let response = track(&router, &bearer, n, &soda, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
        let response = send(
            &router,
            "POST",
            &format!("/v1/products/{soda}/stock/tracking"),
            Some(&bearer),
            None,
            Some(&json!({ "count": 1 }).to_string()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );

        // Nothing is tracked yet.
        let received = json!({ "kind": "received", "quantity": 1 });
        let response = record(&router, &bearer, 40, &soda, received.clone()).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "stock_not_tracked"
        );
        let response = untrack(&router, &bearer, 41, &soda).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "stock_not_tracked"
        );

        track(&router, &bearer, 42, &soda, json!({ "count": 0 })).await;
        let response = track(&router, &bearer, 43, &soda, json!({ "count": 9 })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "stock_already_tracked"
        );

        for (n, (body, code)) in (50..).zip([
            (
                json!({ "kind": "received", "quantity": 0 }),
                "quantity_invalid",
            ),
            (
                json!({ "kind": "received", "quantity": -1 }),
                "quantity_invalid",
            ),
            (
                json!({ "kind": "adjustment", "quantity": 0, "reason": "x" }),
                "quantity_invalid",
            ),
            (
                json!({ "kind": "adjustment", "quantity": 1_000_001, "reason": "x" }),
                "quantity_invalid",
            ),
            (
                json!({ "kind": "adjustment", "quantity": -1 }),
                "reason_required",
            ),
            (
                json!({ "kind": "adjustment", "quantity": -1, "reason": "  " }),
                "reason_required",
            ),
            (
                json!({ "kind": "adjustment", "quantity": -1, "reason": long }),
                "reason_too_long",
            ),
            (
                json!({ "kind": "adjustment", "quantity": -1, "reason": "a\nb" }),
                "reason_invalid",
            ),
            (json!({ "kind": "sold", "quantity": 1 }), "invalid_request"),
            (json!({ "kind": "received" }), "invalid_request"),
            (
                json!({ "kind": "received", "quantity": 1, "extra": true }),
                "invalid_request",
            ),
        ]) {
            let response = record(&router, &bearer, n, &soda, body.clone()).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                code,
                "{body}"
            );
        }
        let stranger = Uuid::now_v7().to_string();
        let response = track(&router, &bearer, 70, &stranger, json!({ "count": 1 })).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        let response = record(&router, &bearer, 71, &stranger, received).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        let response = untrack(&router, &bearer, 72, &stranger).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        let response = history(&router, Some(&bearer), &stranger, "").await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        let response = history(&router, Some(&bearer), "not-a-uuid", "").await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found",
            "a malformed id is no product"
        );
    }

    #[tokio::test]
    async fn r08_another_organizations_product_is_unknown_for_every_stock_call() {
        let router = router().await;
        let (a, b) = (user(4).await, user(5).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let soda = new_product(&router, &bearer_a, 80, "Soda").await;
        track(&router, &bearer_a, 81, &soda, json!({ "count": 5 })).await;

        let received = json!({ "kind": "received", "quantity": 1 });
        let responses = [
            track(&router, &bearer_b, 82, &soda, json!({ "count": 1 })).await,
            record(&router, &bearer_b, 83, &soda, received).await,
            untrack(&router, &bearer_b, 84, &soda).await,
            history(&router, Some(&bearer_b), &soda, "").await,
        ];
        for response in responses {
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "product_not_found"
            );
        }
        assert_eq!(on_hand(&router, &bearer_a, &soda).await, 5, "untouched");
    }

    #[tokio::test]
    async fn dec31_only_an_owner_or_manager_changes_stock_and_a_cashier_reads_no_history() {
        let router = router().await;
        let owner = user(6).await;
        let org = organization(&owner).await;
        let owner_bearer = bound(&owner, org).await;
        let soda = new_product(&router, &owner_bearer, 90, "Soda").await;
        track(&router, &owner_bearer, 91, &soda, json!({ "count": 5 })).await;
        let manager = member(org, 7, "manager").await;
        let cashier = member(org, 8, "cashier").await;
        let finance = member(org, 9, "finance").await;
        let viewer = member(org, 10, "viewer").await;

        for (n, who) in (100..).step_by(10).zip([&cashier, &finance, &viewer]) {
            let response = track(&router, who, n, &soda, json!({ "count": 1 })).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let body = json!({ "kind": "received", "quantity": 1 });
            let response = record(&router, who, n + 1, &soda, body).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let response = untrack(&router, who, n + 2, &soda).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            assert_eq!(on_hand(&router, who, &soda).await, 5, "every role sees it");
        }
        let response = history(&router, Some(&cashier), &soda, "").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        for who in [&finance, &viewer, &manager] {
            let response = history(&router, Some(who), &soda, "").await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let body = json!({ "kind": "received", "quantity": 2 });
        let response = record(&router, &manager, 200, &soda, body).await;
        assert_eq!(response.status(), StatusCode::CREATED, "a manager may");
        assert_eq!(on_hand(&router, &owner_bearer, &soda).await, 7);
    }

    #[tokio::test]
    async fn a_till_terminal_sees_the_level_but_neither_moves_stock_nor_reads_history() {
        let router = router().await;
        let owner = user(11).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 210, "Soda").await;
        track(&router, &bearer, 211, &soda, json!({ "count": 5 })).await;
        let till = terminal(&owner, org, 1).await;

        assert_eq!(on_hand(&router, &till, &soda).await, 5);
        let response = untrack(&router, &till, 212, &soda).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let body = json!({ "kind": "received", "quantity": 1 });
        let response = record(&router, &till, 213, &soda, body).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let response = history(&router, Some(&till), &soda, "").await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn pos13_a_manager_at_a_till_sets_the_opening_stock_and_a_cashier_there_does_not() {
        let router = router().await;
        let (owner, manager, cashier) = (user(30).await, user(31).await, user(32).await);
        let org = organization(&owner).await;
        for (who, role) in [(&manager, "manager"), (&cashier, "cashier")] {
            testing::seed_member(&options().await, org, who.user_id, role, "active").await;
        }
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 300, "Soda").await;

        let till = terminal(&cashier, org, 30).await;
        let response = track(&router, &till, 301, &soda, json!({ "count": 9 })).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );

        let till = terminal(&manager, org, 31).await;
        for _ in 0..2 {
            let response = track(&router, &till, 302, &soda, json!({ "count": 24 })).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(json_body(response).await["stock_on_hand"], 24);
        }
        let response = track(&router, &till, 302, &soda, json!({ "count": 25 })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let response = track(&router, &till, 303, &soda, json!({ "count": 25 })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "stock_already_tracked"
        );

        let stranger = user(33).await;
        let elsewhere = organization(&stranger).await;
        let till = terminal(&stranger, elsewhere, 32).await;
        let response = track(&router, &till, 304, &soda, json!({ "count": 1 })).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        assert_eq!(on_hand(&router, &bearer, &soda).await, 24, "untouched");
    }

    async fn stock(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/stock{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    /// Mwapsam, 1 Jan 2027: each branch must be accountable on its own.
    #[tokio::test]
    async fn u6_each_branch_has_its_own_stock_and_a_member_names_it() {
        let router = router().await;
        let (owner, cashier) = (user(60).await, user(61).await);
        let org = organization(&owner).await;
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 600, "Soda").await;
        // One branch: nobody has to name it.
        let counted = track(&router, &bearer, 601, &soda, json!({ "count": 9 })).await;
        assert_eq!(counted.status(), StatusCode::OK);
        let till = terminal(&cashier, org, 60).await;

        let second = Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO shared.branches (id, organization_id, code, name, status, is_default, \
               created_by_user_id, created_at, version) \
             VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
        )
        .bind(second)
        .bind(org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        let movements = format!("/v1/products/{soda}/stock/movements");
        let tracking = format!("/v1/products/{soda}/stock/tracking");
        let one = json!({ "kind": "received", "quantity": 1 });
        for (n, method, uri, body) in [
            (602, "POST", &tracking, Some(json!({ "count": 4 }))),
            (603, "POST", &movements, Some(one)),
            (604, "DELETE", &tracking, None),
            (605, "GET", &movements, None),
        ] {
            let body = body.map(|b| b.to_string());
            let k = key(n);
            let sent = send(
                &router,
                method,
                uri,
                Some(&bearer),
                Some(&k),
                body.as_deref(),
            )
            .await;
            assert_eq!(
                refusal(sent, StatusCode::CONFLICT).await,
                "branch_required",
                "{method} {uri}"
            );
        }
        let there = json!({ "count": 4, "branch_id": second });
        let counted = track(&router, &bearer, 606, &soda, there.clone()).await;
        assert_eq!(json_body(counted).await["stock_on_hand"], 4);
        let again = track(&router, &bearer, 606, &soda, there).await;
        assert_eq!(again.status(), StatusCode::OK, "a retry replays");
        let elsewhere = json!({ "count": 4 });
        assert_eq!(
            refusal(
                track(&router, &bearer, 606, &soda, elsewhere).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict",
            "another branch is another request"
        );
        let took = json!({ "kind": "received", "quantity": 2, "branch_id": second });
        let took = json_body(record(&router, &bearer, 607, &soda, took).await).await;
        assert_eq!(
            (&took["branch_id"], &took["on_hand"]),
            (&json!(second), &json!(6))
        );
        let query = format!("?branch_id={second}");
        let page = json_body(history(&router, Some(&bearer), &soda, &query).await).await;
        assert_eq!(page["movements"].as_array().unwrap().len(), 2);

        let all = json_body(stock(&router, Some(&bearer), "").await).await;
        assert_eq!(all["levels"].as_array().unwrap().len(), 2, "{all}");
        let first = json_body(stock(&router, Some(&bearer), "?limit=1").await).await;
        let cursor = first["next_cursor"].as_str().unwrap();
        let rest = stock(&router, Some(&bearer), &format!("?limit=1&cursor={cursor}")).await;
        let rest = json_body(rest).await;
        assert_eq!(rest["levels"][0], all["levels"][1]);
        assert!(rest["next_cursor"].is_null());
        let one = json_body(stock(&router, Some(&bearer), &query).await).await;
        assert_eq!(one["levels"][0]["on_hand"], 6);
        // A cashier at a till: their own branch, and no other.
        let own = json_body(stock(&router, Some(&till), "").await).await;
        assert_eq!(own["levels"].as_array().unwrap().len(), 1);
        assert_eq!(own["levels"][0]["on_hand"], 9);
        assert_eq!(
            refusal(
                stock(&router, Some(&till), &query).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
        assert_eq!(on_hand(&router, &till, &soda).await, 9);
        assert_eq!(on_hand(&router, &bearer, &soda).await, Value::Null);

        let stopped = send(
            &router,
            "DELETE",
            &format!("{tracking}{query}"),
            Some(&bearer),
            Some(&key(608)),
            None,
        )
        .await;
        assert_eq!(stopped.status(), StatusCode::OK);
        let as_of = all["as_of"].as_str().unwrap();
        let changed = stock(&router, Some(&bearer), &format!("?changed_since={as_of}")).await;
        let changed = json_body(changed).await;
        let elsewhere = one["as_of"].as_str().unwrap();
        assert_eq!(
            refusal(
                stock(&router, Some(&till), &format!("?changed_since={elsewhere}")).await,
                StatusCode::CONFLICT
            )
            .await,
            "full_read_needed"
        );
        let gone = changed["levels"].as_array().unwrap().iter();
        let gone = gone.filter(|l| l["tracked"] == false && l["on_hand"].is_null());
        assert_eq!(gone.count(), 1, "{changed}");
    }

    #[tokio::test]
    async fn u6_bad_stock_reads_are_refused_and_another_organization_shows_nothing() {
        let router = router().await;
        let owner = user(65).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        for (query, code) in [
            ("?limit=0", "invalid_request"),
            ("?limit=501", "invalid_request"),
            ("?cursor=nope", "invalid_request"),
            ("?branch_id=nope", "invalid_request"),
            ("?product=1", "invalid_request"),
            ("?changed_since=yesterday", "changed_since_invalid"),
            (
                "?changed_since=2027-01-01T00:00:00Z",
                "changed_since_invalid",
            ),
        ] {
            let refused = stock(&router, Some(&bearer), query).await;
            assert_eq!(
                refusal(refused, StatusCode::BAD_REQUEST).await,
                code,
                "{query}"
            );
        }
        assert_eq!(
            stock(&router, None, "").await.status(),
            StatusCode::UNAUTHORIZED
        );
        let soda = new_product(&router, &bearer, 650, "Soda").await;
        let counted = track(&router, &bearer, 651, &soda, json!({ "count": 9 })).await;
        assert_eq!(counted.status(), StatusCode::OK);
        let level = json_body(stock(&router, Some(&bearer), "").await).await["levels"][0].clone();
        let stranger = user(66).await;
        let other = bound(&stranger, organization(&stranger).await).await;
        let none = json_body(stock(&router, Some(&other), "").await).await;
        assert_eq!(none["levels"], json!([]));
        let theirs = format!("?branch_id={}", level["branch_id"].as_str().unwrap());
        assert_eq!(
            refusal(
                stock(&router, Some(&other), &theirs).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
    }

    #[tokio::test]
    async fn pos13_the_history_is_paged_newest_first_and_bad_paging_is_400() {
        let router = router().await;
        let owner = user(12).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let soda = new_product(&router, &bearer, 220, "Soda").await;
        track(&router, &bearer, 221, &soda, json!({ "count": 0 })).await;
        for (n, quantity) in (222..).zip([1, 2]) {
            let body = json!({ "kind": "received", "quantity": quantity });
            record(&router, &bearer, n, &soda, body).await;
        }

        let first = json_body(history(&router, Some(&bearer), &soda, "?limit=2").await).await;
        let seqs: Vec<_> = first["movements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["quantity"].as_i64().unwrap())
            .collect();
        assert_eq!(seqs, [2, 1]);
        let cursor = first["next_cursor"].as_i64().unwrap();
        let second = json_body(
            history(
                &router,
                Some(&bearer),
                &soda,
                &format!("?limit=2&before={cursor}"),
            )
            .await,
        )
        .await;
        assert_eq!(second["movements"][0]["kind"], "opening_count");
        assert_eq!(second["next_cursor"], Value::Null);

        for bad in [
            "?limit=0",
            "?limit=201",
            "?limit=x",
            "?before=x",
            "?other=1",
        ] {
            let response = history(&router, Some(&bearer), &soda, bad).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn without_a_valid_token_it_is_401_before_the_key_and_body() {
        let router = router().await;
        let id = Uuid::now_v7();
        for (method, uri) in [
            ("POST", format!("/v1/products/{id}/stock/tracking")),
            ("DELETE", format!("/v1/products/{id}/stock/tracking")),
            ("POST", format!("/v1/products/{id}/stock/movements")),
            ("GET", format!("/v1/products/{id}/stock/movements?limit=0")),
        ] {
            let response = send(&router, method, &uri, None, None, Some("not json")).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_with_no_organization_is_403_organization_not_selected() {
        let router = router().await;
        let someone = user(13).await;
        let id = Uuid::now_v7().to_string();
        let response = track(&router, &someone.bearer, 230, &id, json!({ "count": 1 })).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
        let response = history(&router, Some(&someone.bearer), &id, "").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
    }
}
