//! Sign-in flows (05 §4 authentication protocol; 02 §2) against real
//! PostgreSQL with the real roles: request a code, verify it and enroll the
//! device key, refresh with rotation and reuse detection. Sign-up is
//! closed (slice 1a): only a known number, or one holding an invitation, a
//! staff invitation or a founding claim, gets a code delivered or becomes a
//! user.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_sign_in_test`.

use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::EncodePublicKey,
};
use scanpay_shared::{
    db::auth::{self, Enrollment, OtpRequest, SignInRefusal},
    domain::auth::{AuthKey, DeviceKey, OtpCode, enrollment_message},
};
use scanpay_tx::{AccessToken, authenticate, testing};
use scanpay_types::PhoneE164;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_sign_in_test"))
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
    AuthKey::new(&[3; 32]).unwrap()
}

fn phone(n: u32) -> PhoneE164 {
    PhoneE164::parse(&format!("+2609700{n:05}")).unwrap()
}

fn code(s: &str) -> OtpCode {
    s.parse().unwrap()
}

/// A device: its key pair, and its proof for one challenge.
struct Device(SigningKey);

impl Device {
    fn new(seed: u8) -> Self {
        Self(SigningKey::from_slice(&[seed; 32]).unwrap())
    }

    fn key(&self) -> DeviceKey {
        let der = self.0.verifying_key().to_public_key_der().unwrap();
        DeviceKey::from_spki_der(der.as_bytes()).unwrap()
    }

    fn proof(&self, challenge: Uuid) -> Vec<u8> {
        let signature: Signature = self.0.sign(&enrollment_message(challenge));
        signature.to_der().to_bytes().to_vec()
    }
}

/// A challenge, and whether its code is to be delivered.
async fn requested(pool: &PgPool, phone: &PhoneE164, code: &OtpCode) -> (Uuid, bool) {
    match auth::request_otp(pool, &key(), phone, code).await.unwrap() {
        OtpRequest::Issued {
            challenge_id,
            deliver,
        } => (challenge_id, deliver),
        other => panic!("expected a challenge, got {other:?}"),
    }
}

async fn issued(pool: &PgPool, phone: &PhoneE164, code: &OtpCode) -> Uuid {
    requested(pool, phone, code).await.0
}

/// Lets a number nobody has registered sign in: a pending invitation to it.
async fn invite(phone: &PhoneE164) {
    testing::seed_invitation(&options().await, phone.as_str()).await;
}

async fn users_with(phone: &PhoneE164) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM shared.user_identifiers WHERE value_e164 = $1")
        .bind(phone.as_str())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

async fn enroll(
    pool: &PgPool,
    challenge: Uuid,
    phone: &PhoneE164,
    code: &OtpCode,
    device: &Device,
) -> Result<auth::Session, SignInRefusal> {
    enroll_named(pool, challenge, phone, code, device, Some("Mwila Banda")).await
}

async fn enroll_named(
    pool: &PgPool,
    challenge: Uuid,
    phone: &PhoneE164,
    code: &OtpCode,
    device: &Device,
    name: Option<&str>,
) -> Result<auth::Session, SignInRefusal> {
    let device_key = device.key();
    let proof = device.proof(challenge);
    auth::verify_otp_and_enroll(
        pool,
        &key(),
        &Enrollment {
            challenge_id: challenge,
            phone,
            code,
            device_key: &device_key,
            proof: &proof,
            display_name: name.map(str::to_owned),
        },
    )
    .await
    .unwrap()
}

async fn signs_in(pool: &PgPool, access_token: &str) -> Option<Uuid> {
    let token: AccessToken = access_token.parse().unwrap();
    authenticate(pool, &token)
        .await
        .unwrap()
        .map(|s| s.user_id())
}

#[tokio::test]
async fn only_a_known_or_invited_number_has_its_code_delivered() {
    let pool = pool().await;
    testing::seed_user(&options().await, 20).await;
    invite(&phone(21)).await;
    assert!(
        requested(&pool, &phone(20), &code("202020")).await.1,
        "a user"
    );
    assert!(
        requested(&pool, &phone(21), &code("212121")).await.1,
        "invited"
    );
    let (_, deliver) = requested(&pool, &phone(22), &code("222222")).await;
    assert!(
        !deliver,
        "a number nobody knows gets a challenge and no code"
    );
}

