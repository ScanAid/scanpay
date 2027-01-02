//! Finding a business for a staff action on its Owners (slice S; decided by
//! Mwapsam 2 Jan 2027) against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_business_lookup_test`.

use scanpay_shared::{
    db,
    domain::business_lookup::{BusinessLookup, InvalidLookup},
};
use scanpay_tx::{
    CommandError, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_business_lookup_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

async fn staff(n: u32, scope: &str) -> SignedIn {
    let seeded = testing::seed_user(&options().await, n).await;
    testing::seed_staff_grant(&options().await, seeded.user_id, scope).await;
    authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

async fn business(n: u32, tpin: &str) -> (SeededUser, OrganizationId) {
    let owner = testing::seed_user(&options().await, n).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    sqlx::query("UPDATE shared.organizations SET tpin = $2 WHERE id = $1")
        .bind(org.as_uuid())
        .bind(tpin)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    (owner, org)
}

fn by_tpin(tpin: &str) -> BusinessLookup {
    BusinessLookup::new(Some(tpin), None).unwrap()
}

fn by_phone(n: u32) -> BusinessLookup {
    BusinessLookup::new(None, Some(&testing::seeded_phone(n))).unwrap()
}

/// The audit records `staff` left: target type, reason, outcome, organization.
async fn audited(staff: &SignedIn) -> Vec<(String, String, String, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT target_type, reason, outcome, organization_id FROM shared.audit_records \
         WHERE action = 'look_up_business' AND actor_ref = $1 ORDER BY occurred_at, id",
    )
    .bind(staff.user_id())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn slice_s_staff_find_a_business_by_tpin_or_by_its_owners_number_and_it_is_audited() {
    let pool = pool().await;
    let staff = staff(1, "manage_owners").await;
    let (owner, org) = business(2, "1000000002").await;
    business(3, "1000000003").await;

    for lookup in [by_tpin("1000000002"), by_phone(2)] {
        let found = db::look_up_business(&pool, &staff, key(), "req-1", &lookup)
            .await
            .unwrap();
        assert!(!found.more);
        let [business] = &found.businesses[..] else {
            panic!("one business, got {found:?}");
        };
        assert_eq!(business.organization_id, org.as_uuid());
        assert!(!business.legal_name.is_empty());
        let owners: Vec<Uuid> = business.owners.iter().map(|o| o.user_id).collect();
        assert_eq!(owners, [owner.user_id]);
        // No number comes back: the staff member gave it, or asks for it with
        // the business's Owners.
        let answer = serde_json::to_string(&found).unwrap();
        assert!(!answer.contains(&testing::seeded_phone(2)));
        assert!(!answer.contains("phone"));
    }
    let none = db::look_up_business(&pool, &staff, key(), "req-2", &by_tpin("9999999999"))
        .await
        .unwrap();
    assert!(none.businesses.is_empty());

    let records = audited(&staff).await;
    let reasons: Vec<&str> = records.iter().map(|r| r.1.as_str()).collect();
    let id = org.as_uuid();
    assert_eq!(
        reasons,
        [
            format!("by tpin; found {id}"),
            format!("by owner phone; found {id}"),
            "by tpin; found none".to_owned(),
        ]
    );
    for (target, _, outcome, organization) in records {
        assert_eq!(
            (target.as_str(), outcome.as_str(), organization),
            ("business_lookup", "succeeded", None)
        );
    }
    // What is kept of a lookup holds no number, TPIN or name.
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(k)::text FROM shared.command_keys k WHERE k::text LIKE '%look_up_business%'",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert!(!kept.is_empty());
    for row in kept {
        assert!(!row.contains(&testing::seeded_phone(2)), "{row}");
        assert!(!row.contains("1000000002"), "{row}");
        assert!(!row.contains("legal_name"), "{row}");
    }
}

#[tokio::test]
async fn slice_s_a_repeated_lookup_is_one_audit_record_and_a_changed_one_is_refused() {
    let pool = pool().await;
    let staff = staff(11, "manage_owners").await;
    business(12, "1000000012").await;
    let same = key();
    let first = db::look_up_business(&pool, &staff, same, "req", &by_phone(12))
        .await
        .unwrap();
    let again = db::look_up_business(&pool, &staff, same, "req", &by_phone(12))
        .await
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(audited(&staff).await.len(), 1);
    let changed = db::look_up_business(&pool, &staff, same, "req", &by_tpin("1000000012")).await;
    assert!(matches!(changed, Err(CommandError::IdempotencyConflict)));
}

#[tokio::test]
async fn slice_s_only_manage_owners_staff_look_up_even_on_a_retry() {
    let pool = pool().await;
    business(22, "1000000022").await;
    let registrar = staff(21, "register_business").await;
    let denied = db::look_up_business(&pool, &registrar, key(), "req", &by_phone(22)).await;
    assert!(matches!(
        denied,
        Err(CommandError::Refused("not_permitted"))
    ));

    let ended = staff(23, "manage_owners").await;
    let same = key();
    db::look_up_business(&pool, &ended, same, "req", &by_phone(22))
        .await
        .unwrap();
    sqlx::query("UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE user_id = $1")
        .bind(ended.user_id())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let denied = db::look_up_business(&pool, &ended, same, "req", &by_phone(22)).await;
    assert!(matches!(
        denied,
        Err(CommandError::Refused("not_permitted"))
    ));
}

#[tokio::test]
async fn slice_s_businesses_sharing_a_tpin_are_listed_up_to_a_limit() {
    let pool = pool().await;
    let staff = staff(31, "manage_owners").await;
    for n in 40..61 {
        business(n, "1000000031").await;
    }
    let found = db::look_up_business(&pool, &staff, key(), "req", &by_tpin("1000000031"))
        .await
        .unwrap();
    assert_eq!(found.businesses.len(), 20);
    assert!(found.more);
}

#[test]
fn slice_s_a_lookup_is_one_exact_tpin_or_one_number() {
    for (tpin, phone, why) in [
        (None, None, InvalidLookup::NotOne),
        (
            Some("1000000001"),
            Some("+260971234567"),
            InvalidLookup::NotOne,
        ),
        (Some("10000"), None, InvalidLookup::Tpin),
        (None, Some("0971"), InvalidLookup::Phone),
    ] {
        assert_eq!(BusinessLookup::new(tpin, phone), Err(why));
    }
}
