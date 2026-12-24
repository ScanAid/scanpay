//! `POST /v1/customers`, `GET /v1/customers`, `GET /v1/customers/{id}`,
//! `PATCH /v1/customers/{id}` and `POST /v1/customers/{id}/erase`: the
//! session organization's customer records (04 §8.2; V24, decided 24 Dec 2026).
//!
//! Creating, editing and erasing need `customer.manage` (Owner and Manager);
//! looking up needs `customer.read` (Owner, Manager, Cashier, Viewer). Every
//! check runs inside the transaction; the organization comes from the
//! session, never the body (R-01). A command stores only the customer's id,
//! and the answer is the customer's current record, so a retry after an erase
//! shows the blank record. Names, phones and notes are never logged.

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
use scanpay_commerce::{
    db,
    domain::customer::{CustomerChange, CustomerError, CustomerSearch, NewCustomer},
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A customer's fields; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;
/// Page size when none is asked for, and the most a page holds (Proposed,
/// 05 §2).
const PAGE_DEFAULT: u16 = 100;
const PAGE_MAX: u16 = 500;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/customers", get(list).post(create))
        .route("/v1/customers/{id}", get(read).patch(update))
        .route("/v1/customers/{id}/erase", post(erase))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    phone: Option<String>,
    note: Option<String>,
    /// The customer was told their details are kept; must be true.
    customer_informed: bool,
}

/// A field left out is `None`; for `phone` and `note`, `null` is
/// `Some(None)`: clear it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    version: i64,
    name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    note: Option<Option<String>>,
}

fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
    /// Part of a name, any case.
    q: Option<String>,
    phone: Option<String>,
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "customer_not_found" => (StatusCode::NOT_FOUND, "no such customer here"),
        "customer_phone_taken" => (
            StatusCode::CONFLICT,
            "another customer here already has this phone number",
        ),
        "customer_erased" => (StatusCode::CONFLICT, "this customer was erased"),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "the customer changed since you read it; read it again",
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

