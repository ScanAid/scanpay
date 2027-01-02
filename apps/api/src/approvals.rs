//! The approval endpoints (Workflow Draft 0.3; DEC-37's safe default, every
//! cash-up variance is approved; decided by Mwapsam 19 Dec 2026), with the
//! member's own access token and permission `cash.approve`:
//! - `GET /v1/approvals`: the organization's pending requests.
//! - `POST /v1/approvals/{id}/approve`, `/reject`: decide one, with a reason,
//!   never on one's own count (R7). An approval moves no money (R4); retail
//!   closes the till session when it consumes the decision.
//! - `GET /v1/approvals/self-approved`: the cash a business's only active
//!   member approved alone.
//!
//! At a till (slice 2; ADR-018): with the till's cashier token, `GET` takes
//! `subject_id` (a till session, a cash refund, a bill's refund) and finds
//! its pending request; `POST /v1/approvals/{id}/view` with `approver` shows that manager
//! the amount first (1 Jan 2027: a cashier's list leaves a cash difference
//! out); a decision carries `approver: {user_id, pin}`, the manager's PIN
//! checked and counted on that till, and runs as that manager, once.
//!
//! Tokens, PINs, reasons and bodies are never logged.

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
use scanpay_shared::domain::pin::PinPepper;
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_workflow::{
    db::{self, Verdict},
    domain::Reason,
};
use serde::Deserialize;
use serde_json::json;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, Reader, reader, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    pin::{ApproverBody, approver_at_till},
};

/// A reason of at most 500 characters; anything larger is refused before
/// parsing.
const BODY_LIMIT: usize = 4096;
/// Rows a page (Proposed, as the sales list).
const PAGE_DEFAULT: u16 = 50;
const PAGE_MAX: u16 = 200;

#[derive(Clone)]
struct Approvals {
    api: Api,
    pepper: PinPepper,
}

pub fn routes(api: Api, pepper: PinPepper) -> Router {
    Router::new()
        .route("/v1/approvals", get(list))
        .route("/v1/approvals/self-approved", get(self_approved))
        .route("/v1/approvals/{id}/view", post(view))
        .route("/v1/approvals/{id}/approve", post(approve))
        .route("/v1/approvals/{id}/reject", post(reject))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Approvals { api, pepper })
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "session_not_active" | "device_revoked" => (
            StatusCode::UNAUTHORIZED,
            "this till's session has ended; sign in again",
        ),
        "pin_invalid" => (StatusCode::UNAUTHORIZED, "that PIN isn't right"),
        "pin_locked" => (
            StatusCode::FORBIDDEN,
            "this PIN is locked; sign in on your own phone and set it again, or ask a manager",
        ),
        "pin_not_set" => (
            StatusCode::FORBIDDEN,
            "no PIN yet; set one on your own phone first",
        ),
        "pin_rate_limited" => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong PINs at this till; try again later",
        ),
        "self_approval" => (
            StatusCode::FORBIDDEN,
            "you can't approve or reject your own refund or your own count; another Owner or Manager must decide it",
        ),
        "approval_not_found" => (StatusCode::NOT_FOUND, "no such approval request here"),
        "approval_not_pending" => (StatusCode::CONFLICT, "this request is already decided"),
        "approval_expired" => (
            StatusCode::CONFLICT,
            "this request was open for seven days and has ended; ask for the change again",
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    subject_id: Option<Uuid>,
}

async fn list(
    State(Approvals {
        api: Api { pool, limits },
        ..
    }): State<Approvals>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Query(ListQuery { subject_id })) = query else {
        return invalid_request(&headers);
    };
    let listed = match (caller, subject_id) {
        (Reader::Member(signed_in), _) => db::list_approvals(&pool, &signed_in).await.map(|all| {
            all.into_iter()
                .filter(|a| subject_id.is_none_or(|s| a.subject_id == s))
                .collect()
        }),
        (Reader::Terminal(cashier), Some(subject_id)) => {
            db::list_approvals_at_till(&pool, &cashier, subject_id).await
        }
        (Reader::Terminal(_), None) => return invalid_request(&headers),
    };
    match listed {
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
struct PageQuery {
    cursor: Option<Uuid>,
    limit: Option<u16>,
}

async fn self_approved(
    State(Approvals {
        api: Api { pool, limits },
        ..
    }): State<Approvals>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Query(PageQuery { cursor, limit })) = query else {
        return invalid_request(&headers);
    };
    let limit = limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return invalid_request(&headers);
    }
    match db::list_self_approved(&pool, &signed_in, cursor, limit).await {
        Ok((rows, next_cursor)) => {
            Json(json!({ "self_approved": rows, "next_cursor": next_cursor })).into_response()
        }
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_self_approved"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewBody {
    approver: ApproverBody,
}

