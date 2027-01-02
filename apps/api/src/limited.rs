//! Request limits through the router the server mounts (05 §1, §4; 06 P13):
//! a user, a device and an organization are each refused past their quota
//! with `429 rate_limited` and a `Retry-After`, others are not, and a refused
//! request has no effect. Sign-in is limited per client address and step,
//! with the address read through the trusted proxies.

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode, header::RETRY_AFTER},
};
use http_body_util::BodyExt;
use scanpay_shared::domain::auth::AuthKey;
use scanpay_tx::testing::{self, SeededUser};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use tokio::sync::OnceCell;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{
    client::TrustedProxies,
    limits::{Limits, Quotas, SignInLimits, SignInQuotas},
    sign_in::OtpDelivery,
};

const SMALL: Quotas = Quotas {
    per_user: 3,
    per_device: 2,
    per_organization: 6,
    window: Duration::from_secs(60),
};

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_api_limits_test"))
        .await
        .clone()
}

/// A router with its own counts, so tests don't share them.
async fn router() -> Router {
    let pool = testing::app_pool(&options().await, 2).await;
    let routes = crate::api_routes(
        &pool,
        crate::Secrets {
            auth_key: &AuthKey::new(&[7; 32]).unwrap(),
            pin_pepper: &scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap(),
        },
        OtpDelivery::Unavailable,
        TrustedProxies::default(),
        Limits::new(SMALL),
        SignInLimits::unlimited(),
        crate::Switches {
            recorded_tenders: false,
            ..Default::default()
        },
    );
    crate::app(routes).layer(MockConnectInfo(SocketAddr::from(([10, 3, 0, 1], 4000))))
}

struct Answer {
    status: StatusCode,
    retry_after: Option<u64>,
    body: Value,
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    bearer: &str,
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", bearer)
        .header("idempotency-key", Uuid::now_v7().to_string());
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .map(|value| value.to_str().unwrap().parse().unwrap());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer {
        status,
        retry_after,
        body,
    }
}

async fn get(router: &Router, uri: &str, bearer: &str) -> Answer {
    send(router, "GET", uri, bearer, None).await
}

fn assert_limited(answer: &Answer) {
    assert_limited_for(answer, 60);
}

fn assert_limited_for(answer: &Answer, window: u64) {
    assert_eq!(
        answer.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        answer.body
    );
    assert_eq!(answer.body["code"], "rate_limited");
    let retry_after = answer.retry_after.expect("a Retry-After header");
    assert!(
        (1..=window).contains(&retry_after),
        "Retry-After {retry_after}"
    );
}

async fn organization(options: &PgConnectOptions, n: u32) -> (OrganizationId, String) {
    let owner = testing::seed_user(options, n).await;
    let org = testing::seed_organization(options, owner.user_id, "active").await;
    let bearer = testing::seed_bound_bearer(options, &owner, org).await;
    (org, bearer)
}

async fn member(options: &PgConnectOptions, org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = testing::seed_user(options, n).await;
    testing::seed_member(options, org, seeded.user_id, role, "active").await;
    seeded
}

/// A cashier token for `org` at a new terminal of a new till.
async fn cashier_at_till(options: &PgConnectOptions, org: OrganizationId, n: u32) -> String {
    let cashier = member(options, org, n, "cashier").await;
    let till = testing::seed_till(options, org).await;
    let device = testing::seed_device(options, org, till, Uuid::now_v7().as_bytes()).await;
    testing::seed_cashier_session(options, &cashier, org, device)
        .await
        .bearer
}

#[tokio::test]
async fn a_user_is_refused_past_their_quota_and_others_are_not() {
    let options = options().await;
    let router = router().await;
    let (org, owner) = organization(&options, 1).await;
    for _ in 0..3 {
        assert_eq!(
            get(&router, "/v1/tills", &owner).await.status,
            StatusCode::OK
        );
    }
    assert_limited(&get(&router, "/v1/tills", &owner).await);

    let manager = member(&options, org, 2, "manager").await;
    let manager = testing::seed_bound_bearer(&options, &manager, org).await;
    assert_eq!(
        get(&router, "/v1/tills", &manager).await.status,
        StatusCode::OK,
        "another user of the same organization"
    );
}

#[tokio::test]
async fn a_user_with_no_organization_selected_is_counted_too() {
    let options = options().await;
    let router = router().await;
    let user = testing::seed_user(&options, 3).await;
    for _ in 0..3 {
        assert_eq!(
            get(&router, "/v1/me/invitations", &user.bearer)
                .await
                .status,
            StatusCode::OK
        );
    }
    assert_limited(&get(&router, "/v1/me/invitations", &user.bearer).await);
}

