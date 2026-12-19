//! POS authorization against real PostgreSQL with the real roles (05 §4
//! TX-2 step 1, TX-5; 04 §8.0.1): `authenticate_cashier` resolves a cashier
//! token to its live session, and `CommandTx::run_pos` and
//! `ReadTx::begin_pos` check, inside the transaction, that the cashier
//! session is still live on an active device, then the membership and the
//! permission, as for every member command.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_pos_command_test`. Each test
//! seeds its own users, organization, till and device.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome,
    ReadTx, authenticate_cashier,
    domain::Retail,
    testing::{self, SeededCashier, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_pos_command_test"))
        .await
        .clone()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

/// An organization founded by `owner`, a till and a terminal for it.
async fn shop(owner: &SeededUser, n: u8) -> (OrganizationId, Uuid, Uuid) {
    let options = options().await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let device = testing::seed_device(&options, org, till, &[n; 8]).await;
    (org, till, device)
}

async fn cashier_on(user: &SeededUser, org: OrganizationId, device: Uuid) -> SeededCashier {
    testing::seed_cashier_session(&options().await, user, org, device).await
}

async fn signed_in(pool: &PgPool, seeded: &SeededCashier) -> Cashier {
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .expect("a live cashier session")
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

async fn run(
    pool: &PgPool,
    cashier: &Cashier,
    permission: &'static str,
    n: u32,
) -> Result<Completed, CommandError> {
    let command = Command::new("test_pos", key(n), Fingerprint::new(1, b"pos"), "req-pos");
    CommandTx::<Retail>::run_pos(
        pool,
        cashier,
        permission,
        command,
        |_tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                Ok(Decision::Commit {
                    result: json!({ "ok": true }),
                    audit: Audit::new("test_pos", "till", Uuid::nil()),
                    events: vec![],
                })
            })
        },
    )
    .await
}

fn refused(result: Result<Completed, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_live_cashier_runs_a_pos_command_recorded_with_device_and_session() {
    let pool = pool().await;
    let owner = user(1).await;
    let (org, till, device) = shop(&owner, 1).await;
    let seeded = cashier_on(&owner, org, device).await;

    let cashier = signed_in(&pool, &seeded).await;
    assert_eq!(cashier.cashier_session_id(), seeded.cashier_session_id);
    assert_eq!(
        (
            cashier.organization_id(),
            cashier.device_id(),
            cashier.till_id(),
            cashier.user_id()
        ),
        (org, device, till, owner.user_id)
    );

    let completed = run(&pool, &cashier, "till.operate", 1).await.unwrap();
    assert_eq!(completed.outcome, Outcome::Succeeded(json!({ "ok": true })));
    let again = run(&pool, &cashier, "till.operate", 1).await.unwrap();
    assert!(again.replayed, "keyed like every command");

    let (actor, session, device_ref): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT actor_ref, session_ref, device_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'test_pos'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (actor, session, device_ref),
        (owner.user_id, seeded.cashier_session_id, device)
    );
}

#[tokio::test]
async fn only_a_live_cashier_token_authenticates() {
    let pool = pool().await;
    let owner = user(2).await;
    let (org, _, device) = shop(&owner, 2).await;
    let seeded = cashier_on(&owner, org, device).await;

    assert!(
        authenticate_cashier(&pool, &owner.token)
            .await
            .unwrap()
            .is_none(),
        "a user's access token is not a cashier token"
    );
    // Idle for more than two hours: expired, and marked so. Backdated with
    // triggers off, since last_seen_at never moves back otherwise.
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE shared.cashier_sessions SET started_at = started_at - interval '3 hours', \
         last_seen_at = last_seen_at - interval '3 hours' WHERE id = $1",
    )
    .bind(seeded.cashier_session_id)
    .execute(&mut conn)
    .await
    .unwrap();
    assert!(
        authenticate_cashier(&pool, &seeded.token)
            .await
            .unwrap()
            .is_none()
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM shared.cashier_sessions WHERE id = $1")
            .bind(seeded.cashier_session_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(state, "expired");
}

#[tokio::test]
async fn tx05_a_session_ended_or_a_device_revoked_after_sign_in_is_refused_inside_the_command() {
    let pool = pool().await;
    let owner = user(3).await;
    let (org, _, device) = shop(&owner, 3).await;
    let seeded = cashier_on(&owner, org, device).await;
    let cashier = signed_in(&pool, &seeded).await;

    sqlx::query(
        "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
                 revoked_by_user_id = id, version = 2 WHERE id = $1",
    )
    .bind(device)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(run(&pool, &cashier, "till.operate", 2).await),
        "device_revoked"
    );

    sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'revoked', ended_at = clock_timestamp(), \
         ended_reason = 'device_revoked', version = 2 WHERE id = $1",
    )
    .bind(seeded.cashier_session_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(run(&pool, &cashier, "till.operate", 3).await),
        "session_not_active"
    );
    let keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM retail.command_keys WHERE organization_id = $1")
            .bind(org.as_uuid())
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(keys, 0, "an authorization refusal stores no key");
}

#[tokio::test]
async fn tx03_the_membership_and_permission_are_checked_for_every_pos_command() {
    let pool = pool().await;
    let owner = user(4).await;
    let viewer = user(5).await;
    let cashier_user = user(6).await;
    let (org, till, device) = shop(&owner, 4).await;
    let options = options().await;
    testing::seed_member(&options, org, viewer.user_id, "viewer", "active").await;
    testing::seed_member(&options, org, cashier_user.user_id, "cashier", "active").await;

    let viewing = signed_in(&pool, &cashier_on(&viewer, org, device).await).await;
    assert_eq!(
        refused(run(&pool, &viewing, "till.operate", 4).await),
        "not_permitted"
    );

    let other_device = testing::seed_device(&options, org, till, &[40; 8]).await;
    let cashier = signed_in(&pool, &cashier_on(&cashier_user, org, other_device).await).await;
    run(&pool, &cashier, "till.operate", 5).await.unwrap();
    testing::set_member_status(&options, org, cashier_user.user_id, "suspended").await;
    assert_eq!(
        refused(run(&pool, &cashier, "till.operate", 6).await),
        "membership_inactive"
    );

    let read = ReadTx::<Retail>::begin_pos(&pool, &cashier, None).await;
    assert!(matches!(
        read,
        Err(CommandError::Refused("membership_inactive"))
    ));
}

#[tokio::test]
async fn a_live_cashier_reads_through_begin_pos_in_their_organization() {
    let pool = pool().await;
    let owner = user(7).await;
    let (org, _, device) = shop(&owner, 7).await;
    let cashier = signed_in(&pool, &cashier_on(&owner, org, device).await).await;

    let mut read = ReadTx::<Retail>::begin_pos(&pool, &cashier, Some("till.operate"))
        .await
        .unwrap();
    let context: String = read
        .fetch_scalar(sqlx::query_scalar(
            "SELECT current_setting('app.organization_id')",
        ))
        .await
        .unwrap();
    assert_eq!(context, org.to_string());
    read.finish().await.unwrap();
}
