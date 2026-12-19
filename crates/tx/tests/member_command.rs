//! `CommandTx::run_member` against real PostgreSQL with the real roles: a
//! command by a member of the session's organization, authorized inside its
//! transaction against `organization.member_permissions_v1` (05 §4 TX-2
//! steps 5 to 7, TX-5, TX-7, TX-8; R-04, R-05, R-11).
//!
//! The handlers here change no domain table: they stand in for real member
//! commands, which have their own tests in their domains.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_member_command_test`. Each
//! test seeds its own users and organization, so the tests run in parallel.

use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Domain, Event, Fingerprint,
    HandlerFuture, Outcome, SignedIn, authenticate,
    domain::{Organization, Retail, Shared},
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
        .get_or_init(|| testing::database("scanpay_member_command_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(owner: &SeededUser, status: &str) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, status).await
}

/// The user signed in with a session bound to `org`.
async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn command(n: u32, body: &str) -> Command {
    Command::new(
        "rename_test",
        key(n),
        Fingerprint::new(1, body.as_bytes()),
        "req-member",
    )
}

/// Decides to commit, writing only the audit record and one event; counts
/// each run, so a test can tell whether the handler ran.
fn commit<D: Domain>(
    runs: Arc<AtomicU32>,
) -> impl for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send {
    move |tx| {
        runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let org = tx.organization_id().as_uuid();
            Ok(Decision::Commit {
                result: json!({ "renamed": org, "by": tx.user_id() }),
                audit: Audit::new("rename_test", "organization", org),
                events: vec![Event::new(
                    "test.renamed",
                    1,
                    "organization",
                    org,
                    1,
                    json!({}),
                )],
            })
        })
    }
}

async fn run(
    pool: &PgPool,
    caller: &SignedIn,
    permission: &'static str,
    command: Command,
    runs: &Arc<AtomicU32>,
) -> Result<Completed, CommandError> {
    CommandTx::<Organization>::run_member(pool, caller, permission, command, commit(runs.clone()))
        .await
}

