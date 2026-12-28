//! ScanPay staff invite staff (slice R2b; decided by Mwapsam 27 Dec 2026:
//! invitations only, accepted by the person). Every route belongs to no
//! organization: a member's organization in their session plays no part.
//!
//! - `POST /v1/staff-invitations`: a staff member invites a phone to a scope
//!   they hold, valid 7 days.
//! - `GET /v1/staff-invitations`: pending invitations in their scopes.
//! - `POST /v1/staff-invitations/{id}/revoke`: they end one.
//! - `GET /v1/me/staff-invitations`: the caller's own pending invitations.
//! - `POST /v1/staff-invitations/{id}/accept`: the invited person accepts
//!   and holds the scope.
//! - `GET /v1/staff-grants`: active grants in their scopes.
//! - `POST /v1/staff-grants/{id}/revoke`: they end one, with a reason.
//!
//! Each handler only authenticates, parses and calls the shared domain.
//! Phones and bodies are never logged.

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
    db,
    domain::{registration::EndReason, staff::StaffScope},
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

/// A phone and a scope, or a reason; anything larger is refused unparsed.
const BODY_LIMIT: usize = 4 * 1024;

pub fn routes(api: Api) -> Router {
    Router::new()
        .route("/v1/staff-invitations", post(invite).get(list_invitations))
        .route("/v1/staff-invitations/{id}/revoke", post(revoke_invitation))
        .route("/v1/staff-invitations/{id}/accept", post(accept))
        .route("/v1/me/staff-invitations", get(my_invitations))
        .route("/v1/staff-grants", get(list_grants))
        .route("/v1/staff-grants/{id}/revoke", post(revoke_grant))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(api)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteBody {
    phone: String,
    scope: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    reason: String,
}

fn bad_request(headers: &HeaderMap, code: &str, message: &str) -> Response {
    refuse(headers, StatusCode::BAD_REQUEST, code, message)
}

fn missing_key(headers: &HeaderMap) -> Response {
    bad_request(
        headers,
        "invalid_idempotency_key",
        "send an Idempotency-Key header: a lower-case UUID",
    )
}

/// A refusal's response, logged by command and code only.
fn refusal(headers: &HeaderMap, command_key: &'static str, code: &str) -> Response {
    info!(command_key, refusal = code);
    let (status, message) = match code {
        "not_permitted" => (
            StatusCode::FORBIDDEN,
            "only ScanPay staff holding this scope can do that",
        ),
        "user_held" => (StatusCode::FORBIDDEN, "this account can't do that now"),
        "invitation_not_found" => (StatusCode::NOT_FOUND, "no such staff invitation for you"),
        "grant_not_found" => (StatusCode::NOT_FOUND, "no such staff grant"),
        "invitation_pending" => (
            StatusCode::CONFLICT,
            "this phone already has an open invitation to this scope",
        ),
        "invitation_not_pending" => (StatusCode::CONFLICT, "this invitation is not open any more"),
        "already_granted" => (StatusCode::CONFLICT, "you already hold this scope"),
        "grant_not_active" => (StatusCode::CONFLICT, "this grant was already revoked"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        _ => {
            error!(command_key, "unexpected refusal");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "something went wrong; try again",
            )
        }
    };
    let code = if status == StatusCode::INTERNAL_SERVER_ERROR {
        "internal_error"
    } else {
        code
    };
    refuse(headers, status, code, message)
}

/// Answers a command: `status` with its result, or its refusal.
fn answer(
    headers: &HeaderMap,
    command_key: &'static str,
    status: StatusCode,
    result: Result<Completed, CommandError>,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            (status, Json(result)).into_response()
        }
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => refusal(headers, command_key, &code),
        Err(CommandError::Refused(code)) => refusal(headers, command_key, code),
        Err(CommandError::IdempotencyConflict) => {
            refusal(headers, command_key, "idempotency_conflict")
        }
        Err(CommandError::Unauthenticated) => unauthenticated(headers),
        Err(CommandError::Database(err)) => error::internal(headers, &err, command_key),
    }
}

async fn invite(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    body: Result<Json<InviteBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "invite_staff";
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
        return bad_request(
            &headers,
            "invalid_phone",
            "the phone is an E.164 number, such as +260971234567",
        );
    };
    let scope = match StaffScope::parse(&body.scope) {
        Ok(scope) => scope,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let result =
        db::invite_staff(&pool, &signed_in, key, request_id(&headers), &phone, scope).await;
    answer(&headers, COMMAND, StatusCode::CREATED, result)
}

