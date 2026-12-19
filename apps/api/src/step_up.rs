//! Step-up endpoints (TEAM-05; decided by Mwapsam 19 Dec 2026): a fresh
//! signature from the session's sign-in device key over a one-time server
//! challenge.
//!
//! - `POST /v1/sessions/step-up/challenges`: a challenge for this session.
//! - `POST /v1/sessions/step-up`: the signed challenge; the session is
//!   stepped up for 5 minutes.
//!
//! No idempotency key: the challenge is the key, so a retry with the same
//! challenge shows the same step-up. Challenges, signatures and bodies are
//! never logged.

use std::time::{SystemTime, UNIX_EPOCH};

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
        step_up::{CHALLENGE_VALID_FOR, StepUpChallenge},
    },
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tracing::{info, warn};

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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs() as i64
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// No database work: the challenge is sealed with the server key for this
/// session, and checked when it is used.
async fn challenge(State(state): State<StepUpState>, headers: HeaderMap) -> Response {
    let caller = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let challenge = StepUpChallenge::issue(&state.key, caller.session_id(), now_unix());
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
    let Ok(signature) = STANDARD.decode(&body.signature) else {
        return invalid_request(&headers);
    };
    match step_up::step_up(
        &state.pool,
        &caller,
        &state.key,
        &body.challenge,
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
    use scanpay_tx::testing::{self, SeededUser};
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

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

    /// A seeded user whose sign-in key is `seed`'s.
    async fn user(n: u32, seed: u8) -> (SeededUser, SigningKey) {
        let seeded = testing::seed_user(&options().await, n).await;
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
        sqlx::query("UPDATE shared.user_credentials SET public_key = $2 WHERE user_id = $1")
            .bind(seeded.user_id)
            .bind(spki.as_bytes())
            .execute(&mut PgConnection::connect_with(&options().await).await.unwrap())
            .await
            .unwrap();
        (seeded, signing)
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

    async fn challenge(router: &Router, who: &SeededUser) -> String {
        let response = post(
            router,
            "/v1/sessions/step-up/challenges",
            Some(&who.bearer),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert_eq!(body["expires_in"], 120);
        body["challenge"].as_str().unwrap().to_owned()
    }

    fn signed(signing: &SigningKey, challenge: &str) -> Value {
        let signature: Signature = signing.sign(&StepUpChallenge::signed_message(challenge));
        json!({
            "challenge": challenge,
            "signature": STANDARD.encode(signature.to_der().as_bytes()),
        })
    }

    #[tokio::test]
    async fn team_05_a_session_steps_up_by_signing_its_challenge() {
        let router = router().await;
        let (owner, signing) = user(1, 1).await;
        let text = challenge(&router, &owner).await;

        let response = post(
            &router,
            "/v1/sessions/step-up",
            Some(&owner.bearer),
            Some(signed(&signing, &text)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert!(body["step_up_id"].is_string());
        assert!(
            (295..=300).contains(&body["expires_in"].as_i64().unwrap()),
            "{body}"
        );

        let again = post(
            &router,
            "/v1/sessions/step-up",
            Some(&owner.bearer),
            Some(signed(&signing, &text)),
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
    async fn another_key_or_another_sessions_challenge_is_challenge_invalid() {
        let router = router().await;
        let (owner, signing) = user(2, 2).await;
        let (other, other_signing) = user(3, 3).await;
        let mine = challenge(&router, &owner).await;
        assert_eq!(
            refusal(
                post(
                    &router,
                    "/v1/sessions/step-up",
                    Some(&owner.bearer),
                    Some(signed(&other_signing, &mine)),
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "challenge_invalid"
        );
        let theirs = challenge(&router, &other).await;
        assert_eq!(
            refusal(
                post(
                    &router,
                    "/v1/sessions/step-up",
                    Some(&owner.bearer),
                    Some(signed(&signing, &theirs)),
                )
                .await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "challenge_invalid"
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
        for body in [
            json!({ "challenge": "x" }),
            json!({ "challenge": "x", "signature": "not base64!" }),
            json!({ "challenge": "x", "signature": "AAAA", "extra": 1 }),
        ] {
            assert_eq!(
                refusal(
                    post(
                        &router,
                        "/v1/sessions/step-up",
                        Some(&owner.bearer),
                        Some(body)
                    )
                    .await,
                    StatusCode::BAD_REQUEST
                )
                .await,
                "invalid_request"
            );
        }
    }
}
