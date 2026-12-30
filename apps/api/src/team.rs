//! The team endpoints (USR, TEAM; DEC-31; decided by Mwapsam 19 Dec 2026:
//! invite by phone, the invitee accepts), with the member's own access
//! token:
//! - `POST /v1/invitations`: invite a phone with a role.
//! - `GET /v1/invitations`: the organization's pending invitations.
//! - `POST /v1/invitations/{id}/revoke`: withdraw one.
//! - `GET /v1/me/invitations`: invitations to the caller's own verified
//!   phone, in any organization (no organization needs to be selected).
//! - `POST /v1/invitations/{id}/accept`: join the organization.
//! - `GET /v1/members`: the organization's live members, with their home
//!   branch (U6); `?branch_id=` limits it to one branch's members.
//! - `POST /v1/members/{id}/home-branch`: an Owner sets, changes or clears
//!   (`"branch_id": null`) a member's home branch (informational only).
//! - `POST /v1/members/{id}/role`: change a member's role.
//! - `POST /v1/members/{id}/suspend`, `/reinstate`, `/remove`.
//! - `GET /v1/role-change-requests`: pending TEAM-05 requests.
//! - `POST /v1/role-change-requests/{id}/withdraw`: the requester withdraws
//!   one.
//!
//! An Owner or Finance change that waits for another Owner's approval
//! answers 202 (TEAM-05).
//!
//! Phones, tokens and bodies are never logged.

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
use scanpay_organization::{
    db::team::{self, StatusChange},
    domain::team::Role,
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn};
use scanpay_types::PhoneE164;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::Limits,
};

/// A phone and a role; anything larger is refused before parsing.
const BODY_LIMIT: usize = 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/invitations", get(list_invitations).post(invite))
        .route("/v1/invitations/{id}/revoke", post(revoke_invitation))
        .route("/v1/invitations/{id}/accept", post(accept))
        .route("/v1/me/invitations", get(my_invitations))
        .route("/v1/members", get(list_members))
        .route("/v1/members/{id}/role", post(change_role))
        .route("/v1/members/{id}/home-branch", post(set_home_branch))
        .route("/v1/members/{id}/suspend", post(suspend))
        .route("/v1/members/{id}/reinstate", post(reinstate))
        .route("/v1/members/{id}/remove", post(remove))
        .route("/v1/role-change-requests", get(list_role_change_requests))
        .route("/v1/role-change-requests/{id}/withdraw", post(withdraw))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

