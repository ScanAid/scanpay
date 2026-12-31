//! `POST /v1/tills` and `GET /v1/tills`: create and list the session
//! organization's tills (04 §8.4; POS-08; 05 §2).
//!
//! Creating needs `till.manage` (DEC-31: Owner and Manager); any active
//! member may list (05 §2: all roles read). Both are checked inside the
//! transaction; the organization comes from the session, never the body
//! (R-01). `GET /v1/tills/current` is the terminal's own till and the product
//! its business runs, with the cashier token (POS-26). The handler authenticates, then parses, then calls retail, so an
//! unauthenticated caller learns nothing about their key or body. Names and
//! bodies are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch},
};
use scanpay_retail::{db, domain::till::NewTill};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, cashier, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A code and a name; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/tills", get(list).post(create))
        .route("/v1/tills/current", get(current))
        .route("/v1/tills/{id}", patch(move_till))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    code: String,
    name: String,
    /// U6: the till's branch; the default branch when absent.
    branch_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveBody {
    branch_id: Uuid,
}

/// The member-authorization refusals (05 TX-5), all 403.
fn not_allowed(headers: &HeaderMap, code: &'static str) -> Response {
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        "step_up_required" => "confirm it's you, then try again",
        "device_not_bound" => "this device isn't enrolled in this organization",
        "device_revoked" => "this device has been revoked",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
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
                aggregate_id = result["till_id"].as_str().unwrap_or_default(),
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
                "till_code_taken" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "till_code_taken",
                    "another till here already uses this code",
                ),
                "till_session_open" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "till_session_open",
                    "close this till's session before moving it",
                ),
                "till_not_found" => refuse(
                    headers,
                    StatusCode::NOT_FOUND,
                    "till_not_found",
                    "no such till here",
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

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

fn organization_of(signed_in: &scanpay_tx::SignedIn) -> String {
    signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default()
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
    let request = match NewTill::parse(&body.code, &body.name) {
        Ok(request) => request,
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };

    let result = db::create_till(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        &request,
        body.branch_id,
    )
    .await;
    respond(
        &headers,
        "create_till",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
}

async fn move_till(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<MoveBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let (Ok(Path(till_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let result = db::move_till(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        till_id,
        body.branch_id,
    )
    .await;
    respond(
        &headers,
        "move_till",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

async fn list(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::list_tills(&pool, &signed_in).await {
        Ok(tills) => (StatusCode::OK, Json(json!({ "tills": tills }))).into_response(),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_tills"),
        // A read stores no key and checks no session state beyond the token.
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn current(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let cashier = match cashier(&pool, &limits, &headers).await {
        Ok(cashier) => cashier,
        Err(response) => return *response,
    };
    match db::current_till(&pool, &cashier).await {
        Ok(till) => (StatusCode::OK, Json(json!(till))).into_response(),
        Err(CommandError::Refused("session_not_active")) => refuse(
            &headers,
            StatusCode::UNAUTHORIZED,
            "session_not_active",
            "this cashier session has ended; sign in at the till again",
        ),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "current_till"),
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

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_tills_test"))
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

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    async fn post(
        router: &Router,
        authorization: Option<&str>,
        key: Option<&str>,
        body: &str,
    ) -> Response<Body> {
        let mut request = Request::post("/v1/tills")
            .header("content-type", "application/json")
            .header("x-request-id", "req-tills");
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
        post(router, Some(bearer), Some(&key(n)), &body.to_string()).await
    }

    async fn list(router: &Router, authorization: Option<&str>) -> Response<Body> {
        let mut request = Request::get("/v1/tills").header("x-request-id", "req-tills");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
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
        assert_eq!(body["request_id"], "req-tills", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn tills_in(org: OrganizationId) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM retail.tills WHERE organization_id = $1")
            .bind(org.as_uuid())
            .fetch_one(&mut superuser().await)
            .await
            .unwrap()
    }

    fn front() -> Value {
        json!({ "code": "t01", "name": "Front counter" })
    }

    #[tokio::test]
    async fn pos01_creates_a_till_and_lists_it() {
        let router = router().await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let response = create(&router, &bearer, 1, front()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["code"], "T01");
        assert_eq!(created["name"], "Front counter");
        assert_eq!(created["status"], "active");
        assert!(created["till_id"].is_string());

        let response = list(&router, Some(&bearer)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({ "tills": [created] }));
    }

    async fn current(router: &Router, authorization: Option<&str>) -> Response<Body> {
        let mut request = Request::get("/v1/tills/current").header("x-request-id", "req-tills");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// `POS-26`: the till's app shows the screens of the product its business
    /// runs, before any till session is open.
    #[tokio::test]
    async fn pos_26_a_till_reads_itself_and_the_product_its_business_runs() {
        let router = router().await;
        for (n, product, shown) in [
            (900, Some(Product::Restaurant), json!("restaurant")),
            (901, Some(Product::Retail), json!("retail")),
            (902, None, Value::Null),
        ] {
            let options = options().await;
            let owner = user(n).await;
            let org = organization(&owner).await;
            match product {
                Some(product) => testing::seed_product(&options, org, product).await,
                None => testing::clear_product(&options, org).await,
            }
            let till = testing::seed_till(&options, org).await;
            let device = testing::seed_device(&options, org, till, till.as_bytes()).await;
            let at_till = testing::seed_cashier_session(&options, &owner, org, device)
                .await
                .bearer;
            let bearer = bound(&owner, org).await;

            let response = current(&router, Some(&at_till)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let mut expected =
                json_body(list(&router, Some(&bearer)).await).await["tills"][0].take();
            assert_eq!(expected["till_id"], till.to_string());
            expected["product"] = shown;
            assert_eq!(json_body(response).await, expected);

            // A member's own token is at no till.
            for token in [None, Some(bearer.as_str())] {
                assert_eq!(
                    refusal(current(&router, token).await, StatusCode::UNAUTHORIZED).await,
                    "unauthenticated"
                );
            }
        }
    }

    async fn default_branch(org: OrganizationId) -> Uuid {
        sqlx::query_scalar(
            "SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    async fn seed_branch(org: OrganizationId, code: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO shared.branches (id, organization_id, code, name, status, is_default, \
             created_by_user_id, created_at, version) \
             VALUES ($1, $2, $3, 'Branch', 'active', false, $1, clock_timestamp(), 1)",
        )
        .bind(id)
        .bind(org.as_uuid())
        .bind(code)
        .execute(&mut superuser().await)
        .await
        .unwrap();
        id
    }

    async fn move_till(
        router: &Router,
        bearer: &str,
        n: u32,
        till: &str,
        body: Value,
    ) -> Response<Body> {
        let request = Request::patch(format!("/v1/tills/{till}"))
            .header("content-type", "application/json")
            .header("x-request-id", "req-tills")
            .header("authorization", bearer)
            .header("idempotency-key", key(n))
            .body(Body::from(body.to_string()))
            .unwrap();
        router.clone().oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn u6_a_till_is_created_in_the_default_branch_unless_another_is_named() {
        let router = router().await;
        let owner = user(20).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let default = default_branch(org).await;
        let kitwe = seed_branch(org, "KW1").await;

        let first = json_body(create(&router, &bearer, 20, front()).await).await;
        assert_eq!(first["branch_id"], json!(default));
        let named = json!({ "code": "T02", "name": "Kitwe till", "branch_id": kitwe });
        let second = json_body(create(&router, &bearer, 21, named.clone()).await).await;
        assert_eq!(second["branch_id"], json!(kitwe));

        // The same key with a different branch is a different request.
        let other = json!({ "code": "T02", "name": "Kitwe till", "branch_id": default });
        let response = create(&router, &bearer, 21, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        assert_eq!(listed, json!({ "tills": [first, second] }));
    }

    #[tokio::test]
    async fn u6_a_till_cannot_be_created_in_a_branch_that_is_not_the_organizations() {
        let router = router().await;
        let (a, b) = (user(22).await, user(23).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let bearer_b = bound(&b, org_b).await;
        let foreign = default_branch(org_a).await;

        for (n, branch) in [(22, foreign), (23, Uuid::now_v7())] {
            let body = json!({ "code": "T01", "name": "x", "branch_id": branch });
            let response = create(&router, &bearer_b, n, body).await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "branch_not_found"
            );
        }
        assert_eq!(tills_in(org_b).await, 0);
    }

    #[tokio::test]
    async fn u6_a_till_moves_to_another_branch_and_history_does_not() {
        let router = router().await;
        let owner = user(24).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let kitwe = seed_branch(org, "KW1").await;
        let till = json_body(create(&router, &bearer, 24, front()).await).await;
        let id = till["till_id"].as_str().unwrap();

        let response = move_till(&router, &bearer, 25, id, json!({ "branch_id": kitwe })).await;
        assert_eq!(response.status(), StatusCode::OK);
        let moved = json_body(response).await;
        assert_eq!(moved["branch_id"], json!(kitwe));
        assert_eq!(moved["code"], "T01");
        let again = move_till(&router, &bearer, 25, id, json!({ "branch_id": kitwe })).await;
        assert_eq!(json_body(again).await, moved, "a retry repeats the answer");
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        assert_eq!(listed["tills"][0]["branch_id"], json!(kitwe));
        let other = move_till(
            &router,
            &bearer,
            25,
            id,
            json!({ "branch_id": default_branch(org).await }),
        )
        .await;
        assert_eq!(
            refusal(other, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        // The audit says where the till came from and went to, once.
        let main = default_branch(org).await;
        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM shared.audit_records \
             WHERE organization_id = $1 AND action = 'move_till' ORDER BY occurred_at",
        )
        .bind(org.as_uuid())
        .fetch_all(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(reasons, [format!("from {main} to {kitwe}")]);
    }

    #[tokio::test]
    async fn u6_a_till_with_an_open_session_cannot_move() {
        let router = router().await;
        let owner = user(26).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let kitwe = seed_branch(org, "KW1").await;
        let till = json_body(create(&router, &bearer, 26, front()).await).await;
        let id: Uuid = till["till_id"].as_str().unwrap().parse().unwrap();
        let session = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
             cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
             version) \
             VALUES ($1, $2, $3, $1, $1, $1, 'ZMW', 0, 'open', clock_timestamp(), 1)",
        )
        .bind(session)
        .bind(org.as_uuid())
        .bind(id)
        .execute(&mut superuser().await)
        .await
        .unwrap();

        let response = move_till(
            &router,
            &bearer,
            27,
            &id.to_string(),
            json!({ "branch_id": kitwe }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "till_session_open"
        );
        sqlx::query(
            "UPDATE retail.till_sessions SET state = 'counting', version = 2 WHERE id = $1",
        )
        .bind(session)
        .execute(&mut superuser().await)
        .await
        .unwrap();
        let response = move_till(
            &router,
            &bearer,
            28,
            &id.to_string(),
            json!({ "branch_id": kitwe }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "till_session_open",
            "a session being counted still holds the till"
        );
    }

    #[tokio::test]
    async fn u6_moving_a_till_needs_till_manage_and_stays_inside_the_organization() {
        let router = router().await;
        let (owner, cashier, other) = (user(29).await, user(30).await, user(31).await);
        let org = organization(&owner).await;
        let other_org = organization(&other).await;
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let (owner_bearer, cashier_bearer, other_bearer) = (
            bound(&owner, org).await,
            bound(&cashier, org).await,
            bound(&other, other_org).await,
        );
        let kitwe = seed_branch(org, "KW1").await;
        let till = json_body(create(&router, &owner_bearer, 29, front()).await).await;
        let id = till["till_id"].as_str().unwrap();

        let response = move_till(
            &router,
            &cashier_bearer,
            30,
            id,
            json!({ "branch_id": kitwe }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        // Another organization sees no such till, and no such branch.
        let theirs = default_branch(other_org).await;
        let response = move_till(
            &router,
            &other_bearer,
            31,
            id,
            json!({ "branch_id": theirs }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "till_not_found"
        );
        let response = move_till(
            &router,
            &owner_bearer,
            32,
            id,
            json!({ "branch_id": theirs }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
        let response = move_till(
            &router,
            &owner_bearer,
            33,
            &Uuid::now_v7().to_string(),
            json!({ "branch_id": kitwe }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "till_not_found"
        );
        for bad in [
            json!({}),
            json!({ "branch_id": "x" }),
            json!({ "branch_id": kitwe, "code": "T9" }),
        ] {
            let response = move_till(&router, &owner_bearer, 34, id, bad).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
    }

    #[tokio::test]
    async fn a_retry_returns_the_same_till_and_another_body_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let first = json_body(create(&router, &bearer, 2, front()).await).await;
        let again = create(&router, &bearer, 2, front()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);

        let other = json!({ "code": "T02", "name": "Back" });
        let response = create(&router, &bearer, 2, other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(tills_in(org).await, 1);
    }

    #[tokio::test]
    async fn a_taken_code_is_409_till_code_taken() {
        let router = router().await;
        let owner = user(3).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        create(&router, &bearer, 3, front()).await;

        let response = create(&router, &bearer, 4, json!({ "code": "T01", "name": "x" })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "till_code_taken"
        );
        assert_eq!(tills_in(org).await, 1);
    }

    #[tokio::test]
    async fn dec31_a_cashier_is_403_not_permitted_to_create_but_may_list() {
        let router = router().await;
        let (owner, cashier) = (user(4).await, user(5).await);
        let org = organization(&owner).await;
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let bearer = bound(&cashier, org).await;

        let response = create(&router, &bearer, 5, front()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = list(&router, Some(&bearer)).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "05 §2: all roles read tills"
        );
        assert_eq!(tills_in(org).await, 0);
    }

    #[tokio::test]
    async fn r08_another_organizations_tills_are_never_listed() {
        let router = router().await;
        let (a, b) = (user(6).await, user(7).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        create(&router, &bearer_a, 6, front()).await;

        let response = list(&router, Some(&bearer_b)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({ "tills": [] }));
        let response = create(&router, &bearer_b, 7, front()).await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "codes are per organization"
        );
    }

    #[tokio::test]
    async fn a_session_with_no_organization_is_403_organization_not_selected() {
        let router = router().await;
        let someone = user(8).await;
        let response = create(&router, &someone.bearer, 8, front()).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
        let response = list(&router, Some(&someone.bearer)).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
    }

    #[tokio::test]
    async fn without_a_valid_token_it_is_401_before_the_key_and_body() {
        let router = router().await;
        let response = post(&router, None, None, "not json").await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let response = list(&router, Some("Bearer nope")).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn a_bad_key_body_or_till_is_400_with_its_code() {
        let router = router().await;
        let owner = user(9).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let body = front().to_string();

        for bad_key in [None, Some("not-a-uuid")] {
            let response = post(&router, Some(&bearer), bad_key, &body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key"
            );
        }
        for bad_body in [
            "not json",
            "{}",
            r#"{"code":"T1","name":"x","status":"retired"}"#,
        ] {
            let response = post(&router, Some(&bearer), Some(&key(10)), bad_body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad_body}"
            );
        }
        let cases = [
            (json!({ "code": "T-1", "name": "x" }), "till_code_invalid"),
            (json!({ "code": "T1", "name": " " }), "till_name_required"),
            (
                json!({ "code": "T1", "name": "x".repeat(81) }),
                "till_name_too_long",
            ),
            (
                json!({ "code": "T1", "name": "a\nb" }),
                "name_has_control_character",
            ),
        ];
        for (n, (body, code)) in (11..).zip(cases) {
            let response = create(&router, &bearer, n, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        assert_eq!(tills_in(org).await, 0);
    }

    #[tokio::test]
    async fn u6_a_closed_branch_takes_no_new_till_and_no_move() {
        let router = router().await;
        let owner = user(60).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let closed = seed_branch(org, "KW9").await;
        sqlx::query("UPDATE shared.branches SET status = 'closed', version = 2 WHERE id = $1")
            .bind(closed)
            .execute(&mut superuser().await)
            .await
            .unwrap();
        let body = json!({ "code": "t01", "name": "Front counter", "branch_id": closed });
        assert_eq!(
            refusal(
                create(&router, &bearer, 60, body).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
        let till = json_body(create(&router, &bearer, 61, front()).await).await;
        let id = till["till_id"].as_str().unwrap();
        let moved = move_till(&router, &bearer, 62, id, json!({ "branch_id": closed })).await;
        assert_eq!(
            refusal(moved, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
    }
}
