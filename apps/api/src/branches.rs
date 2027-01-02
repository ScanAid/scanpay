//! `POST /v1/branches`, `GET /v1/branches`, `GET` and `PATCH /v1/branches/{id}` and
//! `POST /v1/branches/{id}/close`, `POST /v1/branches/{id}/connect-ref` (slice 2b): an organization's branches (04 §8.0.2; U6, decided 23 Dec 2026).
//!
//! Creating, renaming and closing need `branch.manage` (Owner only); any active member
//! may list. Roles stay organization-wide: a branch attributes and filters, it
//! never limits what a member may do. The organization comes from the session
//! (R-01). Names, phones and addresses are never logged.

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use scanpay_shared::{
    db::branch,
    domain::branch::{BranchAddress, BranchChange, BranchName, ContactChange, NewBranch},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use scanpay_types::PhoneE164;
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A name, a phone and an address; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/branches", get(list).post(create))
        .route("/v1/branches/{id}", get(detail).patch(update))
        .route("/v1/branches/{id}/close", post(close))
        .route("/v1/branches/{id}/connect-ref", post(change_connect_ref))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    code: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    #[serde(default, deserialize_with = "given")]
    name: Option<String>,
    /// Left out, it stays; `null` removes it. The address too.
    #[serde(default, deserialize_with = "given")]
    phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    address: Option<Option<String>>,
}

