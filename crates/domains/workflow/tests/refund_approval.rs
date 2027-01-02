//! Cash refund approval (POS-15; DEC-37's safe default: every refund is
//! approved; R4, R7; N1's safe default: a sole Owner can't approve their own
//! refund; decided by Mwapsam 19 Dec 2026) against real PostgreSQL with the
//! real roles: workflow opens a request when it consumes retail's
//! `cash_refund.requested`, and an Owner or Manager who isn't the requester
//! decides it.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_workflow_refund_test`.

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
        .get_or_init(|| testing::database("scanpay_workflow_refund_test"))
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

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

fn reason() -> Reason {
    Reason::parse("receipt and goods checked").unwrap()
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// `cash_refund.requested` as retail publishes it.
fn requested(org: OrganizationId, refund: Uuid, requester: Uuid) -> OutboxEvent {
    OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "cash_refund.requested".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "cash_refund".to_owned(),
        aggregate_id: refund,
        aggregate_version: 1,
        correlation_id: "req-refund".to_owned(),
        payload: json!({
            "refund_id": refund,
            "return_id": Uuid::now_v7(),
            "currency": "ZMW",
            "amount_minor": 1_500,
            "requested_by_user_id": requester,
        }),
        attempts: 0,
    }
}

/// Delivers a refund request (twice, as a redelivery would) and returns the
/// approval it opened.
async fn open_request(pool: &PgPool, org: OrganizationId, requester: Uuid) -> (Uuid, Uuid) {
    let refund = Uuid::now_v7();
    let event = requested(org, refund, requester);
    consumers::cash_refund_requested(pool, &event)
        .await
        .unwrap();
    consumers::cash_refund_requested(pool, &event)
        .await
        .unwrap();
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "SELECT id, kind, status, amount_minor FROM workflow.approval_requests \
         WHERE organization_id = $1 AND subject_id = $2",
    )
    .bind(org.as_uuid())
    .bind(refund)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one request, even redelivered");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3),
        ("cash_refund", "pending", 1_500)
    );
    (rows[0].0, refund)
}

#[tokio::test]
async fn pos15_a_refund_request_opens_an_approval_another_manager_decides() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier = member(org, 2, "cashier").await;
    let manager = member(org, 3, "manager").await;
    let (approval, refund) = open_request(&pool, org, cashier.user_id).await;

    let listed = db::list_approvals(&pool, &bound(&pool, &manager, org).await)
        .await
        .unwrap();
    assert!(
        listed.iter().any(|a| a.approval_id == approval
            && a.kind == "cash_refund"
            && a.subject_id == refund)
    );

    let decided = succeeded(
        db::decide_approval(
            &pool,
            &bound(&pool, &manager, org).await,
            key(),
            "req",
            approval,
            Verdict::Approve,
            &reason(),
        )
        .await,
    );
    assert_eq!(decided["status"], "approved");
    let event: (String, String) = sqlx::query_as(
        "SELECT payload->>'kind', payload->>'subject_id' FROM shared.outbox_events \
         WHERE organization_id = $1 AND event_type = 'approval.decided' \
           AND aggregate_id = $2",
    )
    .bind(org.as_uuid())
    .bind(approval)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(event, ("cash_refund".to_owned(), refund.to_string()));
}

