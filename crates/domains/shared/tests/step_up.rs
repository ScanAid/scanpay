//! Step-up (TEAM-05 and CR-5; decided by Mwapsam 19 Dec 2026): a signed-in
//! user signs a one-time server challenge, bound to their session, its
//! organization, one command kind and that command's idempotency key, with
//! their session's sign-in device key. That records one step-up result for
//! the command to consume. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_step_up_test`.

use std::time::{SystemTime, UNIX_EPOCH};

use p256::{
    ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::step_up::{self, StepUpRefusal},
    domain::{
        auth::AuthKey,
        step_up::{StepUpAction, StepUpChallenge},
    },
};
use scanpay_tx::{
    SignedIn, authenticate,
    testing::{self, SeededUser},
};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_step_up_test"))
        .await
        .clone()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

fn key() -> AuthKey {
    AuthKey::new(&[7; 32]).unwrap()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

const ROLE: StepUpAction = StepUpAction::ChangeMemberRole;

/// A seeded user whose sign-in key is `seed`'s, signed in to an
/// organization they founded.
async fn user(pool: &PgPool, n: u32, seed: u8) -> (SeededUser, SigningKey, SignedIn) {
    let options = options().await;
    let seeded = testing::seed_user(&options, n).await;
    let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
    let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
    sqlx::query("UPDATE shared.user_credentials SET public_key = $2 WHERE user_id = $1")
        .bind(seeded.user_id)
        .bind(spki.as_bytes())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let organization = testing::seed_organization(&options, seeded.user_id, "active").await;
    let token = testing::seed_bound_session(&options, &seeded, organization).await;
    let signed_in = authenticate(pool, &token).await.unwrap().unwrap();
    (seeded, signing, signed_in)
}

fn sign(signing: &SigningKey, action: StepUpAction, request: Uuid, text: &str) -> Vec<u8> {
    let signature: Signature =
        signing.sign(&StepUpChallenge::signed_message(action, request, text));
    signature.to_der().as_bytes().to_vec()
}

/// The step-up results of `session`: (action, request key, organization).
async fn results_of(session: Uuid) -> Vec<(String, Uuid, Uuid)> {
    sqlx::query_as(
        "SELECT action, request_key, organization_id FROM shared.step_up_results \
         WHERE session_id = $1",
    )
    .bind(session)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn team_05_a_challenge_signed_for_one_command_records_one_step_up_result() {
    let pool = pool().await;
    let (_, signing, caller) = user(&pool, 1, 1).await;
    let request = Uuid::now_v7();
    let challenge = step_up::issue_challenge(&caller, &key(), ROLE, request).unwrap();
    let signature = sign(&signing, ROLE, request, challenge.as_str());

    let stepped = step_up::step_up(
        &pool,
        &caller,
        &key(),
        challenge.as_str(),
        ROLE,
        request,
        &signature,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        (115..=120).contains(&stepped.expires_in),
        "{}",
        stepped.expires_in
    );
    let again = step_up::step_up(
        &pool,
        &caller,
        &key(),
        challenge.as_str(),
        ROLE,
        request,
        &signature,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        again.step_up_id, stepped.step_up_id,
        "a retry shows the same result"
    );
    let organization = caller.organization().unwrap().organization_id().as_uuid();
    assert_eq!(
        results_of(caller.session_id()).await,
        vec![("change_member_role".to_owned(), request, organization)],
        "one result, bound to its command, request and organization"
    );
}

#[tokio::test]
async fn a_challenge_for_another_session_command_or_request_or_signed_by_another_key_is_invalid() {
    let pool = pool().await;
    let (_, signing, caller) = user(&pool, 2, 2).await;
    let (_, other_signing, other) = user(&pool, 3, 3).await;
    let request = Uuid::now_v7();
    let attempt = |challenge: String, action: StepUpAction, request: Uuid, signature: Vec<u8>| {
        let (pool, caller) = (pool.clone(), &caller);
        async move {
            step_up::step_up(
                &pool,
                caller,
                &key(),
                &challenge,
                action,
                request,
                &signature,
            )
            .await
            .unwrap()
        }
    };

    let theirs = step_up::issue_challenge(&other, &key(), ROLE, request).unwrap();
    let text = theirs.as_str().to_owned();
    assert_eq!(
        attempt(
            text.clone(),
            ROLE,
            request,
            sign(&signing, ROLE, request, &text)
        )
        .await,
        Err(StepUpRefusal::ChallengeInvalid),
        "a challenge issued to another session"
    );
    let mine = step_up::issue_challenge(&caller, &key(), ROLE, request).unwrap();
    let text = mine.as_str().to_owned();
    let invite = StepUpAction::InviteMember;
    assert_eq!(
        attempt(
            text.clone(),
            invite,
            request,
            sign(&signing, invite, request, &text)
        )
        .await,
        Err(StepUpRefusal::ChallengeInvalid),
        "presented for another command"
    );
    let elsewhere = Uuid::now_v7();
    assert_eq!(
        attempt(
            text.clone(),
            ROLE,
            elsewhere,
            sign(&signing, ROLE, elsewhere, &text)
        )
        .await,
        Err(StepUpRefusal::ChallengeInvalid),
        "presented for another request"
    );
    assert_eq!(
        attempt(
            text.clone(),
            ROLE,
            request,
            sign(&other_signing, ROLE, request, &text)
        )
        .await,
        Err(StepUpRefusal::ChallengeInvalid),
        "signed with another device's key"
    );
    let bound = step_up::request_for(&caller, ROLE, request).unwrap();
    let expired = StepUpChallenge::issue(&key(), &bound, now() - 600);
    let text = expired.as_str().to_owned();
    assert_eq!(
        attempt(
            text.clone(),
            ROLE,
            request,
            sign(&signing, ROLE, request, &text)
        )
        .await,
        Err(StepUpRefusal::ChallengeExpired)
    );
    assert!(results_of(caller.session_id()).await.is_empty());
    assert!(results_of(other.session_id()).await.is_empty());
    assert_eq!(StepUpRefusal::ChallengeInvalid.code(), "challenge_invalid");
    assert_eq!(StepUpRefusal::ChallengeExpired.code(), "challenge_expired");
}

#[tokio::test]
async fn a_revoked_sign_in_key_or_an_ended_session_cannot_step_up() {
    let pool = pool().await;
    let request = Uuid::now_v7();
    let (seeded, signing, caller) = user(&pool, 4, 4).await;
    let challenge = step_up::issue_challenge(&caller, &key(), ROLE, request).unwrap();
    let signature = sign(&signing, ROLE, request, challenge.as_str());
    sqlx::query(
        "UPDATE shared.user_credentials SET revoked_at = clock_timestamp() WHERE user_id = $1",
    )
    .bind(seeded.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            challenge.as_str(),
            ROLE,
            request,
            &signature
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::Unauthenticated)
    );

    let (_, signing, caller) = user(&pool, 5, 5).await;
    let challenge = step_up::issue_challenge(&caller, &key(), ROLE, request).unwrap();
    let signature = sign(&signing, ROLE, request, challenge.as_str());
    sqlx::query("UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1")
        .bind(caller.session_id())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            challenge.as_str(),
            ROLE,
            request,
            &signature
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::Unauthenticated)
    );
}

#[tokio::test]
async fn a_session_with_no_organization_cannot_step_up() {
    let pool = pool().await;
    let seeded = testing::seed_user(&options().await, 6).await;
    let caller = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    assert_eq!(
        step_up::issue_challenge(&caller, &key(), ROLE, Uuid::now_v7()).err(),
        Some(StepUpRefusal::OrganizationNotSelected)
    );
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            "anything",
            ROLE,
            Uuid::now_v7(),
            b"sig"
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::OrganizationNotSelected)
    );
    assert_eq!(
        StepUpRefusal::OrganizationNotSelected.code(),
        "organization_not_selected"
    );
}
