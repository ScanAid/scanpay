//! `CommandTx::run_platform` against real PostgreSQL with the real roles
//! (slice R2b, 27 Dec 2026): a ScanPay staff command that belongs to no
//! organization, such as inviting staff or revoking a grant. It runs as
//! shared's producer with the signed-in user's context and **no**
//! organization context, is keyed to the user (as before an organization
//! exists), and is audited with no organization, naming the user. The
//! handler authorizes (its scope); the runner refuses a held user.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_platform_command_test`.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, Outcome, SignedIn,
    authenticate,
    domain::Shared,
    testing::{self, SeededUser},
};
use scanpay_types::IdempotencyKey;
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_platform_command_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn signed_in(pool: &PgPool, user: &SeededUser) -> SignedIn {
    authenticate(pool, &user.token).await.unwrap().unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn command(n: u32, body: &str) -> Command {
    Command::new(
        "invite_staff",
        key(n),
        Fingerprint::new(1, body.as_bytes()),
        "req-platform",
    )
}

const TARGET: Uuid = Uuid::from_u128(0x0193b3a0_0000_7000_8000_00000000abcd);

async fn context(pool: &PgPool, signed_in: &SignedIn, n: u32) -> Result<Completed, CommandError> {
    CommandTx::run_platform(
        pool,
        signed_in,
        command(n, "a"),
        |tx: &mut CommandTx<Shared>| {
            Box::pin(async move {
                let (role, org, user): (String, String, String) = tx
                    .fetch_optional(sqlx::query_as(
                        "SELECT current_user::text, \
                            coalesce(current_setting('app.organization_id', true), ''), \
                            current_setting('app.user_id')",
                    ))
                    .await?
                    .unwrap();
                Ok(Decision::Commit {
                    result: json!({ "role": role, "org": org, "user": user }),
                    audit: Audit::new("invite_staff", "staff_invitation", TARGET),
                    events: vec![],
                })
            })
        },
    )
    .await
}

#[tokio::test]
async fn a_platform_command_runs_as_shared_with_the_user_and_no_organization() {
    let pool = pool().await;
    let user = testing::seed_user(&options().await, 1).await;
    let signed_in = signed_in(&pool, &user).await;

    let completed = context(&pool, &signed_in, 1).await.unwrap();
    assert!(!completed.replayed);
    let Outcome::Succeeded(result) = completed.outcome else {
        panic!("refused")
    };
    assert_eq!(result["role"], "shared_producer");
    assert_eq!(result["org"], "");
    assert_eq!(result["user"], user.user_id.to_string());

    let mut admin = superuser().await;
    let (org, actor, target): (Option<Uuid>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT organization_id, actor_ref, target_id FROM shared.audit_records \
         WHERE action = 'invite_staff' AND actor_ref = $1",
    )
    .bind(user.user_id)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(
        (org, actor, target),
        (None, Some(user.user_id), Some(TARGET))
    );
    let keyed: Option<Uuid> = sqlx::query_scalar(
        "SELECT organization_id FROM shared.command_keys \
         WHERE user_id = $1 AND command_kind = 'invite_staff'",
    )
    .bind(user.user_id)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(keyed, None, "keyed to the user, in no organization");

    let again = context(&pool, &signed_in, 1).await.unwrap();
    assert!(again.replayed);
    let other = CommandTx::run_platform(
        &pool,
        &signed_in,
        command(1, "b"),
        |_tx: &mut CommandTx<Shared>| Box::pin(async move { unreachable!() }),
    )
    .await;
    assert!(matches!(other, Err(CommandError::IdempotencyConflict)));
}

fn refuse(_tx: &mut CommandTx<Shared>) -> scanpay_tx::HandlerFuture<'_> {
    Box::pin(async move {
        Ok(Decision::Refuse {
            code: "not_permitted",
        })
    })
}

#[tokio::test]
async fn a_refusal_is_stored_replayed_and_audited_with_no_organization() {
    let pool = pool().await;
    let user = testing::seed_user(&options().await, 2).await;
    let signed_in = signed_in(&pool, &user).await;
    let sensitive = || {
        command(2, "a")
            .sensitive()
            .target("staff_invitation", TARGET)
    };
    let first = CommandTx::run_platform(&pool, &signed_in, sensitive(), refuse)
        .await
        .unwrap();
    assert_eq!(first.outcome, Outcome::Refused("not_permitted".into()));
    let again = CommandTx::run_platform(&pool, &signed_in, sensitive(), refuse)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.outcome, Outcome::Refused("not_permitted".into()));

    let audited: Option<Uuid> = sqlx::query_scalar(
        "SELECT organization_id FROM shared.audit_records \
         WHERE actor_ref = $1 AND outcome = 'refused' AND refusal_code = 'not_permitted'",
    )
    .bind(user.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, None);
}

#[tokio::test]
async fn a_held_user_is_refused_user_held_and_nothing_is_kept() {
    let pool = pool().await;
    let user = testing::seed_user(&options().await, 3).await;
    let signed_in = signed_in(&pool, &user).await;
    sqlx::query("UPDATE shared.users SET status = 'held' WHERE id = $1")
        .bind(user.user_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let result = context(&pool, &signed_in, 3).await;
    assert!(matches!(result, Err(CommandError::Refused("user_held"))));
    let keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.command_keys WHERE user_id = $1")
            .bind(user.user_id)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(keys, 0);
}
