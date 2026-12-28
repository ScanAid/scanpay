//! `create_organization` (04 §8.0.4; decided by Mwapsam 27 Dec 2026: ScanPay
//! registers businesses, nobody signs up alone) against real PostgreSQL with
//! the real roles: only staff with `register_business` create one, for its
//! owner's phone and TPIN; the organization starts with a pending founding
//! claim and no member. `shr_21`, replay, `not_permitted` and `user_held`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_create_org_test`.

use scanpay_shared::{
    db,
    domain::{
        NewOrganization,
        registration::{Registration, Tpin},
    },
};
use scanpay_tx::{CommandError, Outcome, SignedIn, authenticate, testing};
use scanpay_types::{IdempotencyKey, PhoneE164, Product};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_create_org_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 1).await
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn registration(legal_name: &str, owner_phone: &str) -> Registration {
    Registration::new(
        NewOrganization::parse(legal_name, Some("Kabwe Corner Shop")).unwrap(),
        PhoneE164::parse(owner_phone).unwrap(),
        Tpin::parse("1002003004").unwrap(),
    )
}

/// A signed-in user holding `register_business`.
async fn staff(n: u32) -> (Uuid, SignedIn) {
    let seeded = testing::seed_user(&options().await, n).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, "register_business").await;
    let signed_in = authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap();
    (seeded.user_id, signed_in)
}

fn organization_id(outcome: &Outcome) -> Uuid {
    let Outcome::Succeeded(result) = outcome else {
        panic!("expected success, got {outcome:?}")
    };
    result["organization_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn staff_create_an_active_organization_with_its_tpin_and_no_member() {
    let (staff_id, signed_in) = staff(1).await;
    let pool = pool().await;
    let completed = db::create_organization(
        &pool,
        &signed_in,
        key(1),
        "req-1",
        &registration("Kabwe Traders Ltd", "+260977100001"),
    )
    .await
    .unwrap();
    let org = organization_id(&completed.outcome);

    let mut admin = superuser().await;
    let row: (String, Option<String>, String, Uuid, Option<String>, i64) = sqlx::query_as(
        "SELECT legal_name, trading_name, status, created_by_user_id, tpin, version \
         FROM shared.organizations WHERE id = $1",
    )
    .bind(org)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "Kabwe Traders Ltd".into(),
            Some("Kabwe Corner Shop".into()),
            "active".into(),
            staff_id,
            Some("1002003004".into()),
            1
        )
    );
    let members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.memberships WHERE organization_id = $1",
    )
    .bind(org)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(members, 0, "the staff member never becomes a member");
    let audited: (Uuid, String) = sqlx::query_as(
        "SELECT actor_ref, action FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $1",
    )
    .bind(org)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(audited, (staff_id, "create_organization".into()));
}

#[tokio::test]
async fn the_organization_starts_with_a_pending_claim_for_its_owners_phone_valid_30_days() {
    let (staff_id, signed_in) = staff(2).await;
    let completed = db::create_organization(
        &pool().await,
        &signed_in,
        key(2),
        "req-2",
        &registration("Lusaka Hardware", "0977100002"),
    )
    .await
    .unwrap();
    let Outcome::Succeeded(result) = &completed.outcome else {
        panic!("{completed:?}")
    };
    let org = organization_id(&completed.outcome);
    let claim: Uuid = result["founding_claim_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let row: (Uuid, String, String, String, String, Uuid, bool) = sqlx::query_as(
        "SELECT organization_id, phone_e164, legal_name, tpin, status, created_by_user_id, \
                expires_at = created_at + interval '30 days' \
         FROM shared.founding_claims WHERE id = $1",
    )
    .bind(claim)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            org,
            "+260977100002".into(),
            "Lusaka Hardware".into(),
            "1002003004".into(),
            "pending".into(),
            staff_id,
            true
        )
    );
}

#[tokio::test]
async fn shr_21_organization_created_v2_names_the_claim_and_no_founder() {
    let (_, signed_in) = staff(3).await;
    let request = Registration::new(
        registration("Ndola Cafe", "+260977100003")
            .organization()
            .clone()
            .with_product(Product::Restaurant),
        PhoneE164::parse("+260977100003").unwrap(),
        Tpin::parse("1002003004").unwrap(),
    );
    let completed = db::create_organization(&pool().await, &signed_in, key(3), "req-3", &request)
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &completed.outcome else {
        panic!("{completed:?}")
    };
    let org = organization_id(&completed.outcome);

    let (version, payload): (i32, serde_json::Value) = sqlx::query_as(
        "SELECT event_version, payload FROM shared.outbox_events \
         WHERE event_type = 'organization.created' AND aggregate_id = $1 AND organization_id = $1",
    )
    .bind(org)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(version, 2);
    assert_eq!(
        payload,
        serde_json::json!({
            "organization_id": org,
            "founding_claim_id": result["founding_claim_id"],
            "product": "restaurant",
        })
    );
}

#[tokio::test]
async fn a_retry_returns_the_same_organization_and_a_changed_request_conflicts() {
    let (_, signed_in) = staff(4).await;
    let pool = pool().await;
    let request = registration("Kitwe Fresh", "+260977100004");
    let first = db::create_organization(&pool, &signed_in, key(4), "req-4", &request)
        .await
        .unwrap();
    let again = db::create_organization(&pool, &signed_in, key(4), "req-4b", &request)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(
        organization_id(&first.outcome),
        organization_id(&again.outcome)
    );

    let other_owner = registration("Kitwe Fresh", "+260977100005");
    let err = db::create_organization(&pool, &signed_in, key(4), "req-4c", &other_owner)
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::IdempotencyConflict), "{err:?}");
}

#[tokio::test]
async fn usr_01_a_user_without_register_business_is_refused_not_permitted() {
    let seeded = testing::seed_user(&options().await, 5).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, "manage_owners").await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let err = db::create_organization(
        &pool,
        &signed_in,
        key(5),
        "req-5",
        &registration("Solwezi Motors", "+260977100006"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CommandError::Refused("not_permitted")),
        "{err:?}"
    );

    let created: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.organizations WHERE created_by_user_id = $1",
    )
    .bind(seeded.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(created, 0);
}

#[tokio::test]
async fn a_revoked_grant_is_refused_not_permitted() {
    let (staff_id, signed_in) = staff(6).await;
    sqlx::query("UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE user_id = $1")
        .bind(staff_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let err = db::create_organization(
        &pool().await,
        &signed_in,
        key(6),
        "req-6",
        &registration("Chipata Stores", "+260977100007"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CommandError::Refused("not_permitted")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_held_user_is_refused_user_held() {
    let (staff_id, signed_in) = staff(7).await;
    sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
        .bind(staff_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let err = db::create_organization(
        &pool().await,
        &signed_in,
        key(7),
        "req-7",
        &registration("Kitwe Motors", "+260977100008"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Refused("user_held")), "{err:?}");
}
