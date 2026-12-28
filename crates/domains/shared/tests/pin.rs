//! PIN sign-in at a till (slice 1; ADR-018 decided by Mwapsam 26 Dec 2026;
//! one PIN per person, a signed challenge proving the till, 10 wrong PINs on
//! a till in 15 minutes pausing it for 15 minutes, and every member who can
//! operate tills on its list, decided 27 Dec 2026), against real PostgreSQL
//! with the real roles:
//!
//! - `set_pin`: a person sets their own PIN within 15 minutes of a full
//!   sign-in; never an easy one; setting it clears a lock;
//! - `sign_in_list`: who may sign in at this till;
//! - `start_pin_session`: a cashier session from the till's signed challenge
//!   and the member's PIN;
//! - `check_at_till` (slice 2): another member's PIN at a till where a
//!   cashier is signed in, for one command of theirs there;
//! - `unlock_pin` (slice 2 part 3): a Manager's or Owner's PIN at a connected
//!   till, with nobody signed in, unlocks another member's locked PIN.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_pin_test`. Each test
//! seeds its own users, organization, till and device.

use std::time::{SystemTime, UNIX_EPOCH};

use p256::{
    ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::{
        cashier,
        pin::{self, PinAttempt, PinCheck, PinSignIn, PinUnlock, UnlockAttempt},
    },
    domain::{
        auth::AuthKey,
        cashier::CashierChallenge,
        pin::{Pin, PinPepper},
    },
};
use scanpay_tx::{
    AccessToken, CommandError, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_pin_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn auth_key() -> AuthKey {
    AuthKey::new(&[7; 32]).unwrap()
}

fn pepper() -> PinPepper {
    PinPepper::new(&[8; 32]).unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn pin(s: &str) -> Pin {
    s.parse().unwrap()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn signed_in(pool: &PgPool, user: &SeededUser) -> SignedIn {
    authenticate(pool, &user.token).await.unwrap().unwrap()
}

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

/// Sets `user`'s PIN through the command, from their fresh seeded session.
async fn with_pin(pool: &PgPool, user: &SeededUser, n: u32, value: &str) {
    let completed = pin::set_pin(
        pool,
        &signed_in(pool, user).await,
        key(n),
        "req-pin",
        &pin(value),
        &pepper(),
        &auth_key(),
    )
    .await
    .unwrap();
    assert!(
        matches!(completed.outcome, Outcome::Succeeded(_)),
        "{completed:?}"
    );
}

/// A till: its signing key and its device id.
struct Till {
    signing: SigningKey,
    device_id: Uuid,
    till_id: Uuid,
}

async fn new_till(org: OrganizationId, seed: u8) -> Till {
    let options = options().await;
    let till_id = testing::seed_till(&options, org).await;
    let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
    let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
    let device_id = testing::seed_device(&options, org, till_id, spki.as_bytes()).await;
    Till {
        signing,
        device_id,
        till_id,
    }
}

fn signed_challenge(till: &Till) -> (String, Vec<u8>) {
    let challenge = CashierChallenge::issue(&auth_key(), till.device_id, now());
    let signature: Signature = till
        .signing
        .sign(&CashierChallenge::signed_message(challenge.as_str()));
    (
        challenge.as_str().to_owned(),
        signature.to_der().as_bytes().to_vec(),
    )
}

async fn start(
    pool: &PgPool,
    till: &Till,
    n: u32,
    user_id: Uuid,
    value: &str,
) -> Result<PinSignIn, CommandError> {
    let (challenge, signature) = signed_challenge(till);
    start_with(pool, till, n, user_id, value, &challenge, &signature).await
}

async fn start_with(
    pool: &PgPool,
    till: &Till,
    n: u32,
    user_id: Uuid,
    value: &str,
    challenge: &str,
    signature: &[u8],
) -> Result<PinSignIn, CommandError> {
    pin::start_pin_session(
        pool,
        &auth_key(),
        &pepper(),
        key(n),
        "req-pin",
        &PinAttempt {
            device_id: till.device_id,
            challenge,
            signature,
            user_id,
            pin: &pin(value),
        },
    )
    .await
}

fn refused(result: Result<PinSignIn, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        Ok(PinSignIn::Started(started)) => match started.completed.outcome {
            Outcome::Refused(_) => panic!("stored refusal {:?}", started.completed),
            Outcome::Succeeded(_) => panic!("started"),
        },
        other => panic!("{other:?}"),
    }
}

fn stored_refusal(result: Result<PinSignIn, CommandError>) -> String {
    match result {
        Ok(PinSignIn::Started(started)) => match started.completed.outcome {
            Outcome::Refused(code) => code,
            Outcome::Succeeded(_) => panic!("started"),
        },
        other => panic!("{other:?}"),
    }
}

// set_pin ------------------------------------------------------------------

#[tokio::test]
async fn a_person_sets_their_pin_after_a_full_sign_in_and_only_its_hash_is_kept() {
    let pool = pool().await;
    let person = user(1).await;
    with_pin(&pool, &person, 1, "2580").await;
    let (hash, failed): (String, i32) = sqlx::query_as(
        "SELECT pin_hash, failed_attempts FROM shared.member_pins WHERE user_id = $1",
    )
    .bind(person.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert!(pepper().verify(&pin("2580"), &hash));
    assert!(!hash.contains("2580"));
    assert_eq!(failed, 0);

    with_pin(&pool, &person, 2, "1357").await;
    let hash: String =
        sqlx::query_scalar("SELECT pin_hash FROM shared.member_pins WHERE user_id = $1")
            .bind(person.user_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert!(pepper().verify(&pin("1357"), &hash), "changed");

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE actor_ref = $1 AND action = 'set_pin' AND organization_id IS NULL",
    )
    .bind(person.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2);
}

#[tokio::test]
async fn an_easy_pin_is_refused_and_a_retry_replays_while_another_pin_conflicts() {
    let pool = pool().await;
    let person = user(3).await;
    let caller = signed_in(&pool, &person).await;
    let easy = pin::set_pin(
        &pool,
        &caller,
        key(3),
        "req",
        &pin("1234"),
        &pepper(),
        &auth_key(),
    )
    .await;
    assert!(matches!(easy, Err(CommandError::Refused("pin_too_easy"))));

    with_pin(&pool, &person, 4, "2580").await;
    let again = pin::set_pin(
        &pool,
        &caller,
        key(4),
        "req",
        &pin("2580"),
        &pepper(),
        &auth_key(),
    )
    .await
    .unwrap();
    assert!(again.replayed);
    let other = pin::set_pin(
        &pool,
        &caller,
        key(4),
        "req",
        &pin("1357"),
        &pepper(),
        &auth_key(),
    )
    .await;
    assert!(matches!(other, Err(CommandError::IdempotencyConflict)));
}

#[tokio::test]
async fn a_sign_in_older_than_fifteen_minutes_is_refused_fresh_sign_in_required() {
    let pool = pool().await;
    let person = user(5).await;
    sqlx::query(
        "UPDATE shared.user_sessions SET created_at = created_at - interval '16 minutes' \
         WHERE user_id = $1",
    )
    .bind(person.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let stale = pin::set_pin(
        &pool,
        &signed_in(&pool, &person).await,
        key(5),
        "req",
        &pin("2580"),
        &pepper(),
        &auth_key(),
    )
    .await
    .unwrap();
    assert_eq!(
        stale.outcome,
        Outcome::Refused("fresh_sign_in_required".into())
    );
}

// sign_in_list -------------------------------------------------------------

#[tokio::test]
async fn the_list_shows_everyone_who_can_operate_tills_home_branch_first() {
    let pool = pool().await;
    let owner = user(10).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let at_home = member(org, 11, "cashier").await;
    let roaming = member(org, 12, "manager").await;
    let viewer = member(org, 13, "viewer").await;
    let finance = member(org, 14, "finance").await;
    with_pin(&pool, &at_home, 11, "2580").await;
    let till = new_till(org, 10).await;
    sqlx::query(
        "INSERT INTO organization.member_home_branches \
         (membership_id, organization_id, branch_ref, set_by_user_id, set_at) \
         SELECT m.id, m.organization_id, t.branch_ref, $3, clock_timestamp() \
         FROM organization.memberships m, retail.tills t \
         WHERE m.user_id = $1 AND m.organization_id = $2 AND t.id = $4",
    )
    .bind(at_home.user_id)
    .bind(org.as_uuid())
    .bind(owner.user_id)
    .bind(till.till_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let (challenge, signature) = signed_challenge(&till);
    let list = pin::sign_in_list(&pool, &auth_key(), till.device_id, &challenge, &signature)
        .await
        .unwrap();
    let ids: Vec<Uuid> = list.iter().map(|m| m.user_id).collect();
    assert_eq!(ids[0], at_home.user_id, "home branch first");
    assert_eq!(
        list.len(),
        3,
        "owner, manager and cashier; never viewer or finance"
    );
    assert!(!ids.contains(&viewer.user_id) && !ids.contains(&finance.user_id));
    assert!(ids.contains(&owner.user_id) && ids.contains(&roaming.user_id));
    let first = &list[0];
    assert_eq!(
        (
            first.role_code.as_str(),
            first.pin_set,
            first.pin_locked,
            first.home_branch
        ),
        ("cashier", true, false, true)
    );
    assert_eq!(first.display_name.as_deref(), Some("Test User"));
    assert!(list[1..].iter().all(|m| !m.pin_set && !m.home_branch));
}

#[tokio::test]
async fn the_list_needs_this_tills_own_signed_challenge() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let till = new_till(org, 20).await;
    let other = new_till(org, 21).await;
    let (challenge, _) = signed_challenge(&till);
    let (_, other_signature) = signed_challenge(&other);
    let list = |device_id, challenge: String, signature: Vec<u8>| {
        let pool = pool.clone();
        async move { pin::sign_in_list(&pool, &auth_key(), device_id, &challenge, &signature).await }
    };
    assert!(matches!(
        list(till.device_id, challenge.clone(), other_signature).await,
        Err(CommandError::Refused("challenge_invalid"))
    ));
    let (_, signature) = signed_challenge(&till);
    assert!(matches!(
        list(Uuid::now_v7(), challenge.clone(), signature.clone()).await,
        Err(CommandError::Refused("device_not_bound"))
    ));
    sqlx::query(
        "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
         revoked_by_user_id = $2, version = version + 1 WHERE id = $1",
    )
    .bind(till.device_id)
    .bind(owner.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let (challenge, signature) = signed_challenge(&till);
    assert!(matches!(
        list(till.device_id, challenge, signature).await,
        Err(CommandError::Refused("device_revoked"))
    ));
}

// start_pin_session ----------------------------------------------------------

#[tokio::test]
async fn the_right_pin_starts_a_pin_cashier_session_that_serves_pos_requests() {
    let pool = pool().await;
    let owner = user(30).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier_user = member(org, 31, "cashier").await;
    with_pin(&pool, &cashier_user, 31, "2580").await;
    let till = new_till(org, 30).await;
    let (challenge, signature) = signed_challenge(&till);
    let Ok(PinSignIn::Started(started)) = start_with(
        &pool,
        &till,
        32,
        cashier_user.user_id,
        "2580",
        &challenge,
        &signature,
    )
    .await
    else {
        panic!("not started")
    };
    let Outcome::Succeeded(result) = &started.completed.outcome else {
        panic!("{:?}", started.completed)
    };
    assert_eq!(result["till_id"], till.till_id.to_string());
    let token: AccessToken = started.token.as_ref().unwrap().as_str().parse().unwrap();
    let cashier = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
    assert_eq!(cashier.user_id(), cashier_user.user_id);
    let (method, user_session): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT method, user_session_ref FROM shared.cashier_sessions WHERE id = $1",
    )
    .bind(cashier.cashier_session_id())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((method.as_str(), user_session), ("pin", None));

    // A retry replays the same token; the challenge can't start another.
    let Ok(PinSignIn::Started(again)) = start_with(
        &pool,
        &till,
        32,
        cashier_user.user_id,
        "2580",
        &challenge,
        &signature,
    )
    .await
    else {
        panic!("not replayed")
    };
    assert!(again.completed.replayed);
    assert_eq!(
        again.token.unwrap().as_str(),
        started.token.unwrap().as_str()
    );
    let used = start_with(
        &pool,
        &till,
        33,
        cashier_user.user_id,
        "2580",
        &challenge,
        &signature,
    )
    .await;
    assert_eq!(stored_refusal(used), "challenge_used");
}

#[tokio::test]
async fn wrong_pins_are_pin_invalid_and_the_fifth_locks_only_the_pin() {
    let pool = pool().await;
    let owner = user(40).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier_user = member(org, 41, "cashier").await;
    with_pin(&pool, &cashier_user, 41, "2580").await;
    let till = new_till(org, 40).await;
    for n in 0..4 {
        assert_eq!(
            refused(start(&pool, &till, 42 + n, cashier_user.user_id, "1357").await),
            "pin_invalid"
        );
    }
    assert_eq!(
        refused(start(&pool, &till, 46, cashier_user.user_id, "1357").await),
        "pin_locked"
    );
    assert_eq!(
        refused(start(&pool, &till, 47, cashier_user.user_id, "2580").await),
        "pin_locked",
        "even the right PIN, until it's set again"
    );
    // Setting it again, after a full sign-in, clears the lock.
    with_pin(&pool, &cashier_user, 48, "2580").await;
    assert!(matches!(
        start(&pool, &till, 49, cashier_user.user_id, "2580").await,
        Ok(PinSignIn::Started(_))
    ));
    // Full sign-in was never touched.
    assert!(
        authenticate(&pool, &cashier_user.token)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn no_pin_yet_is_pin_not_set() {
    let pool = pool().await;
    let owner = user(50).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let till = new_till(org, 50).await;
    assert_eq!(
        refused(start(&pool, &till, 51, owner.user_id, "2580").await),
        "pin_not_set"
    );
}

#[tokio::test]
async fn someone_who_may_not_sell_here_is_pin_invalid_and_their_pin_is_untouched() {
    let pool = pool().await;
    let owner = user(60).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let viewer = member(org, 61, "viewer").await;
    let elsewhere_owner = user(62).await;
    testing::seed_organization(&options().await, elsewhere_owner.user_id, "active").await;
    with_pin(&pool, &viewer, 61, "2580").await;
    with_pin(&pool, &elsewhere_owner, 62, "2580").await;
    let till = new_till(org, 60).await;
    assert_eq!(
        refused(start(&pool, &till, 63, viewer.user_id, "2580").await),
        "pin_invalid"
    );
    assert_eq!(
        refused(start(&pool, &till, 64, elsewhere_owner.user_id, "2580").await),
        "pin_invalid"
    );
    let failed: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(failed_attempts), 0) FROM shared.member_pins WHERE user_id IN ($1, $2)",
    )
    .bind(viewer.user_id)
    .bind(elsewhere_owner.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(failed, 0, "a till can't lock someone else's PIN");
    let on_till: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.pin_failures WHERE device_id = $1")
            .bind(till.device_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(on_till, 2, "but each try counts on the till");
}

#[tokio::test]
async fn ten_wrong_pins_on_a_till_pause_it() {
    let pool = pool().await;
    let owner = user(70).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let till = new_till(org, 70).await;
    let mut people = vec![];
    for n in 71..=73 {
        let person = member(org, n, "cashier").await;
        with_pin(&pool, &person, n, "2580").await;
        people.push(person);
    }
    for n in 0..10u32 {
        let who = &people[(n % 3) as usize];
        assert_eq!(
            refused(start(&pool, &till, 80 + n, who.user_id, "1357").await),
            "pin_invalid"
        );
    }
    let paused = start(&pool, &till, 90, people[0].user_id, "2580").await;
    let Ok(PinSignIn::Paused { retry_after }) = paused else {
        panic!("{paused:?}")
    };
    assert!((890..=900).contains(&retry_after), "{retry_after}");
}

#[tokio::test]
async fn a_membership_change_ends_a_pin_session() {
    let pool = pool().await;
    let owner = user(100).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier_user = member(org, 101, "cashier").await;
    with_pin(&pool, &cashier_user, 101, "2580").await;
    let till = new_till(org, 100).await;
    let Ok(PinSignIn::Started(started)) =
        start(&pool, &till, 102, cashier_user.user_id, "2580").await
    else {
        panic!("not started")
    };
    testing::set_member_status(&options().await, org, cashier_user.user_id, "suspended").await;
    cashier::end_sessions_without_till_access(
        &pool,
        org,
        Uuid::now_v7(),
        cashier_user.user_id,
        "req",
    )
    .await
    .unwrap();
    let token: AccessToken = started.token.unwrap().as_str().parse().unwrap();
    assert!(authenticate_cashier(&pool, &token).await.unwrap().is_none());
}

// check_at_till (slice 2) --------------------------------------------------

/// A till with `cashier_user` signed in at it, as the server sees it.
async fn signed_in_till(
    pool: &PgPool,
    org: OrganizationId,
    seed: u8,
    cashier_user: &SeededUser,
) -> scanpay_tx::Cashier {
    let till = new_till(org, seed).await;
    let seeded =
        testing::seed_cashier_session(&options().await, cashier_user, org, till.device_id).await;
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

async fn check(
    pool: &PgPool,
    cashier: &scanpay_tx::Cashier,
    user_id: Uuid,
    value: &str,
) -> Result<PinCheck, CommandError> {
    pin::check_at_till(pool, &pepper(), cashier, user_id, &pin(value)).await
}

fn check_refused(result: Result<PinCheck, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn slice_2_a_managers_pin_at_a_signed_in_till_checks_out_for_that_till() {
    let pool = pool().await;
    let owner = user(110).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let manager = member(org, 111, "manager").await;
    with_pin(&pool, &manager, 111, "2580").await;
    let cashier_user = member(org, 112, "cashier").await;
    let cashier = signed_in_till(&pool, org, 110, &cashier_user).await;

    let Ok(PinCheck::Checked(terminal)) = check(&pool, &cashier, manager.user_id, "2580").await
    else {
        panic!("not checked")
    };
    assert_eq!(terminal.user_id(), manager.user_id);
    assert_eq!(terminal.device_id(), cashier.device_id());
    assert_eq!(
        terminal
            .cashier()
            .map(scanpay_tx::Cashier::cashier_session_id),
        Some(cashier.cashier_session_id())
    );

    assert_eq!(
        check_refused(check(&pool, &cashier, manager.user_id, "1357").await),
        "pin_invalid"
    );
    let failures: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.pin_failures WHERE device_id = $1")
            .bind(cashier.device_id())
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(failures, 1, "a wrong PIN counts on the till");
}

#[tokio::test]
async fn slice_2_at_a_till_a_stranger_is_pin_invalid_and_no_pin_is_pin_not_set() {
    let pool = pool().await;
    let owner = user(120).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier_user = member(org, 121, "cashier").await;
    let cashier = signed_in_till(&pool, org, 120, &cashier_user).await;
    let stranger = user(122).await;
    with_pin(&pool, &stranger, 122, "2580").await;
    assert_eq!(
        check_refused(check(&pool, &cashier, stranger.user_id, "2580").await),
        "pin_invalid"
    );
    let manager = member(org, 123, "manager").await;
    assert_eq!(
        check_refused(check(&pool, &cashier, manager.user_id, "2580").await),
        "pin_not_set"
    );
}

// unlock_pin (slice 2 part 3; rules decided by Mwapsam 27 Dec 2026) -----------

/// Locks `who`'s PIN with five wrong tries on a till of its own, so the till
/// that unlocks it isn't paused.
async fn locked(pool: &PgPool, org: OrganizationId, who: &SeededUser, seed: u8, n: u32) {
    let till = new_till(org, seed).await;
    for i in 0..5 {
        let _ = start(pool, &till, n + i, who.user_id, "1357").await;
    }
    let locked: bool = sqlx::query_scalar(
        "SELECT locked_at IS NOT NULL FROM shared.member_pins WHERE user_id = $1",
    )
    .bind(who.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert!(locked);
}

async fn unlock(
    pool: &PgPool,
    till: &Till,
    n: u32,
    by: Uuid,
    value: &str,
    whose: Uuid,
) -> Result<PinUnlock, CommandError> {
    let (challenge, signature) = signed_challenge(till);
    pin::unlock_pin(
        pool,
        &auth_key(),
        &pepper(),
        key(n),
        "req-unlock",
        &UnlockAttempt {
            device_id: till.device_id,
            challenge: &challenge,
            signature: &signature,
            approver_user_id: by,
            pin: &pin(value),
            locked_user_id: whose,
        },
    )
    .await
}

fn unlock_outcome(result: Result<PinUnlock, CommandError>) -> Result<bool, String> {
    match result {
        Ok(PinUnlock::Done(completed)) => match completed.outcome {
            Outcome::Succeeded(_) => Ok(completed.replayed),
            Outcome::Refused(code) => Err(code),
        },
        Err(CommandError::Refused(code)) => Err(code.to_owned()),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn slice_2_a_manager_unlocks_a_cashiers_pin_at_a_till_with_nobody_signed_in() {
    let pool = pool().await;
    let owner = user(130).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let manager = member(org, 131, "manager").await;
    with_pin(&pool, &manager, 131, "2580").await;
    let cashier_user = member(org, 132, "cashier").await;
    with_pin(&pool, &cashier_user, 132, "1470").await;
    locked(&pool, org, &cashier_user, 131, 1300).await;

    // A connected till where nobody is signed in.
    let till = new_till(org, 130).await;
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1310,
                manager.user_id,
                "1357",
                cashier_user.user_id
            )
            .await
        ),
        Err("pin_invalid".to_owned()),
        "the manager's own PIN must check out"
    );
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1311,
                manager.user_id,
                "2580",
                cashier_user.user_id
            )
            .await
        ),
        Ok(false)
    );
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1311,
                manager.user_id,
                "2580",
                cashier_user.user_id
            )
            .await
        ),
        Ok(true),
        "a retry with the same key replays, even with a new challenge"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE action = 'unlock_pin' AND actor_ref = $1 AND target_id = $2 AND device_ref = $3",
    )
    .bind(manager.user_id)
    .bind(cashier_user.user_id)
    .bind(till.device_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    // The cashier signs in again with their own PIN.
    assert!(matches!(
        start(&pool, &till, 1312, cashier_user.user_id, "1470").await,
        Ok(PinSignIn::Started(_))
    ));
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1313,
                manager.user_id,
                "2580",
                cashier_user.user_id
            )
            .await
        ),
        Err("pin_not_locked".to_owned())
    );
}

