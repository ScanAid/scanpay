//! Authentication and `CommandTx` against real PostgreSQL with the real roles
//! (05 §4: TX-2, TX-5, TX-6, TX-7, TX-8, TX-9; 04 §8.0.9).
//!
//! This first slice covers commands that run before an organization exists
//! (`create_organization`; decided 17 Dec 2026). The handler here writes
//! `shared.organizations` directly: it stands in for the shared domain's
//! command, which has its own tests in `scanpay-shared`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_command_tx_test`. Each test
//! seeds its own user, so the tests can run in parallel.

use std::sync::atomic::{AtomicU32, Ordering};

use scanpay_tx::{
    AccessToken, Audit, Command, CommandError, CommandTx, Decision, Event, Fingerprint, Outcome,
    authenticate, domain::Shared, testing,
};
use scanpay_types::IdempotencyKey;
use serde_json::json;
use sqlx::{Connection, Executor, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

/// Audit inserts with this action fail, so `tx_08` can prove the rollback.
const FAILING_AUDIT: &str = "
CREATE FUNCTION public.fail_audit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.action = 'fail_audit' THEN
        RAISE EXCEPTION 'audit insert failed on purpose';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER fail_audit BEFORE INSERT ON shared.audit_records
    FOR EACH ROW EXECUTE FUNCTION public.fail_audit();
";

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| async {
            let options = testing::database("scanpay_command_tx_test").await;
            let mut conn = PgConnection::connect_with(&options).await.unwrap();
            conn.execute(sqlx::raw_sql(FAILING_AUDIT)).await.unwrap();
            options
        })
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool(max: u32) -> PgPool {
    testing::app_pool(&options().await, max).await
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn command(key_n: u32, body: &str) -> Command {
    Command::new(
        "create_organization",
        key(key_n),
        Fingerprint::new(1, body.as_bytes()),
        "req-test",
    )
}

/// Creates the organization the handle was opened for.
async fn create_org(
    tx: &mut CommandTx<Shared>,
    action: &'static str,
) -> Result<Decision, sqlx::Error> {
    let org = tx.organization_id().as_uuid();
    tx.execute(
        sqlx::query(
            "INSERT INTO shared.organizations \
             (id, legal_name, status, created_by_user_id, created_at, version) \
             VALUES ($1, 'Test Traders', 'active', $2, clock_timestamp(), 1)",
        )
        .bind(org)
        .bind(tx.user_id()),
    )
    .await?;
    Ok(Decision::Commit {
        result: json!({ "organization_id": org }),
        audit: Audit::new(action, "organization", org),
        events: vec![Event::new(
            "organization.created",
            1,
            "organization",
            org,
            1,
            json!({ "organization_id": org, "founding_user_id": tx.user_id() }),
        )],
    })
}

async fn count(sql: &'static str, user: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(user)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

async fn organizations_of(user: Uuid) -> i64 {
    count(
        "SELECT count(*) FROM shared.organizations WHERE created_by_user_id = $1",
        user,
    )
    .await
}

async fn audits_of(user: Uuid) -> i64 {
    count(
        "SELECT count(*) FROM shared.audit_records WHERE actor_ref = $1",
        user,
    )
    .await
}

async fn events_of(user: Uuid) -> i64 {
    count(
        "SELECT count(*) FROM shared.outbox_events WHERE actor_ref = $1",
        user,
    )
    .await
}

async fn keys_of(user: Uuid) -> i64 {
    count(
        "SELECT count(*) FROM shared.command_keys WHERE user_id = $1",
        user,
    )
    .await
}

async fn set_status(user: Uuid, status: &str) {
    sqlx::query("UPDATE shared.users SET status = $2 WHERE id = $1")
        .bind(user)
        .bind(status)
        .execute(&mut superuser().await)
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Authentication (TX-2 step 1): server-side records only.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_live_access_token_resolves_to_its_user_and_session() {
    let seeded = testing::seed_user(&options().await, 1).await;
    let signed_in = authenticate(&pool(1).await, &seeded.token)
        .await
        .unwrap()
        .expect("a live session authenticates");
    assert_eq!(signed_in.user_id(), seeded.user_id);
    assert_eq!(signed_in.session_id(), seeded.session_id);
    assert!(
        signed_in.organization().is_none(),
        "no organization until select_organization (R-01)"
    );
}

#[tokio::test]
async fn unknown_expired_and_held_users_tokens_do_not_authenticate() {
    let pool = pool(1).await;
    let unknown: AccessToken = "unknown-token-unknown-token-unknown-000".parse().unwrap();
    assert!(authenticate(&pool, &unknown).await.unwrap().is_none());

    let expired = testing::seed_user(&options().await, 2).await;
    sqlx::query(
        "UPDATE shared.user_sessions SET access_expires_at = clock_timestamp() WHERE id = $1",
    )
    .bind(expired.session_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(authenticate(&pool, &expired.token).await.unwrap().is_none());

    let held = testing::seed_user(&options().await, 3).await;
    set_status(held.user_id, "held").await;
    assert!(authenticate(&pool, &held.token).await.unwrap().is_none());
}

#[test]
fn an_access_token_never_appears_in_debug_output() {
    let token: AccessToken = "secret-token-secret-token-secret-token-1".parse().unwrap();
    assert!(!format!("{token:?}").contains("secret"));
}

#[test]
fn malformed_access_tokens_are_refused_at_the_edge() {
    for bad in [
        "",
        "short",
        "has spaces in it, has spaces in it, has spaces",
        &"a".repeat(129),
    ] {
        assert!(bad.parse::<AccessToken>().is_err(), "{bad:?}");
    }
}

// ---------------------------------------------------------------------------
// CommandTx before an organization exists.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_command_runs_as_shared_producer_with_a_server_generated_organization() {
    let seeded = testing::seed_user(&options().await, 10).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let completed = CommandTx::run_before_organization(
        &pool,
        &signed_in,
        command(10, "a"),
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let role: String = tx
                    .fetch_scalar(sqlx::query_scalar("SELECT current_user::text"))
                    .await?;
                assert_eq!(role, "shared_producer");
                create_org(tx, "create_organization").await
            })
        },
    )
    .await
    .unwrap();
    assert!(!completed.replayed);
    let Outcome::Succeeded(result) = completed.outcome else {
        panic!("expected success")
    };
    assert!(result["organization_id"].is_string());
    assert_eq!(organizations_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn shr_05_replay_returns_the_original_result_without_running_again() {
    let seeded = testing::seed_user(&options().await, 11).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let runs = AtomicU32::new(0);
    let mut outcomes = Vec::new();
    for _ in 0..2 {
        let completed = CommandTx::run_before_organization(
            &pool,
            &signed_in,
            command(11, "a"),
            |tx: &mut CommandTx<Shared>| {
                runs.fetch_add(1, Ordering::SeqCst);
                Box::pin(create_org(tx, "create_organization"))
            },
        )
        .await
        .unwrap();
        outcomes.push(completed);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the handler ran once");
    assert!(!outcomes[0].replayed && outcomes[1].replayed);
    assert_eq!(outcomes[0].outcome, outcomes[1].outcome);
    assert_eq!(organizations_of(seeded.user_id).await, 1);
    assert_eq!(audits_of(seeded.user_id).await, 1);
    assert_eq!(events_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn shr_06_a_business_refusal_is_stored_and_replayed() {
    let seeded = testing::seed_user(&options().await, 12).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let runs = AtomicU32::new(0);
    for _ in 0..2 {
        let completed = CommandTx::run_before_organization(
            &pool,
            &signed_in,
            command(12, "a"),
            |tx: &mut CommandTx<Shared>| {
                runs.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    // Work done before the refusal is rolled back to the savepoint.
                    create_org(tx, "create_organization").await?;
                    Ok(Decision::Refuse {
                        code: "example_refusal",
                    })
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(
            completed.outcome,
            Outcome::Refused("example_refusal".into())
        );
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the refusal was replayed");
    assert_eq!(organizations_of(seeded.user_id).await, 0);
    assert_eq!(keys_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn the_same_key_with_a_different_request_is_an_idempotency_conflict() {
    let seeded = testing::seed_user(&options().await, 13).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    CommandTx::run_before_organization(&pool, &signed_in, command(13, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap();
    let err = CommandTx::run_before_organization(&pool, &signed_in, command(13, "b"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::IdempotencyConflict), "{err:?}");
    assert_eq!(organizations_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn another_users_identical_key_is_a_separate_command() {
    let a = testing::seed_user(&options().await, 14).await;
    let b = testing::seed_user(&options().await, 15).await;
    let pool = pool(1).await;
    for seeded in [&a, &b] {
        let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
        let completed =
            CommandTx::run_before_organization(&pool, &signed_in, command(14, "a"), |tx| {
                Box::pin(create_org(tx, "create_organization"))
            })
            .await
            .unwrap();
        assert!(!completed.replayed);
    }
}

#[tokio::test]
async fn shr_04_concurrent_duplicates_run_once() {
    let seeded = testing::seed_user(&options().await, 16).await;
    let pool = pool(2).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let runs = AtomicU32::new(0);
    let run = || {
        CommandTx::run_before_organization(&pool, &signed_in, command(16, "a"), |tx| {
            runs.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                // Hold the key long enough for the other to queue behind it.
                tx.execute(sqlx::query("SELECT pg_sleep(0.3)")).await?;
                create_org(tx, "create_organization").await
            })
        })
    };
    let (first, second) = tokio::join!(run(), run());
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(runs.load(Ordering::SeqCst), 1, "exactly one execution");
    assert_ne!(first.replayed, second.replayed);
    assert_eq!(first.outcome, second.outcome);
    assert_eq!(organizations_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn tx_08_an_audit_failure_rolls_back_the_business_change_and_the_key() {
    let seeded = testing::seed_user(&options().await, 17).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let err = CommandTx::run_before_organization(&pool, &signed_in, command(17, "a"), |tx| {
        Box::pin(create_org(tx, "fail_audit"))
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Database(_)), "{err:?}");
    assert_eq!(organizations_of(seeded.user_id).await, 0);
    assert_eq!(events_of(seeded.user_id).await, 0);
    assert_eq!(keys_of(seeded.user_id).await, 0, "a retry runs afresh");

    let completed = CommandTx::run_before_organization(&pool, &signed_in, command(17, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap();
    assert!(!completed.replayed);
}

#[tokio::test]
async fn shr_07_an_outbox_failure_leaves_no_business_audit_or_key_rows() {
    let seeded = testing::seed_user(&options().await, 18).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let err = CommandTx::run_before_organization(&pool, &signed_in, command(18, "a"), |tx| {
        Box::pin(async move {
            let Decision::Commit { result, audit, .. } =
                create_org(tx, "create_organization").await?
            else {
                unreachable!()
            };
            // event_version 0 breaks the outbox CHECK.
            let bad = Event::new(
                "organization.created",
                0,
                "organization",
                Uuid::now_v7(),
                1,
                json!({}),
            );
            Ok(Decision::Commit {
                result,
                audit,
                events: vec![bad],
            })
        })
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Database(_)), "{err:?}");
    assert_eq!(organizations_of(seeded.user_id).await, 0);
    assert_eq!(audits_of(seeded.user_id).await, 0);
    assert_eq!(keys_of(seeded.user_id).await, 0);
}

#[tokio::test]
async fn tx_11_a_serialization_failure_is_retried_with_one_effect() {
    let seeded = testing::seed_user(&options().await, 19).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    let runs = AtomicU32::new(0);
    let completed = CommandTx::run_before_organization(&pool, &signed_in, command(19, "a"), |tx| {
        let first_attempt = runs.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            let decision = create_org(tx, "create_organization").await?;
            if first_attempt {
                tx.execute(sqlx::query(
                    "DO $$ BEGIN RAISE EXCEPTION 'forced' USING ERRCODE = '40001'; END $$",
                ))
                .await?;
            }
            Ok(decision)
        })
    })
    .await
    .unwrap();
    assert!(!completed.replayed);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "retried once");
    assert_eq!(organizations_of(seeded.user_id).await, 1);
    assert_eq!(audits_of(seeded.user_id).await, 1);
    assert_eq!(events_of(seeded.user_id).await, 1);
    assert_eq!(keys_of(seeded.user_id).await, 1);
}

#[tokio::test]
async fn a_user_held_after_sign_in_is_refused_and_the_refusal_is_not_stored() {
    let seeded = testing::seed_user(&options().await, 20).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    set_status(seeded.user_id, "held").await;
    let err = CommandTx::run_before_organization(&pool, &signed_in, command(20, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Refused("user_held")), "{err:?}");
    assert_eq!(
        keys_of(seeded.user_id).await,
        0,
        "access is checked again on retry"
    );

    set_status(seeded.user_id, "active").await;
    CommandTx::run_before_organization(&pool, &signed_in, command(20, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .expect("the same key runs once the hold is lifted");
}

#[tokio::test]
async fn shr_19_the_event_and_audit_record_carry_the_full_envelope() {
    let seeded = testing::seed_user(&options().await, 21).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    CommandTx::run_before_organization(&pool, &signed_in, command(21, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap();

    let mut conn = superuser().await;
    let missing: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events e \
         JOIN shared.command_keys k ON k.id = e.causation_id \
         WHERE e.actor_ref = $1 AND e.event_id IS NOT NULL AND e.event_type = 'organization.created' \
           AND e.event_version = 1 AND e.producer = 'shared' \
           AND e.organization_id = (e.payload ->> 'organization_id')::uuid \
           AND e.aggregate_type = 'organization' AND e.aggregate_id = e.organization_id \
           AND e.aggregate_version = 1 AND e.occurred_at IS NOT NULL \
           AND e.correlation_id = 'req-test' AND e.actor_kind = 'user'",
    )
    .bind(seeded.user_id)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        missing, 1,
        "all 13 envelope fields, caused by the command key"
    );

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE actor_ref = $1 AND actor_kind = 'user' AND session_ref = $2 AND producer = 'shared' \
           AND action = 'create_organization' AND target_type = 'organization' \
           AND target_id = organization_id AND outcome = 'succeeded' AND refusal_code IS NULL \
           AND correlation_id = 'req-test'",
    )
    .bind(seeded.user_id)
    .bind(seeded.session_id)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn tx_05_a_command_leaves_its_connection_with_no_role_or_context() {
    let seeded = testing::seed_user(&options().await, 22).await;
    let pool = pool(1).await;
    let signed_in = authenticate(&pool, &seeded.token).await.unwrap().unwrap();
    CommandTx::run_before_organization(&pool, &signed_in, command(22, "a"), |tx| {
        Box::pin(create_org(tx, "create_organization"))
    })
    .await
    .unwrap();
    let (user, org, person): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT current_user::text, \
         nullif(current_setting('app.organization_id', true), ''), \
         nullif(current_setting('app.user_id', true), '')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((user.as_str(), org, person), ("scanpay_app", None, None));
}

/// HTTP handlers must be `Send` (axum), so the runner's future must be too,
/// whatever the command does. Checked by the compiler; nothing runs.
#[test]
fn the_runner_future_is_send() {
    fn is_send<T: Send>(_: &T) {}
    let _probe = |pool: &PgPool, signed_in: &scanpay_tx::SignedIn| {
        let future = CommandTx::run_before_organization(pool, signed_in, command(99, "a"), |tx| {
            Box::pin(create_org(tx, "create_organization"))
        });
        is_send(&future);
    };
}
