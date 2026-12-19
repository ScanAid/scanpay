//! Step-up (TEAM-05; decided by Mwapsam 19 Dec 2026): a signed-in user signs
//! a one-time server challenge with their session's sign-in device key, and
//! the session is stepped up for 5 minutes. Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_step_up_test`.

use std::time::{SystemTime, UNIX_EPOCH};

use p256::{
    ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::step_up::{self, StepUpRefusal},
    domain::{auth::AuthKey, step_up::StepUpChallenge},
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

/// A seeded user whose sign-in key is `seed`'s, signed in.
async fn user(pool: &PgPool, n: u32, seed: u8) -> (SeededUser, SigningKey, SignedIn) {
    let seeded = testing::seed_user(&options().await, n).await;
    let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
    let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
    sqlx::query("UPDATE shared.user_credentials SET public_key = $2 WHERE user_id = $1")
        .bind(seeded.user_id)
        .bind(spki.as_bytes())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let signed_in = authenticate(pool, &seeded.token).await.unwrap().unwrap();
    (seeded, signing, signed_in)
}

fn sign(signing: &SigningKey, text: &str) -> Vec<u8> {
    let signature: Signature = signing.sign(&StepUpChallenge::signed_message(text));
    signature.to_der().as_bytes().to_vec()
}

async fn step_ups_of(session: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM shared.session_step_ups WHERE session_id = $1")
        .bind(session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn team_05_a_signed_challenge_steps_the_session_up_for_five_minutes_once() {
    let pool = pool().await;
    let (seeded, signing, caller) = user(&pool, 1, 1).await;
    let challenge = StepUpChallenge::issue(&key(), caller.session_id(), now());
    let signature = sign(&signing, challenge.as_str());

    let stepped = step_up::step_up(&pool, &caller, &key(), challenge.as_str(), &signature)
        .await
        .unwrap()
        .unwrap();
    assert!(
        (295..=300).contains(&stepped.expires_in),
        "{}",
        stepped.expires_in
    );
    let again = step_up::step_up(&pool, &caller, &key(), challenge.as_str(), &signature)
        .await
        .unwrap()
        .unwrap();
    assert!(
        again.expires_in <= stepped.expires_in,
        "a retry shows the same step-up"
    );
    assert_eq!(step_ups_of(seeded.session_id).await, 1, "used once");
}

#[tokio::test]
async fn a_challenge_for_another_session_or_signed_by_another_key_is_invalid() {
    let pool = pool().await;
    let (_, signing, caller) = user(&pool, 2, 2).await;
    let (other_seeded, other_signing, other) = user(&pool, 3, 3).await;

    let theirs = StepUpChallenge::issue(&key(), other.session_id(), now());
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            theirs.as_str(),
            &sign(&signing, theirs.as_str())
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::ChallengeInvalid),
        "a challenge issued to another session"
    );
    let mine = StepUpChallenge::issue(&key(), caller.session_id(), now());
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            mine.as_str(),
            &sign(&other_signing, mine.as_str())
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::ChallengeInvalid),
        "signed with another device's key"
    );
    let expired = StepUpChallenge::issue(&key(), caller.session_id(), now() - 600);
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            expired.as_str(),
            &sign(&signing, expired.as_str())
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::ChallengeExpired)
    );
    assert_eq!(step_ups_of(caller.session_id()).await, 0);
    assert_eq!(step_ups_of(other_seeded.session_id).await, 0);
    assert_eq!(StepUpRefusal::ChallengeInvalid.code(), "challenge_invalid");
    assert_eq!(StepUpRefusal::ChallengeExpired.code(), "challenge_expired");
}

#[tokio::test]
async fn a_revoked_sign_in_key_or_an_ended_session_cannot_step_up() {
    let pool = pool().await;
    let (seeded, signing, caller) = user(&pool, 4, 4).await;
    let challenge = StepUpChallenge::issue(&key(), caller.session_id(), now());
    let signature = sign(&signing, challenge.as_str());
    sqlx::query(
        "UPDATE shared.user_credentials SET revoked_at = clock_timestamp() WHERE user_id = $1",
    )
    .bind(seeded.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        step_up::step_up(&pool, &caller, &key(), challenge.as_str(), &signature)
            .await
            .unwrap(),
        Err(StepUpRefusal::Unauthenticated)
    );

    let (seeded, signing, caller) = user(&pool, 5, 5).await;
    let challenge = StepUpChallenge::issue(&key(), caller.session_id(), now());
    sqlx::query("UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1")
        .bind(seeded.session_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        step_up::step_up(
            &pool,
            &caller,
            &key(),
            challenge.as_str(),
            &sign(&signing, challenge.as_str())
        )
        .await
        .unwrap(),
        Err(StepUpRefusal::Unauthenticated)
    );
}
