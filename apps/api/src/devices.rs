//! Device enrollment endpoints (04 §8.0.3–8.0.4; R-06; POS-24; 05 §2):
//!
//! - `POST /v1/device-enrollment-codes`: an administrator issues a 6-digit
//!   code for one till, shown with its branch's connect reference
//!   (`device.manage`; `enrollment_locked` while the branch is paused).
//! - `POST /v1/device-enrollment-codes/check` (slice 2b): a terminal checks a
//!   connect reference and code, with no token, and learns the business and
//!   branch it would connect to; the code is not used.
//! - `POST /v1/devices`: a terminal enrolls with the connect reference and
//!   code, its public key, a signature of both, and its name and kind. No
//!   token: the code is the credential. Wrong tries count per client address
//!   (30 in 15 minutes) and per branch (the fifth in 15 minutes cancels the
//!   branch's codes and pauses new ones for 15 minutes).
//! - `GET /v1/devices` and `DELETE /v1/devices/{id}`: list and revoke
//!   (`device.manage`).
//!
//! Codes, keys, addresses and bodies are never logged.

use std::net::SocketAddr;

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_shared::{
    db::device::{self, Attempt, CodeCheck, Enrollment, NewDevice},
    domain::{
        auth::{AuthKey, DeviceKey},
        device::{ConnectRef, DeviceName, EnrollmentCode, TerminalKind},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    bearer::idempotency_key,
    caller::signed_in,
    client::{TrustedProxies, client_address},
    error::{self, invalid_request, refuse, request_id, unauthenticated},
    limits::Limits,
};

/// A code, a public key and a signature; anything larger is refused.
const BODY_LIMIT: usize = 8 * 1024;

#[derive(Clone)]
pub struct DevicesState {
    pub pool: PgPool,
    pub key: AuthKey,
    pub limits: Limits,
    pub trusted_proxies: TrustedProxies,
}

pub fn routes(state: DevicesState) -> Router {
    Router::new()
        .route("/v1/device-enrollment-codes", post(issue))
        .route("/v1/device-enrollment-codes/check", post(check))
        .route("/v1/devices", post(enroll).get(list))
        .route("/v1/devices/{id}", delete(revoke))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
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
        "till_not_found" => (StatusCode::NOT_FOUND, "no such till here"),
        "device_not_found" => (StatusCode::NOT_FOUND, "no such device here"),
        "already_revoked" => (StatusCode::CONFLICT, "this device is already revoked"),
        "idempotency_conflict" => (
            StatusCode::CONFLICT,
            "this Idempotency-Key was used for a different request",
        ),
        "code_invalid" => (StatusCode::UNAUTHORIZED, "that code isn't valid"),
        "code_used" => (StatusCode::UNAUTHORIZED, "that code has been used"),
        "code_expired" => (
            StatusCode::UNAUTHORIZED,
            "that code has expired; ask for a new one",
        ),
        "device_already_bound" => (StatusCode::CONFLICT, "this device is already enrolled"),
        "device_key_invalid" => (
            StatusCode::BAD_REQUEST,
            "the device key or its proof is not valid",
        ),
        "rate_limited" => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many attempts; try again later",
        ),
        "enrollment_locked" => (
            StatusCode::CONFLICT,
            "too many wrong codes at this branch; change its connect reference or try again in 15 minutes",
        ),
        "device_name_required" => (StatusCode::BAD_REQUEST, "give the device a name"),
        "device_name_too_long" => (
            StatusCode::BAD_REQUEST,
            "a device name is at most 40 characters",
        ),
        "name_has_control_character" => (
            StatusCode::BAD_REQUEST,
            "the name contains a control character",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; try again",
        ),
    };
    let mut response = refuse(headers, status, code, message);
    if matches!(code, "rate_limited" | "enrollment_locked") {
        // At most 15 minutes, the window both limits use.
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("900"));
    }
    response
}

