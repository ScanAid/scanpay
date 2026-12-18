//! `AuthTx`, the sign-in transaction (ADR-017 A2: lookup, then context),
//! against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_auth_tx_test`.

use scanpay_tx::{AuthTx, testing};
use sqlx::postgres::PgConnectOptions;
use tokio::sync::OnceCell;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_auth_tx_test"))
        .await
        .clone()
}

const VISIBLE_USERS: &str = "SELECT count(*) FROM shared.users";

#[tokio::test]
async fn an_auth_tx_runs_as_shared_producer_with_no_context_until_a_user_is_chosen() {
    let seeded = testing::seed_user(&options().await, 1).await;
    testing::seed_user(&options().await, 2).await;
    let pool = testing::app_pool(&options().await, 1).await;

    let mut tx = AuthTx::begin(&pool).await.unwrap();
    let role: String = tx
        .fetch_scalar(sqlx::query_scalar("SELECT current_user::text"))
        .await
        .unwrap();
    assert_eq!(role, "shared_producer");
    let org: Option<String> = tx
        .fetch_scalar(sqlx::query_scalar(
            "SELECT nullif(current_setting('app.organization_id', true), '')",
        ))
        .await
        .unwrap();
    assert_eq!(org, None, "never an organization context");
    let seen: i64 = tx
        .fetch_scalar(sqlx::query_scalar(VISIBLE_USERS))
        .await
        .unwrap();
    assert_eq!(seen, 0, "no user context: no user rows");

    tx.act_as_user(seeded.user_id).await.unwrap();
    let seen: i64 = tx
        .fetch_scalar(sqlx::query_scalar(VISIBLE_USERS))
        .await
        .unwrap();
    assert_eq!(seen, 1, "only the chosen user");
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn the_user_context_is_chosen_once() {
    let a = testing::seed_user(&options().await, 3).await;
    let b = testing::seed_user(&options().await, 4).await;
    let pool = testing::app_pool(&options().await, 1).await;
    let mut tx = AuthTx::begin(&pool).await.unwrap();
    tx.act_as_user(a.user_id).await.unwrap();
    tx.act_as_user(a.user_id)
        .await
        .expect("the same user again is harmless");
    assert!(
        tx.act_as_user(b.user_id).await.is_err(),
        "no switching users"
    );
}

#[tokio::test]
async fn a_row_can_be_fetched_optionally() {
    let seeded = testing::seed_user(&options().await, 5).await;
    let pool = testing::app_pool(&options().await, 1).await;
    let mut tx = AuthTx::begin(&pool).await.unwrap();
    let found: Option<(uuid::Uuid, String)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT user_id, status FROM shared.user_by_phone($1)")
                .bind("+260970000005"),
        )
        .await
        .unwrap();
    assert_eq!(found, Some((seeded.user_id, "active".to_owned())));
    let none: Option<(uuid::Uuid, String)> = tx
        .fetch_optional(
            sqlx::query_as("SELECT user_id, status FROM shared.user_by_phone($1)")
                .bind("+260970099999"),
        )
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn an_auth_tx_leaves_its_connection_with_no_role_or_context() {
    let seeded = testing::seed_user(&options().await, 6).await;
    let pool = testing::app_pool(&options().await, 1).await;
    let mut tx = AuthTx::begin(&pool).await.unwrap();
    tx.act_as_user(seeded.user_id).await.unwrap();
    tx.commit().await.unwrap();
    let (user, person): (String, Option<String>) = sqlx::query_as(
        "SELECT current_user::text, nullif(current_setting('app.user_id', true), '')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((user.as_str(), person), ("scanpay_app", None));
}

const CONTEXT_ORGANIZATION: &str =
    "SELECT nullif(current_setting('app.organization_id', true), '')";

#[tokio::test]
async fn an_organization_is_entered_once_and_only_after_the_user() {
    let seeded = testing::seed_user(&options().await, 7).await;
    let pool = testing::app_pool(&options().await, 1).await;
    let new_org = || scanpay_types::OrganizationId::try_from(uuid::Uuid::now_v7()).unwrap();
    let (a, b) = (new_org(), new_org());
    let mut tx = AuthTx::begin(&pool).await.unwrap();
    assert!(
        tx.enter_organization(a).await.is_err(),
        "the user comes first"
    );
    drop(tx);

    let mut tx = AuthTx::begin(&pool).await.unwrap();
    tx.act_as_user(seeded.user_id).await.unwrap();
    tx.enter_organization(a).await.unwrap();
    let org: Option<String> = tx
        .fetch_scalar(sqlx::query_scalar(CONTEXT_ORGANIZATION))
        .await
        .unwrap();
    assert_eq!(org, Some(a.to_string()));
    tx.enter_organization(a)
        .await
        .expect("the same organization again is harmless");
    assert!(
        tx.enter_organization(b).await.is_err(),
        "no switching organizations"
    );
    tx.commit().await.unwrap();

    let org: Option<String> = sqlx::query_scalar(CONTEXT_ORGANIZATION)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(org, None, "the context ends with the transaction");
}