#[tokio::test]
async fn an_unknown_number_cooling_down_is_refused_like_any_other() {
    let pool = pool().await;
    requested(&pool, &phone(23), &code("232323")).await;
    let again = auth::request_otp(&pool, &key(), &phone(23), &code("232324"))
        .await
        .unwrap();
    assert_eq!(again, OtpRequest::Cooldown);
}

#[tokio::test]
async fn an_unknown_number_with_the_right_code_is_otp_invalid_and_no_user_is_made() {
    let pool = pool().await;
    let phone = phone(24);
    let challenge = issued(&pool, &phone, &code("242424")).await;
    assert_eq!(
        enroll(&pool, challenge, &phone, &code("242424"), &Device::new(24))
            .await
            .err(),
        Some(SignInRefusal::OtpInvalid)
    );
    assert_eq!(users_with(&phone).await, 0);
}

#[tokio::test]
async fn a_new_user_without_a_name_is_display_name_required_and_keeps_the_code() {
    let pool = pool().await;
    let phone = phone(25);
    invite(&phone).await;
    let device = Device::new(25);
    let challenge = issued(&pool, &phone, &code("252525")).await;
    assert_eq!(
        enroll_named(&pool, challenge, &phone, &code("252525"), &device, None)
            .await
            .err(),
        Some(SignInRefusal::DisplayNameRequired)
    );
    assert_eq!(users_with(&phone).await, 0);
    let session = enroll_named(
        &pool,
        challenge,
        &phone,
        &code("252525"),
        &device,
        Some("Kunda"),
    )
    .await
    .expect("the same code still works with a name");
    assert!(session.new_user);
}

#[tokio::test]
async fn a_known_user_signs_in_without_a_name() {
    let seeded = testing::seed_user(&options().await, 26).await;
    let pool = pool().await;
    let challenge = issued(&pool, &phone(26), &code("262626")).await;
    let session = enroll_named(
        &pool,
        challenge,
        &phone(26),
        &code("262626"),
        &Device::new(26),
        None,
    )
    .await
    .unwrap();
    assert_eq!(session.user_id, seeded.user_id);
}

#[tokio::test]
async fn a_second_code_within_a_minute_is_refused_cooldown() {
    let pool = pool().await;
    issued(&pool, &phone(1), &code("111111")).await;
    let again = auth::request_otp(&pool, &key(), &phone(1), &code("222222"))
        .await
        .unwrap();
    assert_eq!(again, OtpRequest::Cooldown);
}

#[tokio::test]
async fn an_invited_phone_enrolls_a_new_user_with_a_working_session() {
    let pool = pool().await;
    let phone = phone(2);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("123456")).await;
    let session = enroll(&pool, challenge, &phone, &code("123456"), &Device::new(2))
        .await
        .unwrap();
    assert!(session.new_user);
    assert_eq!(
        signs_in(&pool, &session.access_token).await,
        Some(session.user_id)
    );

    let (status, name, verified, credentials): (String, Option<String>, bool, i64) =
        sqlx::query_as(
            "SELECT u.status, u.display_name, i.verified_at IS NOT NULL, \
                    (SELECT count(*) FROM shared.user_credentials c WHERE c.user_id = u.id) \
             FROM shared.users u JOIN shared.user_identifiers i ON i.user_id = u.id \
             WHERE u.id = $1 AND i.value_e164 = $2",
        )
        .bind(session.user_id)
        .bind(phone.as_str())
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        (status.as_str(), name.as_deref(), verified, credentials),
        ("active", Some("Mwila Banda"), true, 1)
    );
}

