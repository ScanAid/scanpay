//! Device enrollment (04 §8.0.2–8.0.4; R-06; POS-24) against real PostgreSQL
//! with the real roles: `issue_device_enrollment_code` and `revoke_device`
//! (`device.manage`, DEC-31), `enroll_device` with only a code, and the list;
//! and slice 2b (decided by Mwapsam 27 Dec 2026): a branch's connect
//! reference plus a 6-digit code, the per-branch lockout, checking a code
//! without using it, a device's name and kind, and the Owner changing the
//! connect reference.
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
    db::{
        branch,
        device::{self, Attempt, CodeCheck, Enrollment, Issued, NewDevice},
    },
    domain::{
        auth::{AuthKey, DeviceKey},
        device::{ConnectRef, DeviceName, EnrollmentCode, TerminalKind},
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

/// The default branch's connect reference, as superuser.
async fn connect_ref(org: OrganizationId) -> ConnectRef {
    let r: String = sqlx::query_scalar(
        "SELECT connect_ref FROM shared.branches WHERE organization_id = $1 AND is_default",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    r.parse().unwrap()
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

/// A new code and its connect reference.
async fn issued_code(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    till_id: Uuid,
) -> (ConnectRef, EnrollmentCode) {
    let issued = issue(pool, caller, n, till_id).await.unwrap();
    assert!(
        matches!(issued.completed.outcome, Outcome::Succeeded(_)),
        "{:?}",
        issued.completed.outcome
    );
    (
        issued.connect_ref.unwrap(),
        issued.code.expect("a new code"),
    )
}

async fn enroll_at(
    pool: &PgPool,
    from: u8,
    (connect_ref, code): &(ConnectRef, EnrollmentCode),
    device: &DeviceKey,
) -> Enrollment {
    device::enroll_device(
        pool,
        &auth_key(),
        address(from),
        &NewDevice {
            connect_ref,
            code,
            device,
            name: &DeviceName::parse("Counter 1").unwrap(),
            kind: TerminalKind::Countertop,
        },
        "req-enroll",
    )
    .await
    .unwrap()
    .outcome
}

async fn check(
    pool: &PgPool,
    from: u8,
    (connect_ref, code): &(ConnectRef, EnrollmentCode),
) -> Attempt<CodeCheck> {
    device::check_enrollment_code(pool, &auth_key(), address(from), connect_ref, code)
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

/// A wrong code at `connect_ref`.
fn wrong(connect_ref: &ConnectRef, good: &EnrollmentCode, n: u32) -> (ConnectRef, EnrollmentCode) {
    let mut guess: EnrollmentCode = format!("{n:06}").parse().unwrap();
    if &guess == good {
        guess = format!("{:06}", n + 1).parse().unwrap();
    }
    (connect_ref.clone(), guess)
}

async fn failures_from(from: u8) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM shared.device_enrollment_failures WHERE address_hash = $1",
    )
    .bind(scanpay_shared::domain::device::address_hash(&auth_key(), address(from)).as_slice())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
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
    assert_eq!(result["connect_ref"], connect_ref(org).await.as_str());
    assert!(result["branch_id"].is_string());
    assert!(
        result.get("code").is_none(),
        "the stored result holds no code"
    );
    let code = (issued.connect_ref.unwrap(), issued.code.unwrap());
    assert_eq!(code.1.as_str().len(), 6);

    let device = terminal(1);
    let (device_id, device_org, device_till, replayed) =
        enrolled(enroll_at(&pool, 1, &code, &device).await);
    assert_eq!((device_org, device_till, replayed), (org, till_id, false));

    let (status, public_key, issuer, name, kind): (String, Vec<u8>, Uuid, String, String) =
        sqlx::query_as(
            "SELECT status, public_key, enrolled_by_user_id, name, terminal_kind \
             FROM shared.devices WHERE id = $1",
        )
        .bind(device_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(status, "active");
    assert_eq!(public_key, device.spki_der());
    assert_eq!(issuer, owner.user_id);
    assert_eq!((name.as_str(), kind.as_str()), ("Counter 1", "countertop"));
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
    assert_eq!(again.code, Some(first.1.clone()));
    assert_eq!(again.connect_ref, Some(first.0.clone()));

    let device = terminal(2);
    let (id, ..) = enrolled(enroll_at(&pool, 2, &first, &device).await);
    let (id_again, .., replayed) = enrolled(enroll_at(&pool, 2, &first, &device).await);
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
    enrolled(enroll_at(&pool, 3, &code, &terminal(3)).await);
    assert_eq!(
        refused(enroll_at(&pool, 3, &code, &terminal(4)).await),
        "code_used"
    );

    let stale = issued_code(&pool, &caller, 4, till_id).await;
    sqlx::query(
        "UPDATE shared.device_enrollment_codes \
         SET created_at = created_at - interval '11 minutes', \
             expires_at = expires_at - interval '11 minutes' WHERE code_hash = $1",
    )
    .bind(stale.1.hash(&auth_key(), &stale.0).as_slice())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(enroll_at(&pool, 3, &stale, &terminal(5)).await),
        "code_expired"
    );
}

#[tokio::test]
async fn shr_17_guessing_is_limited_to_30_per_address_in_15_minutes() {
    let pool = pool().await;
    let owner = user(4).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let good = issued_code(&pool, &caller, 5, till_id).await;

    // Unknown references, so no branch counts them.
    for n in 0..30u32 {
        let guess = (
            format!("Z{:0>4}", n)
                .replace('0', "2")
                .replace('1', "3")
                .parse()
                .unwrap(),
            good.1.clone(),
        );
        assert_eq!(
            refused(enroll_at(&pool, 4, &guess, &terminal(6)).await),
            "code_invalid"
        );
    }
    assert_eq!(
        refused(enroll_at(&pool, 4, &good, &terminal(6)).await),
        "rate_limited",
        "even a valid code, once the address is limited"
    );
    assert_eq!(
        failures_from(4).await,
        30,
        "the limited attempt adds no failure"
    );
    // Another address is not limited, and the code is still unused.
    enrolled(enroll_at(&pool, 5, &good, &terminal(6)).await);
}

#[tokio::test]
async fn slice_2b_an_unknown_reference_and_a_wrong_code_get_the_same_answer() {
    let pool = pool().await;
    let (owner, other) = (user(20).await, user(21).await);
    let (org, other_org) = (organization(&owner).await, organization(&other).await);
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let good = issued_code(&pool, &caller, 20, till_id).await;

    for (n, attempt) in [
        wrong(&good.0, &good.1, 111111),
        ("ZZZZZ".parse().unwrap(), good.1.clone()),
        (connect_ref(other_org).await, good.1.clone()),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            refused(enroll_at(&pool, 20, &attempt, &terminal(20)).await),
            "code_invalid",
            "attempt {n}"
        );
        assert!(matches!(
            check(&pool, 20, &attempt).await.outcome,
            CodeCheck::Refused("code_invalid")
        ));
    }
    enrolled(enroll_at(&pool, 21, &good, &terminal(20)).await);
}

#[tokio::test]
async fn slice_2b_checking_a_code_names_the_place_and_never_uses_it() {
    let pool = pool().await;
    let owner = user(22).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let good = issued_code(&pool, &caller, 22, till_id).await;

    let checked = check(&pool, 22, &good).await;
    let CodeCheck::Valid {
        organization_name,
        branch_name,
    } = checked.outcome
    else {
        panic!("{checked:?}")
    };
    assert_eq!(branch_name, "Main branch");
    assert!(!organization_name.is_empty());
    assert!(!checked.alarm);
    assert_eq!(failures_from(22).await, 0, "a good check is no failure");

    assert!(matches!(
        check(&pool, 22, &wrong(&good.0, &good.1, 222222))
            .await
            .outcome,
        CodeCheck::Refused("code_invalid")
    ));
    assert_eq!(failures_from(22).await, 1, "a wrong check counts");
    // Still good: checking didn't use it.
    enrolled(enroll_at(&pool, 22, &good, &terminal(22)).await);
    assert!(matches!(
        check(&pool, 22, &good).await.outcome,
        CodeCheck::Refused("code_used")
    ));
}

#[tokio::test]
async fn slice_2b_five_wrong_codes_at_a_branch_cancel_its_codes_and_pause_new_ones() {
    let pool = pool().await;
    let owner = user(24).await;
    let org = organization(&owner).await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let good = issued_code(&pool, &caller, 24, till_id).await;

    // From five different addresses: the branch counts them all.
    for n in 0..4u8 {
        assert_eq!(
            refused(
                enroll_at(
                    &pool,
                    30 + n,
                    &wrong(&good.0, &good.1, 300000 + u32::from(n)),
                    &terminal(24)
                )
                .await
            ),
            "code_invalid"
        );
    }
    enrolled(
        enroll_at(
            &pool,
            40,
            &issued_code(&pool, &caller, 25, till_id).await,
            &terminal(25),
        )
        .await,
    );
    assert!(matches!(
        check(&pool, 34, &wrong(&good.0, &good.1, 300004))
            .await
            .outcome,
        CodeCheck::Refused("code_invalid")
    ));
    // The fifth cancelled the open code: it is now invalid, like a guess.
    assert_eq!(
        refused(enroll_at(&pool, 41, &good, &terminal(26)).await),
        "code_invalid"
    );
    let paused = issue(&pool, &caller, 26, till_id).await.unwrap();
    assert_eq!(
        paused.completed.outcome,
        Outcome::Refused("enrollment_locked".into())
    );
    assert!(paused.code.is_none());

    // The Owner changes the reference: the pause ends.
    let changed =
        branch::change_connect_ref(&pool, &caller, key(27), "req", default_branch(org).await)
            .await
            .unwrap();
    let Outcome::Succeeded(result) = &changed.outcome else {
        panic!("{:?}", changed.outcome)
    };
    assert_ne!(result["connect_ref"], good.0.as_str());
    let fresh = issued_code(&pool, &caller, 28, till_id).await;
    assert_eq!(fresh.0.as_str(), result["connect_ref"]);
    enrolled(enroll_at(&pool, 42, &fresh, &terminal(27)).await);
}

async fn default_branch(org: OrganizationId) -> Uuid {
    sqlx::query_scalar("SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default")
        .bind(org.as_uuid())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_2b_changing_the_connect_reference_cancels_open_codes_owner_only() {
    let pool = pool().await;
    let (owner, manager, other) = (user(28).await, user(29).await, user(30).await);
    let (org, other_org) = (organization(&owner).await, organization(&other).await);
    testing::seed_member(&options().await, org, manager.user_id, "manager", "active").await;
    let till_id = till(org).await;
    let caller = bound(&pool, &owner, org).await;
    let open = issued_code(&pool, &caller, 29, till_id).await;
    let branch_id = default_branch(org).await;

    let as_manager = bound(&pool, &manager, org).await;
    assert!(matches!(
        branch::change_connect_ref(&pool, &as_manager, key(30), "req", branch_id).await,
        Err(CommandError::Refused("not_permitted"))
    ));
    let as_other = bound(&pool, &other, other_org).await;
    let elsewhere = branch::change_connect_ref(&pool, &as_other, key(31), "req", branch_id)
        .await
        .unwrap();
    assert_eq!(
        elsewhere.outcome,
        Outcome::Refused("branch_not_found".into())
    );

    let done = branch::change_connect_ref(&pool, &caller, key(32), "req", branch_id)
        .await
        .unwrap();
    assert!(matches!(done.outcome, Outcome::Succeeded(_)));
    let again = branch::change_connect_ref(&pool, &caller, key(32), "req", branch_id)
        .await
        .unwrap();
    assert!(again.replayed);
    // The old code is cancelled, even at its new reference.
    assert_eq!(
        refused(enroll_at(&pool, 43, &open, &terminal(28)).await),
        "code_invalid"
    );
    let now = connect_ref(org).await;
    assert_eq!(
        refused(enroll_at(&pool, 43, &(now.clone(), open.1.clone()), &terminal(28)).await),
        "code_invalid"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'change_connect_ref' AND outcome = 'succeeded' AND target_id = $2",
    )
    .bind(org.as_uuid())
    .bind(branch_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    let listed = branch::list_branches(&pool, &caller).await.unwrap();
    assert_eq!(listed[0].connect_ref, now.as_str());

    // A closed branch keeps its reference.
    let closed = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.branches (id, organization_id, code, name, status, is_default, \
         created_by_user_id, created_at, version) \
         VALUES ($1, $2, 'B09', 'Old', 'closed', false, $1, clock_timestamp(), 1)",
    )
    .bind(closed)
    .bind(org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let refused_closed = branch::change_connect_ref(&pool, &caller, key(33), "req", closed)
        .await
        .unwrap();
    assert_eq!(
        refused_closed.outcome,
        Outcome::Refused("branch_closed".into())
    );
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
    enrolled(enroll_at(&pool, 6, &first, &terminal(7)).await);
    assert_eq!(
        refused(enroll_at(&pool, 6, &second, &terminal(7)).await),
        "device_already_bound"
    );
    // A till may have many devices.
    enrolled(enroll_at(&pool, 6, &second, &terminal(8)).await);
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
    let (device_id, ..) = enrolled(enroll_at(&pool, 12, &code, &terminal(9)).await);

    let devices = device::list_devices(&pool, &caller).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        (devices[0].device_id, devices[0].till_id),
        (device_id, till_id)
    );
    assert_eq!(devices[0].status, "active");
    assert_eq!(devices[0].name.as_deref(), Some("Counter 1"));
    assert_eq!(devices[0].kind.as_deref(), Some("countertop"));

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