/// The audit reason of the command that decided `approval`.
async fn decision_reason(org: OrganizationId, approval: Uuid) -> Option<String> {
    sqlx::query_scalar(
        "SELECT reason FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2 AND outcome = 'succeeded' \
           AND action IN ('approve_request', 'reject_request') \
         ORDER BY occurred_at DESC LIMIT 1",
    )
    .bind(org.as_uuid())
    .bind(approval)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn r7_a_sole_member_decides_their_own_refund_and_only_while_alone() {
    let pool = pool().await;
    let owner = user(10).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let owner_in = bound(&pool, &owner, org).await;

    // A solo Owner (decided by Mwapsam 27 Dec 2026): with nobody else active,
    // they approve their own refund, audited as self-approved. A suspended
    // member is not someone who could decide it.
    let suspended = user(12).await;
    testing::seed_member(
        &options().await,
        org,
        suspended.user_id,
        "manager",
        "suspended",
    )
    .await;
    let (approval, _) = open_request(&pool, org, owner.user_id).await;
    assert_eq!(
        succeeded(
            db::decide_approval(
                &pool,
                &owner_in,
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        )["status"],
        "approved"
    );
    assert!(
        decision_reason(org, approval)
            .await
            .is_some_and(|r| r.contains("self-approved")),
        "a self-approval says so in the audit"
    );
    let alone = approval;
    let listed = async |who: &SignedIn, after, limit| {
        db::list_self_approved(&pool, who, after, limit)
            .await
            .unwrap()
    };
    let (found, next) = listed(&owner_in, None, 50).await;
    assert_eq!((found.len(), next), (1, None));
    assert_eq!(found[0].approval_id, alone);
    assert_eq!(found[0].kind, "cash_refund");
    assert_eq!(found[0].approved_by_user_id, owner.user_id);
    assert_eq!(found[0].reason, reason().as_str());
    // One they turned down was no cash approved.
    let (turned_down, _) = open_request(&pool, org, owner.user_id).await;
    let no = Verdict::Reject;
    let why = reason();
    succeeded(db::decide_approval(&pool, &owner_in, key(), "req", turned_down, no, &why).await);
    // A second one, and the list in pages of one.
    let (second, _) = open_request(&pool, org, owner.user_id).await;
    let yes = Verdict::Approve;
    succeeded(db::decide_approval(&pool, &owner_in, key(), "req", second, yes, &why).await);
    let (page, next) = listed(&owner_in, None, 1).await;
    assert_eq!((page[0].approval_id, next), (second, Some(second)));
    let (page, next) = listed(&owner_in, next, 1).await;
    assert_eq!((page[0].approval_id, next), (alone, None));

    // Once a second member is active, nobody decides their own again.
    let (approval, _) = open_request(&pool, org, owner.user_id).await;
    let manager = member(org, 11, "manager").await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &owner_in,
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "self_approval"
    );
    assert_eq!(
        refusal_audits(org, approval).await,
        vec![(
            "decide_approval".to_owned(),
            "self_approval".to_owned(),
            Some("approval_request".to_owned()),
            Some(owner.user_id),
        )],
        "the refusal is audited against the approval (05 TX-8)"
    );

    // A manager's own request, with a second member present.
    let (approval, _) = open_request(&pool, org, manager.user_id).await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &bound(&pool, &manager, org).await,
                key(),
                "req",
                approval,
                Verdict::Reject,
                &reason(),
            )
            .await
        ),
        "self_approval"
    );
    succeeded(
        db::decide_approval(
            &pool,
            &owner_in,
            key(),
            "req",
            approval,
            Verdict::Reject,
            &reason(),
        )
        .await,
    );

    // A normal approval is never in the list; a Manager reads it, a Cashier
    // and another business don't.
    let (normal, _) = open_request(&pool, org, manager.user_id).await;
    succeeded(db::decide_approval(&pool, &owner_in, key(), "req", normal, yes, &why).await);
    let (found, _) = listed(&bound(&pool, &manager, org).await, None, 50).await;
    let ids: Vec<Uuid> = found.iter().map(|a| a.approval_id).collect();
    assert_eq!(ids, [second, alone]);
    let cashier = bound(&pool, &member(org, 13, "cashier").await, org).await;
    assert!(matches!(
        db::list_self_approved(&pool, &cashier, None, 50).await,
        Err(CommandError::Refused("not_permitted"))
    ));
    let other = user(14).await;
    let theirs = testing::seed_organization(&options().await, other.user_id, "active").await;
    let other = bound(&pool, &other, theirs).await;
    assert!(listed(&other, None, 50).await.0.is_empty());
}

#[tokio::test]
async fn a_malformed_refund_request_is_dead_lettered_not_opened() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let mut event = requested(org, Uuid::now_v7(), owner.user_id);
    event.payload["amount_minor"] = json!(0);
    assert!(
        consumers::cash_refund_requested(&pool, &event)
            .await
            .is_err()
    );
}

/// The refusal audit records that target `target`: action, refusal code,
/// target type and actor, oldest first.
async fn refusal_audits(
    org: OrganizationId,
    target: Uuid,
) -> Vec<(String, String, Option<String>, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT action, refusal_code, target_type, actor_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2 AND outcome = 'refused' \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(target)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn r05_a_cashier_deciding_a_refund_is_refused_and_audited_against_the_approval() {
    let pool = pool().await;
    let owner = user(30).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier = member(org, 31, "cashier").await;
    let (approval, _) = open_request(&pool, org, owner.user_id).await;

    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &bound(&pool, &cashier, org).await,
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason(),
            )
            .await
        ),
        "not_permitted"
    );
    assert_eq!(
        refusal_audits(org, approval).await,
        vec![(
            "decide_approval".to_owned(),
            "not_permitted".to_owned(),
            Some("approval_request".to_owned()),
            Some(cashier.user_id),
        )]
    );
}

