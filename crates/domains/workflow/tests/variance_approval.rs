//! Variance approval (DEC-37's safe default: every variance is approved; R4,
//! R7; decided by Mwapsam 19 Dec 2026) against real PostgreSQL with the real
//! roles: workflow opens a request when it consumes retail's
//! `till_session.variance_held`, and an Owner or Manager decides it, never on
//! their own count unless they are the organization's only member.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_workflow_approval_test`.

use scanpay_tx::{
    CommandError, Completed, OutboxEvent, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use scanpay_workflow::{
    consumers,
    db::{self, Verdict},
    domain::Reason,
};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_workflow_approval_test"))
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

async fn shop(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn reason() -> Reason {
    Reason::parse("counted again with the cashier").unwrap()
}

/// `till_session.variance_held` as retail publishes it.
fn held(org: OrganizationId, session: Uuid, count: Uuid, counter: Uuid) -> OutboxEvent {
    OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "till_session.variance_held".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "till_session_cash_up".to_owned(),
        aggregate_id: session,
        aggregate_version: 1,
        correlation_id: "req-held".to_owned(),
        payload: json!({
            "till_session_id": session,
            "count_id": count,
            "currency": "ZMW",
            "variance_minor": -500,
            "counted_by_user_id": counter,
        }),
        attempts: 0,
    }
}

/// Delivers a held variance and returns the request it opened.
async fn open_request(
    pool: &PgPool,
    org: OrganizationId,
    session: Uuid,
    counter: Uuid,
) -> (Uuid, OutboxEvent) {
    let count = Uuid::now_v7();
    let event = held(org, session, count, counter);
    consumers::till_session_variance_held(pool, &event)
        .await
        .unwrap();
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM workflow.approval_requests WHERE organization_id = $1 \
         AND subject_ref = $2",
    )
    .bind(org.as_uuid())
    .bind(count)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    (id, event)
}

/// `till_session.variance_cleared` as retail publishes it: a later count of
/// the session matched.
fn cleared(org: OrganizationId, session: Uuid) -> OutboxEvent {
    OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "till_session.variance_cleared".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "till_session_cash_up".to_owned(),
        aggregate_id: session,
        aggregate_version: 2,
        correlation_id: "req-cleared".to_owned(),
        payload: json!({ "till_session_id": session, "count_id": Uuid::now_v7() }),
        attempts: 0,
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected a success, got {other:?}"),
    }
}