#[tokio::test]
async fn a_device_is_refused_past_its_quota_and_other_devices_are_not() {
    let options = options().await;
    let router = router().await;
    let (org, _) = organization(&options, 4).await;
    let first = cashier_at_till(&options, org, 5).await;
    for _ in 0..2 {
        assert_eq!(
            get(&router, "/v1/products", &first).await.status,
            StatusCode::OK
        );
    }
    assert_limited(&get(&router, "/v1/products", &first).await);

    let second = cashier_at_till(&options, org, 6).await;
    assert_eq!(
        get(&router, "/v1/products", &second).await.status,
        StatusCode::OK,
        "another terminal of the same organization"
    );
}

#[tokio::test]
async fn an_organization_is_refused_past_its_quota_and_others_are_not() {
    let options = options().await;
    let router = router().await;
    let (org, owner) = organization(&options, 7).await;
    let manager = member(&options, org, 8, "manager").await;
    let manager = testing::seed_bound_bearer(&options, &manager, org).await;
    let cashier = cashier_at_till(&options, org, 9).await;
    for bearer in [&owner, &manager] {
        for _ in 0..3 {
            assert_eq!(
                get(&router, "/v1/tills", bearer).await.status,
                StatusCode::OK
            );
        }
    }
    // Six requests: the organization is at its quota, though the cashier's
    // terminal has made none.
    assert_limited(&get(&router, "/v1/products", &cashier).await);

    let (_, elsewhere) = organization(&options, 10).await;
    assert_eq!(
        get(&router, "/v1/tills", &elsewhere).await.status,
        StatusCode::OK,
        "another organization"
    );
}

#[tokio::test]
async fn p13_a_refused_request_has_no_effect() {
    let options = options().await;
    let router = router().await;
    let (org, owner) = organization(&options, 11).await;
    for _ in 0..3 {
        get(&router, "/v1/tills", &owner).await;
    }
    let refused = send(
        &router,
        "POST",
        "/v1/tills",
        &owner,
        Some(json!({ "code": "T01", "name": "Front counter" })),
    )
    .await;
    assert_limited(&refused);

    let manager = member(&options, org, 12, "manager").await;
    let manager = testing::seed_bound_bearer(&options, &manager, org).await;
    assert_eq!(
        get(&router, "/v1/tills", &manager).await.body,
        json!({ "tills": [] })
    );
}

#[tokio::test]
async fn requests_that_fail_authentication_are_not_counted() {
    let router = router().await;
    let unknown = format!("Bearer test-token-{}", Uuid::now_v7().simple());
    for _ in 0..10 {
        let answer = get(&router, "/v1/tills", &unknown).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }
}

const FEW: SignInQuotas = SignInQuotas {
    request_code: 2,
    verify_code: 3,
    refresh: 4,
    till: 5,
    window: Duration::from_secs(600),
};

/// The sign-in routes with a fixed code, so a request that gets through
/// stores a challenge; no client address yet (see [`from`]).
async fn sign_in_router(trusted: TrustedProxies) -> Router {
    let pool = testing::app_pool(&options().await, 2).await;
    let routes = crate::api_routes(
        &pool,
        crate::Secrets {
            auth_key: &AuthKey::new(&[7; 32]).unwrap(),
            pin_pepper: &scanpay_shared::domain::pin::PinPepper::new(&[8; 32]).unwrap(),
        },
        OtpDelivery::LocalFixed("123456".parse().unwrap()),
        trusted,
        Limits::unlimited(),
        SignInLimits::new(FEW),
        crate::Switches {
            recorded_tenders: false,
            ..Default::default()
        },
    );
    crate::app(routes)
}

/// The same router, and so the same counts, with requests from `peer`.
fn from(router: &Router, peer: [u8; 4]) -> Router {
    router
        .clone()
        .layer(MockConnectInfo(SocketAddr::from((peer, 4000))))
}

