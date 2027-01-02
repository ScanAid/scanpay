//! Step-up endpoints (TEAM-05 and CR-5; decided by Mwapsam 19 Dec 2026): a
//! fresh signature from the session's sign-in device key over a one-time
//! server challenge, bound to one command and consumed by it once.
//!
//! - `POST /v1/sessions/step-up/challenges` with the command kind (`action`)
//!   and the idempotency key the command will carry (`request_key`): a
//!   challenge for exactly that command, this session and its organization.
//! - `POST /v1/sessions/step-up`: the challenge, the same `action` and
//!   `request_key`, and the sign-in key's signature over
//!   `scanpay-step-up-v2:<action>:<request_key>:<challenge>`. Records one
//!   step-up result, which the command with that kind and key consumes once
//!   within the challenge's 2 minutes.
//!
//! No idempotency key of their own: the challenge is the key, so a retry
//! with the same challenge shows the same result. Challenges, signatures and
//! bodies are never logged.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_shared::{
    db::step_up::{self, StepUpRefusal},
    domain::{
        auth::AuthKey,
        step_up::{CHALLENGE_VALID_FOR, StepUpAction},
    },
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    caller::signed_in,
    error::{self, invalid_request, refuse, unauthenticated},
    limits::Limits,
};

/// A challenge and a signature; anything larger is refused.
const BODY_LIMIT: usize = 4 * 1024;

#[derive(Clone)]
pub struct StepUpState {
    pub pool: PgPool,
    pub key: AuthKey,
    pub limits: Limits,
}