async fn count(sql: &'static str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

const KEYS_IN: &str = "SELECT count(*) FROM organization.command_keys WHERE organization_id = $1";
const AUDITS_IN: &str = "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1";

fn refused_with(result: Result<Completed, CommandError>) -> &'static str {
    match result {
        Err(CommandError::Refused(code)) => code,
        other => panic!("expected an authorization refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_permitted_member_runs_the_command_with_key_audit_and_event() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let done = run(&pool, &caller, "team.manage", command(1, "a"), &runs)
        .await
        .unwrap();
    assert!(!done.replayed);
    assert!(matches!(done.outcome, Outcome::Succeeded(_)));
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let mut admin = superuser().await;
    let (actor, outcome): (Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT actor_user_id, outcome FROM organization.command_keys WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(
        (actor, outcome.as_deref()),
        (Some(owner.user_id), Some("succeeded"))
    );
    let (kind, actor_ref, session_ref, producer): (String, Option<Uuid>, Option<Uuid>, String) =
        sqlx::query_as(
            "SELECT actor_kind, actor_ref, session_ref, producer FROM shared.audit_records \
             WHERE organization_id = $1",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(kind, "user");
    assert_eq!(actor_ref, Some(owner.user_id));
    assert_eq!(session_ref, Some(caller.session_id()));
    assert_eq!(producer, "organization");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events \
         WHERE organization_id = $1 AND event_type = 'test.renamed' AND actor_ref = $2",
    )
    .bind(org.as_uuid())
    .bind(owner.user_id)
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(events, 1);
}

#[tokio::test]
async fn a_retry_replays_and_a_different_request_with_the_key_conflicts() {
    let pool = pool().await;
    let owner = user(2).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let first = run(&pool, &caller, "team.manage", command(2, "a"), &runs)
        .await
        .unwrap();
    let again = run(&pool, &caller, "team.manage", command(2, "a"), &runs)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.outcome, first.outcome);
    assert!(matches!(
        run(&pool, &caller, "team.manage", command(2, "b"), &runs).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the handler ran once");
}

#[tokio::test]
async fn keys_are_scoped_to_the_organization() {
    let pool = pool().await;
    let (a, b) = (user(3).await, user(4).await);
    let (org_a, org_b) = (
        organization(&a, "active").await,
        organization(&b, "active").await,
    );
    let runs = Arc::new(AtomicU32::new(0));
    let caller_a = bound(&pool, &a, org_a).await;
    let caller_b = bound(&pool, &b, org_b).await;

    run(&pool, &caller_a, "team.manage", command(3, "a"), &runs)
        .await
        .unwrap();
    let other = run(&pool, &caller_b, "team.manage", command(3, "b"), &runs)
        .await
        .unwrap();
    assert!(
        !other.replayed,
        "the same key in another organization is new"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_session_with_no_organization_is_refused_organization_not_selected() {
    let pool = pool().await;
    let owner = user(5).await;
    organization(&owner, "active").await;
    let caller = authenticate(&pool, &owner.token).await.unwrap().unwrap();
    let runs = Arc::new(AtomicU32::new(0));

    assert_eq!(
        refused_with(run(&pool, &caller, "team.manage", command(5, "a"), &runs).await),
        "organization_not_selected"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn tx_03_a_suspended_member_is_refused_membership_inactive_and_nothing_is_kept() {
    let pool = pool().await;
    let owner = user(6).await;
    let cashier = user(7).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(
        &options().await,
        org,
        cashier.user_id,
        "cashier",
        "suspended",
    )
    .await;
    let caller = bound(&pool, &cashier, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    assert_eq!(
        refused_with(run(&pool, &caller, "sale.create", command(6, "a"), &runs).await),
        "membership_inactive"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        count(KEYS_IN, org.as_uuid()).await,
        0,
        "no key: a retry is checked again"
    );
    assert_eq!(
        count(AUDITS_IN, org.as_uuid()).await,
        0,
        "not sensitive: no audit"
    );
}

#[tokio::test]
async fn tx_10_a_suspension_committed_before_the_check_refuses_and_lifting_it_restores() {
    let pool = pool().await;
    let owner = user(8).await;
    let manager = user(9).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(&options().await, org, manager.user_id, "manager", "active").await;
    let caller = bound(&pool, &manager, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    testing::set_member_status(&options().await, org, manager.user_id, "suspended").await;
    assert_eq!(
        refused_with(run(&pool, &caller, "till.manage", command(8, "a"), &runs).await),
        "membership_inactive"
    );
    testing::set_member_status(&options().await, org, manager.user_id, "active").await;
    run(&pool, &caller, "till.manage", command(8, "a"), &runs)
        .await
        .expect("not stored, so the same key is checked again");
}

#[tokio::test]
async fn someone_with_no_membership_here_is_refused_membership_inactive() {
    let pool = pool().await;
    let owner = user(10).await;
    let outsider = user(11).await;
    let org = organization(&owner, "active").await;
    organization(&outsider, "active").await;
    let caller = bound(&pool, &outsider, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    assert_eq!(
        refused_with(run(&pool, &caller, "catalogue.read", command(10, "a"), &runs).await),
        "membership_inactive"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_member_of_a_suspended_or_closed_organization_is_refused_organization_inactive() {
    let pool = pool().await;
    for (n, status) in [(12, "suspended"), (13, "closed")] {
        let owner = user(n).await;
        let org = organization(&owner, status).await;
        let caller = bound(&pool, &owner, org).await;
        let runs = Arc::new(AtomicU32::new(0));
        assert_eq!(
            refused_with(run(&pool, &caller, "team.manage", command(n, "a"), &runs).await),
            "organization_inactive",
            "{status}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn dec31_a_role_without_the_permission_is_refused_not_permitted() {
    let pool = pool().await;
    let owner = user(14).await;
    let cashier = user(15).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;
    let caller = bound(&pool, &cashier, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    assert_eq!(
        refused_with(run(&pool, &caller, "team.manage", command(14, "a"), &runs).await),
        "not_permitted"
    );
    run(&pool, &caller, "sale.create", command(15, "a"), &runs)
        .await
        .expect("a cashier may create a sale");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_permission_that_requires_step_up_is_refused_until_step_up_exists() {
    let pool = pool().await;
    let owner = user(16).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));
    // Only this test uses cash.approve, so flagging it here affects no other.
    let mut admin = superuser().await;
    sqlx::query(
        "UPDATE organization.permissions SET requires_step_up = true WHERE code = 'cash.approve'",
    )
    .execute(&mut admin)
    .await
    .unwrap();

    let refused = run(&pool, &caller, "cash.approve", command(16, "a"), &runs).await;
    sqlx::query(
        "UPDATE organization.permissions SET requires_step_up = false WHERE code = 'cash.approve'",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    assert_eq!(refused_with(refused), "step_up_required");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn r05_a_sensitive_commands_authorization_refusal_is_audited_without_a_key() {
    let pool = pool().await;
    let owner = user(17).await;
    let viewer = user(18).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(&options().await, org, viewer.user_id, "viewer", "active").await;
    let caller = bound(&pool, &viewer, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let refused = run(
        &pool,
        &caller,
        "team.manage",
        command(17, "a").sensitive(),
        &runs,
    )
    .await;
    assert_eq!(refused_with(refused), "not_permitted");
    assert_eq!(count(KEYS_IN, org.as_uuid()).await, 0, "no key");
    let (action, outcome, code, actor, session): (
        String,
        String,
        Option<String>,
        Option<Uuid>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT action, outcome, refusal_code, actor_ref, session_ref FROM shared.audit_records \
         WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(action, "rename_test");
    assert_eq!(outcome, "refused");
    assert_eq!(code.as_deref(), Some("not_permitted"));
    assert_eq!(
        (actor, session),
        (Some(viewer.user_id), Some(caller.session_id()))
    );
}

#[tokio::test]
async fn shared_commands_by_members_keep_their_key_in_the_organization_scope() {
    let pool = pool().await;
    let owner = user(19).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let done = CommandTx::<Shared>::run_member(
        &pool,
        &caller,
        "device.manage",
        command(19, "a"),
        commit(runs.clone()),
    )
    .await
    .unwrap();
    assert!(matches!(done.outcome, Outcome::Succeeded(_)));
    let (scope_org, user_id): (Option<Uuid>, Uuid) = sqlx::query_as(
        "SELECT organization_id, user_id FROM shared.command_keys WHERE command_kind = 'rename_test' \
         AND organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((scope_org, user_id), (Some(org.as_uuid()), owner.user_id));
}

#[tokio::test]
async fn retail_commands_by_members_keep_their_key_in_retail() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let done = CommandTx::<Retail>::run_member(
        &pool,
        &caller,
        "till.manage",
        command(20, "a"),
        commit(runs.clone()),
    )
    .await
    .unwrap();
    assert!(matches!(done.outcome, Outcome::Succeeded(_)));
    let actor: Uuid = sqlx::query_scalar(
        "SELECT actor_user_id FROM retail.command_keys WHERE command_kind = 'rename_test' \
         AND organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(actor, owner.user_id);
}

/// Decides to refuse with `code`; counts each run.
fn refuse<D: Domain>(
    runs: Arc<AtomicU32>,
    code: &'static str,
) -> impl for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send {
    move |_tx| {
        runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(Decision::Refuse { code }) })
    }
}

type AuditRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    String,
);

/// Every audit record in `org`: action, outcome, refusal code, target type,
/// target id, actor, session and producer, oldest first.
async fn audits(org: OrganizationId) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT action, outcome, refusal_code, target_type, target_id, actor_ref, session_ref, \
                producer \
         FROM shared.audit_records WHERE organization_id = $1 ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn r05_an_authorization_refusal_names_the_target_when_the_command_knows_it() {
    let pool = pool().await;
    let owner = user(21).await;
    let viewer = user(22).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(&options().await, org, viewer.user_id, "viewer", "active").await;
    let caller = bound(&pool, &viewer, org).await;
    let runs = Arc::new(AtomicU32::new(0));
    let target = Uuid::now_v7();

    let refused = run(
        &pool,
        &caller,
        "team.manage",
        command(21, "a").sensitive().target("membership", target),
        &runs,
    )
    .await;
    assert_eq!(refused_with(refused), "not_permitted");
    let rows = audits(org).await;
    assert_eq!(rows.len(), 1);
    let (action, outcome, code, target_type, target_id, ..) = &rows[0];
    assert_eq!(
        (action.as_str(), outcome.as_str()),
        ("rename_test", "refused")
    );
    assert_eq!(code.as_deref(), Some("not_permitted"));
    assert_eq!(
        (target_type.as_deref(), *target_id),
        (Some("membership"), Some(target))
    );
}

#[tokio::test]
async fn tx_08_a_sensitive_commands_business_refusal_is_audited_beside_its_stored_key() {
    let pool = pool().await;
    let owner = user(23).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));
    let target = Uuid::now_v7();

    let done = CommandTx::<Organization>::run_member(
        &pool,
        &caller,
        "team.manage",
        command(23, "a").sensitive().target("membership", target),
        refuse(runs.clone(), "test_refused"),
    )
    .await
    .unwrap();
    assert_eq!(done.outcome, Outcome::Refused("test_refused".into()));

    let (outcome, code): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT outcome, refusal_code FROM organization.command_keys WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (outcome.as_deref(), code.as_deref()),
        (Some("refused"), Some("test_refused")),
        "the key keeps the refusal"
    );
    assert_eq!(
        audits(org).await,
        vec![(
            "rename_test".to_owned(),
            "refused".to_owned(),
            Some("test_refused".to_owned()),
            Some("membership".to_owned()),
            Some(target),
            Some(owner.user_id),
            Some(caller.session_id()),
            "organization".to_owned(),
        )],
        "and the audit has the refusal, the target, the actor and the producer"
    );
}

#[tokio::test]
async fn tx_08_a_business_refusal_with_no_known_target_is_audited_without_one() {
    let pool = pool().await;
    let owner = user(24).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    CommandTx::<Organization>::run_member(
        &pool,
        &caller,
        "team.manage",
        command(24, "a").sensitive(),
        refuse(runs.clone(), "test_refused"),
    )
    .await
    .unwrap();
    let rows = audits(org).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].3.as_deref(), rows[0].4), (None, None));
}

#[tokio::test]
async fn tx_08_replaying_a_refused_sensitive_command_writes_no_second_audit() {
    let pool = pool().await;
    let owner = user(25).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    for _ in 0..2 {
        CommandTx::<Organization>::run_member(
            &pool,
            &caller,
            "team.manage",
            command(25, "a").sensitive(),
            refuse(runs.clone(), "test_refused"),
        )
        .await
        .unwrap();
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the replay runs nothing");
    assert_eq!(audits(org).await.len(), 1, "one audit for one command");

    // A different command (a new key) is audited on its own.
    CommandTx::<Organization>::run_member(
        &pool,
        &caller,
        "team.manage",
        command(26, "a").sensitive(),
        refuse(runs.clone(), "test_refused"),
    )
    .await
    .unwrap();
    assert_eq!(audits(org).await.len(), 2);
}

#[tokio::test]
async fn a_business_refusal_of_a_command_that_isnt_sensitive_is_not_audited() {
    let pool = pool().await;
    let owner = user(27).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));

    let done = CommandTx::<Organization>::run_member(
        &pool,
        &caller,
        "team.manage",
        command(27, "a"),
        refuse(runs.clone(), "test_refused"),
    )
    .await
    .unwrap();
    assert_eq!(done.outcome, Outcome::Refused("test_refused".into()));
    assert!(audits(org).await.is_empty());
}

#[tokio::test]
async fn tx_08_a_refusal_audit_that_fails_keeps_neither_the_audit_nor_the_refusal() {
    let pool = pool().await;
    let owner = user(28).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let runs = Arc::new(AtomicU32::new(0));
    // A trigger that fails only this test's action, so the audit insert
    // fails after the refusal has been written to the key.
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION shared.fail_audit_test() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN \
           IF NEW.action = 'audit_fails_test' THEN RAISE EXCEPTION 'audit refused by test'; END IF; \
           RETURN NEW; END $$; \
         DROP TRIGGER IF EXISTS fail_audit_test ON shared.audit_records; \
         CREATE TRIGGER fail_audit_test BEFORE INSERT ON shared.audit_records \
           FOR EACH ROW EXECUTE FUNCTION shared.fail_audit_test();",
    )
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let failed = CommandTx::<Organization>::run_member(
        &pool,
        &caller,
        "team.manage",
        Command::new(
            "audit_fails_test",
            key(28),
            Fingerprint::new(1, b"a"),
            "req-member",
        )
        .sensitive(),
        refuse(runs.clone(), "test_refused"),
    )
    .await;
    assert!(
        matches!(failed, Err(CommandError::Database(_))),
        "the caller gets an error, never a refusal that wasn't audited: {failed:?}"
    );
    assert_eq!(count(KEYS_IN, org.as_uuid()).await, 0, "no key kept");
    assert_eq!(count(AUDITS_IN, org.as_uuid()).await, 0, "no audit kept");
}

/// Consumes the command's step-up, then commits with whether it did, or
/// refuses after consuming when `refuse` is set.
fn consume_step_up<D: Domain>(
    refuse: bool,
) -> impl for<'t> FnMut(&'t mut CommandTx<D>) -> HandlerFuture<'t> + Send {
    move |tx| {
        Box::pin(async move {
            let org = tx.organization_id().as_uuid();
            let consumed = tx.consume_step_up().await?;
            if refuse {
                return Ok(Decision::Refuse {
                    code: "test_refused",
                });
            }
            Ok(Decision::Commit {
                result: json!({ "consumed": consumed }),
                audit: Audit::new("change_member_role", "organization", org),
                events: vec![],
            })
        })
    }
}

/// A step-up result for `caller`'s session in `org`, for `action` and the
/// idempotency key `key(request)`, `ago` before now and lasting 2 minutes
/// from then.
async fn step_up(
    caller: &SignedIn,
    org: OrganizationId,
    action: &str,
    request: u32,
    ago: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.step_up_results \
         (id, user_id, session_id, organization_id, action, request_key, completed_at, expires_at) \
         SELECT $1, $2, $3, $4, $5, $6, at - $7::interval, at - $7::interval + interval '2 minutes' \
         FROM (SELECT clock_timestamp() AS at) AS instant",
    )
    .bind(id)
    .bind(caller.user_id())
    .bind(caller.session_id())
    .bind(org.as_uuid())
    .bind(action)
    .bind(key(request).as_uuid())
    .bind(ago)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    id
}

async fn consumed_by(step_up: Uuid) -> Option<Uuid> {
    sqlx::query_scalar("SELECT consumed_by_key FROM shared.step_up_results WHERE id = $1")
        .bind(step_up)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn team_05_a_command_consumes_the_step_up_for_its_own_kind_and_key_once() {
    let pool = pool().await;
    let owner = user(29).await;
    let org = organization(&owner, "active").await;
    let caller = bound(&pool, &owner, org).await;
    let run = |kind: &'static str, n: u32, refuse: bool| {
        let pool = pool.clone();
        let caller = caller.clone();
        async move {
            CommandTx::<Organization>::run_member(
                &pool,
                &caller,
                "team.manage",
                Command::new(kind, key(n), Fingerprint::new(1, b"a"), "req-member"),
                consume_step_up(refuse),
            )
            .await
            .unwrap()
            .outcome
        }
    };
    let consumed = |outcome: Outcome| match outcome {
        Outcome::Succeeded(value) => value["consumed"].as_bool().unwrap(),
        other => panic!("{other:?}"),
    };

    assert!(
        !consumed(run("change_member_role", 30, false).await),
        "no step-up"
    );
    let other_request = step_up(&caller, org, "change_member_role", 31, "0 seconds").await;
    assert!(
        !consumed(run("change_member_role", 32, false).await),
        "another request's"
    );
    assert!(
        !consumed(run("invite_member", 31, false).await),
        "another command's"
    );
    assert_eq!(consumed_by(other_request).await, None);
    let expired = step_up(&caller, org, "change_member_role", 33, "3 minutes").await;
    assert!(
        !consumed(run("change_member_role", 33, false).await),
        "expired"
    );
    assert_eq!(consumed_by(expired).await, None);

    let refused = step_up(&caller, org, "change_member_role", 34, "0 seconds").await;
    assert!(matches!(
        run("change_member_role", 34, true).await,
        Outcome::Refused(_)
    ));
    assert_eq!(
        consumed_by(refused).await,
        None,
        "a refused command consumes nothing"
    );

    let own = step_up(&caller, org, "change_member_role", 35, "0 seconds").await;
    assert!(
        consumed(run("change_member_role", 35, false).await),
        "its own"
    );
    assert!(
        consumed_by(own).await.is_some(),
        "names the command key that used it"
    );
    assert!(
        consumed(run("change_member_role", 35, false).await),
        "a retry returns the stored result"
    );
    let second = step_up(&caller, org, "change_member_role", 35, "0 seconds").await;
    assert_eq!(
        consumed_by(second).await,
        None,
        "a retry consumes nothing more"
    );
}
