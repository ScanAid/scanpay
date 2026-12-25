//! Device enrollment (04 §8.0.2–8.0.4; R-06; POS-24) against real PostgreSQL
//! with the real roles: `issue_device_enrollment_code` and `revoke_device`
//! (`device.manage`, DEC-31), `enroll_device` with only a code, and the list.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_devices_test`. Each test
//! seeds its own users, organization and till, and uses its own client
//! address, so the tests run in parallel.

use std::net::IpAddr;

use p256::{
    ecdsa::{SigningKey, VerifyingKey},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::device::{self, Enrollment, Issued},
    domain::{
        auth::{AuthKey, DeviceKey},
        device::EnrollmentCode,
    },
};
use scanpay_tx::{
    CommandError, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_devices_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

/// A till in `org`, written as superuser (retail's own tests cover its
/// command).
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

fn auth_key() -> AuthKey {
    AuthKey::new(&[7; 32]).unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

/// A client address of its own for each test, so failure counts don't mix.
fn address(n: u8) -> IpAddr {
    IpAddr::from([10, 0, 0, n])
}

fn terminal(seed: u8) -> DeviceKey {
    let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
    let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
    DeviceKey::from_spki_der(spki.as_bytes()).unwrap()
}

async fn issue(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    till_id: Uuid,
) -> Result<Issued, CommandError> {
    device::issue_device_enrollment_code(pool, caller, key(n), "req-devices", till_id, &auth_key())
        .await
}

async fn issued_code(pool: &PgPool, caller: &SignedIn, n: u32, till_id: Uuid) -> EnrollmentCode {
    let issued = issue(pool, caller, n, till_id).await.unwrap();
    assert!(matches!(issued.completed.outcome, Outcome::Succeeded(_)));
    issued.code.expect("a new code")
}

async fn enroll(pool: &PgPool, from: u8, code: &EnrollmentCode, device: &DeviceKey) -> Enrollment {
    device::enroll_device(pool, &auth_key(), address(from), code, device, "req-enroll")
        .await
        .unwrap()
}

fn enrolled(enrollment: Enrollment) -> (Uuid, OrganizationId, Uuid, bool) {
    match enrollment {
        Enrollment::Enrolled {
            device_id,
            organization_id,
            till_id,
            replayed,
        } => (device_id, organization_id, till_id, replayed),
        Enrollment::Refused(code) => panic!("expected enrollment, got {code}"),
    }
}

fn refused(enrollment: Enrollment) -> &'static str {
    match enrollment {
        Enrollment::Refused(code) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn shr_20_an_administrator_issues_a_code_and_a_terminal_enrolls_with_it() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;

    let issued = issue(&pool, &caller, 1, till_id).await.unwrap();
    let Outcome::Succeeded(result) = &issued.completed.outcome else {
        panic!("{:?}", issued.completed.outcome)
    };
    assert_eq!(result["till_id"], till_id.to_string());
    assert!(
        result.get("code").is_none(),
        "the stored result holds no code"
    );
    let code = issued.code.unwrap();

    let device = terminal(1);
    let (device_id, device_org, device_till, replayed) =
        enrolled(enroll(&pool, 1, &code, &device).await);
    assert_eq!((device_org, device_till, replayed), (org, till_id, false));

    let (status, public_key, issuer): (String, Vec<u8>, Uuid) = sqlx::query_as(
        "SELECT status, public_key, enrolled_by_user_id FROM shared.devices WHERE id = $1",
    )
    .bind(device_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(status, "active");
    assert_eq!(public_key, device.spki_der());
    assert_eq!(issuer, owner.user_id);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action IN ('issue_device_enrollment_code', 'enroll_device') AND outcome = 'succeeded'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audits, 2);
}

#[tokio::test]
async fn a_retried_issue_shows_the_same_code_and_a_retried_enrollment_the_same_device() {
    let pool = pool().await;
    let owner = user(2).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;

    let first = issued_code(&pool, &caller, 2, till_id).await;
    let again = issue(&pool, &caller, 2, till_id).await.unwrap();
    assert!(again.completed.replayed);
    assert_eq!(again.code, Some(first.clone()));

    let device = terminal(2);
    let (id, ..) = enrolled(enroll(&pool, 2, &first, &device).await);
    let (id_again, .., replayed) = enrolled(enroll(&pool, 2, &first, &device).await);
    assert_eq!((id_again, replayed), (id, true));
}

#[tokio::test]
async fn shr_18_a_code_is_single_use_and_expires() {
    let pool = pool().await;
    let owner = user(3).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;

    let code = issued_code(&pool, &caller, 3, till_id).await;
    enrolled(enroll(&pool, 3, &code, &terminal(3)).await);
    assert_eq!(
        refused(enroll(&pool, 3, &code, &terminal(4)).await),
        "code_used"
    );

    let stale = issued_code(&pool, &caller, 4, till_id).await;
    sqlx::query(
        "UPDATE shared.device_enrollment_codes \
         SET created_at = created_at - interval '11 minutes', \
             expires_at = expires_at - interval '11 minutes' WHERE code_hash = $1",
    )
    .bind(stale.hash(&auth_key()).as_slice())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(enroll(&pool, 3, &stale, &terminal(5)).await),
        "code_expired"
    );
}

#[tokio::test]
async fn shr_17_guessing_is_limited_per_address_and_counts_only_failures() {
    let pool = pool().await;
    let owner = user(4).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let good = issued_code(&pool, &caller, 5, till_id).await;

    for n in 0..10u32 {
        let guess: EnrollmentCode = format!("{:0>10}", n).parse().unwrap();
        assert_eq!(
            refused(enroll(&pool, 4, &guess, &terminal(6)).await),
            "code_invalid"
        );
    }
    assert_eq!(
        refused(enroll(&pool, 4, &good, &terminal(6)).await),
        "rate_limited",
        "even a valid code, once the address is limited"
    );
    // Another address is not limited, and the code is still unused.
    enrolled(enroll(&pool, 5, &good, &terminal(6)).await);

    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.device_enrollment_failures WHERE address_hash = $1",
    )
    .bind(scanpay_shared::domain::device::address_hash(&auth_key(), address(4)).as_slice())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(stored, 10, "the limited attempt adds no failure");
}

