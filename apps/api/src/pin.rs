//! PIN sign-in endpoints (slice 1; ADR-018 decided by Mwapsam 26 Dec 2026,
//! its details 27 Dec 2026):
//!
//! - `POST /v1/me/pin` (the person's own access token, within 15 minutes of
//!   signing in with an SMS code): set or change their PIN.
//! - `POST /v1/devices/{id}/sign-in-list` (no token: the till's signed
//!   challenge): who may sign in at this till.
//! - `POST /v1/cashier-sessions/pin` (no token: the till's signed challenge
//!   and the member's PIN): start a cashier session; answers a cashier
//!   token.
//! - `POST /v1/devices/{id}/pin-unlock` (slice 2 part 3; no token: the
//!   till's signed challenge and a Manager's or Owner's PIN): unlock another
//!   member's locked PIN, with nobody signed in at the till.
//!
//! The till routes, like a challenge asked for without a token, count
//! against the client address (`SignInStep::Till`). A PIN, challenges,
//! signatures, names and bodies are never logged.

use axum::{
    Json, Router,
    extract::{ConnectInfo, Path, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_retail::db::Decider;
use scanpay_shared::{
    db::pin::{self, PinAttempt, PinCheck, PinSignIn, PinUnlock, UnlockAttempt},
    domain::pin::{Pin, PinPepper},
};
use scanpay_tx::{Cashier, CommandError, Completed, Outcome, SignedIn, Terminal};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::{Reader, signed_in},
    client::client_address,
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::SignInStep,
    pos::{PosState, command_response, missing_key, refusal},
};

pub fn routes() -> Router<PosState> {
    Router::new()
        .route("/v1/me/pin", post(set_pin))
        .route("/v1/devices/{id}/sign-in-list", post(sign_in_list))
        .route("/v1/cashier-sessions/pin", post(start))
        .route("/v1/devices/{id}/pin-unlock", post(unlock))
}

/// Counts a till's request against its client address.
pub(crate) fn admit_till(
    state: &PosState,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(), Box<Response>> {
    let address =
        client_address(Some(peer), headers, &state.trusted_proxies).unwrap_or_else(|| peer.ip());
    state.till_limits.admit(headers, SignInStep::Till, address)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn invalid_pin(headers: &HeaderMap) -> Response {
    refuse(
        headers,
        StatusCode::BAD_REQUEST,
        "invalid_pin",
        "a PIN is exactly 4 digits",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinBody {
    pin: String,
}

async fn set_pin(
    State(state): State<PosState>,
    headers: HeaderMap,
    body: Result<Json<PinBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "set_pin";
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(pin) = body.pin.parse::<Pin>() else {
        return invalid_pin(&headers);
    };
    let result = pin::set_pin(
        &state.pool,
        &signed_in,
        key,
        request_id(&headers),
        &pin,
        &state.pepper,
        &state.key,
    )
    .await;
    command_response(&headers, COMMAND, result, |result| {
        (StatusCode::OK, Json(result)).into_response()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListBody {
    challenge: String,
    signature: String,
}

async fn sign_in_list(
    State(state): State<PosState>,
    // Always present: the server is built with connect info (main.rs).
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(device_id): Path<Uuid>,
    body: Result<Json<ListBody>, JsonRejection>,
) -> Response {
    if let Err(response) = admit_till(&state, &headers, peer) {
        return *response;
    }
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(signature) = STANDARD.decode(&body.signature) else {
        return invalid_request(&headers);
    };
    match pin::sign_in_list(
        &state.pool,
        &state.key,
        device_id,
        &body.challenge,
        &signature,
    )
    .await
    {
        Ok(members) => {
            no_store((StatusCode::OK, Json(json!({ "members": members }))).into_response())
        }
        Err(CommandError::Refused(code)) => {
            info!(refusal = code, "sign_in_list refused");
            refusal(&headers, code)
        }
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "sign_in_list"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            error!("sign_in_list: unexpected error");
            refusal(&headers, "internal_error")
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    device_id: Uuid,
    challenge: String,
    signature: String,
    user_id: Uuid,
    pin: String,
}

async fn start(
    State(state): State<PosState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<StartBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "start_pin_session";
    if let Err(response) = admit_till(&state, &headers, peer) {
        return *response;
    }
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(signature) = STANDARD.decode(&body.signature) else {
        return invalid_request(&headers);
    };
    let Ok(pin) = body.pin.parse::<Pin>() else {
        return invalid_pin(&headers);
    };
    let attempt = PinAttempt {
        device_id: body.device_id,
        challenge: &body.challenge,
        signature: &signature,
        user_id: body.user_id,
        pin: &pin,
    };
    let started = pin::start_pin_session(
        &state.pool,
        &state.key,
        &state.pepper,
        key,
        request_id(&headers),
        &attempt,
    )
    .await;
    let (result, token) = match started {
        Ok(PinSignIn::Started(started)) => (Ok(started.completed), started.token),
        Ok(PinSignIn::Paused { retry_after }) => {
            warn!(target: "security", command_key = COMMAND, refusal = "pin_rate_limited");
            let mut response = refusal(&headers, "pin_rate_limited");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry_after.max(1)));
            return response;
        }
        Err(err) => (Err(err), None),
    };
    if let Err(CommandError::Refused(code @ ("pin_invalid" | "pin_locked"))) = &result {
        warn!(target: "security", command_key = COMMAND, refusal = *code);
    }
    if let Ok(Completed {
        outcome: Outcome::Refused(code),
        ..
    }) = &result
        && code.starts_with("challenge_")
    {
        warn!(target: "security", command_key = COMMAND, refusal = code.as_str());
    }
    // The body carries a credential.
    no_store(command_response(&headers, COMMAND, result, |mut result| {
        if let Some(token) = &token {
            result["cashier_token"] = json!(token.as_str());
        }
        (StatusCode::CREATED, Json(result)).into_response()
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnlockBody {
    challenge: String,
    signature: String,
    /// Whose locked PIN.
    user_id: Uuid,
    approver: ApproverBody,
}

/// Slice 2 part 3: a Manager or Owner unlocks another member's PIN at a
/// connected till, with nobody signed in there.
async fn unlock(
    State(state): State<PosState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(device_id): Path<Uuid>,
    body: Result<Json<UnlockBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "unlock_pin";
    if let Err(response) = admit_till(&state, &headers, peer) {
        return *response;
    }
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Ok(signature) = STANDARD.decode(&body.signature) else {
        return invalid_request(&headers);
    };
    let Ok(pin) = body.approver.pin.parse::<Pin>() else {
        return invalid_pin(&headers);
    };
    let attempt = UnlockAttempt {
        device_id,
        challenge: &body.challenge,
        signature: &signature,
        approver_user_id: body.approver.user_id,
        pin: &pin,
        locked_user_id: body.user_id,
    };
    let result = match pin::unlock_pin(
        &state.pool,
        &state.key,
        &state.pepper,
        key,
        request_id(&headers),
        &attempt,
    )
    .await
    {
        Ok(PinUnlock::Done(completed)) => Ok(completed),
        Ok(PinUnlock::Paused { retry_after }) => {
            warn!(target: "security", command_key = COMMAND, refusal = "pin_rate_limited");
            let mut response = refusal(&headers, "pin_rate_limited");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry_after.max(1)));
            return response;
        }
        Err(err) => Err(err),
    };
    if let Err(CommandError::Refused(code @ ("pin_invalid" | "pin_locked"))) = &result {
        warn!(target: "security", command_key = COMMAND, refusal = *code);
    }
    no_store(command_response(&headers, COMMAND, result, |result| {
        (StatusCode::OK, Json(result)).into_response()
    }))
}

/// A member's `{user_id, pin}` sent with a command at a till where a cashier
/// is signed in (slice 2; ADR-018): another member's PIN authorizes that one
/// command, run as them. Never logged.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApproverBody {
    pub(crate) user_id: Uuid,
    pub(crate) pin: String,
}

/// Checks `approver`'s PIN on `cashier`'s till for `command`, counted as a
/// PIN sign-in is. The [`Terminal`] to run the command with, or the answer:
/// `invalid_pin`, `pin_rate_limited` (with `Retry-After`), or the check's
/// refusal through the caller's `refusal`, which maps every PIN code.
pub(crate) async fn approver_at_till(
    pool: &sqlx::PgPool,
    pepper: &PinPepper,
    cashier: &Cashier,
    approver: &ApproverBody,
    headers: &HeaderMap,
    command: &'static str,
    refusal: fn(&HeaderMap, &str) -> Response,
) -> Result<Terminal, Box<Response>> {
    let Ok(pin) = approver.pin.parse::<Pin>() else {
        return Err(Box::new(invalid_pin(headers)));
    };
    match pin::check_at_till(pool, pepper, cashier, approver.user_id, &pin).await {
        Ok(PinCheck::Checked(at_till)) => Ok(at_till),
        Ok(PinCheck::Paused { retry_after }) => {
            warn!(target: "security", command_key = command, refusal = "pin_rate_limited");
            let mut response = refusal(headers, "pin_rate_limited");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(retry_after.max(1)));
            Err(Box::new(response))
        }
        Err(CommandError::Refused(code)) => {
            if matches!(code, "pin_invalid" | "pin_locked") {
                warn!(target: "security", command_key = command, refusal = code);
            }
            info!(command_key = command, refusal = code);
            Err(Box::new(refusal(headers, code)))
        }
        Err(CommandError::Database(err)) => Err(Box::new(error::internal(headers, &err, command))),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            Err(Box::new(unauthenticated(headers)))
        }
    }
}

/// Who decides something only a manager may: the holder of their own token,
/// or the member whose PIN was just checked at the till.
pub(crate) enum Deciding {
    Member(SignedIn),
    AtTill(Terminal),
}

impl Deciding {
    pub(crate) fn decider(&self) -> Decider<'_> {
        match self {
            Self::Member(member) => member.into(),
            Self::AtTill(at_till) => at_till.into(),
        }
    }
}

/// Who `caller` decides `command` as: themselves with their own token, which
/// takes no `approver`, or at a till the `approver`, whom a cashier token
/// must send ([`approver_at_till`]).
pub(crate) async fn deciding(
    pool: &sqlx::PgPool,
    pepper: &PinPepper,
    caller: Reader,
    approver: Option<&ApproverBody>,
    headers: &HeaderMap,
    command: &'static str,
    refusal: fn(&HeaderMap, &str) -> Response,
) -> Result<Deciding, Box<Response>> {
    match (caller, approver) {
        (Reader::Member(member), None) => Ok(Deciding::Member(member)),
        (Reader::Terminal(cashier), Some(approver)) => {
            approver_at_till(pool, pepper, &cashier, approver, headers, command, refusal)
                .await
                .map(Deciding::AtTill)
        }
        _ => Err(Box::new(invalid_request(headers))),
    }
}

/// The key a route checks an `approver`'s PIN with, as an extension. Never
/// logged.
#[derive(Clone)]
pub(crate) struct Pepper(pub(crate) PinPepper);

/// Who acts on something at a till: the cashier signed in there, or an Owner
/// or Manager clearing a disconnected till from elsewhere (slice 2c).
pub(crate) enum Acting {
    Cashier(Cashier),
    Elsewhere(Deciding),
}

/// A cashier token without an `approver` acts at its own till; anything else
/// is as for [`deciding`].
pub(crate) async fn acting(
    pool: &sqlx::PgPool,
    pepper: &PinPepper,
    caller: Reader,
    approver: Option<&ApproverBody>,
    headers: &HeaderMap,
    command: &'static str,
    refusal: fn(&HeaderMap, &str) -> Response,
) -> Result<Acting, Box<Response>> {
    match (caller, approver) {
        (Reader::Terminal(cashier), None) => Ok(Acting::Cashier(cashier)),
        (caller, approver) => deciding(pool, pepper, caller, approver, headers, command, refusal)
            .await
            .map(Acting::Elsewhere),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{
        Router,
        body::Body,
        extract::connect_info::MockConnectInfo,
        http::{Request, Response, StatusCode},
    };
    use http_body_util::BodyExt;
    use p256::{
        ecdsa::{DerSignature, SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };
    use scanpay_shared::domain::{auth::AuthKey, cashier::CashierChallenge, pin::PinPepper};
    use scanpay_tx::testing::{self, SeededUser};
    use scanpay_types::OrganizationId;
    use serde_json::{Value, json};
    use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
    use tokio::sync::OnceCell;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        client::TrustedProxies,
        limits::{Limits, SignInLimits},
        pos,
    };

    static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

    async fn options() -> PgConnectOptions {
        PREPARED
            .get_or_init(|| testing::database("scanpay_api_pin_test"))
            .await
            .clone()
    }

    async fn router() -> Router {
        let state = PosState {
            pool: testing::app_pool(&options().await, 2).await,
            key: AuthKey::new(&[7; 32]).unwrap(),
            limits: Limits::unlimited(),
            pepper: PinPepper::new(&[8; 32]).unwrap(),
            till_limits: SignInLimits::unlimited(),
            trusted_proxies: TrustedProxies::default(),
            delivery: crate::sign_in::OtpDelivery::Unavailable,
        };
        crate::app(pos::routes(state))
            .layer(MockConnectInfo(SocketAddr::from(([10, 9, 0, 1], 4000))))
    }

    async fn user(n: u32) -> SeededUser {
        testing::seed_user(&options().await, n).await
    }

    async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
        let seeded = user(n).await;
        testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
        seeded
    }

    fn key(n: u32) -> String {
        format!("0193b3a0-0000-7000-8000-{n:012}")
    }

    struct Shop {
        org: OrganizationId,
        device: Uuid,
        signing: SigningKey,
    }

    async fn shop(owner: &SeededUser, seed: u8) -> Shop {
        let options = options().await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        let till = testing::seed_till(&options, org).await;
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = signing.verifying_key().to_public_key_der().unwrap();
        let device = testing::seed_device(&options, org, till, spki.as_bytes()).await;
        Shop {
            org,
            device,
            signing,
        }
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
            .header("x-request-id", "req-pin")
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

    async fn code(response: Response<Body>, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        let body = json_body(response).await;
        assert_eq!(body["request_id"], "req-pin", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn set(router: &Router, who: &SeededUser, n: u32, pin: &str) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/me/pin",
            Some(&who.bearer),
            Some(&key(n)),
            Some(json!({ "pin": pin })),
        )
        .await
    }

    /// A challenge asked for with no token, signed by the shop's terminal.
    async fn signed(router: &Router, shop: &Shop) -> (String, String) {
        let response = send(
            router,
            "POST",
            &format!("/v1/devices/{}/challenges", shop.device),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let challenge = json_body(response).await["challenge"]
            .as_str()
            .unwrap()
            .to_owned();
        let signature: DerSignature = shop
            .signing
            .sign(&CashierChallenge::signed_message(&challenge));
        (challenge, STANDARD.encode(signature.as_bytes()))
    }

    async fn list(router: &Router, shop: &Shop) -> Response<Body> {
        let (challenge, signature) = signed(router, shop).await;
        send(
            router,
            "POST",
            &format!("/v1/devices/{}/sign-in-list", shop.device),
            None,
            None,
            Some(json!({ "challenge": challenge, "signature": signature })),
        )
        .await
    }

    async fn start_body(router: &Router, shop: &Shop, user_id: Uuid, pin: &str) -> Value {
        let (challenge, signature) = signed(router, shop).await;
        json!({
            "device_id": shop.device,
            "challenge": challenge,
            "signature": signature,
            "user_id": user_id,
            "pin": pin,
        })
    }

    async fn start(router: &Router, n: u32, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/cashier-sessions/pin",
            None,
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    // POST /v1/me/pin --------------------------------------------------------

    #[tokio::test]
    async fn adr_018_a_person_sets_their_pin_and_a_retry_replays() {
        let router = router().await;
        let person = user(1).await;
        let response = set(&router, &person, 1, "2580").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(json_body(response).await["pin_set_at"].is_string());
        assert_eq!(
            set(&router, &person, 1, "2580").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            code(set(&router, &person, 1, "1357").await, StatusCode::CONFLICT).await,
            "idempotency_conflict"
        );
    }

    #[tokio::test]
    async fn adr_018_set_pin_refusals() {
        let router = router().await;
        let person = user(2).await;
        for bad in ["123", "12345", "12a4"] {
            assert_eq!(
                code(set(&router, &person, 2, bad).await, StatusCode::BAD_REQUEST).await,
                "invalid_pin"
            );
        }
        assert_eq!(
            code(
                set(&router, &person, 3, "1234").await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "pin_too_easy"
        );
        let no_key = send(
            &router,
            "POST",
            "/v1/me/pin",
            Some(&person.bearer),
            None,
            Some(json!({ "pin": "2580" })),
        )
        .await;
        assert_eq!(
            code(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let no_token = send(
            &router,
            "POST",
            "/v1/me/pin",
            None,
            Some(&key(4)),
            Some(json!({ "pin": "2580" })),
        )
        .await;
        assert_eq!(
            code(no_token, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );

        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "UPDATE shared.user_sessions SET created_at = created_at - interval '16 minutes' \
             WHERE user_id = $1",
        )
        .bind(person.user_id)
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            code(
                set(&router, &person, 5, "2580").await,
                StatusCode::FORBIDDEN
            )
            .await,
            "fresh_sign_in_required"
        );
    }

    // POST /v1/devices/{id}/sign-in-list --------------------------------------

    #[tokio::test]
    async fn adr_018_a_till_lists_who_may_sign_in_there_and_only_its_own_people() {
        let router = router().await;
        let owner = user(10).await;
        let shop = shop(&owner, 10).await;
        let cashier = member(shop.org, 11, "cashier").await;
        member(shop.org, 12, "viewer").await;
        assert_eq!(
            set(&router, &cashier, 11, "2580").await.status(),
            StatusCode::OK
        );
        let other_owner = user(13).await;
        let other = self::shop(&other_owner, 13).await;

        let response = list(&router, &shop).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let members = json_body(response).await["members"].clone();
        let ids: Vec<&str> = members
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["user_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids.len(),
            2,
            "owner and cashier, never the viewer: {members}"
        );
        assert!(ids.contains(&cashier.user_id.to_string().as_str()));
        assert!(!ids.contains(&other_owner.user_id.to_string().as_str()));
        let row = members
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["user_id"] == cashier.user_id.to_string())
            .unwrap();
        assert_eq!(
            (&row["role_code"], &row["pin_set"], &row["pin_locked"]),
            (&json!("cashier"), &json!(true), &json!(false))
        );

        // Another organization's till, signed by its own key, lists its own.
        let response = list(&router, &other).await;
        let theirs = json_body(response).await["members"].clone();
        assert_eq!(theirs.as_array().unwrap().len(), 1);
        assert_eq!(theirs[0]["user_id"], other_owner.user_id.to_string());
    }

    #[tokio::test]
    async fn adr_018_the_list_refuses_a_bad_signature_and_an_unknown_device() {
        let router = router().await;
        let owner = user(20).await;
        let shop = shop(&owner, 20).await;
        let other = self::shop(&owner, 21).await;
        let (challenge, _) = signed(&router, &shop).await;
        let (_, wrong) = signed(&router, &other).await;
        let bad = send(
            &router,
            "POST",
            &format!("/v1/devices/{}/sign-in-list", shop.device),
            None,
            None,
            Some(json!({ "challenge": challenge, "signature": wrong })),
        )
        .await;
        assert_eq!(
            code(bad, StatusCode::BAD_REQUEST).await,
            "challenge_invalid"
        );
        let nobody = Uuid::now_v7();
        let (challenge, signature) = signed(&router, &shop).await;
        let unknown = send(
            &router,
            "POST",
            &format!("/v1/devices/{nobody}/sign-in-list"),
            None,
            None,
            Some(json!({ "challenge": challenge, "signature": signature })),
        )
        .await;
        assert_eq!(
            code(unknown, StatusCode::FORBIDDEN).await,
            "device_not_bound"
        );
        let malformed = send(
            &router,
            "POST",
            &format!("/v1/devices/{}/sign-in-list", shop.device),
            None,
            None,
            Some(json!({ "challenge": "x" })),
        )
        .await;
        assert_eq!(
            code(malformed, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
    }

    // POST /v1/cashier-sessions/pin ------------------------------------------

    #[tokio::test]
    async fn adr_018_the_right_pin_starts_a_cashier_session_and_a_retry_replays() {
        let router = router().await;
        let owner = user(30).await;
        let shop = shop(&owner, 30).await;
        let cashier = member(shop.org, 31, "cashier").await;
        assert_eq!(
            set(&router, &cashier, 31, "2580").await.status(),
            StatusCode::OK
        );
        let body = start_body(&router, &shop, cashier.user_id, "2580").await;
        let response = start(&router, 32, body.clone()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let started = json_body(response).await;
        let token = started["cashier_token"].as_str().unwrap().to_owned();

        // The token serves POS requests.
        let current = send(
            &router,
            "GET",
            "/v1/till-sessions/current",
            Some(&format!("Bearer {token}")),
            None,
            None,
        )
        .await;
        assert_ne!(current.status(), StatusCode::UNAUTHORIZED);

        let again = json_body(start(&router, 32, body.clone()).await).await;
        assert_eq!(again["cashier_token"], token.as_str());
        let mut other = start_body(&router, &shop, cashier.user_id, "2580").await;
        assert_eq!(
            code(
                start(&router, 32, other.clone()).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        other["challenge"] = body["challenge"].clone();
        other["signature"] = body["signature"].clone();
        assert_eq!(
            code(start(&router, 33, other).await, StatusCode::CONFLICT).await,
            "challenge_used"
        );
    }

    #[tokio::test]
    async fn adr_018_wrong_pins_then_a_lock_and_no_pin_yet() {
        let router = router().await;
        let owner = user(40).await;
        let shop = shop(&owner, 40).await;
        let cashier = member(shop.org, 41, "cashier").await;
        assert_eq!(
            set(&router, &cashier, 41, "2580").await.status(),
            StatusCode::OK
        );
        for n in 0..4 {
            let body = start_body(&router, &shop, cashier.user_id, "1357").await;
            assert_eq!(
                code(start(&router, 42 + n, body).await, StatusCode::UNAUTHORIZED).await,
                "pin_invalid"
            );
        }
        let body = start_body(&router, &shop, cashier.user_id, "1357").await;
        assert_eq!(
            code(start(&router, 46, body).await, StatusCode::FORBIDDEN).await,
            "pin_locked"
        );
        let body = start_body(&router, &shop, owner.user_id, "2580").await;
        assert_eq!(
            code(start(&router, 47, body).await, StatusCode::FORBIDDEN).await,
            "pin_not_set"
        );
        let mut body = start_body(&router, &shop, cashier.user_id, "2580").await;
        body["pin"] = json!("25");
        assert_eq!(
            code(start(&router, 48, body).await, StatusCode::BAD_REQUEST).await,
            "invalid_pin"
        );
        let body = start_body(&router, &shop, cashier.user_id, "2580").await;
        let no_key = send(
            &router,
            "POST",
            "/v1/cashier-sessions/pin",
            None,
            None,
            Some(body),
        )
        .await;
        assert_eq!(
            code(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
    }

    #[tokio::test]
    async fn adr_018_another_organizations_member_or_a_viewer_is_pin_invalid() {
        let router = router().await;
        let owner = user(50).await;
        let shop = shop(&owner, 50).await;
        let viewer = member(shop.org, 51, "viewer").await;
        let elsewhere = user(52).await;
        self::shop(&elsewhere, 52).await;
        for (n, who) in [(55, &viewer), (56, &elsewhere)] {
            assert_eq!(set(&router, who, n, "2580").await.status(), StatusCode::OK);
        }
        for (n, who) in [(53, &viewer), (54, &elsewhere)] {
            let body = start_body(&router, &shop, who.user_id, "2580").await;
            assert_eq!(
                code(start(&router, n, body).await, StatusCode::UNAUTHORIZED).await,
                "pin_invalid"
            );
        }
    }

    #[tokio::test]
    async fn adr_018_ten_wrong_pins_pause_the_till_with_retry_after() {
        let router = router().await;
        let owner = user(60).await;
        let shop = shop(&owner, 60).await;
        let cashier = member(shop.org, 61, "cashier").await;
        assert_eq!(
            set(&router, &cashier, 61, "2580").await.status(),
            StatusCode::OK
        );
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "INSERT INTO shared.pin_failures (device_id, user_id, failed_at) \
             SELECT $1, NULL, clock_timestamp() FROM generate_series(1, 10)",
        )
        .bind(shop.device)
        .execute(&mut conn)
        .await
        .unwrap();
        let body = start_body(&router, &shop, cashier.user_id, "2580").await;
        let response = start(&router, 62, body).await;
        let retry: u32 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((890..=900).contains(&retry), "{retry}");
        assert_eq!(
            code(response, StatusCode::TOO_MANY_REQUESTS).await,
            "pin_rate_limited"
        );
    }

    // POST /v1/devices/{id}/pin-unlock ---------------------------------------

    /// Locks `who`'s PIN with five wrong tries at a till of another shop
    /// device, so the shop's own till isn't paused.
    async fn lock(who: Uuid) {
        let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
        sqlx::query(
            "UPDATE shared.member_pins SET failed_attempts = 5, locked_at = clock_timestamp() \
             WHERE user_id = $1",
        )
        .bind(who)
        .execute(&mut conn)
        .await
        .unwrap();
    }

    async fn unlock_body(router: &Router, shop: &Shop, by: Uuid, pin: &str, whose: Uuid) -> Value {
        let (challenge, signature) = signed(router, shop).await;
        json!({
            "challenge": challenge,
            "signature": signature,
            "user_id": whose,
            "approver": { "user_id": by, "pin": pin },
        })
    }

    async fn unlock(router: &Router, shop: &Shop, n: u32, body: Value) -> Response<Body> {
        send(
            router,
            "POST",
            &format!("/v1/devices/{}/pin-unlock", shop.device),
            None,
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    #[tokio::test]
    async fn slice_2_a_manager_unlocks_a_cashiers_pin_at_a_till_with_nobody_signed_in() {
        let router = router().await;
        let owner = user(70).await;
        let shop = shop(&owner, 70).await;
        let manager = member(shop.org, 71, "manager").await;
        let cashier = member(shop.org, 72, "cashier").await;
        for (n, who, value) in [(71, &manager, "2580"), (72, &cashier, "1470")] {
            assert_eq!(set(&router, who, n, value).await.status(), StatusCode::OK);
        }
        lock(cashier.user_id).await;

        let body = unlock_body(&router, &shop, manager.user_id, "2580", cashier.user_id).await;
        let response = unlock(&router, &shop, 73, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let done = json_body(response).await;
        assert_eq!(done["pin_locked"], false);
        // A lost reply: a new challenge, the PIN typed again, the same key.
        let again = unlock_body(&router, &shop, manager.user_id, "2580", cashier.user_id).await;
        assert_eq!(
            unlock(&router, &shop, 73, again).await.status(),
            StatusCode::OK
        );
        let other = unlock_body(&router, &shop, manager.user_id, "2580", manager.user_id).await;
        assert_eq!(
            code(
                unlock(&router, &shop, 73, other).await,
                StatusCode::CONFLICT
            )
            .await,
            "idempotency_conflict"
        );
        // The cashier signs in again.
        let start = start_body(&router, &shop, cashier.user_id, "1470").await;
        assert_eq!(
            self::start(&router, 74, start).await.status(),
            StatusCode::CREATED
        );
        let body = unlock_body(&router, &shop, manager.user_id, "2580", cashier.user_id).await;
        assert_eq!(
            code(unlock(&router, &shop, 75, body).await, StatusCode::CONFLICT).await,
            "pin_not_locked"
        );
    }

    #[tokio::test]
    async fn slice_2_pin_unlock_refusals() {
        let router = router().await;
        let owner = user(80).await;
        let shop = shop(&owner, 80).await;
        let manager = member(shop.org, 81, "manager").await;
        let cashier = member(shop.org, 82, "cashier").await;
        let elsewhere_owner = user(83).await;
        let elsewhere = self::shop(&elsewhere_owner, 83).await;
        let stranger = member(elsewhere.org, 84, "cashier").await;
        for (n, who, value) in [
            (80, &owner, "3691"),
            (81, &manager, "2580"),
            (82, &cashier, "1470"),
            (84, &stranger, "3570"),
        ] {
            assert_eq!(set(&router, who, n, value).await.status(), StatusCode::OK);
        }
        lock(owner.user_id).await;
        lock(stranger.user_id).await;

        let cases = [
            (
                manager.user_id,
                "1357",
                cashier.user_id,
                StatusCode::UNAUTHORIZED,
                "pin_invalid",
            ),
            (
                manager.user_id,
                "2580",
                owner.user_id,
                StatusCode::FORBIDDEN,
                "not_permitted",
            ),
            (
                cashier.user_id,
                "1470",
                manager.user_id,
                StatusCode::FORBIDDEN,
                "not_permitted",
            ),
            (
                manager.user_id,
                "2580",
                manager.user_id,
                StatusCode::FORBIDDEN,
                "own_pin",
            ),
            (
                manager.user_id,
                "2580",
                stranger.user_id,
                StatusCode::NOT_FOUND,
                "member_not_found",
            ),
        ];
        for (i, (by, value, whose, status, expected)) in cases.into_iter().enumerate() {
            let body = unlock_body(&router, &shop, by, value, whose).await;
            assert_eq!(
                code(unlock(&router, &shop, 85 + i as u32, body).await, status).await,
                expected
            );
        }
        let mut body = unlock_body(&router, &shop, manager.user_id, "2580", cashier.user_id).await;
        body["approver"]["pin"] = json!("25");
        assert_eq!(
            code(
                unlock(&router, &shop, 95, body).await,
                StatusCode::BAD_REQUEST
            )
            .await,
            "invalid_pin"
        );
        let body = unlock_body(&router, &shop, manager.user_id, "2580", cashier.user_id).await;
        let no_key = send(
            &router,
            "POST",
            &format!("/v1/devices/{}/pin-unlock", shop.device),
            None,
            None,
            Some(body),
        )
        .await;
        assert_eq!(
            code(no_key, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        // Another organization's locked member stays locked.
        let locked: bool = sqlx::query_scalar(
            "SELECT locked_at IS NOT NULL FROM shared.member_pins WHERE user_id = $1",
        )
        .bind(stranger.user_id)
        .fetch_one(&mut PgConnection::connect_with(&options().await).await.unwrap())
        .await
        .unwrap();
        assert!(locked);
    }
}
