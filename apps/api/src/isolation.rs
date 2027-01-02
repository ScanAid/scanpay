//! R8 (organization isolation), G0's cross-tenant criterion (06 §4): every
//! operation the API documents is sent by a member of another organization,
//! through the router the server mounts, as the real `scanpay_app` role.
//!
//! - An operation that names organization A's record answers B exactly as it
//!   answers an id nobody holds: the same status and refusal code, so B learns
//!   nothing, not even that the record exists.
//! - A list B reads never holds A's records.
//! - A code or id A already uses is free for B (they are unique per
//!   organization).
//! - Afterwards A's records are as they were.
//!
//! Every documented operation is either exercised here or exempt below with
//! its reason; a new endpoint fails this suite until it gets a case.

use std::{collections::BTreeSet, net::SocketAddr};

use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use scanpay_shared::domain::auth::AuthKey;
use scanpay_tx::{
    OutboxEvent,
    testing::{self, SeededUser},
};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use tower::ServiceExt;
use uuid::Uuid;

use crate::sign_in::OtpDelivery;

/// Operations with no organization's record to reach, and why.
const EXEMPT: &[(&str, &str, &str)] = &[
    ("get", "/health", "no data"),
    ("get", "/docs", "the API description; local and dev only"),
    (
        "get",
        "/docs/openapi.yaml",
        "the API description; local and dev only",
    ),
    (
        "post",
        "/v1/auth/otp",
        "before any organization; keyed by phone",
    ),
    (
        "post",
        "/v1/auth/otp/verify",
        "before any organization; keyed by challenge",
    ),
    (
        "post",
        "/v1/sessions/refresh",
        "the refresh token is the credential",
    ),
    (
        "post",
        "/v1/me/pin",
        "a person's own PIN, one per person in no organization (slice 1)",
    ),
    (
        "post",
        "/v1/devices/{id}/sign-in-list",
        "no token: the organization is the signing device's; pin::tests shows another organization's till lists only its own people",
    ),
    (
        "post",
        "/v1/devices/{id}/pin-unlock",
        "no token: the organization is the signing device's; pin::tests refuses another organization's member member_not_found and leaves their PIN locked",
    ),
    (
        "post",
        "/v1/cashier-sessions/pin",
        "no token: the organization is the signing device's; pin::tests refuses another organization's member pin_invalid",
    ),
    (
        "get",
        "/v1/guest/sitting",
        "no sign-in: the phone's token names its own sitting, and the request names nothing else",
    ),
    (
        "post",
        "/v1/guest/bill-shares",
        "no sign-in: the phone's token names its own sitting, whose bill alone it reaches; guest_ordering tests",
    ),
    (
        "post",
        "/v1/organizations",
        "ScanPay staff create a new organization; it names no existing one",
    ),
    (
        "post",
        "/v1/staff-invitations",
        "ScanPay staff work outside any organization (slice R2b)",
    ),
    (
        "get",
        "/v1/staff-invitations",
        "ScanPay staff work outside any organization (slice R2b)",
    ),
    (
        "post",
        "/v1/staff-invitations/{id}/revoke",
        "ScanPay staff work outside any organization (slice R2b)",
    ),
    (
        "post",
        "/v1/staff-invitations/{id}/accept",
        "a staff invitation names a phone, never an organization",
    ),
    (
        "get",
        "/v1/me/staff-invitations",
        "the caller's own staff invitations; no organization",
    ),
    (
        "get",
        "/v1/staff-grants",
        "ScanPay staff work outside any organization (slice R2b)",
    ),
    (
        "post",
        "/v1/staff-grants/{id}/revoke",
        "ScanPay staff work outside any organization (slice R2b)",
    ),
    (
        "post",
        "/v1/devices",
        "the enrollment code is the credential; the caller names no organization",
    ),
    (
        "post",
        "/v1/device-enrollment-codes/check",
        "no token: the connect reference and code are the credential; the caller names no organization (slice 2b)",
    ),
    (
        "delete",
        "/v1/cashier-sessions/current",
        "acts only on the caller's own cashier token",
    ),
    (
        "post",
        "/v1/sessions/step-up/challenges",
        "acts only on the caller's own session; names no organization",
    ),
    (
        "post",
        "/v1/sessions/step-up",
        "acts only on the caller's own session; names no organization",
    ),
];

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_api_isolation_test"))
        .await
        .clone()
}

/// The documented operations, as (`get`, `/v1/tills`) pairs.
fn documented() -> BTreeSet<(String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let spec = std::fs::read_to_string(root.join("../../docs/api/openapi.yaml")).unwrap();
    let mut operations = BTreeSet::new();
    let mut path = None;
    for line in spec.lines() {
        if line.starts_with("  /") && line.ends_with(':') {
            path = Some(line.trim().trim_end_matches(':').to_owned());
        } else if !line.starts_with(' ') {
            path = None;
        } else if let Some(path) = &path
            && let Some(method) = line.strip_prefix("    ").and_then(|l| l.strip_suffix(':'))
            && ["get", "post", "put", "patch", "delete"].contains(&method)
        {
            operations.insert((method.to_owned(), path.clone()));
        }
    }
    assert!(!operations.is_empty());
    operations
}

#[test]
fn every_exemption_names_a_documented_operation() {
    let documented = documented();
    for (method, path, _) in EXEMPT {
        assert!(
            documented.contains(&((*method).to_owned(), (*path).to_owned())),
            "{method} {path} is exempt but not documented"
        );
    }
}

struct Client {
    router: Router,
    exercised: BTreeSet<(String, String)>,
    /// The table's code and the phone's token a restaurant's guest presents,
    /// while set.
    guest: Option<(String, String)>,
}

struct Answer {
    status: StatusCode,
    body: Value,
}

impl Answer {
    fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or_default()
    }

    fn text(&self) -> String {
        // An export's body is CSV, kept as it came.
        match &self.body {
            Value::String(text) => text.clone(),
            body => body.to_string(),
        }
    }
}

impl Client {
    /// Sends one request. `operation`, if given, is the documented path it
    /// exercises.
    async fn send(
        &mut self,
        operation: Option<&str>,
        method: &str,
        uri: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> Answer {
        if let Some(operation) = operation {
            self.exercised
                .insert((method.to_ascii_lowercase(), operation.to_owned()));
        }
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", bearer)
            .header("idempotency-key", Uuid::now_v7().to_string());
        if let Some((code, token)) = &self.guest {
            request = request
                .header("guest-code", code)
                .header("guest-token", token);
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
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        Answer { status, body }
    }

    /// A's own request, which must succeed: the response body.
    async fn own(&mut self, method: &str, uri: &str, bearer: &str, body: Option<Value>) -> Value {
        let sent = body.clone().unwrap_or_default();
        let answer = self.send(None, method, uri, bearer, body).await;
        assert!(
            answer.status.is_success(),
            "{method} {uri} with {sent}: {} {}",
            answer.status,
            answer.text()
        );
        answer.body
    }

    /// B sends `operation` naming A's record (`theirs`) and naming a record
    /// nobody holds (`unknown`): both answers must be the same refusal.
    async fn as_unknown(
        &mut self,
        method: &str,
        operation: &str,
        theirs: (&str, Option<Value>),
        unknown: (&str, Option<Value>),
        bearer: &str,
    ) {
        let a = self
            .send(Some(operation), method, theirs.0, bearer, theirs.1)
            .await;
        let b = self.send(None, method, unknown.0, bearer, unknown.1).await;
        assert!(
            a.status.is_client_error(),
            "{method} {} answered another organization {} {}",
            theirs.0,
            a.status,
            a.text()
        );
        assert_eq!(
            (a.status, a.code()),
            (b.status, b.code()),
            "{method} {operation}: A's record answered unlike an unknown one ({} / {})",
            a.text(),
            b.text()
        );
    }

    /// B reads a list: it must succeed and hold none of `theirs`.
    async fn lists_none(&mut self, operation: &str, uri: &str, bearer: &str, theirs: &[&str]) {
        let answer = self.send(Some(operation), "GET", uri, bearer, None).await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "GET {uri}: {}",
            answer.text()
        );
        let text = answer.text();
        for id in theirs {
            assert!(
                !text.contains(id),
                "GET {uri} showed another organization's {id}"
            );
        }
    }
}

async fn member(options: &PgConnectOptions, org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = testing::seed_user(options, n).await;
    testing::seed_member(options, org, seeded.user_id, role, "active").await;
    seeded
}

/// `who`'s cashier bearer at a new terminal of `till`: (bearer, device,
/// cashier session).
async fn at_till(
    options: &PgConnectOptions,
    who: &SeededUser,
    org: OrganizationId,
    till: Uuid,
) -> (String, Uuid, Uuid) {
    let device = testing::seed_device(options, org, till, Uuid::now_v7().as_bytes()).await;
    let cashier = testing::seed_cashier_session(options, who, org, device).await;
    (cashier.bearer, device, cashier.cashier_session_id)
}

/// A pending variance approval in `org`, as workflow records one from
/// retail's event.
async fn pending_approval(pool: &PgPool, org: OrganizationId, counter: Uuid) -> Uuid {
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
        correlation_id: "req-isolation".to_owned(),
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
    superuser_scalar(
        "SELECT id FROM workflow.approval_requests WHERE subject_ref = $1",
        count,
        None,
    )
    .await
}

/// One id read as superuser: `$1` and, if given, `$2`.
async fn superuser_scalar(sql: &'static str, first: Uuid, second: Option<Uuid>) -> Uuid {
    let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options().await)
        .await
        .unwrap();
    let mut query = sqlx::query_scalar(sql).bind(first);
    if let Some(second) = second {
        query = query.bind(second);
    }
    query.fetch_one(&mut conn).await.unwrap()
}