#[tokio::test]
async fn slice_2_only_an_owner_unlocks_an_owner_and_nobody_their_own() {
    let pool = pool().await;
    let owner = user(140).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    with_pin(&pool, &owner, 140, "2580").await;
    let second_owner = member(org, 141, "owner").await;
    with_pin(&pool, &second_owner, 141, "3691").await;
    let manager = member(org, 142, "manager").await;
    with_pin(&pool, &manager, 142, "1470").await;
    let other_manager = member(org, 143, "manager").await;
    with_pin(&pool, &other_manager, 143, "3570").await;
    let cashier_user = member(org, 144, "cashier").await;
    with_pin(&pool, &cashier_user, 144, "2468").await;
    locked(&pool, org, &owner, 141, 1400).await;
    locked(&pool, org, &other_manager, 142, 1410).await;
    let till = new_till(org, 140).await;

    assert_eq!(
        unlock_outcome(unlock(&pool, &till, 1420, manager.user_id, "1470", owner.user_id).await),
        Err("not_permitted".to_owned()),
        "a Manager never unlocks an Owner"
    );
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1421,
                cashier_user.user_id,
                "2468",
                other_manager.user_id
            )
            .await
        ),
        Err("not_permitted".to_owned()),
        "a Cashier unlocks nobody"
    );
    assert_eq!(
        unlock_outcome(unlock(&pool, &till, 1422, manager.user_id, "1470", manager.user_id).await),
        Err("own_pin".to_owned())
    );
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1423,
                manager.user_id,
                "1470",
                other_manager.user_id
            )
            .await
        ),
        Ok(false),
        "a Manager unlocks another Manager"
    );
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1424,
                second_owner.user_id,
                "3691",
                owner.user_id
            )
            .await
        ),
        Ok(false),
        "another Owner unlocks an Owner"
    );
    let stranger = user(145).await;
    assert_eq!(
        unlock_outcome(
            unlock(
                &pool,
                &till,
                1425,
                manager.user_id,
                "1470",
                stranger.user_id
            )
            .await
        ),
        Err("member_not_found".to_owned())
    );
}

#[tokio::test]
async fn slice_2_a_sole_owners_locked_pin_is_set_again_on_their_own_phone() {
    let pool = pool().await;
    let owner = user(150).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    with_pin(&pool, &owner, 150, "2580").await;
    let manager = member(org, 151, "manager").await;
    with_pin(&pool, &manager, 151, "1470").await;
    locked(&pool, org, &owner, 150, 1500).await;
    let till = new_till(org, 151).await;
    assert_eq!(
        unlock_outcome(unlock(&pool, &till, 1510, manager.user_id, "1470", owner.user_id).await),
        Err("not_permitted".to_owned())
    );
    // Their own phone: a fresh sign-in, a new PIN, and the lock is gone.
    with_pin(&pool, &owner, 1511, "3691").await;
    assert!(matches!(
        start(&pool, &till, 1512, owner.user_id, "3691").await,
        Ok(PinSignIn::Started(_))
    ));
}
