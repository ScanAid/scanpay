//! Sign-in endpoints (05 §2; 05 §4 authentication protocol; 02 §2):
//!
//! - `POST /v1/auth/otp`: send a code to a phone. Every number gets the
//!   same answer, but only a known number, or one holding an invitation, a
//!   staff invitation or a founding claim, is sent a code (closed sign-up,
//!   slice 1a). The code is sent after the answer, so its timing doesn't
//!   depend on the number either.
//! - `POST /v1/auth/otp/verify`: verify it, register the device key and
//!   issue a session (a new user is created only for a number that may sign
//!   up, and must give a name).
//! - `POST /v1/sessions/refresh`: rotate a refresh token.
//!
//! The handlers only parse, call the shared domain and map its answer to
//! the API's stable error shape. Codes, tokens, phone numbers and bodies are
//! never logged. No idempotency key: a code works once, so a retried verify
//! is refused `otp_invalid` and the client starts again; a retried refresh
//! is reuse, which revokes the family (05 §4).
//!
//! Every request is first counted against its client address and step
//! (`crate::limits::SignInLimits`), before its body is read.

use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_shared::{
    db::auth::{self, Enrollment, OtpRequest, Session, SignInRefusal},
    domain::auth::{AuthKey, DeviceKey, OTP_VALID_FOR, OtpCode, display_name},
};
use scanpay_types::PhoneE164;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    client::{TrustedProxies, client_address},
    error::{self, invalid_request, refuse, unauthenticated},
    limits::{SignInLimits, SignInStep},
};

/// Sign-in bodies are small; anything larger is refused before parsing.
const BODY_LIMIT: usize = 16 * 1024;

pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<(), CodeNotSent>> + Send + 'a>>;

#[derive(Debug)]
pub struct CodeNotSent;

/// Delivers a code to a phone. The only sender is Africa's Talking by SMS,
/// sandbox or live (`crate::sms`).
pub trait CodeSender: Send + Sync {
    fn send<'a>(&'a self, phone: &'a PhoneE164, code: &'a OtpCode) -> SendFuture<'a>;

    /// Texts a manager that an offline sale waits for them and a till can't
    /// close until it is decided (slice 2f).
    fn alert<'a>(&'a self, phone: &'a PhoneE164) -> SendFuture<'a>;

    /// Texts a number that ScanPay staff moved an account from it, or to it,
    /// or that they moved the account of someone in its holder's business
    /// (slice S).
    fn number_moved<'a>(&'a self, phone: &'a PhoneE164, which: MovedNumber) -> SendFuture<'a>;
}

/// Who is texted about a moved account: its two numbers, and the other
/// Owners of the businesses its person belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovedNumber {
    Old,
    New,
    CoOwner,
}

/// How codes reach people (decided 17 Dec 2026).
#[derive(Clone)]
pub enum OtpDelivery {
    /// No sender: `POST /v1/auth/otp` answers 503 and stores nothing.
    Unavailable,
    /// `SCANPAY_ENV=local` only (checked by config): every code is this one,
    /// and nothing is sent.
    LocalFixed(OtpCode),
    /// A new random code for each challenge, delivered by this sender.
    Sender(Arc<dyn CodeSender>),
}

#[derive(Clone)]
pub struct SignInState {
    pub pool: PgPool,
    pub key: AuthKey,
    pub delivery: OtpDelivery,
    pub limits: SignInLimits,
    pub trusted_proxies: TrustedProxies,
}

impl SignInState {
    /// Counts this request against its client's address.
    fn admit(
        &self,
        headers: &HeaderMap,
        step: SignInStep,
        peer: SocketAddr,
    ) -> Result<(), Box<Response>> {
        let address =
            client_address(Some(peer), headers, &self.trusted_proxies).unwrap_or_else(|| peer.ip());
        self.limits.admit(headers, step, address)
    }
}

