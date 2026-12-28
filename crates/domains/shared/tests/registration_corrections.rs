//! Correcting a registration before its owner accepts it (slice R2; decided
//! by Mwapsam 27 Dec 2026), against real PostgreSQL with the real roles:
//! staff holding `register_business` cancel a founding claim with a reason,
//! issue a new one (also after one expired), and correct the business's
//! names, product and TPIN, which reissues a pending claim. Once a claim is
//! accepted the registration is final (`already_founded`). A cancelled or
//! replaced claim gets the same `claim_not_found` as an unknown one.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_registration_fix_test`.

use scanpay_shared::{
    db,
    domain::{
        NewOrganization,
        registration::{Correction, EndReason, Registration, Tpin},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn, authenticate, testing};
use scanpay_types::{IdempotencyKey, PhoneE164, Product};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_registration_fix_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

async fn signed_in(n: u32) -> SignedIn {
    let seeded = testing::seed_user(&options().await, n).await;
    authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

async fn staff(n: u32) -> SignedIn {
    let seeded = testing::seed_user(&options().await, n).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, "register_business").await;
    authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

fn phone(n: u32) -> PhoneE164 {
    PhoneE164::parse(&testing::seeded_phone(n)).unwrap()
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(value),
            ..
        }) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result {
        Err(CommandError::Refused(code)) => code.to_owned(),
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn uuid(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

/// `registrar` registers a business for user `owner`'s phone: (org, claim).
async fn register(registrar: &SignedIn, n: u32, owner: u32) -> (Uuid, Uuid) {
    let result = succeeded(
        db::create_organization(
            &pool().await,
            registrar,
            key(n),
            "req-register",
            &Registration::new(
                NewOrganization::parse("Kabwe Traders", None).unwrap(),
                phone(owner),
                Tpin::parse("1002003004").unwrap(),
            ),
        )
        .await,
    );
    (
        uuid(&result, "organization_id"),
        uuid(&result, "founding_claim_id"),
    )
}

fn reason(text: &str) -> EndReason {
    EndReason::parse(text).unwrap()
}

fn correction(legal_name: &str, product: Product, tpin: &str) -> Correction {
    Correction::new(
        NewOrganization::parse(legal_name, Some("Corner"))
            .unwrap()
            .with_product(product),
        Tpin::parse(tpin).unwrap(),
    )
}

async fn claim_row(claim: Uuid) -> (String, Option<String>, Option<Uuid>) {
    sqlx::query_as(
        "SELECT status, end_reason, ended_by_user_id FROM shared.founding_claims WHERE id = $1",
    )
    .bind(claim)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn usr_01_staff_cancel_a_pending_claim_with_a_reason_and_the_owner_cannot_accept_it() {
    let registrar = staff(1).await;
    let (_, claim) = register(&registrar, 1, 2).await;
    let cancelled = succeeded(
        db::cancel_founding_claim(
            &pool().await,
            &registrar,
            key(2),
            "req",
            claim,
            &reason("wrong number"),
        )
        .await,
    );
    assert_eq!(cancelled["status"], "cancelled");
    let (status, why, by) = claim_row(claim).await;
    assert_eq!(
        (status.as_str(), why.as_deref(), by),
        ("cancelled", Some("wrong number"), Some(registrar.user_id()))
    );

    let owner = signed_in(2).await;
    assert!(
        db::my_founding_claims(&pool().await, &owner)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        refused(db::accept_founding_claim(&pool().await, &owner, key(3), "req", claim).await),
        "claim_not_found"
    );
    // A retry replays; cancelling again with another key is refused.
    let again = db::cancel_founding_claim(
        &pool().await,
        &registrar,
        key(2),
        "req",
        claim,
        &reason("wrong number"),
    )
    .await
    .unwrap();
    assert!(again.replayed);
    assert_eq!(
        refused(
            db::cancel_founding_claim(
                &pool().await,
                &registrar,
                key(4),
                "req",
                claim,
                &reason("again"),
            )
            .await
        ),
        "claim_not_pending"
    );
}

#[tokio::test]
async fn usr_01_staff_issue_a_new_claim_after_a_cancellation_or_an_expiry() {
    let registrar = staff(10).await;
    let (org, first) = register(&registrar, 10, 11).await;
    assert_eq!(
        refused(
            db::issue_founding_claim(&pool().await, &registrar, key(11), "req", org, &phone(12))
                .await
        ),
        "claim_pending",
        "one open claim per organization"
    );
    succeeded(
        db::cancel_founding_claim(
            &pool().await,
            &registrar,
            key(12),
            "req",
            first,
            &reason("wrong number"),
        )
        .await,
    );
    let issued = succeeded(
        db::issue_founding_claim(&pool().await, &registrar, key(13), "req", org, &phone(12)).await,
    );
    let second = uuid(&issued, "founding_claim_id");
    assert!(issued["claim_expires_at"].is_string());
    let owner = signed_in(12).await;
    let listed = db::my_founding_claims(&pool().await, &owner).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].founding_claim_id, listed[0].legal_name.as_str()),
        (second, "Kabwe Traders")
    );

    // An expired claim no longer blocks a new one, and ends `expired`.
    succeeded(
        db::cancel_founding_claim(
            &pool().await,
            &registrar,
            key(15),
            "req",
            second,
            &reason("testing expiry"),
        )
        .await,
    );
    let expired = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.founding_claims \
         (id, organization_id, phone_e164, legal_name, tpin, product, status, \
          created_by_user_id, created_at, expires_at, version) \
         VALUES ($1, $2, $3, 'Kabwe Traders', '1002003004', 'retail', 'pending', $4, \
                 clock_timestamp() - interval '31 days', clock_timestamp() - interval '1 day', 1)",
    )
    .bind(expired)
    .bind(org)
    .bind(testing::seeded_phone(12))
    .bind(registrar.user_id())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let third = succeeded(
        db::issue_founding_claim(&pool().await, &registrar, key(14), "req", org, &phone(12)).await,
    );
    assert_ne!(uuid(&third, "founding_claim_id"), expired);
    let (status, why, by) = claim_row(expired).await;
    assert_eq!((status.as_str(), why, by), ("expired", None, None));
}

