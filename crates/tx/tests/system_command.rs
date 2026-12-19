//! `CommandTx::run_system` against real PostgreSQL with the real roles:
//! commands with no signed-in user, run because an event happened
//! (Organization 0.4 §5.0: "system commands use the triggering event id as
//! key"; 05 §4 TX-7, TX-8, TX-9).
//!
//! The first is organization's founding membership. The handler here writes
//! only the access head: it stands in for organization's command, which has
//! its own tests in `scanpay-organization`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_system_command_test`. Each
//! test uses its own organization and event, so the tests run in parallel.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use scanpay_tx::{
    Audit, CommandError, CommandTx, Decision, Event, Fingerprint, Outcome, SystemCommand,
    domain::Organization, testing,
};
use scanpay_types::OrganizationId;
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_system_command_test"))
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

fn event(n: u32) -> Uuid {
    id(0x0400_0000 + n)
}

fn command(event_n: u32, body: &str) -> SystemCommand {
    SystemCommand::new(
        "activate_founding_membership",
        event(event_n),
        Fingerprint::new(1, body.as_bytes()),
        "req-system",
    )
}

/// Creates the organization's access head and decides to commit, counting
/// each run.
fn create_head(
    runs: Arc<AtomicU32>,
) -> impl for<'t> FnMut(&'t mut CommandTx<Organization>) -> scanpay_tx::HandlerFuture<'t> + Send {
    move |tx| {
        runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let org = tx.organization_id().as_uuid();
            tx.execute(
                sqlx::query(
                    "INSERT INTO organization.org_access_heads \
                     (organization_id, aggregate_version, created_at) \
                     VALUES ($1, 1, clock_timestamp())",
                )
                .bind(org),
            )
            .await?;
            Ok(Decision::Commit {
                result: json!({ "organization_id": org }),
                audit: Audit::new("activate_founding_membership", "organization", org),
                events: vec![Event::new(
                    "membership.activated",
                    1,
                    "org_access",
                    org,
                    1,
                    json!({ "test": true }),
                )],
            })
        })
    }
}

async fn heads(org: OrganizationId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM organization.org_access_heads WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_system_command_runs_as_organization_producer_with_no_user() {
    let pool = pool().await;
    let seen = Arc::new(std::sync::Mutex::new(None));
    let seen_in = Arc::clone(&seen);
    let completed =
        CommandTx::<Organization>::run_system(&pool, org(1), command(1, "a"), move |tx| {
            let seen = Arc::clone(&seen_in);
            Box::pin(async move {
                let role: String = tx
                    .fetch_scalar(sqlx::query_scalar("SELECT current_user::text"))
                    .await?;
                let context: String = tx
                    .fetch_scalar(sqlx::query_scalar(
                        "SELECT current_setting('app.organization_id', true) || '|' || \
                     coalesce(current_setting('app.user_id', true), '')",
                    ))
                    .await?;
                *seen.lock().unwrap() = Some((role, context, tx.user_id()));
                Ok(Decision::Refuse { code: "test_only" })
            })
        })
        .await
        .unwrap();
    assert_eq!(completed.outcome, Outcome::Refused("test_only".into()));
    let (role, context, user) = seen.lock().unwrap().clone().unwrap();
    assert_eq!(role, "organization_producer");
    assert_eq!(context, format!("{}|", org(1)));
    assert_eq!(user, None);
}

#[tokio::test]
async fn the_triggering_event_is_the_key_so_a_redelivery_replays() {
    let pool = pool().await;
    let runs = Arc::new(AtomicU32::new(0));
    let first = CommandTx::run_system(&pool, org(2), command(2, "a"), create_head(runs.clone()))
        .await
        .unwrap();
    let again = CommandTx::run_system(&pool, org(2), command(2, "a"), create_head(runs.clone()))
        .await
        .unwrap();
    assert!(!first.replayed);
    assert!(again.replayed);
    assert_eq!(first.outcome, again.outcome);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the handler ran once");
    assert_eq!(heads(org(2)).await, 1);
}

#[tokio::test]
async fn the_same_event_with_a_different_request_is_an_idempotency_conflict() {
    let pool = pool().await;
    let runs = Arc::new(AtomicU32::new(0));
    CommandTx::run_system(&pool, org(3), command(3, "a"), create_head(runs.clone()))
        .await
        .unwrap();
    let conflict =
        CommandTx::run_system(&pool, org(3), command(3, "b"), create_head(runs.clone())).await;
    assert!(
        matches!(conflict, Err(CommandError::IdempotencyConflict)),
        "{conflict:?}"
    );
}

#[tokio::test]
async fn a_refusal_rolls_back_the_work_and_is_stored() {
    /// Writes, then refuses.
    fn refuse(tx: &mut CommandTx<Organization>) -> scanpay_tx::HandlerFuture<'_> {
        Box::pin(async move {
            tx.execute(
                sqlx::query(
                    "INSERT INTO organization.org_access_heads \
                     (organization_id, aggregate_version, created_at) \
                     VALUES ($1, 0, clock_timestamp())",
                )
                .bind(tx.organization_id().as_uuid()),
            )
            .await?;
            Ok(Decision::Refuse {
                code: "already_founded",
            })
        })
    }
    let pool = pool().await;
    let first = CommandTx::run_system(&pool, org(4), command(4, "a"), refuse)
        .await
        .unwrap();
    let again = CommandTx::run_system(&pool, org(4), command(4, "a"), refuse)
        .await
        .unwrap();
    assert_eq!(first.outcome, Outcome::Refused("already_founded".into()));
    assert!(again.replayed);
    assert_eq!(again.outcome, first.outcome);
    assert_eq!(heads(org(4)).await, 0, "rolled back to the savepoint");
}

#[tokio::test]
async fn the_audit_record_and_event_name_the_system_and_the_triggering_event() {
    let pool = pool().await;
    CommandTx::run_system(
        &pool,
        org(5),
        command(5, "a"),
        create_head(Arc::new(AtomicU32::new(0))),
    )
    .await
    .unwrap();
    let mut su = superuser().await;
    let audit: (String, String, Option<Uuid>, Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT producer, actor_kind, actor_ref, session_ref, action, correlation_id \
         FROM shared.audit_records WHERE organization_id = $1",
    )
    .bind(org(5).as_uuid())
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(
        audit,
        (
            "organization".into(),
            "system".into(),
            None,
            None,
            "activate_founding_membership".into(),
            "req-system".into()
        )
    );
    let envelope: (String, String, Option<Uuid>, Option<Uuid>, String, i64) = sqlx::query_as(
        "SELECT producer, actor_kind, actor_ref, causation_id, aggregate_type, aggregate_version \
         FROM shared.outbox_events WHERE organization_id = $1",
    )
    .bind(org(5).as_uuid())
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(
        envelope,
        (
            "organization".into(),
            "system".into(),
            None,
            Some(event(5)),
            "org_access".into(),
            1
        )
    );
    let key: (Option<Uuid>, Uuid, String) = sqlx::query_as(
        "SELECT actor_user_id, key, outcome FROM organization.command_keys \
         WHERE organization_id = $1",
    )
    .bind(org(5).as_uuid())
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(key, (None, event(5), "succeeded".into()));
}