/// At a till: the request with its amount, for the manager whose PIN this is.
/// It changes nothing but the count of PINs tried, so it takes no key.
async fn view(
    State(Approvals {
        api: Api { pool, limits },
        pepper,
    }): State<Approvals>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<ViewBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "view_approval";
    let caller = match reader(&pool, &limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, "approval_not_found");
    };
    // With a member's own token, the list shows the amount.
    let (Reader::Terminal(cashier), Ok(Json(ViewBody { approver }))) = (caller, body) else {
        return invalid_request(&headers);
    };
    let at_till = match approver_at_till(
        &pool, &pepper, &cashier, &approver, &headers, COMMAND, refusal,
    )
    .await
    {
        Ok(at_till) => at_till,
        Err(response) => return *response,
    };
    match db::view_approval_at_till(&pool, &at_till, id).await {
        Ok(approval) => (StatusCode::OK, Json(approval)).into_response(),
        Err(CommandError::Refused(code)) => {
            info!(command_key = COMMAND, refusal = code);
            refusal(&headers, code)
        }
        Err(CommandError::Database(err)) => error::internal(&headers, &err, COMMAND),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    reason: String,
    /// At a till only: the member deciding, and their PIN.
    approver: Option<ApproverBody>,
}

async fn approve(
    State(state): State<Approvals>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
) -> Response {
    decide(&state, &headers, id, body, Verdict::Approve).await
}

async fn reject(
    State(state): State<Approvals>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
) -> Response {
    decide(&state, &headers, id, body, Verdict::Reject).await
}