#[tokio::test]
async fn a_key_binds_to_one_device_only() {
    let pool = pool().await;
    let owner = user(5).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let (first, second) = (
        issued_code(&pool, &caller, 6, till_id).await,
        issued_code(&pool, &caller, 7, till_id).await,
    );
    enrolled(enroll(&pool, 6, &first, &terminal(7)).await);
    assert_eq!(
        refused(enroll(&pool, 6, &second, &terminal(7)).await),
        "device_already_bound"
    );
    // A till may have many devices.
    enrolled(enroll(&pool, 6, &second, &terminal(8)).await);
}

#[tokio::test]
async fn dec31_a_manager_may_and_a_cashier_may_not_manage_devices() {
    let pool = pool().await;
    let (owner, manager, cashier) = (user(6).await, user(7).await, user(8).await);
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let options = options().await;
    testing::seed_member(&options, org, manager.user_id, "manager", "active").await;
    testing::seed_member(&options, org, cashier.user_id, "cashier", "active").await;

    issued_code(&pool, &bound(&pool, &manager, org).await, 8, till_id).await;
    let as_cashier = bound(&pool, &cashier, org).await;
    let refused = issue(&pool, &as_cashier, 9, till_id).await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("not_permitted"))
    ));
    assert!(matches!(
        device::list_devices(&pool, &as_cashier).await,
        Err(CommandError::Refused("not_permitted"))
    ));
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND actor_ref = $2 AND outcome = 'refused' AND refusal_code = 'not_permitted'",
    )
    .bind(org.as_uuid())
    .bind(cashier.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        audited, 1,
        "a sensitive command's refusal is audited (R-05)"
    );
}

#[tokio::test]
async fn r08_another_organizations_till_is_not_found() {
    let pool = pool().await;
    let (a, b) = (user(9).await, user(10).await);
    let (org_a, org_b) = (organization(&a).await, organization(&b).await);
    let till_b = till(org_b).await;
    let caller_a = bound(&pool, &a, org_a).await;

    let issued = issue(&pool, &caller_a, 10, till_b).await.unwrap();
    assert_eq!(
        issued.completed.outcome,
        Outcome::Refused("till_not_found".into())
    );
    assert!(issued.code.is_none());
    let unknown = issue(&pool, &caller_a, 11, Uuid::now_v7()).await.unwrap();
    assert_eq!(
        unknown.completed.outcome,
        Outcome::Refused("till_not_found".into())
    );
}

#[tokio::test]
async fn devices_are_listed_and_revoked_once_in_their_organization() {
    let pool = pool().await;
    let (owner, other) = (user(11).await, user(12).await);
    let (org, other_org) = (organization(&owner).await, organization(&other).await);
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let code = issued_code(&pool, &caller, 12, till_id).await;
    let (device_id, ..) = enrolled(enroll(&pool, 12, &code, &terminal(9)).await);

    let devices = device::list_devices(&pool, &caller).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        (devices[0].device_id, devices[0].till_id),
        (device_id, till_id)
    );
    assert_eq!(devices[0].status, "active");

    let as_other = bound(&pool, &other, other_org).await;
    let elsewhere = device::revoke_device(&pool, &as_other, key(13), "req", device_id)
        .await
        .unwrap();
    assert_eq!(
        elsewhere.outcome,
        Outcome::Refused("device_not_found".into())
    );

    let done = device::revoke_device(&pool, &caller, key(14), "req", device_id)
        .await
        .unwrap();
    assert!(matches!(done.outcome, Outcome::Succeeded(_)));
    let twice = device::revoke_device(&pool, &caller, key(15), "req", device_id)
        .await
        .unwrap();
    assert_eq!(twice.outcome, Outcome::Refused("already_revoked".into()));
    let revoke = |code: &str| vec![("revoke_device".to_owned(), code.to_owned())];
    assert_eq!(
        testing::refusal_audits(&options().await, org, device_id).await,
        revoke("already_revoked"),
        "each refusal is audited against the device it named (05 TX-8)"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, other_org, device_id).await,
        revoke("device_not_found"),
        "in the caller's organization, naming the id they sent"
    );
    let devices = device::list_devices(&pool, &caller).await.unwrap();
    assert_eq!(devices[0].status, "revoked");
    assert!(devices[0].revoked_at.is_some());
}
