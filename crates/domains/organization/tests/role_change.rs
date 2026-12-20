//! TEAM-05 (01; decided by Mwapsam 19 Dec 2026) against real PostgreSQL with
//! the real roles: with two or more active Owners, changing another Owner's
//! role and any change to or from Finance, inviting included, opens a
//! role-change request for an independent Owner to approve; a sole Owner
//! acts alone. Both need the caller's action-bound step-up (CR-5). The
//! approval itself is workflow's: here its decision arrives as
//! `apply_role_change` would receive it from `approval.decided`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_organization_role_change_test`.
//! Each test seeds its own users and organizations.

use scanpay_organization::{
    db::team::{self, RoleChangeDecision, StatusChange},
    domain::team::Role,
};
use scanpay_tx::{
    CommandError, Completed, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId, PhoneE164};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_organization_role_change_test"))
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

/// The phone `testing::seed_user` gives user `n`.
fn phone(n: u32) -> PhoneE164 {
    format!("+2609700{n:05}").parse().unwrap()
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

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result {
        Ok(Completed {
            outcome: Outcome::Succeeded(value),
            ..
        }) => value,
        other => panic!("expected a success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn uuid(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

/// A step-up result for `caller`'s command `action` with key `key(n)`, as
/// `POST /v1/sessions/step-up` records one.
async fn step_up(caller: &SignedIn, org: OrganizationId, action: &str, n: u32) {
    sqlx::query(
        "INSERT INTO shared.step_up_results \
         (id, user_id, session_id, organization_id, action, request_key, completed_at, expires_at) \
         SELECT $1, $2, $3, $4, $5, $6, at, at + interval '2 minutes' \
         FROM (SELECT clock_timestamp() AS at) AS instant",
    )
    .bind(Uuid::now_v7())
    .bind(caller.user_id())
    .bind(caller.session_id())
    .bind(org.as_uuid())
    .bind(action)
    .bind(key(n).as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn role_change(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    membership: Uuid,
    role: Role,
) -> Result<Completed, CommandError> {
    team::change_member_role(pool, caller, key(n), "req-team-05", membership, role).await
}

async fn invite(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    to: u32,
    role: Role,
) -> Result<Completed, CommandError> {
    team::invite_member(pool, caller, key(n), "req-team-05", &phone(to), role).await
}

async fn membership_of(org: OrganizationId, user: Uuid) -> (Uuid, String) {
    sqlx::query_as(
        "SELECT id, role_code FROM organization.memberships \
         WHERE organization_id = $1 AND user_id = $2 AND status IN ('active', 'suspended')",
    )
    .bind(org.as_uuid())
    .bind(user)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// A request's status, approval and lapse reason.
async fn request(id: Uuid) -> (String, Option<Uuid>, Option<String>) {
    sqlx::query_as(
        "SELECT status, approval_ref, lapse_reason FROM organization.role_change_requests \
         WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn events(org: OrganizationId, kind: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload FROM shared.outbox_events WHERE organization_id = $1 \
         AND event_type = $2 ORDER BY occurred_at, aggregate_version",
    )
    .bind(org.as_uuid())
    .bind(kind)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

async fn invitations_to(org: OrganizationId, to: u32) -> Vec<(String, Uuid)> {
    sqlx::query_as(
        "SELECT role_code, invited_by_user_id FROM organization.invitations \
         WHERE organization_id = $1 AND phone_e164 = $2 AND status = 'pending'",
    )
    .bind(org.as_uuid())
    .bind(phone(to).as_str())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

/// workflow's decision on request `request_id`, as `approval.decided` (event
/// `event`) carries it.
async fn decide(
    pool: &PgPool,
    org: OrganizationId,
    event: u32,
    request_id: Uuid,
    approved: bool,
    by: Uuid,
) -> Result<Completed, CommandError> {
    let decision = RoleChangeDecision {
        approval_id: Uuid::now_v7(),
        request_id,
        approved,
        decided_by_user_id: by,
    };
    team::apply_role_change(pool, org, key(event).as_uuid(), "req-approval", decision).await
}

#[tokio::test]
async fn team_05_a_sole_owner_promotes_and_invites_as_owner_or_finance_alone_with_step_up() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = shop(&owner).await;
    let manager = member(org, 2, "manager").await;
    let as_owner = bound(&pool, &owner, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;

    assert_eq!(
        refused(role_change(&pool, &as_owner, 10, manager_m, Role::Owner).await),
        "step_up_required"
    );
    step_up(&as_owner, org, "invite_member", 11).await;
    assert_eq!(
        refused(role_change(&pool, &as_owner, 11, manager_m, Role::Owner).await),
        "step_up_required",
        "a step-up for another command"
    );
    step_up(&as_owner, org, "change_member_role", 12).await;
    let changed = succeeded(role_change(&pool, &as_owner, 12, manager_m, Role::Owner).await);
    assert_eq!(changed["role_code"], "owner");
    assert_eq!(changed["status"], "applied");
    assert_eq!(membership_of(org, manager.user_id).await.1, "owner");
    assert_eq!(events(org, "membership.role_changed").await.len(), 1);
    assert!(
        events(org, "role_change.requested").await.is_empty(),
        "no request"
    );

    // Two Owners now: the sole-Owner exception no longer applies.
    let other = user(3).await;
    testing::seed_member(&options().await, org, other.user_id, "cashier", "active").await;
    let (cashier_m, _) = membership_of(org, other.user_id).await;
    step_up(&as_owner, org, "change_member_role", 13).await;
    assert_eq!(
        succeeded(role_change(&pool, &as_owner, 13, cashier_m, Role::Finance).await)["status"],
        "pending_approval"
    );

    let solo = user(4).await;
    let solo_org = shop(&solo).await;
    member(solo_org, 5, "cashier").await;
    let as_solo = bound(&pool, &solo, solo_org).await;
    assert_eq!(
        refused(invite(&pool, &as_solo, 14, 6, Role::Finance).await),
        "step_up_required"
    );
    step_up(&as_solo, solo_org, "invite_member", 15).await;
    assert_eq!(
        succeeded(invite(&pool, &as_solo, 15, 6, Role::Finance).await)["status"],
        "applied"
    );
    assert_eq!(
        invitations_to(solo_org, 6).await,
        vec![("finance".to_owned(), solo.user_id)]
    );
}

#[tokio::test]
async fn team_05_with_two_owners_a_guarded_change_opens_a_request_for_another_owner() {
    let pool = pool().await;
    let a = user(20).await;
    let org = shop(&a).await;
    let b = member(org, 21, "owner").await;
    let manager = member(org, 22, "manager").await;
    let cashier = member(org, 23, "cashier").await;
    let as_a = bound(&pool, &a, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;
    let (cashier_m, _) = membership_of(org, cashier.user_id).await;
    let (b_m, _) = membership_of(org, b.user_id).await;

    assert_eq!(
        refused(role_change(&pool, &as_a, 30, manager_m, Role::Finance).await),
        "step_up_required"
    );
    step_up(&as_a, org, "change_member_role", 31).await;
    let pending = succeeded(role_change(&pool, &as_a, 31, manager_m, Role::Finance).await);
    assert_eq!(pending["status"], "pending_approval");
    let request_id = uuid(&pending["request_id"]);
    assert_eq!(
        request(request_id).await,
        ("pending".to_owned(), None, None)
    );
    assert_eq!(
        membership_of(org, manager.user_id).await.1,
        "manager",
        "nothing changes before the approval"
    );
    let requested = events(org, "role_change.requested").await;
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0]["request_id"], request_id.to_string());
    assert_eq!(requested[0]["subject_user_id"], manager.user_id.to_string());
    assert_eq!(requested[0]["requested_by_user_id"], a.user_id.to_string());
    assert_eq!(requested[0]["to_role_code"], "finance");
    assert!(
        requested[0].get("phone_e164").is_none(),
        "no phone in the event"
    );

    step_up(&as_a, org, "change_member_role", 32).await;
    assert_eq!(
        refused(role_change(&pool, &as_a, 32, manager_m, Role::Owner).await),
        "role_change_pending",
        "one pending request per member"
    );
    step_up(&as_a, org, "change_member_role", 33).await;
    assert_eq!(
        succeeded(role_change(&pool, &as_a, 33, b_m, Role::Manager).await)["status"],
        "pending_approval",
        "changing another Owner's role"
    );
    step_up(&as_a, org, "invite_member", 34).await;
    let invited = succeeded(invite(&pool, &as_a, 34, 24, Role::Owner).await);
    assert_eq!(invited["status"], "pending_approval");
    assert!(
        invitations_to(org, 24).await.is_empty(),
        "no invitation yet"
    );
    let requested = events(org, "role_change.requested").await;
    assert_eq!(requested[2]["kind"], "invitation");
    assert!(requested[2]["subject_user_id"].is_null());
    step_up(&as_a, org, "invite_member", 35).await;
    assert_eq!(
        refused(invite(&pool, &as_a, 35, 24, Role::Finance).await),
        "role_change_pending",
        "one pending request per phone"
    );

    // Unguarded changes are made as before, with no step-up.
    assert_eq!(
        succeeded(role_change(&pool, &as_a, 36, cashier_m, Role::Viewer).await)["status"],
        "applied"
    );
}

#[tokio::test]
async fn team_05_an_approved_request_is_applied_once_by_its_decision() {
    let pool = pool().await;
    let a = user(40).await;
    let org = shop(&a).await;
    let b = member(org, 41, "owner").await;
    let manager = member(org, 42, "manager").await;
    let as_a = bound(&pool, &a, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;

    step_up(&as_a, org, "change_member_role", 50).await;
    let request_id = uuid(
        &succeeded(role_change(&pool, &as_a, 50, manager_m, Role::Finance).await)["request_id"],
    );
    let applied = succeeded(decide(&pool, org, 51, request_id, true, b.user_id).await);
    assert_eq!(applied["status"], "applied");
    assert_eq!(membership_of(org, manager.user_id).await.1, "finance");
    let (status, approval, _) = request(request_id).await;
    assert_eq!(status, "applied");
    assert!(approval.is_some());
    let (actor, approval_ref): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_kind, approval_request_ref FROM organization.membership_transitions \
         WHERE membership_id = $1 AND transition_type = 'role_changed'",
    )
    .bind(manager_m)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((actor.as_str(), approval_ref), ("system", approval));
    let changed = events(org, "membership.role_changed").await;
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["to_role_code"], "finance");

    let replay = decide(&pool, org, 51, request_id, true, b.user_id)
        .await
        .unwrap();
    assert!(replay.replayed, "a redelivery replays");
    assert_eq!(events(org, "membership.role_changed").await.len(), 1);

    step_up(&as_a, org, "invite_member", 52).await;
    let invitation =
        uuid(&succeeded(invite(&pool, &as_a, 52, 43, Role::Owner).await)["request_id"]);
    succeeded(decide(&pool, org, 53, invitation, true, b.user_id).await);
    assert_eq!(
        invitations_to(org, 43).await,
        vec![("owner".to_owned(), a.user_id)],
        "invited by the requester, once approved"
    );
    assert_eq!(request(invitation).await.0, "applied");
}

#[tokio::test]
async fn team_05_a_rejected_request_or_one_that_fails_its_recheck_changes_nothing() {
    let pool = pool().await;
    let a = user(60).await;
    let org = shop(&a).await;
    let b = member(org, 61, "owner").await;
    let manager = member(org, 62, "manager").await;
    let finance = member(org, 63, "finance").await;
    let as_a = bound(&pool, &a, org).await;
    let as_b = bound(&pool, &b, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;
    let (finance_m, _) = membership_of(org, finance.user_id).await;

    step_up(&as_a, org, "change_member_role", 70).await;
    let rejected = uuid(
        &succeeded(role_change(&pool, &as_a, 70, manager_m, Role::Finance).await)["request_id"],
    );
    assert_eq!(
        succeeded(decide(&pool, org, 71, rejected, false, b.user_id).await)["status"],
        "rejected"
    );
    assert_eq!(request(rejected).await.0, "rejected");
    assert_eq!(membership_of(org, manager.user_id).await.1, "manager");

    step_up(&as_a, org, "change_member_role", 72).await;
    let stale =
        uuid(&succeeded(role_change(&pool, &as_a, 72, manager_m, Role::Owner).await)["request_id"]);
    succeeded(role_change(&pool, &as_a, 73, manager_m, Role::Cashier).await);
    assert_eq!(
        succeeded(decide(&pool, org, 74, stale, true, b.user_id).await)["status"],
        "lapsed"
    );
    assert_eq!(request(stale).await.2.as_deref(), Some("member_changed"));
    assert_eq!(membership_of(org, manager.user_id).await.1, "cashier");

    step_up(&as_a, org, "change_member_role", 75).await;
    let orphan = uuid(
        &succeeded(role_change(&pool, &as_a, 75, finance_m, Role::Viewer).await)["request_id"],
    );
    let (a_m, _) = membership_of(org, a.user_id).await;
    succeeded(
        team::change_member_status(&pool, &as_b, key(76), "req", a_m, StatusChange::Suspend).await,
    );
    assert_eq!(
        succeeded(decide(&pool, org, 77, orphan, true, b.user_id).await)["status"],
        "lapsed"
    );
    assert_eq!(
        request(orphan).await.2.as_deref(),
        Some("requester_not_owner")
    );
    assert_eq!(membership_of(org, finance.user_id).await.1, "finance");
}

#[tokio::test]
async fn team_05_the_requester_withdraws_a_pending_request() {
    let pool = pool().await;
    let a = user(80).await;
    let org = shop(&a).await;
    let b = member(org, 81, "owner").await;
    let manager = member(org, 82, "manager").await;
    let as_a = bound(&pool, &a, org).await;
    let as_b = bound(&pool, &b, org).await;
    let as_manager = bound(&pool, &manager, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;

    step_up(&as_a, org, "change_member_role", 90).await;
    let request_id = uuid(
        &succeeded(role_change(&pool, &as_a, 90, manager_m, Role::Finance).await)["request_id"],
    );

    let listed = team::list_role_change_requests(&pool, &as_b).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].request_id, request_id);
    assert_eq!(listed[0].to_role_code, "finance");
    assert!(matches!(
        team::list_role_change_requests(&pool, &as_manager).await,
        Err(CommandError::Refused("not_permitted"))
    ));

    let withdraw = |caller: SignedIn, n: u32, id: Uuid| {
        let pool = pool.clone();
        async move { team::withdraw_role_change(&pool, &caller, key(n), "req", id).await }
    };
    assert_eq!(
        refused(withdraw(as_b.clone(), 91, request_id).await),
        "not_permitted",
        "only its requester"
    );
    assert_eq!(
        succeeded(withdraw(as_a.clone(), 92, request_id).await)["status"],
        "withdrawn"
    );
    assert_eq!(request(request_id).await.0, "withdrawn");
    let withdrawn = events(org, "role_change.withdrawn").await;
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(withdrawn[0]["request_id"], request_id.to_string());
    assert_eq!(
        refused(withdraw(as_a.clone(), 93, request_id).await),
        "request_not_pending"
    );
    assert_eq!(
        refused(decide(&pool, org, 94, request_id, true, b.user_id).await),
        "request_not_pending",
        "a late approval applies nothing"
    );
    assert_eq!(membership_of(org, manager.user_id).await.1, "manager");
    assert!(
        team::list_role_change_requests(&pool, &as_b)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn r08_another_organizations_request_is_out_of_reach() {
    let pool = pool().await;
    let a = user(100).await;
    let org = shop(&a).await;
    member(org, 101, "owner").await;
    let manager = member(org, 102, "manager").await;
    let as_a = bound(&pool, &a, org).await;
    let (manager_m, _) = membership_of(org, manager.user_id).await;
    step_up(&as_a, org, "change_member_role", 110).await;
    let request_id = uuid(
        &succeeded(role_change(&pool, &as_a, 110, manager_m, Role::Finance).await)["request_id"],
    );

    let elsewhere = user(103).await;
    let other_org = shop(&elsewhere).await;
    let as_elsewhere = bound(&pool, &elsewhere, other_org).await;
    assert_eq!(
        refused(
            team::withdraw_role_change(&pool, &as_elsewhere, key(111), "req", request_id).await
        ),
        "request_not_found"
    );
    assert!(
        team::list_role_change_requests(&pool, &as_elsewhere)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        refused(decide(&pool, other_org, 112, request_id, true, elsewhere.user_id).await),
        "request_not_found"
    );
    assert_eq!(request(request_id).await.0, "pending");
}