/// V2 (decided by Mwapsam 27 Dec 2026): retail's `ticket_refund.requested`
/// opens a `ticket_refund` approval, decided like a cash refund's.
#[tokio::test]
async fn v2_a_ticket_refund_request_opens_an_approval_another_manager_decides() {
    let pool = pool().await;
    let owner = user(60).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier = member(org, 61, "cashier").await;
    let manager = member(org, 62, "manager").await;
    let refund = Uuid::now_v7();
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "ticket_refund.requested".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "transit_ticket_refund".to_owned(),
        aggregate_id: refund,
        aggregate_version: 1,
        correlation_id: "req-ticket-refund".to_owned(),
        payload: json!({
            "refund_id": refund,
            "ticket_id": Uuid::now_v7(),
            "sale_id": Uuid::now_v7(),
            "currency": "ZMW",
            "amount_minor": 15_000,
            "requested_by_user_id": cashier.user_id,
        }),
        attempts: 0,
    };
    consumers::ticket_refund_requested(&pool, &event)
        .await
        .unwrap();
    consumers::ticket_refund_requested(&pool, &event)
        .await
        .unwrap();
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "SELECT id, kind, status, amount_minor FROM workflow.approval_requests \
         WHERE organization_id = $1 AND subject_id = $2",
    )
    .bind(org.as_uuid())
    .bind(refund)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one request, even redelivered");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3),
        ("ticket_refund", "pending", 15_000)
    );
    let approval = rows[0].0;

    let decided = succeeded(
        db::decide_approval(
            &pool,
            &bound(&pool, &manager, org).await,
            key(),
            "req",
            approval,
            Verdict::Approve,
            &reason(),
        )
        .await,
    );
    assert_eq!(decided["status"], "approved");
    let published: (String, String) = sqlx::query_as(
        "SELECT payload->>'kind', payload->>'subject_id' FROM shared.outbox_events \
         WHERE organization_id = $1 AND event_type = 'approval.decided' \
           AND aggregate_id = $2",
    )
    .bind(org.as_uuid())
    .bind(approval)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(published, ("ticket_refund".to_owned(), refund.to_string()));

    // A malformed request is dead-lettered, not opened.
    let mut bad = event.clone();
    bad.event_id = Uuid::now_v7();
    bad.payload["amount_minor"] = json!(0);
    assert!(
        consumers::ticket_refund_requested(&pool, &bad)
            .await
            .is_err()
    );
}

/// V5 (task 47, 2 Jan 2027): retail's `bill_refund.requested`
/// opens a `bill_refund` approval, decided like a cash refund's.
#[tokio::test]
async fn v5_a_bill_refund_request_opens_an_approval_another_manager_decides() {
    let pool = pool().await;
    let owner = user(70).await;
    let org = testing::seed_organization(&options().await, owner.user_id, "active").await;
    let cashier = member(org, 71, "cashier").await;
    let manager = member(org, 72, "manager").await;
    let refund = Uuid::now_v7();
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "bill_refund.requested".to_owned(),
        event_version: 1,
        producer: "retail".to_owned(),
        organization_id: Some(org),
        aggregate_type: "restaurant_bill_refund".to_owned(),
        aggregate_id: refund,
        aggregate_version: 1,
        correlation_id: "req-bill-refund".to_owned(),
        payload: json!({
            "refund_id": refund,
            "bill_id": Uuid::now_v7(),
            "currency": "ZMW",
            "amount_minor": 2_500,
            "requested_by_user_id": cashier.user_id,
        }),
        attempts: 0,
    };
    consumers::bill_refund_requested(&pool, &event)
        .await
        .unwrap();
    consumers::bill_refund_requested(&pool, &event)
        .await
        .unwrap();
    let rows: Vec<(Uuid, String, String, i64)> = sqlx::query_as(
        "SELECT id, kind, status, amount_minor FROM workflow.approval_requests \
         WHERE organization_id = $1 AND subject_id = $2",
    )
    .bind(org.as_uuid())
    .bind(refund)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one request, even redelivered");
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3),
        ("bill_refund", "pending", 2_500)
    );
    let approval = rows[0].0;

    let decided = succeeded(
        db::decide_approval(
            &pool,
            &bound(&pool, &manager, org).await,
            key(),
            "req",
            approval,
            Verdict::Approve,
            &reason(),
        )
        .await,
    );
    assert_eq!(decided["status"], "approved");
    let published: (String, String) = sqlx::query_as(
        "SELECT payload->>'kind', payload->>'subject_id' FROM shared.outbox_events \
         WHERE organization_id = $1 AND event_type = 'approval.decided' \
           AND aggregate_id = $2",
    )
    .bind(org.as_uuid())
    .bind(approval)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(published, ("bill_refund".to_owned(), refund.to_string()));

    // A malformed request is dead-lettered, not opened.
    let mut bad = event.clone();
    bad.event_id = Uuid::now_v7();
    bad.payload["amount_minor"] = json!(0);
    assert!(consumers::bill_refund_requested(&pool, &bad).await.is_err());
}