async fn decide(
    Approvals {
        api: Api { pool, limits },
        pepper,
    }: &Approvals,
    headers: &HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DecisionBody>, JsonRejection>,
    verdict: Verdict,
) -> Response {
    const COMMAND: &str = "decide_approval";
    let caller = match reader(pool, limits, headers).await {
        Ok(caller) => caller,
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
    let result = match (caller, body.approver) {
        (Reader::Member(signed_in), None) => {
            db::decide_approval(
                pool,
                &signed_in,
                key,
                request_id(headers),
                id,
                verdict,
                &reason,
            )
            .await
        }
        (Reader::Terminal(cashier), Some(approver)) => {
            let at_till = match approver_at_till(
                pool, pepper, &cashier, &approver, headers, COMMAND, refusal,
            )
            .await
            {
                Ok(at_till) => at_till,
                Err(response) => return *response,
            };
            db::decide_approval_at_till(
                pool,
                &at_till,
                key,
                request_id(headers),
                id,
                verdict,
                &reason,
            )
            .await
        }
        _ => return invalid_request(headers),
    };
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

    fn pepper() -> PinPepper {
        PinPepper::new(&[8; 32]).unwrap()
    }

    /// Sets `user`'s PIN from their fresh seeded session.
    async fn with_pin(pool: &PgPool, user: &SeededUser, n: u32, value: &str) {
        let signed_in = scanpay_tx::authenticate(pool, &user.token)
            .await
            .unwrap()
            .unwrap();
        let completed = scanpay_shared::db::pin::set_pin(
            pool,
            &signed_in,
            key(n).parse().unwrap(),
            "req-pin",
            &value.parse().unwrap(),
            &pepper(),
            &scanpay_shared::domain::auth::AuthKey::new(&[7; 32]).unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(completed.outcome, Outcome::Succeeded(_)));
    }

    /// A till of `org` with `cashier` signed in: the cashier token's header
    /// value.
    async fn till_with(org: OrganizationId, cashier: &SeededUser, seed: u8) -> String {
        let options = options().await;
        let till = testing::seed_till(&options, org).await;
        let device = testing::seed_device(&options, org, till, &[seed; 8]).await;
        testing::seed_cashier_session(&options, cashier, org, device)
            .await
            .bearer
    }

    /// A pending till-variance request counted by `counter`, as workflow
    /// opens it when retail holds a variance.
    async fn pending(pool: &PgPool, org: OrganizationId, counter: Uuid) -> Uuid {
        pending_for(pool, org, counter, Uuid::now_v7()).await
    }

    /// The same, for the till session `session`.
    async fn pending_for(pool: &PgPool, org: OrganizationId, counter: Uuid, session: Uuid) -> Uuid {
        let count = Uuid::now_v7();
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

    /// Task 32 (2 Jan 2027): a role-change request stays open for seven days.
    #[tokio::test]
    async fn team_05_a_role_change_older_than_seven_days_is_refused_approval_expired() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
        let owner = user(90).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let second = member(org, 91, "owner").await;
        let manager = member(org, 92, "manager").await;
        let as_second = bound(&second, org).await;
        let approval = Uuid::now_v7();
        let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workflow.approval_requests \
             (id, organization_id, kind, subject_id, subject_ref, subject_user_id, \
              ends_membership, requested_by_user_id, status, created_at, version) \
             VALUES ($1, $2, 'member_role_change', $1, $1, $3, false, $4, 'pending', \
                     clock_timestamp() - interval '7 days', 1)",
        )
        .bind(approval)
        .bind(org.as_uuid())
        .bind(manager.user_id)
        .bind(owner.user_id)
        .execute(&mut conn)
        .await
        .unwrap();

        let listed = send(&router, "GET", "/v1/approvals", &as_second, None, None).await;
        assert_eq!(json_body(listed).await["approvals"], json!([]));
        for (n, verdict) in [(900, "approve"), (901, "reject")] {
            assert_eq!(
                code(
                    send(
                        &router,
                        "POST",
                        &format!("/v1/approvals/{approval}/{verdict}"),
                        &as_second,
                        Some(&key(n)),
                        Some(json!({ "reason": "agreed" })),
                    )
                    .await,
                    StatusCode::CONFLICT
                )
                .await,
                "approval_expired"
            );
        }
    }

    #[tokio::test]
    async fn dec37_r07_an_owner_or_manager_approves_or_rejects_a_variance_once() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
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
    async fn apr05_cash_the_only_member_approved_alone_is_listed() {
        let pool = testing::app_pool(&options().await, 2).await;
        let router = crate::app(routes(Api::for_tests(pool.clone()), pepper()));
        let owner = user(80).await;
        let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
        let bearer = bound(&owner, org).await;
        let id = pending(&pool, org, owner.user_id).await;
        let approve = format!("/v1/approvals/{id}/approve");
        let why = json!({ "reason": "counted twice" });
        let done = send(
            &router,
            "POST",
            &approve,
            &bearer,
            Some(&key(80)),
            Some(why),
        )
        .await;
        assert_eq!(done.status(), StatusCode::OK);

        let uri = "/v1/approvals/self-approved";
        let listed = send(&router, "GET", uri, &bearer, None, None).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed = json_body(listed).await;
        let rows = listed["self_approved"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["approval_id"], json!(id));
        assert_eq!(rows[0]["kind"], "till_variance");
        assert_eq!(rows[0]["amount_minor"], 300);
        assert_eq!(rows[0]["approved_by_user_id"], json!(owner.user_id));
        assert_eq!(rows[0]["reason"], "counted twice");
        assert_eq!(listed["next_cursor"], Value::Null);

        for bad in ["?limit=0", "?limit=201", "?cursor=x", "?who=me"] {
            let answer = send(&router, "GET", &format!("{uri}{bad}"), &bearer, None, None).await;
            let refused = code(answer, StatusCode::BAD_REQUEST).await;
            assert_eq!(refused, "invalid_request", "{bad}");
        }
        let cashier = bound(&member(org, 81, "cashier").await, org).await;
        let denied = send(&router, "GET", uri, &cashier, None, None).await;
        assert_eq!(code(denied, StatusCode::FORBIDDEN).await, "not_permitted");
        let nobody = send(&router, "GET", uri, "Bearer nobody", None, None).await;
        assert_eq!(
            code(nobody, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let other = user(82).await;
        let theirs = testing::seed_organization(&options().await, other.user_id, "active").await;
        let other = bound(&other, theirs).await;
        let listed = send(&router, "GET", uri, &other, None, None).await;
        assert_eq!(json_body(listed).await["self_approved"], json!([]));
    }

    #[tokio::test]
    async fn r08_another_organizations_approval_is_not_found() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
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

    #[tokio::test]
    async fn slice_2_a_managers_pin_at_the_till_finds_and_approves_the_variance() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
        let owner = user(20).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let manager = member(org, 21, "manager").await;
        with_pin(&pool, &manager, 21, "2580").await;
        let cashier = member(org, 22, "cashier").await;
        let without_pin = member(org, 23, "cashier").await;
        let at_till = till_with(org, &cashier, 20).await;
        let session = Uuid::now_v7();
        let approval = pending_for(&pool, org, cashier.user_id, session).await;

        let found = send(
            &router,
            "GET",
            &format!("/v1/approvals?subject_id={session}"),
            &at_till,
            None,
            None,
        )
        .await;
        assert_eq!(found.status(), StatusCode::OK);
        let found = json_body(found).await;
        assert_eq!(found["approvals"][0]["approval_id"], approval.to_string());
        assert_eq!(
            code(
                send(&router, "GET", "/v1/approvals", &at_till, None, None).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request",
            "a till names the subject it's looking for"
        );

        // The cashier's list leaves the amount out; the manager's PIN shows it
        // before they decide (review of pull request 34).
        assert_eq!(found["approvals"][0]["amount_minor"], Value::Null);
        let view = format!("/v1/approvals/{approval}/view");
        let viewer =
            |user: Uuid, pin: &str| Some(json!({ "approver": { "user_id": user, "pin": pin } }));
        let seen = send(
            &router,
            "POST",
            &view,
            &at_till,
            None,
            viewer(manager.user_id, "2580"),
        )
        .await;
        assert_eq!(seen.status(), StatusCode::OK);
        let seen = json_body(seen).await;
        assert_eq!(seen["approval_id"], approval.to_string());
        assert_eq!(seen["amount_minor"], 300);
        with_pin(&pool, &cashier, 24, "1470").await;
        let as_manager = bound(&manager, org).await;
        for (bearer, body, status, expected) in [
            (&at_till, None, StatusCode::BAD_REQUEST, "invalid_request"),
            (
                &at_till,
                viewer(manager.user_id, "25"),
                StatusCode::BAD_REQUEST,
                "invalid_pin",
            ),
            (
                &at_till,
                viewer(manager.user_id, "1357"),
                StatusCode::UNAUTHORIZED,
                "pin_invalid",
            ),
            (
                &at_till,
                viewer(cashier.user_id, "1470"),
                StatusCode::FORBIDDEN,
                "not_permitted",
            ),
            // A member's own token never carries a PIN: it lists the amount.
            (
                &as_manager,
                viewer(manager.user_id, "2580"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let answer = send(&router, "POST", &view, bearer, None, body).await;
            assert_eq!(code(answer, status).await, expected);
        }

        let approve = format!("/v1/approvals/{approval}/approve");
        let by = |pin: &str| json!({ "reason": "counted again", "approver": { "user_id": manager.user_id, "pin": pin } });
        for (body, status, expected) in [
            (
                json!({ "reason": "counted again" }),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (by("25"), StatusCode::BAD_REQUEST, "invalid_pin"),
            (by("1357"), StatusCode::UNAUTHORIZED, "pin_invalid"),
            (
                json!({ "reason": "counted again", "approver": { "user_id": without_pin.user_id, "pin": "2580" } }),
                StatusCode::FORBIDDEN,
                "pin_not_set",
            ),
        ] {
            assert_eq!(
                code(
                    send(
                        &router,
                        "POST",
                        &approve,
                        &at_till,
                        Some(&key(20)),
                        Some(body)
                    )
                    .await,
                    status
                )
                .await,
                expected
            );
        }

        let approved = send(
            &router,
            "POST",
            &approve,
            &at_till,
            Some(&key(21)),
            Some(by("2580")),
        )
        .await;
        assert_eq!(approved.status(), StatusCode::OK);
        assert_eq!(json_body(approved).await["status"], "approved");
        let again = send(
            &router,
            "POST",
            &approve,
            &at_till,
            Some(&key(21)),
            Some(by("2580")),
        )
        .await;
        assert_eq!(again.status(), StatusCode::OK, "a retry replays");
        let other = json!({ "reason": "something else", "approver": { "user_id": manager.user_id, "pin": "2580" } });
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &at_till,
                    Some(&key(21)),
                    Some(other)
                )
                .await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        // A member's own token never carries someone's PIN.
        let as_manager = bound(&manager, org).await;
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &approve,
                    &as_manager,
                    Some(&key(22)),
                    Some(by("2580"))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
    }

    /// The manager sees, then approves, a Restaurant bill's refund with their
    /// PIN, each answer checked against the published contract.
    #[tokio::test]
    async fn v5_a_managers_pin_at_the_till_shows_and_approves_a_bill_refund() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
        let owner = user(60).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let manager = member(org, 61, "manager").await;
        with_pin(&pool, &manager, 61, "2580").await;
        let cashier = member(org, 62, "cashier").await;
        let at_till = till_with(org, &cashier, 60).await;
        let refund = Uuid::now_v7();
        let event = OutboxEvent {
            event_id: Uuid::now_v7(),
            event_type: "bill_refund.requested".to_owned(),
            event_version: 1,
            producer: "retail".to_owned(),
            organization_id: Some(org),
            aggregate_type: "restaurant_bill_refund".to_owned(),
            aggregate_id: refund,
            aggregate_version: 1,
            correlation_id: "req-refund".to_owned(),
            payload: json!({
                "refund_id": refund,
                "bill_id": Uuid::now_v7(),
                "currency": "ZMW",
                "amount_minor": 2_500,
                "requested_by_user_id": cashier.user_id,
            }),
            attempts: 0,
        };
        scanpay_workflow::consumers::bill_refund_requested(&pool, &event)
            .await
            .unwrap();

        let list = format!("/v1/approvals?subject_id={refund}");
        let found = send(&router, "GET", &list, &at_till, None, None).await;
        assert_eq!(found.status(), StatusCode::OK);
        let found = json_body(found).await;
        assert_eq!(found["approvals"][0]["kind"], "bill_refund");
        let approval = found["approvals"][0]["approval_id"].as_str().unwrap();
        let approver = json!({ "user_id": manager.user_id, "pin": "2580" });
        let view = format!("/v1/approvals/{approval}/view");
        let pin = json!({ "approver": approver });
        let seen = send(&router, "POST", &view, &at_till, None, Some(pin)).await;
        assert_eq!(seen.status(), StatusCode::OK);
        let seen = json_body(seen).await;
        assert_eq!(seen["kind"], "bill_refund");
        assert_eq!(seen["amount_minor"], 2_500);
        let approve = format!("/v1/approvals/{approval}/approve");
        let yes = json!({ "reason": "cold food", "approver": approver });
        let decided = send(
            &router,
            "POST",
            &approve,
            &at_till,
            Some(&key(60)),
            Some(yes),
        )
        .await;
        assert_eq!(decided.status(), StatusCode::OK);
        assert_eq!(json_body(decided).await["status"], "approved");
    }

    #[tokio::test]
    async fn slice_2_another_organizations_approval_is_not_found_at_a_till() {
        let options = options().await;
        let pool = testing::app_pool(&options, 2).await;
        let router = crate::app(routes(
            crate::caller::Api::for_tests(pool.clone()),
            pepper(),
        ));
        let owner = user(30).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let cashier = member(org, 31, "cashier").await;
        let session = Uuid::now_v7();
        let approval = pending_for(&pool, org, cashier.user_id, session).await;

        let stranger = user(32).await;
        let other = testing::seed_organization(&options, stranger.user_id, "active").await;
        let manager = member(other, 33, "manager").await;
        with_pin(&pool, &manager, 33, "2580").await;
        let their_cashier = member(other, 34, "cashier").await;
        let their_till = till_with(other, &their_cashier, 30).await;

        let found = json_body(
            send(
                &router,
                "GET",
                &format!("/v1/approvals?subject_id={session}"),
                &their_till,
                None,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(found["approvals"], json!([]));
        let pin = json!({ "approver": { "user_id": manager.user_id, "pin": "2580" } });
        let view = format!("/v1/approvals/{approval}/view");
        let seen = send(&router, "POST", &view, &their_till, None, Some(pin)).await;
        assert_eq!(
            code(seen, StatusCode::NOT_FOUND).await,
            "approval_not_found"
        );
        assert_eq!(
            code(
                send(
                    &router,
                    "POST",
                    &format!("/v1/approvals/{approval}/approve"),
                    &their_till,
                    Some(&key(30)),
                    Some(json!({ "reason": "not ours", "approver": { "user_id": manager.user_id, "pin": "2580" } }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "approval_not_found"
        );
    }
}
