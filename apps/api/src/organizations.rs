//! `POST /v1/organizations`: create an organization (04 §8.0.4; 05 §2).
//!
//! Any signed-in user may create one; they become its founder, and
//! `organization.created` names them (CR-3). The handler only authenticates,
//! parses and calls the shared domain, in that order, so an unauthenticated
//! caller learns nothing about their key or body. The key is scoped to the
//! caller (05 TX-7). Names and bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use scanpay_shared::{db, domain::NewOrganization};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_types::Product;
use serde::Deserialize;
use tracing::{error, info};

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// Two names; anything larger is refused before parsing.
const BODY_LIMIT: usize = 16 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/organizations", post(create))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    legal_name: String,
    trading_name: Option<String>,
    /// `retail` when left out (POS-26).
    product: Option<String>,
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
    let product = match body.product.as_deref().map(Product::parse).transpose() {
        Ok(product) => product.unwrap_or(Product::Retail),
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let request = match NewOrganization::parse(&body.legal_name, body.trading_name.as_deref()) {
        Ok(request) => request.with_product(product),
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };

    let result =
        db::create_organization(&pool, &signed_in, key, request_id(&headers), &request).await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            let id = result["organization_id"].as_str().unwrap_or_default();
            info!(
                command_key = "create_organization",
                aggregate_id = id,
                organization_id = id,
                outcome = "succeeded",
                replayed,
            );
            (StatusCode::CREATED, Json(result)).into_response()
        }
        // create_organization stores no business refusal; one here means the
        // stored record and this code disagree.
        Ok(Completed {
            outcome: Outcome::Refused(_),
            ..
        }) => {
            error!(
                command_key = "create_organization",
                "unexpected stored refusal"
            );
            refuse(
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "something went wrong; try again",
            )
        }
        Err(CommandError::Unauthenticated) => unauthenticated(&headers),
        // `user_held`: the hold landed after authentication.
        Err(CommandError::Refused(code)) => {
            info!(command_key = "create_organization", refusal = code);
            refuse(
                &headers,
                StatusCode::FORBIDDEN,
                code,
                "this account can't do that now",
            )
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(
                command_key = "create_organization",
                refusal = "idempotency_conflict"
            );
            refuse(
                &headers,
                StatusCode::CONFLICT,
                "idempotency_conflict",
                "this Idempotency-Key was used for a different request",
            )
        }
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "create_organization"),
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
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_organizations_test"))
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

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    /// A request with any of the three parts left out or replaced.
    async fn post(
        router: &Router,
        authorization: Option<&str>,
        key: Option<&str>,
        body: &str,
    ) -> Response<Body> {
        let mut request = Request::post("/v1/organizations")
            .header("content-type", "application/json")
            .header("x-request-id", "req-orgs");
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

    async fn create(router: &Router, user: &SeededUser, key: &str, body: Value) -> Response<Body> {
        post(router, Some(&user.bearer), Some(key), &body.to_string()).await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-orgs", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn organizations_founded_by(user: &SeededUser) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM shared.organizations WHERE created_by_user_id = $1",
        )
        .bind(user.user_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    fn kabwe() -> Value {
        json!({ "legal_name": "Kabwe Traders Ltd", "trading_name": "Kabwe Mart" })
    }

    #[tokio::test]
    async fn shr_21_creates_an_active_organization_founded_by_the_caller() {
        let router = router().await;
        let founder = user(101).await;
        let response = create(&router, &founder, &key(1), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let id: Uuid = json_body(response).await["organization_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let mut admin = superuser().await;
        let (legal, trading, status, created_by): (String, Option<String>, String, Uuid) =
            sqlx::query_as(
                "SELECT legal_name, trading_name, status, created_by_user_id \
                 FROM shared.organizations WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&mut admin)
            .await
            .unwrap();
        assert_eq!(legal, "Kabwe Traders Ltd");
        assert_eq!(trading.as_deref(), Some("Kabwe Mart"));
        assert_eq!(status, "active");
        assert_eq!(created_by, founder.user_id);
        let founding: Uuid = sqlx::query_scalar(
            "SELECT (payload->>'founding_user_id')::uuid FROM shared.outbox_events \
             WHERE event_type = 'organization.created' AND aggregate_id = $1",
        )
        .bind(id)
        .fetch_one(&mut admin)
        .await
        .unwrap();
        assert_eq!(founding, founder.user_id);
    }

    async fn created_event_product(id: Uuid) -> Value {
        sqlx::query_scalar(
            "SELECT payload->'product' FROM shared.outbox_events \
             WHERE event_type = 'organization.created' AND aggregate_id = $1",
        )
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn pos_26_the_organization_created_event_names_the_product() {
        let router = router().await;
        let founder = user(111).await;
        for (n, product) in [
            (11, "restaurant"),
            (12, "fuel"),
            (13, "transit"),
            (14, "retail"),
        ] {
            let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": product });
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(response.status(), StatusCode::CREATED, "{product}");
            let id: Uuid = json_body(response).await["organization_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(created_event_product(id).await, json!(product));
        }
    }

    #[tokio::test]
    async fn pos_26_an_organization_created_without_a_product_runs_retail() {
        let router = router().await;
        let founder = user(112).await;
        let response = create(&router, &founder, &key(15), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let id: Uuid = json_body(response).await["organization_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(created_event_product(id).await, json!("retail"));
    }

    #[tokio::test]
    async fn pos_26_an_unknown_product_is_400_invalid_product_and_nothing_is_created() {
        let router = router().await;
        let founder = user(113).await;
        for (n, product) in [(16, "bar"), (17, "Retail"), (18, "")] {
            let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": product });
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_product",
                "{product:?}"
            );
        }
        // Not a string at all is an invalid request, as for any other field.
        let body = json!({ "legal_name": "Kabwe Traders Ltd", "product": 7 });
        let response = create(&router, &founder, &key(19), body).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn pos_26_the_same_key_with_another_product_is_409_idempotency_conflict() {
        let router = router().await;
        let founder = user(114).await;
        let cafe = json!({ "legal_name": "Kabwe Traders Ltd", "product": "restaurant" });
        let first = create(&router, &founder, &key(20), cafe.clone()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let again = create(&router, &founder, &key(20), cafe).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        let fuel = json!({ "legal_name": "Kabwe Traders Ltd", "product": "fuel" });
        let response = create(&router, &founder, &key(20), fuel).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    #[tokio::test]
    async fn a_retry_with_the_same_key_and_body_returns_the_same_organization() {
        let router = router().await;
        let founder = user(102).await;
        let first = create(&router, &founder, &key(2), kabwe()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first = json_body(first).await;
        let again = create(&router, &founder, &key(2), kabwe()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    #[tokio::test]
    async fn the_same_key_with_a_different_body_is_409_idempotency_conflict() {
        let router = router().await;
        let founder = user(103).await;
        let first = create(&router, &founder, &key(3), kabwe()).await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let other = json!({ "legal_name": "Ndola Hardware Ltd" });
        let response = create(&router, &founder, &key(3), other).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        assert_eq!(organizations_founded_by(&founder).await, 1);
    }

    /// Keys are scoped to the caller (05 TX-7): another user's key never
    /// returns, or blocks, someone else's organization.
    #[tokio::test]
    async fn another_user_with_the_same_key_gets_their_own_organization() {
        let router = router().await;
        let (first, second) = (user(104).await, user(105).await);
        let a = json_body(create(&router, &first, &key(4), kabwe()).await).await;
        let response = create(&router, &second, &key(4), kabwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let b = json_body(response).await;
        assert_ne!(a["organization_id"], b["organization_id"]);
        assert_eq!(organizations_founded_by(&second).await, 1);
    }

    #[tokio::test]
    async fn without_a_valid_bearer_token_it_is_401_and_nothing_is_created() {
        let router = router().await;
        let body = kabwe().to_string();
        let unknown = format!("Bearer {}", "A".repeat(43));
        for authorization in [
            None,
            Some("Basic dXNlcjpwYXNz"),
            Some("Bearer"),
            Some("Bearer not a token!"),
            Some(unknown.as_str()),
        ] {
            let response = post(&router, authorization, Some(&key(5)), &body).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{authorization:?}"
            );
        }
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shared.command_keys WHERE key = $1::uuid")
                .bind(key(5))
                .fetch_one(&mut superuser().await)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    /// Authentication comes first: an unauthenticated caller learns nothing
    /// about their body or key.
    #[tokio::test]
    async fn authentication_is_checked_before_the_key_and_body() {
        let router = router().await;
        let response = post(&router, None, None, "not json").await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    /// A held user's token stops authenticating (05 §4), so they are sent
    /// back to sign in, where the hold refuses them `account_unavailable`.
    #[tokio::test]
    async fn a_held_users_token_is_401_and_nothing_is_created() {
        let router = router().await;
        let held = user(106).await;
        sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
            .bind(held.user_id)
            .execute(&mut superuser().await)
            .await
            .unwrap();
        let response = create(&router, &held, &key(6), kabwe()).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        assert_eq!(organizations_founded_by(&held).await, 0);
    }

    #[tokio::test]
    async fn a_missing_or_malformed_idempotency_key_is_400() {
        let router = router().await;
        let founder = user(107).await;
        let bearer = &founder.bearer;
        let body = kabwe().to_string();
        for key in [
            None,
            Some("not-a-uuid"),
            Some("00000000-0000-0000-0000-000000000000"),
            Some("0193B3A0-0000-7000-8000-000000000007"),
        ] {
            let response = post(&router, Some(bearer), key, &body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key",
                "{key:?}"
            );
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn a_malformed_body_is_400_invalid_request() {
        let router = router().await;
        let founder = user(108).await;
        let bearer = &founder.bearer;
        for body in [
            "not json",
            "{}",
            r#"{"legal_name": 7}"#,
            r#"{"legal_name": "Kabwe Traders Ltd", "status": "closed"}"#,
        ] {
            let response = post(&router, Some(bearer), Some(&key(8)), body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{body}"
            );
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }

    #[tokio::test]
    async fn invalid_names_are_400_with_their_code() {
        let router = router().await;
        let founder = user(109).await;
        let long = "x".repeat(201);
        let cases = [
            (json!({ "legal_name": "   " }), "legal_name_required"),
            (json!({ "legal_name": long }), "legal_name_too_long"),
            (
                json!({ "legal_name": "Kabwe", "trading_name": long }),
                "trading_name_too_long",
            ),
            (
                json!({ "legal_name": "Kabwe\nTraders" }),
                "name_has_control_character",
            ),
        ];
        for (n, (body, code)) in (10..).zip(cases) {
            let response = create(&router, &founder, &key(n), body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        assert_eq!(organizations_founded_by(&founder).await, 0);
    }
}