#[tokio::test]
async fn usr_01_a_correction_changes_the_business_and_reissues_the_pending_claim() {
    let registrar = staff(20).await;
    let (org, claim) = register(&registrar, 20, 21).await;
    let corrected = succeeded(
        db::correct_registration(
            &pool().await,
            &registrar,
            key(21),
            "req",
            org,
            &correction("Kabwe Traders Ltd", Product::Restaurant, "2003004005"),
        )
        .await,
    );
    let replacement = uuid(&corrected, "founding_claim_id");
    assert_ne!(replacement, claim);
    assert_eq!(
        claim_row(claim).await,
        (
            "cancelled".into(),
            Some("details corrected".into()),
            Some(registrar.user_id())
        )
    );
    let (legal, trading, tpin, version): (String, Option<String>, String, i64) = sqlx::query_as(
        "SELECT legal_name, trading_name, tpin, version FROM shared.organizations WHERE id = $1",
    )
    .bind(org)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (legal.as_str(), trading.as_deref(), tpin.as_str(), version),
        ("Kabwe Traders Ltd", Some("Corner"), "2003004005", 2)
    );

    let owner = signed_in(21).await;
    let listed = db::my_founding_claims(&pool().await, &owner).await.unwrap();
    assert_eq!(listed.len(), 1);
    let found = &listed[0];
    assert_eq!(
        (
            found.founding_claim_id,
            found.legal_name.as_str(),
            found.tpin.as_str(),
            found.product.as_str()
        ),
        (replacement, "Kabwe Traders Ltd", "2003004005", "restaurant")
    );
    assert_eq!(
        refused(db::accept_founding_claim(&pool().await, &owner, key(22), "req", claim).await),
        "claim_not_found",
        "the replaced claim is gone"
    );
}

/// The product lives on the claim until the owner accepts, so a correction
/// needs an open claim to carry it: issue one first.
#[tokio::test]
async fn a_correction_needs_an_open_claim() {
    let registrar = staff(30).await;
    let (org, claim) = register(&registrar, 30, 31).await;
    succeeded(
        db::cancel_founding_claim(
            &pool().await,
            &registrar,
            key(31),
            "req",
            claim,
            &reason("owner unsure"),
        )
        .await,
    );
    assert_eq!(
        refused(
            db::correct_registration(
                &pool().await,
                &registrar,
                key(32),
                "req",
                org,
                &correction("Kabwe Two", Product::Retail, "1002003004"),
            )
            .await
        ),
        "claim_not_pending"
    );
    let legal: String =
        sqlx::query_scalar("SELECT legal_name FROM shared.organizations WHERE id = $1")
            .bind(org)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(
        legal, "Kabwe Traders",
        "a refused correction changes nothing"
    );
}