/// Unusually many wrong codes across Scanpay: a security signal, no block.
fn signal_alarm<T>(attempt: &Attempt<T>, command_key: &'static str) {
    if attempt.alarm {
        warn!(target: "security", command_key, alarm = "enrollment_failures_high");
    }
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// A command's result as a response, logged by command and outcome only.
fn command_response(
    headers: &HeaderMap,
    command_key: &'static str,
    result: Result<Completed, CommandError>,
    success: StatusCode,
    body: impl FnOnce(serde_json::Value) -> serde_json::Value,
) -> Response {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(result),
            replayed,
        }) => {
            info!(command_key, outcome = "succeeded", replayed);
            (success, Json(body(result))).into_response()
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueBody {
    till_id: Uuid,
}

async fn issue(
    State(state): State<DevicesState>,
    headers: HeaderMap,
    body: Result<Json<IssueBody>, JsonRejection>,
) -> Response {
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
    let issued = device::issue_device_enrollment_code(
        &state.pool,
        &signed_in,
        key,
        request_id(&headers),
        body.till_id,
        &state.key,
    )
    .await;
    let (result, code) = match issued {
        Ok(issued) => (Ok(issued.completed), issued.code),
        Err(err) => (Err(err), None),
    };
    let mut response = command_response(
        &headers,
        "issue_device_enrollment_code",
        result,
        StatusCode::CREATED,
        |mut result| {
            if let Some(code) = &code {
                result["code"] = json!(code.as_str());
            }
            result
        },
    );
    // The body carries a credential.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckBody {
    connect_ref: String,
    code: String,
}

/// A connect reference and code as typed. Malformed ones match nothing and
/// reach nothing, so they are refused `code_invalid` here, uncounted.
fn parse_code(connect_ref: &str, code: &str) -> Option<(ConnectRef, EnrollmentCode)> {
    Some((connect_ref.parse().ok()?, code.parse().ok()?))
}

async fn check(
    State(state): State<DevicesState>,
    // Always present: the server is built with connect info (main.rs).
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<CheckBody>, JsonRejection>,
) -> Response {
    const COMMAND: &str = "check_enrollment_code";
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let Some((connect_ref, code)) = parse_code(&body.connect_ref, &body.code) else {
        return refusal(&headers, "code_invalid");
    };
    let Some(address) = client_address(Some(peer), &headers, &state.trusted_proxies) else {
        error!("check_enrollment_code: no client address");
        return refusal(&headers, "internal_error");
    };
    match device::check_enrollment_code(&state.pool, &state.key, address, &connect_ref, &code).await
    {
        Ok(attempt) => {
            signal_alarm(&attempt, COMMAND);
            match attempt.outcome {
                CodeCheck::Valid {
                    organization_name,
                    branch_name,
                } => no_store(
                    (
                        StatusCode::OK,
                        Json(json!({
                            "organization_name": organization_name,
                            "branch_name": branch_name,
                        })),
                    )
                        .into_response(),
                ),
                CodeCheck::Refused(code) => {
                    warn!(target: "security", command_key = COMMAND, refusal = code);
                    refusal(&headers, code)
                }
            }
        }
        Err(err) => error::internal(&headers, &err, COMMAND),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollBody {
    connect_ref: String,
    code: String,
    public_key: String,
    proof: String,
    name: String,
    kind: String,
}

async fn enroll(
    State(state): State<DevicesState>,
    // Always present: the server is built with connect info (main.rs).
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<EnrollBody>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid_request(&headers);
    };
    let (Ok(public_key), Ok(proof), Ok(kind)) = (
        STANDARD.decode(&body.public_key),
        STANDARD.decode(&body.proof),
        body.kind.parse::<TerminalKind>(),
    ) else {
        return invalid_request(&headers);
    };
    let name = match DeviceName::parse(&body.name) {
        Ok(name) => name,
        Err(err) => return refusal(&headers, err.code()),
    };
    let Some((connect_ref, code)) = parse_code(&body.connect_ref, &body.code) else {
        return refusal(&headers, "code_invalid");
    };
    let Some(device_key) = DeviceKey::from_spki_der(&public_key)
        .ok()
        .filter(|key| code.verify_proof(&connect_ref, key, &proof).is_ok())
    else {
        return refusal(&headers, "device_key_invalid");
    };
    let Some(address) = client_address(Some(peer), &headers, &state.trusted_proxies) else {
        error!("enroll_device: no client address");
        return refusal(&headers, "internal_error");
    };

    let new = NewDevice {
        connect_ref: &connect_ref,
        code: &code,
        device: &device_key,
        name: &name,
        kind,
    };
    match device::enroll_device(&state.pool, &state.key, address, &new, request_id(&headers)).await
    {
        Ok(attempt) => {
            signal_alarm(&attempt, "enroll_device");
            match attempt.outcome {
                Enrollment::Enrolled {
                    device_id,
                    organization_id,
                    till_id,
                    replayed,
                } => {
                    info!(
                        command_key = "enroll_device",
                        aggregate_id = %device_id,
                        organization_id = %organization_id,
                        outcome = "succeeded",
                        replayed,
                    );
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "device_id": device_id,
                            "organization_id": organization_id.to_string(),
                            "till_id": till_id,
                        })),
                    )
                        .into_response()
                }
                Enrollment::Refused(code) => {
                    // Guessing and replay are security signals (R-06).
                    warn!(target: "security", command_key = "enroll_device", refusal = code);
                    refusal(&headers, code)
                }
            }
        }
        Err(err) => error::internal(&headers, &err, "enroll_device"),
    }
}

