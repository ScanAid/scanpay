//! Approvals decided at a till with a manager's PIN (slice 2; ADR-018,
//! decided by Mwapsam 26 Dec 2026: a manager's PIN at an enrolled terminal is
//! a step-up for one command; R7 kept) against real PostgreSQL with the real
//! roles. Shared checks the PIN and builds the `Terminal`; here the test
//! builds it directly, as shared would after the PIN checked out.
//!
//! - `list_approvals_at_till`: the till finds the pending request for a
//!   subject it knows (its till session, a refund it asked for);
//! - `decide_approval_at_till`: the PIN's owner decides it, exactly as with
//!   their own token, audited with the till's cashier session and device;
//!   never their own request (R7);
//! - `view_approval_at_till`: the PIN's owner sees what they would decide.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_workflow_till_test`.

use scanpay_tx::{
    Cashier, CommandError, Completed, OutboxEvent, Outcome, Terminal, authenticate_cashier,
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
        .get_or_init(|| testing::database("scanpay_workflow_till_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = testing::seed_user(&options().await, n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

/// An organization with a till where `cashier` (a new Cashier) is signed in.
async fn shop(pool: &PgPool, n: u32) -> (OrganizationId, SeededUser, Cashier) {
    let options = options().await;
    let owner = testing::seed_user(&options, n).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let cashier_user = member(org, n + 1, "cashier").await;
    let till = testing::seed_till(&options, org).await;
    let device = testing::seed_device(&options, org, till, &[n as u8; 8]).await;
    let seeded = testing::seed_cashier_session(&options, &cashier_user, org, device).await;
    let cashier = authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap();
    (org, cashier_user, cashier)
}

fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

fn reason() -> Reason {
    Reason::parse("receipt and goods checked").unwrap()
}

fn outcome(result: Result<Completed, CommandError>) -> Result<Value, String> {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => Ok(value),
        Ok(Outcome::Refused(code)) => Err(code),
        Err(CommandError::Refused(code)) => Err(code.to_owned()),
        other => panic!("{other:?}"),
    }
}

/// A pending cash refund approval `requester` asked for.
async fn refund_request(pool: &PgPool, org: OrganizationId, requester: Uuid) -> Uuid {
    let refund = Uuid::now_v7();
    let event = OutboxEvent {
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
    };
    consumers::cash_refund_requested(pool, &event)
        .await
        .unwrap();
    refund
}

#[tokio::test]
async fn slice_2_a_managers_pin_at_the_till_decides_the_cashiers_refund() {
    let pool = pool().await;
    let (org, cashier_user, cashier) = shop(&pool, 1).await;
    let manager = member(org, 3, "manager").await;
    let refund = refund_request(&pool, org, cashier_user.user_id).await;

    let found = db::list_approvals_at_till(&pool, &cashier, refund)
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].kind.as_str(), found[0].subject_id),
        ("cash_refund", refund)
    );
    let approval = found[0].approval_id;
    assert!(
        db::list_approvals_at_till(&pool, &cashier, Uuid::now_v7())
            .await
            .unwrap()
            .is_empty()
    );

    let at_till = Terminal::at_till(&cashier, manager.user_id);
    let k = key();
    let decided = outcome(
        db::decide_approval_at_till(
            &pool,
            &at_till,
            k,
            "req",
            approval,
            Verdict::Approve,
            &reason(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(decided["status"], "approved");
    let again = db::decide_approval_at_till(
        &pool,
        &at_till,
        k,
        "req",
        approval,
        Verdict::Approve,
        &reason(),
    )
    .await
    .unwrap();
    assert!(again.replayed);

    let (decider, session, device): (Uuid, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT r.decided_by_user_id, a.session_ref, a.device_ref \
         FROM workflow.approval_requests r \
         JOIN shared.audit_records a ON a.target_id = r.id AND a.action = 'approve_request' \
         WHERE r.id = $1",
    )
    .bind(approval)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (decider, session, device),
        (
            manager.user_id,
            Some(cashier.cashier_session_id()),
            Some(cashier.device_id())
        )
    );
    assert!(
        db::list_approvals_at_till(&pool, &cashier, refund)
            .await
            .unwrap()
            .is_empty(),
        "only pending requests are listed"
    );
}

#[tokio::test]
async fn slice_2_r7_the_cashiers_own_pin_never_decides_their_own_refund() {
    let pool = pool().await;
    let (org, cashier_user, cashier) = shop(&pool, 10).await;
    let owner_like = member(org, 12, "manager").await;
    let refund = refund_request(&pool, org, owner_like.user_id).await;
    let approval = db::list_approvals_at_till(&pool, &cashier, refund)
        .await
        .unwrap()[0]
        .approval_id;

    // The manager who asked can't decide it with their PIN either.
    assert_eq!(
        outcome(
            db::decide_approval_at_till(
                &pool,
                &Terminal::at_till(&cashier, owner_like.user_id),
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason()
            )
            .await
        ),
        Err("self_approval".to_owned())
    );
    // A cashier's PIN lacks cash.approve.
    assert_eq!(
        outcome(
            db::decide_approval_at_till(
                &pool,
                &Terminal::at_till(&cashier, cashier_user.user_id),
                key(),
                "req",
                approval,
                Verdict::Reject,
                &reason()
            )
            .await
        ),
        Err("not_permitted".to_owned())
    );
}

#[tokio::test]
async fn slice_2_another_organizations_subject_is_not_found_at_the_till() {
    let pool = pool().await;
    let (_, _, cashier) = shop(&pool, 20).await;
    let (other, other_cashier, _) = shop(&pool, 30).await;
    let refund = refund_request(&pool, other, other_cashier.user_id).await;
    assert!(
        db::list_approvals_at_till(&pool, &cashier, refund)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Slice 2: a lost reply. The decision saved, the till's session ended;
/// after signing in again, the same request with the same key (the PIN typed
/// again) replays it.
#[tokio::test]
async fn slice_2_a_lost_reply_is_replayed_after_signing_in_again() {
    let pool = pool().await;
    let (org, cashier_user, cashier) = shop(&pool, 40).await;
    let manager = member(org, 43, "manager").await;
    let refund = refund_request(&pool, org, cashier_user.user_id).await;
    let approval = db::list_approvals_at_till(&pool, &cashier, refund)
        .await
        .unwrap()[0]
        .approval_id;
    let k = key();
    outcome(
        db::decide_approval_at_till(
            &pool,
            &Terminal::at_till(&cashier, manager.user_id),
            k,
            "req",
            approval,
            Verdict::Approve,
            &reason(),
        )
        .await,
    )
    .unwrap();
    let again_in =
        testing::seed_cashier_session(&options().await, &cashier_user, org, cashier.device_id())
            .await;
    let new_cashier = authenticate_cashier(&pool, &again_in.token)
        .await
        .unwrap()
        .unwrap();
    let replayed = db::decide_approval_at_till(
        &pool,
        &Terminal::at_till(&new_cashier, manager.user_id),
        k,
        "req",
        approval,
        Verdict::Approve,
        &reason(),
    )
    .await
    .unwrap();
    assert!(replayed.replayed);
    assert!(matches!(replayed.outcome, Outcome::Succeeded(_)));
}

/// A pending variance request of K5 short, counted by `counter`: its till
/// session.
async fn variance_request(pool: &PgPool, org: OrganizationId, counter: Uuid) -> Uuid {
    let session = Uuid::now_v7();
    let event = OutboxEvent {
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
            "count_id": Uuid::now_v7(),
            "currency": "ZMW",
            "variance_minor": -500,
            "counted_by_user_id": counter,
        }),
        attempts: 0,
    };
    consumers::till_session_variance_held(pool, &event)
        .await
        .unwrap();
    session
}

/// Mwapsam, 1 Jan 2027: a cashier who knew how much the count is out could
/// count again to match it. The till still finds the request to decide.
#[tokio::test]
async fn accountability_a_cashier_finds_their_variance_request_without_its_amount() {
    let pool = pool().await;
    let (org, cashier_user, cashier) = shop(&pool, 90).await;
    let session = variance_request(&pool, org, cashier_user.user_id).await;
    let amount = async |who: &Cashier, subject: Uuid| {
        let found = db::list_approvals_at_till(&pool, who, subject).await;
        found.unwrap()[0].amount_minor
    };
    assert_eq!(amount(&cashier, session).await, None);
    // A refund's amount is what the cashier asked for, so it stays.
    let refund = refund_request(&pool, org, cashier_user.user_id).await;
    assert_eq!(amount(&cashier, refund).await, Some(1_500));
    // A manager signed in at the till sees what they decide.
    let manager = member(org, 93, "manager").await;
    let options = options().await;
    let till = testing::seed_till(&options, org).await;
    let device = testing::seed_device(&options, org, till, &[93; 8]).await;
    let seeded = testing::seed_cashier_session(&options, &manager, org, device).await;
    let manager = authenticate_cashier(&pool, &seeded.token).await;
    let manager = manager.unwrap().unwrap();
    assert_eq!(amount(&manager, session).await, Some(-500));
}

/// Review of pull request 34 (Mwapsam, 1 Jan 2027): a manager sees how much
/// the count is out before deciding it with their PIN at a cashier's till.
#[tokio::test]
async fn accountability_a_managers_pin_at_the_till_shows_the_difference_they_decide() {
    let pool = pool().await;
    let (org, cashier_user, cashier) = shop(&pool, 100).await;
    let manager = member(org, 103, "manager").await;
    let session = variance_request(&pool, org, cashier_user.user_id).await;
    let found = db::list_approvals_at_till(&pool, &cashier, session).await;
    let approval = found.unwrap()[0].approval_id;
    let view = async |who: Uuid, approval: Uuid| {
        let at_till = Terminal::at_till(&cashier, who);
        match db::view_approval_at_till(&pool, &at_till, approval).await {
            Ok(seen) => Ok((seen.approval_id, seen.amount_minor)),
            Err(CommandError::Refused(code)) => Err(code),
            Err(other) => panic!("{other:?}"),
        }
    };
    assert_eq!(
        view(manager.user_id, approval).await,
        Ok((approval, Some(-500)))
    );
    assert_eq!(
        view(cashier_user.user_id, approval).await,
        Err("not_permitted"),
        "never the cashier, whatever their PIN"
    );
    assert_eq!(
        view(manager.user_id, Uuid::now_v7()).await,
        Err("approval_not_found")
    );
    // Another organization's is unknown.
    let (other, their_cashier, _) = shop(&pool, 110).await;
    let theirs = variance_request(&pool, other, their_cashier.user_id).await;
    let theirs: Uuid =
        sqlx::query_scalar("SELECT id FROM workflow.approval_requests WHERE subject_id = $1")
            .bind(theirs)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(
        view(manager.user_id, theirs).await,
        Err("approval_not_found")
    );
    // Once decided there is nothing to show.
    let at_till = Terminal::at_till(&cashier, manager.user_id);
    let (pin_of, no) = (&at_till, Verdict::Reject);
    outcome(
        db::decide_approval_at_till(&pool, pin_of, key(), "req", approval, no, &reason()).await,
    )
    .unwrap();
    assert_eq!(
        view(manager.user_id, approval).await,
        Err("approval_not_pending")
    );
    // Nor at a till nobody is signed in at any more.
    sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'ended', ended_at = clock_timestamp(), \
         ended_reason = 'signed_out', version = version + 1 WHERE id = $1",
    )
    .bind(cashier.cashier_session_id())
    .execute(&mut replica().await)
    .await
    .unwrap();
    assert_eq!(
        view(manager.user_id, approval).await,
        Err("session_not_active")
    );
}

