//! The primitives for people who are not members yet, and for other domains'
//! system commands, against real PostgreSQL with the real roles (decided by
//! Mwapsam 19 Dec 2026 with invitations):
//! - `ReadTx::begin_user`: a read with the signed-in user's context and no
//!   organization, so only rows a policy shows that user are visible;
//! - `CommandTx::run_for_invitee`: a command in an organization the user is
//!   not a member of, keyed there and audited as the user, with no
//!   membership check (the handler authorizes; organization's invitation
//!   acceptance is its one caller);
//! - `CommandTx::run_system` for shared, so shared consumes events too.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_invitee_command_test`.

use scanpay_tx::{
    Audit, CommandError, CommandTx, Decision, Fingerprint, Outcome, ReadTx, SignedIn,
    SystemCommand, authenticate,
    domain::{Organization, Shared},
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_invitee_command_test"))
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

fn command(n: u32, body: &str) -> scanpay_tx::Command {
    scanpay_tx::Command::new(
        "accept_invitation",
        key(n),
        Fingerprint::new(1, body.as_bytes()),
        "req-invitee",
    )
}

/// The context the transaction sees, as the result.
fn context()
-> impl for<'t> FnMut(&'t mut CommandTx<Organization>) -> scanpay_tx::HandlerFuture<'t> + Send {
    |tx| {
        Box::pin(async move {
            let (role, org, user): (String, String, String) = tx
                .fetch_optional(sqlx::query_as(
                    "SELECT current_user::text, current_setting('app.organization_id'), \
                            current_setting('app.user_id')",
                ))
                .await?
                .unwrap();
            let target = tx.organization_id().as_uuid();
            Ok(Decision::Commit {
                result: json!({ "role": role, "org": org, "user": user }),
                audit: Audit::new("accept_invitation", "invitation", target),
                events: vec![],
            })
        })
    }
}

#[tokio::test]
async fn an_invitee_command_runs_in_the_organization_as_the_user_without_a_membership() {
    let pool = pool().await;
    let options = options().await;
    let owner = testing::seed_user(&options, 1).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let invitee = testing::seed_user(&options, 2).await;
    let caller = signed_in(&pool, &invitee).await;

    let done = CommandTx::run_for_invitee(&pool, &caller, org, command(1, "a"), context())
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &done.outcome else {
        panic!("{:?}", done.outcome)
    };
    assert_eq!(result["role"], "organization_producer");
    assert_eq!(result["org"], org.to_string());
    assert_eq!(result["user"], invitee.user_id.to_string());

    let again = CommandTx::run_for_invitee(&pool, &caller, org, command(1, "a"), context())
        .await
        .unwrap();
    assert!(again.replayed);
    assert!(matches!(
        CommandTx::run_for_invitee(&pool, &caller, org, command(1, "b"), context()).await,
        Err(CommandError::IdempotencyConflict)
    ));

    let (actor, keyed_by): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT a.actor_ref, k.actor_user_id FROM shared.audit_records a, \
         organization.command_keys k \
         WHERE a.organization_id = $1 AND a.action = 'accept_invitation' \
           AND k.organization_id = $1 AND k.command_kind = 'accept_invitation'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(actor, Some(invitee.user_id));
    assert_eq!(keyed_by, Some(invitee.user_id));
}

#[tokio::test]
async fn a_user_read_has_the_user_context_and_no_organization() {
    let pool = pool().await;
    let options = options().await;
    let user = testing::seed_user(&options, 3).await;
    let caller = signed_in(&pool, &user).await;
    let mut read = ReadTx::<Organization>::begin_user(&pool, &caller)
        .await
        .unwrap();
    let (user_ctx, org_ctx): (String, Option<String>) = read
        .fetch_optional(sqlx::query_as(
            "SELECT current_setting('app.user_id'), \
                    nullif(current_setting('app.organization_id', true), '')",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_ctx, user.user_id.to_string());
    assert_eq!(org_ctx, None);
    let memberships: i64 = read
        .fetch_scalar(sqlx::query_scalar(
            "SELECT count(*) FROM organization.memberships",
        ))
        .await
        .unwrap();
    assert_eq!(memberships, 0, "no organization's rows without its context");
    read.finish().await.unwrap();
}

#[tokio::test]
async fn shared_runs_system_commands_keyed_by_the_event() {
    let pool = pool().await;
    let options = options().await;
    let owner = testing::seed_user(&options, 4).await;
    let org: OrganizationId = testing::seed_organization(&options, owner.user_id, "active").await;
    let event = Uuid::now_v7();
    let run = || {
        CommandTx::<Shared>::run_system(
            &pool,
            org,
            SystemCommand::new(
                "end_member_cashier_sessions",
                event,
                Fingerprint::new(1, b"x"),
                "req-sys",
            ),
            |tx: &mut CommandTx<Shared>| {
                Box::pin(async move {
                    let role: String = tx
                        .fetch_scalar(sqlx::query_scalar("SELECT current_user::text"))
                        .await?;
                    let id = tx.organization_id().as_uuid();
                    Ok(Decision::Commit {
                        result: json!({ "role": role }),
                        audit: Audit::new("end_member_cashier_sessions", "organization", id),
                        events: vec![],
                    })
                })
            },
        )
    };
    let first = run().await.unwrap();
    assert_eq!(
        first.outcome,
        Outcome::Succeeded(json!({ "role": "shared_producer" }))
    );
    assert!(run().await.unwrap().replayed);
}
