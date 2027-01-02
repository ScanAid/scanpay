//! `/v1/restaurant/tables`: Restaurant tables (04 §8.4; V5, decided by
//! Mwapsam 26 Dec 2026).
//!
//! Creating, renaming and closing need `table.manage` (Owner and Manager);
//! any active member lists, and a till lists its own branch's with its
//! cashier token. An organization that doesn't run Restaurant is
//! refused `product_not_enabled` on every route (POS-26). Each command is
//! checked inside its transaction; the organization comes from the session,
//! never the body (R-01). The handler authenticates, then parses, then calls
//! retail, so an unauthenticated caller learns nothing about their key or
//! body. Names are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use scanpay_retail::{
    db::{self, ProductReader},
    domain::restaurant::TableName,
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A name and a version; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/restaurant/tables", get(list).post(create))
        .route("/v1/restaurant/tables/{id}", patch(rename))
        .route("/v1/restaurant/tables/{id}/close", post(close))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    /// The table's branch; the default branch when absent.
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameBody {
    name: String,
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloseBody {
    version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    branch_id: Option<Uuid>,
    include_closed: Option<bool>,
}

/// The authorization and product refusals, all 403.
fn not_allowed(headers: &HeaderMap, code: &'static str) -> Response {
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        "step_up_required" => "confirm it's you, then try again",
        "product_not_enabled" => "this organization doesn't run Restaurant",
        "device_not_bound" => "this device isn't enrolled in this organization",
        "device_revoked" => "this device has been revoked",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
}

fn organization_of(signed_in: &scanpay_tx::SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// Maps a finished command to its response; `success` is 201 or 200.
fn respond(
    headers: &HeaderMap,
    command: &'static str,
    organization_id: &str,
    success: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key = command,
                aggregate_id = result["table_id"].as_str().unwrap_or_default(),
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            (success, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = command, organization_id, refusal = code);
            match code.as_str() {
                "product_not_enabled" => not_allowed(headers, "product_not_enabled"),
                "table_name_taken" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "table_name_taken",
                    "another active table in this branch already uses this name",
                ),
                "table_closed" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "table_closed",
                    "a closed table can't change",
                ),
                "table_has_open_order" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "table_has_open_order",
                    "this table has an open order; finish or cancel it first",
                ),
                "guest_orders_waiting" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "guest_orders_waiting",
                    "a guest's order waits at this table; confirm or refuse it first",
                ),
                "version_conflict" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "version_conflict",
                    "this table changed; read it again and retry",
                ),
                "table_not_found" => refuse(
                    headers,
                    StatusCode::NOT_FOUND,
                    "table_not_found",
                    "no such table here",
                ),
                "branch_not_found" => refuse(
                    headers,
                    StatusCode::NOT_FOUND,
                    "branch_not_found",
                    "no such active branch here",
                ),
                _ => {
                    error!(command_key = command, "unexpected stored refusal");
                    refuse(
                        headers,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "something went wrong; try again",
                    )
                }
            }
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Refused(code)) => {
            info!(command_key = command, organization_id, refusal = code);
            not_allowed(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(
                command_key = command,
                organization_id,
                refusal = "idempotency_conflict"
            );
            refuse(
                headers,
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "this Idempotency-Key was used for a different request",
            )
        }
        Err(CommandError::Database(err)) => error::internal(headers, &err, command),
    }
}

