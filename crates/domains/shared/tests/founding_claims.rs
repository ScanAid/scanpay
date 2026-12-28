//! Founding claims (decided by Mwapsam 27 Dec 2026: ScanPay registers
//! businesses) against real PostgreSQL with the real roles: the owner whose
//! phone a staff member registered lists the claim and accepts it, and
//! `founding_claim.accepted` names them as founder for organization to make
//! them Owner. Anyone else, an expired claim, a cancelled one and one
//! already accepted all get the same `claim_not_found`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_founding_claims_test`.

use scanpay_shared::{
    db,
    domain::{
        NewOrganization,
        registration::{Registration, Tpin},
    },
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn, authenticate, testing};
use scanpay_types::{IdempotencyKey, PhoneE164};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_founding_claims_test"))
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

async fn signed_in(n: u32) -> (Uuid, SignedIn) {
    let seeded = testing::seed_user(&options().await, n).await;
    let signed_in = authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap();
    (seeded.user_id, signed_in)
}

fn succeeded(completed: &Completed) -> &Value {
    match &completed.outcome {
        Outcome::Succeeded(result) => result,
        Outcome::Refused(code) => panic!("refused {code}"),
    }
}

/// Staff user `staff` registers a business for user `owner`'s phone.
/// Returns the organization and the claim.
async fn register(staff: u32, owner: u32, legal_name: &str) -> (Uuid, Uuid) {
    let seeded = testing::seed_user(&options().await, staff).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, "register_business").await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let completed = db::create_organization(
        &pool,
        &signed_in,
        key(staff),
        "req-register",
        &Registration::new(
            NewOrganization::parse(legal_name, None).unwrap(),
            PhoneE164::parse(&testing::seeded_phone(owner)).unwrap(),
            Tpin::parse("1002003004").unwrap(),
        ),
    )
    .await
    .unwrap();
    let result = succeeded(&completed);
    (
        result["organization_id"].as_str().unwrap().parse().unwrap(),
        result["founding_claim_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    )
}

async fn accept(signed_in: &SignedIn, n: u32, claim: Uuid) -> Result<Completed, CommandError> {
    db::accept_founding_claim(&pool().await, signed_in, key(n), "req-accept", claim).await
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

#[tokio::test]
async fn usr_01_the_owner_sees_the_registered_details_of_their_pending_claim() {
    let (org, claim) = register(100, 101, "Kabwe Traders Ltd").await;
    let (_, owner) = signed_in(101).await;
    let claims = db::my_founding_claims(&pool().await, &owner).await.unwrap();
    assert_eq!(claims.len(), 1);
    let found = &claims[0];
    assert_eq!(
        (
            found.founding_claim_id,
            found.organization_id,
            found.legal_name.as_str(),
            found.trading_name.as_deref(),
            found.tpin.as_str(),
            found.product.as_str()
        ),
        (
            claim,
            org,
            "Kabwe Traders Ltd",
            None,
            "1002003004",
            "retail"
        )
    );

    let (_, stranger) = signed_in(102).await;
    assert!(
        db::my_founding_claims(&pool().await, &stranger)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn usr_01_accepting_ends_the_claim_and_names_the_founder_for_organization() {
    let (org, claim) = register(110, 111, "Lusaka Hardware").await;
    let (owner_id, owner) = signed_in(111).await;
    let completed = accept(&owner, 1, claim).await.unwrap();
    assert_eq!(
        succeeded(&completed),
        &json!({ "organization_id": org, "founding_claim_id": claim })
    );

    let mut admin = superuser().await;
    let (status, ended_by): (String, Uuid) =
        sqlx::query_as("SELECT status, ended_by_user_id FROM shared.founding_claims WHERE id = $1")
            .bind(claim)
            .fetch_one(&mut admin)
            .await
            .unwrap();
    assert_eq!((status.as_str(), ended_by), ("accepted", owner_id));
    let (organization_id, payload): (Uuid, Value) = sqlx::query_as(
        "SELECT organization_id, payload FROM shared.outbox_events \
         WHERE event_type = 'founding_claim.accepted' AND event_version = 1 \
           AND aggregate_id = $1",
    )
    .bind(claim)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(organization_id, org);
    assert_eq!(
        payload,
        json!({
            "organization_id": org,
            "founding_claim_id": claim,
            "founding_user_id": owner_id,
            "product": "retail",
        })
    );
    let audited: (Uuid, String) = sqlx::query_as(
        "SELECT actor_ref, action FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2",
    )
    .bind(org)
    .bind(claim)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(audited, (owner_id, "accept_founding_claim".into()));
    assert!(
        db::my_founding_claims(&pool().await, &owner)
            .await
            .unwrap()
            .is_empty(),
        "an accepted claim is no longer waiting"
    );
}

#[tokio::test]
async fn a_retry_replays_and_another_key_after_acceptance_is_claim_not_found() {
    let (_, claim) = register(120, 121, "Ndola Fresh").await;
    let (_, owner) = signed_in(121).await;
    let first = accept(&owner, 2, claim).await.unwrap();
    let again = accept(&owner, 2, claim).await.unwrap();
    assert!(again.replayed);
    assert_eq!(first.outcome, again.outcome);
    assert_eq!(refused(accept(&owner, 3, claim).await), "claim_not_found");
}

#[tokio::test]
async fn someone_else_gets_claim_not_found_and_the_claim_stays_pending() {
    let (_, claim) = register(130, 131, "Kitwe Motors").await;
    let (_, stranger) = signed_in(132).await;
    assert_eq!(
        refused(accept(&stranger, 4, claim).await),
        "claim_not_found"
    );
    assert_eq!(
        refused(accept(&stranger, 5, Uuid::now_v7()).await),
        "claim_not_found"
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM shared.founding_claims WHERE id = $1")
            .bind(claim)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(status, "pending");
}

#[tokio::test]
async fn a_cancelled_claim_is_claim_not_found() {
    let (_, claim) = register(140, 141, "Chipata Stores").await;
    sqlx::query(
        "UPDATE shared.founding_claims SET status = 'cancelled', ended_at = clock_timestamp(), \
         ended_by_user_id = created_by_user_id, end_reason = 'wrong number', \
         version = version + 1 WHERE id = $1",
    )
    .bind(claim)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let (_, owner) = signed_in(141).await;
    assert!(
        db::my_founding_claims(&pool().await, &owner)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(refused(accept(&owner, 6, claim).await), "claim_not_found");
}

#[tokio::test]
async fn an_expired_claim_is_not_listed_and_is_claim_not_found() {
    let (staff, _) = signed_in(150).await;
    let (_, owner) = signed_in(151).await;
    let (org, claim) = (Uuid::now_v7(), Uuid::now_v7());
    let mut admin = superuser().await;
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, status, created_by_user_id, created_at, version, tpin) \
         VALUES ($1, 'Mongu Traders', 'active', $2, clock_timestamp(), 1, '1002003004')",
    )
    .bind(org)
    .bind(staff)
    .execute(&mut admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shared.founding_claims \
         (id, organization_id, phone_e164, legal_name, tpin, product, status, \
          created_by_user_id, created_at, expires_at, version) \
         VALUES ($1, $2, $3, 'Mongu Traders', '1002003004', 'retail', 'pending', $4, \
                 clock_timestamp() - interval '31 days', clock_timestamp() - interval '1 day', 1)",
    )
    .bind(claim)
    .bind(org)
    .bind(testing::seeded_phone(151))
    .bind(staff)
    .execute(&mut admin)
    .await
    .unwrap();
    assert!(
        db::my_founding_claims(&pool().await, &owner)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(refused(accept(&owner, 7, claim).await), "claim_not_found");
}

#[tokio::test]
async fn a_claim_on_a_suspended_organization_is_refused_organization_inactive() {
    let (org, claim) = register(160, 161, "Kasama Stores").await;
    sqlx::query("UPDATE shared.organizations SET status = 'suspended', version = 2 WHERE id = $1")
        .bind(org)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let (_, owner) = signed_in(161).await;
    assert_eq!(
        refused(accept(&owner, 8, claim).await),
        "organization_inactive"
    );
}

/// Staff read every claim to put registrations right (`staff_read`), but
/// their own list holds only claims to their own phone, and they can't
/// accept someone else's.
#[tokio::test]
async fn usr_01_staff_see_only_their_own_claims_and_cannot_accept_others() {
    let (_, claim) = register(170, 171, "Chipata Hardware").await;
    let (staff_id, staff) = signed_in(172).await;
    testing::seed_staff_grant(&options().await, staff_id, "register_business").await;
    let mine = db::my_founding_claims(&pool().await, &staff).await.unwrap();
    assert!(mine.is_empty(), "staff listed {} claims", mine.len());
    assert_eq!(refused(accept(&staff, 6, claim).await), "claim_not_found");
}
