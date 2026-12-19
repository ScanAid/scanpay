//! `DispatchTx` against real PostgreSQL with the real roles: the dispatcher
//! claims one due outbox event at a time as `shared_dispatcher` (ADR-017 A3)
//! and records its delivery (04 §8.0.6, CR-9; decided 18 Dec 2026).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_dispatch_tx_test`. A claim
//! takes the oldest due event of any organization, so the tests take turns:
//! each holds `TURN` and starts by publishing whatever an earlier test left.

use std::time::Duration;

use scanpay_tx::{DispatchTx, testing};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::{Mutex, MutexGuard, OnceCell};
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();
static TURN: Mutex<()> = Mutex::const_new(());

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_dispatch_tx_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

/// Waits for this test's turn, with no event left pending.
async fn turn() -> MutexGuard<'static, ()> {
    let guard = TURN.lock().await;
    sqlx::query(
        "UPDATE shared.outbox_events SET published_at = clock_timestamp() \
         WHERE published_at IS NULL",
    )
    .execute(&mut superuser().await)
    .await
    .unwrap();
    guard
}

async fn pool() -> PgPool {
    testing::worker_pool(&options().await, 3).await
}

fn id(n: u32) -> Uuid {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

/// Inserts an event as its producer would, `age_ms` milliseconds old.
async fn insert(n: u32, aggregate: Uuid, version: i64, age_ms: i64) -> Uuid {
    let event = id(0x0400_0000 + n);
    sqlx::query(
        "INSERT INTO shared.outbox_events \
         (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
          aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload) \
         VALUES ($1, 'test.happened', 1, 'shared', $2, 'test', $2, $3, \
                 clock_timestamp() - make_interval(secs => $4::double precision / 1000), \
                 'req-dispatch', 'system', jsonb_build_object('n', $5::int))",
    )
    .bind(event)
    .bind(aggregate)
    .bind(version)
    .bind(age_ms)
    .bind(n as i32)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    event
}

type Delivery = (Option<bool>, i32, Option<String>, bool, bool);

/// (published, attempts, last_error, scheduled in the future, dead-lettered)
async fn delivery(event: Uuid) -> Delivery {
    sqlx::query_as(
        "SELECT published_at IS NOT NULL, attempts, last_error, \
                coalesce(next_attempt_at > clock_timestamp(), false), dead_lettered_at IS NOT NULL \
         FROM shared.outbox_events WHERE event_id = $1",
    )
    .bind(event)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn nothing_due_claims_nothing() {
    let _turn = turn().await;
    assert!(
        DispatchTx::claim_next(&pool().await)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_oldest_due_event_of_any_organization_is_claimed_whole() {
    let _turn = turn().await;
    let newer = insert(1, id(1), 1, 1_000).await;
    let older = insert(2, id(2), 1, 2_000).await;
    let pool = pool().await;
    let claim = DispatchTx::claim_next(&pool).await.unwrap().unwrap();
    let event = claim.event();
    assert_eq!(event.event_id, older);
    assert_eq!(
        (
            event.event_type.as_str(),
            event.event_version,
            event.producer.as_str(),
            event.organization_id.map(|o| o.as_uuid()),
            event.aggregate_type.as_str(),
            event.aggregate_id,
            event.aggregate_version,
            event.correlation_id.as_str(),
            event.attempts,
        ),
        (
            "test.happened",
            1,
            "shared",
            Some(id(2)),
            "test",
            id(2),
            1,
            "req-dispatch",
            0
        )
    );
    assert_eq!(event.payload["n"], 2);
    claim.published().await.unwrap();
    let next = DispatchTx::claim_next(&pool).await.unwrap().unwrap();
    assert_eq!(next.event().event_id, newer);
}

#[tokio::test]
async fn a_claimed_event_is_skipped_by_a_second_dispatcher() {
    let _turn = turn().await;
    let first = insert(3, id(3), 1, 2_000).await;
    let second = insert(4, id(4), 1, 1_000).await;
    let pool = pool().await;
    let a = DispatchTx::claim_next(&pool).await.unwrap().unwrap();
    let b = DispatchTx::claim_next(&pool).await.unwrap().unwrap();
    assert_eq!((a.event().event_id, b.event().event_id), (first, second));
}

#[tokio::test]
async fn an_event_waits_for_its_next_attempt_and_for_earlier_versions_of_its_aggregate() {
    let _turn = turn().await;
    let pool = pool().await;
    let v1 = insert(5, id(5), 1, 2_000).await;
    let v2 = insert(6, id(5), 2, 1_000).await;
    DispatchTx::claim_next(&pool)
        .await
        .unwrap()
        .unwrap()
        .retry_in(Duration::from_secs(60), "40001")
        .await
        .unwrap();
    assert!(
        DispatchTx::claim_next(&pool).await.unwrap().is_none(),
        "v1 isn't due, and v2 waits for it"
    );
    assert_eq!(delivery(v2).await, (Some(false), 0, None, false, false));

    sqlx::query(
        "UPDATE shared.outbox_events SET dead_lettered_at = clock_timestamp() WHERE event_id = $1",
    )
    .bind(v1)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        DispatchTx::claim_next(&pool).await.unwrap().is_none(),
        "a dead-lettered earlier version still holds the later ones back"
    );
}

#[tokio::test]
async fn a_retry_counts_the_attempt_and_schedules_the_next() {
    let _turn = turn().await;
    let event = insert(7, id(7), 1, 1_000).await;
    DispatchTx::claim_next(&pool().await)
        .await
        .unwrap()
        .unwrap()
        .retry_in(Duration::from_secs(30), "40P01")
        .await
        .unwrap();
    assert_eq!(
        delivery(event).await,
        (Some(false), 1, Some("40P01".into()), true, false)
    );
}

#[tokio::test]
async fn a_dead_letter_counts_the_attempt_and_is_never_claimed_again() {
    let _turn = turn().await;
    let event = insert(8, id(8), 1, 1_000).await;
    let pool = pool().await;
    DispatchTx::claim_next(&pool)
        .await
        .unwrap()
        .unwrap()
        .dead_letter("malformed_event")
        .await
        .unwrap();
    assert_eq!(
        delivery(event).await,
        (Some(false), 1, Some("malformed_event".into()), false, true)
    );
    assert!(DispatchTx::claim_next(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn a_published_event_is_never_claimed_again_and_a_dropped_claim_is() {
    let _turn = turn().await;
    let event = insert(9, id(9), 1, 1_000).await;
    let pool = pool().await;
    drop(DispatchTx::claim_next(&pool).await.unwrap().unwrap());
    let again = DispatchTx::claim_next(&pool).await.unwrap().unwrap();
    assert_eq!(again.event().event_id, event, "a dropped claim rolls back");
    again.published().await.unwrap();
    assert_eq!(delivery(event).await, (Some(true), 1, None, false, false));
    assert!(DispatchTx::claim_next(&pool).await.unwrap().is_none());
}