pub fn routes(state: SignInState) -> Router {
    Router::new()
        .route("/v1/auth/otp", post(request_otp))
        .route("/v1/auth/otp/verify", post(verify_otp))
        .route("/v1/sessions/refresh", post(refresh))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

#[derive(Deserialize)]
struct OtpBody {
    phone: String,
}

async fn request_otp(
    State(state): State<SignInState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<OtpBody>, JsonRejection>,
) -> Response {
    if let Err(response) = state.admit(&headers, SignInStep::RequestCode, peer) {
        return *response;
    }
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(phone) = PhoneE164::parse(&body.phone) else {
        return invalid_phone(&headers);
    };
    let code = match &state.delivery {
        OtpDelivery::Unavailable => {
            return refuse(
                &headers,
                StatusCode::SERVICE_UNAVAILABLE,
                "otp_unavailable",
                "sign-in codes can't be sent yet",
            );
        }
        OtpDelivery::LocalFixed(code) => code.clone(),
        OtpDelivery::Sender(_) => OtpCode::generate(),
    };
    match auth::request_otp(&state.pool, &state.key, &phone, &code).await {
        Ok(OtpRequest::Issued {
            challenge_id,
            deliver,
        }) => {
            if let OtpDelivery::Sender(sender) = &state.delivery
                && deliver
            {
                send_later(sender.clone(), phone, code);
            }
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "challenge_id": challenge_id,
                    "expires_in": OTP_VALID_FOR.as_secs(),
                })),
            )
                .into_response()
        }
        Ok(OtpRequest::Cooldown) => with_retry_after(
            refuse(
                &headers,
                StatusCode::TOO_MANY_REQUESTS,
                "otp_cooldown",
                "a code was sent less than a minute ago",
            ),
            60,
        ),
        Ok(OtpRequest::RateLimited) => with_retry_after(
            refuse(
                &headers,
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many codes for this number; try again later",
            ),
            3600,
        ),
        Err(err) => internal(&headers, &err),
    }
}

#[derive(Deserialize)]
struct VerifyBody {
    challenge_id: String,
    phone: String,
    code: String,
    device: DeviceBody,
    display_name: Option<String>,
}

/// Base64 (standard alphabet): the SPKI DER public key, and the DER
/// signature of `scanpay-enroll-v1:<challenge_id>`.
#[derive(Deserialize)]
struct DeviceBody {
    public_key: String,
    proof: String,
}

async fn verify_otp(
    State(state): State<SignInState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<VerifyBody>, JsonRejection>,
) -> Response {
    if let Err(response) = state.admit(&headers, SignInStep::VerifyCode, peer) {
        return *response;
    }
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(phone) = PhoneE164::parse(&body.phone) else {
        return invalid_phone(&headers);
    };
    let (Ok(challenge_id), Ok(code), Ok(public_key), Ok(proof), Ok(name)) = (
        body.challenge_id.parse::<Uuid>(),
        body.code.parse::<OtpCode>(),
        STANDARD.decode(&body.device.public_key),
        STANDARD.decode(&body.device.proof),
        display_name(body.display_name.as_deref()),
    ) else {
        return invalid_request(&headers);
    };
    let Ok(device_key) = DeviceKey::from_spki_der(&public_key) else {
        return refusal(&headers, SignInRefusal::DeviceKeyInvalid);
    };
    let enrollment = Enrollment {
        challenge_id,
        phone: &phone,
        code: &code,
        device_key: &device_key,
        proof: &proof,
        display_name: name,
    };
    match auth::verify_otp_and_enroll(&state.pool, &state.key, &enrollment).await {
        Ok(Ok(session)) => tokens(&session, Some(session.new_user)),
        Ok(Err(refused)) => refusal(&headers, refused),
        Err(err) => internal(&headers, &err),
    }
}

#[derive(Deserialize)]
struct RefreshBody {
    refresh_token: String,
}

async fn refresh(
    State(state): State<SignInState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<RefreshBody>, JsonRejection>,
) -> Response {
    if let Err(response) = state.admit(&headers, SignInStep::Refresh, peer) {
        return *response;
    }
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    // Refresh tokens have the access-token shape; a malformed one can't exist.
    if body
        .refresh_token
        .parse::<scanpay_tx::AccessToken>()
        .is_err()
    {
        return unauthenticated(&headers);
    }
    match auth::refresh_session(&state.pool, &body.refresh_token).await {
        Ok(Some(session)) => tokens(&session, None),
        Ok(None) => unauthenticated(&headers),
        Err(err) => internal(&headers, &err),
    }
}

