//! `POST /v1/tills` and `GET /v1/tills`: create and list the session
//! organization's tills (04 §8.4; POS-08; 05 §2).
//!
//! Creating needs `till.manage` (DEC-31: Owner and Manager); any active
//! member may list (05 §2: all roles read). Both are checked inside the
//! transaction; the organization comes from the session, never the body
//! (R-01). The handler authenticates, then parses, then calls retail, so an
//! unauthenticated caller learns nothing about their key or body. Names and
//! bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use scanpay_retail::{db, domain::till::NewTill};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn, authenticate};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tracing::{error, info};

use crate::{
    bearer::{bearer, idempotency_key},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A code and a name; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(pool: PgPool) -> Router {
    Router::new()
        .route("/v1/tills", get(list).post(create))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(pool)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    code: String,
    name: String,
}

/// Boxed: a `Response` is large, and this is only the refusal path.
async fn signed_in(pool: &PgPool, headers: &HeaderMap) -> Result<SignedIn, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(unauthenticated(headers)));
    };
    match authenticate(pool, &token).await {
        Ok(Some(signed_in)) => Ok(signed_in),
        Ok(None) => Err(Box::new(unauthenticated(headers))),
        Err(err) => Err(Box::new(error::internal(headers, &err, "authentication"))),
    }
}

/// The member-authorization refusals (05 TX-5), all 403.
fn not_allowed(headers: &HeaderMap, code: &'static str) -> Response {
    let message = match code {
        "organization_not_selected" => "select an organization first",
        "membership_inactive" => "your membership here is not active",
        "organization_inactive" => "this organization is not active",
        "step_up_required" => "confirm it's you, then try again",
        _ => "your role can't do that",
    };
    refuse(headers, StatusCode::FORBIDDEN, code, message)
}

async fn create(
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "send an Idempotency-Key header: a lower-case UUID",
        );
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

    let result = db::create_till(&pool, &signed_in, key, request_id(&headers), &request).await;
    let organization_id = signed_in
        .organization()
        .map(|o| o.organization_id().to_string())
        .unwrap_or_default();
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(
                command_key = "create_till",
                aggregate_id = result["till_id"].as_str().unwrap_or_default(),
                organization_id,
                outcome = "succeeded",
                replayed,
            );
            (StatusCode::CREATED, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) if code == "till_code_taken" => {
            info!(
                command_key = "create_till",
                organization_id,
                refusal = "till_code_taken"
            );
            refuse(
                &headers,
                StatusCode::CONFLICT,
                "till_code_taken",
                "another till here already uses this code",
            )
        }
        // create_till stores no other refusal.
        Ok(Completed {
            outcome: Outcome::Refused(_),
            ..
        }) => {
            error!(command_key = "create_till", "unexpected stored refusal");
            refuse(
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "something went wrong; try again",
            )
        }
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        Err(CommandError::Refused(code)) => {
            info!(command_key = "create_till", organization_id, refusal = code);
            not_allowed(&headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(
                command_key = "create_till",
                organization_id,
                refusal = "idempotency_conflict"
            );
            refuse(
                &headers,
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "this Idempotency-Key was used for a different request",
            )
        }
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "create_till"),
    }
}

async fn list(State(pool): State<PgPool>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &headers).await {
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
            .get_or_init(|| testing::database("scanpay_api_tills_test"))
            .await
            .clone()
    }

    async fn superuser() -> PgConnection {
        PgConnection::connect_with(&options().await).await.unwrap()
    }

    async fn router() -> Router {
        crate::app(routes(testing::app_pool(&options().await, 2).await))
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
}