async fn status_of(id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM workflow.approval_requests WHERE id = $1")
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_held_variance_opens_one_request_and_a_newer_count_supersedes_it() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = shop(&owner).await;
    let manager = member(org, 2, "manager").await;
    let cashier = member(org, 3, "cashier").await;
    let session = Uuid::now_v7();

    let (first, event) = open_request(&pool, org, session, cashier.user_id).await;
    consumers::till_session_variance_held(&pool, &event)
        .await
        .expect("a redelivery replays");
    let as_manager = bound(&pool, &manager, org).await;
    let pending = db::list_approvals(&pool, &as_manager).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].approval_id, first);
    assert_eq!(pending[0].kind, "till_variance");
    assert_eq!(pending[0].subject_id, session);
    assert_eq!(pending[0].amount_minor, Some(-500));
    assert_eq!(pending[0].requested_by_user_id, cashier.user_id);

    let (second, _) = open_request(&pool, org, session, cashier.user_id).await;
    assert_eq!(status_of(first).await, "superseded");
    let pending = db::list_approvals(&pool, &as_manager).await.unwrap();
    assert_eq!(
        pending.iter().map(|a| a.approval_id).collect::<Vec<_>>(),
        [second]
    );
    let as_cashier = bound(&pool, &cashier, org).await;
    assert!(matches!(
        db::list_approvals(&pool, &as_cashier).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}

#[tokio::test]
async fn r07_an_owner_or_manager_decides_once_never_on_their_own_count() {
    let pool = pool().await;
    let owner = user(10).await;
    let org = shop(&owner).await;
    let manager = member(org, 11, "manager").await;
    let cashier = member(org, 12, "cashier").await;
    let as_manager = bound(&pool, &manager, org).await;
    let as_cashier = bound(&pool, &cashier, org).await;

    let (id, _) = open_request(&pool, org, Uuid::now_v7(), cashier.user_id).await;
    let decide = |caller: SignedIn, n: u32, verdict: Verdict, approval: Uuid| {
        let pool = pool.clone();
        async move {
            db::decide_approval(&pool, &caller, key(n), "req", approval, verdict, &reason()).await
        }
    };
    assert_eq!(
        refused(decide(as_cashier.clone(), 10, Verdict::Approve, id).await),
        "not_permitted"
    );
    let approved = decide(as_manager.clone(), 11, Verdict::Approve, id)
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &approved.outcome else {
        panic!("{:?}", approved.outcome)
    };
    assert_eq!(result["status"], "approved");
    let again = decide(as_manager.clone(), 11, Verdict::Approve, id)
        .await
        .unwrap();
    assert!(again.replayed);
    assert!(matches!(
        decide(as_manager.clone(), 11, Verdict::Reject, id).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(
        refused(decide(as_manager.clone(), 12, Verdict::Reject, id).await),
        "approval_not_pending"
    );

    let decided: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM shared.outbox_events WHERE organization_id = $1 \
         AND event_type = 'approval.decided'",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["approval_id"], id.to_string());
    assert_eq!(decided[0]["status"], "approved");
    assert_eq!(decided[0]["kind"], "till_variance");
    assert_eq!(
        decided[0]["decided_by_user_id"],
        manager.user_id.to_string()
    );

    // The manager's own count.
    let (own, _) = open_request(&pool, org, Uuid::now_v7(), manager.user_id).await;
    assert_eq!(
        refused(decide(as_manager.clone(), 13, Verdict::Approve, own).await),
        "self_approval"
    );
    let as_owner = bound(&pool, &owner, org).await;
    assert_eq!(
        succeeded(decide(as_owner, 14, Verdict::Reject, own).await)["status"],
        "rejected"
    );

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action IN ('approve_request', 'reject_request') AND outcome = 'succeeded'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 2);
}

#[tokio::test]
async fn dec31_the_only_member_approves_their_own_count() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = shop(&owner).await;
    // A suspended member is not someone who could decide it (a solo Owner,
    // Mwapsam 27 Dec 2026).
    let suspended = user(21).await;
    testing::seed_member(
        &options().await,
        org,
        suspended.user_id,
        "manager",
        "suspended",
    )
    .await;
    let (id, _) = open_request(&pool, org, Uuid::now_v7(), owner.user_id).await;
    let as_owner = bound(&pool, &owner, org).await;
    let approved = db::decide_approval(
        &pool,
        &as_owner,
        key(20),
        "req",
        id,
        Verdict::Approve,
        &reason(),
    )
    .await;
    assert_eq!(succeeded(approved)["status"], "approved");
}

#[tokio::test]
async fn r08_another_organizations_requests_are_out_of_reach() {
    let pool = pool().await;
    let owner = user(30).await;
    let org = shop(&owner).await;
    let cashier = member(org, 31, "cashier").await;
    let (id, _) = open_request(&pool, org, Uuid::now_v7(), cashier.user_id).await;
    let other_owner = user(32).await;
    let other = shop(&other_owner).await;
    let as_other = bound(&pool, &other_owner, other).await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_other,
                key(30),
                "req",
                id,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "approval_not_found"
    );
    assert!(
        db::list_approvals(&pool, &as_other)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(status_of(id).await, "pending");
}

#[test]
fn a_reason_is_one_to_500_characters_without_control_characters() {
    assert!(Reason::parse("ok").is_ok());
    assert_eq!(Reason::parse("  ").unwrap_err().code(), "reason_required");
    assert_eq!(
        Reason::parse(&"x".repeat(501)).unwrap_err().code(),
        "reason_too_long"
    );
    assert_eq!(
        Reason::parse("a\u{7}b").unwrap_err().code(),
        "reason_invalid"
    );
    assert_eq!(Reason::parse("  trimmed ").unwrap().as_str(), "trimmed");
}

#[tokio::test]
async fn dec37_a_matching_recount_ends_the_pending_request_so_it_cannot_be_approved() {
    let pool = pool().await;
    let owner = user(40).await;
    let org = shop(&owner).await;
    let manager = member(org, 41, "manager").await;
    let cashier = member(org, 42, "cashier").await;
    let session = Uuid::now_v7();
    let other_session = Uuid::now_v7();
    let (pending, _) = open_request(&pool, org, session, cashier.user_id).await;
    let (other, _) = open_request(&pool, org, other_session, cashier.user_id).await;

    let event = cleared(org, session);
    consumers::till_session_variance_cleared(&pool, &event)
        .await
        .unwrap();
    consumers::till_session_variance_cleared(&pool, &event)
        .await
        .expect("a redelivery replays");
    assert_eq!(status_of(pending).await, "superseded");
    assert_eq!(
        status_of(other).await,
        "pending",
        "only that session's request ends"
    );

    let as_manager = bound(&pool, &manager, org).await;
    let listed: Vec<Uuid> = db::list_approvals(&pool, &as_manager)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.approval_id)
        .collect();
    assert_eq!(listed, [other]);
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_manager,
                key(40),
                "req",
                pending,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "approval_not_pending"
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE target_id = $1 \
         AND action = 'supersede_approval' AND outcome = 'succeeded'",
    )
    .bind(pending)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    consumers::till_session_variance_cleared(&pool, &cleared(org, Uuid::now_v7()))
        .await
        .expect("a session with no pending request is not an error");
}

#[tokio::test]
async fn slice_2c_a_disconnected_tills_difference_is_approved_with_a_step_up() {
    let pool = pool().await;
    let owner = user(4000).await;
    let org = shop(&owner).await;
    let manager = member(org, 4001, "manager").await;
    let as_owner = bound(&pool, &owner, org).await;
    let open = async || {
        let (session, count) = (Uuid::now_v7(), Uuid::now_v7());
        let mut event = held(org, session, count, manager.user_id);
        event.payload["till_disconnected"] = json!(true);
        consumers::till_session_variance_held(&pool, &event)
            .await
            .unwrap();
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM workflow.approval_requests WHERE subject_ref = $1",
        )
        .bind(count)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
    };
    let (approval, other) = (open().await, open().await);
    let decide = async |id, key, verdict| {
        db::decide_approval(&pool, &as_owner, key, "req", id, verdict, &reason()).await
    };
    let unconfirmed = decide(approval, key(4001), Verdict::Approve).await;
    assert_eq!(refused(unconfirmed), "step_up_required");
    assert_eq!(status_of(approval).await, "pending");
    testing::seed_step_up(&options().await, &as_owner, "decide_approval", key(4002)).await;
    succeeded(decide(approval, key(4002), Verdict::Approve).await);
    // Turning one down closes nothing, so it takes none.
    succeeded(decide(other, key(4003), Verdict::Reject).await);
}