/// 200 with the session's tokens, never cached. A session bound to an
/// organization (R-01) also names it.
pub(crate) fn tokens(session: &Session, new_user: Option<bool>) -> Response {
    let mut body = json!({
        "user_id": session.user_id,
        "access_token": session.access_token,
        "access_expires_in": session.access_expires_in,
        "refresh_token": session.refresh_token,
        "refresh_expires_in": session.refresh_expires_in,
    });
    if let Some(organization_id) = session.organization_id {
        body["organization_id"] = Value::String(organization_id.to_string());
    }
    if let Some(new_user) = new_user {
        body["new_user"] = Value::Bool(new_user);
    }
    let mut response = (StatusCode::OK, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn refusal(headers: &HeaderMap, refused: SignInRefusal) -> Response {
    let (status, message) = match refused {
        SignInRefusal::OtpInvalid => (
            StatusCode::UNAUTHORIZED,
            "the code is wrong or no longer valid",
        ),
        SignInRefusal::OtpLocked => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong codes; request a new one",
        ),
        SignInRefusal::DeviceKeyInvalid => (
            StatusCode::BAD_REQUEST,
            "the device key or its proof is not valid",
        ),
        SignInRefusal::AccountUnavailable => (StatusCode::FORBIDDEN, "this account can't sign in"),
        SignInRefusal::DisplayNameRequired => (
            StatusCode::BAD_REQUEST,
            "a new account needs a display name; send the same code with one",
        ),
    };
    refuse(headers, status, refused.code(), message)
}

fn invalid_phone(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_phone",
        "not a valid phone number",
    )
}

/// 500, logged by SQLSTATE only.
fn internal(headers: &HeaderMap, err: &sqlx::Error) -> Response {
    error::internal(headers, err, "sign-in request")
}

/// Sends the code in its own task, so the answer never waits on, or reveals,
/// whether a code is sent. The sender logs a failure (`crate::sms`, with no
/// phone or code); the person asks again once the cooldown has passed. A
/// shutdown may drop it, with the same remedy.
fn send_later(sender: Arc<dyn CodeSender>, phone: PhoneE164, code: OtpCode) {
    tokio::spawn(async move {
        let _ = sender.send(&phone, &code).await;
    });
}

