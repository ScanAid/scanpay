//! `ReadTx::begin_member` against real PostgreSQL with the real roles: a
//! read by a member of the session's organization, authorized inside its
//! read-only transaction exactly as a member command is (05 §4 TX-3, TX-5).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_member_read_test`. Each test
//! seeds its own users and organization, so the tests run in parallel.

use scanpay_tx::{
    CommandError, ReadTx, SignedIn, authenticate,
    domain::Retail,
    testing::{self, SeededUser},
};
use scanpay_types::OrganizationId;
use sqlx::{PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_member_read_test"))
        .await
        .clone()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn refused_with(result: Result<ReadTx<Retail>, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        Err(other) => panic!("expected a refusal, got {other:?}"),
        Ok(_) => panic!("expected a refusal, got a transaction"),
    }
}

#[tokio::test]
async fn a_permitted_member_reads_rows_of_the_session_organization() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner).await;
    let caller = bound(&pool, &owner, org).await;

    let mut tx = ReadTx::<Retail>::begin_member(&pool, &caller, Some("till.manage"))
        .await
        .unwrap();
    let rows: Vec<(String,)> = tx
        .fetch_all(sqlx::query_as(
            "SELECT code FROM retail.tills ORDER BY code",
        ))
        .await
        .unwrap();
    assert!(rows.is_empty());
    let context: String = tx
        .fetch_scalar(sqlx::query_scalar(
            "SELECT current_setting('app.organization_id')",
        ))
        .await
        .unwrap();
    assert_eq!(context, org.to_string());
    tx.finish().await.unwrap();
}

#[tokio::test]
async fn a_role_without_the_permission_is_refused_not_permitted() {
    let pool = pool().await;
    let (owner, cashier) = (user(2).await, user(3).await);
    let org = organization(&owner).await;
    testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
    let caller = bound(&pool, &cashier, org).await;

    let result = ReadTx::<Retail>::begin_member(&pool, &caller, Some("till.manage")).await;
    assert_eq!(refused_with(result), "not_permitted");
}

#[tokio::test]
async fn a_suspended_member_is_refused_membership_inactive() {
    let pool = pool().await;
    let (owner, manager) = (user(4).await, user(5).await);
    let org = organization(&owner).await;
    testing::seed_member(
        &options().await,
        org,
        manager.user_id,
        "manager",
        "suspended",
    )
    .await;
    let caller = bound(&pool, &manager, org).await;

    let result = ReadTx::<Retail>::begin_member(&pool, &caller, Some("till.manage")).await;
    assert_eq!(refused_with(result), "membership_inactive");
}

#[tokio::test]
async fn a_session_with_no_organization_is_refused_organization_not_selected() {
    let pool = pool().await;
    let someone = user(6).await;
    let caller = authenticate(&pool, &someone.token).await.unwrap().unwrap();

    let result = ReadTx::<Retail>::begin_member(&pool, &caller, Some("till.manage")).await;
    assert_eq!(refused_with(result), "organization_not_selected");
}

#[tokio::test]
async fn the_read_cannot_write() {
    let pool = pool().await;
    let owner = user(7).await;
    let org = organization(&owner).await;
    let caller = bound(&pool, &owner, org).await;

    let mut tx = ReadTx::<Retail>::begin_member(&pool, &caller, Some("till.manage"))
        .await
        .unwrap();
    let err = tx
        .fetch_all::<(i64,)>(sqlx::query_as(
            "INSERT INTO retail.tills (id, organization_id, code, name, status, \
             next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES (gen_random_uuid(), current_setting('app.organization_id')::uuid, 'T01', \
                     'x', 'active', 1, gen_random_uuid(), now(), 1) RETURNING 1::bigint",
        ))
        .await
        .unwrap_err();
    let code = err.as_database_error().and_then(|e| e.code()).unwrap();
    assert_eq!(code, "25006", "read-only transaction");
}

/// `None`: any active member of the organization, whatever their role (a
/// read every role may make, 05 §2).
#[tokio::test]
async fn any_active_member_may_make_a_read_open_to_every_role() {
    let pool = pool().await;
    let (owner, viewer, suspended) = (user(8).await, user(9).await, user(10).await);
    let org = organization(&owner).await;
    testing::seed_member(&options().await, org, viewer.user_id, "viewer", "active").await;
    testing::seed_member(
        &options().await,
        org,
        suspended.user_id,
        "cashier",
        "suspended",
    )
    .await;

    let as_viewer = bound(&pool, &viewer, org).await;
    ReadTx::<Retail>::begin_member(&pool, &as_viewer, None)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();

    let as_suspended = bound(&pool, &suspended, org).await;
    let result = ReadTx::<Retail>::begin_member(&pool, &as_suspended, None).await;
    assert_eq!(refused_with(result), "membership_inactive");

    let outsider = user(11).await;
    let as_outsider = bound(&pool, &outsider, org).await;
    let result = ReadTx::<Retail>::begin_member(&pool, &as_outsider, None).await;
    assert_eq!(refused_with(result), "membership_inactive");
}