/// A superuser connection with triggers off.
async fn replica() -> PgConnection {
    let mut conn = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// V5 (task 47, 2 Jan 2027): a refund of a Restaurant bill is found, seen and
/// approved with a manager's PIN at the till, never by who asked for it.
#[tokio::test]
async fn v5_a_managers_pin_at_the_till_decides_a_bill_refund() {
    let pool = pool().await;
    let (org, waiter, cashier) = shop(&pool, 120).await;
    let manager = member(org, 123, "manager").await;
    let asked = async |requester: Uuid| {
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
                "requested_by_user_id": requester,
            }),
            attempts: 0,
        };
        consumers::bill_refund_requested(&pool, &event)
            .await
            .unwrap();
        let found = db::list_approvals_at_till(&pool, &cashier, refund)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].kind.as_str(), found[0].amount_minor),
            ("bill_refund", Some(2_500))
        );
        found[0].approval_id
    };
    let at_till = Terminal::at_till(&cashier, manager.user_id);
    let decide = async |approval: Uuid| {
        outcome(
            db::decide_approval_at_till(
                &pool,
                &at_till,
                key(),
                "req",
                approval,
                Verdict::Approve,
                &reason(),
            )
            .await,
        )
    };
    let approval = asked(waiter.user_id).await;
    let seen = db::view_approval_at_till(&pool, &at_till, approval)
        .await
        .unwrap();
    assert_eq!(seen.amount_minor, Some(2_500));
    assert_eq!(decide(approval).await.unwrap()["status"], "approved");

    let own = asked(manager.user_id).await;
    assert!(
        decide(own).await.is_err(),
        "a manager never approves their own request"
    );
}