/// workflow's approval of a bill's refund, as the worker would deliver it.
async fn approve_bill_refund(options: &PgConnectOptions, pool: &PgPool, refund: &str) {
    let refund: Uuid = refund.parse().unwrap();
    let (org, asker): (Uuid, Uuid) = sqlx::query_as(
        "SELECT organization_id, requested_by_user_id FROM retail.restaurant_bill_refunds \
         WHERE id = $1",
    )
    .bind(refund)
    .fetch_one(
        &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(options)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    scanpay_retail::db::record_bill_refund_decision(
        pool,
        org.to_string().parse().unwrap(),
        Uuid::now_v7(),
        "isolation",
        scanpay_retail::db::DecidedRefund {
            approval_id: Uuid::now_v7(),
            refund_id: refund,
            approved: true,
            approver_user_id: asker,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn r08_no_operation_reaches_another_organizations_records() {
    let options = options().await;
    let pool = testing::app_pool(&options, 4).await;
    let routes = crate::api_routes(
        &pool,
        crate::Secrets {
            auth_key: &AuthKey::new(&[7; 32]).unwrap(),
            pin_pepper: &scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap(),
        },
        OtpDelivery::Unavailable,
        crate::client::TrustedProxies::default(),
        crate::limits::Limits::unlimited(),
        crate::limits::SignInLimits::unlimited(),
        crate::Switches {
            recorded_tenders: true,
            ..Default::default()
        },
    );
    let mut client = Client {
        router: crate::app(routes).layer(MockConnectInfo(SocketAddr::from(([10, 2, 0, 1], 4000)))),
        exercised: BTreeSet::new(),
        guest: None,
    };

    // Organization A, with one of everything, made through the API.
    let a_owner = testing::seed_user(&options, 1).await;
    let a = testing::seed_organization(&options, a_owner.user_id, "active").await;
    let a_bearer = testing::seed_bound_bearer(&options, &a_owner, a).await;
    let a_cashier = member(&options, a, 2, "cashier").await;
    let a_member = superuser_scalar(
        "SELECT id FROM organization.memberships WHERE organization_id = $1 AND user_id = $2",
        a.as_uuid(),
        Some(a_cashier.user_id),
    )
    .await;
    let till = client
        .own(
            "POST",
            "/v1/tills",
            &a_bearer,
            Some(json!({"code": "T01", "name": "Front"})),
        )
        .await["till_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let till_id: Uuid = till.parse().unwrap();
    let branch = client
        .own(
            "POST",
            "/v1/branches",
            &a_bearer,
            Some(json!({"code": "KW1", "name": "Kitwe"})),
        )
        .await["branch_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let customer = client
        .own(
            "POST",
            "/v1/customers",
            &a_bearer,
            Some(json!({"name": "Mulenga Banda", "phone": "0971110302",
                        "customer_informed": true})),
        )
        .await["customer_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tax_rate = client
        .own(
            "POST",
            "/v1/tax-rates",
            &a_bearer,
            Some(json!({"rate_percent": "16"})),
        )
        .await["tax_rate_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let product = client
        .own(
            "POST",
            "/v1/products",
            &a_bearer,
            Some(
                json!({"name": "Soda", "unit_price_minor": 1500, "currency": "ZMW",
                        "sku": "soda-500", "barcode": "6001234567890"}),
            ),
        )
        .await["product_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (a_pos, device, cashier_session) = at_till(&options, &a_cashier, a, till_id).await;
    let till_session = client
        .own(
            "POST",
            &format!("/v1/tills/{till}/sessions"),
            &a_pos,
            Some(json!({"currency": "ZMW", "float_minor": 0})),
        )
        .await["till_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let line = json!([{"product_id": product, "quantity": 1}]);
    let open_sale = Uuid::now_v7().to_string();
    client
        .own(
            "POST",
            "/v1/sales",
            &a_pos,
            Some(json!({"sale_id": open_sale, "lines": line})),
        )
        .await;
    // POS-22: a sale held for review in A's queue.
    let held_a = {
        let made = i64::try_from(Uuid::now_v7().as_u128() >> 80).unwrap() - 80 * 60 * 60 * 1000;
        let id = Uuid::from_u128(
            (u128::try_from(made).unwrap() << 80)
                | (0x7u128 << 76)
                | (0x2u128 << 62)
                | (Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff),
        );
        let held = client
            .own(
                "POST",
                "/v1/sync/sales",
                &a_pos,
                Some(json!({"sale_id": id, "made_at_ms": made,
                            "provisional_reference": "P-T01-000001",
                            "lines": [{"product_id": product, "quantity": 1, "unit_price_minor": 1500}],
                            "currency": "ZMW", "payable_minor": 1500,
                            "cash_received_minor": 1500, "change_minor": 0})),
            )
            .await;
        assert_eq!(held["status"], "held_for_review");
        id.to_string()
    };
    let sold = Uuid::now_v7().to_string();
    client
        .own(
            "POST",
            "/v1/sales",
            &a_pos,
            Some(json!({"sale_id": sold, "lines": line})),
        )
        .await;
    let receipt = client
        .own(
            "POST",
            &format!("/v1/sales/{sold}/tenders"),
            &a_pos,
            Some(json!({"currency": "ZMW", "payable_minor": 1500,
                        "cash_received_minor": 1500, "change_minor": 0})),
        )
        .await["receipt_number"]
        .as_str()
        .unwrap()
        .to_owned();
    let returned = client
        .own(
            "POST",
            "/v1/returns",
            &a_bearer,
            Some(
                json!({"sale_id": sold, "lines": [{"line_no": 1, "quantity": 1}],
                        "reason": "damaged"}),
            ),
        )
        .await["return_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let refund = client
        .own(
            "POST",
            "/v1/cash-refunds",
            &a_pos,
            Some(json!({"return_id": returned, "currency": "ZMW", "amount_minor": 1500})),
        )
        .await["refund_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let approval = pending_approval(&pool, a, a_cashier.user_id)
        .await
        .to_string();
    let invitation = client
        .own(
            "POST",
            "/v1/invitations",
            &a_bearer,
            Some(json!({"phone": "+260970000123", "role_code": "viewer"})),
        )
        .await["invitation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // A founding claim on A, as ScanPay staff leave one for an owner's phone.
    let founding_claim = superuser_scalar(
        "INSERT INTO shared.founding_claims \
         (id, organization_id, phone_e164, legal_name, tpin, product, status, \
          created_by_user_id, created_at, expires_at, version) \
         VALUES (gen_random_uuid(), $1, '+260970000124', 'Test Organization Ltd', '1002003004', \
                 'retail', 'pending', $2, clock_timestamp(), \
                 clock_timestamp() + interval '30 days', 1) \
         RETURNING id",
        a.as_uuid(),
        Some(a_owner.user_id),
    )
    .await
    .to_string();
    // A staff request on A's Owner, as `manage_owners` staff leave one.
    let owner_action = superuser_scalar(
        "INSERT INTO shared.owner_actions \
         (id, organization_id, kind, owner_user_id, identity_check, reason, \
          requested_by_user_id, status, created_at, version) \
         VALUES (gen_random_uuid(), $1, 'suspend', $2, 'document_in_person', 'test', \
                 (SELECT id FROM shared.users WHERE id <> $2 LIMIT 1), 'pending', \
                 clock_timestamp(), 1) \
         RETURNING id",
        a.as_uuid(),
        Some(a_owner.user_id),
    )
    .await
    .to_string();
    // TEAM-05: with a second Owner, A's Owner asks to make the cashier
    // Finance, which waits for approval.
    member(&options, a, 4, "owner").await;
    let a_signed_in = {
        let token: scanpay_tx::AccessToken =
            a_bearer.strip_prefix("Bearer ").unwrap().parse().unwrap();
        scanpay_tx::authenticate(&pool, &token)
            .await
            .unwrap()
            .unwrap()
    };
    let promote_key: scanpay_types::IdempotencyKey = Uuid::now_v7().to_string().parse().unwrap();
    testing::seed_step_up(&options, &a_signed_in, "change_member_role", promote_key).await;
    let role_request = match scanpay_organization::db::team::change_member_role(
        &pool,
        &a_signed_in,
        promote_key,
        "req-isolation",
        a_member,
        scanpay_organization::domain::team::Role::Finance,
    )
    .await
    .unwrap()
    .outcome
    {
        scanpay_tx::Outcome::Succeeded(result) => result["request_id"].as_str().unwrap().to_owned(),
        other => panic!("a pending role change, got {other:?}"),
    };
    let (device, cashier_session, a_member) = (
        device.to_string(),
        cashier_session.to_string(),
        a_member.to_string(),
    );

    // A's sale counted in A's reports, as the worker would.
    scanpay_retail::db::count_in_reports(
        &pool,
        a,
        Uuid::now_v7(),
        "req-isolation",
        scanpay_retail::db::Counted::Sale(sold.parse().unwrap()),
    )
    .await
    .unwrap();

    // Organization B: an Owner, and the Owner at B's own terminal.
    let b_owner = testing::seed_user(&options, 3).await;
    let b = testing::seed_organization(&options, b_owner.user_id, "active").await;
    let b_bearer = testing::seed_bound_bearer(&options, &b_owner, b).await;
    let b_till = testing::seed_till(&options, b).await;
    let (b_pos, _, _) = at_till(&options, &b_owner, b, b_till).await;
    let b_product = client
        .own(
            "POST",
            "/v1/products",
            &b_bearer,
            Some(json!({"name": "Bread", "unit_price_minor": 2000, "currency": "ZMW"})),
        )
        .await["product_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .own(
            "POST",
            &format!("/v1/tills/{b_till}/sessions"),
            &b_pos,
            Some(json!({"currency": "ZMW", "float_minor": 0})),
        )
        .await;
    // A's SKU and barcode are free in B, so a file holding them names nothing of
    // A's.
    let file = "name,price,sku,barcode\nSoda,15,soda-500,6001234567890\n";
    let imported = client
        .send(
            Some("/v1/products/import"),
            "POST",
            "/v1/products/import",
            &b_bearer,
            Some(json!(file)),
        )
        .await;
    assert_eq!(imported.status, StatusCode::CREATED, "{}", imported.text());
    let nobody = || Uuid::now_v7().to_string();
    let theirs = [
        till.as_str(),
        &product,
        &device,
        &cashier_session,
        &till_session,
        &open_sale,
        &sold,
        &receipt,
        &returned,
        &refund,
        &approval,
        &invitation,
        &founding_claim,
        &a_member,
        &role_request,
        &branch,
        &customer,
    ];

    // Tills.
    client
        .lists_none("/v1/tills", "/v1/tills", &b_bearer, &theirs)
        .await;
    let code_reused = client
        .send(
            Some("/v1/tills"),
            "POST",
            "/v1/tills",
            &b_bearer,
            Some(json!({"code": "T01", "name": "Front"})),
        )
        .await;
    assert_eq!(
        code_reused.status,
        StatusCode::CREATED,
        "{}",
        code_reused.text()
    );

    // Branches: B has its own default branch, but none of A's.
    client
        .lists_none("/v1/branches", "/v1/branches", &b_bearer, &theirs)
        .await;
    let code_reused = client
        .send(
            Some("/v1/branches"),
            "POST",
            "/v1/branches",
            &b_bearer,
            Some(json!({"code": "KW1", "name": "Kitwe"})),
        )
        .await;
    assert_eq!(
        code_reused.status,
        StatusCode::CREATED,
        "{}",
        code_reused.text()
    );
    client
        .as_unknown(
            "PATCH",
            "/v1/branches/{id}",
            (
                &format!("/v1/branches/{branch}"),
                Some(json!({"name": "Mine now"})),
            ),
            (
                &format!("/v1/branches/{}", nobody()),
                Some(json!({"name": "Mine now"})),
            ),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/branches/{id}",
            (&format!("/v1/branches/{branch}"), None),
            (&format!("/v1/branches/{}", nobody()), None),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/branches/{id}/connect-ref",
            (&format!("/v1/branches/{branch}/connect-ref"), None),
            (&format!("/v1/branches/{}/connect-ref", nobody()), None),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/branches/{id}/close",
            (&format!("/v1/branches/{branch}/close"), None),
            (&format!("/v1/branches/{}/close", nobody()), None),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "PATCH",
            "/v1/tills/{id}",
            (
                &format!("/v1/tills/{till}"),
                Some(json!({"branch_id": nobody()})),
            ),
            (
                &format!("/v1/tills/{}", nobody()),
                Some(json!({"branch_id": nobody()})),
            ),
            &b_bearer,
        )
        .await;

    // Tax rates: B sees none of A's.
    client
        .lists_none("/v1/tax-rates", "/v1/tax-rates", &b_bearer, &[&tax_rate])
        .await;

    // B sets a rate of its own, and it changes nothing for A.
    let own_rate = client
        .send(
            Some("/v1/tax-rates"),
            "POST",
            "/v1/tax-rates",
            &b_bearer,
            Some(json!({"rate_percent": "7.5"})),
        )
        .await;
    assert_eq!(own_rate.status, StatusCode::CREATED, "{}", own_rate.text());
    let a_rates = client
        .send(
            Some("/v1/tax-rates"),
            "GET",
            "/v1/tax-rates",
            &a_bearer,
            None,
        )
        .await;
    assert!(a_rates.text().contains("16.00") && !a_rates.text().contains("7.50"));

    // Restaurant routes need organizations that run Restaurant (POS-26: one
    // product each), so two more: C with the records, D the outsider.
    let mut cafes = Vec::new();
    for n in [5, 6] {
        let owner = testing::seed_user(&options, n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, scanpay_types::Product::Restaurant).await;
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        let till = testing::seed_till(&options, org).await;
        let (pos, _, _) = at_till(&options, &owner, org, till).await;
        client
            .own(
                "POST",
                &format!("/v1/tills/{till}/sessions"),
                &pos,
                Some(json!({"currency": "ZMW", "float_minor": 0})),
            )
            .await;
        let dish = client
            .own(
                "POST",
                "/v1/products",
                &bearer,
                Some(json!({"name": "Chips", "unit_price_minor": 2500, "currency": "ZMW"})),
            )
            .await["product_id"]
            .as_str()
            .unwrap()
            .to_owned();
        cafes.push((bearer, pos, dish));
    }
    let (d_bearer, d_pos, d_product) = cafes.pop().unwrap();
    let (c_bearer, c_pos, c_product) = cafes.pop().unwrap();

    // Restaurant tables: D sees none of C's, may use the same name, and can't
    // rename or close one.
    let table = client
        .own(
            "POST",
            "/v1/restaurant/tables",
            &c_bearer,
            Some(json!({"name": "T1"})),
        )
        .await["table_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .lists_none(
            "/v1/restaurant/tables",
            "/v1/restaurant/tables?include_closed=true",
            &d_bearer,
            &[&table],
        )
        .await;
    client
        .lists_none(
            "/v1/restaurant/tables",
            "/v1/restaurant/tables?include_closed=true",
            &d_pos,
            &[&table],
        )
        .await;
    let same_name = client
        .send(
            Some("/v1/restaurant/tables"),
            "POST",
            "/v1/restaurant/tables",
            &d_bearer,
            Some(json!({"name": "T1"})),
        )
        .await;
    assert_eq!(
        same_name.status,
        StatusCode::CREATED,
        "{}",
        same_name.text()
    );
    client
        .as_unknown(
            "PATCH",
            "/v1/restaurant/tables/{id}",
            (
                &format!("/v1/restaurant/tables/{table}"),
                Some(json!({"name": "Mine now", "version": 1})),
            ),
            (
                &format!("/v1/restaurant/tables/{}", nobody()),
                Some(json!({"name": "Mine now", "version": 1})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/tables/{id}/close",
            (
                &format!("/v1/restaurant/tables/{table}/close"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/restaurant/tables/{}/close", nobody()),
                Some(json!({"version": 1})),
            ),
            &d_bearer,
        )
        .await;

    // Restaurant orders: D's terminal can't open one at C's table, nor read,
    // change or cancel C's order; each answers as for an unknown one.
    let a_table = client
        .own(
            "POST",
            "/v1/restaurant/tables",
            &c_bearer,
            Some(json!({"name": "T2"})),
        )
        .await["table_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let order = Uuid::now_v7().to_string();
    client
        .own(
            "POST",
            "/v1/restaurant/orders",
            &c_pos,
            Some(json!({"order_id": order, "table_id": a_table})),
        )
        .await;
    client
        .own(
            "POST",
            &format!("/v1/restaurant/orders/{order}/lines"),
            &c_pos,
            Some(json!({"product_id": c_product, "quantity": 1})),
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders",
            (
                "/v1/restaurant/orders",
                Some(json!({"order_id": Uuid::now_v7(), "table_id": a_table})),
            ),
            (
                "/v1/restaurant/orders",
                Some(json!({"order_id": Uuid::now_v7(), "table_id": nobody()})),
            ),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/orders/{id}",
            (&format!("/v1/restaurant/orders/{order}"), None),
            (&format!("/v1/restaurant/orders/{}", nobody()), None),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/lines",
            (
                &format!("/v1/restaurant/orders/{order}/lines"),
                Some(json!({"product_id": d_product, "quantity": 1})),
            ),
            (
                &format!("/v1/restaurant/orders/{}/lines", nobody()),
                Some(json!({"product_id": d_product, "quantity": 1})),
            ),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "PATCH",
            "/v1/restaurant/orders/{id}/lines/{line_no}",
            (
                &format!("/v1/restaurant/orders/{order}/lines/1"),
                Some(json!({"quantity": 2})),
            ),
            (
                &format!("/v1/restaurant/orders/{}/lines/1", nobody()),
                Some(json!({"quantity": 2})),
            ),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "DELETE",
            "/v1/restaurant/orders/{id}/lines/{line_no}",
            (&format!("/v1/restaurant/orders/{order}/lines/1"), None),
            (&format!("/v1/restaurant/orders/{}/lines/1", nobody()), None),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/cancel",
            (
                &format!("/v1/restaurant/orders/{order}/cancel"),
                Some(json!({"reason": "not mine"})),
            ),
            (
                &format!("/v1/restaurant/orders/{}/cancel", nobody()),
                Some(json!({"reason": "not mine"})),
            ),
            &d_pos,
        )
        .await;
    // Nor can D's Owner from the workspace (V5, 27 Dec 2026).
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/cancel",
            (
                &format!("/v1/restaurant/orders/{order}/cancel"),
                Some(json!({"reason": "not mine"})),
            ),
            (
                &format!("/v1/restaurant/orders/{}/cancel", nobody()),
                Some(json!({"reason": "not mine"})),
            ),
            &d_bearer,
        )
        .await;

    // Restaurant modifiers: D sees none of C's, can't retire one, and can't
    // put one on a line of its own order; each answers as for an unknown one.
    let modifier = client
        .own(
            "POST",
            "/v1/restaurant/modifiers",
            &c_bearer,
            Some(json!({"name": "Extra cheese", "price_change_minor": 500})),
        )
        .await["modifier_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let same_name = client
        .send(
            Some("/v1/restaurant/modifiers"),
            "POST",
            "/v1/restaurant/modifiers",
            &d_bearer,
            Some(json!({"name": "Extra cheese", "price_change_minor": 300})),
        )
        .await;
    assert_eq!(
        same_name.status,
        StatusCode::CREATED,
        "{}",
        same_name.text()
    );
    client
        .lists_none(
            "/v1/restaurant/modifiers",
            "/v1/restaurant/modifiers",
            &d_bearer,
            &[&modifier],
        )
        .await;
    client
        .lists_none(
            "/v1/restaurant/modifiers",
            "/v1/restaurant/modifiers",
            &d_pos,
            &[&modifier],
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/modifiers/{id}/retire",
            (
                &format!("/v1/restaurant/modifiers/{modifier}/retire"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/restaurant/modifiers/{}/retire", nobody()),
                Some(json!({"version": 1})),
            ),
            &d_bearer,
        )
        .await;
    let d_order = Uuid::now_v7().to_string();
    client
        .own(
            "POST",
            "/v1/restaurant/orders",
            &d_pos,
            Some(json!({"order_id": d_order})),
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/lines",
            (
                &format!("/v1/restaurant/orders/{d_order}/lines"),
                Some(json!({"product_id": d_product, "quantity": 1, "modifier_ids": [modifier]})),
            ),
            (
                &format!("/v1/restaurant/orders/{d_order}/lines"),
                Some(json!({"product_id": d_product, "quantity": 1, "modifier_ids": [nobody()]})),
            ),
            &d_pos,
        )
        .await;

    // The Restaurant menu: D reads none of C's, can't change it, can't put
    // C's group or question on its own dish, or C's dish off, and can't answer
    // with C's option.
    let group = client
        .own(
            "POST",
            "/v1/restaurant/menu/groups",
            &c_bearer,
            Some(json!({"name": "Grill"})),
        )
        .await;
    let group = group["group_id"].as_str().unwrap().to_owned();
    let choice = client.own("POST", "/v1/restaurant/choices", &c_bearer, Some(json!({"name": "How cooked?", "options": [{"name": "Medium", "price_change_minor": 0}]}))).await;
    let option = choice["options"][0]["option_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let choice = choice["choice_id"].as_str().unwrap().to_owned();
    let d_dish = format!("/v1/restaurant/menu/dishes/{d_product}");
    client
        .own(
            "PUT",
            &format!("/v1/restaurant/menu/dishes/{c_product}"),
            &c_bearer,
            Some(
                json!({"version": 0, "group_id": group, "station": "bar", "choice_ids": [choice]}),
            ),
        )
        .await;
    for bearer in [&d_bearer, &d_pos] {
        client
            .lists_none(
                "/v1/restaurant/menu",
                "/v1/restaurant/menu",
                bearer,
                &[&group, &choice, &option, &c_product],
            )
            .await;
    }
    // The same names are free for D.
    for (path, body) in [
        ("/v1/restaurant/menu/groups", json!({"name": "Grill"})),
        (
            "/v1/restaurant/choices",
            json!({"name": "How cooked?", "options": [{"name": "Medium", "price_change_minor": 0}]}),
        ),
    ] {
        let made = client
            .send(Some(path), "POST", path, &d_bearer, Some(body))
            .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.text());
    }
    client
        .as_unknown(
            "PATCH",
            "/v1/restaurant/menu/groups/{id}",
            (
                &format!("/v1/restaurant/menu/groups/{group}"),
                Some(json!({"version": 1, "position": 3})),
            ),
            (
                &format!("/v1/restaurant/menu/groups/{}", nobody()),
                Some(json!({"version": 1, "position": 3})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/menu/groups/{id}/retire",
            (
                &format!("/v1/restaurant/menu/groups/{group}/retire"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/restaurant/menu/groups/{}/retire", nobody()),
                Some(json!({"version": 1})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/choices/{id}/retire",
            (
                &format!("/v1/restaurant/choices/{choice}/retire"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/restaurant/choices/{}/retire", nobody()),
                Some(json!({"version": 1})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/choices/{id}/options",
            (
                &format!("/v1/restaurant/choices/{choice}/options"),
                Some(json!({"name": "Rare", "price_change_minor": 0})),
            ),
            (
                &format!("/v1/restaurant/choices/{}/options", nobody()),
                Some(json!({"name": "Rare", "price_change_minor": 0})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/choices/{id}/options/{option_id}/retire",
            (
                &format!("/v1/restaurant/choices/{choice}/options/{option}/retire"),
                Some(json!({"version": 1})),
            ),
            (
                &format!(
                    "/v1/restaurant/choices/{}/options/{option}/retire",
                    nobody()
                ),
                Some(json!({"version": 1})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "PUT",
            "/v1/restaurant/menu/dishes/{id}",
            (
                &format!("/v1/restaurant/menu/dishes/{c_product}"),
                Some(json!({"version": 0, "group_id": null, "station": "bar", "choice_ids": []})),
            ),
            (
                &format!("/v1/restaurant/menu/dishes/{}", nobody()),
                Some(json!({"version": 0, "group_id": null, "station": "bar", "choice_ids": []})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "PUT",
            "/v1/restaurant/menu/dishes/{id}",
            (
                &d_dish,
                Some(json!({"version": 0, "group_id": group, "station": "bar", "choice_ids": []})),
            ),
            (
                &d_dish,
                Some(
                    json!({"version": 0, "group_id": nobody(), "station": "bar", "choice_ids": []}),
                ),
            ),
            &d_bearer,
        )
        .await;
    client.as_unknown("PUT", "/v1/restaurant/menu/dishes/{id}", (&d_dish, Some(json!({"version": 0, "group_id": null, "station": "bar", "choice_ids": [choice]}))), (&d_dish, Some(json!({"version": 0, "group_id": null, "station": "bar", "choice_ids": [nobody()]}))), &d_bearer).await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/menu/dishes/{id}/off-today",
            (
                &format!("/v1/restaurant/menu/dishes/{c_product}/off-today"),
                Some(json!({})),
            ),
            (
                &format!("/v1/restaurant/menu/dishes/{}/off-today", nobody()),
                Some(json!({})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/menu/dishes/{id}/back-on",
            (
                &format!("/v1/restaurant/menu/dishes/{c_product}/back-on"),
                Some(json!({})),
            ),
            (
                &format!("/v1/restaurant/menu/dishes/{}/back-on", nobody()),
                Some(json!({})),
            ),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/lines",
            (
                &format!("/v1/restaurant/orders/{d_order}/lines"),
                Some(json!({"product_id": d_product, "quantity": 1, "option_ids": [option]})),
            ),
            (
                &format!("/v1/restaurant/orders/{d_order}/lines"),
                Some(json!({"product_id": d_product, "quantity": 1, "option_ids": [nobody()]})),
            ),
            &d_pos,
        )
        .await;

    // C's dish asks nothing again, for the orders below.
    client
        .own(
            "PUT",
            &format!("/v1/restaurant/menu/dishes/{c_product}"),
            &c_bearer,
            Some(json!({"version": 1, "group_id": null, "station": "bar", "choice_ids": []})),
        )
        .await;

    // Kitchen tickets: D's terminal can't send C's order nor read its
    // tickets, and D's feed holds none of C's.
    let c_ticket = client
        .own(
            "POST",
            &format!("/v1/restaurant/orders/{order}/tickets"),
            &c_pos,
            None,
        )
        .await["ticket_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/tickets",
            (&format!("/v1/restaurant/orders/{order}/tickets"), None),
            (&format!("/v1/restaurant/orders/{}/tickets", nobody()), None),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/orders/{id}/tickets",
            (&format!("/v1/restaurant/orders/{order}/tickets"), None),
            (&format!("/v1/restaurant/orders/{}/tickets", nobody()), None),
            &d_pos,
        )
        .await;
    client
        .lists_none(
            "/v1/restaurant/tickets",
            "/v1/restaurant/tickets",
            &d_pos,
            &[&c_ticket],
        )
        .await;

    // Open orders: C's terminal lists C's open order; D's lists none of C's.
    let c_open = client
        .own("GET", "/v1/restaurant/orders", &c_pos, None)
        .await;
    assert!(c_open.to_string().contains(&order), "{c_open}");
    client
        .lists_none(
            "/v1/restaurant/orders",
            "/v1/restaurant/orders",
            &d_pos,
            &[&order],
        )
        .await;

    // Restaurant bills: D's terminal can't bill C's order, nor read, tender
    // or void C's bill; each answers as for an unknown one.
    let bill_order = Uuid::now_v7().to_string();
    client
        .own(
            "POST",
            "/v1/restaurant/orders",
            &c_pos,
            Some(json!({"order_id": bill_order})),
        )
        .await;
    client
        .own(
            "POST",
            &format!("/v1/restaurant/orders/{bill_order}/lines"),
            &c_pos,
            Some(json!({"product_id": c_product, "quantity": 1})),
        )
        .await;
    let c_bill = client
        .own(
            "POST",
            &format!("/v1/restaurant/orders/{bill_order}/bill"),
            &c_pos,
            None,
        )
        .await;
    let total = c_bill["total_minor"].as_i64().unwrap();
    let c_bill = c_bill["bill_id"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/bill",
            (&format!("/v1/restaurant/orders/{bill_order}/bill"), None),
            (&format!("/v1/restaurant/orders/{}/bill", nobody()), None),
            &d_pos,
        )
        .await;
    let halves = json!({"equal_parts": 2});
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/orders/{id}/split-bill",
            (
                &format!("/v1/restaurant/orders/{bill_order}/split-bill"),
                Some(halves.clone()),
            ),
            (
                &format!("/v1/restaurant/orders/{}/split-bill", nobody()),
                Some(halves),
            ),
            &d_pos,
        )
        .await;
    client
        .lists_none(
            "/v1/restaurant/bills",
            "/v1/restaurant/bills",
            &d_pos,
            &[&c_bill, &bill_order],
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/bills/{id}",
            (&format!("/v1/restaurant/bills/{c_bill}"), None),
            (&format!("/v1/restaurant/bills/{}", nobody()), None),
            &d_pos,
        )
        .await;
    let cash = json!({"currency": "ZMW", "payable_minor": total,
                      "cash_received_minor": total, "change_minor": 0});
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/tenders",
            (
                &format!("/v1/restaurant/bills/{c_bill}/tenders"),
                Some(cash.clone()),
            ),
            (
                &format!("/v1/restaurant/bills/{}/tenders", nobody()),
                Some(cash),
            ),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/void",
            (
                &format!("/v1/restaurant/bills/{c_bill}/void"),
                Some(json!({"reason": "not mine"})),
            ),
            (
                &format!("/v1/restaurant/bills/{}/void", nobody()),
                Some(json!({"reason": "not mine"})),
            ),
            &d_pos,
        )
        .await;
    // V32: nor make, release or pay a share of it.
    let c_shares = format!("/v1/restaurant/bills/{c_bill}/shares");
    let none = format!("/v1/restaurant/bills/{}/shares", nobody());
    let all = json!({"kind": "all"});
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/shares",
            (&c_shares, Some(all.clone())),
            (&none, Some(all.clone())),
            &d_pos,
        )
        .await;
    let held = client.own("POST", &c_shares, &c_pos, Some(all)).await;
    let c_share = held["share"]["share_id"].as_str().unwrap().to_owned();
    let card = json!({"currency": "ZMW", "payable_minor": total,
                      "origin": "recorded_external", "method": "card"});
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/shares/{share_id}/tenders",
            (&format!("{c_shares}/{c_share}/tenders"), Some(card.clone())),
            (&format!("{none}/{}/tenders", nobody()), Some(card)),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/shares/{share_id}/release",
            (&format!("{c_shares}/{c_share}/release"), None),
            (&format!("{none}/{}/release", nobody()), None),
            &d_pos,
        )
        .await;
    client
        .own(
            "POST",
            &format!("{c_shares}/{c_share}/release"),
            &c_pos,
            None,
        )
        .await;
    // V32, M3: guests' ordering. D sets its own branch, sees no code or order
    // of C's, and answers none.
    let guests = client
        .own(
            "POST",
            "/v1/restaurant/tables",
            &c_bearer,
            Some(json!({"name": "Guests"})),
        )
        .await;
    let c_table = guests["table_id"].clone();
    let at = client.own("GET", "/v1/tills/current", &c_pos, None).await;
    let (c_branch, c_till) = (at["branch_id"].clone(), at["till_id"].clone());
    let settings = "/v1/restaurant/guest-settings";
    let setting = |branch: Value, till: Value| {
        Some(json!({"branch_id": branch, "mode": "order", "till_id": till, "version": 0}))
    };
    let body = setting(c_branch.clone(), c_till);
    client.own("PUT", settings, &c_bearer, body).await;
    let c_branch_id = c_branch.as_str().unwrap();
    client
        .lists_none(settings, settings, &d_bearer, &[c_branch_id])
        .await;
    client
        .as_unknown(
            "PUT",
            settings,
            (settings, setting(c_branch.clone(), json!(nobody()))),
            (settings, setting(json!(nobody()), json!(nobody()))),
            &d_bearer,
        )
        .await;
    let codes = "/v1/restaurant/guest-codes";
    let code = client
        .own("POST", codes, &c_bearer, Some(json!({"table_id": c_table})))
        .await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let of_c = format!("{codes}?branch_id={c_branch_id}");
    client.lists_none(codes, &of_c, &d_bearer, &[&code]).await;
    client
        .as_unknown(
            "POST",
            codes,
            (codes, Some(json!({"table_id": c_table}))),
            (codes, Some(json!({"table_id": nobody()}))),
            &d_bearer,
        )
        .await;
    client.guest = Some((code, "c".repeat(43)));
    let sent = client
        .own(
            "POST",
            "/v1/guest/orders",
            "",
            Some(json!({"guest_order_id": nobody(),
                        "lines": [{"product_id": c_product, "quantity": 1}]})),
        )
        .await;
    client.guest = None;
    let (c_order, c_sitting) = (
        sent["guest_order_id"].as_str().unwrap().to_owned(),
        sent["sitting_id"].as_str().unwrap().to_owned(),
    );
    let waiting = "/v1/restaurant/guest-orders";
    client
        .lists_none(waiting, waiting, &d_pos, &[&c_order])
        .await;
    for answer in ["confirm", "refuse"] {
        let body = (answer == "refuse").then(|| json!({"reason": "not mine"}));
        for bearer in [&d_pos, &d_bearer] {
            if answer == "confirm" && bearer == &d_bearer {
                continue;
            }
            client
                .as_unknown(
                    "POST",
                    &format!("{waiting}/{{id}}/{answer}"),
                    (&format!("{waiting}/{c_order}/{answer}"), body.clone()),
                    (&format!("{waiting}/{}/{answer}", nobody()), body.clone()),
                    bearer,
                )
                .await;
        }
    }
    let reason = Some(json!({"reason": "not mine"}));
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/sittings/{id}/close",
            (
                &format!("/v1/restaurant/sittings/{c_sitting}/close"),
                reason.clone(),
            ),
            (
                &format!("/v1/restaurant/sittings/{}/close", nobody()),
                reason.clone(),
            ),
            &d_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/sittings/{id}/refuse-orders",
            (
                &format!("/v1/restaurant/sittings/{c_sitting}/refuse-orders"),
                reason.clone(),
            ),
            (
                &format!("/v1/restaurant/sittings/{}/refuse-orders", nobody()),
                reason.clone(),
            ),
            &d_pos,
        )
        .await;
    // A guest at C's table orders none of D's dishes, as one nobody sells.
    let d_table = client
        .own(
            "POST",
            "/v1/restaurant/tables",
            &d_bearer,
            Some(json!({"name": "D guests"})),
        )
        .await["table_id"]
        .clone();
    let at = client.own("GET", "/v1/tills/current", &d_pos, None).await;
    let body = setting(at["branch_id"].clone(), at["till_id"].clone());
    client.own("PUT", settings, &d_bearer, body).await;
    let d_code = client
        .own("POST", codes, &d_bearer, Some(json!({"table_id": d_table})))
        .await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    client.guest = Some((d_code, "d".repeat(43)));
    let dish = |product: &str| {
        Some(json!({"guest_order_id": nobody(),
                    "lines": [{"product_id": product, "quantity": 1}]}))
    };
    client
        .as_unknown(
            "POST",
            "/v1/guest/orders",
            ("/v1/guest/orders", dish(&c_product)),
            ("/v1/guest/orders", dish(&nobody())),
            "",
        )
        .await;
    client
        .lists_none("/v1/guest/menu", "/v1/guest/menu", "", &[&c_product])
        .await;
    // Nor, once seated, takes back an order of C's guest.
    client
        .own("POST", "/v1/guest/orders", "", dish(&d_product))
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/guest/orders/{id}/withdraw",
            (&format!("/v1/guest/orders/{c_order}/withdraw"), None),
            (&format!("/v1/guest/orders/{}/withdraw", nobody()), None),
            "",
        )
        .await;
    client.guest = None;
    client
        .own(
            "POST",
            &format!("/v1/restaurant/sittings/{c_sitting}/close"),
            &c_pos,
            reason,
        )
        .await;
    // C pays its bill: C's bills export holds it, and D's holds no bill of
    // anyone's.
    let paid = client
        .own(
            "POST",
            &format!("/v1/restaurant/bills/{c_bill}/tenders"),
            &c_pos,
            Some(json!({"currency": "ZMW", "payable_minor": total,
                        "cash_received_minor": total, "change_minor": 0})),
        )
        .await;
    // C's receipt by number: D neither reads nor reprints it.
    let c_number = paid["receipt_number"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/receipts/{number}",
            (&format!("/v1/restaurant/receipts/{c_number}"), None),
            ("/v1/restaurant/receipts/B01-T99-000001", None),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/receipts/{number}/reprints",
            (
                &format!("/v1/restaurant/receipts/{c_number}/reprints"),
                None,
            ),
            ("/v1/restaurant/receipts/B01-T99-000001/reprints", None),
            &d_pos,
        )
        .await;
    // Nor finds what to refund of it, asks for, reads or pays out a refund.
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/receipts/{number}/refundable",
            (
                &format!("/v1/restaurant/receipts/{c_number}/refundable"),
                None,
            ),
            ("/v1/restaurant/receipts/B01-T99-000001/refundable", None),
            &d_pos,
        )
        .await;
    let soda_back = json!({"lines": [{"line_no": 1, "quantity": 1}], "reason": "Cold"});
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bills/{id}/refunds",
            (
                &format!("/v1/restaurant/bills/{c_bill}/refunds"),
                Some(soda_back.clone()),
            ),
            (
                &format!("/v1/restaurant/bills/{}/refunds", nobody()),
                Some(soda_back.clone()),
            ),
            &d_pos,
        )
        .await;
    let c_refund = client
        .own(
            "POST",
            &format!("/v1/restaurant/bills/{c_bill}/refunds"),
            &c_pos,
            Some(soda_back),
        )
        .await;
    let c_refund = c_refund["refund_id"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/restaurant/bill-refunds/{id}",
            (&format!("/v1/restaurant/bill-refunds/{c_refund}"), None),
            (&format!("/v1/restaurant/bill-refunds/{}", nobody()), None),
            &d_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/restaurant/bill-refunds/{id}/execute",
            (
                &format!("/v1/restaurant/bill-refunds/{c_refund}/execute"),
                None,
            ),
            (
                &format!("/v1/restaurant/bill-refunds/{}/execute", nobody()),
                None,
            ),
            &d_pos,
        )
        .await;
    // Paid out, it is in C's refunds export and not in D's.
    approve_bill_refund(&options, &pool, &c_refund).await;
    client
        .own(
            "POST",
            &format!("/v1/restaurant/bill-refunds/{c_refund}/execute"),
            &c_pos,
            None,
        )
        .await;
    let refunds_uri = format!(
        "/v1/exports/restaurant-bill-refunds?{}",
        crate::contract_walk::recent_days(&pool).await
    );
    let own = client
        .send(None, "GET", &refunds_uri, &c_bearer, None)
        .await;
    assert!(own.text().contains(&c_refund), "{}", own.text());
    let empty = client
        .send(
            Some("/v1/exports/restaurant-bill-refunds"),
            "GET",
            &refunds_uri,
            &d_bearer,
            None,
        )
        .await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.text());
    assert_eq!(empty.text().lines().count(), 1, "{}", empty.text());
    let bills_uri = format!(
        "/v1/exports/restaurant-bills?{}",
        crate::contract_walk::recent_days(&pool).await
    );
    let own = client.send(None, "GET", &bills_uri, &c_bearer, None).await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.text());
    assert!(own.text().contains(&c_bill), "{}", own.text());
    let empty = client
        .send(
            Some("/v1/exports/restaurant-bills"),
            "GET",
            &bills_uri,
            &d_bearer,
            None,
        )
        .await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.text());
    assert_eq!(empty.text().lines().count(), 1, "{}", empty.text());

    // Customers: B sees none of A's, may hold the same phone, and can't read,
    // edit or erase one.
    client
        .lists_none("/v1/customers", "/v1/customers", &b_bearer, &theirs)
        .await;
    let phone_reused = client
        .send(
            Some("/v1/customers"),
            "POST",
            "/v1/customers",
            &b_bearer,
            Some(json!({"name": "Mulenga Banda", "phone": "0971110302",
                        "customer_informed": true})),
        )
        .await;
    assert_eq!(
        phone_reused.status,
        StatusCode::CREATED,
        "{}",
        phone_reused.text()
    );
    client
        .as_unknown(
            "GET",
            "/v1/customers/{id}",
            (&format!("/v1/customers/{customer}"), None),
            (&format!("/v1/customers/{}", nobody()), None),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "PATCH",
            "/v1/customers/{id}",
            (
                &format!("/v1/customers/{customer}"),
                Some(json!({"version": 1, "name": "Mine now"})),
            ),
            (
                &format!("/v1/customers/{}", nobody()),
                Some(json!({"version": 1, "name": "Mine now"})),
            ),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/customers/{id}/erase",
            (&format!("/v1/customers/{customer}/erase"), None),
            (&format!("/v1/customers/{}/erase", nobody()), None),
            &b_bearer,
        )
        .await;

    // Devices and enrollment.
    client
        .as_unknown(
            "POST",
            "/v1/device-enrollment-codes",
            (
                "/v1/device-enrollment-codes",
                Some(json!({"till_id": till})),
            ),
            (
                "/v1/device-enrollment-codes",
                Some(json!({"till_id": nobody()})),
            ),
            &b_bearer,
        )
        .await;
    client
        .lists_none("/v1/devices", "/v1/devices", &b_bearer, &theirs)
        .await;
    client
        .as_unknown(
            "DELETE",
            "/v1/devices/{id}",
            (&format!("/v1/devices/{device}"), None),
            (&format!("/v1/devices/{}", nobody()), None),
            &b_bearer,
        )
        .await;
    // A challenge is stateless and issued for any device id (05 §4), so A's
    // device answers as an unknown one does; using it is refused below.
    for target in [device.clone(), nobody()] {
        let challenge = client
            .send(
                Some("/v1/devices/{id}/challenges"),
                "POST",
                &format!("/v1/devices/{target}/challenges"),
                &b_bearer,
                None,
            )
            .await;
        assert_eq!(
            challenge.status,
            StatusCode::CREATED,
            "{}",
            challenge.text()
        );
    }

    // Cashier sessions.
    client
        .as_unknown(
            "POST",
            "/v1/cashier-sessions",
            (
                "/v1/cashier-sessions",
                Some(json!({"device_id": device, "challenge": "x", "signature": "eA=="})),
            ),
            (
                "/v1/cashier-sessions",
                Some(json!({"device_id": nobody(), "challenge": "x", "signature": "eA=="})),
            ),
            &b_bearer,
        )
        .await;
    client
        .lists_none(
            "/v1/cashier-sessions",
            "/v1/cashier-sessions",
            &b_bearer,
            &theirs,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/cashier-sessions/{id}/revoke",
            (
                &format!("/v1/cashier-sessions/{cashier_session}/revoke"),
                None,
            ),
            (&format!("/v1/cashier-sessions/{}/revoke", nobody()), None),
            &b_bearer,
        )
        .await;

    // Till sessions, at B's terminal.
    let float = json!({"currency": "ZMW", "float_minor": 0});
    client
        .as_unknown(
            "POST",
            "/v1/tills/{id}/sessions",
            (&format!("/v1/tills/{till}/sessions"), Some(float.clone())),
            (&format!("/v1/tills/{}/sessions", nobody()), Some(float)),
            &b_pos,
        )
        .await;
    let count = json!({"currency": "ZMW", "counted_cash_minor": 0});
    client
        .as_unknown(
            "POST",
            "/v1/till-sessions/{id}/close",
            (
                &format!("/v1/till-sessions/{till_session}/close"),
                Some(count.clone()),
            ),
            (
                &format!("/v1/till-sessions/{}/close", nobody()),
                Some(count),
            ),
            &b_pos,
        )
        .await;
    client
        .lists_none("/v1/tills/current", "/v1/tills/current", &b_pos, &theirs)
        .await;
    client
        .lists_none(
            "/v1/till-sessions/current",
            "/v1/till-sessions/current",
            &b_pos,
            &theirs,
        )
        .await;

    // Products.
    for bearer in [&b_bearer, &b_pos] {
        for query in ["", "?q=soda", "?changed_since=2026-01-01T00:00:00Z"] {
            client
                .lists_none(
                    "/v1/products",
                    &format!("/v1/products{query}"),
                    bearer,
                    &theirs,
                )
                .await;
        }
    }
    // B's import already took A's codes; free them, so one created does too.
    superuser_scalar(
        "UPDATE retail.products SET sku = NULL, barcode = NULL, version = version + 1 \
         WHERE organization_id = $1 AND lower(sku) = 'soda-500' RETURNING id",
        b.as_uuid(),
        None,
    )
    .await;
    let sku_reused = client
        .send(
            Some("/v1/products"),
            "POST",
            "/v1/products",
            &b_bearer,
            Some(
                json!({"name": "Soda", "unit_price_minor": 1500, "currency": "ZMW",
                        "sku": "soda-500", "barcode": "6001234567890"}),
            ),
        )
        .await;
    assert_eq!(
        sku_reused.status,
        StatusCode::CREATED,
        "{}",
        sku_reused.text()
    );
    // With a member's token, and at B's till (slice 2e).
    let price = json!({"version": 1, "unit_price_minor": 1});
    let count = json!({"count": 1});
    for bearer in [&b_bearer, &b_pos] {
        client
            .as_unknown(
                "PATCH",
                "/v1/products/{id}",
                (&format!("/v1/products/{product}"), Some(price.clone())),
                (&format!("/v1/products/{}", nobody()), Some(price.clone())),
                bearer,
            )
            .await;
        client
            .as_unknown(
                "POST",
                "/v1/products/{id}/stock/tracking",
                (
                    &format!("/v1/products/{product}/stock/tracking"),
                    Some(count.clone()),
                ),
                (
                    &format!("/v1/products/{}/stock/tracking", nobody()),
                    Some(count.clone()),
                ),
                bearer,
            )
            .await;
    }

    client
        .lists_none("/v1/stock", "/v1/stock", &b_bearer, &[&product])
        .await;

    // Stock: B's owner may change stock, but not of A's product (POS-13).
    for (method, tail, body) in [
        ("DELETE", "tracking", None),
        (
            "POST",
            "movements",
            Some(json!({"kind": "received", "quantity": 1})),
        ),
        ("GET", "movements", None),
    ] {
        client
            .as_unknown(
                method,
                &format!("/v1/products/{{id}}/stock/{tail}"),
                (
                    &format!("/v1/products/{product}/stock/{tail}"),
                    body.clone(),
                ),
                (&format!("/v1/products/{}/stock/{tail}", nobody()), body),
                &b_bearer,
            )
            .await;
    }

    // Sales.
    client
        .as_unknown(
            "POST",
            "/v1/sales",
            (
                "/v1/sales",
                Some(json!({"sale_id": nobody(), "lines": [{"product_id": product, "quantity": 1}]})),
            ),
            (
                "/v1/sales",
                Some(json!({"sale_id": nobody(), "lines": [{"product_id": nobody(), "quantity": 1}]})),
            ),
            &b_pos,
        )
        .await;
    // POS-21: another organization's product can't be synced in an offline sale.
    let b_code: String = {
        let mut conn = <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
            .bind(b_till)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    };
    let offline = |product_id: &str, counter: u32| {
        let sale = Uuid::now_v7();
        let made = i64::try_from(sale.as_u128() >> 80).unwrap();
        json!({"sale_id": sale, "made_at_ms": made,
               "provisional_reference": format!("P-{b_code}-{counter:06}"),
               "lines": [{"product_id": product_id, "quantity": 1, "unit_price_minor": 1500}],
               "currency": "ZMW", "payable_minor": 1500,
               "cash_received_minor": 1500, "change_minor": 0})
    };
    client
        .as_unknown(
            "POST",
            "/v1/sync/sales",
            ("/v1/sync/sales", Some(offline(&product, 1))),
            ("/v1/sync/sales", Some(offline(&nobody(), 2))),
            &b_pos,
        )
        .await;
    // Slice 2f: nor can it name another organization's till session, which is
    // answered as an unknown one is. Held either way, never refused.
    for (counter, session) in [(3, till_session.clone()), (4, nobody().to_string())] {
        let mut sale = offline(&b_product, counter);
        sale["till_session_id"] = json!(session);
        let held = client
            .own("POST", "/v1/sync/sales", &b_pos, Some(sale))
            .await;
        assert_eq!(
            held["reasons"],
            json!(["price_changed", "made_by_unverified"]),
            "{held}"
        );
        assert!(!held.to_string().contains(&session), "{held}");
    }
    // POS-22: B's Owner can't see or decide A's held sale.
    client
        .lists_none("/v1/sync/held", "/v1/sync/held", &b_bearer, &[&held_a])
        .await;
    // POS-23: nor find it by the reference printed on its provisional receipt.
    client
        .lists_none(
            "/v1/sync/held",
            "/v1/sync/held?provisional_reference=P-T01-000001",
            &b_bearer,
            &[&held_a],
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/sync/held/{id}/accept",
            (&format!("/v1/sync/held/{held_a}/accept"), None),
            (&format!("/v1/sync/held/{}/accept", nobody()), None),
            &b_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/sync/held/{id}/reject",
            (
                &format!("/v1/sync/held/{held_a}/reject"),
                Some(json!({"reason": "no"})),
            ),
            (
                &format!("/v1/sync/held/{}/reject", nobody()),
                Some(json!({"reason": "no"})),
            ),
            &b_bearer,
        )
        .await;
    // V17: B's Owner can't resolve A's held sale either.
    client
        .as_unknown(
            "POST",
            "/v1/sync/held/{id}/resolve",
            (
                &format!("/v1/sync/held/{held_a}/resolve"),
                Some(json!({"resolution": "new_sale", "reason": "no"})),
            ),
            (
                &format!("/v1/sync/held/{}/resolve", nobody()),
                Some(json!({"resolution": "new_sale", "reason": "no"})),
            ),
            &b_bearer,
        )
        .await;
    // V24: another organization's customer can't be named on a sale.
    client
        .as_unknown(
            "POST",
            "/v1/sales",
            (
                "/v1/sales",
                Some(json!({"sale_id": nobody(), "customer_id": customer,
                            "lines": [{"product_id": b_product, "quantity": 1}]})),
            ),
            (
                "/v1/sales",
                Some(json!({"sale_id": nobody(), "customer_id": nobody(),
                            "lines": [{"product_id": b_product, "quantity": 1}]})),
            ),
            &b_pos,
        )
        .await;
    let id_reused = client
        .send(
            Some("/v1/sales"),
            "POST",
            "/v1/sales",
            &b_pos,
            Some(
                json!({"sale_id": open_sale, "lines": [{"product_id": b_product, "quantity": 1}]}),
            ),
        )
        .await;
    assert_eq!(
        id_reused.status,
        StatusCode::CREATED,
        "{}",
        id_reused.text()
    );
    for bearer in [&b_bearer, &b_pos] {
        client
            .lists_none("/v1/sales", "/v1/sales", bearer, &[&sold, &receipt])
            .await;
        client
            .as_unknown(
                "GET",
                "/v1/sales/{id}",
                (&format!("/v1/sales/{sold}"), None),
                (&format!("/v1/sales/{}", nobody()), None),
                bearer,
            )
            .await;
    }
    // Reports: A sees its own figures, B none of them.
    let days = crate::contract_walk::recent_days(&pool).await;
    let a_cashier_id = a_cashier.user_id.to_string();
    for (operation, theirs) in [
        ("/v1/reports/sales", "\"sales_minor\":1500"),
        ("/v1/reports/products", product.as_str()),
        ("/v1/reports/cashiers", a_cashier_id.as_str()),
    ] {
        let uri = format!("{operation}?{days}");
        let own = client.own("GET", &uri, &a_bearer, None).await.to_string();
        assert!(own.contains(theirs), "{uri}: {own}");
        client
            .lists_none(operation, &uri, &b_bearer, &[theirs])
            .await;
    }
    for operation in [
        "/v1/reports/rejected-sales",
        "/v1/reports/self-reviewed-sales",
    ] {
        let uri = format!("{operation}?{days}");
        client
            .lists_none(operation, &uri, &b_bearer, &[&held_a])
            .await;
    }
    // B rebuilding its totals leaves A's alone.
    let rebuilt = client
        .send(
            Some("/v1/reports/rebuild"),
            "POST",
            "/v1/reports/rebuild",
            &b_bearer,
            Some(json!({"date": crate::contract_walk::today(&pool).await})),
        )
        .await;
    assert_eq!(rebuilt.status, StatusCode::OK, "{}", rebuilt.text());
    let uri = format!("/v1/reports/sales?{days}");
    let own = client.own("GET", &uri, &a_bearer, None).await.to_string();
    assert!(own.contains("\"sales_minor\":1500"), "{own}");
    // The exports, which hold A's records and none of them for B.
    let periodic = |export: &str| format!("/v1/exports/{export}?{days}");
    for (operation, uri, theirs) in [
        ("/v1/exports/sales", periodic("sales"), Some(sold.as_str())),
        (
            "/v1/exports/products",
            "/v1/exports/products".into(),
            Some(product.as_str()),
        ),
        ("/v1/exports/returns", periodic("returns"), None),
        ("/v1/exports/cash-refunds", periodic("cash-refunds"), None),
        ("/v1/exports/till-sessions", periodic("till-sessions"), None),
    ] {
        let own = client.send(None, "GET", &uri, &a_bearer, None).await;
        assert_eq!(own.status, StatusCode::OK, "{uri}: {}", own.text());
        if let Some(theirs) = theirs {
            assert!(own.text().contains(theirs), "{uri}: {}", own.text());
        }
        // Not only A's known ids: no record of anyone's.
        let empty = client
            .send(Some(operation), "GET", &uri, &b_bearer, None)
            .await;
        assert_eq!(empty.status, StatusCode::OK, "{uri}: {}", empty.text());
        for line in empty.text().lines().skip(1) {
            assert!(
                !own.text().contains(line),
                "{uri} showed another organization's {line}"
            );
        }
    }
    let tender = json!({"currency": "ZMW", "payable_minor": 1500,
                        "cash_received_minor": 1500, "change_minor": 0});
    // B's own sale shares A's open sale's id, so the unknown one is new.
    let fresh = nobody();
    client
        .as_unknown(
            "POST",
            "/v1/sales/{id}/tenders",
            (&format!("/v1/sales/{sold}/tenders"), Some(tender.clone())),
            (&format!("/v1/sales/{fresh}/tenders"), Some(tender)),
            &b_pos,
        )
        .await;
    // A recorded tender is held to the same wall as a cash one.
    let recorded = json!({"currency": "ZMW", "payable_minor": 1500, "origin": "recorded_external",
                          "method": "card"});
    client
        .as_unknown(
            "POST",
            "/v1/sales/{id}/tenders",
            (&format!("/v1/sales/{sold}/tenders"), Some(recorded.clone())),
            (&format!("/v1/sales/{fresh}/tenders"), Some(recorded)),
            &b_pos,
        )
        .await;
    let void = json!({"reason": "test"});
    client
        .as_unknown(
            "POST",
            "/v1/sales/{id}/void",
            (&format!("/v1/sales/{sold}/void"), Some(void.clone())),
            (&format!("/v1/sales/{fresh}/void"), Some(void)),
            &b_pos,
        )
        .await;

    // Receipts.
    for bearer in [&b_bearer, &b_pos] {
        client
            .as_unknown(
                "GET",
                "/v1/receipts/{number}",
                (&format!("/v1/receipts/{receipt}"), None),
                ("/v1/receipts/B01-T99-999999", None),
                bearer,
            )
            .await;
    }
    client
        .as_unknown(
            "POST",
            "/v1/receipts/{number}/reprints",
            (&format!("/v1/receipts/{receipt}/reprints"), None),
            ("/v1/receipts/B01-T99-999999/reprints", None),
            &b_pos,
        )
        .await;

    // Returns and cash refunds.
    let a_return = |sale: &str| json!({"sale_id": sale, "lines": [{"line_no": 1, "quantity": 1}], "reason": "test"});
    client
        .as_unknown(
            "POST",
            "/v1/returns",
            ("/v1/returns", Some(a_return(&sold))),
            ("/v1/returns", Some(a_return(&nobody()))),
            &b_bearer,
        )
        .await;
    let a_refund = |ret: &str| json!({"return_id": ret, "currency": "ZMW", "amount_minor": 100});
    client
        .as_unknown(
            "POST",
            "/v1/cash-refunds",
            ("/v1/cash-refunds", Some(a_refund(&returned))),
            ("/v1/cash-refunds", Some(a_refund(&nobody()))),
            &b_pos,
        )
        .await;
    for bearer in [&b_bearer, &b_pos] {
        client
            .as_unknown(
                "GET",
                "/v1/returns/{id}",
                (&format!("/v1/returns/{returned}"), None),
                (&format!("/v1/returns/{}", nobody()), None),
                bearer,
            )
            .await;
        client
            .as_unknown(
                "GET",
                "/v1/cash-refunds/{id}",
                (&format!("/v1/cash-refunds/{refund}"), None),
                (&format!("/v1/cash-refunds/{}", nobody()), None),
                bearer,
            )
            .await;
    }
    client
        .as_unknown(
            "POST",
            "/v1/cash-refunds/{id}/execute",
            (&format!("/v1/cash-refunds/{refund}/execute"), None),
            (&format!("/v1/cash-refunds/{}/execute", nobody()), None),
            &b_pos,
        )
        .await;

    // Approvals.
    client
        .lists_none("/v1/approvals", "/v1/approvals", &b_bearer, &theirs)
        .await;
    let uri = "/v1/approvals/self-approved";
    client.lists_none(uri, uri, &b_bearer, &theirs).await;
    let pin = json!({ "pin": "3691" });
    client.own("POST", "/v1/me/pin", &b_bearer, Some(pin)).await;
    let by = json!({ "approver": { "user_id": b_owner.user_id, "pin": "3691" } });
    client
        .as_unknown(
            "POST",
            "/v1/approvals/{id}/view",
            (&format!("/v1/approvals/{approval}/view"), Some(by.clone())),
            (&format!("/v1/approvals/{}/view", nobody()), Some(by)),
            &b_pos,
        )
        .await;
    // Slice 2f: nor does their PIN at their own till decide A's held sale.
    for (decision, fields) in [
        ("accept", json!({})),
        ("reject", json!({ "reason": "no" })),
        (
            "resolve",
            json!({ "resolution": "new_sale", "reason": "no" }),
        ),
    ] {
        let mut body = fields;
        body["approver"] = json!({ "user_id": b_owner.user_id, "pin": "3691" });
        client
            .as_unknown(
                "POST",
                &format!("/v1/sync/held/{{id}}/{decision}"),
                (
                    &format!("/v1/sync/held/{held_a}/{decision}"),
                    Some(body.clone()),
                ),
                (
                    &format!("/v1/sync/held/{}/{decision}", nobody()),
                    Some(body),
                ),
                &b_pos,
            )
            .await;
    }
    // Slice 2c: a lost till of A's, its device revoked with a session open. B
    // neither finds it nor clears it, with their PIN at a till or on their phone.
    let lost = testing::seed_till(&options, a).await;
    let (lost_pos, lost_device, _) = at_till(&options, &a_cashier, a, lost).await;
    let float = json!({"currency": "ZMW", "float_minor": 0});
    let lost_session = client
        .own(
            "POST",
            &format!("/v1/tills/{lost}/sessions"),
            &lost_pos,
            Some(float),
        )
        .await["till_session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // B has a sale of its own under `open_sale`'s id, so this is one only A has.
    let lost_sale = nobody();
    let lines = json!({"sale_id": lost_sale, "lines": [{"product_id": product, "quantity": 1}]});
    client
        .own("POST", "/v1/sales", &lost_pos, Some(lines))
        .await;
    let uri = format!("/v1/devices/{lost_device}");
    client.own("DELETE", &uri, &a_bearer, None).await;
    let elsewhere = "/v1/till-sessions/disconnected";
    let listed = client.own("GET", elsewhere, &a_bearer, None).await;
    assert!(listed.to_string().contains(&lost_session), "{listed}");
    for bearer in [&b_bearer, &b_pos] {
        client
            .lists_none(elsewhere, elsewhere, bearer, &[&lost_session])
            .await;
    }
    let count = json!({"currency": "ZMW", "counted_cash_minor": 0});
    for (bearer, approver) in [
        (&b_bearer, None),
        (
            &b_pos,
            Some(json!({ "user_id": b_owner.user_id, "pin": "3691" })),
        ),
    ] {
        for (operation, theirs, fields) in [
            (
                "/v1/till-sessions/{id}/close",
                lost_session.as_str(),
                &count,
            ),
            (
                "/v1/sales/{id}/void",
                lost_sale.as_str(),
                &json!({"reason": "lost"}),
            ),
        ] {
            let mut body = fields.clone();
            if let Some(approver) = &approver {
                body["approver"] = approver.clone();
            }
            let unknown = operation.replace("{id}", &nobody().to_string());
            client
                .as_unknown(
                    "POST",
                    operation,
                    (&operation.replace("{id}", theirs), Some(body.clone())),
                    (&unknown, Some(body)),
                    bearer,
                )
                .await;
        }
    }
    client
        .lists_none("/v1/sync/held", "/v1/sync/held", &b_pos, &[&held_a])
        .await;
    for decision in ["approve", "reject"] {
        let reason = json!({"reason": "not mine"});
        client
            .as_unknown(
                "POST",
                &format!("/v1/approvals/{{id}}/{decision}"),
                (
                    &format!("/v1/approvals/{approval}/{decision}"),
                    Some(reason.clone()),
                ),
                (
                    &format!("/v1/approvals/{}/{decision}", nobody()),
                    Some(reason),
                ),
                &b_bearer,
            )
            .await;
    }

    // The team.
    client
        .lists_none("/v1/invitations", "/v1/invitations", &b_bearer, &theirs)
        .await;
    client
        .lists_none(
            "/v1/me/invitations",
            "/v1/me/invitations",
            &b_bearer,
            &theirs,
        )
        .await;
    client
        .lists_none("/v1/members", "/v1/members", &b_bearer, &theirs)
        .await;
    // Registrations: B's Owner sees none of A's founding claims.
    client
        .lists_none(
            "/v1/me/founding-claims",
            "/v1/me/founding-claims",
            &b_bearer,
            &theirs,
        )
        .await;
    // Their own organizations: B's Owner is shown B, never A.
    client
        .lists_none(
            "/v1/me/organizations",
            "/v1/me/organizations",
            &b_bearer,
            &[&theirs[..], &[a.as_uuid().to_string().as_str()]].concat(),
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/founding-claims/{id}/accept",
            (
                &format!("/v1/founding-claims/{founding_claim}/accept"),
                None,
            ),
            (&format!("/v1/founding-claims/{}/accept", nobody()), None),
            &b_bearer,
        )
        .await;
    // The staff routes on A's registration: B's Owner holds no staff grant,
    // so A's records answer as unknown ones do. (Staff holding
    // `register_business` work across organizations by design.)
    for (method, operation, theirs, unknown, body) in [
        (
            "POST",
            "/v1/founding-claims/{id}/cancel",
            format!("/v1/founding-claims/{founding_claim}/cancel"),
            format!("/v1/founding-claims/{}/cancel", nobody()),
            json!({ "reason": "not theirs" }),
        ),
        (
            "POST",
            "/v1/organizations/{id}/founding-claims",
            format!("/v1/organizations/{}/founding-claims", a.as_uuid()),
            format!("/v1/organizations/{}/founding-claims", nobody()),
            json!({ "owner_phone": "+260977000123" }),
        ),
        (
            "PATCH",
            "/v1/organizations/{id}/registration",
            format!("/v1/organizations/{}/registration", a.as_uuid()),
            format!("/v1/organizations/{}/registration", nobody()),
            json!({ "legal_name": "Not Theirs Ltd", "tpin": "1002003004" }),
        ),
    ] {
        client
            .as_unknown(
                method,
                operation,
                (&theirs, Some(body.clone())),
                (&unknown, Some(body)),
                &b_bearer,
            )
            .await;
    }
    // Staff actions on Owners (slice S): B's Owner holds no grant, so A's
    // Owners and the request on one answer as unknown ones do.
    let asks = json!({
        "owner_user_id": a_owner.user_id,
        "kind": "suspend",
        "identity_check": "document_in_person",
        "reason": "not theirs",
    });
    for (method, path, theirs, unknown, body) in [
        (
            "GET",
            "/v1/organizations/{id}/owners",
            a.as_uuid().to_string(),
            nobody(),
            None,
        ),
        (
            "POST",
            "/v1/organizations/{id}/owner-actions",
            a.as_uuid().to_string(),
            nobody(),
            Some(asks),
        ),
        (
            "POST",
            "/v1/owner-actions/{id}/approve",
            owner_action.clone(),
            nobody(),
            None,
        ),
        (
            "POST",
            "/v1/owner-actions/{id}/reject",
            owner_action.clone(),
            nobody(),
            Some(json!({ "reason": "not theirs" })),
        ),
        (
            "POST",
            "/v1/owner-actions/{id}/withdraw",
            owner_action.clone(),
            nobody(),
            None,
        ),
    ] {
        client
            .as_unknown(
                method,
                path,
                (&path.replace("{id}", &theirs), body.clone()),
                (&path.replace("{id}", &unknown), body),
                &b_bearer,
            )
            .await;
    }
    let listed = client
        .send(
            Some("/v1/owner-actions"),
            "GET",
            "/v1/owner-actions",
            &b_bearer,
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::FORBIDDEN, "{}", listed.text());
    assert!(!listed.text().contains(&owner_action));
    // Nor can B look A up: the answer is the same for a number nobody has.
    let mut answers = Vec::new();
    for phone in [testing::seeded_phone(1), "+260979999999".to_owned()] {
        let looked = client
            .send(
                Some("/v1/business-lookups"),
                "POST",
                "/v1/business-lookups",
                &b_bearer,
                Some(json!({ "owner_phone": phone })),
            )
            .await;
        assert_eq!(
            (looked.status, looked.code()),
            (StatusCode::FORBIDDEN, "not_permitted")
        );
        assert!(!looked.text().contains(&a.as_uuid().to_string()));
        answers.push(looked.code().to_owned());
    }
    assert_eq!(answers[0], answers[1]);
    // Staff reads of registrations (slice R3): B's Owner holds no grant, so
    // A's business answers as an unknown one does, and the list is refused
    // without naming any business.
    client
        .as_unknown(
            "GET",
            "/v1/organizations/{id}",
            (&format!("/v1/organizations/{}", a.as_uuid()), None),
            (&format!("/v1/organizations/{}", nobody()), None),
            &b_bearer,
        )
        .await;
    let listed = client
        .send(
            Some("/v1/organizations"),
            "GET",
            "/v1/organizations",
            &b_bearer,
            None,
        )
        .await;
    assert_eq!(
        (listed.status, listed.code()),
        (StatusCode::FORBIDDEN, "not_permitted"),
        "{}",
        listed.text()
    );
    assert!(!listed.text().contains(&a.as_uuid().to_string()));
    let invited = client
        .send(
            Some("/v1/invitations"),
            "POST",
            "/v1/invitations",
            &b_bearer,
            Some(json!({"phone": "+260970000123", "role_code": "viewer"})),
        )
        .await;
    assert_eq!(invited.status, StatusCode::CREATED, "{}", invited.text());
    for action in ["revoke", "accept"] {
        client
            .as_unknown(
                "POST",
                &format!("/v1/invitations/{{id}}/{action}"),
                (&format!("/v1/invitations/{invitation}/{action}"), None),
                (&format!("/v1/invitations/{}/{action}", nobody()), None),
                &b_bearer,
            )
            .await;
    }
    let role = json!({"role_code": "viewer"});
    client
        .as_unknown(
            "POST",
            "/v1/members/{id}/role",
            (&format!("/v1/members/{a_member}/role"), Some(role.clone())),
            (&format!("/v1/members/{}/role", nobody()), Some(role)),
            &b_bearer,
        )
        .await;
    let home = json!({"branch_id": null});
    client
        .as_unknown(
            "POST",
            "/v1/members/{id}/home-branch",
            (
                &format!("/v1/members/{a_member}/home-branch"),
                Some(home.clone()),
            ),
            (&format!("/v1/members/{}/home-branch", nobody()), Some(home)),
            &b_bearer,
        )
        .await;
    client
        .lists_none(
            "/v1/role-change-requests",
            "/v1/role-change-requests",
            &b_bearer,
            &theirs,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/role-change-requests/{id}/withdraw",
            (
                &format!("/v1/role-change-requests/{role_request}/withdraw"),
                None,
            ),
            (
                &format!("/v1/role-change-requests/{}/withdraw", nobody()),
                None,
            ),
            &b_bearer,
        )
        .await;
    for action in ["suspend", "reinstate", "remove"] {
        client
            .as_unknown(
                "POST",
                &format!("/v1/members/{{id}}/{action}"),
                (&format!("/v1/members/{a_member}/{action}"), None),
                (&format!("/v1/members/{}/{action}", nobody()), None),
                &b_bearer,
            )
            .await;
    }

    // Choosing A's organization.
    client
        .as_unknown(
            "POST",
            "/v1/sessions/organization",
            (
                "/v1/sessions/organization",
                Some(json!({"organization_id": a.as_uuid()})),
            ),
            (
                "/v1/sessions/organization",
                Some(json!({"organization_id": nobody()})),
            ),
            &b_owner.bearer,
        )
        .await;

    // A's records are as they were.
    let sale = client
        .own("GET", &format!("/v1/sales/{open_sale}"), &a_bearer, None)
        .await;
    assert_eq!(sale["state"], "open", "{sale}");
    let products = client
        .own("GET", "/v1/products", &a_bearer, None)
        .await
        .to_string();
    assert!(products.contains("\"unit_price_minor\":1500"), "{products}");
    let a_receipt = client
        .own("GET", &format!("/v1/receipts/{receipt}"), &a_bearer, None)
        .await;
    assert_eq!(a_receipt["reprint_count"], 0, "{a_receipt}");
    let approvals = client
        .own("GET", "/v1/approvals", &a_bearer, None)
        .await
        .to_string();
    assert!(approvals.contains(&approval), "{approvals}");
    let invitations = client
        .own("GET", "/v1/invitations", &a_bearer, None)
        .await
        .to_string();
    assert!(invitations.contains(&invitation), "{invitations}");
    let members = client.own("GET", "/v1/members", &a_bearer, None).await;
    let cashier = members["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["membership_id"] == a_member.as_str())
        .unwrap_or_else(|| panic!("{members}"));
    assert_eq!(
        (&cashier["status"], &cashier["role_code"]),
        (&json!("active"), &json!("cashier"))
    );
    let devices = client
        .own("GET", "/v1/devices", &a_bearer, None)
        .await
        .to_string();
    assert!(devices.contains(&device), "{devices}");
    let sessions = client
        .own("GET", "/v1/cashier-sessions", &a_bearer, None)
        .await
        .to_string();
    assert!(sessions.contains(&cashier_session), "{sessions}");
    let live = client
        .own("GET", "/v1/till-sessions/current", &a_pos, None)
        .await;
    assert_eq!(live["till_session_id"], till_session.as_str(), "{live}");

    // Transit routes need organizations that run Transit (POS-26), so two
    // more: E with a route, F the outsider. F's member and till see none of
    // E's routes, F may use the same name, and can't rename or retire E's.
    let mut lines = Vec::new();
    for n in [7, 8] {
        let owner = testing::seed_user(&options, n).await;
        let org = testing::seed_organization(&options, owner.user_id, "active").await;
        testing::seed_product(&options, org, scanpay_types::Product::Transit).await;
        let bearer = testing::seed_bound_bearer(&options, &owner, org).await;
        let till = testing::seed_till(&options, org).await;
        let (pos, _, _) = at_till(&options, &owner, org, till).await;
        lines.push((bearer, pos, till));
    }
    let (f_bearer, f_pos, f_till) = lines.pop().unwrap();
    let (e_bearer, e_pos, e_till) = lines.pop().unwrap();
    let stops = json!(["Lusaka", "Kabwe", "Kitwe"]);
    let route = client
        .own(
            "POST",
            "/v1/transit/routes",
            &e_bearer,
            Some(json!({"name": "Lusaka - Kitwe", "stops": stops})),
        )
        .await["route_id"]
        .as_str()
        .unwrap()
        .to_owned();
    for bearer in [&f_bearer, &f_pos] {
        client
            .lists_none(
                "/v1/transit/routes",
                "/v1/transit/routes?include_retired=true",
                bearer,
                &[&route],
            )
            .await;
    }
    let same_route = client
        .send(
            Some("/v1/transit/routes"),
            "POST",
            "/v1/transit/routes",
            &f_bearer,
            Some(json!({"name": "Lusaka - Kitwe", "stops": stops})),
        )
        .await;
    assert_eq!(
        same_route.status,
        StatusCode::CREATED,
        "{}",
        same_route.text()
    );
    client
        .as_unknown(
            "PATCH",
            "/v1/transit/routes/{id}",
            (
                &format!("/v1/transit/routes/{route}"),
                Some(json!({"name": "Mine now", "version": 1})),
            ),
            (
                &format!("/v1/transit/routes/{}", nobody()),
                Some(json!({"name": "Mine now", "version": 1})),
            ),
            &f_bearer,
        )
        .await;
    // Transit fares: F neither reads E's route's fares, prices E's route,
    // nor cancels E's fare.
    let later_fare = client
        .own(
            "POST",
            &format!("/v1/transit/routes/{route}/fares"),
            &e_bearer,
            Some(json!({"origin": 1, "destination": 3, "amount_minor": 9000,
                        "currency": "ZMW", "effective_from": "2099-01-01T00:00:00Z"})),
        )
        .await["fare_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/transit/routes/{id}/fares",
            (&format!("/v1/transit/routes/{route}/fares"), None),
            (&format!("/v1/transit/routes/{}/fares", nobody()), None),
            &f_pos,
        )
        .await;
    let price = json!({"origin": 1, "destination": 2, "amount_minor": 1, "currency": "ZMW"});
    client
        .as_unknown(
            "POST",
            "/v1/transit/routes/{id}/fares",
            (
                &format!("/v1/transit/routes/{route}/fares"),
                Some(price.clone()),
            ),
            (
                &format!("/v1/transit/routes/{}/fares", nobody()),
                Some(price),
            ),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/fares/{id}/cancel",
            (&format!("/v1/transit/fares/{later_fare}/cancel"), None),
            (&format!("/v1/transit/fares/{}/cancel", nobody()), None),
            &f_bearer,
        )
        .await;
    // Transit trips: F neither lists, reads, departs nor cancels E's trip,
    // nor schedules one on E's route.
    let trip = client
        .own(
            "POST",
            "/v1/transit/trips",
            &e_bearer,
            Some(json!({"route_id": route, "departs_at": "2099-01-01T08:00:00Z", "seats": 65})),
        )
        .await["trip_id"]
        .as_str()
        .unwrap()
        .to_owned();
    client
        .lists_none(
            "/v1/transit/trips",
            "/v1/transit/trips?limit=100",
            &f_pos,
            &[&trip],
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/transit/trips/{id}",
            (&format!("/v1/transit/trips/{trip}"), None),
            (&format!("/v1/transit/trips/{}", nobody()), None),
            &f_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/trips/{id}/depart",
            (
                &format!("/v1/transit/trips/{trip}/depart"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/transit/trips/{}/depart", nobody()),
                Some(json!({"version": 1})),
            ),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/trips/{id}/cancel",
            (
                &format!("/v1/transit/trips/{trip}/cancel"),
                Some(json!({"version": 1, "reason": "not mine"})),
            ),
            (
                &format!("/v1/transit/trips/{}/cancel", nobody()),
                Some(json!({"version": 1, "reason": "not mine"})),
            ),
            &f_bearer,
        )
        .await;
    // Transit tickets: F neither reads, tenders nor voids E's ticket sale,
    // nor reads or validates E's ticket, nor sells a ticket on E's trip.
    client
        .own(
            "POST",
            &format!("/v1/transit/routes/{route}/fares"),
            &e_bearer,
            Some(json!({"origin": 1, "destination": 2, "amount_minor": 9000, "currency": "ZMW"})),
        )
        .await;
    client
        .own(
            "POST",
            &format!("/v1/tills/{e_till}/sessions"),
            &e_pos,
            Some(json!({"currency": "ZMW", "float_minor": 0})),
        )
        .await;
    let ticket_sale = Uuid::now_v7();
    let sold = client
        .own(
            "POST",
            "/v1/transit/ticket-sales",
            &e_pos,
            Some(json!({"sale_id": ticket_sale, "trip_id": trip,
                        "tickets": [{"origin": 1, "destination": 2}]})),
        )
        .await;
    let ticket = sold["tickets"][0]["ticket_id"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/transit/ticket-sales/{id}",
            (&format!("/v1/transit/ticket-sales/{ticket_sale}"), None),
            (&format!("/v1/transit/ticket-sales/{}", nobody()), None),
            &f_pos,
        )
        .await;
    let pay = json!({"currency": "ZMW", "payable_minor": 9000,
                     "cash_received_minor": 9000, "change_minor": 0});
    client
        .as_unknown(
            "POST",
            "/v1/transit/ticket-sales/{id}/tenders",
            (
                &format!("/v1/transit/ticket-sales/{ticket_sale}/tenders"),
                Some(pay.clone()),
            ),
            (
                &format!("/v1/transit/ticket-sales/{}/tenders", nobody()),
                Some(pay),
            ),
            &f_pos,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/ticket-sales/{id}/void",
            (
                &format!("/v1/transit/ticket-sales/{ticket_sale}/void"),
                Some(json!({"reason": "not mine"})),
            ),
            (
                &format!("/v1/transit/ticket-sales/{}/void", nobody()),
                Some(json!({"reason": "not mine"})),
            ),
            &f_pos,
        )
        .await;
    client
        .as_unknown(
            "GET",
            "/v1/transit/tickets/{id}",
            (&format!("/v1/transit/tickets/{ticket}"), None),
            (&format!("/v1/transit/tickets/{}", nobody()), None),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/tickets/{id}/validate",
            (&format!("/v1/transit/tickets/{ticket}/validate"), None),
            (&format!("/v1/transit/tickets/{}/validate", nobody()), None),
            &f_pos,
        )
        .await;
    // E pays for its ticket and asks for its refund: F never reaches either.
    let ticket_paid = client
        .own(
            "POST",
            &format!("/v1/transit/ticket-sales/{ticket_sale}/tenders"),
            &e_pos,
            Some(json!({"currency": "ZMW", "payable_minor": 9000,
                        "cash_received_minor": 9000, "change_minor": 0})),
        )
        .await;
    // E's receipt by number: F neither reads nor reprints it.
    let e_number = ticket_paid["receipt_number"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/transit/receipts/{number}",
            (&format!("/v1/transit/receipts/{e_number}"), None),
            ("/v1/transit/receipts/B01-T99-000001", None),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/receipts/{number}/reprints",
            (&format!("/v1/transit/receipts/{e_number}/reprints"), None),
            ("/v1/transit/receipts/B01-T99-000001/reprints", None),
            &f_pos,
        )
        .await;
    // V17: E holds a sale its till made offline (not at the fare); F's till
    // can't sync onto E's trip, and F's member neither lists nor decides it.
    let till_and_clock = |till: Uuid| {
        let options = options.clone();
        async move {
            let (code, ms): (String, i64) = sqlx::query_as(
                "SELECT code, (extract(epoch FROM clock_timestamp()) * 1000)::bigint \
                 FROM retail.tills WHERE id = $1",
            )
            .bind(till)
            .fetch_one(
                &mut <sqlx::PgConnection as sqlx::Connection>::connect_with(&options)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
            (code, ms)
        }
    };
    let offline = |code: &str, ms: i64, counter: u32, trip: &str, amount: i64| {
        let random = Uuid::now_v7().as_u128() & 0x3fff_ffff_ffff_ffff;
        let id = Uuid::from_u128(
            (u128::try_from(ms).unwrap() << 80) | (0x7u128 << 76) | (0x2u128 << 62) | random,
        );
        (
            id.to_string(),
            json!({"sale_id": id, "trip_id": trip, "made_at_ms": ms,
                   "provisional_reference": format!("P-{code}-{counter}"),
                   "tickets": [{"origin": 1, "destination": 2, "amount_minor": amount,
                                "boarded": false}],
                   "currency": "ZMW", "payable_minor": amount,
                   "cash_received_minor": amount, "change_minor": 0}),
        )
    };
    let (e_code, e_ms) = till_and_clock(e_till).await;
    let (e_held, held) = offline(&e_code, e_ms, 1, &trip, 8000);
    let held = client
        .own("POST", "/v1/transit/sync/ticket-sales", &e_pos, Some(held))
        .await;
    assert_eq!(held["status"], "held_for_review", "{held}");
    // Slice 2f: A's till session is no more E's than an unknown one is.
    for (counter, session) in [(2, till_session.clone()), (3, nobody().to_string())] {
        let (_, mut sale) = offline(&e_code, e_ms, counter, &trip, 8000);
        sale["till_session_id"] = json!(session);
        let held = client
            .own("POST", "/v1/transit/sync/ticket-sales", &e_pos, Some(sale))
            .await;
        assert_eq!(
            held["reasons"],
            json!(["fare_changed", "made_by_unverified"]),
            "{held}"
        );
        assert!(!held.to_string().contains(&session), "{held}");
    }
    let (f_code, f_ms) = till_and_clock(f_till).await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/sync/ticket-sales",
            (
                "/v1/transit/sync/ticket-sales",
                Some(offline(&f_code, f_ms, 1, &trip, 9000).1),
            ),
            (
                "/v1/transit/sync/ticket-sales",
                Some(offline(&f_code, f_ms, 2, &nobody().to_string(), 9000).1),
            ),
            &f_pos,
        )
        .await;
    client
        .lists_none(
            "/v1/transit/sync/held",
            "/v1/transit/sync/held",
            &f_bearer,
            &[&e_held],
        )
        .await;
    client
        .lists_none(
            "/v1/transit/sync/held",
            "/v1/transit/sync/held",
            &f_pos,
            &[&e_held],
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/sync/held/{id}/accept",
            (&format!("/v1/transit/sync/held/{e_held}/accept"), None),
            (&format!("/v1/transit/sync/held/{}/accept", nobody()), None),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/sync/held/{id}/reject",
            (
                &format!("/v1/transit/sync/held/{e_held}/reject"),
                Some(json!({"reason": "not mine"})),
            ),
            (
                &format!("/v1/transit/sync/held/{}/reject", nobody()),
                Some(json!({"reason": "not mine"})),
            ),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/tickets/{id}/refunds",
            (&format!("/v1/transit/tickets/{ticket}/refunds"), None),
            (&format!("/v1/transit/tickets/{}/refunds", nobody()), None),
            &f_pos,
        )
        .await;
    let ticket_refund = client
        .own(
            "POST",
            &format!("/v1/transit/tickets/{ticket}/refunds"),
            &e_pos,
            None,
        )
        .await;
    let ticket_refund = ticket_refund["refund_id"].as_str().unwrap().to_owned();
    client
        .as_unknown(
            "GET",
            "/v1/transit/ticket-refunds/{id}",
            (&format!("/v1/transit/ticket-refunds/{ticket_refund}"), None),
            (&format!("/v1/transit/ticket-refunds/{}", nobody()), None),
            &f_bearer,
        )
        .await;
    client
        .as_unknown(
            "POST",
            "/v1/transit/ticket-refunds/{id}/execute",
            (
                &format!("/v1/transit/ticket-refunds/{ticket_refund}/execute"),
                None,
            ),
            (
                &format!("/v1/transit/ticket-refunds/{}/execute", nobody()),
                None,
            ),
            &f_pos,
        )
        .await;
    // The tickets export: E's has its ticket, F's only the header.
    let tickets_uri = format!(
        "/v1/exports/transit-tickets?{}",
        crate::contract_walk::recent_days(&pool).await
    );
    let own = client
        .send(None, "GET", &tickets_uri, &e_bearer, None)
        .await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.text());
    assert!(own.text().contains(&ticket), "{}", own.text());
    let empty = client
        .send(
            Some("/v1/exports/transit-tickets"),
            "GET",
            &tickets_uri,
            &f_bearer,
            None,
        )
        .await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.text());
    assert_eq!(empty.text().lines().count(), 1, "{}", empty.text());
    // With its own session open, so the refusal is about the trip.
    client
        .own(
            "POST",
            &format!("/v1/tills/{f_till}/sessions"),
            &f_pos,
            Some(json!({"currency": "ZMW", "float_minor": 0})),
        )
        .await;
    let on_their_trip = client
        .send(
            Some("/v1/transit/ticket-sales"),
            "POST",
            "/v1/transit/ticket-sales",
            &f_pos,
            Some(json!({"sale_id": Uuid::now_v7(), "trip_id": trip,
                        "tickets": [{"origin": 1, "destination": 2}]})),
        )
        .await;
    assert_eq!(
        on_their_trip.status,
        StatusCode::NOT_FOUND,
        "{}",
        on_their_trip.text()
    );
    let on_theirs = client
        .send(
            Some("/v1/transit/trips"),
            "POST",
            "/v1/transit/trips",
            &f_bearer,
            Some(json!({"route_id": route, "departs_at": "2099-01-01T08:00:00Z", "seats": 65})),
        )
        .await;
    assert_eq!(
        on_theirs.status,
        StatusCode::NOT_FOUND,
        "{}",
        on_theirs.text()
    );
    client
        .as_unknown(
            "POST",
            "/v1/transit/routes/{id}/retire",
            (
                &format!("/v1/transit/routes/{route}/retire"),
                Some(json!({"version": 1})),
            ),
            (
                &format!("/v1/transit/routes/{}/retire", nobody()),
                Some(json!({"version": 1})),
            ),
            &f_bearer,
        )
        .await;

    // Every documented operation was exercised or is exempt.
    let exempt: BTreeSet<_> = EXEMPT
        .iter()
        .map(|(m, p, _)| ((*m).to_owned(), (*p).to_owned()))
        .collect();
    let missing: Vec<_> = documented()
        .into_iter()
        .filter(|op| !client.exercised.contains(op) && !exempt.contains(op))
        .collect();
    assert!(
        missing.is_empty(),
        "no cross-organization case for {missing:?}"
    );
}
