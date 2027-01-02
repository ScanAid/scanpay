//! TEAM-05 role-change approval (01; decided by Mwapsam 19 Dec 2026)
//! against real PostgreSQL with the real roles: workflow opens a
//! `member_role_change` request when it consumes organization's
//! `role_change.requested`, an independent Owner (permission `team.approve`)
//! decides it, approving only with their action-bound step-up (CR-5), and
//! `role_change.withdrawn` supersedes it.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_workflow_role_change_test`.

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
        .get_or_init(|| testing::database("scanpay_workflow_role_change_test"))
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
    Reason::parse("agreed at the owners' meeting").unwrap()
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

fn event(org: OrganizationId, kind: &str, request: Uuid, payload: Value) -> OutboxEvent {
    OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: kind.to_owned(),
        event_version: 1,
        producer: "organization".to_owned(),
        organization_id: Some(org),
        aggregate_type: "role_change_request".to_owned(),
        aggregate_id: request,
        aggregate_version: 1,
        correlation_id: "req-role-change".to_owned(),
        payload,
        attempts: 0,
    }
}

/// An approval request: id, kind, status, currency, amount, subject user.
type Row = (
    Uuid,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<Uuid>,
);

/// `role_change.requested` as organization publishes it, delivered twice as
/// a redelivery would; returns the approval it opened.
async fn open_request(
    pool: &PgPool,
    org: OrganizationId,
    requester: Uuid,
    subject: Option<Uuid>,
) -> (Uuid, Uuid) {
    let kind = if subject.is_some() {
        "role_change"
    } else {
        "invitation"
    };
    open_request_of(pool, org, requester, subject, kind).await
}

/// As [`open_request`], for a request of the given kind (`role_change`,
/// `invitation`, `suspend` or `remove`).
async fn open_request_of(
    pool: &PgPool,
    org: OrganizationId,
    requester: Uuid,
    subject: Option<Uuid>,
    kind: &str,
) -> (Uuid, Uuid) {
    let request = Uuid::now_v7();
    let requested = event(
        org,
        "role_change.requested",
        request,
        json!({
            "request_id": request,
            "kind": kind,
            "membership_id": subject.map(|_| Uuid::now_v7()),
            "subject_user_id": subject,
            "from_role_code": subject.map(|_| "manager"),
            "to_role_code": "finance",
            "requested_by_user_id": requester,
        }),
    );
    for _ in 0..2 {
        consumers::role_change_requested(pool, &requested)
            .await
            .unwrap();
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, kind, status, currency::text, amount_minor, subject_user_id \
             FROM workflow.approval_requests WHERE organization_id = $1 AND subject_id = $2",
    )
    .bind(org.as_uuid())
    .bind(request)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one request, even redelivered");
    let (id, kind, status, currency, amount, subject_user) = rows[0].clone();
    assert_eq!(
        (
            kind.as_str(),
            status.as_str(),
            currency,
            amount,
            subject_user
        ),
        ("member_role_change", "pending", None, None, subject)
    );
    (id, request)
}

async fn decided_events(org: OrganizationId) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload FROM shared.outbox_events WHERE organization_id = $1 \
         AND event_type = 'approval.decided' ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn team_05_another_owner_approves_a_role_change_with_step_up() {
    let pool = pool().await;
    let a = user(1).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 2, "owner").await;
    let manager = member(org, 3, "manager").await;
    let (approval, request) = open_request(&pool, org, a.user_id, Some(manager.user_id)).await;
    let as_b = bound(&pool, &b, org).await;
    let as_manager = bound(&pool, &manager, org).await;

    let listed = db::list_approvals(&pool, &as_b).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, "member_role_change");
    assert_eq!(listed[0].currency, None);
    assert!(
        db::list_approvals(&pool, &as_manager)
            .await
            .unwrap()
            .is_empty(),
        "hidden from those who can't decide it"
    );

    let decide = |caller: SignedIn, k: IdempotencyKey, verdict| {
        let pool = pool.clone();
        async move { db::decide_approval(&pool, &caller, k, "req", approval, verdict, &reason()).await }
    };
    assert_eq!(
        refused(decide(as_manager.clone(), key(), Verdict::Approve).await),
        "not_permitted",
        "a Manager holds cash.approve, not team.approve"
    );
    assert_eq!(
        refused(decide(as_b.clone(), key(), Verdict::Approve).await),
        "step_up_required"
    );
    let k = key();
    testing::seed_step_up(&options().await, &as_b, "decide_approval", k).await;
    assert_eq!(
        succeeded(decide(as_b.clone(), k, Verdict::Approve).await)["status"],
        "approved"
    );
    let decided = decided_events(org).await;
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["kind"], "member_role_change");
    assert_eq!(decided[0]["subject_id"], request.to_string());
    assert_eq!(decided[0]["decided_by_user_id"], b.user_id.to_string());
}