fn missing_key(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// Every refusal of these endpoints, with its status and message.
fn refusal(headers: &HeaderMap, code: &str) -> Response {
    let (status, message) = match code {
        "organization_not_selected" => (StatusCode::FORBIDDEN, "select an organization first"),
        "membership_inactive" => (StatusCode::FORBIDDEN, "your membership here is not active"),
        "organization_inactive" => (StatusCode::FORBIDDEN, "this organization is not active"),
        "not_permitted" => (StatusCode::FORBIDDEN, "your role can't do that"),
        "step_up_required" => (StatusCode::FORBIDDEN, "confirm it's you, then try again"),
        "request_not_found" => (StatusCode::NOT_FOUND, "no such role-change request here"),
        "role_change_pending" => (
            StatusCode::CONFLICT,
            "a role change for this member or phone already waits for approval",
        ),
        "request_not_pending" => (
            StatusCode::CONFLICT,
            "this role-change request has already ended",
        ),
        "own_membership" => (
            StatusCode::FORBIDDEN,
            "you can't change your own membership",
        ),
        "no_independent_owner" => (
            StatusCode::CONFLICT,
            "with two Owners nobody else could approve ending one; add a third Owner first",
        ),
        "invitation_not_found" => (StatusCode::NOT_FOUND, "no such invitation for you"),
        "member_not_found" => (StatusCode::NOT_FOUND, "no such member here"),
        "branch_not_found" => (StatusCode::NOT_FOUND, "no such branch here"),
        "invitation_pending" => (
            StatusCode::CONFLICT,
            "this phone already has a pending invitation here",
        ),
        "invitation_not_pending" => (StatusCode::CONFLICT, "this invitation has already ended"),
        "invitation_expired" => (StatusCode::CONFLICT, "this invitation has expired"),
        "already_member" => (StatusCode::CONFLICT, "you are already a member here"),
        "role_unchanged" => (StatusCode::CONFLICT, "the member already has this role"),
        "member_not_active" => (StatusCode::CONFLICT, "the member is not active"),
        "member_not_suspended" => (StatusCode::CONFLICT, "the member is not suspended"),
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

/// A command's result as a response, logged by command and outcome only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    result: Result<Completed, CommandError>,
    status: StatusCode,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            let status = if result["status"] == "pending_approval" {
                StatusCode::ACCEPTED
            } else {
                status
            };
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => {
            info!(command_key, refusal = code.as_str());
            refusal(headers, &code)
        }
        Err(CommandError::Refused(code)) => {
            info!(command_key, refusal = code);
            refusal(headers, code)
        }
        Err(CommandError::IdempotencyConflict) => {
            info!(command_key, refusal = "idempotency_conflict");
            refusal(headers, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

/// A read's result as a response.
fn read_response<T: serde::Serialize>(
    headers: &HeaderMap,
    what: &'static str,
    field: &'static str,
    result: Result<Vec<T>, CommandError>,
) -> Response {
    match result {
        Ok(rows) => {
            let mut body = serde_json::Map::new();
            body.insert(field.to_owned(), json!(rows));
            (StatusCode::OK, Json(Value::Object(body))).into_response()
        }
        Err(CommandError::Refused(code)) => refusal(headers, code),
        Err(CommandError::Database(err)) => error::internal(headers, &err, what),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(headers)
        }
    }
}

fn parse_role(headers: &HeaderMap, code: &str) -> Result<Role, Box<Response>> {
    Role::parse(code).map_err(|_| {
        Box::new(refuse(
            headers,
            StatusCode::BAD_REQUEST,
            "invalid_role",
            "the role is one of owner, manager, finance, cashier, viewer",
        ))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteBody {
    phone: String,
    role_code: String,
}

async fn invite(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<InviteBody>, JsonRejection>,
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
    let Ok(phone) = PhoneE164::parse(&body.phone) else {
        return refuse(
            &headers,
            StatusCode::BAD_REQUEST,
            "invalid_phone",
            "the phone is an E.164 number, such as +260971234567",
        );
    };
    let role = match parse_role(&headers, &body.role_code) {
        Ok(role) => role,
        Err(response) => return *response,
    };
    let result =
        team::invite_member(&pool, &signed_in, key, request_id(&headers), &phone, role).await;
    command_response(&headers, "invite_member", result, StatusCode::CREATED)
}

async fn list_invitations(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let result = team::list_invitations(&pool, &signed_in).await;
    read_response(&headers, "list_invitations", "invitations", result)
}

async fn my_invitations(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let result = team::my_invitations(&pool, &signed_in).await;
    read_response(&headers, "my_invitations", "invitations", result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MembersQuery {
    branch_id: Option<Uuid>,
}

async fn list_members(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    query: Result<Query<MembersQuery>, QueryRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Query(query)) = query else {
        return invalid_request(&headers);
    };
    let result = team::list_members(&pool, &signed_in, query.branch_id).await;
    read_response(&headers, "list_members", "members", result)
}

/// The caller, the key and the path id, or the response that refuses them.
async fn keyed(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    not_found: &'static str,
) -> Result<(SignedIn, scanpay_types::IdempotencyKey, Uuid), Box<Response>> {
    let signed_in = signed_in(pool, limits, headers).await?;
    let Some(key) = idempotency_key(headers) else {
        return Err(Box::new(missing_key(headers)));
    };
    let Ok(Path(id)) = id else {
        return Err(Box::new(refusal(headers, not_found)));
    };
    Ok((signed_in, key, id))
}

async fn revoke_invitation(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let (signed_in, key, id) =
        match keyed(&pool, &limits, &headers, id, "invitation_not_found").await {
            Ok(parts) => parts,
            Err(response) => return *response,
        };
    let result = team::revoke_invitation(&pool, &signed_in, key, request_id(&headers), id).await;
    command_response(&headers, "revoke_invitation", result, StatusCode::OK)
}

async fn accept(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let (signed_in, key, id) =
        match keyed(&pool, &limits, &headers, id, "invitation_not_found").await {
            Ok(parts) => parts,
            Err(response) => return *response,
        };
    let result = team::accept_invitation(&pool, &signed_in, key, request_id(&headers), id).await;
    command_response(&headers, "accept_invitation", result, StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleBody {
    role_code: String,
}

async fn change_role(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RoleBody>, JsonRejection>,
) -> Response {
    let (signed_in, key, id) = match keyed(&pool, &limits, &headers, id, "member_not_found").await {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let role = match parse_role(&headers, &body.role_code) {
        Ok(role) => role,
        Err(response) => return *response,
    };
    let result =
        team::change_member_role(&pool, &signed_in, key, request_id(&headers), id, role).await;
    command_response(&headers, "change_member_role", result, StatusCode::OK)
}

/// `branch_id` must be present; `null` clears the home branch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeBranchBody {
    #[serde(deserialize_with = "present")]
    branch_id: Option<Uuid>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    Option::<Uuid>::deserialize(d)
}

async fn set_home_branch(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<HomeBranchBody>, JsonRejection>,
) -> Response {
    let (signed_in, key, id) = match keyed(&pool, &limits, &headers, id, "member_not_found").await {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let result = team::set_home_branch(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        id,
        body.branch_id,
    )
    .await;
    command_response(&headers, "set_home_branch", result, StatusCode::OK)
}

async fn list_role_change_requests(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let result = team::list_role_change_requests(&pool, &signed_in).await;
    read_response(&headers, "list_role_change_requests", "requests", result)
}

async fn withdraw(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let (signed_in, key, id) = match keyed(&pool, &limits, &headers, id, "request_not_found").await
    {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    let result = team::withdraw_role_change(&pool, &signed_in, key, request_id(&headers), id).await;
    command_response(&headers, "withdraw_role_change", result, StatusCode::OK)
}

async fn status_change(
    pool: &PgPool,
    limits: &Limits,
    headers: &HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    change: StatusChange,
) -> Response {
    let (signed_in, key, id) = match keyed(pool, limits, headers, id, "member_not_found").await {
        Ok(parts) => parts,
        Err(response) => return *response,
    };
    let result =
        team::change_member_status(pool, &signed_in, key, request_id(headers), id, change).await;
    command_response(headers, "change_member_status", result, StatusCode::OK)
}

async fn suspend(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    status_change(&pool, &limits, &headers, id, StatusChange::Suspend).await
}

async fn reinstate(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    status_change(&pool, &limits, &headers, id, StatusChange::Reinstate).await
}

async fn remove(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    status_change(&pool, &limits, &headers, id, StatusChange::Remove).await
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
            .get_or_init(|| testing::database("scanpay_api_team_test"))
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

    async fn shop(owner: &SeededUser) -> OrganizationId {
        testing::seed_organization(&options().await, owner.user_id, "active").await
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

    fn phone(n: u32) -> String {
        format!("+2609700{n:05}")
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        key: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-request-id", "req-team")
            .header("content-type", "application/json");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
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

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-team", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn team_01_an_invitation_is_sent_accepted_and_the_member_managed() {
        let router = router().await;
        let owner = user(1).await;
        let org = shop(&owner).await;
        let as_owner = bound(&owner, org).await;
        let invitee = user(2).await;

        let invite = |n, body| {
            let (router, as_owner) = (router.clone(), as_owner.clone());
            async move {
                send(
                    &router,
                    "POST",
                    "/v1/invitations",
                    Some(&as_owner),
                    Some(&key(n)),
                    Some(body),
                )
                .await
            }
        };
        let created = invite(1, json!({ "phone": phone(2), "role_code": "cashier" })).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let invitation = json_body(created).await["invitation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let replay = invite(1, json!({ "phone": phone(2), "role_code": "cashier" })).await;
        assert_eq!(replay.status(), StatusCode::CREATED);
        assert_eq!(
            refusal(
                invite(1, json!({ "phone": phone(3), "role_code": "cashier" })).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        assert_eq!(
            refusal(
                invite(2, json!({ "phone": "0971", "role_code": "cashier" })).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_phone"
        );
        assert_eq!(
            refusal(
                invite(3, json!({ "phone": phone(4), "role_code": "admin" })).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_role"
        );
        assert_eq!(
            refusal(
                invite(4, json!({ "phone": phone(2), "role_code": "viewer" })).await,
                StatusCode::CONFLICT
            )
            .await,
            "invitation_pending"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/invitations",
                    Some(&as_owner),
                    None,
                    Some(json!({ "phone": phone(5), "role_code": "viewer" }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );

        let listed = json_body(
            send(
                &router,
                "GET",
                "/v1/invitations",
                Some(&as_owner),
                None,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(listed["invitations"][0]["phone_e164"], phone(2));

        // The invitee, signed in with no organization selected.
        let mine = send(
            &router,
            "GET",
            "/v1/me/invitations",
            Some(&invitee.bearer),
            None,
            None,
        )
        .await;
        assert_eq!(mine.status(), StatusCode::OK);
        assert_eq!(
            json_body(mine).await["invitations"][0]["invitation_id"],
            invitation
        );
        let accept_uri = format!("/v1/invitations/{invitation}/accept");
        let accepted = send(
            &router,
            "POST",
            &accept_uri,
            Some(&invitee.bearer),
            Some(&key(5)),
            None,
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::CREATED);
        let membership = json_body(accepted).await["membership_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let stranger = user(6).await;
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &accept_uri,
                    Some(&stranger.bearer),
                    Some(&key(6)),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "invitation_not_found"
        );

        let members =
            json_body(send(&router, "GET", "/v1/members", Some(&as_owner), None, None).await).await;
        assert_eq!(members["members"].as_array().unwrap().len(), 2);
        assert_eq!(members["members"][0]["display_name"], "Test User");

        let role_uri = format!("/v1/members/{membership}/role");
        let changed = send(
            &router,
            "POST",
            &role_uri,
            Some(&as_owner),
            Some(&key(7)),
            Some(json!({ "role_code": "viewer" })),
        )
        .await;
        assert_eq!(changed.status(), StatusCode::OK);
        assert_eq!(json_body(changed).await["role_code"], "viewer");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &role_uri,
                    Some(&as_owner),
                    Some(&key(8)),
                    Some(json!({ "role_code": "owner" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "step_up_required",
            "a sole Owner promotes to Owner only with step-up (TEAM-05)"
        );
        for (n, action, status) in [
            (9, "suspend", "suspended"),
            (10, "reinstate", "active"),
            (11, "remove", "revoked"),
        ] {
            let uri = format!("/v1/members/{membership}/{action}");
            let done = send(&router, "POST", &uri, Some(&as_owner), Some(&key(n)), None).await;
            assert_eq!(done.status(), StatusCode::OK, "{action}");
            assert_eq!(json_body(done).await["status"], status);
        }
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/members/{membership}/suspend"),
                    Some(&as_owner),
                    Some(&key(12)),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "member_not_found"
        );
    }

    /// A step-up result for the holder of `bearer`'s command `action` with
    /// key `key(n)`, as `POST /v1/sessions/step-up` records one.
    async fn stepped_up(bearer: &str, action: &str, n: u32) {
        let pool = testing::app_pool(&options().await, 1).await;
        let token: scanpay_tx::AccessToken =
            bearer.strip_prefix("Bearer ").unwrap().parse().unwrap();
        let caller = scanpay_tx::authenticate(&pool, &token)
            .await
            .unwrap()
            .unwrap();
        testing::seed_step_up(&options().await, &caller, action, key(n).parse().unwrap()).await;
    }

    #[tokio::test]
    async fn team_05_ending_an_owner_waits_for_a_third_owner_and_an_owner_may_leave() {
        let router = router().await;
        let a = user(50).await;
        let org = shop(&a).await;
        let b = member(org, 51, "owner").await;
        let (as_a, as_b) = (bound(&a, org).await, bound(&b, org).await);
        let members =
            json_body(send(&router, "GET", "/v1/members", Some(&as_a), None, None).await).await;
        let membership_of = |user: &SeededUser| {
            members["members"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["user_id"] == user.user_id.to_string())
                .unwrap()["membership_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let (a_m, b_m) = (membership_of(&a), membership_of(&b));
        let end = |bearer: String, member: String, what: &'static str, n| {
            let router = router.clone();
            async move {
                send(
                    &router,
                    "POST",
                    &format!("/v1/members/{member}/{what}"),
                    Some(&bearer),
                    Some(&key(n)),
                    None,
                )
                .await
            }
        };

        // Two Owners: nobody could approve ending the other, so it is refused.
        assert_eq!(
            refusal(
                end(as_a.clone(), b_m.clone(), "suspend", 60).await,
                StatusCode::CONFLICT
            )
            .await,
            "no_independent_owner"
        );
        assert_eq!(
            refusal(
                end(as_a.clone(), b_m.clone(), "remove", 61).await,
                StatusCode::CONFLICT
            )
            .await,
            "no_independent_owner"
        );

        // With a third Owner, it waits for approval.
        let c = member(org, 52, "owner").await;
        let c_m = {
            let members =
                json_body(send(&router, "GET", "/v1/members", Some(&as_a), None, None).await).await;
            members["members"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["user_id"] == c.user_id.to_string())
                .unwrap()["membership_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            refusal(
                end(as_a.clone(), c_m.clone(), "suspend", 62).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "step_up_required"
        );
        stepped_up(&as_a, "change_member_status", 63).await;
        let pending = end(as_a.clone(), c_m.clone(), "suspend", 63).await;
        assert_eq!(pending.status(), StatusCode::ACCEPTED);
        let pending = json_body(pending).await;
        assert_eq!(pending["status"], "pending_approval");
        assert_eq!(pending["membership_id"], c_m);
        assert_eq!(
            end(as_a.clone(), c_m.clone(), "suspend", 63).await.status(),
            StatusCode::ACCEPTED,
            "a replay"
        );
        let listed = json_body(
            send(
                &router,
                "GET",
                "/v1/role-change-requests",
                Some(&as_b),
                None,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(listed["requests"][0]["kind"], "suspend");
        assert_eq!(listed["requests"][0]["to_role_code"], "owner");

        // An Owner may leave, with step-up, while another remains.
        assert_eq!(
            refusal(
                end(as_a.clone(), a_m.clone(), "suspend", 64).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "own_membership"
        );
        stepped_up(&as_a, "change_member_status", 65).await;
        let left = end(as_a.clone(), a_m.clone(), "remove", 65).await;
        assert_eq!(left.status(), StatusCode::OK);
        assert_eq!(json_body(left).await["status"], "revoked");
    }

    #[tokio::test]
    async fn team_05_with_two_owners_a_promotion_waits_for_another_owner_and_can_be_withdrawn() {
        let router = router().await;
        let a = user(30).await;
        let org = shop(&a).await;
        let b = member(org, 31, "owner").await;
        let manager = member(org, 32, "manager").await;
        let (as_a, as_b) = (bound(&a, org).await, bound(&b, org).await);
        let as_manager = bound(&manager, org).await;
        let members =
            json_body(send(&router, "GET", "/v1/members", Some(&as_a), None, None).await).await;
        let manager_m = members["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["user_id"] == manager.user_id.to_string())
            .unwrap()["membership_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let role_uri = format!("/v1/members/{manager_m}/role");
        let promote = |n| {
            let (router, as_a, role_uri) = (router.clone(), as_a.clone(), role_uri.clone());
            async move {
                send(
                    &router,
                    "POST",
                    &role_uri,
                    Some(&as_a),
                    Some(&key(n)),
                    Some(json!({ "role_code": "finance" })),
                )
                .await
            }
        };
        assert_eq!(
            refusal(promote(40).await, StatusCode::FORBIDDEN).await,
            "step_up_required"
        );
        stepped_up(&as_a, "change_member_role", 41).await;
        let pending = promote(41).await;
        assert_eq!(pending.status(), StatusCode::ACCEPTED);
        let pending = json_body(pending).await;
        assert_eq!(pending["status"], "pending_approval");
        let request_id = pending["request_id"].as_str().unwrap().to_owned();
        assert_eq!(promote(41).await.status(), StatusCode::ACCEPTED, "a replay");
        stepped_up(&as_a, "change_member_role", 42).await;
        assert_eq!(
            refusal(promote(42).await, StatusCode::CONFLICT).await,
            "role_change_pending"
        );

        let listed = send(
            &router,
            "GET",
            "/v1/role-change-requests",
            Some(&as_b),
            None,
            None,
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed = json_body(listed).await;
        assert_eq!(listed["requests"][0]["request_id"], request_id);
        assert_eq!(listed["requests"][0]["to_role_code"], "finance");
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    "/v1/role-change-requests",
                    Some(&as_manager),
                    None,
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );

        let withdraw_uri = format!("/v1/role-change-requests/{request_id}/withdraw");
        let withdraw = |bearer: String, n| {
            let (router, uri) = (router.clone(), withdraw_uri.clone());
            async move { send(&router, "POST", &uri, Some(&bearer), Some(&key(n)), None).await }
        };
        assert_eq!(
            refusal(withdraw(as_b.clone(), 43).await, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let withdrawn = withdraw(as_a.clone(), 44).await;
        assert_eq!(withdrawn.status(), StatusCode::OK);
        assert_eq!(json_body(withdrawn).await["status"], "withdrawn");
        assert_eq!(
            refusal(withdraw(as_a.clone(), 45).await, StatusCode::CONFLICT).await,
            "request_not_pending"
        );

        let elsewhere = user(33).await;
        let as_elsewhere = bound(&elsewhere, shop(&elsewhere).await).await;
        assert_eq!(
            refusal(
                withdraw(as_elsewhere.clone(), 46).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "request_not_found",
            "R8: another organization's request"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/role-change-requests/not-a-uuid/withdraw",
                    Some(&as_a),
                    Some(&key(47)),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "request_not_found"
        );
    }

    #[tokio::test]
    async fn r08_dec31_team_endpoints_keep_to_the_role_and_the_organization() {
        let router = router().await;
        let owner = user(20).await;
        let org = shop(&owner).await;
        let cashier = member(org, 21, "cashier").await;
        let as_cashier = bound(&cashier, org).await;
        let other_owner = user(22).await;
        let other = shop(&other_owner).await;
        let as_other = bound(&other_owner, other).await;

        for (method, uri) in [("GET", "/v1/members"), ("GET", "/v1/invitations")] {
            assert_eq!(
                refusal(
                    send(&router, method, uri, Some(&as_cashier), None, None).await,
                    StatusCode::FORBIDDEN
                )
                .await,
                "not_permitted",
                "{uri}"
            );
            assert_eq!(
                refusal(
                    send(&router, method, uri, None, None, None).await,
                    StatusCode::UNAUTHORIZED
                )
                .await,
                "unauthenticated"
            );
        }
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/invitations",
                    Some(&as_cashier),
                    Some(&key(20)),
                    Some(json!({ "phone": phone(23), "role_code": "viewer" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    "/v1/invitations",
                    Some(&owner.bearer),
                    Some(&key(21)),
                    Some(json!({ "phone": phone(23), "role_code": "viewer" }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "organization_not_selected"
        );

        let members = json_body(
            send(
                &router,
                "GET",
                "/v1/members",
                Some(&bound(&owner, org).await),
                None,
                None,
            )
            .await,
        )
        .await;
        let cashier_membership = members["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["user_id"] == cashier.user_id.to_string())
            .unwrap()["membership_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/members/{cashier_membership}/remove"),
                    Some(&as_other),
                    Some(&key(22)),
                    None
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "member_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/members/{cashier_membership}/suspend"),
                    Some(&as_cashier),
                    Some(&key(23)),
                    None
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
    }

    #[tokio::test]
    async fn u6_a_members_home_branch_is_set_listed_filtered_and_cleared() {
        let router = router().await;
        let owner = user(60).await;
        let org = shop(&owner).await;
        let cashier = member(org, 61, "cashier").await;
        let manager = member(org, 62, "manager").await;
        let as_owner = bound(&owner, org).await;
        let as_manager = bound(&manager, org).await;
        let members =
            json_body(send(&router, "GET", "/v1/members", Some(&as_owner), None, None).await).await;
        assert!(
            members["members"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["home_branch_id"].is_null()),
            "nobody has a home branch yet"
        );
        let cashier_m: String =
            sqlx::query_scalar("SELECT id::text FROM organization.memberships WHERE user_id = $1")
                .bind(cashier.user_id)
                .fetch_one(&mut superuser().await)
                .await
                .unwrap();
        let second = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO shared.branches \
             (id, organization_id, code, name, status, is_default, created_by_user_id, \
              created_at, version) \
             VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
        )
        .bind(second)
        .bind(org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
        let uri = format!("/v1/members/{cashier_m}/home-branch");
        let set = |n: u32, body: Value| {
            let (router, as_owner, uri) = (router.clone(), as_owner.clone(), uri.clone());
            async move {
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_owner),
                    Some(&key(n)),
                    Some(body),
                )
                .await
            }
        };

        let done = set(1, json!({ "branch_id": second })).await;
        assert_eq!(done.status(), StatusCode::OK);
        let body = json_body(done).await;
        assert_eq!(body["membership_id"], cashier_m);
        assert_eq!(body["home_branch_id"], second.to_string());
        let replay = set(1, json!({ "branch_id": second })).await;
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(
            refusal(
                set(1, json!({ "branch_id": null })).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );

        let listed =
            json_body(send(&router, "GET", "/v1/members", Some(&as_owner), None, None).await).await;
        let homes: Vec<(String, Option<String>)> = listed["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["membership_id"].as_str().unwrap().to_owned(),
                    m["home_branch_id"].as_str().map(str::to_owned),
                )
            })
            .collect();
        assert!(homes.contains(&(cashier_m.clone(), Some(second.to_string()))));
        let filtered = json_body(
            send(
                &router,
                "GET",
                &format!("/v1/members?branch_id={second}"),
                Some(&as_owner),
                None,
                None,
            )
            .await,
        )
        .await;
        assert_eq!(filtered["members"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["members"][0]["membership_id"], cashier_m);
        assert_eq!(
            refusal(
                send(
                    &router,
                    "GET",
                    "/v1/members?branch_id=main",
                    Some(&as_owner),
                    None,
                    None
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );

        let cleared = set(2, json!({ "branch_id": null })).await;
        assert_eq!(cleared.status(), StatusCode::OK);
        assert!(json_body(cleared).await["home_branch_id"].is_null());

        // Refusals: each has its code.
        assert_eq!(
            refusal(
                set(3, json!({ "branch_id": Uuid::now_v7() })).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
        assert_eq!(
            refusal(set(4, json!({})).await, StatusCode::BAD_REQUEST).await,
            "invalid_request",
            "an absent branch_id is not a request to clear it"
        );
        assert_eq!(
            refusal(
                set(5, json!({ "branch_id": null, "extra": 1 })).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_owner),
                    None,
                    Some(json!({ "branch_id": null }))
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/members/{}/home-branch", Uuid::now_v7()),
                    Some(&as_owner),
                    Some(&key(6)),
                    Some(json!({ "branch_id": null }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "member_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_manager),
                    Some(&key(7)),
                    Some(json!({ "branch_id": null }))
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted",
            "only an Owner sets a home branch"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    None,
                    Some(&key(8)),
                    Some(json!({ "branch_id": null }))
                )
                .await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );

        // Another organization's Owner finds no such member.
        let other_owner = user(63).await;
        let other = shop(&other_owner).await;
        let as_other = bound(&other_owner, other).await;
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &uri,
                    Some(&as_other),
                    Some(&key(9)),
                    Some(json!({ "branch_id": null }))
                )
                .await,
                StatusCode::NOT_FOUND
            )
            .await,
            "member_not_found"
        );
    }
}