async fn list(State(state): State<DevicesState>, headers: HeaderMap) -> Response {
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    match device::list_devices(&state.pool, &signed_in).await {
        Ok(devices) => (StatusCode::OK, Json(json!({ "devices": devices }))).into_response(),
        Err(CommandError::Refused(code)) => refusal(&headers, code),
        Err(CommandError::Database(err)) => error::internal(&headers, &err, "list_devices"),
        Err(CommandError::Unauthenticated | CommandError::IdempotencyConflict) => {
            unauthenticated(&headers)
        }
    }
}

async fn revoke(
    State(state): State<DevicesState>,
    headers: HeaderMap,
    id: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Response {
    let signed_in = match signed_in(&state.pool, &state.limits, &headers).await {
        Ok(signed_in) => signed_in,
        Err(response) => return *response,
    };
    let Some(key) = idempotency_key(&headers) else {
        return missing_key(&headers);
    };
    let Ok(Path(device_id)) = id else {
        return refusal(&headers, "device_not_found");
    };
    let result = device::revoke_device(
        &state.pool,
        &signed_in,
        key,
        request_id(&headers),
        device_id,
    )
    .await;
    command_response(&headers, "revoke_device", result, StatusCode::OK, |r| r)
}

#[cfg(test)]
mod tests {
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
            .get_or_init(|| testing::database("scanpay_api_devices_test"))
            .await
            .clone()
    }

    async fn superuser() -> PgConnection {
        PgConnection::connect_with(&options().await).await.unwrap()
    }

    /// The router, with every request coming from `10.1.0.<from>`.
    async fn router(from: u8) -> Router {
        let state = DevicesState {
            pool: testing::app_pool(&options().await, 2).await,
            key: AuthKey::new(&[7; 32]).unwrap(),
            limits: crate::limits::Limits::unlimited(),
            trusted_proxies: TrustedProxies::default(),
        };
        crate::app(routes(state)).layer(MockConnectInfo(SocketAddr::from(([10, 1, 0, from], 4000))))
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

    async fn till(org: OrganizationId) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
             created_by_user_id, created_at, version) \
             VALUES ($1, $2, (SELECT id FROM shared.branches WHERE organization_id = $2 AND is_default), 'T01', 'Front', 'active', 1, $1, clock_timestamp(), 1)",
        )
        .bind(id)
        .bind(org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
        id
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
            .header("x-request-id", "req-devices")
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
        assert_eq!(body["request_id"], "req-devices", "{body}");
        body["code"].as_str().unwrap().to_owned()
    }

    async fn issue(router: &Router, bearer: &str, n: u32, till_id: Uuid) -> Response<Body> {
        let body = json!({ "till_id": till_id });
        send(
            router,
            "POST",
            "/v1/device-enrollment-codes",
            Some(bearer),
            Some(&key(n)),
            Some(body),
        )
        .await
    }

    /// A new code: its connect reference and its 6 digits.
    async fn new_code(router: &Router, bearer: &str, n: u32, till_id: Uuid) -> (String, String) {
        let response = issue(router, bearer, n, till_id).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = json_body(response).await;
        (
            body["connect_ref"].as_str().unwrap().to_owned(),
            body["code"].as_str().unwrap().to_owned(),
        )
    }

    struct Terminal(SigningKey);

    impl Terminal {
        fn new(seed: u8) -> Self {
            Self(SigningKey::from_slice(&[seed; 32]).unwrap())
        }

        fn body(&self, (connect_ref, code): &(String, String)) -> Value {
            let spki = self.0.verifying_key().to_public_key_der().unwrap();
            let signature: DerSignature = self
                .0
                .sign(format!("scanpay-device-enroll-v2:{connect_ref}:{code}").as_bytes());
            json!({
                "connect_ref": connect_ref,
                "code": code,
                "public_key": STANDARD.encode(spki.as_bytes()),
                "proof": STANDARD.encode(signature.as_bytes()),
                "name": "Counter 1",
                "kind": "countertop",
            })
        }
    }

    async fn enroll(
        router: &Router,
        terminal: &Terminal,
        code: &(String, String),
    ) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/devices",
            None,
            None,
            Some(terminal.body(code)),
        )
        .await
    }

    async fn check(router: &Router, (connect_ref, code): &(String, String)) -> Response<Body> {
        send(
            router,
            "POST",
            "/v1/device-enrollment-codes/check",
            None,
            None,
            Some(json!({ "connect_ref": connect_ref, "code": code })),
        )
        .await
    }

    fn guess(connect_ref: &str, good: &str, n: u32) -> (String, String) {
        let mut code = format!("{n:06}");
        if code == good {
            code = format!("{:06}", n + 1);
        }
        (connect_ref.to_owned(), code)
    }

    #[tokio::test]
    async fn pos24_issue_enroll_list_and_revoke() {
        let router = router(1).await;
        let owner = user(1).await;
        let org = organization(&owner).await;
        let till_id = till(org).await;
        let bearer = bound(&owner, org).await;

        let response = issue(&router, &bearer, 1, till_id).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let issued = json_body(response).await;
        assert_eq!(issued["till_id"], till_id.to_string());
        assert!(issued["expires_at"].as_str().unwrap().ends_with('Z'));
        let code = (
            issued["connect_ref"].as_str().unwrap().to_owned(),
            issued["code"].as_str().unwrap().to_owned(),
        );
        assert_eq!(code.0.len(), 5);
        assert_eq!(code.1.len(), 6);
        assert!(issued["branch_id"].is_string());

        let response = enroll(&router, &Terminal::new(1), &code).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let enrolled = json_body(response).await;
        assert_eq!(enrolled["organization_id"], org.to_string());
        assert_eq!(enrolled["till_id"], till_id.to_string());
        let device_id = enrolled["device_id"].as_str().unwrap().to_owned();

        let response = send(&router, "GET", "/v1/devices", Some(&bearer), None, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let listed = json_body(response).await;
        assert_eq!(listed["devices"][0]["device_id"], device_id);
        assert_eq!(listed["devices"][0]["status"], "active");
        assert_eq!(listed["devices"][0]["name"], "Counter 1");
        assert_eq!(listed["devices"][0]["kind"], "countertop");

        let uri = format!("/v1/devices/{device_id}");
        let response = send(&router, "DELETE", &uri, Some(&bearer), Some(&key(2)), None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["status"], "revoked");
        let again = send(&router, "DELETE", &uri, Some(&bearer), Some(&key(3)), None).await;
        assert_eq!(
            refusal(again, StatusCode::CONFLICT).await,
            "already_revoked"
        );
    }

    #[tokio::test]
    async fn retries_show_the_same_code_and_the_same_device() {
        let router = router(2).await;
        let owner = user(2).await;
        let org = organization(&owner).await;
        let till_id = till(org).await;
        let bearer = bound(&owner, org).await;

        let first = json_body(issue(&router, &bearer, 4, till_id).await).await;
        let again = json_body(issue(&router, &bearer, 4, till_id).await).await;
        assert_eq!(first, again);
        let code = (
            first["connect_ref"].as_str().unwrap().to_owned(),
            first["code"].as_str().unwrap().to_owned(),
        );

        let terminal = Terminal::new(2);
        let a = json_body(enroll(&router, &terminal, &code).await).await;
        let response = enroll(&router, &terminal, &code).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(json_body(response).await, a);
        let other = enroll(&router, &Terminal::new(3), &code).await;
        assert_eq!(refusal(other, StatusCode::UNAUTHORIZED).await, "code_used");
    }

    #[tokio::test]
    async fn shr_17_thirty_wrong_codes_from_an_address_are_then_429() {
        let router = router(3).await;
        let terminal = Terminal::new(4);
        for n in 0..30u32 {
            let attempt = ("ZZZZZ".to_owned(), format!("{n:06}"));
            let response = enroll(&router, &terminal, &attempt).await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "code_invalid"
            );
        }
        let attempt = ("ZZZZZ".to_owned(), "000099".to_owned());
        let response = check(&router, &attempt).await;
        assert_eq!(response.headers()["retry-after"], "900");
        assert_eq!(
            refusal(response, StatusCode::TOO_MANY_REQUESTS).await,
            "rate_limited"
        );
        // Another address is not limited.
        let elsewhere = super::tests::router(4).await;
        let response = enroll(&elsewhere, &terminal, &attempt).await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "code_invalid"
        );
    }

    #[tokio::test]
    async fn slice_2b_a_terminal_checks_its_code_before_connecting() {
        let router = router(8).await;
        let owner = user(8).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let code = new_code(&router, &bearer, 10, till(org).await).await;

        let response = check(&router, &code).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let place = json_body(response).await;
        assert_eq!(place["branch_name"], "Main branch");
        assert!(place["organization_name"].is_string());
        // An unknown reference and a wrong code: one answer.
        for attempt in [
            guess(&code.0, &code.1, 123456),
            ("ZZZZZ".to_owned(), code.1.clone()),
        ] {
            assert_eq!(
                refusal(check(&router, &attempt).await, StatusCode::UNAUTHORIZED).await,
                "code_invalid"
            );
        }
        for bad in [
            ("K0M2Q".to_owned(), code.1.clone()),
            (code.0.clone(), "12".to_owned()),
        ] {
            assert_eq!(
                refusal(check(&router, &bad).await, StatusCode::UNAUTHORIZED).await,
                "code_invalid"
            );
        }
        let response = send(
            &router,
            "POST",
            "/v1/device-enrollment-codes/check",
            None,
            None,
            Some(json!({ "code": code.1 })),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_request"
        );
        // Checking didn't use it.
        assert_eq!(
            enroll(&router, &Terminal::new(8), &code).await.status(),
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn slice_2b_five_wrong_codes_at_a_branch_lock_its_codes() {
        let owner = user(9).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let till_id = till(org).await;
        let code = new_code(&router(9).await, &bearer, 11, till_id).await;
        for n in 0..5u8 {
            let response = enroll(
                &router(20 + n).await,
                &Terminal::new(9),
                &guess(&code.0, &code.1, 400000 + u32::from(n)),
            )
            .await;
            assert_eq!(
                refusal(response, StatusCode::UNAUTHORIZED).await,
                "code_invalid"
            );
        }
        let router = router(30).await;
        assert_eq!(
            refusal(
                enroll(&router, &Terminal::new(9), &code).await,
                StatusCode::UNAUTHORIZED
            )
            .await,
            "code_invalid",
            "its code is cancelled"
        );
        let response = issue(&router, &bearer, 12, till_id).await;
        assert_eq!(response.headers()["retry-after"], "900");
        assert_eq!(
            refusal(response, StatusCode::CONFLICT).await,
            "enrollment_locked"
        );
    }

    #[tokio::test]
    async fn a_bad_body_key_or_proof_is_refused_before_the_code_is_tried() {
        let router = router(5).await;
        let owner = user(3).await;
        let org = organization(&owner).await;
        let bearer = bound(&owner, org).await;
        let code = new_code(&router, &bearer, 5, till(org).await).await;

        let mut wrong_proof = Terminal::new(5).body(&code);
        wrong_proof["proof"] = Terminal::new(6).body(&code)["proof"].clone();
        let response = send(
            &router,
            "POST",
            "/v1/devices",
            None,
            None,
            Some(wrong_proof),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "device_key_invalid"
        );

        let signed_other_code = Terminal::new(5).body(&(code.0.clone(), "999999".to_owned()));
        let mut body = signed_other_code;
        body["code"] = json!(code.1);
        let response = send(&router, "POST", "/v1/devices", None, None, Some(body)).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "device_key_invalid"
        );

        let mut no_name = Terminal::new(5).body(&code);
        no_name["name"] = json!("  ");
        let response = send(&router, "POST", "/v1/devices", None, None, Some(no_name)).await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "device_name_required"
        );
        let mut tablet = Terminal::new(5).body(&code);
        tablet["kind"] = json!("tablet");
        let mut no_kind = Terminal::new(5).body(&code);
        no_kind.as_object_mut().unwrap().remove("kind");
        for bad in [
            json!({}),
            json!({ "connect_ref": code.0, "code": code.1, "public_key": "!", "proof": "AA==",
                    "name": "Counter 1", "kind": "countertop" }),
            tablet,
            no_kind,
        ] {
            let response = send(&router, "POST", "/v1/devices", None, None, Some(bad)).await;
            assert_eq!(
                refusal(response, StatusCode::BAD_REQUEST).await,
                "invalid_request"
            );
        }
        let response = enroll(
            &router,
            &Terminal::new(5),
            &(code.0.clone(), "short".to_owned()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "code_invalid"
        );
        // The code is still good.
        let response = enroll(&router, &Terminal::new(5), &code).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn dec31_a_cashier_is_403_and_another_organizations_till_is_404() {
        let router = router(6).await;
        let (owner, cashier, other) = (user(4).await, user(5).await, user(6).await);
        let (org, other_org) = (organization(&owner).await, organization(&other).await);
        testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
        let as_cashier = bound(&cashier, org).await;
        let till_id = till(org).await;

        let response = issue(&router, &as_cashier, 6, till_id).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );
        let response = send(&router, "GET", "/v1/devices", Some(&as_cashier), None, None).await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "not_permitted"
        );

        let as_other = bound(&other, other_org).await;
        let response = issue(&router, &as_other, 7, till_id).await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "till_not_found"
        );
        let uri = format!("/v1/devices/{}", Uuid::now_v7());
        let response = send(
            &router,
            "DELETE",
            &uri,
            Some(&as_other),
            Some(&key(8)),
            None,
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::NOT_FOUND).await,
            "device_not_found"
        );
    }

    #[tokio::test]
    async fn tokens_organization_and_keys_are_checked_first() {
        let router = router(7).await;
        let someone = user(7).await;
        let body = json!({ "till_id": Uuid::now_v7() });
        let response = send(
            &router,
            "POST",
            "/v1/device-enrollment-codes",
            None,
            None,
            Some(body.clone()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::UNAUTHORIZED).await,
            "unauthenticated"
        );
        let response = send(
            &router,
            "POST",
            "/v1/device-enrollment-codes",
            Some(&someone.bearer),
            None,
            Some(body.clone()),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::BAD_REQUEST).await,
            "invalid_idempotency_key"
        );
        let response = send(
            &router,
            "POST",
            "/v1/device-enrollment-codes",
            Some(&someone.bearer),
            Some(&key(9)),
            Some(body),
        )
        .await;
        assert_eq!(
            refusal(response, StatusCode::FORBIDDEN).await,
            "organization_not_selected"
        );
    }
}