/// The name, or the 400 for a bad one.
fn table_name(headers: &HeaderMap, raw: &str) -> Result<TableName, Box<Response>> {
    TableName::parse(raw).map_err(|err| {
        Box::new(refuse(
            headers,
            StatusCode::BAD_REQUEST,
            err.code(),
            &err.to_string(),
        ))
    })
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
    let name = match table_name(&headers, &body.name) {
        Ok(name) => name,
        Err(response) => return *response,
    };
    let result = db::create_restaurant_table(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        &name,
        body.branch_id,
    )
    .await;
    respond(
        &headers,
        "create_restaurant_table",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
}

async fn rename(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RenameBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(table_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let name = match table_name(&headers, &body.name) {
        Ok(name) => name,
        Err(response) => return *response,
    };
    let result = db::rename_restaurant_table(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        table_id,
        body.version,
        &name,
    )
    .await;
    respond(
        &headers,
        "rename_restaurant_table",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

async fn close(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CloseBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(table_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let result = db::close_restaurant_table(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        table_id,
        body.version,
    )
    .await;
    respond(
        &headers,
        "close_restaurant_table",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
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
    match db::list_restaurant_tables(
        &pool,
        match &reader {
            Reader::Member(signed_in) => ProductReader::Member(signed_in),
            Reader::Terminal(cashier) => ProductReader::Terminal(cashier),
        },
        query.branch_id,
        query.include_closed.unwrap_or(false),
    )
    .await
    {
        Ok(tables) => (StatusCode::OK, Json(json!({ "tables": tables }))).into_response(),
        Err(CommandError::Refused("session_not_active")) => refuse(
            &headers,
            StatusCode::UNAUTHORIZED,
            "session_not_active",
            "this cashier session has ended; sign in at the till again",
        ),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => {
            error::internal(&headers, &err, "list_restaurant_tables")
        }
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
    use scanpay_types::{OrganizationId, Product};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_restaurant_tables_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        crate::app(super::routes(crate::caller::Api::for_tests(
            testing::app_pool(&options().await, 2).await,
        )))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    /// One organization with an Owner, a Manager, a Finance member, a Cashier
    /// and a Viewer, each with a bearer.
    struct Org {
        owner: String,
        manager: String,
        finance: String,
        cashier: String,
        viewer: String,
    }

    async fn organization(n: u32, product: Option<Product>) -> (OrganizationId, Org) {
        let options = options().await;
        let owner = user(n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        if let Some(product) = product {
            testing::seed_product(&options, org, product).await;
        }
        let mut bearers = vec![testing::seed_bound_bearer(&options, &owner, org).await];
        for (offset, role) in [
            (1, "manager"),
            (2, "finance"),
            (3, "cashier"),
            (4, "viewer"),
        ] {
            let who = user(n + offset).await;
            testing::seed_member(&options, org, who.user_id, role, "active").await;
            bearers.push(testing::seed_bound_bearer(&options, &who, org).await);
        }
        let mut bearers = bearers.into_iter();
        (
            org,
            Org {
                owner: bearers.next().unwrap(),
                manager: bearers.next().unwrap(),
                finance: bearers.next().unwrap(),
                cashier: bearers.next().unwrap(),
                viewer: bearers.next().unwrap(),
            },
        )
    }

    async fn cafe(n: u32) -> Org {
        organization(n, Some(Product::Restaurant)).await.1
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
            .header("x-request-id", "req-tables");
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
            "/v1/restaurant/tables",
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn rename(
        router: &Router,
        bearer: &str,
        n: u32,
        id: &str,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "PATCH",
            &format!("/v1/restaurant/tables/{id}"),
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn close(router: &Router, bearer: &str, n: u32, id: &str, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/restaurant/tables/{id}/close"),
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn list(router: &Router, bearer: Option<&str>, query: &str) -> Response<Body> {
        send(
            router,
            "GET",
            &format!("/v1/restaurant/tables{query}"),
            bearer,
            None,
            "",
        )
        .await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-tables", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn made(router: &Router, bearer: &str, n: u32, name: &str) -> Value {
        let response = create(router, bearer, n, json!({ "name": name })).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await
    }

    #[tokio::test]
    async fn v5_a_table_is_created_listed_renamed_and_closed() {
        let router = router().await;
        let org = cafe(20_000).await;
        let table = made(&router, &org.owner, 1, "T1").await;
        assert_eq!(table["name"], "T1");
        assert_eq!(table["status"], "active");
        assert_eq!(table["version"], 1);
        let id = table["table_id"].as_str().unwrap().to_owned();

        let listed = json_body(list(&router, Some(&org.cashier), "").await).await;
        assert_eq!(listed["tables"][0]["table_id"], id.as_str());

        let renamed = rename(
            &router,
            &org.manager,
            2,
            &id,
            json!({ "name": "Window", "version": 1 }),
        )
        .await;
        assert_eq!(renamed.status(), StatusCode::OK);
        let renamed = json_body(renamed).await;
        assert_eq!(
            (renamed["name"].as_str(), renamed["version"].as_i64()),
            (Some("Window"), Some(2))
        );

        let closed = close(&router, &org.owner, 3, &id, json!({ "version": 2 })).await;
        assert_eq!(closed.status(), StatusCode::OK);
        assert_eq!(json_body(closed).await["status"], "closed");

        let open = json_body(list(&router, Some(&org.viewer), "").await).await;
        assert_eq!(open["tables"], json!([]));
        let all = json_body(list(&router, Some(&org.viewer), "?include_closed=true").await).await;
        assert_eq!(all["tables"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn v5_refusals_have_their_own_status_and_code() {
        let router = router().await;
        let org = cafe(20_010).await;
        let table = made(&router, &org.owner, 1, "T1").await;
        let id = table["table_id"].as_str().unwrap().to_owned();
        let missing = "0193b3a0-0000-7000-8000-00000000dead";

        let taken = create(&router, &org.owner, 2, json!({ "name": "t1" })).await;
        assert_eq!(
            refusal(taken, StatusCode::CONFLICT).await,
            "table_name_taken"
        );
        let branch = create(
            &router,
            &org.owner,
            3,
            json!({ "name": "T2", "branch_id": missing }),
        )
        .await;
        assert_eq!(
            refusal(branch, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
        let nobody = rename(
            &router,
            &org.owner,
            4,
            missing,
            json!({ "name": "X", "version": 1 }),
        )
        .await;
        assert_eq!(
            refusal(nobody, StatusCode::NOT_FOUND).await,
            "table_not_found"
        );
        let stale = rename(
            &router,
            &org.owner,
            5,
            &id,
            json!({ "name": "X", "version": 7 }),
        )
        .await;
        assert_eq!(
            refusal(stale, StatusCode::CONFLICT).await,
            "version_conflict"
        );
        assert_eq!(
            close(&router, &org.owner, 6, &id, json!({ "version": 1 }))
                .await
                .status(),
            StatusCode::OK
        );
        let gone = close(&router, &org.owner, 7, &id, json!({ "version": 2 })).await;
        assert_eq!(refusal(gone, StatusCode::CONFLICT).await, "table_closed");
        let renamed = rename(
            &router,
            &org.owner,
            8,
            &id,
            json!({ "name": "X", "version": 2 }),
        )
        .await;
        assert_eq!(refusal(renamed, StatusCode::CONFLICT).await, "table_closed");
    }

    #[tokio::test]
    async fn v5_a_bad_request_is_400_before_anything_is_stored() {
        let router = router().await;
        let org = cafe(20_020).await;
        for (name, code) in [
            ("   ", "table_name_required"),
            (&"a".repeat(41), "table_name_too_long"),
            ("T\n1", "table_name_has_control_character"),
        ] {
            let response = create(&router, &org.owner, 1, json!({ "name": name })).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        for body in [
            json!({}),
            json!({ "name": 7 }),
            json!({ "name": "T1", "extra": true }),
            json!({ "name": "T1", "branch_id": "nope" }),
        ] {
            let response = create(&router, &org.owner, 2, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
        let no_key = send(
            &router,
            "POST",
            "/v1/restaurant/tables",
            Some(&org.owner),
            None,
            r#"{"name":"T1"}"#,
        )
        .await;
        assert_eq!(
            refusal(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let bad_id = rename(
            &router,
            &org.owner,
            3,
            "not-a-uuid",
            json!({ "name": "X", "version": 1 }),
        )
        .await;
        assert_eq!(
            refusal(bad_id, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let no_version = close(
            &router,
            &org.owner,
            4,
            "0193b3a0-0000-7000-8000-00000000beef",
            json!({}),
        )
        .await;
        assert_eq!(
            refusal(no_version, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let bad_query = list(&router, Some(&org.owner), "?include_closed=maybe").await;
        assert_eq!(
            refusal(bad_query, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let all = json_body(list(&router, Some(&org.owner), "?include_closed=true").await).await;
        assert_eq!(all["tables"], json!([]));
    }

    #[tokio::test]
    async fn v5_a_retry_replays_and_the_same_key_with_another_body_conflicts() {
        let router = router().await;
        let org = cafe(20_030).await;
        let first = json_body(create(&router, &org.owner, 1, json!({ "name": "T1" })).await).await;
        let again = create(&router, &org.owner, 1, json!({ "name": "T1" })).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        let other = create(&router, &org.owner, 1, json!({ "name": "T2" })).await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let all = json_body(list(&router, Some(&org.owner), "").await).await;
        assert_eq!(all["tables"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn v5_only_the_owner_and_a_manager_manage_tables_and_everyone_reads_them() {
        let router = router().await;
        let org = cafe(20_040).await;
        let table = made(&router, &org.manager, 1, "T1").await;
        let id = table["table_id"].as_str().unwrap().to_owned();
        for (n, bearer) in [(2, &org.finance), (3, &org.cashier), (4, &org.viewer)] {
            let response = create(&router, bearer, n, json!({ "name": "T9" })).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let response = rename(
                &router,
                bearer,
                n + 10,
                &id,
                json!({ "name": "T9", "version": 1 }),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let response = close(&router, bearer, n + 20, &id, json!({ "version": 1 })).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
        }
        for bearer in [
            &org.owner,
            &org.manager,
            &org.finance,
            &org.cashier,
            &org.viewer,
        ] {
            let response = list(&router, Some(bearer), "").await;
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn v5_without_a_valid_bearer_token_every_route_is_401() {
        let router = router().await;
        let id = "0193b3a0-0000-7000-8000-00000000beef";
        for (method, uri) in [
            ("POST", "/v1/restaurant/tables".to_owned()),
            ("GET", "/v1/restaurant/tables".to_owned()),
            ("PATCH", format!("/v1/restaurant/tables/{id}")),
            ("POST", format!("/v1/restaurant/tables/{id}/close")),
        ] {
            let response = send(&router, method, &uri, None, Some(&key(1)), "{}").await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated"
            );
        }
    }

    #[tokio::test]
    async fn pos_26_an_organization_that_does_not_run_restaurant_gets_product_not_enabled() {
        let router = router().await;
        let (_, retail) = organization(20_050, Some(Product::Retail)).await;
        let id = "0193b3a0-0000-7000-8000-00000000beef";
        let response = create(&router, &retail.owner, 1, json!({ "name": "T1" })).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let response = rename(
            &router,
            &retail.owner,
            2,
            id,
            json!({ "name": "T1", "version": 1 }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let response = close(&router, &retail.owner, 3, id, json!({ "version": 1 })).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
        let response = list(&router, Some(&retail.owner), "").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
    }

    /// A cashier token at a till of `org`, in the default branch.
    async fn at_till(org: OrganizationId, n: u32) -> String {
        let options = options().await;
        let who = user(n).await;
        testing::seed_member(&options, org, who.user_id, "cashier", "active").await;
        let till = testing::seed_till(&options, org).await;
        let device =
            testing::seed_device(&options, org, till, uuid::Uuid::now_v7().as_bytes()).await;
        testing::seed_cashier_session(&options, &who, org, device)
            .await
            .bearer
    }

    async fn second_branch(org: OrganizationId) -> uuid::Uuid {
        let id = uuid::Uuid::now_v7();
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO shared.branches (id, organization_id, code, name, status, is_default, \
             created_by_user_id, created_at, version) \
             VALUES ($1, $2, 'B02', 'Branch', 'active', false, $1, clock_timestamp(), 1)",
        )
        .bind(id)
        .bind(org.as_uuid())
        .execute(&mut conn)
        .await
        .unwrap();
        id
    }

    #[tokio::test]
    async fn v5_a_till_lists_the_tables_of_its_own_branch_only() {
        let router = router().await;
        let (org, bearers) = organization(20_080, Some(Product::Restaurant)).await;
        let till = at_till(org, 20_086).await;
        let elsewhere = second_branch(org).await;
        let ours = made(&router, &bearers.owner, 1, "Window").await;
        let closed = made(&router, &bearers.owner, 2, "Old").await;
        let closed = closed["table_id"].as_str().unwrap();
        close(&router, &bearers.owner, 3, closed, json!({ "version": 1 })).await;
        let theirs = create(
            &router,
            &bearers.owner,
            4,
            json!({ "name": "Garden", "branch_id": elsewhere }),
        )
        .await;
        assert_eq!(theirs.status(), StatusCode::CREATED);

        let read = list(&router, Some(&till), "").await;
        assert_eq!(read.status(), StatusCode::OK);
        assert_eq!(json_body(read).await["tables"], json!([ours]));
        // Asking for another branch shows a till nothing.
        let read = list(&router, Some(&till), &format!("?branch_id={elsewhere}")).await;
        assert_eq!(json_body(read).await["tables"], json!([]));
        // A till reads; only a member's own token changes tables.
        let response = create(&router, &till, 5, json!({ "name": "T9" })).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn pos_26_a_shops_till_is_refused_the_tables() {
        let router = router().await;
        let (org, _) = organization(20_090, Some(Product::Retail)).await;
        let till = at_till(org, 20_096).await;
        assert_eq!(
            refusal(list(&router, Some(&till), "").await, StatusCode::FORBIDDEN).await,
            "product_not_enabled"
        );
    }

    #[tokio::test]
    async fn r8_another_organization_never_sees_or_changes_a_table() {
        let router = router().await;
        let ours = cafe(20_060).await;
        let theirs = cafe(20_070).await;
        let table = made(&router, &ours.owner, 1, "T1").await;
        let id = table["table_id"].as_str().unwrap().to_owned();
        let all = json_body(list(&router, Some(&theirs.owner), "?include_closed=true").await).await;
        assert_eq!(all["tables"], json!([]));
        let response = rename(
            &router,
            &theirs.owner,
            2,
            &id,
            json!({ "name": "X", "version": 1 }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "table_not_found"
        );
        let response = close(&router, &theirs.owner, 3, &id, json!({ "version": 1 })).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "table_not_found"
        );
    }
}
