//! The organizations the signed-in person belongs to (`my_organizations`),
//! against real PostgreSQL with the real roles: what an owner's phone shows
//! after signing in, before any organization is selected.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_my_organizations_test`.

use scanpay_shared::db::{self, MyOrganization};
use scanpay_tx::{SignedIn, authenticate, testing};
use scanpay_types::Product;
use sqlx::{PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_my_organizations_test"))
        .await
        .clone()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn signed_in(n: u32) -> (Uuid, SignedIn) {
    let seeded = testing::seed_user(&options().await, n).await;
    let signed_in = authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap();
    (seeded.user_id, signed_in)
}

fn row(org: scanpay_types::OrganizationId, product: &str, role: &str) -> MyOrganization {
    MyOrganization {
        organization_id: org.as_uuid(),
        legal_name: "Test Organization Ltd".into(),
        trading_name: None,
        status: "active".into(),
        product: product.into(),
        role_code: role.into(),
        membership_status: "active".into(),
    }
}

#[tokio::test]
async fn usr_01_a_person_lists_every_organization_they_belong_to_oldest_first() {
    let options = options().await;
    let (user, me) = signed_in(1).await;
    let (other, _) = signed_in(2).await;
    let mine = testing::seed_organization(&options, user, "active").await;
    let joined = testing::seed_organization(&options, other, "active").await;
    testing::seed_product(&options, joined, Product::Restaurant).await;
    testing::seed_organization(&options, other, "active").await;
    testing::seed_member(&options, joined, user, "manager", "active").await;

    assert_eq!(
        db::my_organizations(&pool().await, &me).await.unwrap(),
        vec![
            row(mine, "retail", "owner"),
            row(joined, "restaurant", "manager")
        ]
    );
}

#[tokio::test]
async fn a_suspended_membership_or_organization_is_listed_and_says_so() {
    let options = options().await;
    let (user, me) = signed_in(11).await;
    let (other, _) = signed_in(12).await;
    let stopped = testing::seed_organization(&options, user, "suspended").await;
    let barred = testing::seed_organization(&options, other, "active").await;
    testing::seed_member(&options, barred, user, "cashier", "suspended").await;

    assert_eq!(
        db::my_organizations(&pool().await, &me).await.unwrap(),
        vec![
            MyOrganization {
                status: "suspended".into(),
                ..row(stopped, "retail", "owner")
            },
            MyOrganization {
                membership_status: "suspended".into(),
                ..row(barred, "retail", "cashier")
            },
        ]
    );
}

#[tokio::test]
async fn an_ended_membership_is_not_listed() {
    let options = options().await;
    let (user, me) = signed_in(21).await;
    let (other, _) = signed_in(22).await;
    let left = testing::seed_organization(&options, other, "active").await;
    testing::seed_member(&options, left, user, "cashier", "active").await;
    testing::set_member_status(&options, left, user, "revoked").await;

    assert!(
        db::my_organizations(&pool().await, &me)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_session_in_one_organization_still_lists_them_all() {
    let options = options().await;
    let user = testing::seed_user(&options, 31).await;
    let first = testing::seed_organization(&options, user.user_id, "active").await;
    testing::seed_organization(&options, user.user_id, "active").await;
    let token = testing::seed_bound_session(&options, &user, first).await;
    let bound = authenticate(&pool().await, &token).await.unwrap().unwrap();

    let listed = db::my_organizations(&pool().await, &bound).await.unwrap();
    assert_eq!(listed.len(), 2);
}