/// Wraps a field that was sent, `null` included, in `Some`, so that leaving
/// it out (the default, `None`) means something else.
pub(crate) fn given<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// The contact details of a request, or the refusal code and message of the
/// first bad one (slice 2d).
pub(crate) fn contact_change(
    phone: Option<Option<&str>>,
    address: Option<Option<&str>>,
) -> Result<ContactChange, (&'static str, String)> {
    let phone = phone
        .map(|phone| phone.map(PhoneE164::parse).transpose())
        .transpose()
        .map_err(|_| {
            (
                "invalid_phone",
                "the branch's phone is an E.164 number, such as +260211234567".to_owned(),
            )
        })?;
    let address = address
        .map(|address| address.map(BranchAddress::parse).transpose())
        .transpose()
        .map_err(|err| (err.code(), err.to_string()))?;
    Ok(ContactChange { phone, address })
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
                aggregate_id = result["branch_id"].as_str().unwrap_or_default(),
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
                "branch_code_taken" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "branch_code_taken",
                    "another branch here already uses this code",
                ),
                "branch_not_found" => refuse(
                    headers,
                    StatusCode::NOT_FOUND,
                    "branch_not_found",
                    "no such branch here",
                ),
                "branch_closed" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "branch_closed",
                    "this branch is closed and can't change",
                ),
                "branch_is_default" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "branch_is_default",
                    "the default branch can't be closed",
                ),
                "branch_has_tills" => refuse(
                    headers,
                    StatusCode::CONFLICT,
                    "branch_has_tills",
                    "move or retire this branch's tills before closing it",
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
    let request = match NewBranch::parse(&body.code, &body.name) {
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
    let result =
        branch::create_branch(&pool, &signed_in, key, request_id(&headers), &request).await;
    respond(
        &headers,
        "create_branch",
        &organization_of(&signed_in),
        StatusCode::CREATED,
        result,
    )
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
    let (Ok(Path(branch_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let name = match body.name.as_deref().map(BranchName::parse).transpose() {
        Ok(name) => name,
        Err(err) => {
            return refuse(
                &headers,
                StatusCode::BAD_REQUEST,
                err.code(),
                &err.to_string(),
            );
        }
    };
    let contact = match contact_change(
        body.phone.as_ref().map(Option::as_deref),
        body.address.as_ref().map(Option::as_deref),
    ) {
        Ok(contact) => contact,
        Err((code, message)) => {
            return refuse(&headers, StatusCode::BAD_REQUEST, code, &message);
        }
    };
    let Some(change) = BranchChange::new(name, contact) else {
        return invalid_request(&headers);
    };
    let result = branch::update_branch(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        branch_id,
        &change,
    )
    .await;
    respond(
        &headers,
        "update_branch",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

async fn close(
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
    let Ok(Path(branch_id)) = id else {
        return invalid_request(&headers);
    };
    let result =
        branch::close_branch(&pool, &signed_in, key, request_id(&headers), branch_id).await;
    respond(
        &headers,
        "close_branch",
        &organization_of(&signed_in),
        StatusCode::OK,
        result,
    )
}

/// Slice 2b: the Owner gives a branch a new connect reference, cancelling
/// its open enrollment codes and ending a pause after wrong codes.
async fn change_connect_ref(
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
    let Ok(Path(branch_id)) = id else {
        return invalid_request(&headers);
    };
    let result =
        branch::change_connect_ref(&pool, &signed_in, key, request_id(&headers), branch_id).await;
    respond(
        &headers,
        "change_connect_ref",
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
    match branch::list_branches(&pool, &signed_in).await {
        Ok(branches) => (StatusCode::OK, Json(json!({ "branches": branches }))).into_response(),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_branches"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

/// Slice 2d: one branch; the Owner also sees what ScanPay registered.
async fn detail(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Ok(Path(branch_id)) = id else {
        return invalid_request(&headers);
    };
    match branch::read_branch(&pool, &signed_in, branch_id).await {
        Ok(Some(branch)) => (StatusCode::OK, Json(branch)).into_response(),
        Ok(None) => refuse(
            &headers,
            StatusCode::NOT_FOUND,
            "branch_not_found",
            "no such branch here",
        ),
        Err(CommandError::Refused(code)) => not_allowed(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "read_branch"),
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
            .get_or_init(|| testing::database("scanpay_api_branches_test"))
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
            .header("x-request-id", "req-branches");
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
            "/v1/branches",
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
        branch: &str,
        body: Value,
    ) -> Response<Body> {
        send(
            router,
            "PATCH",
            &format!("/v1/branches/{branch}"),
            Some(bearer),
            Some(&key(n)),
            &body.to_string(),
        )
        .await
    }

    async fn list(router: &Router, authorization: Option<&str>) -> Response<Body> {
        send(router, "GET", "/v1/branches", authorization, None, "").await
    }

    async fn json_body(response: Response<Body>) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-branches", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    fn kitwe() -> Value {
        json!({ "code": "kw1", "name": "Kitwe" })
    }

    #[tokio::test]
    async fn u6_creates_a_branch_and_lists_it_after_the_default() {
        let router = router().await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let response = create(&router, &bearer, 1, kitwe()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["code"], "KW1");
        assert_eq!(created["name"], "Kitwe");
        assert_eq!(created["status"], "active");
        assert_eq!(created["is_default"], false);
        assert!(created["branch_id"].is_string());

        let response = list(&router, Some(&bearer)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let listed = json_body(response).await;
        let branches = listed["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0]["code"], "B01");
        assert_eq!(branches[0]["is_default"], true);
        assert_eq!(branches[1], created);
    }

    #[tokio::test]
    async fn a_retry_returns_the_same_branch_and_another_body_is_409() {
        let router = router().await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        let first = json_body(create(&router, &bearer, 2, kitwe()).await).await;
        let again = create(&router, &bearer, 2, kitwe()).await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, first);

        let response = create(
            &router,
            &bearer,
            2,
            json!({ "code": "LS1", "name": "Lusaka" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shared.branches WHERE organization_id = $1")
                .bind(org.as_uuid())
                .fetch_one(&mut superuser().await)
                .await
                .unwrap();
        assert_eq!(count, 2, "the default and Kitwe");
    }

    #[tokio::test]
    async fn a_code_already_used_is_409_branch_code_taken_and_the_refusal_is_stored() {
        let router = router().await;
        let owner = user(3).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;

        // B01 is the default branch's.
        let body = json!({ "code": "b01", "name": "Again" });
        let response = create(&router, &bearer, 3, body.clone()).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "branch_code_taken"
        );
        let again = create(&router, &bearer, 3, body).await;
        assert_eq!(
            refusal(again, StatusCode::CONFLICT).await,
            "branch_code_taken"
        );
    }

    #[tokio::test]
    async fn dec31_only_an_owner_creates_or_renames_but_every_member_lists() {
        let router = router().await;
        let (owner, manager, cashier) = (user(4).await, user(5).await, user(6).await);
        let org = organization(&owner).await;
        testing::seed_member(&options().await, org, manager.user_id, "manager", "active").await;
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let default: String = sqlx::query_scalar(
            "SELECT id::text FROM shared.branches WHERE organization_id = $1 AND is_default",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();

        for (n, who) in [(4, &manager), (5, &cashier)] {
            let bearer = bound(who, org).await;
            let response = create(&router, &bearer, n, kitwe()).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let response = rename(&router, &bearer, n + 10, &default, json!({ "name": "X" })).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted"
            );
            let response = list(&router, Some(&bearer)).await;
            assert_eq!(response.status(), StatusCode::OK, "05 §2: all roles read");
        }
    }

    #[tokio::test]
    async fn r08_another_organizations_branches_are_never_listed_or_renamed() {
        let router = router().await;
        let (a, b) = (user(7).await, user(8).await);
        let (org_a, org_b) = (organization(&a).await, organization(&b).await);
        let (bearer_a, bearer_b) = (bound(&a, org_a).await, bound(&b, org_b).await);
        let made = json_body(create(&router, &bearer_a, 7, kitwe()).await).await;

        let listed = json_body(list(&router, Some(&bearer_b)).await).await;
        assert_eq!(
            listed["branches"].as_array().unwrap().len(),
            1,
            "only B's own default"
        );
        let id = made["branch_id"].as_str().unwrap();
        let response = rename(&router, &bearer_b, 8, id, json!({ "name": "Mine now" })).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
        let response = create(&router, &bearer_b, 9, kitwe()).await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "codes are per organization"
        );
    }

    #[tokio::test]
    async fn the_owner_renames_a_branch_including_the_default_and_a_retry_repeats_it() {
        let router = router().await;
        let owner = user(10).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let made = json_body(create(&router, &bearer, 10, kitwe()).await).await;
        let id = made["branch_id"].as_str().unwrap();

        let response = rename(
            &router,
            &bearer,
            11,
            id,
            json!({ "name": "  Kitwe central " }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let renamed = json_body(response).await;
        assert_eq!(renamed["name"], "Kitwe central");
        assert_eq!(renamed["code"], "KW1");
        let again = json_body(
            rename(
                &router,
                &bearer,
                11,
                id,
                json!({ "name": "  Kitwe central " }),
            )
            .await,
        )
        .await;
        assert_eq!(again, renamed);

        let default =
            json_body(list(&router, Some(&bearer)).await).await["branches"][0]["branch_id"]
                .as_str()
                .unwrap()
                .to_owned();
        let response = rename(
            &router,
            &bearer,
            12,
            &default,
            json!({ "name": "Head office" }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["is_default"], true);
    }

    #[tokio::test]
    async fn an_unknown_branch_is_404_on_rename() {
        let router = router().await;
        let owner = user(13).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let response = rename(
            &router,
            &bearer,
            13,
            "0193b3a0-0000-7000-8000-00000000ffff",
            json!({ "name": "X" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
    }

    #[tokio::test]
    async fn a_session_with_no_organization_is_403_organization_not_selected() {
        let router = router().await;
        let someone = user(14).await;
        let response = create(&router, &someone.bearer, 14, kitwe()).await;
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
        let response = send(&router, "POST", "/v1/branches", None, None, "not json").await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let response = list(&router, Some("Bearer nope")).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let response = send(
            &router,
            "PATCH",
            "/v1/branches/0193b3a0-0000-7000-8000-00000000ffff",
            None,
            None,
            "not json",
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn a_bad_key_body_or_branch_is_400_with_its_code() {
        let router = router().await;
        let owner = user(15).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let body = kitwe().to_string();

        for bad_key in [None, Some("not-a-uuid")] {
            let response = send(
                &router,
                "POST",
                "/v1/branches",
                Some(&bearer),
                bad_key,
                &body,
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
            r#"{"code":"KW1","name":"x","is_default":true}"#,
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/branches",
                Some(&bearer),
                Some(&key(16)),
                bad_body,
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{bad_body}"
            );
        }
        let cases = [
            (json!({ "code": "K-1", "name": "x" }), "branch_code_invalid"),
            (
                json!({ "code": "KW1", "name": " " }),
                "branch_name_required",
            ),
            (
                json!({ "code": "KW1", "name": "x".repeat(81) }),
                "branch_name_too_long",
            ),
            (
                json!({ "code": "KW1", "name": "a\nb" }),
                "name_has_control_character",
            ),
        ];
        for (n, (body, code)) in (17..).zip(cases) {
            let response = create(&router, &bearer, n, body).await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        let response = rename(&router, &bearer, 30, "not-a-uuid", json!({ "name": "X" })).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        let response = rename(
            &router,
            &bearer,
            31,
            "0193b3a0-0000-7000-8000-00000000ffff",
            json!({ "name": "" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "branch_name_required"
        );
    }

    async fn close(router: &Router, bearer: &str, n: u32, branch: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/branches/{branch}/close"),
            Some(bearer),
            Some(&key(n)),
            "",
        )
        .await
    }

    #[tokio::test]
    async fn u6_the_owner_closes_a_branch_for_good() {
        let router = router().await;
        let owner = user(60).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let made = json_body(create(&router, &bearer, 60, kitwe()).await).await;
        let id = made["branch_id"].as_str().unwrap();

        let response = close(&router, &bearer, 61, id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let closed = json_body(response).await;
        assert_eq!(closed["status"], "closed");
        assert_eq!(closed["branch_id"], id);
        let again = json_body(close(&router, &bearer, 61, id).await).await;
        assert_eq!(again, closed, "a retry repeats the answer");
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        assert_eq!(listed["branches"][1]["status"], "closed");

        // Closing is final: no second close, no rename.
        assert_eq!(
            refusal(close(&router, &bearer, 62, id).await, StatusCode::CONFLICT).await,
            "branch_closed"
        );
        assert_eq!(
            refusal(
                rename(&router, &bearer, 63, id, json!({ "name": "Again" })).await,
                StatusCode::CONFLICT
            )
            .await,
            "branch_closed"
        );
        // Another request with the same key is a conflict.
        let other = json_body(
            create(
                &router,
                &bearer,
                64,
                json!({ "code": "LS1", "name": "Lusaka 2" }),
            )
            .await,
        )
        .await;
        assert_eq!(
            refusal(
                close(&router, &bearer, 61, other["branch_id"].as_str().unwrap()).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        // The audit records the close.
        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shared.audit_records \
             WHERE organization_id = $1 AND action = 'close_branch' AND outcome = 'succeeded'",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(audited, 1);
    }

    #[tokio::test]
    async fn u6_the_default_branch_and_a_branch_with_an_active_till_cannot_close() {
        let router = router().await;
        let owner = user(65).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let default =
            json_body(list(&router, Some(&bearer)).await).await["branches"][0]["branch_id"]
                .as_str()
                .unwrap()
                .to_owned();
        assert_eq!(
            refusal(
                close(&router, &bearer, 66, &default).await,
                StatusCode::CONFLICT
            )
            .await,
            "branch_is_default"
        );

        let made = json_body(create(&router, &bearer, 67, kitwe()).await).await;
        let id = made["branch_id"].as_str().unwrap();
        let till = testing::seed_till(&options().await, org).await;
        sqlx::query("UPDATE retail.tills SET branch_ref = $2::uuid WHERE id = $1")
            .bind(till)
            .bind(id)
            .execute(&mut superuser().await)
            .await
            .unwrap();
        assert_eq!(
            refusal(close(&router, &bearer, 68, id).await, StatusCode::CONFLICT).await,
            "branch_has_tills"
        );
        // Moved back (or retired), the branch closes.
        sqlx::query("UPDATE retail.tills SET status = 'retired' WHERE id = $1")
            .bind(till)
            .execute(&mut superuser().await)
            .await
            .unwrap();
        assert_eq!(
            close(&router, &bearer, 69, id).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn u6_closing_needs_branch_manage_and_stays_inside_the_organization() {
        let router = router().await;
        let owner = user(70).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let made = json_body(create(&router, &bearer, 70, kitwe()).await).await;
        let id = made["branch_id"].as_str().unwrap();
        for (n, role) in [(71, "manager"), (72, "cashier")] {
            let member = user(n).await;
            testing::seed_member(&options().await, org, member.user_id, role, "active").await;
            let who = bound(&member, org).await;
            assert_eq!(
                refusal(close(&router, &who, n, id).await, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{role}"
            );
        }
        let other_owner = user(73).await;
        let other = organization(&other_owner).await;
        let theirs = bound(&other_owner, other).await;
        assert_eq!(
            refusal(close(&router, &theirs, 73, id).await, StatusCode::NOT_FOUND).await,
            "branch_not_found"
        );
        assert_eq!(
            refusal(
                close(&router, &bearer, 74, &Uuid::now_v7().to_string()).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/branches/{id}/close"),
                    Some(&bearer),
                    None,
                    ""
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
                    &format!("/v1/branches/{id}/close"),
                    None,
                    Some(&key(75)),
                    ""
                )
                .await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
    }

    // POST /v1/branches/{id}/connect-ref (slice 2b) --------------------------

    async fn change_ref(router: &Router, bearer: &str, n: u32, branch: &str) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/branches/{branch}/connect-ref"),
            Some(bearer),
            Some(&key(n)),
            "",
        )
        .await
    }

    #[tokio::test]
    async fn slice_2b_the_owner_changes_a_branchs_connect_reference() {
        let router = router().await;
        let owner = user(80).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        let default = &listed["branches"][0];
        let id = default["branch_id"].as_str().unwrap().to_owned();
        let before = default["connect_ref"].as_str().unwrap().to_owned();
        assert_eq!(before.len(), 5);

        let response = change_ref(&router, &bearer, 80, &id).await;
        assert_eq!(response.status(), StatusCode::OK);
        let changed = json_body(response).await;
        assert_ne!(changed["connect_ref"], before.as_str());
        assert_eq!(changed["branch_id"], id.as_str());
        let again = json_body(change_ref(&router, &bearer, 80, &id).await).await;
        assert_eq!(again, changed, "a retry repeats the answer");
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        assert_eq!(listed["branches"][0]["connect_ref"], changed["connect_ref"]);

        let made = json_body(create(&router, &bearer, 81, kitwe()).await).await;
        assert_eq!(made["connect_ref"].as_str().unwrap().len(), 5);
        let other_id = made["branch_id"].as_str().unwrap();
        assert_eq!(
            refusal(
                change_ref(&router, &bearer, 80, other_id).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        close(&router, &bearer, 82, other_id).await;
        assert_eq!(
            refusal(
                change_ref(&router, &bearer, 83, other_id).await,
                StatusCode::CONFLICT
            )
            .await,
            "branch_closed"
        );
    }

    #[tokio::test]
    async fn slice_2b_only_an_owner_changes_it_and_never_another_organizations() {
        let router = router().await;
        let (owner, manager, other) = (user(84).await, user(85).await, user(86).await);
        let (org, other_org) = (organization(&owner).await, organization(&other).await);
        testing::seed_member(&options().await, org, manager.user_id, "manager", "active").await;
        let bearer = bound(&owner, org).await;
        let id = json_body(list(&router, Some(&bearer)).await).await["branches"][0]["branch_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            refusal(
                change_ref(&router, &bound(&manager, org).await, 84, &id).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "not_permitted"
        );
        assert_eq!(
            refusal(
                change_ref(&router, &bound(&other, other_org).await, 85, &id).await,
                StatusCode::NOT_FOUND
            )
            .await,
            "branch_not_found"
        );
        assert_eq!(
            refusal(
                send(
                    &router,
                    "POST",
                    &format!("/v1/branches/{id}/connect-ref"),
                    Some(&bearer),
                    None,
                    ""
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_idempotency_key"
        );
    }

    // Contact details, PATCH and GET /v1/branches/{id} (slice 2d) -----------

    async fn detail(router: &Router, bearer: &str, branch: &str) -> Response<Body> {
        let uri = format!("/v1/branches/{branch}");
        send(router, "GET", &uri, Some(bearer), None, "").await
    }

    async fn default_branch(router: &Router, bearer: &str) -> String {
        json_body(list(router, Some(bearer)).await).await["branches"][0]["branch_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn slice_2d_the_owner_sets_and_clears_a_branchs_phone_and_address() {
        let router = router().await;
        let owner = user(90).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = default_branch(&router, &bearer).await;

        let before = json_body(detail(&router, &bearer, &id).await).await;
        assert_eq!(before["phone"], Value::Null);
        assert_eq!(before["address"], Value::Null);

        let body = json!({ "phone": "0211 234567", "address": "  Plot 5, Cairo Road " });
        let response = rename(&router, &bearer, 90, &id, body.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let changed = json_body(response).await;
        assert_eq!(changed["phone"], "+260211234567");
        assert_eq!(changed["address"], "Plot 5, Cairo Road");
        assert_eq!(changed["name"], before["name"], "what isn't sent stays");

        let again = json_body(rename(&router, &bearer, 90, &id, body).await).await;
        assert_eq!(again, changed, "a retry repeats the answer");
        for other in [
            json!({ "phone": "0211 234568", "address": "Plot 5, Cairo Road" }),
            json!({ "phone": "0211 234567" }),
            json!({ "name": "Cairo Road" }),
        ] {
            assert_eq!(
                refusal(
                    rename(&router, &bearer, 90, &id, other).await,
                    StatusCode::CONFLICT
                )
                .await,
                "idempotency_conflict"
            );
        }

        // Renaming the old way still works and leaves the details alone.
        let renamed =
            json_body(rename(&router, &bearer, 91, &id, json!({ "name": "Town" })).await).await;
        assert_eq!(renamed["name"], "Town");
        assert_eq!(renamed["phone"], "+260211234567");

        // null clears one and leaves the other.
        let cleared =
            json_body(rename(&router, &bearer, 92, &id, json!({ "phone": null })).await).await;
        assert_eq!(cleared["phone"], Value::Null);
        assert_eq!(cleared["address"], "Plot 5, Cairo Road");
        let listed = json_body(list(&router, Some(&bearer)).await).await;
        assert_eq!(listed["branches"][0], cleared);

        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
             AND action = 'update_branch' AND outcome = 'succeeded'",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(audited, 2, "both changes of the details");
    }

    #[tokio::test]
    async fn slice_2d_bad_contact_details_are_400_with_their_code() {
        let router = router().await;
        let owner = user(93).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let id = default_branch(&router, &bearer).await;
        for (n, (body, code)) in (93..).zip([
            (json!({}), "invalid_request"),
            (json!({ "name": null }), "invalid_request"),
            (json!({ "code": "B02" }), "invalid_request"),
            (json!({ "phone": "0971" }), "invalid_phone"),
            (json!({ "address": "  " }), "branch_address_required"),
            (
                json!({ "address": "x".repeat(201) }),
                "branch_address_too_long",
            ),
            (
                json!({ "address": "a\nb" }),
                "address_has_control_character",
            ),
        ]) {
            let response = rename(&router, &bearer, n, &id, body.clone()).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                code,
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn slice_2d_only_the_owner_changes_the_details_or_sees_the_registration() {
        let router = router().await;
        let (owner, other) = (user(101).await, user(102).await);
        let (org, other_org) = (organization(&owner).await, organization(&other).await);
        let bearer = bound(&owner, org).await;
        sqlx::query("UPDATE shared.organizations SET tpin = '1002003004' WHERE id = $1")
            .bind(org.as_uuid())
            .execute(&mut superuser().await)
            .await
            .unwrap();
        let id = default_branch(&router, &bearer).await;
        let details = json!({ "phone": "0211234567" });

        let seen = json_body(detail(&router, &bearer, &id).await).await;
        assert_eq!(seen["business"]["tpin"], "1002003004");
        assert!(seen["business"]["legal_name"].is_string(), "{seen}");

        for (n, role) in [(103, "manager"), (104, "cashier")] {
            let member = user(n).await;
            testing::seed_member(&options().await, org, member.user_id, role, "active").await;
            let who = bound(&member, org).await;
            assert_eq!(
                refusal(
                    rename(&router, &who, n, &id, details.clone()).await,
                    StatusCode::FORBIDDEN
                )
                .await,
                "not_permitted",
                "{role}"
            );
            let seen = json_body(detail(&router, &who, &id).await).await;
            assert_eq!(seen["branch_id"], id.as_str());
            assert_eq!(seen["business"], Value::Null, "{role}");
        }

        let theirs = bound(&other, other_org).await;
        for response in [
            detail(&router, &theirs, &id).await,
            rename(&router, &theirs, 105, &id, details).await,
            detail(&router, &bearer, "0193b3a0-0000-7000-8000-00000000ffff").await,
        ] {
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "branch_not_found"
            );
        }
        assert_eq!(
            refusal(
                detail(&router, &bearer, "not-a-uuid").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_request"
        );
        assert_eq!(
            refusal(
                detail(&router, "Bearer nope", &id).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "unauthenticated"
        );
        assert_eq!(
            refusal(
                detail(&router, &other.bearer, &id).await,
                StatusCode::FORBIDDEN
            )
            .await,
            "organization_not_selected"
        );
    }

    #[tokio::test]
    async fn slice_2d_a_closed_branchs_details_are_final() {
        let router = router().await;
        let owner = user(106).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let made = json_body(create(&router, &bearer, 106, kitwe()).await).await;
        let id = made["branch_id"].as_str().unwrap();
        close(&router, &bearer, 107, id).await;
        let response = rename(&router, &bearer, 108, id, json!({ "address": "Plot 5" })).await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "branch_closed"
        );
    }
}