async fn list_invitations(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::staff_invitations(&pool, &signed_in).await {
        Ok(Some(rows)) => Json(json!({ "staff_invitations": rows })).into_response(),
        Ok(None) => refusal(&headers, "staff_invitations", "not_permitted"),
        Err(err) => error::internal(&headers, &err, "staff_invitations"),
    }
}

async fn revoke_invitation(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    const COMMAND: &str = "revoke_staff_invitation";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "invitation_not_found");
    };
    let result =
        db::revoke_staff_invitation(&pool, &signed_in, key, request_id(&headers), id).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

async fn accept(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
) -> Response {
    const COMMAND: &str = "accept_staff_invitation";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "invitation_not_found");
    };
    let result =
        db::accept_staff_invitation(&pool, &signed_in, key, request_id(&headers), id).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
}

async fn my_invitations(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::my_staff_invitations(&pool, &signed_in).await {
        Ok(rows) => Json(json!({ "staff_invitations": rows })).into_response(),
        Err(err) => error::internal(&headers, &err, "my_staff_invitations"),
    }
}

async fn list_grants(State(Api { pool, limits }): State<Api>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match db::staff_grants(&pool, &signed_in).await {
        Ok(Some(rows)) => Json(json!({ "staff_grants": rows })).into_response(),
        Ok(None) => refusal(&headers, "staff_grants", "not_permitted"),
        Err(err) => error::internal(&headers, &err, "staff_grants"),
    }
}