fn with_retry_after(mut response: Response, seconds: u32) -> Response {
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        body::Body,
        http::{Request, Response, StatusCode},
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    use http_body_util::BodyExt;
    use p256::{
        ecdsa::{Signature, SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };
    use scanpay_shared::domain::auth::{AuthKey, OtpCode, enrollment_message};
    use scanpay_tx::{AccessToken, authenticate, testing};
    use scanpay_types::PhoneE164;
    use serde_json::{Value, json};
    use sqlx::{Connection, PgPool, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_sign_in_test"))
            .await
            .clone()
    }

    /// Records every code it is asked to send.
    #[derive(Default)]
    struct Captured(Mutex<Vec<(String, String)>>);

    impl CodeSender for Captured {
        fn send<'a>(&'a self, phone: &'a PhoneE164, code: &'a OtpCode) -> SendFuture<'a> {
            self.0
                .lock()
                .unwrap()
                .push((phone.as_str().to_owned(), code.as_str().to_owned()));
            Box::pin(async { Ok(()) })
        }

        fn alert<'a>(&'a self, _: &'a PhoneE164) -> SendFuture<'a> {
            unreachable!("sign-in alerts nobody")
        }

        fn number_moved<'a>(&'a self, _: &'a PhoneE164, _: MovedNumber) -> SendFuture<'a> {
            unreachable!("sign-in moves no number")
        }
    }

    impl Captured {
        /// The latest code sent to `phone`. Codes are sent after the answer,
        /// so this waits for one, up to five seconds.
        async fn code_for(&self, phone: &str) -> String {
            for _ in 0..100 {
                if let Some(code) = self.latest(phone) {
                    return code;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("no code was sent");
        }

        fn latest(&self, phone: &str) -> Option<String> {
            let sent = self.0.lock().unwrap();
            sent.iter()
                .rev()
                .find(|(p, _)| p == phone)
                .map(|(_, code)| code.clone())
        }
    }

    /// Fails every send, as Africa's Talking refusing would.
    struct Failing;

    impl CodeSender for Failing {
        fn send<'a>(&'a self, _: &'a PhoneE164, _: &'a OtpCode) -> SendFuture<'a> {
            Box::pin(async { Err(CodeNotSent) })
        }

        fn alert<'a>(&'a self, _: &'a PhoneE164) -> SendFuture<'a> {
            Box::pin(async { Err(CodeNotSent) })
        }

        fn number_moved<'a>(&'a self, _: &'a PhoneE164, _: MovedNumber) -> SendFuture<'a> {
            Box::pin(async { Err(CodeNotSent) })
        }
    }

    struct Api {
        router: Router,
        pool: PgPool,
        sent: Arc<Captured>,
    }

    async fn api_with(delivery: impl FnOnce(Arc<Captured>) -> OtpDelivery) -> Api {
        let pool = testing::app_pool(&options().await, 2).await;
        let sent = Arc::new(Captured::default());
        let state = SignInState {
            pool: pool.clone(),
            key: AuthKey::new(&[5; 32]).unwrap(),
            delivery: delivery(sent.clone()),
            limits: SignInLimits::unlimited(),
            trusted_proxies: TrustedProxies::default(),
        };
        Api {
            router: crate::app(routes(state)).layer(axum::extract::connect_info::MockConnectInfo(
                SocketAddr::from(([10, 6, 0, 1], 4000)),
            )),
            pool,
            sent,
        }
    }

    async fn api() -> Api {
        api_with(|sent| OtpDelivery::Sender(sent)).await
    }

    fn phone(n: u32) -> String {
        format!("+2609710{n:05}")
    }

    /// Lets phone `n` sign up: a pending invitation to it (closed sign-up).
    async fn invite(n: u32) {
        testing::seed_invitation(&options().await, &phone(n)).await;
    }

    async fn post(router: &Router, uri: &str, body: Value) -> Response<Body> {
        router
            .clone()
            .oneshot(
                Request::post(uri)
                    .header("content-type", "application/json")
                    .header("x-request-id", "req-sign-in")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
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
        assert_eq!(body["request_id"], "req-sign-in", "{body}");
        assert!(body["message"].is_string(), "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    struct Device(SigningKey);

    impl Device {
        fn new(seed: u8) -> Self {
            Self(SigningKey::from_slice(&[seed; 32]).unwrap())
        }

        fn json(&self, challenge: &str) -> Value {
            let key = self.0.verifying_key().to_public_key_der().unwrap();
            let signature: Signature = self.0.sign(&enrollment_message(challenge.parse().unwrap()));
            json!({
                "public_key": STANDARD.encode(key.as_bytes()),
                "proof": STANDARD.encode(signature.to_der().as_bytes()),
            })
        }
    }

    async fn challenge(api: &Api, phone: &str) -> String {
        let response = post(&api.router, "/v1/auth/otp", json!({ "phone": phone })).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = json_body(response).await;
        assert_eq!(body["expires_in"], 300);
        body["challenge_id"].as_str().unwrap().to_owned()
    }

    async fn verify(
        api: &Api,
        phone: &str,
        challenge: &str,
        code: &str,
        device: &Device,
    ) -> Response<Body> {
        post(
            &api.router,
            "/v1/auth/otp/verify",
            json!({
                "challenge_id": challenge,
                "phone": phone,
                "code": code,
                "device": device.json(challenge),
                "display_name": "Chanda Phiri",
            }),
        )
        .await
    }

    async fn signed_in(api: &Api, n: u32) -> Value {
        invite(n).await;
        let phone = phone(n);
        let challenge = challenge(api, &phone).await;
        let code = api.sent.code_for(&phone).await;
        let response = verify(api, &phone, &challenge, &code, &Device::new(n as u8)).await;
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await
    }

    // POST /v1/auth/otp ------------------------------------------------------

    #[tokio::test]
    async fn requesting_a_code_sends_it_and_returns_the_challenge() {
        let api = api().await;
        invite(1).await;
        let challenge = challenge(&api, &phone(1)).await;
        assert!(challenge.parse::<Uuid>().is_ok());
        assert_eq!(api.sent.code_for(&phone(1)).await.len(), 6);
    }

    #[tokio::test]
    async fn usr_01_an_unknown_number_gets_the_same_answer_and_no_code() {
        let api = api().await;
        let challenge = challenge(&api, &phone(20)).await;
        assert!(challenge.parse::<Uuid>().is_ok());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(api.sent.latest(&phone(20)).is_none(), "nothing is sent");

        let response = post(&api.router, "/v1/auth/otp", json!({ "phone": phone(20) })).await;
        assert_eq!(
            refusal(response, StatusCode::TOO_MANY_REQUESTS).await,
            "otp_cooldown",
            "limits apply to every number alike"
        );
    }

    #[tokio::test]
    async fn usr_01_an_unknown_number_cannot_become_a_user() {
        let api = api_with(|_| OtpDelivery::LocalFixed("246810".parse().unwrap())).await;
        let challenge = challenge(&api, &phone(21)).await;
        let response = verify(&api, &phone(21), &challenge, "246810", &Device::new(21)).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "otp_invalid"
        );
    }

    #[tokio::test]
    async fn a_failed_send_answers_the_same_202() {
        let api = api_with(|_| OtpDelivery::Sender(Arc::new(Failing))).await;
        invite(22).await;
        challenge(&api, &phone(22)).await;
    }

    #[tokio::test]
    async fn usr_01_a_new_user_without_a_name_is_400_display_name_required_and_keeps_the_code() {
        let api = api().await;
        invite(23).await;
        let phone = phone(23);
        let challenge = challenge(&api, &phone).await;
        let code = api.sent.code_for(&phone).await;
        let device = Device::new(23);
        let response = post(
            &api.router,
            "/v1/auth/otp/verify",
            json!({
                "challenge_id": challenge,
                "phone": phone,
                "code": code,
                "device": device.json(&challenge),
            }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "display_name_required"
        );
        let response = verify(&api, &phone, &challenge, &code, &device).await;
        assert_eq!(response.status(), StatusCode::OK, "the same code works");
        assert_eq!(json_body(response).await["new_user"], true);
    }

    #[tokio::test]
    async fn a_second_code_within_a_minute_is_429_otp_cooldown() {
        let api = api().await;
        challenge(&api, &phone(2)).await;
        let response = post(&api.router, "/v1/auth/otp", json!({ "phone": phone(2) })).await;
        assert_eq!(response.headers()["retry-after"], "60");
        assert_eq!(
            refusal(response, StatusCode::TOO_MANY_REQUESTS).await,
            "otp_cooldown"
        );
    }

    #[tokio::test]
    async fn a_malformed_phone_or_body_is_400() {
        let api = api().await;
        let response = post(&api.router, "/v1/auth/otp", json!({ "phone": "0971" })).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_phone"
        );
        let response = post(&api.router, "/v1/auth/otp", json!({ "number": phone(3) })).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn without_a_sender_codes_are_503_and_nothing_is_stored() {
        let api = api_with(|_| OtpDelivery::Unavailable).await;
        let response = post(&api.router, "/v1/auth/otp", json!({ "phone": phone(4) })).await;
        assert_eq!(
            refusal(response, StatusCode::SERVICE_UNAVAILABLE).await,
            "otp_unavailable"
        );

        let sending = api_with(|sent| OtpDelivery::Sender(sent)).await;
        challenge(&sending, &phone(4)).await; // no cooldown: nothing was stored
    }

    #[tokio::test]
    async fn the_local_fixed_code_is_never_sent_and_signs_in() {
        let api = api_with(|_| OtpDelivery::LocalFixed("246810".parse().unwrap())).await;
        invite(5).await;
        let challenge = challenge(&api, &phone(5)).await;
        assert!(api.sent.0.lock().unwrap().is_empty());
        let response = verify(&api, &phone(5), &challenge, "246810", &Device::new(5)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    // POST /v1/auth/otp/verify -----------------------------------------------

    #[tokio::test]
    async fn verifying_issues_a_session_that_authenticates_and_is_never_cached() {
        let api = api().await;
        invite(6).await;
        let phone = phone(6);
        let challenge = challenge(&api, &phone).await;
        let code = api.sent.code_for(&phone).await;
        let response = verify(&api, &phone, &challenge, &code, &Device::new(6)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = json_body(response).await;
        assert_eq!(body["new_user"], true);
        assert_eq!(body["access_expires_in"], 900);
        assert_eq!(body["refresh_expires_in"], 2_592_000);
        let token: AccessToken = body["access_token"].as_str().unwrap().parse().unwrap();
        let user = authenticate(&api.pool, &token).await.unwrap().unwrap();
        assert_eq!(
            user.user_id().to_string(),
            body["user_id"].as_str().unwrap()
        );
    }

    #[tokio::test]
    async fn a_wrong_code_is_401_otp_invalid_and_the_fifth_is_otp_locked() {
        let api = api().await;
        let phone = phone(7);
        let challenge = challenge(&api, &phone).await;
        let device = Device::new(7);
        for _ in 0..4 {
            let response = verify(&api, &phone, &challenge, "000000", &device).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "otp_invalid"
            );
        }
        let response = verify(&api, &phone, &challenge, "000000", &device).await;
        assert_eq!(
            refusal(response, StatusCode::TOO_MANY_REQUESTS).await,
            "otp_locked"
        );
    }

    #[tokio::test]
    async fn a_proof_from_another_key_is_400_device_key_invalid() {
        let api = api().await;
        invite(8).await;
        let phone = phone(8);
        let challenge = challenge(&api, &phone).await;
        let code = api.sent.code_for(&phone).await;
        let mut device = Device::new(8).json(&challenge);
        device["proof"] = Device::new(9).json(&challenge)["proof"].clone();
        let response = post(
            &api.router,
            "/v1/auth/otp/verify",
            json!({ "challenge_id": challenge, "phone": phone, "code": code, "device": device }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "device_key_invalid"
        );
    }

    #[tokio::test]
    async fn malformed_verify_fields_are_400_invalid_request() {
        let api = api().await;
        let phone = phone(10);
        let challenge = challenge(&api, &phone).await;
        let good = Device::new(10).json(&challenge);
        for body in [
            json!({ "challenge_id": "x", "phone": phone, "code": "123456", "device": good }),
            json!({ "challenge_id": challenge, "phone": phone, "code": "12", "device": good }),
            json!({ "challenge_id": challenge, "phone": phone, "code": "123456",
                    "device": { "public_key": "%%%", "proof": "AA==" } }),
            json!({ "challenge_id": challenge, "phone": phone, "code": "123456", "device": good,
                    "display_name": "a".repeat(101) }),
        ] {
            let response = post(&api.router, "/v1/auth/otp/verify", body.clone()).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn a_held_user_is_403_account_unavailable() {
        let api = api().await;
        let first = signed_in(&api, 11).await;
        let mut admin = sqlx::PgConnection::connect_with(&options().await)
            .await
            .unwrap();
        sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1::uuid")
            .bind(first["user_id"].as_str().unwrap())
            .execute(&mut admin)
            .await
            .unwrap();
        // The cooldown has to pass before a second code: wind this phone's
        // clock back, and only this phone's, so parallel tests are untouched.
        let phone = phone(11);
        let identifier = AuthKey::new(&[5; 32])
            .unwrap()
            .phone_hash(&PhoneE164::parse(&phone).unwrap());
        sqlx::query(
            "UPDATE shared.otp_challenges SET created_at = created_at - interval '2 minutes', \
             expires_at = expires_at - interval '2 minutes' WHERE identifier_hash = $1",
        )
        .bind(identifier.as_slice())
        .execute(&mut admin)
        .await
        .unwrap();
        api.sent.0.lock().unwrap().clear(); // so the first code isn't read
        let challenge = challenge(&api, &phone).await;
        let code = api.sent.code_for(&phone).await;
        let response = verify(&api, &phone, &challenge, &code, &Device::new(11)).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "account_unavailable"
        );
    }

    // POST /v1/sessions/refresh ----------------------------------------------

    #[tokio::test]
    async fn refreshing_rotates_and_a_replay_is_401_unauthenticated() {
        let api = api().await;
        let first = signed_in(&api, 12).await;
        let response = post(
            &api.router,
            "/v1/sessions/refresh",
            json!({ "refresh_token": first["refresh_token"] }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let second = json_body(response).await;
        assert_ne!(second["refresh_token"], first["refresh_token"]);
        assert_eq!(second["user_id"], first["user_id"]);
        assert!(second.get("new_user").is_none());

        let replay = post(
            &api.router,
            "/v1/sessions/refresh",
            json!({ "refresh_token": first["refresh_token"] }),
        )
        .await;
        assert_eq!(
            refusal(replay, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }

    #[tokio::test]
    async fn a_malformed_refresh_token_is_401_unauthenticated() {
        let api = api().await;
        let response = post(
            &api.router,
            "/v1/sessions/refresh",
            json!({ "refresh_token": "short" }),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
    }
}