#[tokio::test]
async fn team_05_neither_the_requester_nor_the_member_approves_and_a_rejection_needs_no_step_up() {
    let pool = pool().await;
    let a = user(10).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 11, "owner").await;
    let c = member(org, 12, "owner").await;
    let as_a = bound(&pool, &a, org).await;
    let as_b = bound(&pool, &b, org).await;
    let as_c = bound(&pool, &c, org).await;

    // a asks to demote b.
    let (approval, _) = open_request(&pool, org, a.user_id, Some(b.user_id)).await;
    for caller in [as_a.clone(), as_b.clone()] {
        let k = key();
        testing::seed_step_up(&options().await, &caller, "decide_approval", k).await;
        assert_eq!(
            refused(
                db::decide_approval(
                    &pool,
                    &caller,
                    k,
                    "req",
                    approval,
                    Verdict::Approve,
                    &reason()
                )
                .await
            ),
            "self_approval",
            "R7: not the requester, nor the member it changes"
        );
    }
    assert_eq!(
        succeeded(
            db::decide_approval(
                &pool,
                &as_c,
                key(),
                "req",
                approval,
                Verdict::Reject,
                &reason()
            )
            .await
        )["status"],
        "rejected"
    );
}

#[tokio::test]
async fn team_05_with_exactly_two_owners_the_member_changed_may_approve_their_own_demotion() {
    let pool = pool().await;
    let a = user(30).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 31, "owner").await;
    let as_a = bound(&pool, &a, org).await;
    let as_b = bound(&pool, &b, org).await;

    // a asks to demote b; with only two Owners nobody else could approve.
    let (approval, _) = open_request(&pool, org, a.user_id, Some(b.user_id)).await;
    let k = key();
    testing::seed_step_up(&options().await, &as_a, "decide_approval", k).await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_a,
                k,
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "self_approval",
        "R7: the requester never approves their own request"
    );
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_b,
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "step_up_required",
        "the member changed steps up too"
    );
    let k = key();
    testing::seed_step_up(&options().await, &as_b, "decide_approval", k).await;
    assert_eq!(
        succeeded(
            db::decide_approval(
                &pool,
                &as_b,
                k,
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        )["status"],
        "approved"
    );
    assert_eq!(decided_events(org).await.len(), 1);
}

#[tokio::test]
async fn team_05_a_withdrawn_request_is_superseded_and_cannot_be_decided() {
    let pool = pool().await;
    let a = user(20).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 21, "owner").await;
    let (approval, request) = open_request(&pool, org, a.user_id, None).await;
    let withdrawn = event(
        org,
        "role_change.withdrawn",
        request,
        json!({ "request_id": request }),
    );
    for _ in 0..2 {
        consumers::role_change_withdrawn(&pool, &withdrawn)
            .await
            .unwrap();
    }
    let status: String =
        sqlx::query_scalar("SELECT status FROM workflow.approval_requests WHERE id = $1")
            .bind(approval)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(status, "superseded");
    let as_b = bound(&pool, &b, org).await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_b,
                key(),
                "req",
                approval,
                Verdict::Reject,
                &reason()
            )
            .await
        ),
        "approval_not_pending"
    );
}

