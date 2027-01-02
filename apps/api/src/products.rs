//! `POST /v1/products`, `GET /v1/products` and `PATCH /v1/products/{id}`:
//! the session organization's product catalogue (04 §8.4; POS-10; 05 §2).
//!
//! Creating and updating need `catalogue.manage` (DEC-31: Owner and
//! Manager); reading needs `catalogue.read` (every role). Each takes a
//! member's token bound to the organization or a till terminal's cashier
//! token (02 §6.2): a Manager's PIN sign-in at a till is enough to add and
//! change products (decided 27 Dec 2026, slice 2e). Every check runs inside the transaction; the organization comes
//! from the session, never the body (R-01). The handlers authenticate, then
//! parse, then call retail, so an unauthenticated caller learns nothing
//! about their key or body. Names, codes and bodies are never logged.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{BytesRejection, JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use scanpay_retail::{
    db::{self, Imported, ProductEditor, ProductReader},
    domain::{
        product::{NewProduct, ProductChange, ProductError, ProductFilter},
        product_import::ProductFile,
    },
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A product's fields; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;
/// A product list of 5,000 rows, with room; anything larger is refused unread
/// (Proposed).
const IMPORT_LIMIT: usize = 2 * 1024 * 1024;
/// Page size when none is asked for, and the most a page holds (Proposed,
/// 05 §2).
const PAGE_DEFAULT: u16 = 100;
const PAGE_MAX: u16 = 500;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/products", get(list).post(create))
        .route("/v1/products/{id}", patch(update))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .merge(
            Router::new()
                .route("/v1/products/import", post(import))
                .layer(DefaultBodyLimit::max(IMPORT_LIMIT)),
        )
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    unit_price_minor: i64,
    currency: String,
    sku: Option<String>,
    barcode: Option<String>,
}

/// A field left out is `None`; for `sku` and `barcode`, `null` is
/// `Some(None)`: clear it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    version: i64,
    name: Option<String>,
    unit_price_minor: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    sku: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    barcode: Option<Option<String>>,
    active: Option<bool>,
}

fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
    active: Option<bool>,
    barcode: Option<String>,
    /// Any part of a name or SKU, or the start of a barcode.
    q: Option<String>,
    /// An `as_of` this list returned.
    changed_since: Option<String>,
}

