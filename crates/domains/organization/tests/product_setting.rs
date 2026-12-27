//! The organization's product setting (POS-26; V1 amended 17 Dec 2026; V5
//! decided 26 Dec 2026) against real PostgreSQL with the real roles: the
//! product named by `organization.created` is stored when the founder becomes
//! Owner, in the same transaction, and never changes afterwards (V30 is Open).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_organization_product_test`.
//! Each test uses its own organization.

use scanpay_organization::{db, domain::OrganizationCreated};
use scanpay_tx::{Outcome, testing};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_organization_product_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn id(n: u32) -> Uuid {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn org(n: u32) -> OrganizationId {
    OrganizationId::try_from(id(0x0100_0000 + n)).unwrap()
}

/// `organization.created` as shared writes it, naming a product or, for an
/// event written before the product existed, none.
fn created(n: u32, product: Option<&str>) -> OrganizationCreated {
    let mut payload = json!({
        "organization_id": org(n).as_uuid(),
        "founding_user_id": id(0x0200_0000 + n),
    });
    if let Some(product) = product {
        payload["product"] = Value::from(product);
    }
    OrganizationCreated::from_event(id(0x0400_0000 + n), &payload, "req-product").unwrap()
}

async fn stored_product(n: u32) -> Option<String> {
    sqlx::query_scalar(
        "SELECT product FROM organization.business_settings WHERE organization_id = $1",
    )
    .bind(org(n).as_uuid())
    .fetch_optional(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn pos_26_founding_stores_the_product_the_organization_runs() {
    let pool = pool().await;
    for (n, product) in [
        (1, "restaurant"),
        (2, "fuel"),
        (3, "transit"),
        (4, "retail"),
    ] {
        let completed = db::activate_founding_membership(&pool, &created(n, Some(product)))
            .await
            .unwrap();
        assert!(
            matches!(completed.outcome, Outcome::Succeeded(_)),
            "{completed:?}"
        );
        assert_eq!(stored_product(n).await.as_deref(), Some(product));
    }
}

#[tokio::test]
async fn pos_26_an_event_without_a_product_is_stored_as_retail() {
    let pool = pool().await;
    db::activate_founding_membership(&pool, &created(5, None))
        .await
        .unwrap();
    assert_eq!(stored_product(5).await.as_deref(), Some("retail"));
}

#[tokio::test]
async fn pos_26_a_redelivered_event_replays_and_stores_one_setting() {
    let pool = pool().await;
    let first = db::activate_founding_membership(&pool, &created(6, Some("restaurant")))
        .await
        .unwrap();
    let again = db::activate_founding_membership(&pool, &created(6, Some("restaurant")))
        .await
        .unwrap();
    assert_eq!(first.outcome, again.outcome);
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.business_settings WHERE organization_id = $1",
    )
    .bind(org(6).as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(stored_product(6).await.as_deref(), Some("restaurant"));
}

#[tokio::test]
async fn pos_26_a_refused_founding_stores_no_setting() {
    let pool = pool().await;
    db::activate_founding_membership(&pool, &created(7, Some("restaurant")))
        .await
        .unwrap();
    // A second founding event for the same organization is refused
    // `already_founded`, and must not change what is stored.
    let second = OrganizationCreated::from_event(
        id(0x0400_0000 + 0x77),
        &json!({
            "organization_id": org(7).as_uuid(),
            "founding_user_id": id(0x0200_0000 + 0x77),
            "product": "fuel",
        }),
        "req-product",
    )
    .unwrap();
    let completed = db::activate_founding_membership(&pool, &second)
        .await
        .unwrap();
    assert!(
        matches!(completed.outcome, Outcome::Refused { .. }),
        "{completed:?}"
    );
    assert_eq!(stored_product(7).await.as_deref(), Some("restaurant"));
}

#[tokio::test]
async fn pos_26_the_setting_never_changes_once_stored() {
    let pool = pool().await;
    db::activate_founding_membership(&pool, &created(8, Some("restaurant")))
        .await
        .unwrap();
    let mut su = superuser().await;
    let update = sqlx::query(
        "UPDATE organization.business_settings SET product = 'fuel' WHERE organization_id = $1",
    )
    .bind(org(8).as_uuid())
    .execute(&mut su)
    .await;
    assert!(update.is_err(), "a stored product must not be updated");
    let delete =
        sqlx::query("DELETE FROM organization.business_settings WHERE organization_id = $1")
            .bind(org(8).as_uuid())
            .execute(&mut su)
            .await;
    assert!(delete.is_err(), "a stored product must not be deleted");
    assert_eq!(stored_product(8).await.as_deref(), Some("restaurant"));
}

#[tokio::test]
async fn pos_26_only_the_four_products_can_be_stored() {
    let _ = pool().await;
    let bad = sqlx::query(
        "INSERT INTO organization.business_settings (organization_id, product, set_at) \
         VALUES ($1, 'bar', now())",
    )
    .bind(org(9).as_uuid())
    .execute(&mut superuser().await)
    .await;
    assert!(bad.is_err());
}

/// Migration `20261226000009` backfills `retail` for every organization that
/// exists when it runs, including one whose `organization.created` the worker
/// has not delivered yet. Delivering it afterwards must still found the
/// organization: the backfilled setting stands (V30: never changed).
#[tokio::test]
async fn pos_26_founding_after_the_backfill_keeps_the_setting_and_makes_the_owner() {
    let pool = pool().await;
    sqlx::query(
        "INSERT INTO organization.business_settings (organization_id, product, set_at) \
         VALUES ($1, 'retail', now())",
    )
    .bind(org(10).as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let completed = db::activate_founding_membership(&pool, &created(10, None))
        .await
        .unwrap();
    assert!(
        matches!(completed.outcome, Outcome::Succeeded(_)),
        "{completed:?}"
    );
    let owners: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.memberships \
         WHERE organization_id = $1 AND role_code = 'owner' AND status = 'active'",
    )
    .bind(org(10).as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owners, 1, "the founder becomes Owner");
    assert_eq!(stored_product(10).await.as_deref(), Some("retail"));
}