#[tokio::test]
async fn usr_01_an_accepted_registration_is_final() {
    let registrar = staff(40).await;
    let (org, claim) = register(&registrar, 40, 41).await;
    let owner = signed_in(41).await;
    succeeded(db::accept_founding_claim(&pool().await, &owner, key(41), "req", claim).await);
    assert_eq!(
        refused(
            db::correct_registration(
                &pool().await,
                &registrar,
                key(42),
                "req",
                org,
                &correction("Changed Ltd", Product::Retail, "1002003004"),
            )
            .await
        ),
        "already_founded"
    );
    assert_eq!(
        refused(
            db::issue_founding_claim(&pool().await, &registrar, key(43), "req", org, &phone(42))
                .await
        ),
        "already_founded"
    );
    assert_eq!(
        refused(
            db::cancel_founding_claim(
                &pool().await,
                &registrar,
                key(44),
                "req",
                claim,
                &reason("too late"),
            )
            .await
        ),
        "claim_not_pending"
    );
}

#[tokio::test]
async fn an_organization_founded_before_registration_existed_is_already_founded() {
    let registrar = staff(50).await;
    let founder = testing::seed_user(&options().await, 51).await;
    let org = testing::seed_organization(&options().await, founder.user_id, "active").await;
    assert_eq!(
        refused(
            db::correct_registration(
                &pool().await,
                &registrar,
                key(51),
                "req",
                org.as_uuid(),
                &correction("Changed Ltd", Product::Retail, "1002003004"),
            )
            .await
        ),
        "already_founded"
    );
    assert_eq!(
        refused(
            db::issue_founding_claim(
                &pool().await,
                &registrar,
                key(52),
                "req",
                org.as_uuid(),
                &phone(52)
            )
            .await
        ),
        "already_founded"
    );
}

#[tokio::test]
async fn without_register_business_every_correction_is_not_permitted() {
    let registrar = staff(60).await;
    let (org, claim) = register(&registrar, 60, 61).await;
    let outsider = signed_in(62).await;
    let pool = pool().await;
    for result in [
        db::cancel_founding_claim(&pool, &outsider, key(61), "req", claim, &reason("x")).await,
        db::issue_founding_claim(&pool, &outsider, key(62), "req", org, &phone(63)).await,
        db::correct_registration(
            &pool,
            &outsider,
            key(63),
            "req",
            org,
            &correction("Changed Ltd", Product::Retail, "1002003004"),
        )
        .await,
    ] {
        assert_eq!(refused(result), "not_permitted");
    }
    assert_eq!(claim_row(claim).await.0, "pending");
}

#[tokio::test]
async fn an_unknown_organization_or_claim_is_not_found_for_staff() {
    let registrar = staff(70).await;
    let pool = pool().await;
    assert_eq!(
        refused(
            db::cancel_founding_claim(
                &pool,
                &registrar,
                key(71),
                "req",
                Uuid::now_v7(),
                &reason("x")
            )
            .await
        ),
        "claim_not_found"
    );
    assert_eq!(
        refused(
            db::issue_founding_claim(
                &pool,
                &registrar,
                key(72),
                "req",
                Uuid::now_v7(),
                &phone(71)
            )
            .await
        ),
        "organization_not_found"
    );
    assert_eq!(
        refused(
            db::correct_registration(
                &pool,
                &registrar,
                key(73),
                "req",
                Uuid::now_v7(),
                &correction("Changed Ltd", Product::Retail, "1002003004"),
            )
            .await
        ),
        "organization_not_found"
    );
}

#[tokio::test]
async fn the_same_key_with_a_different_correction_conflicts() {
    let registrar = staff(80).await;
    let (org, _) = register(&registrar, 80, 81).await;
    let first = correction("Kabwe Traders Ltd", Product::Retail, "1002003004");
    succeeded(
        db::correct_registration(&pool().await, &registrar, key(81), "req", org, &first).await,
    );
    let replay = db::correct_registration(&pool().await, &registrar, key(81), "req", org, &first)
        .await
        .unwrap();
    assert!(replay.replayed);
    let other = correction("Other Ltd", Product::Retail, "1002003004");
    let err = db::correct_registration(&pool().await, &registrar, key(81), "req", org, &other)
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::IdempotencyConflict), "{err:?}");
}
