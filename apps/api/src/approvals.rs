//! The approval endpoints (Workflow Draft 0.3; DEC-37's safe default, every
//! cash-up variance is approved; decided by Mwapsam 19 Dec 2026), with the
//! member's own access token and permission `cash.approve`:
//! - `GET /v1/approvals`: the organization's pending requests.
//! - `POST /v1/approvals/{id}/approve`, `/reject`: decide one, with a reason,
//!   never on one's own count (R7). An approval moves no money (R4); retail
//!   closes the till session when it consumes the decision.
//!
//! Tokens, reasons and bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection, rejection::PathRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_workflow::{
    db::{self, Verdict},
    domain::Reason,
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::Limits,
};

/// A reason of at most 500 characters; anything larger is refused before
/// parsing.
const BODY_LIMIT: usize = 4096;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/approvals", get(list))
        .route("/v1/approvals/{id}/approve", post(approve))
        .route("/v1/approvals/{id}/reject", post(reject))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "self_approval" => (
            StatusCode::FORBIDDEN,
            "you can't approve or reject your own refund or your own count; another Owner or Manager must decide it",
        ),
        "approval_not_found" => (StatusCode::NOT_FOUND, "no such approval request here"),
        "approval_not_pending" => (StatusCode::CONFLICT, "this request is already decided"),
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

