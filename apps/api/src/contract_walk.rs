//! G0 criterion 7 (06 §4): every operation the contract documents is taken
//! down its success path once, through the router the server mounts, as the
//! real `scanpay_app` role. Every response is checked against
//! `docs/api/openapi.yaml` by the test layer in `crate::app`; this walk then
//! proves no documented operation went without a checked success. Refusals
//! are checked the same way wherever any router test produces them.

use std::{collections::BTreeSet, net::SocketAddr};

use axum::{Router, body::Body, extract::connect_info::MockConnectInfo, http::Request};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::BodyExt;
use p256::{
    ecdsa::{DerSignature, Signature, SigningKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::domain::{
    auth::{AuthKey, enrollment_message},
    cashier::CashierChallenge,
    step_up::{StepUpAction, StepUpChallenge},
};
use scanpay_tx::{OutboxEvent, testing};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{
    client::TrustedProxies,
    contract::{Covered, contract},
    limits::{Limits, SignInLimits},
    sign_in::OtpDelivery,
    step_up::stepped_up,
};

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_api_contract_test"))
        .await
        .clone()
}

async fn backdate_session(session: &str) {
    let mut admin = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
        .await
        .unwrap();
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET opened_at = opened_at - interval '100 hours' \
         WHERE id = $1::uuid",
    )
    .bind(session)
    .execute(&mut admin)
    .await
    .unwrap();
}

async fn lock_pin(user_id: Uuid) {
    let mut admin = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE shared.member_pins SET failed_attempts = 5, locked_at = clock_timestamp() \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&mut admin)
    .await
    .unwrap();
}