async fn post(router: &Router, uri: &str, body: Value, forwarded_for: Option<&str>) -> Answer {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(forwarded_for) = forwarded_for {
        request = request.header("x-forwarded-for", forwarded_for);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .map(|value| value.to_str().unwrap().parse().unwrap());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer {
        status,
        retry_after,
        body,
    }
}

async fn request_code(router: &Router, phone: &str, forwarded_for: Option<&str>) -> Answer {
    post(
        router,
        "/v1/auth/otp",
        json!({ "phone": phone }),
        forwarded_for,
    )
    .await
}

#[tokio::test]
async fn requesting_codes_is_limited_per_address() {
    let router = sign_in_router(TrustedProxies::default()).await;
    let (a, b) = (from(&router, [10, 4, 0, 1]), from(&router, [10, 4, 0, 2]));
    for phone in ["+260971100001", "+260971100002"] {
        assert_eq!(
            request_code(&a, phone, None).await.status,
            StatusCode::ACCEPTED
        );
    }
    assert_limited_for(&request_code(&a, "+260971100003", None).await, 600);
    assert_eq!(
        request_code(&b, "+260971100004", None).await.status,
        StatusCode::ACCEPTED,
        "another address"
    );
}

#[tokio::test]
async fn verifying_and_refreshing_are_counted_separately_and_before_the_body_is_read() {
    let router = sign_in_router(TrustedProxies::default()).await;
    let a = from(&router, [10, 4, 1, 1]);
    for _ in 0..3 {
        let answer = post(&a, "/v1/auth/otp/verify", json!({}), None).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    }
    assert_limited_for(&post(&a, "/v1/auth/otp/verify", json!({}), None).await, 600);
    for _ in 0..4 {
        let answer = post(&a, "/v1/sessions/refresh", json!({}), None).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    }
    assert_limited_for(
        &post(&a, "/v1/sessions/refresh", json!({}), None).await,
        600,
    );
    assert_eq!(
        request_code(&a, "+260971100011", None).await.status,
        StatusCode::ACCEPTED,
        "requesting a code has its own count"
    );
}

/// Slice 1: a till with no token (a challenge, its sign-in list, a PIN
/// sign-in) shares one count per address, before the body is read.
#[tokio::test]
async fn adr_018_a_till_with_no_token_is_limited_per_address() {
    let router = sign_in_router(TrustedProxies::default()).await;
    let (a, b) = (from(&router, [10, 4, 2, 1]), from(&router, [10, 4, 2, 2]));
    let device = uuid::Uuid::now_v7();
    for _ in 0..3 {
        let answer = post(
            &a,
            &format!("/v1/devices/{device}/challenges"),
            json!({}),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::CREATED);
    }
    let answer = post(
        &a,
        &format!("/v1/devices/{device}/sign-in-list"),
        json!({}),
        None,
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let answer = post(&a, "/v1/cashier-sessions/pin", json!({}), None).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_limited_for(
        &post(
            &a,
            &format!("/v1/devices/{device}/challenges"),
            json!({}),
            None,
        )
        .await,
        600,
    );
    assert_limited_for(
        &post(&a, "/v1/cashier-sessions/pin", json!({}), None).await,
        600,
    );
    let answer = post(
        &b,
        &format!("/v1/devices/{device}/challenges"),
        json!({}),
        None,
    )
    .await;
    assert_eq!(answer.status, StatusCode::CREATED, "another address");
}

#[tokio::test]
async fn behind_trusted_proxies_each_client_is_counted_by_its_own_address() {
    let router = sign_in_router(TrustedProxies::parse("10.5.0.0/16").unwrap()).await;
    let edge = from(&router, [10, 5, 0, 9]);
    let first = Some("198.51.100.1");
    for phone in ["+260971100021", "+260971100022"] {
        assert_eq!(
            request_code(&edge, phone, first).await.status,
            StatusCode::ACCEPTED
        );
    }
    assert_limited_for(&request_code(&edge, "+260971100023", first).await, 600);
    assert_eq!(
        request_code(&edge, "+260971100024", Some("198.51.100.2"))
            .await
            .status,
        StatusCode::ACCEPTED,
        "another client through the same proxy"
    );
    assert_eq!(
        request_code(&edge, "+260971100025", Some("198.51.100.1, 198.51.100.3"))
            .await
            .status,
        StatusCode::ACCEPTED,
        "naming the limited client on the left changes nothing: this is 198.51.100.3"
    );
}

#[tokio::test]
async fn p13_a_refused_sign_in_request_has_no_effect() {
    let router = sign_in_router(TrustedProxies::default()).await;
    let (a, b) = (from(&router, [10, 4, 2, 1]), from(&router, [10, 4, 2, 2]));
    request_code(&a, "+260971100031", None).await;
    request_code(&a, "+260971100032", None).await;
    assert_limited_for(&request_code(&a, "+260971100033", None).await, 600);
    // Had the refused request stored a challenge, this phone would be in its
    // one-minute cooldown (429 otp_cooldown).
    assert_eq!(
        request_code(&b, "+260971100033", None).await.status,
        StatusCode::ACCEPTED
    );
}
