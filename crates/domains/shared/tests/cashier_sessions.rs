//! Cashier sessions (04 §8.0.2–8.0.4; POS-01; R-10; ADR-018 at its safe
//! default) against real PostgreSQL with the real roles:
//! `start_cashier_session` with a challenge the terminal signed,
//! `end_cashier_session`, and `revoke_device` ending a device's sessions.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_cashier_sessions_test`.
//! Each test seeds its own users, organization, till and device.

use std::time::{SystemTime, UNIX_EPOCH};

use p256::{
    ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::{cashier, device},
    domain::{auth::AuthKey, cashier::CashierChallenge},
};
use scanpay_tx::{
    CommandError, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_cashier_sessions_test"))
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

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn auth_key() -> AuthKey {
    AuthKey::new(&[7; 32]).unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A terminal: its signing key and its id, enrolled for a new till.
struct Terminal {
    signing: SigningKey,
    device_id: Uuid,
    till_id: Uuid,
}

async fn shop(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

async fn terminal(org: OrganizationId, seed: u8) -> Terminal {
    let options = options().await;
    let till_id = testing::seed_till(&options, org).await;
    let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
    let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
    let device_id = testing::seed_device(&options, org, till_id, spki.as_bytes()).await;
    Terminal {
        signing,
        device_id,
        till_id,
    }
}

/// A challenge for `terminal`, issued `age` seconds ago, and its signature.
fn signed_challenge(terminal: &Terminal, age: i64) -> (String, Vec<u8>) {
    let challenge = CashierChallenge::issue(&auth_key(), terminal.device_id, now() - age);
    let signature: Signature = terminal
        .signing
        .sign(&CashierChallenge::signed_message(challenge.as_str()));
    (
        challenge.as_str().to_owned(),
        signature.to_der().as_bytes().to_vec(),
    )
}

async fn start(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    device_id: Uuid,
    (challenge, signature): &(String, Vec<u8>),
) -> Result<cashier::Started, CommandError> {
    cashier::start_cashier_session(
        pool,
        caller,
        key(n),
        "req-cashier",
        device_id,
        challenge,
        signature,
        &auth_key(),
    )
    .await
}

fn refused(started: Result<cashier::Started, CommandError>) -> String {
    match started.map(|s| s.completed.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn session_id(started: &cashier::Started) -> Uuid {
    let Outcome::Succeeded(result) = &started.completed.outcome else {
        panic!("{:?}", started.completed.outcome)
    };
    result["cashier_session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn state_of(id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, ended_reason FROM shared.cashier_sessions WHERE id = $1")
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A till session opened by `opener` on the terminal's till, as retail
/// leaves one, written as superuser.
async fn open_till_session(org: OrganizationId, terminal: &Terminal, opener: Uuid) {
    sqlx::query(
        "INSERT INTO retail.till_sessions \
         (id, organization_id, till_id, device_ref, cashier_session_ref, opened_by_user_id, \
          currency, float_minor, state, opened_at, version) \
         VALUES ($1, $2, $3, $4, $1, $5, 'ZMW', 0, 'open', clock_timestamp(), 1)",
    )
    .bind(Uuid::now_v7())
    .bind(org.as_uuid())
    .bind(terminal.till_id)
    .bind(terminal.device_id)
    .bind(opener)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

#[tokio::test]
async fn pos01_a_cashier_starts_a_session_with_a_signed_challenge_and_gets_a_token() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = shop(&owner).await;
    let cashier_user = member(org, 2, "cashier").await;
    let term = terminal(org, 1).await;
    let caller = bound(&pool, &cashier_user, org).await;
    let challenge = signed_challenge(&term, 0);

    let started = start(&pool, &caller, 1, term.device_id, &challenge)
        .await
        .unwrap();
    let id = session_id(&started);
    let Outcome::Succeeded(result) = &started.completed.outcome else {
        unreachable!()
    };
    assert_eq!(result["device_id"], term.device_id.to_string());
    assert_eq!(result["till_id"], term.till_id.to_string());
    assert_eq!(result["takeover"], false);
    assert!(
        result.get("cashier_token").is_none(),
        "the stored result holds no token"
    );
    let token = started.token.expect("a token");

    let presented = token.as_str().parse().unwrap();
    let signed_in = authenticate_cashier(&pool, &presented)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            signed_in.cashier_session_id(),
            signed_in.device_id(),
            signed_in.user_id()
        ),
        (id, term.device_id, cashier_user.user_id)
    );

    let again = start(&pool, &caller, 1, term.device_id, &challenge)
        .await
        .unwrap();
    assert!(again.completed.replayed);
    assert_eq!(again.token, Some(token), "a retry shows the same token");
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'start_cashier_session' AND target_id = $2 AND outcome = 'succeeded'",
    )
    .bind(org.as_uuid())
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn a_challenge_is_used_once_unexpired_and_signed_by_that_device() {
    let pool = pool().await;
    let owner = user(3).await;
    let org = shop(&owner).await;
    let term = terminal(org, 3).await;
    let other = terminal(org, 4).await;
    let caller = bound(&pool, &owner, org).await;

    let challenge = signed_challenge(&term, 0);
    start(&pool, &caller, 2, term.device_id, &challenge)
        .await
        .unwrap();
    assert_eq!(
        refused(start(&pool, &caller, 3, term.device_id, &challenge).await),
        "challenge_used"
    );

    let (text, _) = signed_challenge(&term, 0);
    let (_, foreign_signature) = signed_challenge(&other, 0);
    assert_eq!(
        refused(
            start(
                &pool,
                &caller,
                4,
                term.device_id,
                &(text, foreign_signature)
            )
            .await
        ),
        "challenge_invalid"
    );
    let for_other = signed_challenge(&other, 0);
    assert_eq!(
        refused(start(&pool, &caller, 5, term.device_id, &for_other).await),
        "challenge_invalid",
        "sealed for another device"
    );
    assert_eq!(
        refused(
            start(
                &pool,
                &caller,
                6,
                term.device_id,
                &signed_challenge(&term, 121)
            )
            .await
        ),
        "challenge_expired"
    );
}

#[tokio::test]
async fn r08_a_device_must_be_enrolled_in_the_session_organization_and_active() {
    let pool = pool().await;
    let owner = user(5).await;
    let org = shop(&owner).await;
    let stranger = user(6).await;
    let elsewhere = shop(&stranger).await;
    let foreign = terminal(elsewhere, 5).await;
    let caller = bound(&pool, &owner, org).await;

    assert_eq!(
        refused(
            start(
                &pool,
                &caller,
                7,
                foreign.device_id,
                &signed_challenge(&foreign, 0)
            )
            .await
        ),
        "device_not_bound"
    );

    let term = terminal(org, 6).await;
    let owner_caller = bound(&pool, &owner, org).await;
    device::revoke_device(&pool, &owner_caller, key(8), "req-revoke", term.device_id)
        .await
        .unwrap();
    assert_eq!(
        refused(
            start(
                &pool,
                &caller,
                9,
                term.device_id,
                &signed_challenge(&term, 0)
            )
            .await
        ),
        "device_revoked"
    );
}

#[tokio::test]
async fn dec31_only_roles_that_operate_tills_start_cashier_sessions() {
    let pool = pool().await;
    let owner = user(7).await;
    let org = shop(&owner).await;
    let viewer = member(org, 8, "viewer").await;
    let finance = member(org, 9, "finance").await;
    let term = terminal(org, 7).await;

    for (n, who) in [(10, &viewer), (11, &finance)] {
        let caller = bound(&pool, who, org).await;
        assert_eq!(
            refused(
                start(
                    &pool,
                    &caller,
                    n,
                    term.device_id,
                    &signed_challenge(&term, 0)
                )
                .await
            ),
            "not_permitted"
        );
    }
    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'start_cashier_session' AND refusal_code = 'not_permitted'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(refusals, 2, "a sensitive command's refusals are audited");
}

#[tokio::test]
async fn signing_in_on_a_device_replaces_its_cashier_when_no_till_session_is_open() {
    let pool = pool().await;
    let owner = user(12).await;
    let org = shop(&owner).await;
    let first = member(org, 13, "cashier").await;
    let second = member(org, 14, "cashier").await;
    let term = terminal(org, 12).await;

    let a = start(
        &pool,
        &bound(&pool, &first, org).await,
        12,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    let b = start(
        &pool,
        &bound(&pool, &second, org).await,
        13,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    assert_eq!(
        state_of(session_id(&a)).await,
        ("ended".to_owned(), Some("replaced".to_owned()))
    );
    assert_eq!(state_of(session_id(&b)).await, ("active".to_owned(), None));
    let old: scanpay_tx::AccessToken = a.token.unwrap().as_str().parse().unwrap();
    assert!(authenticate_cashier(&pool, &old).await.unwrap().is_none());
}

#[tokio::test]
async fn shr_26_cashier_switch_refused_while_till_session_open() {
    let pool = pool().await;
    let owner = user(15).await;
    let org = shop(&owner).await;
    let opener = member(org, 16, "cashier").await;
    let next = member(org, 17, "cashier").await;
    let manager = member(org, 18, "manager").await;
    let term = terminal(org, 15).await;
    open_till_session(org, &term, opener.user_id).await;

    assert_eq!(
        refused(
            start(
                &pool,
                &bound(&pool, &next, org).await,
                14,
                term.device_id,
                &signed_challenge(&term, 0)
            )
            .await
        ),
        "till_session_open"
    );
    // The opener may come back.
    start(
        &pool,
        &bound(&pool, &opener, org).await,
        15,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    // An Owner or Manager may take over, to count and close (decided 18 Dec 2026).
    let takeover = start(
        &pool,
        &bound(&pool, &manager, org).await,
        16,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    let Outcome::Succeeded(result) = &takeover.completed.outcome else {
        panic!("{:?}", takeover.completed.outcome)
    };
    assert_eq!(result["takeover"], true);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'take_over_till_session' AND actor_ref = $2",
    )
    .bind(org.as_uuid())
    .bind(manager.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1, "a takeover is audited as one");
}

#[tokio::test]
async fn a_cashier_signs_out_and_revoking_a_device_ends_its_session() {
    let pool = pool().await;
    let owner = user(19).await;
    let org = shop(&owner).await;
    let term = terminal(org, 19).await;
    let caller = bound(&pool, &owner, org).await;

    let started = start(
        &pool,
        &caller,
        17,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    let token: scanpay_tx::AccessToken = started.token.clone().unwrap().as_str().parse().unwrap();
    let cashier = authenticate_cashier(&pool, &token).await.unwrap().unwrap();
    let ended = cashier::end_cashier_session(&pool, &cashier, key(18), "req-out")
        .await
        .unwrap();
    assert!(matches!(ended.outcome, Outcome::Succeeded(_)));
    assert_eq!(
        state_of(session_id(&started)).await,
        ("ended".to_owned(), Some("signed_out".to_owned()))
    );
    assert!(authenticate_cashier(&pool, &token).await.unwrap().is_none());

    let again = start(
        &pool,
        &caller,
        19,
        term.device_id,
        &signed_challenge(&term, 0),
    )
    .await
    .unwrap();
    device::revoke_device(&pool, &caller, key(20), "req-revoke", term.device_id)
        .await
        .unwrap();
    assert_eq!(
        state_of(session_id(&again)).await,
        ("revoked".to_owned(), Some("device_revoked".to_owned()))
    );
}

async fn seeded_session(user: &SeededUser, org: OrganizationId, term: &Terminal) -> Uuid {
    testing::seed_cashier_session(&options().await, user, org, term.device_id)
        .await
        .cashier_session_id
}

#[tokio::test]
async fn an_owner_or_manager_lists_the_active_cashier_sessions_of_their_organization() {
    let pool = pool().await;
    let owner = user(40).await;
    let org = shop(&owner).await;
    let manager = member(org, 41, "manager").await;
    let cashier = member(org, 42, "cashier").await;
    let first = terminal(org, 40).await;
    let second = terminal(org, 41).await;
    let live = seeded_session(&cashier, org, &first).await;
    let ended = seeded_session(&manager, org, &second).await;
    let replacing = seeded_session(&cashier, org, &second).await;
    assert_eq!(state_of(ended).await.0, "ended");

    let elsewhere_owner = user(43).await;
    let elsewhere = shop(&elsewhere_owner).await;
    let elsewhere_term = terminal(elsewhere, 42).await;
    let foreign = seeded_session(&elsewhere_owner, elsewhere, &elsewhere_term).await;

    for who in [&owner, &manager] {
        let caller = bound(&pool, who, org).await;
        let sessions = cashier::list_cashier_sessions(&pool, &caller)
            .await
            .unwrap();
        let mut ids: Vec<Uuid> = sessions.iter().map(|s| s.cashier_session_id).collect();
        ids.sort();
        let mut expected = vec![live, replacing];
        expected.sort();
        assert_eq!(ids, expected, "only the organization's active sessions");
        let row = sessions
            .iter()
            .find(|s| s.cashier_session_id == live)
            .unwrap();
        assert_eq!(
            (row.device_id, row.till_id, row.user_id, row.live),
            (first.device_id, first.till_id, cashier.user_id, true)
        );
        assert!(!ids.contains(&foreign));
    }
    let as_cashier = bound(&pool, &cashier, org).await;
    assert!(matches!(
        cashier::list_cashier_sessions(&pool, &as_cashier).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}

#[tokio::test]
async fn a_manager_revokes_a_cashier_session_once_and_its_token_stops_working() {
    let pool = pool().await;
    let owner = user(44).await;
    let org = shop(&owner).await;
    let manager = member(org, 45, "manager").await;
    let cashier = member(org, 46, "cashier").await;
    let term = terminal(org, 44).await;
    let seeded =
        testing::seed_cashier_session(&options().await, &cashier, org, term.device_id).await;
    let id = seeded.cashier_session_id;
    let caller = bound(&pool, &manager, org).await;

    let revoked = cashier::revoke_cashier_session(&pool, &caller, key(40), "req-revoke", id)
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &revoked.outcome else {
        panic!("{:?}", revoked.outcome)
    };
    assert_eq!(result["state"], "revoked");
    assert_eq!(result["cashier_session_id"], id.to_string());
    assert!(!revoked.replayed);
    assert_eq!(
        state_of(id).await,
        ("revoked".to_owned(), Some("revoked".to_owned()))
    );
    assert!(
        authenticate_cashier(&pool, &seeded.token)
            .await
            .unwrap()
            .is_none()
    );

    let again = cashier::revoke_cashier_session(&pool, &caller, key(40), "req-revoke", id)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.outcome, revoked.outcome);
    assert!(matches!(
        cashier::revoke_cashier_session(&pool, &caller, key(40), "req-revoke", Uuid::now_v7())
            .await,
        Err(CommandError::IdempotencyConflict)
    ));
    let twice = cashier::revoke_cashier_session(&pool, &caller, key(41), "req-revoke", id)
        .await
        .unwrap();
    assert_eq!(
        twice.outcome,
        Outcome::Refused("cashier_session_ended".into())
    );

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'revoke_cashier_session' AND target_id = $2 AND outcome = 'succeeded'",
    )
    .bind(org.as_uuid())
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn r08_dec31_only_an_owner_or_manager_revokes_and_only_in_their_organization() {
    let pool = pool().await;
    let owner = user(47).await;
    let org = shop(&owner).await;
    let cashier = member(org, 48, "cashier").await;
    let term = terminal(org, 47).await;
    let id = seeded_session(&cashier, org, &term).await;

    let as_cashier = bound(&pool, &cashier, org).await;
    assert_eq!(
        refused_completed(
            cashier::revoke_cashier_session(&pool, &as_cashier, key(42), "req-revoke", id).await
        ),
        "not_permitted"
    );

    let other_owner = user(49).await;
    let other = shop(&other_owner).await;
    let as_other = bound(&pool, &other_owner, other).await;
    assert_eq!(
        refused_completed(
            cashier::revoke_cashier_session(&pool, &as_other, key(43), "req-revoke", id).await
        ),
        "cashier_session_not_found"
    );
    assert_eq!(state_of(id).await.0, "active");
    assert_eq!(
        testing::refusal_audits(&options().await, org, id).await,
        vec![(
            "revoke_cashier_session".to_owned(),
            "not_permitted".to_owned()
        )],
        "the authorization refusal names the session (R-05)"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, other, id).await,
        vec![(
            "revoke_cashier_session".to_owned(),
            "cashier_session_not_found".to_owned()
        )]
    );

    let refusals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'revoke_cashier_session' AND refusal_code = 'not_permitted'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refusals, 1,
        "revoking is sensitive, so refusals are audited"
    );
}

fn refused_completed(result: Result<scanpay_tx::Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// An organization membership event as the dispatcher hands it over.
fn membership_event(org: OrganizationId, kind: &str, user: Uuid) -> scanpay_tx::OutboxEvent {
    scanpay_tx::OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: kind.to_owned(),
        event_version: 1,
        producer: "organization".to_owned(),
        organization_id: Some(org),
        aggregate_type: "org_access".to_owned(),
        aggregate_id: org.as_uuid(),
        aggregate_version: 2,
        correlation_id: "req-membership".to_owned(),
        payload: serde_json::json!({ "membership_id": Uuid::now_v7(), "user_id": user }),
        attempts: 0,
    }
}

#[tokio::test]
async fn a_membership_change_that_takes_tills_away_ends_the_members_cashier_sessions() {
    let pool = pool().await;
    let options = options().await;
    let owner = user(50).await;
    let org = shop(&owner).await;
    let cashier = member(org, 51, "cashier").await;
    let manager = member(org, 52, "manager").await;
    let first = terminal(org, 50).await;
    let second = terminal(org, 51).await;
    let cashiers = seeded_session(&cashier, org, &first).await;
    let managers = seeded_session(&manager, org, &second).await;

    testing::set_member_status(&options, org, cashier.user_id, "suspended").await;
    let suspended = membership_event(org, "membership.status_changed", cashier.user_id);
    scanpay_shared::consumers::membership_changed(&pool, &suspended)
        .await
        .unwrap();
    assert_eq!(
        state_of(cashiers).await,
        ("revoked".to_owned(), Some("membership_changed".to_owned()))
    );
    scanpay_shared::consumers::membership_changed(&pool, &suspended)
        .await
        .expect("a redelivery replays");

    // A member who still operates tills keeps their session.
    let still = membership_event(org, "membership.role_changed", manager.user_id);
    scanpay_shared::consumers::membership_changed(&pool, &still)
        .await
        .unwrap();
    assert_eq!(state_of(managers).await.0, "active");

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'end_member_cashier_sessions' AND actor_kind = 'system'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2, "one per event, not per delivery");
}