pub fn routes(state: StepUpState) -> Router {
    Router::new()
        .route("/v1/sessions/step-up/challenges", post(challenge))
        .route("/v1/sessions/step-up", post(step_up))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn organization_not_selected(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::FORBIDDEN,
        StepUpRefusal::OrganizationNotSelected.code(),
        "select an organization first",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChallengeBody {
    action: String,
    request_key: Uuid,
}

/// No database work: the challenge is sealed with the server key for this
/// command, session and organization, and checked when it is signed.
async fn challenge(
    State(state): State<StepUpState>,
    headers: HeaderMap,
    body: Result<Json<ChallengeBody>, JsonRejection>,
) -> Response {
    let caller = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Some(action) = StepUpAction::parse(&body.action) else {
        return invalid_request(&headers);
    };
    let challenge = match step_up::issue_challenge(&caller, &state.key, action, body.request_key) {
        Ok(challenge) => challenge,
        Err(_) => return organization_not_selected(&headers),
    };
    no_store(
        (
            StatusCode::CREATED,
            Json(json!({
                "challenge": challenge.as_str(),
                "expires_in": CHALLENGE_VALID_FOR.as_secs(),
            })),
        )
            .into_response(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepUpBody {
    challenge: String,
    action: String,
    request_key: Uuid,
    signature: String,
}

async fn step_up(
    State(state): State<StepUpState>,
    headers: HeaderMap,
    body: Result<Json<StepUpBody>, JsonRejection>,
) -> Response {
    let caller = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let (Some(action), Ok(signature)) = (
        StepUpAction::parse(&body.action),
        STANDARD.decode(&body.signature),
    ) else {
        return invalid_request(&headers);
    };
    match step_up::step_up(
        &state.pool,
        &caller,
        &state.key,
        &body.challenge,
        action,
        body.request_key,
        &signature,
    )
    .await
    {
        Ok(Ok(stepped)) => {
            info!(
                command_key = "step_up",
                aggregate_id = %stepped.step_up_id,
                outcome = "succeeded",
            );
            no_store(
                (
                    StatusCode::OK,
                    Json(json!({
                        "step_up_id": stepped.step_up_id,
                        "expires_in": stepped.expires_in,
                    })),
                )
                    .into_response(),
            )
        }
        Ok(Err(StepUpRefusal::Unauthenticated)) => unauthenticated(&headers),
        Ok(Err(StepUpRefusal::OrganizationNotSelected)) => organization_not_selected(&headers),
        Ok(Err(refused)) => {
            warn!(target: "security", command_key = "step_up", refusal = refused.code());
            let message = match refused {
                StepUpRefusal::ChallengeExpired => "the challenge has expired; ask for a new one",
                _ => "the challenge or its signature is not valid",
            };
            refuse(&headers, StatusCode::BAD_REQUEST, refused.code(), message)
        }
        Err(err) => error::internal(&headers, &err, "step_up"),
    }
}

/// Records a step-up by the holder of `bearer` for their command `action` with
/// idempotency key `key`, as `POST /v1/sessions/step-up` does, for tests of
/// the commands that take one.
#[cfg(test)]
pub(crate) async fn stepped_up(
    options: &sqlx::postgres::PgConnectOptions,
    bearer: &str,
    action: &str,
    key: &str,
) {
    use scanpay_tx::testing;

    let pool = testing::app_pool(options, 1).await;
    let token: scanpay_tx::AccessToken = bearer.strip_prefix("Bearer ").unwrap().parse().unwrap();
    let caller = scanpay_tx::authenticate(&pool, &token)
        .await
        .unwrap()
        .unwrap();
    testing::seed_step_up(options, &caller, action, key.parse().unwrap()).await;
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use p256::{
        ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };
    use scanpay_shared::domain::step_up::StepUpChallenge;
    use scanpay_tx::testing;
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_step_up_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        let pool = testing::app_pool(&options().await, 2).await;
        crate::app(routes(StepUpState {
            pool,
            key: AuthKey::new(&[5; 32]).unwrap(),
            limits: Limits::unlimited(),
        }))
    }

    /// A seeded user whose sign-in key is `seed`'s, and a bearer for a
    /// session bound to an organization they founded.
    async fn user(n: u32, seed: u8) -> (String, SigningKey) {
        let options = options().await;
        let seeded = testing::seed_user(&options, n).await;
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
        sqlx::query("UPDATE shared.user_credentials SET public_key = $2 WHERE user_id = $1")
            .bind(seeded.user_id)
            .bind(spki.as_bytes())
            .execute(&mut PgConnection::connect_with(&options).await.unwrap())
            .await
            .unwrap();
        let organization = testing::seed_organization(&options, seeded.user_id, "active").await;
        let bearer = testing::seed_bound_bearer(&options, &seeded, organization).await;
        (bearer, signing)
    }

    async fn post(
        router: &Router,
        uri: &str,
        authorization: Option<&str>,
        body: Option<Value>,
    ) -> Response<Body> {
        let mut request = Request::post(uri).header("x-request-id", "req-step-up");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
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

    async fn refusal(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-step-up", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    const ROLE: &str = "change_member_role";

    async fn challenge(router: &Router, bearer: &str, action: &str, request: Uuid) -> String {
        let response = post(
            router,
            "/v1/sessions/step-up/challenges",
            Some(bearer),
            Some(json!({ "action": action, "request_key": request })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert_eq!(body["expires_in"], 120);
        body["challenge"].as_str().unwrap().to_owned()
    }

    fn signed(signing: &SigningKey, challenge: &str, action: &str, request: Uuid) -> Value {
        let message = StepUpChallenge::signed_message(
            StepUpAction::parse(action).unwrap(),
            request,
            challenge,
        );
        let signature: Signature = signing.sign(&message);
        json!({
            "challenge": challenge,
            "action": action,
            "request_key": request,
            "signature": STANDARD.encode(signature.to_der().as_bytes()),
        })
    }

    #[tokio::test]
    async fn team_05_a_signed_challenge_records_a_step_up_for_one_command() {
        let router = router().await;
        let (owner, signing) = user(1, 1).await;
        let request = Uuid::now_v7();
        let text = challenge(&router, &owner, ROLE, request).await;

        let response = post(
            &router,
            "/v1/sessions/step-up",
            Some(&owner),
            Some(signed(&signing, &text, ROLE, request)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert!(body["step_up_id"].is_string());
        assert!(
            (115..=120).contains(&body["expires_in"].as_i64().unwrap()),
            "{body}"
        );

        let again = post(
            &router,
            "/v1/sessions/step-up",
            Some(&owner),
            Some(signed(&signing, &text, ROLE, request)),
        )
        .await;
        assert_eq!(
            again.status(),
            StatusCode::OK,
            "a retry shows the same step-up"
        );
        assert_eq!(json_body(again).await["step_up_id"], body["step_up_id"]);
    }

    #[tokio::test]
    async fn a_challenge_for_another_command_request_session_or_key_is_challenge_invalid() {
        let router = router().await;
        let (owner, signing) = user(2, 2).await;
        let (other, other_signing) = user(3, 3).await;
        let request = Uuid::now_v7();
        let mine = challenge(&router, &owner, ROLE, request).await;
        let theirs = challenge(&router, &other, ROLE, request).await;
        for (body, why) in [
            (
                signed(&other_signing, &mine, ROLE, request),
                "another device's key",
            ),
            (
                signed(&signing, &theirs, ROLE, request),
                "another session's challenge",
            ),
            (
                signed(&signing, &mine, "invite_member", request),
                "another command",
            ),
            (
                signed(&signing, &mine, ROLE, Uuid::now_v7()),
                "another request",
            ),
        ] {
            assert_eq!(
                refusal(
                    post(&router, "/v1/sessions/step-up", Some(&owner), Some(body)).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "challenge_invalid",
                "{why}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_with_no_organization_is_refused_organization_not_selected() {
        let router = router().await;
        let seeded = testing::seed_user(&options().await, 5).await;
        let request = Uuid::now_v7();
        assert_eq!(
            refusal(
                post(
                    &router,
                    "/v1/sessions/step-up/challenges",
                    Some(&seeded.bearer),
                    Some(json!({ "action": ROLE, "request_key": request })),
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "organization_not_selected"
        );
        assert_eq!(
            refusal(
                post(
                    &router,
                    "/v1/sessions/step-up",
                    Some(&seeded.bearer),
                    Some(json!({
                        "challenge": "x", "action": ROLE, "request_key": request, "signature": "AAAA"
                    })),
                )
                .await,
                StatusCode::FORBIDDEN
            )
            .await,
            "organization_not_selected"
        );
    }

    #[tokio::test]
    async fn an_unauthenticated_caller_or_a_malformed_body_is_refused() {
        let router = router().await;
        let (owner, _) = user(4, 4).await;
        for uri in ["/v1/sessions/step-up/challenges", "/v1/sessions/step-up"] {
            assert_eq!(
                refusal(
                    post(&router, uri, None, None).await,
                    StatusCode::UNAUTHORIZED
                )
                .await,
                "unauthenticated",
                "{uri}"
            );
        }
        let request = Uuid::now_v7();
        for body in [
            json!({ "action": ROLE }),
            json!({ "action": "void_sale", "request_key": request }),
            json!({ "action": ROLE, "request_key": "not-a-uuid" }),
            json!({ "action": ROLE, "request_key": request, "extra": 1 }),
        ] {
            assert_eq!(
                refusal(
                    post(
                        &router,
                        "/v1/sessions/step-up/challenges",
                        Some(&owner),
                        Some(body)
                    )
                    .await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request"
            );
        }
        for body in [
            json!({ "challenge": "x", "action": ROLE, "request_key": request }),
            json!({ "challenge": "x", "action": ROLE, "request_key": request, "signature": "not base64!" }),
            json!({ "challenge": "x", "action": "void_sale", "request_key": request, "signature": "AAAA" }),
            json!({ "challenge": "x", "action": ROLE, "request_key": request, "signature": "AAAA", "extra": 1 }),
        ] {
            assert_eq!(
                refusal(
                    post(&router, "/v1/sessions/step-up", Some(&owner), Some(body)).await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request"
            );
        }
    }
}