#[tokio::test]
async fn a_known_phone_on_a_new_device_signs_in_the_same_user() {
    let seeded = testing::seed_user(&options().await, 3).await;
    let pool = pool().await;
    let challenge = issued(&pool, &phone(3), &code("333333")).await;
    let session = enroll(
        &pool,
        challenge,
        &phone(3),
        &code("333333"),
        &Device::new(3),
    )
    .await
    .unwrap();
    assert!(!session.new_user);
    assert_eq!(session.user_id, seeded.user_id);
    let credentials: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.user_credentials WHERE user_id = $1")
            .bind(seeded.user_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(credentials, 2, "the new device's key is added");
}

#[tokio::test]
async fn wrong_codes_count_and_lock_the_challenge_after_five() {
    let pool = pool().await;
    let phone = phone(4);
    let device = Device::new(4);
    let challenge = issued(&pool, &phone, &code("444444")).await;
    for _ in 0..4 {
        assert_eq!(
            enroll(&pool, challenge, &phone, &code("000000"), &device)
                .await
                .err(),
            Some(SignInRefusal::OtpInvalid)
        );
    }
    assert_eq!(
        enroll(&pool, challenge, &phone, &code("000000"), &device)
            .await
            .err(),
        Some(SignInRefusal::OtpLocked)
    );
    assert_eq!(
        enroll(&pool, challenge, &phone, &code("444444"), &device)
            .await
            .err(),
        Some(SignInRefusal::OtpLocked),
        "failed attempts were committed"
    );
}

#[tokio::test]
async fn a_code_works_once_and_only_for_its_phone() {
    let pool = pool().await;
    let device = Device::new(5);
    invite(&phone(5)).await;
    invite(&phone(6)).await;
    let challenge = issued(&pool, &phone(5), &code("555555")).await;
    assert_eq!(
        enroll(&pool, challenge, &phone(6), &code("555555"), &device)
            .await
            .err(),
        Some(SignInRefusal::OtpInvalid),
        "another phone"
    );
    enroll(&pool, challenge, &phone(5), &code("555555"), &device)
        .await
        .unwrap();
    assert_eq!(
        enroll(&pool, challenge, &phone(5), &code("555555"), &device)
            .await
            .err(),
        Some(SignInRefusal::OtpInvalid),
        "used"
    );
}

#[tokio::test]
async fn a_bad_device_proof_is_refused_before_the_code_is_used() {
    let pool = pool().await;
    let phone = phone(7);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("777777")).await;
    let device_key = Device::new(7).key();
    let wrong_proof = Device::new(8).proof(challenge);
    let refused = auth::verify_otp_and_enroll(
        &pool,
        &key(),
        &Enrollment {
            challenge_id: challenge,
            phone: &phone,
            code: &code("777777"),
            device_key: &device_key,
            proof: &wrong_proof,
            display_name: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(refused.err(), Some(SignInRefusal::DeviceKeyInvalid));
    enroll(&pool, challenge, &phone, &code("777777"), &Device::new(7))
        .await
        .expect("the code is still unused");
}

#[tokio::test]
async fn a_held_user_cannot_sign_in() {
    let seeded = testing::seed_user(&options().await, 9).await;
    sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
        .bind(seeded.user_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let pool = pool().await;
    let challenge = issued(&pool, &phone(9), &code("999999")).await;
    assert_eq!(
        enroll(
            &pool,
            challenge,
            &phone(9),
            &code("999999"),
            &Device::new(9)
        )
        .await
        .err(),
        Some(SignInRefusal::AccountUnavailable)
    );
}

#[tokio::test]
async fn refresh_rotates_and_the_old_tokens_stop_working() {
    let pool = pool().await;
    let phone = phone(10);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("101010")).await;
    let first = enroll(&pool, challenge, &phone, &code("101010"), &Device::new(10))
        .await
        .unwrap();
    let second = auth::refresh_session(&pool, &first.refresh_token)
        .await
        .unwrap()
        .expect("a live refresh token rotates");
    assert_eq!(second.user_id, first.user_id);
    assert_ne!(second.refresh_token, first.refresh_token);
    assert_eq!(
        signs_in(&pool, &second.access_token).await,
        Some(first.user_id)
    );
    assert_eq!(
        signs_in(&pool, &first.access_token).await,
        None,
        "the rotated session's access token"
    );
}

#[tokio::test]
async fn reusing_a_spent_refresh_token_revokes_the_whole_family() {
    let pool = pool().await;
    let phone = phone(11);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("111111")).await;
    let first = enroll(&pool, challenge, &phone, &code("111111"), &Device::new(11))
        .await
        .unwrap();
    let second = auth::refresh_session(&pool, &first.refresh_token)
        .await
        .unwrap()
        .unwrap();
    assert!(
        auth::refresh_session(&pool, &first.refresh_token)
            .await
            .unwrap()
            .is_none(),
        "replay"
    );
    assert_eq!(
        signs_in(&pool, &second.access_token).await,
        None,
        "family revoked"
    );
    assert!(
        auth::refresh_session(&pool, &second.refresh_token)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn concurrent_refreshes_with_one_token_rotate_once() {
    let pool = pool().await;
    let phone = phone(12);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("121212")).await;
    let first = enroll(&pool, challenge, &phone, &code("121212"), &Device::new(12))
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        auth::refresh_session(&pool, &first.refresh_token),
        auth::refresh_session(&pool, &first.refresh_token)
    );
    let rotated = [a.unwrap(), b.unwrap()].into_iter().flatten().count();
    assert_eq!(rotated, 1, "one rotation; the other is reuse");
}

#[tokio::test]
async fn an_expired_or_unknown_refresh_token_is_refused() {
    let pool = pool().await;
    assert!(
        auth::refresh_session(&pool, "unknown-refresh-token-unknown-refresh-00")
            .await
            .unwrap()
            .is_none()
    );
    let phone = phone(13);
    invite(&phone).await;
    let challenge = issued(&pool, &phone, &code("131313")).await;
    let session = enroll(&pool, challenge, &phone, &code("131313"), &Device::new(13))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE shared.user_sessions SET access_expires_at = clock_timestamp(), \
         expires_at = clock_timestamp() WHERE id = $1",
    )
    .bind(session.session_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        auth::refresh_session(&pool, &session.refresh_token)
            .await
            .unwrap()
            .is_none()
    );
}

