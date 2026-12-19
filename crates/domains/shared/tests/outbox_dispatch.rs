//! The outbox dispatcher (04 §8.0.6, CR-9; decided 18 Dec 2026) against real
//! PostgreSQL with the real roles: one due event at a time, delivered to
//! every consumer registered for its type and version, then published,
//! retried with backoff, or dead-lettered.
//!
//! The consumers here are fakes that count their calls. Needs
//! `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_dispatch_test`. The
//! dispatcher takes the oldest due event of any organization, so the tests
//! take turns (`TURN`).

use std::sync::atomic::{AtomicU32, Ordering};

use scanpay_shared::db::outbox::{Consumer, Dispatched, dispatch_one};
use scanpay_tx::{ConsumeError, ConsumerFuture, OutboxEvent, testing};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::{Mutex, MutexGuard, OnceCell};
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();
static TURN: Mutex<()> = Mutex::const_new(());

static OK_CALLS: AtomicU32 = AtomicU32::new(0);
static ALSO_CALLS: AtomicU32 = AtomicU32::new(0);
static OTHER_CALLS: AtomicU32 = AtomicU32::new(0);

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_dispatch_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn turn() -> MutexGuard<'static, ()> {
    let guard = TURN.lock().await;
    sqlx::query(
        "UPDATE shared.outbox_events SET published_at = clock_timestamp() \
         WHERE published_at IS NULL",
    )
    .execute(&mut superuser().await)
    .await
    .unwrap();
    for calls in [&OK_CALLS, &ALSO_CALLS, &OTHER_CALLS] {
        calls.store(0, Ordering::SeqCst);
    }
    guard
}

async fn pool() -> PgPool {
    testing::worker_pool(&options().await, 3).await
}

fn id(n: u32) -> Uuid {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

async fn insert(n: u32, event_type: &str, version: i32) -> Uuid {
    let event = id(0x0400_0000 + n);
    sqlx::query(
        "INSERT INTO shared.outbox_events \
         (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
          aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload) \
         VALUES ($1, $2, $3, 'shared', $4, 'test', $4, 1, clock_timestamp(), 'req-1', 'system', '{}')",
    )
    .bind(event)
    .bind(event_type)
    .bind(version)
    .bind(id(n))
    .execute(&mut superuser().await)
    .await
    .unwrap();
    event
}

/// (published, attempts, last_error, scheduled in the future, dead-lettered)
async fn delivery(event: Uuid) -> (bool, i32, Option<String>, bool, bool) {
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

fn ok<'a>(_: &'a PgPool, _: &'a OutboxEvent) -> ConsumerFuture<'a> {
    OK_CALLS.fetch_add(1, Ordering::SeqCst);
    Box::pin(async { Ok(()) })
}

fn also<'a>(_: &'a PgPool, _: &'a OutboxEvent) -> ConsumerFuture<'a> {
    ALSO_CALLS.fetch_add(1, Ordering::SeqCst);
    Box::pin(async { Ok(()) })
}

fn other<'a>(_: &'a PgPool, _: &'a OutboxEvent) -> ConsumerFuture<'a> {
    OTHER_CALLS.fetch_add(1, Ordering::SeqCst);
    Box::pin(async { Ok(()) })
}

fn busy<'a>(_: &'a PgPool, _: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async { Err(ConsumeError::Retryable("40001".into())) })
}

fn malformed<'a>(_: &'a PgPool, _: &'a OutboxEvent) -> ConsumerFuture<'a> {
    Box::pin(async { Err(ConsumeError::Malformed) })
}

const fn consumer(
    event_type: &'static str,
    name: &'static str,
    consume: for<'a> fn(&'a PgPool, &'a OutboxEvent) -> ConsumerFuture<'a>,
) -> Consumer {
    Consumer {
        event_type,
        event_version: 1,
        name,
        consume,
    }
}

#[tokio::test]
async fn nothing_due_dispatches_nothing() {
    let _turn = turn().await;
    assert_eq!(dispatch_one(&pool().await, &[]).await.unwrap(), None);
}

#[tokio::test]
async fn an_event_with_no_consumer_is_published() {
    let _turn = turn().await;
    let event = insert(1, "test.unheard", 1).await;
    let dispatched = dispatch_one(&pool().await, &[consumer("test.other", "o", other)])
        .await
        .unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::Published {
            event_id: event,
            consumers: 0
        })
    );
    assert_eq!(delivery(event).await, (true, 1, None, false, false));
    assert_eq!(OTHER_CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn every_consumer_of_the_type_runs_then_the_event_is_published() {
    let _turn = turn().await;
    let event = insert(2, "test.heard", 1).await;
    let consumers = [
        consumer("test.heard", "a", ok),
        consumer("test.heard", "b", also),
        consumer("test.other", "c", other),
    ];
    let dispatched = dispatch_one(&pool().await, &consumers).await.unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::Published {
            event_id: event,
            consumers: 2
        })
    );
    assert_eq!(
        [&OK_CALLS, &ALSO_CALLS, &OTHER_CALLS].map(|c| c.load(Ordering::SeqCst)),
        [1, 1, 0]
    );
}

#[tokio::test]
async fn a_consumer_of_another_version_is_not_called() {
    let _turn = turn().await;
    let event = insert(3, "test.heard", 2).await;
    let dispatched = dispatch_one(&pool().await, &[consumer("test.heard", "a", ok)])
        .await
        .unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::Published {
            event_id: event,
            consumers: 0
        })
    );
    assert_eq!(OK_CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_retryable_failure_schedules_the_next_attempt() {
    let _turn = turn().await;
    let event = insert(4, "test.heard", 1).await;
    let dispatched = dispatch_one(
        &pool().await,
        &[
            consumer("test.heard", "a", ok),
            consumer("test.heard", "b", busy),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::Retrying {
            event_id: event,
            attempt: 1
        })
    );
    assert_eq!(
        delivery(event).await,
        (false, 1, Some("40001".into()), true, false)
    );
}

#[tokio::test]
async fn the_tenth_failed_attempt_dead_letters() {
    let _turn = turn().await;
    let event = insert(5, "test.heard", 1).await;
    sqlx::query("UPDATE shared.outbox_events SET attempts = 9 WHERE event_id = $1")
        .bind(event)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let dispatched = dispatch_one(&pool().await, &[consumer("test.heard", "b", busy)])
        .await
        .unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::DeadLettered { event_id: event })
    );
    assert_eq!(
        delivery(event).await,
        (false, 10, Some("40001".into()), false, true)
    );
}

#[tokio::test]
async fn a_malformed_event_is_dead_lettered_at_once() {
    let _turn = turn().await;
    let event = insert(6, "test.heard", 1).await;
    let dispatched = dispatch_one(&pool().await, &[consumer("test.heard", "m", malformed)])
        .await
        .unwrap();
    assert_eq!(
        dispatched,
        Some(Dispatched::DeadLettered { event_id: event })
    );
    assert_eq!(
        delivery(event).await,
        (false, 1, Some("malformed_event".into()), false, true)
    );
}