#[tokio::test]
async fn team_05_the_member_being_suspended_or_removed_never_decides_it_even_with_two_owners() {
    let pool = pool().await;
    for (n, kind) in [(40, "suspend"), (50, "remove")] {
        let a = user(n).await;
        let org = testing::seed_organization(&options().await, a.user_id, "active").await;
        let b = member(org, n + 1, "owner").await;
        let as_b = bound(&pool, &b, org).await;

        // Two Owners remain; a asks to end b's membership. The rule that lets
        // the member approve their own demotion does not reach this.
        let (approval, _) = open_request_of(&pool, org, a.user_id, Some(b.user_id), kind).await;
        let k = key();
        testing::seed_step_up(&options().await, &as_b, "decide_approval", k).await;
        assert_eq!(
            refused(
                db::decide_approval(
                    &pool,
                    &as_b,
                    k,
                    "req",
                    approval,
                    Verdict::Approve,
                    &reason()
                )
                .await
            ),
            "self_approval",
            "{kind}: the member never approves"
        );
        assert_eq!(
            refused(
                db::decide_approval(
                    &pool,
                    &as_b,
                    key(),
                    "req",
                    approval,
                    Verdict::Reject,
                    &reason()
                )
                .await
            ),
            "self_approval",
            "{kind}: nor rejects"
        );
        assert!(decided_events(org).await.is_empty());
    }
}

/// Task 32 (2 Jan 2027): a role-change request stays open for seven days.
#[tokio::test]
async fn team_05_a_role_change_older_than_seven_days_is_not_listed_or_decided() {
    let pool = pool().await;
    let a = user(150).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 151, "owner").await;
    let manager = member(org, 152, "manager").await;
    let as_b = bound(&pool, &b, org).await;
    let (approval, _) = open_request(&pool, org, a.user_id, Some(manager.user_id)).await;
    let age = async |days: i32| {
        let mut conn = superuser().await;
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE workflow.approval_requests \
             SET created_at = created_at - make_interval(days => $2) WHERE id = $1",
        )
        .bind(approval)
        .bind(days)
        .execute(&mut conn)
        .await
        .unwrap();
    };

    age(6).await;
    assert_eq!(db::list_approvals(&pool, &as_b).await.unwrap().len(), 1);
    age(1).await;
    assert!(db::list_approvals(&pool, &as_b).await.unwrap().is_empty());
    for verdict in [Verdict::Approve, Verdict::Reject] {
        let k = key();
        testing::seed_step_up(&options().await, &as_b, "decide_approval", k).await;
        assert_eq!(
            refused(
                db::decide_approval(&pool, &as_b, k, "req", approval, verdict, &reason()).await
            ),
            "approval_expired"
        );
    }
    assert!(decided_events(org).await.is_empty());
}

/// The seven days count from when organization recorded the request, however
/// late the worker brings it.
#[tokio::test]
async fn team_05_the_seven_days_count_from_when_the_change_was_asked_for() {
    let pool = pool().await;
    let a = user(160).await;
    let org = testing::seed_organization(&options().await, a.user_id, "active").await;
    let b = member(org, 161, "owner").await;
    let as_b = bound(&pool, &b, org).await;
    let request = Uuid::now_v7();
    let asked_at: String = sqlx::query_scalar(
        "SELECT to_char((clock_timestamp() - interval '7 days') AT TIME ZONE 'UTC', \
                        'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let requested = event(
        org,
        "role_change.requested",
        request,
        json!({
            "request_id": request,
            "kind": "invitation",
            "subject_user_id": null,
            "requested_by_user_id": a.user_id,
            "requested_at": asked_at,
        }),
    );
    consumers::role_change_requested(&pool, &requested)
        .await
        .unwrap();
    let approval: Uuid =
        sqlx::query_scalar("SELECT id FROM workflow.approval_requests WHERE subject_id = $1")
            .bind(request)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert!(db::list_approvals(&pool, &as_b).await.unwrap().is_empty());
    let k = key();
    testing::seed_step_up(&options().await, &as_b, "decide_approval", k).await;
    assert_eq!(
        refused(
            db::decide_approval(
                &pool,
                &as_b,
                k,
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        "approval_expired"
    );
}