/// A member's token, or else a till terminal's cashier token.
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
        "product_not_found" => (StatusCode::NOT_FOUND, "no such product here"),
        "sku_taken" => (
            StatusCode::CONFLICT,
            "another product here already uses this SKU",
        ),
        "barcode_taken" => (
            StatusCode::CONFLICT,
            "another product here already uses this barcode",
        ),
        "version_conflict" => (
            StatusCode::CONFLICT,
            "the product changed since you read it; read it again",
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

fn invalid(headers: &HeaderMap, err: ProductError) -> Response {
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

impl<'a> From<&'a Reader> for ProductEditor<'a> {
    fn from(caller: &'a Reader) -> Self {
        match caller {
            Reader::Member(signed_in) => signed_in.into(),
            Reader::Terminal(cashier) => cashier.into(),
        }
    }
}

async fn create(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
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
    let request = match NewProduct::parse(
        &body.name,
        body.unit_price_minor,
        &body.currency,
        body.sku.as_deref(),
        body.barcode.as_deref(),
    ) {
        Ok(request) => request,
        Err(err) => return invalid(&headers, err),
    };
    let result = db::create_product(&pool, &caller, key, request_id(&headers), &request).await;
    let organization_id = caller.organization_id();
    command_response(
        &headers,
        "create_product",
        &organization_id,
        result,
        StatusCode::CREATED,
    )
}

/// The file is the body, read whole and dropped with the request: it is stored
/// and logged nowhere (D-13).
async fn import(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let file = match body {
        Ok(file) => file,
        Err(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return refuse(
                &headers,
                StatusCode::PAYLOAD_TOO_LARGE,
                "import_too_large",
                "a file is at most 2 MB",
            );
        }
        // Cut off on the way here: nothing was added.
        Err(_) => return invalid_request(&headers),
    };
    let file = match ProductFile::parse(&file) {
        Ok(file) => file,
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let organization_id = caller.organization_id();
    let imported = db::import_products(&pool, &caller, key, request_id(&headers), file).await;
    let result = match imported {
        Ok(Imported::BadRows(rows)) => {
            info!(
                command_key = "import_products",
                organization_id,
                refusal = "import_rows_invalid",
                rows = rows.len()
            );
            let body = json!({
                "code": "import_rows_invalid",
                "message": "nothing was added; correct these rows and send the file again",
                "request_id": request_id(&headers),
                "rows": rows,
            });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
        Ok(Imported::KeyRefused) => {
            info!(
                command_key = "import_products",
                organization_id,
                refusal = "import_key_refused"
            );
            return refuse(
                &headers,
                StatusCode::CONFLICT,
                "import_key_refused",
                "nothing was added, and the rows this was refused for are free now; \
                 send the file again with a new Idempotency-Key",
            );
        }
        Ok(Imported::Done(done)) => Ok(done),
        Err(err) => Err(err),
    };
    command_response(
        &headers,
        "import_products",
        &organization_id,
        result,
        StatusCode::CREATED,
    )
}

async fn update(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(product_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let change = match ProductChange::parse(
        body.version,
        body.name.as_deref(),
        body.unit_price_minor,
        body.sku.as_ref().map(Option::as_deref),
        body.barcode.as_ref().map(Option::as_deref),
        body.active,
    ) {
        Ok(change) => change,
        Err(err) => return invalid(&headers, err),
    };
    let result = db::update_product(
        &pool,
        &caller,
        key,
        request_id(&headers),
        product_id,
        &change,
    )
    .await;
    let organization_id = caller.organization_id();
    command_response(
        &headers,
        "update_product",
        &organization_id,
        result,
        StatusCode::OK,
    )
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
    let reader = match &reader {
        Reader::Member(signed_in) => ProductReader::Member(signed_in),
        Reader::Terminal(cashier) => ProductReader::Terminal(cashier),
    };
    let filter = match ProductFilter::parse(
        query.active.unwrap_or(false),
        query.barcode.as_deref(),
        query.q.as_deref(),
        query.changed_since.as_deref(),
    ) {
        Ok(filter) => filter,
        Err(err) => return invalid(&headers, err),
    };
    match db::list_products(&pool, reader, query.cursor, limit, &filter).await {
        Ok(page) => (StatusCode::OK, Json(json!(page))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_products"),
        // A read stores no key and checks no session state beyond the token.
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
            .get_or_init(|| testing::database("scanpay_api_products_test"))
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

    /// The `Authorization` value of a session bound to `org`.
    async fn bound(user: &SeededUser, org: OrganizationId) -> String {
        testing::seed_bound_bearer(&options().await, user, org).await
    }

    /// The `Authorization` value of `who`'s cashier session on a new
    /// terminal of a new till of `org`.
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
            .header("x-request-id", "req-products")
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

    async fn import(
        router: &Router,
        bearer: Option<&str>,
        key: Option<&str>,
        file: &str,
    ) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/products/import",
            bearer,
            key,
            Some(file),
        )
        .await
    }

    /// Slice 2e: success, a retry, another file under the same key, every
    /// refusal of a file, and who may not.
    #[tokio::test]
    async fn pos_10_a_product_file_is_imported_whole_or_each_bad_row_is_named() {
        let router = router().await;
        let owner = user(7300).await;
        let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
        let bearer = testing::seed_bound_bearer(&options().await, &owner, org).await;
        let clerk = user(7301).await;
        testing::seed_member(&options().await, org, clerk.user_id, "cashier", "active").await;
        let clerk = testing::seed_bound_bearer(&options().await, &clerk, org).await;
        let same = key(73_001);
        let file = "name,price,barcode\nSoda,15.05,777001\nBread,25,777002\n";
        let first = import(&router, Some(&bearer), Some(&same), file).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        assert_eq!(first["products_added"], 2);
        let again = import(&router, Some(&bearer), Some(&same), file).await;
        assert_eq!(json_body(again).await, first);

        let sent_again = import(&router, Some(&bearer), Some(&key(73_002)), file).await;
        assert_eq!(sent_again.status(), StatusCode::BAD_REQUEST);
        let sent_again = json_body(sent_again).await;
        assert_eq!(sent_again["code"], "import_rows_invalid");
        assert_eq!(
            sent_again["rows"],
            serde_json::json!([
                { "row": 2, "code": "barcode_taken" },
                { "row": 3, "code": "barcode_taken" }
            ])
        );
        // What it clashed with is gone, so the key that was refused names no
        // row and asks for another.
        sqlx::query(
            "UPDATE retail.products SET barcode = NULL, version = version + 1 \
             WHERE organization_id = $1",
        )
        .bind(org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
        let stale = import(&router, Some(&bearer), Some(&key(73_002)), file).await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(stale).await["code"], "import_key_refused");
        let huge = "x".repeat(IMPORT_LIMIT + 1);
        let good = "name,price\nRice,10\n";
        let (by, k) = (Some(bearer.as_str()), key(73_003));
        for (who, key, file, status, code) in [
            (None, Some(&k), good, 401, "unauthenticated"),
            (by, None, good, 400, "invalid_idempotency_key"),
            (by, Some(&k), "", 400, "import_header_invalid"),
            (by, Some(&k), "name,price\n", 400, "import_empty"),
            (by, Some(&k), huge.as_str(), 413, "import_too_large"),
            (by, Some(&same), good, 409, "idempotency_conflict"),
            (Some(&clerk), Some(&k), good, 403, "not_permitted"),
        ] {
            let answer = import(&router, who, key.map(String::as_str), file).await;
            assert_eq!(answer.status().as_u16(), status, "{code}");
            assert_eq!(json_body(answer).await["code"], code);
        }
    }

    async fn create(router: &Router, bearer: &str, n: u32, body: Value) -> Response<Body> {
        let body = body.to_string();
        send(
            router,
            "POST",
            "/v1/products",
            Some(bearer),
            Some(&key(n)),
            Some(&body),
        )
        .await
    }

    async fn update(
        router: &Router,
        bearer: &str,
        n: u32,
        id: &str,
        body: Value,
    ) -> Response<Body> {
        let (uri, body) = (format!("/v1/products/{id}"), body.to_string());
        send(
            router,
            "PATCH",
            &uri,
            Some(bearer),
            Some(&key(n)),
            Some(&body),
        )
        .await
    }

    async fn list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/products{query}"),
            bearer,
            None,
            None,
        )
        .await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-products", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn created(router: &Router, bearer: &str, n: u32, body: Value) -> Value {
        let response = create(router, bearer, n, body).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await
    }

    /// A page without its `as_of`, which the clock sets.
    async fn page(response: Response<Body>) -> Value {
        let mut page = json_body(response).await;
        page.as_object_mut().unwrap().remove("as_of").unwrap();
        page
    }

    async fn products_in(org: OrganizationId) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM retail.products WHERE organization_id = $1")
            .bind(org.as_uuid())
            .fetch_one(&mut superuser().await)
            .await
            .unwrap()
    }

    fn soda() -> Value {
        json!({
            "name": "Soda 500ml",
            "unit_price_minor": 1500,
            "currency": "ZMW",
            "sku": "soda-500",
            "barcode": "6001234567890"
        })
    }

    #[tokio::test]
    async fn pos10_an_owner_creates_lists_and_updates_a_product() {
        let router = router().await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let product = created(&router, &bearer, 1, soda()).await;
        assert_eq!(product["name"], "Soda 500ml");
        assert_eq!(product["unit_price_minor"], 1500);
        assert_eq!(product["currency"], "ZMW");
        assert_eq!(product["sku"], "SODA-500");
        assert_eq!(product["barcode"], "6001234567890");
        assert_eq!(
            (product["active"].as_bool(), product["version"].as_i64()),
            (Some(true), Some(1))
        );
        let id = product["product_id"].as_str().unwrap().to_owned();

        let response = list(&router, Some(&bearer), "").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            page(response).await,
            json!({ "products": [product], "next_cursor": null })
        );

        let response = update(
            &router,
            &bearer,
            2,
            &id,
            json!({ "version": 1, "unit_price_minor": 1200, "sku": null, "active": false }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let updated = json_body(response).await;
        assert_eq!(updated["unit_price_minor"], 1200);
        assert_eq!(updated["sku"], Value::Null);
        assert_eq!(updated["barcode"], "6001234567890", "left out, so kept");
        assert_eq!(
            (updated["active"].as_bool(), updated["version"].as_i64()),
            (Some(false), Some(2))
        );
    }

    #[tokio::test]
    async fn a_retry_returns_the_same_result_and_another_body_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let first = created(&router, &bearer, 3, soda()).await;
        let again = create(&router, &bearer, 3, soda()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        let other = json!({ "name": "Gum", "unit_price_minor": 500, "currency": "ZMW" });
        let response = create(&router, &bearer, 3, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(products_in(org).await, 1);

        let id = first["product_id"].as_str().unwrap();
        let change = json!({ "version": 1, "name": "Soda can" });
        let done = json_body(update(&router, &bearer, 4, id, change.clone()).await).await;
        let again = update(&router, &bearer, 4, id, change).await;
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(json_body(again).await, done);
        let response = update(
            &router,
            &bearer,
            4,
            id,
            json!({ "version": 1, "name": "Tin" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn taken_codes_a_stale_version_and_another_organizations_product_are_refused() {
        let router = router().await;
        let (a, b) = (user(3).await, user(4).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let product = created(&router, &bearer_a, 5, soda()).await;
        let id = product["product_id"].as_str().unwrap();

        let same_sku =
            json!({ "name": "x", "unit_price_minor": 1, "currency": "ZMW", "sku": "SODA-500" });
        let response = create(&router, &bearer_a, 6, same_sku).await;
        assert_eq!(refusal(response, StatusCode::CONFLICT).await, "sku_taken");
        let same_barcode = json!({ "name": "x", "unit_price_minor": 1, "currency": "ZMW", "barcode": "6001234567890" });
        let response = create(&router, &bearer_a, 7, same_barcode).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "barcode_taken"
        );

        update(
            &router,
            &bearer_a,
            8,
            id,
            json!({ "version": 1, "name": "Soda can" }),
        )
        .await;
        let response = update(
            &router,
            &bearer_a,
            9,
            id,
            json!({ "version": 1, "name": "Tin" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "version_conflict"
        );

        let response = update(
            &router,
            &bearer_b,
            10,
            id,
            json!({ "version": 2, "name": "Mine" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
        let response = list(&router, Some(&bearer_b), "").await;
        assert_eq!(
            page(response).await,
            json!({ "products": [], "next_cursor": null }),
            "R8: never another organization's products"
        );
        created(&router, &bearer_b, 11, soda()).await;
    }

    #[tokio::test]
    async fn dec31_a_cashier_is_403_not_permitted_to_write_but_may_read() {
        let router = router().await;
        let (owner, cashier) = (user(5).await, user(6).await);
        let org = organization(&owner).await;
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let owner_bearer = bound(&owner, org).await;
        let product = created(&router, &owner_bearer, 12, soda()).await;
        let bearer = bound(&cashier, org).await;

        let response = create(&router, &bearer, 13, soda()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let id = product["product_id"].as_str().unwrap();
        let response = update(
            &router,
            &bearer,
            14,
            id,
            json!({ "version": 1, "name": "x" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = list(&router, Some(&bearer), "").await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "05 §2: all roles read products"
        );
    }

    #[tokio::test]
    async fn a_till_terminal_reads_the_sellable_catalogue_with_its_cashier_token() {
        let router = router().await;
        let owner = user(7).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let kept = created(&router, &bearer, 15, soda()).await;
        let gone = created(
            &router,
            &bearer,
            16,
            json!({ "name": "Gum", "unit_price_minor": 500, "currency": "ZMW" }),
        )
        .await;
        let gone_id = gone["product_id"].as_str().unwrap();
        update(
            &router,
            &bearer,
            17,
            gone_id,
            json!({ "version": 1, "active": false }),
        )
        .await;
        let till = terminal(&owner, org, 1).await;

        let response = list(&router, Some(&till), "?active=true").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            page(response).await,
            json!({ "products": [kept], "next_cursor": null })
        );
    }

    #[tokio::test]
    async fn pos10_a_manager_at_a_till_adds_and_changes_products_and_a_cashier_there_does_not() {
        let router = router().await;
        let (owner, manager, cashier) = (user(30).await, user(31).await, user(32).await);
        let org = organization(&owner).await;
        for (who, role) in [(&manager, "manager"), (&cashier, "cashier")] {
            testing::seed_member(&options().await, org, who.user_id, role, "active").await;
        }
        let till = terminal(&manager, org, 30).await;

        let product = created(&router, &till, 300, soda()).await;
        assert_eq!(
            created(&router, &till, 300, soda()).await,
            product,
            "a retry"
        );
        let mut other = soda();
        other["name"] = json!("Water");
        let response = create(&router, &till, 300, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let id = product["product_id"].as_str().unwrap();
        let change = json!({ "version": 1, "unit_price_minor": 1600, "active": false });
        for _ in 0..2 {
            let response = update(&router, &till, 301, id, change.clone()).await;
            assert_eq!(response.status(), StatusCode::OK);
            let changed = json_body(response).await;
            assert_eq!(
                (&changed["unit_price_minor"], &changed["active"]),
                (&json!(1600), &json!(false))
            );
            assert_eq!(changed["version"], 2, "a retry changes nothing more");
        }
        let response = update(
            &router,
            &till,
            301,
            id,
            json!({ "version": 2, "name": "x" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        let till = terminal(&cashier, org, 31).await;
        let body = json!({ "name": "Gum", "unit_price_minor": 500, "currency": "ZMW" });
        let response = create(&router, &till, 302, body).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = update(
            &router,
            &till,
            303,
            id,
            json!({ "version": 2, "name": "x" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        assert_eq!(products_in(org).await, 1);
    }

    #[tokio::test]
    async fn r08_a_till_never_changes_another_organizations_product() {
        let router = router().await;
        let (a, b) = (user(33).await, user(34).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let product = created(&router, &bound(&a, org_a).await, 310, soda()).await;
        let till = terminal(&b, org_b, 32).await;

        let id = product["product_id"].as_str().unwrap();
        let response = update(
            &router,
            &till,
            311,
            id,
            json!({ "version": 1, "name": "x" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "product_not_found"
        );
    }

    #[tokio::test]
    async fn pos13_a_barcode_finds_its_product_and_only_in_the_callers_organization() {
        let router = router().await;
        let (a, b) = (user(12).await, user(13).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let soda = created(&router, &bearer_a, 51, soda()).await;
        let gum = json!({
            "name": "Gum", "unit_price_minor": 500, "currency": "ZMW", "barcode": "6009999999999"
        });
        created(&router, &bearer_a, 52, gum).await;
        let till = terminal(&a, org_a, 2).await;

        for who in [&bearer_a, &till] {
            let response = list(&router, Some(who), "?barcode=6001234567890").await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                page(response).await,
                json!({ "products": [soda], "next_cursor": null })
            );
        }
        let response = list(&router, Some(&bearer_a), "?barcode=0000").await;
        assert_eq!(
            page(response).await,
            json!({ "products": [], "next_cursor": null }),
            "an unknown barcode is an empty page"
        );
        let response = list(&router, Some(&bearer_b), "?barcode=6001234567890").await;
        assert_eq!(
            page(response).await,
            json!({ "products": [], "next_cursor": null }),
            "R8: another organization's barcode is unknown"
        );
        for bad in ["?barcode=", "?barcode=a%20b", "?barcode=a-b"] {
            let response = list(&router, Some(&bearer_a), bad).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "barcode_invalid",
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn pos10_a_search_finds_products_and_only_in_the_callers_organization() {
        let router = router().await;
        let (a, b) = (user(20).await, user(21).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let soda = created(&router, &bearer_a, 80, soda()).await;
        let till = terminal(&a, org_a, 6).await;

        for who in [&bearer_a, &till] {
            let response = list(&router, Some(who), "?q=SODA%20500").await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                page(response).await,
                json!({ "products": [soda], "next_cursor": null })
            );
        }
        let response = list(&router, Some(&bearer_b), "?q=soda").await;
        assert_eq!(
            page(response).await,
            json!({ "products": [], "next_cursor": null }),
            "R8: another organization's product is not found"
        );
        let response = list(&router, Some(&bearer_a), &format!("?q={}", "x".repeat(81))).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "search_invalid"
        );
    }

    #[tokio::test]
    async fn pos10_a_till_reads_only_what_changed_since_its_last_read() {
        let router = router().await;
        let (a, b) = (user(22).await, user(23).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let till = terminal(&a, org_a, 7).await;
        let empty = json_body(list(&router, Some(&till), "").await).await;
        let since = format!("?changed_since={}", empty["as_of"].as_str().unwrap());

        let soda = created(&router, &bearer_a, 81, soda()).await;
        assert_eq!(
            page(list(&router, Some(&till), &since).await).await,
            json!({ "products": [soda], "next_cursor": null })
        );
        assert_eq!(
            page(list(&router, Some(&bearer_b), &since).await).await,
            json!({ "products": [], "next_cursor": null }),
            "R8"
        );
        for bad in [
            "?changed_since=".to_owned(),
            "?changed_since=yesterday".to_owned(),
            format!("{since}&active=true"),
            format!("{since}&q=soda"),
            format!("{since}&barcode=6001"),
        ] {
            let response = list(&router, Some(&till), &bad).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "changed_since_invalid",
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn the_list_is_paged_by_cursor_and_bad_paging_is_400() {
        let router = router().await;
        let owner = user(8).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let mut ids = Vec::new();
        for (n, name) in (19..).zip(["A", "B"]) {
            let body = json!({ "name": name, "unit_price_minor": 100, "currency": "ZMW" });
            ids.push(created(&router, &bearer, n, body).await["product_id"].clone());
        }

        let first = json_body(list(&router, Some(&bearer), "?limit=1").await).await;
        assert_eq!(first["products"][0]["product_id"], ids[0]);
        assert_eq!(first["next_cursor"], ids[0]);
        let cursor = first["next_cursor"].as_str().unwrap();
        let second =
            json_body(list(&router, Some(&bearer), &format!("?limit=1&cursor={cursor}")).await)
                .await;
        assert_eq!(second["products"][0]["product_id"], ids[1]);
        assert_eq!(second["next_cursor"], Value::Null);

        for bad in [
            "?limit=0",
            "?limit=501",
            "?limit=x",
            "?cursor=nope",
            "?active=maybe",
        ] {
            let response = list(&router, Some(&bearer), bad).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad}"
            );
        }
    }

    /// A real page, compressed for a caller that asks, still decodes to the
    /// documented answer (the contract check runs inside the compression).
    #[tokio::test]
    async fn the_list_is_gzipped_for_a_caller_that_asks() {
        let router = router().await;
        let owner = user(11).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        for (n, name) in (41..).zip(["Bread 700g", "Milk 1l", "Sugar 2kg"]) {
            let body = json!({ "name": name, "unit_price_minor": 2500, "currency": "ZMW" });
            created(&router, &bearer, n, body).await;
        }

        let request = Request::builder()
            .uri("/v1/products")
            .header("authorization", &bearer)
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let mut plain = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut plain)
            .unwrap();
        let page: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(page["products"].as_array().unwrap().len(), 3, "{page}");
    }

    #[tokio::test]
    async fn a_session_with_no_organization_is_403_organization_not_selected() {
        let router = router().await;
        let someone = user(9).await;
        let response = create(&router, &someone.bearer, 21, soda()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
        let response = list(&router, Some(&someone.bearer), "").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
    }

    #[tokio::test]
    async fn without_a_valid_token_it_is_401_before_the_key_and_body() {
        let router = router().await;
        let id = Uuid::now_v7().to_string();
        for (method, uri) in [
            ("POST", "/v1/products".to_owned()),
            ("PATCH", format!("/v1/products/{id}")),
            ("GET", "/v1/products?limit=0".to_owned()),
        ] {
            let response = send(&router, method, &uri, None, None, Some("not json")).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated"
            );
            let response = send(
                &router,
                method,
                &uri,
                Some("Bearer nope"),
                None,
                Some("not json"),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated"
            );
        }
    }

    #[tokio::test]
    async fn a_bad_key_body_or_product_is_400_with_its_code() {
        let router = router().await;
        let owner = user(10).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let body = soda().to_string();

        for bad_key in [None, Some("not-a-uuid")] {
            let response = send(
                &router,
                "POST",
                "/v1/products",
                Some(&bearer),
                bad_key,
                Some(&body),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key"
            );
        }
        for bad_body in [
            "not json",
            "{}",
            r#"{"name":"x","unit_price_minor":1.5,"currency":"ZMW"}"#,
            r#"{"name":"x","unit_price_minor":1,"currency":"ZMW","active":false}"#,
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/products",
                Some(&bearer),
                Some(&key(22)),
                Some(bad_body),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad_body}"
            );
        }
        let base = |patch: Value| {
            let mut body = json!({ "name": "x", "unit_price_minor": 1, "currency": "ZMW" });
            body.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            body
        };
        let cases = [
            (base(json!({ "name": " " })), "product_name_required"),
            (
                base(json!({ "name": "x".repeat(121) })),
                "product_name_too_long",
            ),
            (
                base(json!({ "name": "a\nb" })),
                "name_has_control_character",
            ),
            (base(json!({ "unit_price_minor": 0 })), "price_invalid"),
            (
                base(json!({ "unit_price_minor": 100_000_001 })),
                "price_invalid",
            ),
            (base(json!({ "currency": "USD" })), "unsupported_currency"),
            (base(json!({ "sku": "A B" })), "sku_invalid"),
            (base(json!({ "barcode": "" })), "barcode_invalid"),
        ];
        for (n, (body, code)) in (23..).zip(cases) {
            let response = create(&router, &bearer, n, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        assert_eq!(products_in(org).await, 0);

        let product = created(&router, &bearer, 40, soda()).await;
        let id = product["product_id"].as_str().unwrap();
        let cases = [
            (json!({ "version": 1 }), "nothing_to_change"),
            (json!({ "version": 0, "name": "x" }), "version_invalid"),
            (
                json!({ "version": 1, "unit_price_minor": -5 }),
                "price_invalid",
            ),
            (
                json!({ "version": 1, "barcode": "60 01" }),
                "barcode_invalid",
            ),
        ];
        for (n, (body, code)) in (41..).zip(cases) {
            let response = update(&router, &bearer, n, id, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        for (n, bad_body) in (50..).zip([r#"{"name":"x"}"#, r#"{"version":1,"currency":"ZMW"}"#]) {
            let uri = format!("/v1/products/{id}");
            let response = send(
                &router,
                "PATCH",
                &uri,
                Some(&bearer),
                Some(&key(n)),
                Some(bad_body),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad_body}"
            );
        }
        let body = json!({ "version": 1, "name": "x" }).to_string();
        let response = send(
            &router,
            "PATCH",
            "/v1/products/not-a-uuid",
            Some(&bearer),
            Some(&key(52)),
            Some(&body),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }
}