fn invalid(headers: &HeaderMap, err: CustomerError) -> Response {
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

fn organization_of(signed_in: &SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

/// A command's result as a response. A success answers with the customer's
/// current record, read after the command (never from the stored result,
/// which holds the id only). Logged by command, customer and organization
/// ids and outcome only.
async fn command_response(
    pool: &PgPool,
    headers: &HeaderMap,
    signed_in: &SignedIn,
    command_key: &'static str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    let organization_id = organization_of(signed_in);
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            let Some(customer_id) = result["customer_id"]
                .as_str()
                .and_then(|id| id.parse::<Uuid>().ok())
            else {
                return refusal(headers, "internal_error");
            };
            info!(
                command_key,
                aggregate_id = %customer_id,
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            match db::read_customer(pool, signed_in, customer_id).await {
                Ok(Some(customer)) => (success, Json(customer)).into_response(),
                Ok(None) => refusal(headers, "customer_not_found"),
                Err(CommandError::Refused(code)) => refusal(headers, code),
                Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
                Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
                    unauthenticated(headers)
                }
            }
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

async fn create(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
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
    let request = match NewCustomer::parse(
        &body.name,
        body.phone.as_deref(),
        body.note.as_deref(),
        body.customer_informed,
    ) {
        Ok(request) => request,
        Err(err) => return invalid(&headers, err),
    };
    let result = db::create_customer(&pool, &signed_in, key, request_id(&headers), &request).await;
    command_response(
        &pool,
        &headers,
        &signed_in,
        "create_customer",
        StatusCode::CREATED,
        result,
    )
    .await
}

async fn update(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(customer_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let change = match CustomerChange::parse(
        body.version,
        body.name.as_deref(),
        body.phone.as_ref().map(Option::as_deref),
        body.note.as_ref().map(Option::as_deref),
    ) {
        Ok(change) => change,
        Err(err) => return invalid(&headers, err),
    };
    let result = db::update_customer(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        customer_id,
        &change,
    )
    .await;
    command_response(
        &pool,
        &headers,
        &signed_in,
        "update_customer",
        StatusCode::OK,
        result,
    )
    .await
}

async fn erase(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(customer_id)) = id else {
        return invalid_request(&headers);
    };
    let result =
        db::erase_customer(&pool, &signed_in, key, request_id(&headers), customer_id).await;
    command_response(
        &pool,
        &headers,
        &signed_in,
        "erase_customer",
        StatusCode::OK,
        result,
    )
    .await
}

async fn read(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Path(customer_id)) = id else {
        return invalid_request(&headers);
    };
    match db::read_customer(&pool, &signed_in, customer_id).await {
        Ok(Some(customer)) => (StatusCode::OK, Json(customer)).into_response(),
        Ok(None) => refusal(&headers, "customer_not_found"),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_customer"),
        // A read stores no key and checks no session state beyond the token.
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn list(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    // A blank `q=` is no search.
    let name_part = query.q.as_deref().filter(|q| !q.trim().is_empty());
    let search = match CustomerSearch::parse(name_part, query.phone.as_deref()) {
        Ok(search) => search,
        Err(err) => return invalid(&headers, err),
    };
    match db::list_customers(&pool, &signed_in, query.cursor, limit, &search).await {
        Ok(page) => (StatusCode::OK, Json(json!(page))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_customers"),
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

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_customers_test"))
            .await
            .clone()
    }

    async fn superuser() -> PgConnection {
        PgConnection::connect_with(&options().await).await.unwrap()
    }

    async fn router() -> Router {
        crate::app(routes(crate::caller::Api::for_tests(
            testing::app_pool(&options().await, 2).await,
        )))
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

    /// A member of `org` in `role`, with a token bound to it.
    async fn member(org: OrganizationId, n: u32, role: &str) -> String {
        let who = user(n).await;
        testing::seed_member(&options().await, org, who.user_id, role, "active").await;
        bound(&who, org).await
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        key: Option<&str>,
        body: &str,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-request-id", "req-customers");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn create(router: &Router, bearer: &str, n: u32, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/customers",
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn patch(
        router: &Router,
        bearer: &str,
        n: u32,
        customer: &str,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "PATCH",
            &format!("/v1/customers/{customer}"),
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn erase(router: &Router, bearer: &str, n: u32, customer: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/customers/{customer}/erase"),
            Some(bearer),
            Some(&key(n)),
            "",
        )
        .await
    }

    async fn get(router: &Router, bearer: &str, uri: &str) -> Response<Body> {
        send(router, "GET", uri, Some(bearer), None, "").await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-customers", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    fn mulenga() -> Value {
        json!({
            "name": "Mulenga Banda",
            "phone": "0971110101",
            "note": "prefers SMS",
            "customer_informed": true
        })
    }

    /// Creates `body` and returns the customer's id.
    async fn made(router: &Router, bearer: &str, n: u32, body: Value) -> String {
        let response = create(router, bearer, n, body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["customer_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn v24_creates_a_customer_reads_it_and_lists_it() {
        let router = router().await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let response = create(&router, &bearer, 1, mulenga()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["name"], "Mulenga Banda");
        assert_eq!(
            created["phone"], "+260971110101",
            "a local number is normalised"
        );
        assert_eq!(created["note"], "prefers SMS");
        assert_eq!(created["status"], "active");
        assert_eq!(created["version"], 1);
        let id = created["customer_id"].as_str().unwrap();

        let response = get(&router, &bearer, &format!("/v1/customers/{id}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, created);

        let response = get(&router, &bearer, "/v1/customers").await;
        assert_eq!(response.status(), StatusCode::OK);
        let listed = json_body(response).await;
        assert_eq!(listed["customers"], json!([created]));
        assert_eq!(listed["next_cursor"], Value::Null);
    }

    #[tokio::test]
    async fn a_retry_returns_the_same_customer_and_another_body_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let first = json_body(create(&router, &bearer, 2, mulenga()).await).await;
        let again = create(&router, &bearer, 2, mulenga()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);

        let other = json!({ "name": "Someone else", "customer_informed": true });
        let response = create(&router, &bearer, 2, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM commerce.customers WHERE organization_id = $1",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn a_replay_after_erasing_returns_the_blank_record_not_the_old_one() {
        let router = router().await;
        let owner = user(3).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let first = json_body(create(&router, &bearer, 3, mulenga()).await).await;
        let id = first["customer_id"].as_str().unwrap();
        assert_eq!(
            erase(&router, &bearer, 30, id).await.status(),
            StatusCode::OK
        );

        let replay = json_body(create(&router, &bearer, 3, mulenga()).await).await;
        assert_eq!(replay["customer_id"], first["customer_id"]);
        assert_eq!(replay["name"], "Erased customer");
        assert_eq!(
            (replay["phone"].clone(), replay["note"].clone()),
            (Value::Null, Value::Null)
        );
        assert!(!replay.to_string().contains("Mulenga"));
    }

    #[tokio::test]
    async fn a_phone_another_customer_holds_is_409_customer_phone_taken_and_stored() {
        let router = router().await;
        let owner = user(4).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        made(&router, &bearer, 4, mulenga()).await;

        let second =
            json!({ "name": "Other", "phone": "+260971110101", "customer_informed": true });
        let response = create(&router, &bearer, 40, second.clone()).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "customer_phone_taken"
        );
        let again = create(&router, &bearer, 40, second).await;
        assert_eq!(
            refusal(again, StatusCode::CONFLICT).await,
            "customer_phone_taken"
        );
    }

    #[tokio::test]
    async fn v24_an_edit_names_the_version_and_a_null_clears_the_phone() {
        let router = router().await;
        let owner = user(5).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = made(&router, &bearer, 5, mulenga()).await;

        let response = patch(
            &router,
            &bearer,
            50,
            &id,
            json!({ "version": 1, "name": "Mulenga B" }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let edited = json_body(response).await;
        assert_eq!(
            (edited["name"].as_str(), edited["version"].as_i64()),
            (Some("Mulenga B"), Some(2))
        );
        assert_eq!(edited["phone"], "+260971110101", "left out: kept");

        let stale = patch(
            &router,
            &bearer,
            51,
            &id,
            json!({ "version": 1, "name": "Late" }),
        )
        .await;
        assert_eq!(
            refusal(stale, StatusCode::CONFLICT).await,
            "version_conflict"
        );

        let cleared = patch(
            &router,
            &bearer,
            52,
            &id,
            json!({ "version": 2, "phone": null, "note": null }),
        )
        .await;
        let cleared = json_body(cleared).await;
        assert_eq!(
            (cleared["phone"].clone(), cleared["note"].clone()),
            (Value::Null, Value::Null)
        );
        assert_eq!(cleared["version"], 3);

        let retry = patch(
            &router,
            &bearer,
            52,
            &id,
            json!({ "version": 2, "phone": null, "note": null }),
        )
        .await;
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(
            json_body(retry).await["version"],
            3,
            "a retry shows the record as it is now"
        );

        let other = patch(
            &router,
            &bearer,
            52,
            &id,
            json!({ "version": 2, "name": "x" }),
        )
        .await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let taken_by = made(
            &router,
            &bearer,
            53,
            json!({ "name": "Holder", "phone": "0971110102", "customer_informed": true }),
        )
        .await;
        assert!(!taken_by.is_empty());
        let steal = patch(
            &router,
            &bearer,
            54,
            &id,
            json!({ "version": 3, "phone": "0971110102" }),
        )
        .await;
        assert_eq!(
            refusal(steal, StatusCode::CONFLICT).await,
            "customer_phone_taken"
        );
    }

    #[tokio::test]
    async fn v24_erasing_blanks_a_customer_and_nothing_changes_it_after() {
        let router = router().await;
        let owner = user(6).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = made(&router, &bearer, 6, mulenga()).await;

        let response = erase(&router, &bearer, 60, &id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let erased = json_body(response).await;
        assert_eq!(erased["status"], "erased");
        assert_eq!(erased["name"], "Erased customer");
        assert_eq!(
            (erased["phone"].clone(), erased["note"].clone()),
            (Value::Null, Value::Null)
        );

        let again = erase(&router, &bearer, 61, &id).await;
        assert_eq!(
            refusal(again, StatusCode::CONFLICT).await,
            "customer_erased"
        );
        let edit = patch(
            &router,
            &bearer,
            62,
            &id,
            json!({ "version": 2, "name": "Back" }),
        )
        .await;
        assert_eq!(refusal(edit, StatusCode::CONFLICT).await, "customer_erased");

        let listed = json_body(get(&router, &bearer, "/v1/customers").await).await;
        assert_eq!(
            listed["customers"],
            json!([]),
            "an erased customer is not listed"
        );
        let read = json_body(get(&router, &bearer, &format!("/v1/customers/{id}")).await).await;
        assert_eq!(read["status"], "erased", "but it can still be read by id");
    }

    #[tokio::test]
    async fn bad_keys_bodies_and_ids_are_400_with_their_codes() {
        let router = router().await;
        let owner = user(7).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = made(&router, &bearer, 7, mulenga()).await;

        let no_key = send(
            &router,
            "POST",
            "/v1/customers",
            Some(&bearer),
            None,
            &mulenga().to_string(),
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );

        for (n, body, code) in [
            (
                70,
                json!({ "name": "A", "customer_informed": false }),
                "customer_not_informed",
            ),
            (
                71,
                json!({ "name": "  ", "customer_informed": true }),
                "customer_name_required",
            ),
            (
                72,
                json!({ "name": "A", "phone": "12345", "customer_informed": true }),
                "invalid_phone",
            ),
            (
                73,
                json!({ "name": "A".repeat(81), "customer_informed": true }),
                "customer_name_too_long",
            ),
            (
                74,
                json!({ "name": "A", "note": "x".repeat(201), "customer_informed": true }),
                "customer_note_too_long",
            ),
            (75, json!({ "name": "A" }), "invalid_request"),
            (
                76,
                json!({ "name": "A", "customer_informed": true, "email": "a@b.c" }),
                "invalid_request",
            ),
            (
                77,
                json!({ "name": 5, "customer_informed": true }),
                "invalid_request",
            ),
        ] {
            let response = create(&router, &bearer, n, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                code,
                "{n}"
            );
        }
        for (n, body, code) in [
            (80, json!({ "version": 0, "name": "A" }), "version_invalid"),
            (81, json!({ "version": 1 }), "nothing_to_change"),
            (82, json!({ "name": "A" }), "invalid_request"),
            (
                83,
                json!({ "version": 1, "name": "" }),
                "customer_name_required",
            ),
        ] {
            let response = patch(&router, &bearer, n, &id, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                code,
                "{n}"
            );
        }
        let bad_id = patch(
            &router,
            &bearer,
            84,
            "not-a-uuid",
            json!({ "version": 1, "name": "A" }),
        )
        .await;
        assert_eq!(
            refusal(bad_id, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let bad_id = get(&router, &bearer, "/v1/customers/not-a-uuid").await;
        assert_eq!(
            refusal(bad_id, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        for query in ["limit=0", "limit=501", "phone=nope", "cursor=x", "other=1"] {
            let response = get(&router, &bearer, &format!("/v1/customers?{query}")).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        }
    }

    #[tokio::test]
    async fn without_a_valid_token_it_is_401_before_the_key_and_body() {
        let router = router().await;
        for (method, uri) in [
            ("POST", "/v1/customers"),
            ("GET", "/v1/customers"),
            ("GET", "/v1/customers/0193b3a0-0000-7000-8000-000000000001"),
            (
                "PATCH",
                "/v1/customers/0193b3a0-0000-7000-8000-000000000001",
            ),
            (
                "POST",
                "/v1/customers/0193b3a0-0000-7000-8000-000000000001/erase",
            ),
        ] {
            let response = send(&router, method, uri, None, None, "not json").await;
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
        let nobody = user(8).await;
        let response = get(&router, &nobody.bearer, "/v1/customers").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
        let response = create(&router, &nobody.bearer, 8, mulenga()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
    }

    #[tokio::test]
    async fn dec31_owner_and_manager_write_cashier_and_viewer_look_up_finance_does_neither() {
        let router = router().await;
        let owner = user(9).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = made(&router, &bearer, 9, mulenga()).await;
        let manager = member(org, 10, "manager").await;
        let finance = member(org, 11, "finance").await;
        let cashier = member(org, 12, "cashier").await;
        let viewer = member(org, 13, "viewer").await;

        made(
            &router,
            &manager,
            100,
            json!({ "name": "By manager", "customer_informed": true }),
        )
        .await;
        for (role, token) in [
            ("finance", &finance),
            ("cashier", &cashier),
            ("viewer", &viewer),
        ] {
            let write = create(
                &router,
                token,
                101,
                json!({ "name": "x", "customer_informed": true }),
            )
            .await;
            assert_eq!(
                refusal(write, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{role} create"
            );
            let edit = patch(
                &router,
                token,
                102,
                &id,
                json!({ "version": 1, "name": "x" }),
            )
            .await;
            assert_eq!(
                refusal(edit, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{role} edit"
            );
            let gone = erase(&router, token, 103, &id).await;
            assert_eq!(
                refusal(gone, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{role} erase"
            );
        }
        for (role, token) in [("cashier", &cashier), ("viewer", &viewer)] {
            assert_eq!(
                get(&router, token, &format!("/v1/customers/{id}"))
                    .await
                    .status(),
                StatusCode::OK,
                "{role}"
            );
            assert_eq!(
                get(&router, token, "/v1/customers").await.status(),
                StatusCode::OK,
                "{role}"
            );
        }
        let response = get(&router, &finance, "/v1/customers").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = get(&router, &finance, &format!("/v1/customers/{id}")).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
    }

    #[tokio::test]
    async fn r08_another_organizations_customers_are_never_listed_read_or_changed() {
        let router = router().await;
        let (mine, theirs) = (user(14).await, user(15).await);
        let (mine_org, their_org) = (organization(&mine).await, organization(&theirs).await);
        let (mine_bearer, their_bearer) = (
            bound(&mine, mine_org).await,
            bound(&theirs, their_org).await,
        );
        let id = made(&router, &their_bearer, 14, mulenga()).await;

        let listed = json_body(get(&router, &mine_bearer, "/v1/customers").await).await;
        assert_eq!(listed["customers"], json!([]));
        let read = get(&router, &mine_bearer, &format!("/v1/customers/{id}")).await;
        assert_eq!(
            refusal(read, StatusCode::NOT_FOUND).await,
            "customer_not_found"
        );
        let edit = patch(
            &router,
            &mine_bearer,
            140,
            &id,
            json!({ "version": 1, "name": "Mine" }),
        )
        .await;
        assert_eq!(
            refusal(edit, StatusCode::NOT_FOUND).await,
            "customer_not_found"
        );
        let gone = erase(&router, &mine_bearer, 141, &id).await;
        assert_eq!(
            refusal(gone, StatusCode::NOT_FOUND).await,
            "customer_not_found"
        );
        // The same phone is free in another organization.
        made(&router, &mine_bearer, 142, mulenga()).await;
    }

    #[tokio::test]
    async fn v24_the_list_is_searched_and_paged_by_cursor() {
        let router = router().await;
        let owner = user(16).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        for (n, name, phone) in [
            (160, "Mulenga Banda", Some("0971110161")),
            (161, "Chanda Mulenga", None),
            (162, "Bwalya", Some("0971110162")),
        ] {
            let mut body = json!({ "name": name, "customer_informed": true });
            if let Some(phone) = phone {
                body["phone"] = json!(phone);
            }
            made(&router, &bearer, n, body).await;
        }
        let names = |page: &Value| -> Vec<String> {
            page["customers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["name"].as_str().unwrap().to_owned())
                .collect()
        };
        let by_name = json_body(get(&router, &bearer, "/v1/customers?q=MULEN").await).await;
        let mut found = names(&by_name);
        found.sort();
        assert_eq!(found, ["Chanda Mulenga", "Mulenga Banda"]);
        let by_phone =
            json_body(get(&router, &bearer, "/v1/customers?phone=0971110162").await).await;
        assert_eq!(names(&by_phone), ["Bwalya"]);

        let first = json_body(get(&router, &bearer, "/v1/customers?limit=2").await).await;
        assert_eq!(first["customers"].as_array().unwrap().len(), 2);
        let cursor = first["next_cursor"].as_str().unwrap();
        let second = json_body(
            get(
                &router,
                &bearer,
                &format!("/v1/customers?limit=2&cursor={cursor}"),
            )
            .await,
        )
        .await;
        assert_eq!(second["customers"].as_array().unwrap().len(), 1);
        assert_eq!(second["next_cursor"], Value::Null);
    }
}