struct Walk {
    router: Router,
    covered: BTreeSet<Covered>,
    /// What a restaurant's guest presents, on every request while set.
    guest: Vec<(&'static str, String)>,
}

impl Walk {
    /// Sends one request, which must answer `expected`: the body.
    async fn expect(
        &mut self,
        expected: u16,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> Value {
        self.expect_keyed(expected, method, uri, bearer, body, Uuid::now_v7())
            .await
    }

    /// As `expect`, with a chosen idempotency key (for a stepped-up
    /// command, whose step-up names its key).
    async fn expect_keyed(
        &mut self,
        expected: u16,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        key: Uuid,
    ) -> Value {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("idempotency-key", key.to_string());
        if let Some(bearer) = bearer {
            request = request.header("authorization", bearer);
        }
        for (name, value) in &self.guest {
            request = request.header(*name, value);
        }
        let body = match body {
            // A string is a file, sent as it is.
            Some(Value::String(file)) => {
                request = request.header("content-type", "text/csv");
                Body::from(file)
            }
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status.as_u16(),
            expected,
            "{method} {uri}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let covered = contract()
            .check(method, uri, status.as_u16(), &headers, &bytes)
            .unwrap_or_else(|problem| panic!("contract: {problem}"));
        self.covered.insert(covered);
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }
}

/// A report period around today in Lusaka, whichever side of midnight a
/// test runs.
/// Today in Africa/Lusaka, `YYYY-MM-DD`.
pub async fn today(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn recent_days(pool: &PgPool) -> String {
    sqlx::query_scalar(
        "SELECT 'from=' || (at - 1)::text || '&to=' || (at + 1)::text \
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date AS at) d",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn text(body: &Value, field: &str) -> String {
    body[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} in {body}"))
        .to_owned()
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// A terminal's or phone's key.
struct Key(SigningKey);

impl Key {
    fn new(seed: u8) -> Self {
        Key(SigningKey::from_slice(&[seed; 32]).unwrap())
    }

    fn public_key(&self) -> String {
        let spki = self.0.verifying_key().to_public_key_der().unwrap();
        STANDARD.encode(spki.as_bytes())
    }

    fn sign(&self, message: &[u8]) -> String {
        let signature: DerSignature = self.0.sign(message);
        STANDARD.encode(signature.as_bytes())
    }

    /// The sign-in proof: a DER signature of the challenge's message.
    fn sign_in_proof(&self, challenge: Uuid) -> String {
        let signature: Signature = self.0.sign(&enrollment_message(challenge));
        STANDARD.encode(signature.to_der().as_bytes())
    }
}

/// A pending variance approval, as workflow records one from retail's event.
async fn pending_approval(pool: &PgPool, org: OrganizationId, counter: Uuid) -> String {
    let (session, count) = (Uuid::now_v7(), Uuid::now_v7());
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "till_session.variance_held".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "till_session_cash_up".to_owned(),
        aggregate_id: session,
        aggregate_version: 1,
        correlation_id: "req-contract".to_owned(),
        payload: json!({
            "till_session_id": session,
            "count_id": count,
            "currency": "ZMW",
            "variance_minor": -300,
            "counted_by_user_id": counter,
        }),
        attempts: 0,
    };
    scanpay_workflow::consumers::till_session_variance_held(pool, &event)
        .await
        .unwrap();
    let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
        .await
        .unwrap();
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM workflow.approval_requests WHERE subject_ref = $1")
            .bind(count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
    id.to_string()
}

/// Enrolls a terminal for `till` with `key`: its device id.
async fn enroll(walk: &mut Walk, owner: &str, till: &str, key: &Key) -> String {
    let issued = walk
        .expect(
            201,
            "POST",
            "/v1/device-enrollment-codes",
            Some(owner),
            Some(json!({ "till_id": till })),
        )
        .await;
    let code = text(&issued, "code");
    let connect_ref = text(&issued, "connect_ref");
    // The terminal confirms the place first (slice 2b).
    walk.expect(
        200,
        "POST",
        "/v1/device-enrollment-codes/check",
        None,
        Some(json!({ "connect_ref": connect_ref, "code": code })),
    )
    .await;
    let device = walk
        .expect(
            201,
            "POST",
            "/v1/devices",
            None,
            Some(json!({
                "connect_ref": connect_ref,
                "code": code,
                "public_key": key.public_key(),
                "proof": key.sign(
                    format!("scanpay-device-enroll-v2:{connect_ref}:{code}").as_bytes()
                ),
                "name": "Counter 1",
                "kind": "countertop",
            })),
        )
        .await;
    text(&device, "device_id")
}

/// Starts a cashier session at `device`: (cashier bearer, session id).
async fn start_cashier(walk: &mut Walk, member: &str, device: &str, key: &Key) -> (String, String) {
    let challenge = walk
        .expect(
            201,
            "POST",
            &format!("/v1/devices/{device}/challenges"),
            Some(member),
            None,
        )
        .await;
    let challenge = text(&challenge, "challenge");
    let started = walk
        .expect(
            201,
            "POST",
            "/v1/cashier-sessions",
            Some(member),
            Some(json!({
                "device_id": device,
                "challenge": challenge,
                "signature": key.sign(&CashierChallenge::signed_message(&challenge)),
            })),
        )
        .await;
    (
        bearer(&text(&started, "cashier_token")),
        text(&started, "cashier_session_id"),
    )
}

#[tokio::test]
async fn g0_7_every_documented_operation_succeeds_as_documented() {
    let options = options().await;
    let pool = testing::app_pool(&options, 4).await;
    let routes = crate::api_routes(
        &pool,
        crate::Secrets {
            auth_key: &AuthKey::new(&[7; 32]).unwrap(),
            pin_pepper: &scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap(),
        },
        OtpDelivery::LocalFixed("123456".parse().unwrap()),
        TrustedProxies::default(),
        Limits::unlimited(),
        SignInLimits::unlimited(),
        crate::Switches {
            recorded_tenders: true,
            ..Default::default()
        },
    )
    .merge(crate::docs::routes());
    let mut walk = Walk {
        router: crate::app(routes).layer(MockConnectInfo(SocketAddr::from(([10, 7, 0, 1], 4000)))),
        covered: BTreeSet::new(),
        guest: vec![],
    };

    walk.expect(200, "GET", "/health", None, None).await;
    walk.expect(200, "GET", "/docs", None, None).await;
    walk.expect(200, "GET", "/docs/openapi.yaml", None, None)
        .await;

    let phone = "+260966000001";
    // ScanPay staff register a business for this phone before it signs in
    // (sign-up is closed: its founding claim lets it); its owner checks the
    // details and accepts further down (the worker makes them Owner; not run
    // here).
    let registrar = testing::seed_user(&options, 7).await;
    testing::seed_staff_grant(&options, registrar.user_id, "register_business").await;
    let registered = walk
        .expect(
            201,
            "POST",
            "/v1/organizations",
            Some(&registrar.bearer),
            Some(json!({
                "legal_name": "Mutale Stores Ltd",
                "trading_name": "Mutale Stores",
                "owner_phone": phone,
                "tpin": "1002003004",
            })),
        )
        .await;
    let registered_org = text(&registered, "organization_id");

    // Sign-in, as a phone app would, by the owner registered above.
    let challenge = walk
        .expect(
            202,
            "POST",
            "/v1/auth/otp",
            None,
            Some(json!({ "phone": phone })),
        )
        .await;
    let challenge: Uuid = text(&challenge, "challenge_id").parse().unwrap();
    let phone_key = Key::new(41);
    let tokens = walk
        .expect(
            200,
            "POST",
            "/v1/auth/otp/verify",
            None,
            Some(json!({
                "challenge_id": challenge,
                "phone": phone,
                "code": "123456",
                "device": {
                    "public_key": phone_key.public_key(),
                    "proof": phone_key.sign_in_proof(challenge),
                },
                "display_name": "Mutale Banda",
            })),
        )
        .await;
    let tokens = walk
        .expect(
            200,
            "POST",
            "/v1/sessions/refresh",
            None,
            Some(json!({ "refresh_token": text(&tokens, "refresh_token") })),
        )
        .await;
    let invitee = bearer(&text(&tokens, "access_token"));

    // Staff correct the registration (reissuing its claim), cancel that
    // claim and issue another before the owner accepts (slice R2).
    let corrected = walk
        .expect(
            200,
            "PATCH",
            &format!("/v1/organizations/{registered_org}/registration"),
            Some(&registrar.bearer),
            Some(json!({
                "legal_name": "Mutale General Stores Ltd",
                "trading_name": "Mutale Stores",
                "tpin": "1002003004",
            })),
        )
        .await;
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/founding-claims/{}/cancel",
            text(&corrected, "founding_claim_id")
        ),
        Some(&registrar.bearer),
        Some(json!({ "reason": "checking the cancel path" })),
    )
    .await;
    let reissued = walk
        .expect(
            201,
            "POST",
            &format!("/v1/organizations/{registered_org}/founding-claims"),
            Some(&registrar.bearer),
            Some(json!({ "owner_phone": phone })),
        )
        .await;
    let claim = text(&reissued, "founding_claim_id");
    // Staff find the business and see where its claims stand (slice R3).
    walk.expect(
        200,
        "GET",
        "/v1/organizations?q=mutale&limit=10",
        Some(&registrar.bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/organizations/{registered_org}"),
        Some(&registrar.bearer),
        None,
    )
    .await;
    walk.expect(200, "GET", "/v1/me/founding-claims", Some(&invitee), None)
        .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/founding-claims/{claim}/accept"),
        Some(&invitee),
        None,
    )
    .await;

    // ScanPay staff invite staff (slice R2b): the registrar invites this
    // phone, which accepts, and the grant is revoked; a second invitation
    // is revoked before anyone accepts it.
    let staff_invited = walk
        .expect(
            201,
            "POST",
            "/v1/staff-invitations",
            Some(&registrar.bearer),
            Some(json!({ "phone": phone, "scope": "register_business" })),
        )
        .await;
    walk.expect(
        200,
        "GET",
        "/v1/staff-invitations",
        Some(&registrar.bearer),
        None,
    )
    .await;
    walk.expect(200, "GET", "/v1/me/staff-invitations", Some(&invitee), None)
        .await;
    let staff_grant = walk
        .expect(
            200,
            "POST",
            &format!(
                "/v1/staff-invitations/{}/accept",
                text(&staff_invited, "staff_invitation_id")
            ),
            Some(&invitee),
            None,
        )
        .await;
    walk.expect(
        200,
        "GET",
        "/v1/staff-grants",
        Some(&registrar.bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/staff-grants/{}/revoke",
            text(&staff_grant, "staff_grant_id")
        ),
        Some(&registrar.bearer),
        Some(json!({ "reason": "checking the revoke path" })),
    )
    .await;
    let second = walk
        .expect(
            201,
            "POST",
            "/v1/staff-invitations",
            Some(&registrar.bearer),
            Some(json!({ "phone": "+260977000777", "scope": "register_business" })),
        )
        .await;
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/staff-invitations/{}/revoke",
            text(&second, "staff_invitation_id")
        ),
        Some(&registrar.bearer),
        None,
    )
    .await;

    // Slice S: staff who manage Owners ask, and a second one decides.
    let mut owner_staff = Vec::new();
    for n in [9_101, 9_102] {
        let seeded = testing::seed_user(&options, n).await;
        testing::seed_staff_grant(&options, seeded.user_id, "manage_owners").await;
        owner_staff.push(seeded.bearer);
    }
    let sole = testing::seed_user(&options, 9_103).await;
    let sole_org = testing::seed_organization(&options, sole.user_id, "active").await;
    let sole_uri = format!("/v1/organizations/{}", sole_org.as_uuid());
    let (one, two) = (Some(&*owner_staff[0]), Some(&*owner_staff[1]));
    let found = walk
        .expect(
            200,
            "POST",
            "/v1/business-lookups",
            one,
            Some(json!({ "owner_phone": testing::seeded_phone(9_103) })),
        )
        .await;
    assert_eq!(
        found["businesses"][0]["organization_id"],
        json!(sole_org.as_uuid())
    );
    walk.expect(200, "GET", &format!("{sole_uri}/owners"), one, None)
        .await;
    for how in ["withdraw", "reject", "approve"] {
        let asked = walk
            .expect(
                201,
                "POST",
                &format!("{sole_uri}/owner-actions"),
                one,
                Some(json!({
                    "owner_user_id": sole.user_id,
                    "kind": "move_number",
                    "new_phone": testing::seeded_phone(9_104),
                    "identity_check": "document_in_person",
                    "reason": "lost the phone",
                })),
            )
            .await;
        let uri = format!(
            "/v1/owner-actions/{}/{how}",
            text(&asked, "owner_action_id")
        );
        let by = if how == "withdraw" { one } else { two };
        let body = (how == "reject").then(|| json!({ "reason": "not checked" }));
        walk.expect(200, "POST", &uri, by, body).await;
    }
    walk.expect(200, "GET", "/v1/owner-actions", two, None)
        .await;

    // The shop: an owner and a cashier (seeded), working through the API.
    let owner = testing::seed_user(&options, 1).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let selected = walk
        .expect(
            200,
            "POST",
            "/v1/sessions/organization",
            Some(&owner.bearer),
            Some(json!({ "organization_id": org.as_uuid() })),
        )
        .await;
    let owner_bearer = bearer(&text(&selected, "access_token"));
    let owner_bearer = owner_bearer.as_str();

    // Step-up for one command, signed with the owner's sign-in key.
    let owner_key = Key::new(42);
    let spki = owner_key.0.verifying_key().to_public_key_der().unwrap();
    sqlx::query("UPDATE shared.user_credentials SET public_key = $2 WHERE user_id = $1")
        .bind(owner.user_id)
        .bind(spki.as_bytes())
        .execute(
            &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
                .await
                .unwrap(),
        )
        .await
        .unwrap();
    let cashier = testing::seed_user(&options, 2).await;
    testing::seed_member(&options, org, cashier.user_id, "cashier", "active").await;
    let cashier_member = testing::seed_bound_bearer(&options, &cashier, org).await;

    let till = walk
        .expect(
            201,
            "POST",
            "/v1/tills",
            Some(owner_bearer),
            Some(json!({ "code": "T01", "name": "Front counter" })),
        )
        .await;
    let till = text(&till, "till_id");
    walk.expect(200, "GET", "/v1/tills", Some(owner_bearer), None)
        .await;

    // Branches (U6): the default exists; add one, rename it, move the till.
    let branch = walk
        .expect(
            201,
            "POST",
            "/v1/branches",
            Some(owner_bearer),
            Some(json!({ "code": "KW1", "name": "Kitwe" })),
        )
        .await;
    let branch = text(&branch, "branch_id");
    walk.expect(200, "GET", "/v1/branches", Some(owner_bearer), None)
        .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/branches/{branch}"),
        Some(owner_bearer),
        Some(json!({ "name": "Kitwe central" })),
    )
    .await;
    let uri = format!("/v1/branches/{branch}");
    let contact = json!({ "phone": "0212 123456", "address": "Plot 5, Independence Avenue" });
    walk.expect(200, "PATCH", &uri, Some(owner_bearer), Some(contact))
        .await;
    walk.expect(200, "GET", &uri, Some(owner_bearer), None)
        .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/tills/{till}"),
        Some(owner_bearer),
        Some(json!({ "branch_id": branch })),
    )
    .await;
    // A branch with no till closes for good.
    let spare_branch = walk
        .expect(
            201,
            "POST",
            "/v1/branches",
            Some(owner_bearer),
            Some(json!({ "code": "LS2", "name": "Lusaka 2" })),
        )
        .await;
    // Its connect reference changes (slice 2b), then it closes.
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/branches/{}/connect-ref",
            text(&spare_branch, "branch_id")
        ),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/branches/{}/close", text(&spare_branch, "branch_id")),
        Some(owner_bearer),
        None,
    )
    .await;

    // Customers (V24): take one, look it up, edit it, erase it.
    let customer = walk
        .expect(
            201,
            "POST",
            "/v1/customers",
            Some(owner_bearer),
            Some(json!({
                "name": "Mulenga Banda",
                "phone": "0971110301",
                "note": "prefers SMS receipts",
                "customer_informed": true
            })),
        )
        .await;
    let customer = text(&customer, "customer_id");
    walk.expect(200, "GET", "/v1/customers", Some(owner_bearer), None)
        .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/customers/{customer}"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/customers/{customer}"),
        Some(owner_bearer),
        Some(json!({ "version": 1, "name": "Mulenga B", "note": null })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/customers/{customer}/erase"),
        Some(owner_bearer),
        None,
    )
    .await;

    // Terminals.
    let terminal = Key::new(42);
    let device = enroll(&mut walk, owner_bearer, &till, &terminal).await;
    walk.expect(200, "GET", "/v1/devices", Some(owner_bearer), None)
        .await;
    let (pos, _) = start_cashier(&mut walk, &cashier_member, &device, &terminal).await;
    walk.expect(200, "GET", "/v1/cashier-sessions", Some(owner_bearer), None)
        .await;

    // The catalogue.
    let product = walk
        .expect(
            201,
            "POST",
            "/v1/products",
            Some(owner_bearer),
            Some(json!({ "name": "Soda 500ml", "unit_price_minor": 1500, "currency": "ZMW" })),
        )
        .await;
    let product = text(&product, "product_id");
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/products/{product}"),
        Some(owner_bearer),
        Some(json!({ "version": 1, "unit_price_minor": 1200 })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/products?limit=100&q=soda",
        Some(&pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/products?changed_since=2026-01-01T00:00:00Z",
        Some(&pos),
        None,
    )
    .await;

    // Stock, tracked and stopped again before any sale.
    let stock = format!("/v1/products/{product}/stock");
    walk.expect(
        200,
        "POST",
        &format!("{stock}/tracking"),
        Some(owner_bearer),
        Some(json!({ "count": 24, "branch_id": branch })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("{stock}/movements"),
        Some(owner_bearer),
        Some(
            json!({ "kind": "adjustment", "quantity": -2, "reason": "Broken",
                     "branch_id": branch }),
        ),
    )
    .await;
    walk.expect(200, "GET", "/v1/stock?limit=50", Some(&pos), None)
        .await;
    walk.expect(
        200,
        "GET",
        &format!("{stock}/movements?limit=50&branch_id={branch}"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "DELETE",
        &format!("{stock}/tracking?branch_id={branch}"),
        Some(owner_bearer),
        None,
    )
    .await;

    // A till session, two sales, a receipt and its reprint.
    let session = walk
        .expect(
            201,
            "POST",
            &format!("/v1/tills/{till}/sessions"),
            Some(&pos),
            Some(json!({ "currency": "ZMW", "float_minor": 10000 })),
        )
        .await;
    let session = text(&session, "till_session_id");
    // The offline sales below were made "hours ago", during this session.
    backdate_session(&session).await;
    let uri = "/v1/products/import";
    let file = json!("name,price\nImported salt,0.29\n");
    walk.expect(201, "POST", uri, Some(owner_bearer), Some(file.clone()))
        .await;
    walk.expect(400, "POST", uri, Some(owner_bearer), Some(file))
        .await;
    let elsewhere = "/v1/till-sessions/disconnected";
    walk.expect(200, "GET", elsewhere, Some(owner_bearer), None)
        .await;
    walk.expect(200, "GET", "/v1/till-sessions/current", Some(&pos), None)
        .await;
    // V23: the Owner sets the rate; the sale below keeps it and the receipt
    // shows the tax part.
    walk.expect(
        201,
        "POST",
        "/v1/tax-rates",
        Some(owner_bearer),
        Some(json!({ "rate_percent": "16" })),
    )
    .await;
    walk.expect(200, "GET", "/v1/tax-rates", Some(owner_bearer), None)
        .await;
    let sale = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/sales",
        Some(&pos),
        Some(json!({ "sale_id": sale, "lines": [{ "product_id": product, "quantity": 2 }] })),
    )
    .await;
    let tendered = walk
        .expect(
            200,
            "POST",
            &format!("/v1/sales/{sale}/tenders"),
            Some(&pos),
            Some(json!({
                "currency": "ZMW",
                "payable_minor": 2400,
                "cash_received_minor": 5000,
                "change_minor": 2600,
            })),
        )
        .await;
    let receipt = text(&tendered, "receipt_number");
    // POS-21: a sale the device made offline three hours ago syncs whole,
    // with its provisional reference linked to the final receipt number.
    let made_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 3 * 60 * 60 * 1000;
    let offline_id = Uuid::from_u128(
        (u128::try_from(made_ms).unwrap() << 80)
            | (0x7u128 << 76)
            | (0x2u128 << 62)
            | (Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff),
    );
    walk.expect(
        201,
        "POST",
        "/v1/sync/sales",
        Some(&pos),
        Some(json!({
            "sale_id": offline_id,
            "made_at_ms": made_ms,
            "till_session_id": session,
            "provisional_reference": "P-T01-000001",
            "lines": [{ "product_id": product, "quantity": 1, "unit_price_minor": 1200 }],
            "currency": "ZMW",
            "payable_minor": 1200,
            "cash_received_minor": 2000,
            "change_minor": 800,
        })),
    )
    .await;
    // POS-22: two sales made 80 hours ago wait for review; the Owner lists
    // the queue, accepts one at the price paid and rejects the other.
    let mut held_ids = vec![];
    for counter in [2, 3] {
        let made = made_ms - 77 * 60 * 60 * 1000;
        let id = Uuid::from_u128(
            (u128::try_from(made).unwrap() << 80)
                | (0x7u128 << 76)
                | (0x2u128 << 62)
                | (Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff),
        );
        walk.expect(
            202,
            "POST",
            "/v1/sync/sales",
            Some(&pos),
            Some(json!({
                "sale_id": id,
                "made_at_ms": made,
                "provisional_reference": format!("P-T01-{counter:06}"),
                "lines": [{ "product_id": product, "quantity": 1, "unit_price_minor": 1200 }],
                "currency": "ZMW",
                "payable_minor": 1200,
                "cash_received_minor": 2000,
                "change_minor": 800,
            })),
        )
        .await;
        held_ids.push(id);
    }
    walk.expect(200, "GET", "/v1/sync/held", Some(owner_bearer), None)
        .await;
    // POS-23: a sale is found by the reference on its provisional receipt,
    // completed in the sales list and held in the review queue.
    walk.expect(
        200,
        "GET",
        "/v1/sales?provisional_reference=P-T01-000001",
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/sync/held?provisional_reference=P-T01-000002",
        Some(owner_bearer),
        None,
    )
    .await;
    let review_key = Uuid::now_v7();
    stepped_up(
        &options,
        owner_bearer,
        "accept_held_sale",
        &review_key.to_string(),
    )
    .await;
    walk.expect_keyed(
        200,
        "POST",
        &format!("/v1/sync/held/{}/accept", held_ids[0]),
        Some(owner_bearer),
        None,
        review_key,
    )
    .await;
    let review_key = Uuid::now_v7();
    stepped_up(
        &options,
        owner_bearer,
        "reject_held_sale",
        &review_key.to_string(),
    )
    .await;
    walk.expect_keyed(
        200,
        "POST",
        &format!("/v1/sync/held/{}/reject", held_ids[1]),
        Some(owner_bearer),
        Some(json!({ "reason": "duplicate of a paper receipt" })),
        review_key,
    )
    .await;
    // V17: a sale the device finished offline under the id of an online sale
    // that was left open is held as `sale_exists`; the Owner reconciles them
    // (the device's K20 paid, K8 change: K12 in the till, once).
    let recent_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 60_000;
    let collided = Uuid::from_u128(
        (u128::try_from(recent_ms).unwrap() << 80)
            | (0x7u128 << 76)
            | (0x2u128 << 62)
            | (Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff),
    );
    walk.expect(
        201,
        "POST",
        "/v1/sales",
        Some(&pos),
        Some(json!({ "sale_id": collided, "lines": [{ "product_id": product, "quantity": 1 }] })),
    )
    .await;
    let held_again = walk
        .expect(
            202,
            "POST",
            "/v1/sync/sales",
            Some(&pos),
            Some(json!({
                "sale_id": collided,
                "made_at_ms": recent_ms,
                "provisional_reference": "P-T01-000004",
                "lines": [{ "product_id": product, "quantity": 1, "unit_price_minor": 1200 }],
                "currency": "ZMW",
                "payable_minor": 1200,
                "cash_received_minor": 2000,
                "change_minor": 800,
            })),
        )
        .await;
    assert_eq!(held_again["reasons"], json!(["sale_exists"]));
    let review_key = Uuid::now_v7();
    stepped_up(
        &options,
        owner_bearer,
        "resolve_held_sale",
        &review_key.to_string(),
    )
    .await;
    walk.expect_keyed(
        200,
        "POST",
        &format!("/v1/sync/held/{collided}/resolve"),
        Some(owner_bearer),
        Some(json!({ "resolution": "reconcile", "reason": "the same sale, the reply was lost" })),
        review_key,
    )
    .await;
    // V25: a sale paid by two recorded tenders (no till cash, so cash-up below
    // is unchanged): open after the first, completed by the second.
    let split = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/sales",
        Some(&pos),
        Some(json!({ "sale_id": split, "lines": [{ "product_id": product, "quantity": 1 }] })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/sales/{split}/tenders"),
        Some(&pos),
        Some(json!({
            "currency": "ZMW",
            "payable_minor": 1200,
            "origin": "recorded_external",
            "amount_minor": 700,
            "method": "mobile_money",
            "reference": "MM-4471",
        })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/sales/{split}/tenders"),
        Some(&pos),
        Some(json!({
            "currency": "ZMW",
            "payable_minor": 1200,
            "origin": "recorded_external",
            "method": "card",
        })),
    )
    .await;
    let other = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/sales",
        Some(&pos),
        Some(json!({ "sale_id": other, "lines": [{ "product_id": product, "quantity": 1 }] })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/sales/{other}/void"),
        Some(&pos),
        Some(json!({ "reason": "customer left" })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/sales/{sale}"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(200, "GET", "/v1/sales?limit=50", Some(owner_bearer), None)
        .await;
    // A sale that names a customer (V24), and that customer's history.
    let buyer = walk
        .expect(
            201,
            "POST",
            "/v1/customers",
            Some(owner_bearer),
            Some(json!({ "name": "Chanda Phiri", "customer_informed": true })),
        )
        .await;
    let buyer = text(&buyer, "customer_id");
    let named = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/sales",
        Some(&pos),
        Some(json!({
            "sale_id": named,
            "customer_id": buyer,
            "lines": [{ "product_id": product, "quantity": 1 }]
        })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/sales?customer_id={buyer}"),
        Some(owner_bearer),
        None,
    )
    .await;
    // Left open it would stop the till session closing.
    walk.expect(
        200,
        "POST",
        &format!("/v1/sales/{named}/void"),
        Some(&pos),
        Some(json!({ "reason": "customer left" })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/receipts/{receipt}"),
        Some(&pos),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/receipts/{receipt}/reprints"),
        Some(&pos),
        None,
    )
    .await;

    // A return of one soda, its refund approved (as the worker delivers
    // workflow's decision) and paid out of the open till session.
    let returned = walk
        .expect(
            201,
            "POST",
            "/v1/returns",
            Some(owner_bearer),
            Some(json!({
                "sale_id": sale,
                "lines": [{ "line_no": 1, "quantity": 1 }],
                "reason": "damaged",
            })),
        )
        .await;
    let returned = text(&returned, "return_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/returns/{returned}"),
        Some(&pos),
        None,
    )
    .await;
    let refund = walk
        .expect(
            201,
            "POST",
            "/v1/cash-refunds",
            Some(&pos),
            Some(json!({ "return_id": returned, "currency": "ZMW", "amount_minor": 1200 })),
        )
        .await;
    let refund = text(&refund, "refund_id");
    scanpay_retail::db::record_refund_decision(
        &pool,
        org,
        Uuid::now_v7(),
        "contract-walk",
        scanpay_retail::db::DecidedRefund {
            approval_id: Uuid::now_v7(),
            refund_id: refund.parse().unwrap(),
            approved: true,
            approver_user_id: owner.user_id,
        },
    )
    .await
    .unwrap();
    walk.expect(
        200,
        "POST",
        &format!("/v1/cash-refunds/{refund}/execute"),
        Some(&pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/cash-refunds/{refund}"),
        Some(owner_bearer),
        None,
    )
    .await;

    // The reports, once the worker has counted the sale, return and refund.
    use scanpay_retail::db::Counted;
    for counted in [
        Counted::Sale(sale),
        Counted::Return(returned.parse().unwrap()),
        Counted::Refund(refund.parse().unwrap()),
    ] {
        scanpay_retail::db::count_in_reports(&pool, org, Uuid::now_v7(), "contract-walk", counted)
            .await
            .unwrap();
    }
    for (report, rows) in [
        ("sales", "days"),
        ("products", "products"),
        ("cashiers", "cashiers"),
        ("rejected-sales", "rejected_sales"),
    ] {
        let uri = format!("/v1/reports/{report}?{}", recent_days(&pool).await);
        let body = walk
            .expect(200, "GET", &uri, Some(owner_bearer), None)
            .await;
        assert!(!body[rows].as_array().unwrap().is_empty(), "{body}");
    }
    // The Owner rebuilds the totals from the records; the reports still hold
    // the same figures after it.
    let today: String =
        sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    let rebuilt = walk
        .expect(
            200,
            "POST",
            "/v1/reports/rebuild",
            Some(owner_bearer),
            Some(json!({ "date": today })),
        )
        .await;
    assert!(
        rebuilt["rebuilt"]["sales"].as_u64().unwrap() >= 1,
        "{rebuilt}"
    );
    let uri = format!("/v1/reports/sales?{}", recent_days(&pool).await);
    let body = walk
        .expect(200, "GET", &uri, Some(owner_bearer), None)
        .await;
    assert!(!body["days"].as_array().unwrap().is_empty(), "{body}");

    // The exports of the same records, as CSV.
    let days = recent_days(&pool).await;
    for uri in [
        format!("/v1/exports/sales?{days}"),
        "/v1/exports/products".to_owned(),
        format!("/v1/exports/returns?{days}"),
        format!("/v1/exports/cash-refunds?{days}"),
        format!("/v1/exports/till-sessions?{days}"),
    ] {
        walk.expect(200, "GET", &uri, Some(owner_bearer), None)
            .await;
    }

    // Cash-up (float K100 + sale K24 + synced offline sale K12 + accepted held sale K12 + reconciled sale K12 − refund K12): K10 short is held for
    // approval, then a recount matches.
    walk.expect(
        409,
        "POST",
        &format!("/v1/till-sessions/{session}/close"),
        Some(&pos),
        Some(json!({ "currency": "ZMW", "counted_cash_minor": 13800 })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/till-sessions/{session}/close"),
        Some(&pos),
        Some(json!({ "currency": "ZMW", "counted_cash_minor": 14800 })),
    )
    .await;

    // Approvals, as workflow records them from retail's events.
    let approve = pending_approval(&pool, org, cashier.user_id).await;
    let reject = pending_approval(&pool, org, cashier.user_id).await;
    walk.expect(200, "GET", "/v1/approvals", Some(owner_bearer), None)
        .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/approvals/{approve}/approve"),
        Some(owner_bearer),
        Some(json!({ "reason": "counted twice; K3 short" })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/approvals/{reject}/reject"),
        Some(owner_bearer),
        Some(json!({ "reason": "count again" })),
    )
    .await;

    // The team: one invitation revoked, one accepted by the person who
    // signed in above, whose membership then changes.
    let revoked = walk
        .expect(
            201,
            "POST",
            "/v1/invitations",
            Some(owner_bearer),
            Some(json!({ "phone": "+260966000002", "role_code": "viewer" })),
        )
        .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/invitations/{}/revoke", text(&revoked, "invitation_id")),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        "/v1/invitations",
        Some(owner_bearer),
        Some(json!({ "phone": phone, "role_code": "cashier" })),
    )
    .await;
    walk.expect(200, "GET", "/v1/invitations", Some(owner_bearer), None)
        .await;
    let mine = walk
        .expect(200, "GET", "/v1/me/invitations", Some(&invitee), None)
        .await;
    let invitation = mine["invitations"][0]["invitation_id"]
        .as_str()
        .unwrap_or_else(|| panic!("an invitation in {mine}"))
        .to_owned();
    let accepted = walk
        .expect(
            201,
            "POST",
            &format!("/v1/invitations/{invitation}/accept"),
            Some(&invitee),
            None,
        )
        .await;
    let membership = text(&accepted, "membership_id");
    walk.expect(200, "GET", "/v1/me/organizations", Some(owner_bearer), None)
        .await;
    walk.expect(200, "GET", "/v1/members", Some(owner_bearer), None)
        .await;
    let member = format!("/v1/members/{membership}");

    // V5 in a Restaurant organization of its own: an organization runs one
    // product (POS-26), so the shop above, which runs Retail, can't.
    let cafe_owner = testing::seed_user(&options, 6).await;
    let cafe = testing::seed_organization(&options, cafe_owner.user_id, "active").await;
    testing::seed_product(&options, cafe, scanpay_types::Product::Restaurant).await;
    let cafe_bearer = testing::seed_bound_bearer(&options, &cafe_owner, cafe).await;
    let cafe_bearer = cafe_bearer.as_str();
    let cafe_till = testing::seed_till(&options, cafe).await;
    let cafe_device =
        testing::seed_device(&options, cafe, cafe_till, Uuid::now_v7().as_bytes()).await;
    let cafe_pos = testing::seed_cashier_session(&options, &cafe_owner, cafe, cafe_device)
        .await
        .bearer;
    walk.expect(
        201,
        "POST",
        &format!("/v1/tills/{cafe_till}/sessions"),
        Some(&cafe_pos),
        Some(json!({ "currency": "ZMW", "float_minor": 0 })),
    )
    .await;
    let dish = walk
        .expect(
            201,
            "POST",
            "/v1/products",
            Some(cafe_bearer),
            Some(
                json!({ "name": "Nshima and beans", "unit_price_minor": 4500, "currency": "ZMW" }),
            ),
        )
        .await;
    let dish = text(&dish, "product_id");
    // V5: a Restaurant table is created, listed, renamed and closed.
    let table = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/tables",
            Some(cafe_bearer),
            Some(json!({ "name": "T1" })),
        )
        .await;
    let table = text(&table, "table_id");
    for bearer in [cafe_bearer, &cafe_pos] {
        walk.expect(200, "GET", "/v1/restaurant/tables", Some(bearer), None)
            .await;
    }
    walk.expect(200, "GET", "/v1/tills/current", Some(&cafe_pos), None)
        .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/restaurant/tables/{table}"),
        Some(cafe_bearer),
        Some(json!({ "name": "Window 1", "version": 1 })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/tables/{table}/close"),
        Some(cafe_bearer),
        Some(json!({ "version": 2 })),
    )
    .await;
    // V5: modifiers are added, listed and one is retired.
    let cheese = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/modifiers",
            Some(cafe_bearer),
            Some(json!({ "name": "Extra cheese", "price_change_minor": 500 })),
        )
        .await;
    let cheese = text(&cheese, "modifier_id");
    let onion = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/modifiers",
            Some(cafe_bearer),
            Some(json!({ "name": "No onion", "price_change_minor": 0 })),
        )
        .await;
    let onion = text(&onion, "modifier_id");
    walk.expect(
        200,
        "GET",
        "/v1/restaurant/modifiers?active=true",
        Some(cafe_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/modifiers/{onion}/retire"),
        Some(cafe_bearer),
        Some(json!({ "version": 1 })),
    )
    .await;
    // V33: the menu: a group, a question, a dish that is in one and asks the
    // other, off and back on; and a group, an option and a question retired.
    let group = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/menu/groups",
            Some(cafe_bearer),
            Some(json!({ "name": "Mains" })),
        )
        .await;
    let group = text(&group, "group_id");
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/restaurant/menu/groups/{group}"),
        Some(cafe_bearer),
        Some(json!({ "version": 1, "name": "Nshima", "position": 2 })),
    )
    .await;
    let choice = walk.expect(201, "POST", "/v1/restaurant/choices", Some(cafe_bearer), Some(json!({ "name": "Which relish?", "options": [{ "name": "Beans", "price_change_minor": 0 }, { "name": "Fish", "price_change_minor": 1000 }] }))).await;
    let fish = text(&choice["options"][1], "option_id");
    let choice = text(&choice, "choice_id");
    let grown = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/choices/{choice}/options"),
            Some(cafe_bearer),
            Some(json!({ "name": "Beef", "price_change_minor": 1500 })),
        )
        .await;
    let beef = text(&grown["options"][2], "option_id");
    walk.expect(200, "PUT", &format!("/v1/restaurant/menu/dishes/{dish}"), Some(cafe_bearer), Some(json!({ "version": 0, "group_id": group, "station": "kitchen", "choice_ids": [choice] }))).await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/menu/dishes/{dish}/off-today"),
        Some(cafe_bearer),
        Some(json!({})),
    )
    .await;
    for bearer in [cafe_bearer, &cafe_pos] {
        walk.expect(200, "GET", "/v1/restaurant/menu", Some(bearer), None)
            .await;
    }
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/menu/dishes/{dish}/back-on"),
        Some(cafe_bearer),
        Some(json!({})),
    )
    .await;
    // V33: an order whose line answers the question, changes its answer, goes to
    // the kitchen, and is cancelled.
    let asked = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": asked })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{asked}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 1, "option_ids": [beef] })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{asked}/tickets"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/restaurant/orders/{asked}/lines/1"),
        Some(&cafe_pos),
        Some(json!({ "option_ids": [fish] })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{asked}/tickets"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/orders/{asked}/cancel"),
        Some(&cafe_pos),
        Some(json!({ "reason": "customer left" })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/choices/{choice}/options/{beef}/retire"),
        Some(cafe_bearer),
        Some(json!({ "version": 1 })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/choices/{choice}/retire"),
        Some(cafe_bearer),
        Some(json!({ "version": 1 })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/menu/groups/{group}/retire"),
        Some(cafe_bearer),
        Some(json!({ "version": 2 })),
    )
    .await;
    // V5: a takeaway order at the cafe's till: opened, read, listed, a line added,
    // changed and removed, a line with a modifier whose modifiers are then
    // cleared, then cancelled by its opener.
    let order = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": order })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/orders/{order}"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/restaurant/orders?limit=10",
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 2 })),
    )
    .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/restaurant/orders/{order}/lines/1"),
        Some(&cafe_pos),
        Some(json!({ "quantity": 3 })),
    )
    .await;
    walk.expect(
        200,
        "DELETE",
        &format!("/v1/restaurant/orders/{order}/lines/1"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 1, "modifier_ids": [cheese] })),
    )
    .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/restaurant/orders/{order}/lines/2"),
        Some(&cafe_pos),
        Some(json!({ "modifier_ids": [] })),
    )
    .await;
    // V5: the order goes to the kitchen; its tickets and the branch's feed
    // are read.
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/tickets"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/orders/{order}/tickets"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/restaurant/tickets?after=0&limit=10",
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/orders/{order}/cancel"),
        Some(&cafe_pos),
        Some(json!({ "reason": "customer left" })),
    )
    .await;
    // The kitchen had it, so it is told: the order's last ticket is a cancel.
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/orders/{order}/tickets"),
        Some(&cafe_pos),
        None,
    )
    .await;
    // V5 (27 Dec 2026): the Owner cancels another order from the workspace.
    let stuck = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": stuck })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/orders/{stuck}/cancel"),
        Some(cafe_bearer),
        Some(json!({ "reason": "stuck" })),
    )
    .await;
    // V5: another order is billed, its bill read and voided (the order is
    // open again), billed anew and paid in cash by the session's opener.
    let order = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": order })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 1 })),
    )
    .await;
    let bill = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/orders/{order}/bill"),
            Some(&cafe_pos),
            None,
        )
        .await;
    let bill = text(&bill, "bill_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/bills/{bill}"),
        Some(&cafe_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/bills/{bill}/void"),
        Some(&cafe_pos),
        Some(json!({ "reason": "wrong table" })),
    )
    .await;
    let bill = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/orders/{order}/bill"),
            Some(&cafe_pos),
            None,
        )
        .await;
    let bill = text(&bill, "bill_id");
    let paid = walk
        .expect(
            200,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/tenders"),
            Some(&cafe_pos),
            Some(json!({ "currency": "ZMW", "payable_minor": 4500,
                         "cash_received_minor": 5000, "change_minor": 500 })),
        )
        .await;
    // POS-08, POS-09: its receipt by number, then a reprint at the till.
    let number = text(&paid, "receipt_number");
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/receipts/{number}"),
        Some(cafe_bearer),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/receipts/{number}/reprints"),
        Some(&cafe_pos),
        None,
    )
    .await;
    // POS-14, POS-15: a dish of it is refunded: found by the receipt, asked
    // for, read, and paid out.
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/receipts/{number}/refundable"),
        Some(&cafe_pos),
        None,
    )
    .await;
    let bill_refund = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/bills/{bill}/refunds"),
            Some(&cafe_pos),
            Some(json!({ "lines": [{ "line_no": 1, "quantity": 1 }], "reason": "Cold" })),
        )
        .await;
    let bill_refund = text(&bill_refund, "refund_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/restaurant/bill-refunds/{bill_refund}"),
        Some(cafe_bearer),
        None,
    )
    .await;
    scanpay_retail::db::record_bill_refund_decision(
        &pool,
        cafe,
        Uuid::now_v7(),
        "contract-walk",
        scanpay_retail::db::DecidedRefund {
            approval_id: Uuid::now_v7(),
            refund_id: bill_refund.parse().unwrap(),
            approved: true,
            approver_user_id: cafe_owner.user_id,
        },
    )
    .await
    .unwrap();
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/bill-refunds/{bill_refund}/execute"),
        Some(&cafe_pos),
        None,
    )
    .await;
    // V5: a third order of two dishes is split into two equal parts, and
    // the first part is paid on its own.
    let order = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": order })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 2 })),
    )
    .await;
    let parts = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/orders/{order}/split-bill"),
            Some(&cafe_pos),
            Some(json!({ "equal_parts": 2 })),
        )
        .await;
    let part = parts["bills"][0]["bill_id"].as_str().unwrap().to_owned();
    walk.expect(
        200,
        "POST",
        &format!("/v1/restaurant/bills/{part}/tenders"),
        Some(&cafe_pos),
        Some(json!({ "currency": "ZMW", "payable_minor": 4500,
                     "cash_received_minor": 4500, "change_minor": 0 })),
    )
    .await;
    // Until its last part is paid, the split is in the branch's unpaid bills.
    walk.expect(
        200,
        "GET",
        "/v1/restaurant/bills?limit=10",
        Some(&cafe_pos),
        None,
    )
    .await;
    // V32, M2: a fourth order's bill is paid by shares: half by card, a dish
    // held and released, then all that is left by mobile money.
    let order = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/restaurant/orders",
        Some(&cafe_pos),
        Some(json!({ "order_id": order })),
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/restaurant/orders/{order}/lines"),
        Some(&cafe_pos),
        Some(json!({ "product_id": dish, "quantity": 2 })),
    )
    .await;
    let bill = walk
        .expect(
            201,
            "POST",
            &format!("/v1/restaurant/orders/{order}/bill"),
            Some(&cafe_pos),
            None,
        )
        .await;
    let shares = format!("/v1/restaurant/bills/{}/shares", text(&bill, "bill_id"));
    for (body, method) in [
        (json!({ "kind": "equal", "people": 2 }), Some("card")),
        (json!({ "kind": "all" }), None),
        (json!({ "kind": "all" }), Some("mobile_money")),
    ] {
        let made = walk
            .expect(201, "POST", &shares, Some(&cafe_pos), Some(body))
            .await;
        let share = text(&made["share"], "share_id");
        let (uri, body) = match method {
            Some(method) => (
                format!("{shares}/{share}/tenders"),
                Some(json!({ "currency": "ZMW", "payable_minor": 4500,
                             "origin": "recorded_external", "method": method })),
            ),
            None => (format!("{shares}/{share}/release"), None),
        };
        let done = walk.expect(200, "POST", &uri, Some(&cafe_pos), body).await;
        if method.is_some() {
            let number = text(&done["share"], "receipt_number");
            let receipt = format!("/v1/restaurant/receipts/{number}");
            walk.expect(200, "GET", &receipt, Some(cafe_bearer), None)
                .await;
        }
    }
    // V32, M3: guests order from their phones, staff confirm, and a guest
    // holds a share of the bill.
    let guests = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/tables",
            Some(cafe_bearer),
            Some(json!({ "name": "Guests 1" })),
        )
        .await;
    let (guest_table, venue) = (text(&guests, "table_id"), text(&guests, "branch_id"));
    let settings = "/v1/restaurant/guest-settings";
    walk.expect(
        200,
        "PUT",
        settings,
        Some(cafe_bearer),
        Some(json!({ "branch_id": venue, "mode": "order", "till_id": cafe_till, "version": 0 })),
    )
    .await;
    walk.expect(200, "GET", settings, Some(cafe_bearer), None)
        .await;
    let codes = "/v1/restaurant/guest-codes";
    let code = walk
        .expect(
            201,
            "POST",
            codes,
            Some(cafe_bearer),
            Some(json!({ "table_id": guest_table })),
        )
        .await;
    let of_branch = format!("{codes}?branch_id={venue}");
    walk.expect(200, "GET", &of_branch, Some(cafe_bearer), None)
        .await;
    walk.guest = vec![
        ("guest-code", text(&code, "code")),
        ("guest-token", "g".repeat(43)),
    ];
    walk.expect(200, "GET", "/v1/guest/menu", None, None).await;
    let order_dish = json!([{ "product_id": dish, "quantity": 1, "note": "No salt" }]);
    let sent = Uuid::now_v7();
    let body = json!({ "guest_order_id": sent, "lines": order_dish });
    walk.expect(201, "POST", "/v1/guest/orders", None, Some(body))
        .await;
    let back = format!("/v1/guest/orders/{sent}/withdraw");
    walk.expect(200, "POST", &back, None, None).await;
    let waiting = "/v1/restaurant/guest-orders";
    for (answer, body) in [
        ("refuse", Some(json!({ "reason": "Table not ready" }))),
        ("confirm", None),
    ] {
        // A refused first order ends the visit; the next takes a new token.
        walk.guest[1].1 = answer.chars().cycle().take(43).collect();
        let sent = walk
            .expect(
                201,
                "POST",
                "/v1/guest/orders",
                None,
                Some(json!({ "guest_order_id": Uuid::now_v7(), "lines": order_dish })),
            )
            .await;
        walk.expect(200, "GET", waiting, Some(&cafe_pos), None)
            .await;
        let uri = format!("{waiting}/{}/{answer}", text(&sent, "guest_order_id"));
        walk.expect(200, "POST", &uri, Some(&cafe_pos), body).await;
    }
    walk.expect(200, "GET", "/v1/guest/sitting", None, None)
        .await;
    let tickets = walk
        .expect(200, "GET", "/v1/restaurant/tickets", Some(&cafe_pos), None)
        .await;
    let ticket = tickets["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ticket| ticket["table_id"] == guest_table.as_str())
        .expect("the kitchen has it");
    assert_eq!(ticket["lines"][0]["note"], "No salt");
    let bill_uri = format!("/v1/restaurant/orders/{}/bill", text(ticket, "order_id"));
    walk.expect(201, "POST", &bill_uri, Some(&cafe_pos), None)
        .await;
    walk.expect(
        201,
        "POST",
        "/v1/guest/bill-shares",
        None,
        Some(json!({ "kind": "all" })),
    )
    .await;
    let mine = walk
        .expect(200, "GET", "/v1/guest/sitting", None, None)
        .await;
    walk.guest.clear();
    // Everything waiting at the table is refused at once: nothing, here.
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/restaurant/sittings/{}/refuse-orders",
            text(&mine, "sitting_id")
        ),
        Some(&cafe_pos),
        Some(json!({ "reason": "Not seated" })),
    )
    .await;
    // A sitting no one confirmed is ended by staff.
    let other = walk
        .expect(
            201,
            "POST",
            "/v1/restaurant/tables",
            Some(cafe_bearer),
            Some(json!({ "name": "Guests 2" })),
        )
        .await;
    let code = walk
        .expect(
            201,
            "POST",
            codes,
            Some(cafe_bearer),
            Some(json!({ "table_id": text(&other, "table_id") })),
        )
        .await;
    walk.guest = vec![
        ("guest-code", text(&code, "code")),
        ("guest-token", "h".repeat(43)),
    ];
    let sent = walk
        .expect(
            201,
            "POST",
            "/v1/guest/orders",
            None,
            Some(json!({ "guest_order_id": Uuid::now_v7(), "lines": order_dish })),
        )
        .await;
    walk.guest.clear();
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/restaurant/sittings/{}/close",
            text(&sent, "sitting_id")
        ),
        Some(&cafe_pos),
        Some(json!({ "reason": "No one there" })),
    )
    .await;
    // The paid bills as CSV (V5, POS-18), for the Restaurant only.
    let bills_uri = format!("/v1/exports/restaurant-bills?{}", recent_days(&pool).await);
    walk.expect(200, "GET", &bills_uri, Some(cafe_bearer), None)
        .await;
    walk.expect(403, "GET", &bills_uri, Some(owner_bearer), None)
        .await;
    // And their paid-out refunds.
    let refunds_uri = format!(
        "/v1/exports/restaurant-bill-refunds?{}",
        recent_days(&pool).await
    );
    walk.expect(200, "GET", &refunds_uri, Some(cafe_bearer), None)
        .await;
    walk.expect(403, "GET", &refunds_uri, Some(owner_bearer), None)
        .await;

    // V2 in a Transit organization of its own (POS-26): a route is created
    // with its stops, listed (by a member and by a till), renamed and retired.
    let line_owner = testing::seed_user(&options, 8).await;
    let line = testing::seed_organization(&options, line_owner.user_id, "active").await;
    testing::seed_product(&options, line, scanpay_types::Product::Transit).await;
    let line_bearer = testing::seed_bound_bearer(&options, &line_owner, line).await;
    let line_bearer = line_bearer.as_str();
    let line_till = testing::seed_till(&options, line).await;
    let line_device =
        testing::seed_device(&options, line, line_till, Uuid::now_v7().as_bytes()).await;
    let line_pos = testing::seed_cashier_session(&options, &line_owner, line, line_device)
        .await
        .bearer;
    let route = walk
        .expect(
            201,
            "POST",
            "/v1/transit/routes",
            Some(line_bearer),
            Some(json!({ "name": "Lusaka - Kitwe",
                         "stops": ["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"] })),
        )
        .await;
    let route = text(&route, "route_id");
    walk.expect(200, "GET", "/v1/transit/routes", Some(line_bearer), None)
        .await;
    walk.expect(
        200,
        "GET",
        "/v1/transit/routes?include_retired=true",
        Some(&line_pos),
        None,
    )
    .await;
    walk.expect(403, "GET", "/v1/transit/routes", Some(owner_bearer), None)
        .await;
    walk.expect(
        200,
        "PATCH",
        &format!("/v1/transit/routes/{route}"),
        Some(line_bearer),
        Some(json!({ "name": "Lusaka - Kitwe express", "version": 1 })),
    )
    .await;
    // V2: a fare in force now and a scheduled one, listed by a till, and the
    // scheduled one cancelled.
    walk.expect(
        201,
        "POST",
        &format!("/v1/transit/routes/{route}/fares"),
        Some(line_bearer),
        Some(json!({ "origin": 1, "destination": 4, "amount_minor": 15000, "currency": "ZMW" })),
    )
    .await;
    let later_fare = walk
        .expect(
            201,
            "POST",
            &format!("/v1/transit/routes/{route}/fares"),
            Some(line_bearer),
            Some(
                json!({ "origin": 1, "destination": 4, "amount_minor": 17500,
                         "currency": "ZMW", "effective_from": "2099-01-01T00:00:00Z" }),
            ),
        )
        .await;
    let later_fare = text(&later_fare, "fare_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/routes/{route}/fares"),
        Some(&line_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/fares/{later_fare}/cancel"),
        Some(line_bearer),
        None,
    )
    .await;
    // V2: two trips are scheduled, listed and read (by a till); one departs
    // at the till, the other is cancelled, so the route can be retired.
    let first_trip = walk
        .expect(
            201,
            "POST",
            "/v1/transit/trips",
            Some(line_bearer),
            Some(json!({ "route_id": route, "departs_at": "2099-01-01T08:00:00Z", "seats": 65 })),
        )
        .await;
    let first_trip = text(&first_trip, "trip_id");
    let second_trip = walk
        .expect(
            201,
            "POST",
            "/v1/transit/trips",
            Some(line_bearer),
            Some(json!({ "route_id": route, "departs_at": "2099-01-02T08:00:00Z", "seats": 65 })),
        )
        .await;
    let second_trip = text(&second_trip, "trip_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/trips?route_id={route}&limit=10"),
        Some(&line_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/trips/{first_trip}"),
        Some(&line_pos),
        None,
    )
    .await;
    // V2: tickets on the first trip: one sale is paid at the till and its
    // ticket read (by a member) and validated; another is voided.
    walk.expect(
        201,
        "POST",
        &format!("/v1/tills/{line_till}/sessions"),
        Some(&line_pos),
        Some(json!({ "currency": "ZMW", "float_minor": 0 })),
    )
    .await;
    let ticket_sale = Uuid::now_v7();
    let sold = walk
        .expect(
            201,
            "POST",
            "/v1/transit/ticket-sales",
            Some(&line_pos),
            Some(json!({ "sale_id": ticket_sale, "trip_id": first_trip,
                         "tickets": [{ "origin": 1, "destination": 4 }] })),
        )
        .await;
    let ticket = sold["tickets"][0]["ticket_id"].as_str().unwrap().to_owned();
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/ticket-sales/{ticket_sale}"),
        Some(&line_pos),
        None,
    )
    .await;
    let ticket_paid = walk
        .expect(
            200,
            "POST",
            &format!("/v1/transit/ticket-sales/{ticket_sale}/tenders"),
            Some(&line_pos),
            Some(json!({ "currency": "ZMW", "payable_minor": 15000,
                         "cash_received_minor": 20000, "change_minor": 5000 })),
        )
        .await;
    // POS-08, POS-09: its receipt by number, then a reprint at the till.
    let ticket_number = text(&ticket_paid, "receipt_number");
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/receipts/{ticket_number}"),
        Some(line_bearer),
        None,
    )
    .await;
    walk.expect(
        201,
        "POST",
        &format!("/v1/transit/receipts/{ticket_number}/reprints"),
        Some(&line_pos),
        None,
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/tickets/{ticket}"),
        Some(line_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/tickets/{ticket}/validate"),
        Some(&line_pos),
        None,
    )
    .await;
    // V2: a second paid ticket is cancelled by an approved refund: asked for
    // at the till, read, decided (as workflow's approval would), paid out.
    let refunded_sale = Uuid::now_v7();
    let refunded = walk
        .expect(
            201,
            "POST",
            "/v1/transit/ticket-sales",
            Some(&line_pos),
            Some(json!({ "sale_id": refunded_sale, "trip_id": first_trip,
                         "tickets": [{ "origin": 1, "destination": 4 }] })),
        )
        .await;
    let refunded_ticket = refunded["tickets"][0]["ticket_id"]
        .as_str()
        .unwrap()
        .to_owned();
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/ticket-sales/{refunded_sale}/tenders"),
        Some(&line_pos),
        Some(json!({ "currency": "ZMW", "payable_minor": 15000,
                     "cash_received_minor": 15000, "change_minor": 0 })),
    )
    .await;
    let ticket_refund = walk
        .expect(
            201,
            "POST",
            &format!("/v1/transit/tickets/{refunded_ticket}/refunds"),
            Some(&line_pos),
            None,
        )
        .await;
    let ticket_refund = text(&ticket_refund, "refund_id");
    walk.expect(
        200,
        "GET",
        &format!("/v1/transit/ticket-refunds/{ticket_refund}"),
        Some(line_bearer),
        None,
    )
    .await;
    scanpay_retail::db::record_ticket_refund_decision(
        &pool,
        line,
        Uuid::now_v7(),
        "contract-walk",
        scanpay_retail::db::DecidedRefund {
            approval_id: Uuid::now_v7(),
            refund_id: ticket_refund.parse().unwrap(),
            approved: true,
            approver_user_id: line_owner.user_id,
        },
    )
    .await
    .unwrap();
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/ticket-refunds/{ticket_refund}/execute"),
        Some(&line_pos),
        None,
    )
    .await;
    // The paid tickets as CSV (V2, POS-18), for Transit only.
    let tickets_uri = format!("/v1/exports/transit-tickets?{}", recent_days(&pool).await);
    walk.expect(200, "GET", &tickets_uri, Some(line_bearer), None)
        .await;
    walk.expect(403, "GET", &tickets_uri, Some(owner_bearer), None)
        .await;
    let voided_sale = Uuid::now_v7();
    walk.expect(
        201,
        "POST",
        "/v1/transit/ticket-sales",
        Some(&line_pos),
        Some(json!({ "sale_id": voided_sale, "trip_id": first_trip,
                     "tickets": [{ "origin": 1, "destination": 4 }] })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/ticket-sales/{voided_sale}/void"),
        Some(&line_pos),
        Some(json!({ "reason": "Wrong trip" })),
    )
    .await;
    // V17: sales the till made offline are synced: one paid on arrival, two
    // held (a price that isn't the fare); the queue is read, one accepted
    // and one rejected (the Owner is the only member, so reviews their own).
    let (line_code, clock_ms): (String, i64) = sqlx::query_as(
        "SELECT code, (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
         FROM retail.tills WHERE id = $1",
    )
    .bind(line_till)
    .fetch_one(
        &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let offline = |counter: u32, amount: i64| {
        let made = u128::try_from(clock_ms).unwrap();
        let random = Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff;
        let id = Uuid::from_u128((made << 80) | (0x7u128 << 76) | (0x2u128 << 62) | random);
        (
            id,
            json!({ "sale_id": id, "trip_id": first_trip, "made_at_ms": clock_ms,
                    "provisional_reference": format!("P-{line_code}-{counter}"),
                    "tickets": [{ "origin": 1, "destination": 4, "amount_minor": amount,
                                  "boarded": false }],
                    "currency": "ZMW", "payable_minor": amount,
                    "cash_received_minor": amount, "change_minor": 0 }),
        )
    };
    let (_, synced) = offline(1, 15_000);
    walk.expect(
        201,
        "POST",
        "/v1/transit/sync/ticket-sales",
        Some(&line_pos),
        Some(synced),
    )
    .await;
    let (to_accept, held) = offline(2, 12_000);
    walk.expect(
        202,
        "POST",
        "/v1/transit/sync/ticket-sales",
        Some(&line_pos),
        Some(held),
    )
    .await;
    let (to_reject, held) = offline(3, 11_000);
    walk.expect(
        202,
        "POST",
        "/v1/transit/sync/ticket-sales",
        Some(&line_pos),
        Some(held),
    )
    .await;
    walk.expect(
        200,
        "GET",
        "/v1/transit/sync/held?status=held",
        Some(line_bearer),
        None,
    )
    .await;
    let review_key = Uuid::now_v7();
    stepped_up(
        &options,
        line_bearer,
        "accept_held_ticket_sale",
        &review_key.to_string(),
    )
    .await;
    walk.expect_keyed(
        200,
        "POST",
        &format!("/v1/transit/sync/held/{to_accept}/accept"),
        Some(line_bearer),
        None,
        review_key,
    )
    .await;
    let review_key = Uuid::now_v7();
    stepped_up(
        &options,
        line_bearer,
        "reject_held_ticket_sale",
        &review_key.to_string(),
    )
    .await;
    walk.expect_keyed(
        200,
        "POST",
        &format!("/v1/transit/sync/held/{to_reject}/reject"),
        Some(line_bearer),
        Some(json!({ "reason": "Sold twice" })),
        review_key,
    )
    .await;
    // APR-05: what the line's only member decided alone is listed.
    let uri = format!(
        "/v1/reports/self-reviewed-sales?{}",
        recent_days(&pool).await
    );
    let alone = walk.expect(200, "GET", &uri, Some(line_bearer), None).await;
    assert_eq!(alone["self_reviewed_sales"].as_array().unwrap().len(), 2);
    let own = pending_approval(&pool, line, line_owner.user_id).await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/approvals/{own}/approve"),
        Some(line_bearer),
        Some(json!({ "reason": "counted twice" })),
    )
    .await;
    let uri = "/v1/approvals/self-approved";
    let alone = walk.expect(200, "GET", uri, Some(line_bearer), None).await;
    assert_eq!(alone["self_approved"][0]["approval_id"], json!(own));
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/trips/{first_trip}/depart"),
        Some(&line_pos),
        Some(json!({ "version": 1 })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/trips/{second_trip}/cancel"),
        Some(line_bearer),
        Some(json!({ "version": 1, "reason": "No driver" })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/transit/routes/{route}/retire"),
        Some(line_bearer),
        Some(json!({ "version": 2 })),
    )
    .await;

    // TEAM-05: with a second Owner, a promotion to Finance needs the
    // caller's step-up for that command and key, and waits for the other
    // Owner; its requester withdraws it.
    let second_owner = testing::seed_user(&options, 5).await;
    testing::seed_member(&options, org, second_owner.user_id, "owner", "active").await;
    let request_key = Uuid::now_v7();
    let challenge = walk
        .expect(
            201,
            "POST",
            "/v1/sessions/step-up/challenges",
            Some(owner_bearer),
            Some(json!({ "action": "change_member_role", "request_key": request_key })),
        )
        .await;
    let challenge = text(&challenge, "challenge");
    walk.expect(
        200,
        "POST",
        "/v1/sessions/step-up",
        Some(owner_bearer),
        Some(json!({
            "challenge": challenge,
            "action": "change_member_role",
            "request_key": request_key,
            "signature": owner_key.sign(&StepUpChallenge::signed_message(
                StepUpAction::ChangeMemberRole,
                request_key,
                &challenge,
            )),
        })),
    )
    .await;
    let pending = walk
        .expect_keyed(
            202,
            "POST",
            &format!("{member}/role"),
            Some(owner_bearer),
            Some(json!({ "role_code": "finance" })),
            request_key,
        )
        .await;
    walk.expect(
        200,
        "GET",
        "/v1/role-change-requests",
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!(
            "/v1/role-change-requests/{}/withdraw",
            text(&pending, "request_id")
        ),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("{member}/role"),
        Some(owner_bearer),
        Some(json!({ "role_code": "viewer" })),
    )
    .await;
    // U6: a member's home branch is set, then listed by it and cleared.
    walk.expect(
        200,
        "POST",
        &format!("{member}/home-branch"),
        Some(owner_bearer),
        Some(json!({ "branch_id": branch })),
    )
    .await;
    walk.expect(
        200,
        "GET",
        &format!("/v1/members?branch_id={branch}"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("{member}/home-branch"),
        Some(owner_bearer),
        Some(json!({ "branch_id": null })),
    )
    .await;
    for change in ["suspend", "reinstate", "remove"] {
        walk.expect(
            200,
            "POST",
            &format!("{member}/{change}"),
            Some(owner_bearer),
            None,
        )
        .await;
    }

    // A second terminal: its cashier session revoked, then the device.
    let spare_key = Key::new(43);
    let spare = enroll(&mut walk, owner_bearer, &till, &spare_key).await;
    // ...where the cashier signs in with a PIN (slice 1), set from their own
    // fresh sign-in, after the till asks for a challenge with no token and
    // lists who may sign in.
    walk.expect(
        200,
        "POST",
        "/v1/me/pin",
        Some(&cashier.bearer),
        Some(json!({ "pin": "2580" })),
    )
    .await;
    let challenge = walk
        .expect(
            201,
            "POST",
            &format!("/v1/devices/{spare}/challenges"),
            None,
            None,
        )
        .await;
    let challenge = text(&challenge, "challenge");
    let signature = spare_key.sign(&CashierChallenge::signed_message(&challenge));
    walk.expect(
        200,
        "POST",
        &format!("/v1/devices/{spare}/sign-in-list"),
        None,
        Some(json!({ "challenge": challenge, "signature": signature })),
    )
    .await;
    let started = walk
        .expect(
            201,
            "POST",
            "/v1/cashier-sessions/pin",
            None,
            Some(json!({
                "device_id": spare,
                "challenge": challenge,
                "signature": signature,
                "user_id": cashier.user_id,
                "pin": "2580",
            })),
        )
        .await;
    let spare_session = text(&started, "cashier_session_id");
    // The cashier's PIN locks; the Owner unlocks it at the till with their
    // own PIN (slice 2 part 3).
    walk.expect(
        200,
        "POST",
        "/v1/me/pin",
        Some(&owner.bearer),
        Some(json!({ "pin": "3691" })),
    )
    .await;
    // And at that till they see what a cash difference comes to, then decide.
    let difference = pending_approval(&pool, org, cashier.user_id).await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/approvals/{difference}/view"),
        Some(&pos),
        Some(json!({ "approver": { "user_id": owner.user_id, "pin": "3691" } })),
    )
    .await;
    lock_pin(cashier.user_id).await;
    let challenge = walk
        .expect(
            201,
            "POST",
            &format!("/v1/devices/{spare}/challenges"),
            None,
            None,
        )
        .await;
    let challenge = text(&challenge, "challenge");
    let signature = spare_key.sign(&CashierChallenge::signed_message(&challenge));
    walk.expect(
        200,
        "POST",
        &format!("/v1/devices/{spare}/pin-unlock"),
        None,
        Some(json!({
            "challenge": challenge,
            "signature": signature,
            "user_id": cashier.user_id,
            "approver": { "user_id": owner.user_id, "pin": "3691" },
        })),
    )
    .await;
    walk.expect(
        200,
        "POST",
        &format!("/v1/cashier-sessions/{spare_session}/revoke"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "DELETE",
        &format!("/v1/devices/{spare}"),
        Some(owner_bearer),
        None,
    )
    .await;
    walk.expect(
        200,
        "DELETE",
        "/v1/cashier-sessions/current",
        Some(&pos),
        None,
    )
    .await;

    let missing: Vec<String> = contract()
        .operations()
        .filter(|&(method, template)| {
            !walk
                .covered
                .iter()
                .any(|(m, t, status)| m == method && t == template && (200..300).contains(status))
        })
        .map(|(method, template)| format!("{} {template}", method.to_uppercase()))
        .collect();
    assert!(
        missing.is_empty(),
        "no checked success response for: {missing:?}"
    );
}
