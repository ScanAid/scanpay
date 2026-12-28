//! `CommandTx::run_terminal` and `ReadTx::begin_device` against real
//! PostgreSQL with the real roles (slice 1, PIN sign-in; 27 Dec 2026). A
//! shared till has no one signed in: once its signed challenge and a
//! member's PIN check out, the member's command runs in the device's
//! organization, as that member, authorized inside the transaction exactly
//! as a member command is, keyed to the member in that organization, and
//! audited naming the member and the device, with no session. Before the
//! PIN, the till reads its organization with no user at all.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_terminal_command_test`.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome, ReadTx,
    Terminal, authenticate_cashier, domain::Shared, testing,
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_terminal_command_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn command(n: u32, body: &str) -> Command {
    Command::new(
        "start_pin_session",
        key(n),
        Fingerprint::new(1, body.as_bytes()),
        "req-terminal",
    )
    .sensitive()
}

const DEVICE: Uuid = Uuid::from_u128(0x0193b3a0_0000_7000_8000_0000000d0001);
const TARGET: Uuid = Uuid::from_u128(0x0193b3a0_0000_7000_8000_00000000abcd);

/// A member of a new organization, with `role`.
async fn member(n: u32, role: &str) -> (OrganizationId, Uuid) {
    let options = options().await;
    let owner = testing::seed_user(&options, n).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    if role == "owner" {
        return (org, owner.user_id);
    }
    let user = testing::seed_user(&options, n + 1).await;
    testing::seed_member(&options, org, user.user_id, role, "active").await;
    (org, user.user_id)
}

async fn context(
    pool: &PgPool,
    terminal: &Terminal,
    n: u32,
    permission: &'static str,
) -> Result<Completed, CommandError> {
    CommandTx::run_terminal(
        pool,
        terminal,
        permission,
        command(n, "a"),
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let (role, org, user): (String, String, String) = tx
                    .fetch_optional(sqlx::query_as(
                        "SELECT current_user::text, current_setting('app.organization_id'), \
                                current_setting('app.user_id')",
                    ))
                    .await?
                    .unwrap();
                Ok(Decision::Commit {
                    result: json!({ "role": role, "org": org, "user": user }),
                    audit: Audit::new("start_pin_session", "cashier_session", TARGET),
                    events: vec![],
                })
            })
        },
    )
    .await
}

#[tokio::test]
async fn a_terminal_command_runs_in_the_devices_organization_as_the_member() {
    let pool = pool().await;
    let (org, user) = member(1, "cashier").await;
    let terminal = Terminal::after_pin_check(org, DEVICE, user);
    let completed = context(&pool, &terminal, 1, "till.operate").await.unwrap();
    let Outcome::Succeeded(result) = completed.outcome else {
        panic!("refused")
    };
    assert_eq!(
        result,
        json!({ "role": "shared_producer", "org": org.to_string(), "user": user.to_string() })
    );

    let mut admin = superuser().await;
    let (audit_org, actor, session, device): (Uuid, Uuid, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as(
            "SELECT organization_id, actor_ref, session_ref, device_ref FROM shared.audit_records \
             WHERE action = 'start_pin_session' AND actor_ref = $1",
        )
        .bind(user)
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        (audit_org, actor, session, device),
        (org.as_uuid(), user, None, Some(DEVICE))
    );
    let keyed: Uuid = sqlx::query_scalar(
        "SELECT organization_id FROM shared.command_keys \
         WHERE user_id = $1 AND command_kind = 'start_pin_session'",
    )
    .bind(user)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(keyed, org.as_uuid());

    let again = context(&pool, &terminal, 1, "till.operate").await.unwrap();
    assert!(again.replayed);
    let other = CommandTx::run_terminal(
        &pool,
        &terminal,
        "till.operate",
        command(1, "b"),
        |_tx: &mut CommandTx<Shared>| Box::pin(async move { unreachable!() }),
    )
    .await;
    assert!(matches!(other, Err(CommandError::IdempotencyConflict)));
}

#[tokio::test]
async fn a_non_member_or_a_role_without_the_permission_is_refused_and_keeps_no_key() {
    let pool = pool().await;
    let (org, _) = member(3, "owner").await;
    let stranger = testing::seed_user(&options().await, 5).await.user_id;
    let refused = context(
        &pool,
        &Terminal::after_pin_check(org, DEVICE, stranger),
        3,
        "till.operate",
    )
    .await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("membership_inactive"))
    ));

    let (org, viewer) = member(6, "viewer").await;
    let refused = context(
        &pool,
        &Terminal::after_pin_check(org, DEVICE, viewer),
        6,
        "till.operate",
    )
    .await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("not_permitted"))
    ));

    let keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.command_keys WHERE user_id IN ($1, $2)")
            .bind(stranger)
            .bind(viewer)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(keys, 0);
}

#[tokio::test]
async fn begin_device_reads_the_organization_with_no_user() {
    let pool = pool().await;
    let (org, user) = member(8, "cashier").await;
    let mut read = ReadTx::<Shared>::begin_device(&pool, org).await.unwrap();
    let (org_seen, user_seen, members): (String, String, i64) = read
        .fetch_optional(sqlx::query_as(
            "SELECT current_setting('app.organization_id'), \
                    coalesce(current_setting('app.user_id', true), ''), \
                    (SELECT count(DISTINCT user_id) FROM organization.member_permissions_v1)",
        ))
        .await
        .unwrap()
        .unwrap();
    read.finish().await.unwrap();
    assert_eq!(
        (org_seen, user_seen, members),
        (org.to_string(), String::new(), 2)
    );
    let _ = user;
}

/// Slice 2: a manager's PIN at a till where a cashier is signed in runs the
/// manager's command there, audited with the till's cashier session and
/// device, and only while that session is live.
#[tokio::test]
async fn a_pin_at_a_live_till_runs_as_the_member_with_the_tills_cashier_session() {
    let pool = pool().await;
    let options = options().await;
    let owner = testing::seed_user(&options, 20).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let manager = testing::seed_user(&options, 21).await.user_id;
    testing::seed_member(&options, org, manager, "manager", "active").await;
    let cashier_user = testing::seed_user(&options, 22).await;
    testing::seed_member(&options, org, cashier_user.user_id, "cashier", "active").await;
    let till = testing::seed_till(&options, org).await;
    let device = testing::seed_device(&options, org, till, &[20; 8]).await;
    let seeded = testing::seed_cashier_session(&options, &cashier_user, org, device).await;
    let cashier = authenticate_cashier(&pool, &seeded.token)
        .await
        .unwrap()
        .expect("a live cashier session");

    let terminal = Terminal::at_till(&cashier, manager);
    assert_eq!(terminal.user_id(), manager);
    let completed = context(&pool, &terminal, 20, "cash.approve").await.unwrap();
    let Outcome::Succeeded(result) = completed.outcome else {
        panic!("refused")
    };
    assert_eq!(result["user"], json!(manager.to_string()));
    let (session, audit_device): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT session_ref, device_ref FROM shared.audit_records \
         WHERE action = 'start_pin_session' AND actor_ref = $1",
    )
    .bind(manager)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (session, audit_device),
        (Some(seeded.cashier_session_id), Some(device))
    );

    sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'revoked', ended_at = clock_timestamp(), \
         ended_reason = 'device_revoked', version = 2 WHERE id = $1",
    )
    .bind(seeded.cashier_session_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let refused = context(&pool, &terminal, 21, "cash.approve").await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("session_not_active"))
    ));
}
