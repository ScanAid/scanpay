//! `POST /v1/sessions/organization`: select the organization for the
//! business workspace (04 §8.0.4 `select_organization`; 05 §2; R-01).
//!
//! A live member of an active organization gets a new session bound to it;
//! the calling session is left as it was. No idempotency key (decided
//! 18 Dec 2026): a stored key can't replay tokens without storing them, and a
//! retry only issues another session in the same family. The handler
//! authenticates first, so an unauthenticated caller learns nothing about the
//! body. Tokens and bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::post,
};
use scanpay_shared::db::auth::{self, SelectRefusal};
use scanpay_tx::authenticate;
use scanpay_types::OrganizationId;
use serde::Deserialize;
use sqlx::PgPool;
use tracing::info;

use crate::{
    bearer::bearer,
    error::{self, invalid_request, refuse, unauthenticated},
    sign_in::tokens,
};

/// One id; anything larger is refused before parsing.
const BODY_LIMIT: usize = 1024;

pub fn routes(pool: PgPool) -> Router {
    Router::new()
        .route("/v1/sessions/organization", post(select))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(pool)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectBody {
    organization_id: OrganizationId,
}

async fn select(
    State(pool): State<PgPool>,
    headers: HeaderMap,
    body: Result<Json<SelectBody>, JsonRejection>,
) -> Response {
    let Some(token) = bearer(&headers) else {
        return unauthenticated(&headers);
    };
    let caller = match authenticate(&pool, &token).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return unauthenticated(&headers),
        Err(err) => return error::internal(&headers, &err, "authentication"),
    };
    let Ok(Json(SelectBody { organization_id })) = body else {
        return invalid_request(&headers);
    };

    match auth::select_organization(&pool, &caller, organization_id).await {
        Ok(Ok(session)) => {
            info!(
                command_key = "select_organization",
                aggregate_id = %session.session_id,
                organization_id = %organization_id,
                outcome = "succeeded",
            );
            tokens(&session, None)
        }
        Ok(Err(SelectRefusal::Unauthenticated)) => unauthenticated(&headers),
        Ok(Err(refusal)) => {
            info!(
                command_key = "select_organization",
                organization_id = %organization_id,
                refusal = refusal.code(),
            );
            let message = match refusal {
                SelectRefusal::MembershipInactive => "your membership here is suspended",
                SelectRefusal::OrganizationInactive => "this organization isn't active",
                _ => "you can't open this organization",
            };
            refuse(&headers, StatusCode::FORBIDDEN, refusal.code(), message)
        }
        Err(err) => error::internal(&headers, &err, "select_organization"),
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
    use scanpay_tx::{
        authenticate,
        testing::{self, SeededUser},
    };
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::{PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_sessions_test"))
            .await
            .clone()
    }

    async fn pool() -> PgPool {
        testing::app_pool(&options().await, 2).await
    }

    fn router(pool: &PgPool) -> Router {
        crate::app(routes(pool.clone()))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn organization(founder: &SeededUser, status: &str) -> OrganizationId {
        testing::seed_organization(&options().await, founder.user_id, status).await
    }

    async fn post(router: &Router, authorization: Option<&str>, body: &str) -> Response<Body> {
        let mut request = Request::post("/v1/sessions/organization")
            .header("content-type", "application/json")
            .header("x-request-id", "req-sessions");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn select(router: &Router, caller: &SeededUser, org: OrganizationId) -> Response<Body> {
        let body = json!({ "organization_id": org.to_string() }).to_string();
        post(router, Some(&caller.bearer), &body).await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-sessions", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn r01_a_member_gets_tokens_bound_to_the_organization_never_cached() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(1).await;
        let org = organization(&owner, "active").await;

        let response = select(&router, &owner, org).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert_eq!(body["user_id"], owner.user_id.to_string());
        assert_eq!(body["organization_id"], org.to_string());
        assert!(body["access_expires_in"].as_i64().unwrap() > 0, "{body}");
        assert!(body["refresh_expires_in"].as_i64().unwrap() > 0, "{body}");
        assert!(body["refresh_token"].is_string(), "{body}");

        let token = body["access_token"].as_str().unwrap().parse().unwrap();
        let bound = authenticate(&pool, &token).await.unwrap().unwrap();
        assert_eq!(bound.organization().unwrap().organization_id(), org);
    }

    #[tokio::test]
    async fn a_retry_issues_another_session_and_both_work() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(2).await;
        let org = organization(&owner, "active").await;

        let first = json_body(select(&router, &owner, org).await).await;
        let second = select(&router, &owner, org).await;
        assert_eq!(
            second.status(),
            StatusCode::OK,
            "no key, nothing to conflict"
        );
        let second = json_body(second).await;
        assert_ne!(first["access_token"], second["access_token"]);
        for body in [first, second] {
            let token = body["access_token"].as_str().unwrap().parse().unwrap();
            assert!(authenticate(&pool, &token).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn an_unauthenticated_caller_is_refused_before_the_body_is_read() {
        let pool = pool().await;
        let router = router(&pool);
        let unknown = format!("Bearer {}", "u".repeat(43));
        for authorization in [None, Some("Bearer short"), Some(unknown.as_str())] {
            assert_eq!(
                refusal(
                    post(&router, authorization, "not json").await,
                    StatusCode::UNAUTHORIZED
                )
                .await,
                "unauthenticated"
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_body_is_invalid_request() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(3).await;
        let org = organization(&owner, "active").await;
        for body in [
            "not json".to_owned(),
            json!({}).to_string(),
            json!({ "organization_id": "not-a-uuid" }).to_string(),
            json!({ "organization_id": org.to_string().to_uppercase() }).to_string(),
            json!({ "organization_id": Uuid::nil().to_string() }).to_string(),
            json!({ "organization_id": org.to_string(), "role": "owner" }).to_string(),
        ] {
            assert_eq!(
                refusal(
                    post(&router, Some(&owner.bearer), &body).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn a_member_of_another_organization_is_not_permitted_as_for_an_unknown_one() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(4).await;
        let other_owner = user(5).await;
        let org = organization(&owner, "active").await;
        organization(&other_owner, "active").await;
        let unknown = OrganizationId::try_from(Uuid::now_v7()).unwrap();

        for target in [org, unknown] {
            assert_eq!(
                refusal(
                    select(&router, &other_owner, target).await,
                    StatusCode::FORBIDDEN
                )
                .await,
                "not_permitted"
            );
        }
    }

    #[tokio::test]
    async fn a_suspended_member_is_refused_membership_inactive() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(6).await;
        let cashier = user(7).await;
        let org = organization(&owner, "active").await;
        testing::seed_member(
            &options().await,
            org,
            cashier.user_id,
            "cashier",
            "suspended",
        )
        .await;

        assert_eq!(
            refusal(select(&router, &cashier, org).await, StatusCode::FORBIDDEN).await,
            "membership_inactive"
        );
    }

    #[tokio::test]
    async fn a_member_of_an_inactive_organization_is_refused_organization_inactive() {
        let pool = pool().await;
        let router = router(&pool);
        let owner = user(8).await;
        let org = organization(&owner, "suspended").await;

        assert_eq!(
            refusal(select(&router, &owner, org).await, StatusCode::FORBIDDEN).await,
            "organization_inactive"
        );
    }
}