/// Slice S: once ScanPay staff move a sole Owner to a new number, the old one
/// signs nobody in, and the new one signs in to the same account.
#[tokio::test]
async fn slice_s_the_old_number_cant_sign_in_after_a_move() {
    use scanpay_shared::{
        db,
        domain::{owner_action::OwnerActionRequest, registration::EndReason},
    };
    use scanpay_tx::{Outcome, testing};

    let options = options().await;
    let pool = pool().await;
    let (old, new) = (testing::seeded_phone(9_001), testing::seeded_phone(9_002));
    let (old, new) = (old.parse().unwrap(), new.parse().unwrap());
    let owner = testing::seed_user(&options, 9_001).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let mut staff = Vec::new();
    for n in [9_003, 9_004] {
        let seeded = testing::seed_user(&options, n).await;
        testing::seed_staff_grant(&options, seeded.user_id, "manage_owners").await;
        staff.push(authenticate(&pool, &seeded.token).await.unwrap().unwrap());
    }
    let reason = EndReason::parse("lost phone").unwrap();
    let request = OwnerActionRequest::new(
        owner.user_id,
        "move_number",
        Some(PhoneE164::clone(&new)),
        "document_in_person",
        &reason,
    )
    .unwrap();
    let idempotency = || uuid::Uuid::now_v7().to_string().parse().unwrap();
    let asked = db::request_owner_action(
        &pool,
        &staff[0],
        idempotency(),
        "req",
        org.as_uuid(),
        &request,
    );
    let Outcome::Succeeded(asked) = asked.await.unwrap().outcome else {
        panic!("refused")
    };
    let action = asked["owner_action_id"].as_str().unwrap().parse().unwrap();
    // A code sent to the old number before the move is no use after it.
    let before = issued(&pool, &old, &code("901901")).await;
    let moved = db::approve_owner_action(&pool, &staff[1], idempotency(), "req", action);
    assert!(matches!(
        moved.await.unwrap().outcome,
        Outcome::Succeeded(_)
    ));
    let refused = enroll(&pool, before, &old, &code("901901"), &Device::new(91)).await;
    assert_eq!(refused.err(), Some(SignInRefusal::OtpInvalid));

    let sent = issued(&pool, &new, &code("902902")).await;
    let session = enroll(&pool, sent, &new, &code("902902"), &Device::new(92))
        .await
        .unwrap();
    assert_eq!(session.user_id, owner.user_id);
    assert!(!session.new_user);
}