async fn list(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::list_approvals(&pool, &signed_in).await {
        Ok(approvals) => (StatusCode::OK, Json(json!({ "approvals": approvals }))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_approvals"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    reason: String,
}

async fn approve(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
) -> Response {
    decide(&pool, &limits, &headers, id, body, Verdict::Approve).await
}

async fn reject(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
) -> Response {
    decide(&pool, &limits, &headers, id, body, Verdict::Reject).await
}

async fn decide(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
    verdict: Verdict,
) -> Response {
    const COMMAND: &str = "decide_approval";
    let signed_in = match signed_in(pool, limits, headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(headers) else {
        return refuse(
            headers,
            StatusCode::BAD_REQUEST,
            "invalid_idempotency_key",
            "send an Idempotency-Key header: a lower-case UUID",
        );
    };
    let Ok(Path(id)) = id else {
        return refusal(headers, "approval_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(headers);
    };
    let reason = match Reason::parse(&body.reason) {
        Ok(reason) => reason,
        Err(err) => {
            return refuse(
                headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let result = db::decide_approval(
        pool,
        &signed_in,
        key,
        request_id(headers),
        id,
        verdict,
        &reason,
    )
    .await;
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key = COMMAND, outcome = "succeeded", replayed);
            (StatusCode::OK, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key = COMMAND, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key = COMMAND, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key = COMMAND, refusal = "idempotency_conflict");
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, COMMAND),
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
        OutboxEvent,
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
            .get_or_init(|| testing::database("scanpay_api_approvals_test"))
            .await
            .clone()
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
        seeded
    }

    async fn bound(user: &SeededUser, org: OrganizationId) -> String {
        testing::seed_bound_bearer(&options().await, user, org).await
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    /// A pending till-variance request counted by `counter`, as workflow
    /// opens it when retail holds a variance.
    async fn pending(pool: &PgPool, org: OrganizationId, counter: Uuid) -> Uuid {
        let (session, count) = (Uuid::now_v7(), Uuid::now_v7());
        let event = OutboxEvent {
            event_id: Uuid::now_v7(),
            event_type: "till_session.variance_held".to_owned(),
            event_version: 1,
            producer: "retail".to_owned(),
            organization_id: Some(org),
            aggregate_type: "till_session_cash_up".to_owned(),
            aggregate_id: session,
            aggregate_version: 1,
            correlation_id: "req-held".to_owned(),
            payload: json!({
                "till_session_id": session,
                "count_id": count,
                "currency": "ZMW",
                "variance_minor": 300,
                "counted_by_user_id": counter,
            }),
            attempts: 0,
        };
        scanpay_workflow::consumers::till_session_variance_held(pool, &event)
            .await
            .unwrap();
        let mut conn: sqlx::PgConnection =
            <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
                .await
                .unwrap();
        sqlx::query_scalar("SELECT id FROM workflow.approval_requests WHERE subject_ref = $1")
            .bind(count)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-approvals")
            .header("content-type", "application/json")
            .header("authorization", bearer);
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

    #[tokio::test]
    async fn r7_self_approval_says_nobody_decides_their_own_refund_or_count() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", "req-approvals".parse().unwrap());
        let response = super::refusal(&headers, "self_approval");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = json_body(response).await;
        assert_eq!(
            body["code"], "self_approval",
            "the code clients rely on is unchanged"
        );
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("your own refund"), "{message}");
        assert!(message.contains("count"), "{message}");
    }

    async fn code(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-approvals", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn dec37_r07_an_owner_or_manager_approves_or_rejects_a_variance_once() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(crate::caller::Api::for_tests(pool.clone())));
        let owner = user(1).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let manager = member(org, 2, "manager").await;
        let cashier = member(org, 3, "cashier").await;
        let (as_manager, as_cashier) = (bound(&manager, org).await, bound(&cashier, org).await);
        let approval = pending(&pool, org, cashier.user_id).await;

        let listed = send(&router, "GET", "/v1/approvals", &as_manager, None, None).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed = json_body(listed).await;
        assert_eq!(listed["approvals"][0]["approval_id"], approval.to_string());
        assert_eq!(listed["approvals"][0]["amount_minor"], 300);
        assert_eq!(
            code(
                send(&router, "GET", "/v1/approvals", &as_cashier, None, None).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );

        let approve = format!("/v1/approvals/{approval}/approve");
        let reason = json!({ "reason": "counted again" });
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &as_manager,
                    None,
                    Some(reason.clone())
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &as_manager,
                    Some(&key(1)),
                    Some(json!({ "reason": " " }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "reason_required"
        );
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &as_cashier,
                    Some(&key(2)),
                    Some(reason.clone())
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        let approved = send(
            &router,
            "POST",
            &approve,
            &as_manager,
            Some(&key(3)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(approved.status(), StatusCode::OK);
        assert_eq!(json_body(approved).await["status"], "approved");
        let replay = send(
            &router,
            "POST",
            &approve,
            &as_manager,
            Some(&key(3)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &as_manager,
                    Some(&key(3)),
                    Some(json!({ "reason": "other" }))
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        let reject = format!("/v1/approvals/{approval}/reject");
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &reject,
                    &as_manager,
                    Some(&key(4)),
                    Some(reason.clone())
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "approval_not_pending"
        );

        let own = pending(&pool, org, manager.user_id).await;
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &format!("/v1/approvals/{own}/approve"),
                    &as_manager,
                    Some(&key(5)),
                    Some(reason.clone())
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "self_approval"
        );
        let rejected = send(
            &router,
            "POST",
            &format!("/v1/approvals/{own}/reject"),
            &bound(&owner, org).await,
            Some(&key(6)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::OK);
        assert_eq!(json_body(rejected).await["status"], "rejected");
    }

    #[tokio::test]
    async fn r08_another_organizations_approval_is_not_found() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(crate::caller::Api::for_tests(pool.clone())));
        let owner = user(10).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let cashier = member(org, 11, "cashier").await;
        let approval = pending(&pool, org, cashier.user_id).await;
        let stranger = user(12).await;
        let other = testing::seed_organization(&options, stranger.user_id, "active").await;
        let as_stranger = bound(&stranger, other).await;

        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &format!("/v1/approvals/{approval}/approve"),
                    &as_stranger,
                    Some(&key(10)),
                    Some(json!({ "reason": "not mine" }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "approval_not_found"
        );
        let listed =
            json_body(send(&router, "GET", "/v1/approvals", &as_stranger, None, None).await).await;
        assert_eq!(listed["approvals"], json!([]));
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    "/v1/approvals/not-a-uuid/approve",
                    &as_stranger,
                    Some(&key(11)),
                    Some(json!({ "reason": "x" }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "approval_not_found"
        );
    }
}