async fn revoke_grant(
    State(Api { pool, limits }): State<Api>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RevokeBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "revoke_staff_grant";
    let signed_in = match signed_in(&pool, &limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(id)) = id else {
        return refusal(&headers, COMMAND, "grant_not_found");
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let reason = match EndReason::parse(&body.reason) {
        Ok(reason) => reason,
        Err(err) => return bad_request(&headers, err.code(), &err.to_string()),
    };
    let result =
        db::revoke_staff_grant(&pool, &signed_in, key, request_id(&headers), id, &reason).await;
    answer(&headers, COMMAND, StatusCode::OK, result)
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
    use sqlx::postgres::PgConnectOptions;
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_staff_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        crate::app(routes(crate::caller::Api::for_tests(
            testing::app_pool(&options().await, 2).await,
        )))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn staff(n: u32, scope: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_staff_grant(&options().await, seeded.user_id, scope).await;
        seeded
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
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
            .header("x-request-id", "req-staff");
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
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

    /// Asserts the stable error shape (05 §2) and returns the code.
    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-staff", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn invite(
        router: &Router,
        by: &SeededUser,
        n: u32,
        to: u32,
        scope: &str,
    ) -> Response<Body> {
        let body = json!({ "phone": testing::seeded_phone(to), "scope": scope });
        send(
            router,
            "POST",
            "/v1/staff-invitations",
            Some(&by.bearer),
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    async fn invited(router: &Router, by: &SeededUser, n: u32, to: u32) -> String {
        let response = invite(router, by, n, to, "register_business").await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["staff_invitation_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn usr_01_staff_invite_and_the_person_accepts_and_holds_the_scope() {
        let router = router().await;
        let registrar = staff(300, "register_business").await;

        let response = invite(&router, &registrar, 1, 301, "register_business").await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = json_body(response).await;
        assert_eq!(created["scope"], "register_business");
        assert!(created["expires_at"].is_string(), "{created}");
        let id = created["staff_invitation_id"].as_str().unwrap().to_owned();
        let again = invite(&router, &registrar, 1, 301, "register_business").await;
        assert_eq!(again.status(), StatusCode::CREATED);
        assert_eq!(json_body(again).await, created);

        let listed = send(
            &router,
            "GET",
            "/v1/staff-invitations",
            Some(&registrar.bearer),
            None,
            None,
        )
        .await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed = json_body(listed).await;
        let row = listed["staff_invitations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["staff_invitation_id"] == json!(id))
            .unwrap()
            .clone();
        assert_eq!(row["phone_e164"], testing::seeded_phone(301));

        let newcomer = user(301).await;
        let mine = send(
            &router,
            "GET",
            "/v1/me/staff-invitations",
            Some(&newcomer.bearer),
            None,
            None,
        )
        .await;
        assert_eq!(mine.status(), StatusCode::OK);
        assert_eq!(
            json_body(mine).await["staff_invitations"][0]["staff_invitation_id"],
            json!(id)
        );

        let uri = format!("/v1/staff-invitations/{id}/accept");
        let accepted = send(
            &router,
            "POST",
            &uri,
            Some(&newcomer.bearer),
            Some(&key(2)),
            None,
        )
        .await;
        assert_eq!(accepted.status(), StatusCode::OK);
        let accepted = json_body(accepted).await;
        assert_eq!(accepted["scope"], "register_business");
        let grant = accepted["staff_grant_id"].as_str().unwrap().to_owned();

        let grants = send(
            &router,
            "GET",
            "/v1/staff-grants",
            Some(&newcomer.bearer),
            None,
            None,
        )
        .await;
        assert_eq!(grants.status(), StatusCode::OK, "the newcomer is staff now");
        let grants = json_body(grants).await;
        assert!(
            grants["staff_grants"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["staff_grant_id"] == json!(grant)),
            "{grants}"
        );

        // The newcomer can now revoke a grant in the scope, with a reason.
        let uri = format!("/v1/staff-grants/{grant}/revoke");
        let revoked = send(
            &router,
            "POST",
            &uri,
            Some(&registrar.bearer),
            Some(&key(3)),
            Some(json!({ "reason": "test over" })),
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(
            json_body(revoked).await,
            json!({ "staff_grant_id": grant, "status": "revoked" })
        );
        let again = send(
            &router,
            "POST",
            &uri,
            Some(&registrar.bearer),
            Some(&key(4)),
            Some(json!({ "reason": "test over" })),
        )
        .await;
        assert_eq!(
            refusal(again, StatusCode::CONFLICT).await,
            "grant_not_active"
        );
    }

    #[tokio::test]
    async fn inviting_answers_its_refusal_codes() {
        let router = router().await;
        let registrar = staff(310, "register_business").await;
        let shopkeeper = user(311).await;

        let response = invite(&router, &shopkeeper, 10, 319, "register_business").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = invite(&router, &registrar, 11, 319, "manage_owners").await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );

        assert_eq!(
            invite(&router, &registrar, 12, 319, "register_business")
                .await
                .status(),
            StatusCode::CREATED
        );
        let response = invite(&router, &registrar, 13, 319, "register_business").await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "invitation_pending"
        );
        let response = invite(&router, &registrar, 12, 318, "register_business").await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );

        for (n, body, code) in [
            (
                14,
                json!({ "phone": "0971", "scope": "register_business" }),
                "invalid_phone",
            ),
            (
                15,
                json!({ "phone": testing::seeded_phone(317), "scope": "owner" }),
                "invalid_scope",
            ),
            (
                16,
                json!({ "phone": testing::seeded_phone(317) }),
                "invalid_request",
            ),
        ] {
            let response = send(
                &router,
                "POST",
                "/v1/staff-invitations",
                Some(&registrar.bearer),
                Some(&key(n)),
                Some(body),
            )
            .await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
    }

    #[tokio::test]
    async fn accepting_and_revoking_invitations_answer_their_refusal_codes() {
        let router = router().await;
        let registrar = staff(320, "register_business").await;
        let colleague = staff(321, "register_business").await;
        let other_scope = staff(322, "manage_owners").await;
        let stranger = user(323).await;
        let id = invited(&router, &registrar, 20, 329).await;
        let accept = format!("/v1/staff-invitations/{id}/accept");
        let revoke = format!("/v1/staff-invitations/{id}/revoke");

        for uri in [
            accept.clone(),
            format!("/v1/staff-invitations/{}/accept", Uuid::now_v7()),
            "/v1/staff-invitations/x/accept".into(),
        ] {
            let response = send(
                &router,
                "POST",
                &uri,
                Some(&stranger.bearer),
                Some(&key(21)),
                None,
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::NOT_FOUND).await,
                "invitation_not_found",
                "{uri}"
            );
        }
        let twice = invited(&router, &registrar, 22, 321).await;
        let response = send(
            &router,
            "POST",
            &format!("/v1/staff-invitations/{twice}/accept"),
            Some(&colleague.bearer),
            Some(&key(23)),
            None,
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "already_granted"
        );

        let response = send(
            &router,
            "POST",
            &revoke,
            Some(&stranger.bearer),
            Some(&key(24)),
            None,
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = send(
            &router,
            "POST",
            &revoke,
            Some(&other_scope.bearer),
            Some(&key(25)),
            None,
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "invitation_not_found"
        );
        let response = send(
            &router,
            "POST",
            &revoke,
            Some(&registrar.bearer),
            Some(&key(26)),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({ "staff_invitation_id": id, "status": "revoked" })
        );
        let response = send(
            &router,
            "POST",
            &revoke,
            Some(&registrar.bearer),
            Some(&key(27)),
            None,
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "invitation_not_pending"
        );
    }

    #[tokio::test]
    async fn revoking_a_grant_answers_its_refusal_codes() {
        let router = router().await;
        let registrar = staff(330, "register_business").await;
        let other_scope = staff(331, "manage_owners").await;
        let stranger = user(332).await;
        let grants = json_body(
            send(
                &router,
                "GET",
                "/v1/staff-grants",
                Some(&registrar.bearer),
                None,
                None,
            )
            .await,
        )
        .await;
        let own = grants["staff_grants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["user_id"] == json!(registrar.user_id))
            .unwrap()["staff_grant_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let uri = format!("/v1/staff-grants/{own}/revoke");
        let reason = json!({ "reason": "checking" });

        let response = send(
            &router,
            "POST",
            &uri,
            Some(&stranger.bearer),
            Some(&key(30)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = send(
            &router,
            "POST",
            &uri,
            Some(&other_scope.bearer),
            Some(&key(31)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "grant_not_found"
        );
        for (n, body, code) in [
            (32, json!({ "reason": " " }), "reason_required"),
            (33, json!({}), "invalid_request"),
        ] {
            let response = send(
                &router,
                "POST",
                &uri,
                Some(&registrar.bearer),
                Some(&key(n)),
                Some(body),
            )
            .await;
            assert_eq!(refusal(response, StatusCode::BAD_REQUEST).await, code);
        }
        let unknown = format!("/v1/staff-grants/{}/revoke", Uuid::now_v7());
        let response = send(
            &router,
            "POST",
            &unknown,
            Some(&registrar.bearer),
            Some(&key(34)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "grant_not_found"
        );
        let response = send(
            &router,
            "POST",
            &uri,
            Some(&registrar.bearer),
            Some(&key(35)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "their own, too");
        let response = send(
            &router,
            "POST",
            &uri,
            Some(&registrar.bearer),
            Some(&key(35)),
            Some(reason.clone()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a retry replays, though they hold nothing now"
        );
        let response = send(
            &router,
            "POST",
            &uri,
            Some(&registrar.bearer),
            Some(&key(35)),
            Some(json!({ "reason": "other" })),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn only_staff_list_and_every_route_needs_a_bearer_and_writes_a_key() {
        let router = router().await;
        let shopkeeper = user(340).await;
        for uri in ["/v1/staff-invitations", "/v1/staff-grants"] {
            let response = send(&router, "GET", uri, Some(&shopkeeper.bearer), None, None).await;
            assert_eq!(
                refusal(response, StatusCode::FORBIDDEN).await,
                "not_permitted",
                "{uri}"
            );
        }
        let mine = send(
            &router,
            "GET",
            "/v1/me/staff-invitations",
            Some(&shopkeeper.bearer),
            None,
            None,
        )
        .await;
        assert_eq!(json_body(mine).await, json!({ "staff_invitations": [] }));

        let id = Uuid::now_v7();
        let writes = [
            (
                "POST",
                "/v1/staff-invitations".to_owned(),
                Some(json!({ "phone": testing::seeded_phone(349), "scope": "register_business" })),
            ),
            ("POST", format!("/v1/staff-invitations/{id}/revoke"), None),
            ("POST", format!("/v1/staff-invitations/{id}/accept"), None),
            (
                "POST",
                format!("/v1/staff-grants/{id}/revoke"),
                Some(json!({ "reason": "x" })),
            ),
        ];
        for (method, uri, body) in writes.iter().cloned() {
            let response = send(&router, method, &uri, None, Some(&key(40)), body.clone()).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{uri}"
            );
            let response = send(&router, method, &uri, Some(&shopkeeper.bearer), None, body).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_idempotency_key",
                "{uri}"
            );
        }
        for uri in [
            "/v1/staff-invitations",
            "/v1/staff-grants",
            "/v1/me/staff-invitations",
        ] {
            let response = send(&router, "GET", uri, None, None, None).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "unauthenticated",
                "{uri}"
            );
        }
    }
}
