//! `POST /v1/branches`, `GET /v1/branches` and `PATCH /v1/branches/{id}`: an
//! organization's branches (04 §8.0.2; U6, decided 23 Dec 2026).
//!
//! Creating and renaming need `branch.manage` (Owner only); any active member
//! may list. Roles stay organization-wide: a branch attributes and filters, it
//! never limits what a member may do. The organization comes from the session
//! (R-01). Names are never logged.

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
use scanpay_shared::{
    db::branch,
    domain::branch::{BranchName, NewBranch},
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Api, signed_in},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
};

/// A code and a name; anything larger is refused before parsing.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/branches", get(list).post(create))
        .route("/v1/branches/{id}", patch(rename))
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
struct RenameBody {
    name: String,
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
    let (Ok(Path(branch_id)), Ok(Json(body))) = (id, body) else {
        return invalid_request(&headers);
    };
    let name = match BranchName::parse(&body.name) {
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
    let result = branch::rename_branch(
        &pool,
        &signed_in,
        key,
        request_id(&headers),
        branch_id,
        &name,
    )
    .await;
    respond(
        &headers,
        "rename_branch",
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
}
