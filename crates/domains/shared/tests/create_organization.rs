//! `create_organization` (04 §8.0.4) against real PostgreSQL with the real
//! roles: `shr_21`, replay, and the `user_held` refusal.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_create_org_test`.

use scanpay_shared::{db, domain::NewOrganization};
use scanpay_tx::{CommandError, Outcome, authenticate, testing};
use scanpay_types::IdempotencyKey;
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

fn request(legal_name: &str) -> NewOrganization {
    NewOrganization::parse(legal_name, Some("Kabwe Corner Shop")).unwrap()
}

fn organization_id(outcome: &Outcome) -> Uuid {
    let Outcome::Succeeded(result) = outcome else {
        panic!("expected success, got {outcome:?}")
    };
    result["organization_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn create_organization_creates_an_active_organization_founded_by_the_user() {
    let seeded = testing::seed_user(&options().await, 1).await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let completed = db::create_organization(
        &pool,
        &signed_in,
        key(1),
        "req-1",
        &request("Kabwe Traders Ltd"),
    )
    .await
    .unwrap();
    let org = organization_id(&completed.outcome);

    let (legal, trading, status, founder, version): (String, Option<String>, String, Uuid, i64) =
        sqlx::query_as(
            "SELECT legal_name, trading_name, status, created_by_user_id, version \
             FROM shared.organizations WHERE id = $1",
        )
        .bind(org)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        (
            legal.as_str(),
            trading.as_deref(),
            status.as_str(),
            founder,
            version
        ),
        (
            "Kabwe Traders Ltd",
            Some("Kabwe Corner Shop"),
            "active",
            seeded.user_id,
            1
        )
    );
}

#[tokio::test]
async fn shr_21_organization_created_event_names_the_founder() {
    let seeded = testing::seed_user(&options().await, 2).await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let completed = db::create_organization(
        &pool,
        &signed_in,
        key(2),
        "req-2",
        &request("Lusaka Hardware"),
    )
    .await
    .unwrap();
    let org = organization_id(&completed.outcome);

    let payload: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM shared.outbox_events \
         WHERE event_type = 'organization.created' AND aggregate_id = $1 AND organization_id = $1",
    )
    .bind(org)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "organization_id": org,
            "founding_user_id": seeded.user_id,
            "product": "retail",
        })
    );
}

#[tokio::test]
async fn a_retry_returns_the_same_organization_and_a_changed_request_conflicts() {
    let seeded = testing::seed_user(&options().await, 3).await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let first =
        db::create_organization(&pool, &signed_in, key(3), "req-3", &request("Ndola Fresh"))
            .await
            .unwrap();
    let again =
        db::create_organization(&pool, &signed_in, key(3), "req-3b", &request("Ndola Fresh"))
            .await
            .unwrap();
    assert!(again.replayed);
    assert_eq!(
        organization_id(&first.outcome),
        organization_id(&again.outcome)
    );

    let err = db::create_organization(
        &pool,
        &signed_in,
        key(3),
        "req-3c",
        &request("Ndola Fresh Ltd"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::IdempotencyConflict), "{err:?}");
}

#[tokio::test]
async fn a_held_user_is_refused_user_held() {
    let seeded = testing::seed_user(&options().await, 4).await;
    let pool = pool().await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
        .bind(seeded.user_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let err = db::create_organization(&pool, &signed_in, key(4), "req-4", &request("Kitwe Motors"))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Refused("user_held")), "{err:?}");
}
