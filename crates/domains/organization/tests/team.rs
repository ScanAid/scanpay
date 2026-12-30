//! The team (USR, TEAM; DEC-31; decided by Mwapsam 19 Dec 2026: invite by
//! phone, the invitee accepts) against real PostgreSQL with the real roles:
//! `invite_member`, `revoke_invitation`, `list_invitations`,
//! `my_invitations`, `accept_invitation`, `list_members`,
//! `change_member_role` and `change_member_status`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_organization_team_test`.
//! Each test seeds its own users and organizations.

use scanpay_organization::{
    db::team::{self, StatusChange},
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
        .get_or_init(|| testing::database("scanpay_organization_team_test"))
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

/// The user's own session, bound to no organization.
async fn unbound(pool: &PgPool, user: &SeededUser) -> SignedIn {
    authenticate(pool, &user.token).await.unwrap().unwrap()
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

async fn invite(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    to: u32,
    role: Role,
) -> Result<Completed, CommandError> {
    team::invite_member(pool, caller, key(n), "req-team", &phone(to), role).await
}

async fn accept(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    invitation: Uuid,
) -> Result<Completed, CommandError> {
    team::accept_invitation(pool, caller, key(n), "req-team", invitation).await
}

async fn membership_of(org: OrganizationId, user: Uuid) -> Option<(Uuid, String, String)> {
    sqlx::query_as(
        "SELECT id, role_code, status FROM organization.memberships \
         WHERE organization_id = $1 AND user_id = $2 AND status IN ('active', 'suspended')",
    )
    .bind(org.as_uuid())
    .bind(user)
    .fetch_optional(&mut superuser().await)
    .await
    .unwrap()
}

async fn events(org: OrganizationId, kind: &str) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT payload FROM shared.outbox_events WHERE organization_id = $1 \
         AND event_type = $2 ORDER BY aggregate_version",
    )
    .bind(org.as_uuid())
    .bind(kind)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn team_01_an_owner_invites_a_phone_and_its_holder_accepts_once() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = shop(&owner).await;
    let as_owner = bound(&pool, &owner, org).await;
    let invitee = user(2).await;

    let invited = succeeded(invite(&pool, &as_owner, 1, 2, Role::Cashier).await);
    let invitation = uuid(&invited["invitation_id"]);
    assert_eq!(invited["role_code"], "cashier");
    assert!(
        invited.get("phone_e164").is_none(),
        "the stored result keeps no phone"
    );

    let as_invitee = unbound(&pool, &invitee).await;
    let mine = team::my_invitations(&pool, &as_invitee).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].invitation_id, invitation);
    assert_eq!(mine[0].organization_id, org.as_uuid());
    assert_eq!(mine[0].role_code, "cashier");
    assert!(!mine[0].organization_name.is_empty());

    let accepted = accept(&pool, &as_invitee, 2, invitation).await.unwrap();
    assert!(!accepted.replayed);
    let Outcome::Succeeded(result) = &accepted.outcome else {
        panic!("{:?}", accepted.outcome)
    };
    let (membership, role, status) = membership_of(org, invitee.user_id).await.unwrap();
    assert_eq!((role.as_str(), status.as_str()), ("cashier", "active"));
    assert_eq!(uuid(&result["membership_id"]), membership);
    assert_eq!(result["organization_id"], org.to_string());

    let again = accept(&pool, &as_invitee, 2, invitation).await.unwrap();
    assert!(again.replayed, "a retry with the same key replays");
    assert_eq!(again.outcome, accepted.outcome);
    assert_eq!(
        refused(accept(&pool, &as_invitee, 3, invitation).await),
        "invitation_not_pending",
        "an accepted invitation is accepted once"
    );
    assert!(
        team::my_invitations(&pool, &as_invitee)
            .await
            .unwrap()
            .is_empty()
    );

    let activated = events(org, "membership.activated").await;
    let last = activated.last().unwrap();
    assert_eq!(last["invitation_id"], invitation.to_string());
    assert_eq!(last["user_id"], invitee.user_id.to_string());
    assert_eq!(last["founding"], false);
    let (actor_kind, reason): (String, String) = sqlx::query_as(
        "SELECT actor_kind, reason_code FROM organization.membership_transitions \
         WHERE membership_id = $1",
    )
    .bind(membership)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (actor_kind.as_str(), reason.as_str()),
        ("member", "invitation_accepted")
    );

    let members = team::list_members(&pool, &as_owner, None).await.unwrap();
    let row = members
        .iter()
        .find(|m| m.membership_id == membership)
        .unwrap();
    assert_eq!(row.phone_e164.as_deref(), Some(phone(2).as_str()));
    assert_eq!(members.len(), 2);
}

#[tokio::test]
async fn team_members_are_listed_by_the_name_they_gave() {
    let pool = pool().await;
    let owner = user(80).await;
    let org = shop(&owner).await;
    let cashier = member(org, 81, "cashier").await;
    for (id, name) in [
        (owner.user_id, Some("Mwila Banda")),
        (cashier.user_id, None),
    ] {
        sqlx::query("UPDATE shared.users SET display_name = $2 WHERE id = $1")
            .bind(id)
            .bind(name)
            .execute(&mut superuser().await)
            .await
            .unwrap();
    }
    let as_owner = bound(&pool, &owner, org).await;
    let members = team::list_members(&pool, &as_owner, None).await.unwrap();
    let names: Vec<_> = members
        .iter()
        .map(|m| (m.user_id, m.display_name.as_deref()))
        .collect();
    assert_eq!(
        names,
        [
            (owner.user_id, Some("Mwila Banda")),
            (cashier.user_id, None)
        ],
        "a member without a name is still listed"
    );
}

#[tokio::test]
async fn dec31_who_may_invite_which_role() {
    let pool = pool().await;
    let owner = user(10).await;
    let org = shop(&owner).await;
    let as_owner = bound(&pool, &owner, org).await;

    // A sole Owner invites as Finance alone, with its step-up (TEAM-05;
    // tests/role_change.rs has the rest).
    assert_eq!(
        refused(invite(&pool, &as_owner, 9, 11, Role::Finance).await),
        "step_up_required"
    );
    testing::seed_step_up(&options().await, &as_owner, "invite_member", key(10)).await;
    succeeded(invite(&pool, &as_owner, 10, 11, Role::Finance).await);
    let manager = member(org, 12, "manager").await;
    let cashier = member(org, 13, "cashier").await;
    let as_manager = bound(&pool, &manager, org).await;
    let as_cashier = bound(&pool, &cashier, org).await;

    assert_eq!(
        refused(invite(&pool, &as_owner, 11, 14, Role::Owner).await),
        "step_up_required",
        "an Owner or Finance invitation needs the caller's step-up"
    );
    succeeded(invite(&pool, &as_owner, 12, 15, Role::Manager).await);
    succeeded(invite(&pool, &as_manager, 13, 16, Role::Viewer).await);
    succeeded(invite(&pool, &as_manager, 14, 17, Role::Cashier).await);
    assert_eq!(
        refused(invite(&pool, &as_manager, 15, 18, Role::Manager).await),
        "not_permitted"
    );
    assert_eq!(
        refused(invite(&pool, &as_cashier, 16, 18, Role::Cashier).await),
        "not_permitted"
    );
    assert_eq!(
        refused(invite(&pool, &as_manager, 17, 16, Role::Cashier).await),
        "invitation_pending",
        "one pending invitation per phone"
    );
}

#[tokio::test]
async fn an_invitation_is_for_its_phone_only_and_only_until_it_expires() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = shop(&owner).await;
    let as_owner = bound(&pool, &owner, org).await;
    let invitee = user(21).await;
    let stranger = user(22).await;
    let invitation =
        uuid(&succeeded(invite(&pool, &as_owner, 20, 21, Role::Viewer).await)["invitation_id"]);

    let as_stranger = unbound(&pool, &stranger).await;
    assert!(
        team::my_invitations(&pool, &as_stranger)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        refused(accept(&pool, &as_stranger, 21, invitation).await),
        "invitation_not_found"
    );

    // An invitation that has expired: created 8 days ago.
    let expired = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO organization.invitations \
         (id, organization_id, organization_name, phone_e164, role_code, status, \
          invited_by_user_id, created_at, expires_at, version) \
         VALUES ($1, $2, 'Shop', $3, 'viewer', 'pending', $4, \
                 clock_timestamp() - interval '8 days', clock_timestamp() - interval '1 day', 1)",
    )
    .bind(expired)
    .bind(org.as_uuid())
    .bind(phone(22).as_str())
    .bind(owner.user_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        team::my_invitations(&pool, &as_stranger)
            .await
            .unwrap()
            .is_empty(),
        "an expired invitation isn't offered"
    );
    assert_eq!(
        refused(accept(&pool, &as_stranger, 22, expired).await),
        "invitation_expired"
    );
    // Inviting the phone again replaces the expired one.
    succeeded(invite(&pool, &as_owner, 23, 22, Role::Viewer).await);
    let status: String =
        sqlx::query_scalar("SELECT status FROM organization.invitations WHERE id = $1")
            .bind(expired)
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(status, "expired");

    // Someone already in the organization can't join it twice.
    let existing = member(org, 24, "cashier").await;
    let twice =
        uuid(&succeeded(invite(&pool, &as_owner, 24, 24, Role::Viewer).await)["invitation_id"]);
    let as_existing = unbound(&pool, &existing).await;
    assert_eq!(
        refused(accept(&pool, &as_existing, 25, twice).await),
        "already_member"
    );
    let as_invitee = unbound(&pool, &invitee).await;
    let offered = team::my_invitations(&pool, &as_invitee).await.unwrap();
    assert_eq!(offered.len(), 1, "the invitee still has theirs");
    assert_eq!(offered[0].invitation_id, invitation);
}

#[tokio::test]
async fn invitations_are_listed_and_revoked_within_the_organization() {
    let pool = pool().await;
    let owner = user(30).await;
    let org = shop(&owner).await;
    let manager = member(org, 31, "manager").await;
    let as_owner = bound(&pool, &owner, org).await;
    let as_manager = bound(&pool, &manager, org).await;
    let cashier_invite =
        uuid(&succeeded(invite(&pool, &as_owner, 30, 32, Role::Cashier).await)["invitation_id"]);
    let manager_invite =
        uuid(&succeeded(invite(&pool, &as_owner, 31, 33, Role::Manager).await)["invitation_id"]);

    // An invitation to the manager's own phone from elsewhere isn't this
    // organization's.
    let other_owner = user(34).await;
    let other = shop(&other_owner).await;
    let as_other = bound(&pool, &other_owner, other).await;
    succeeded(invite(&pool, &as_other, 32, 31, Role::Viewer).await);

    let listed = team::list_invitations(&pool, &as_manager).await.unwrap();
    let mut ids: Vec<Uuid> = listed.iter().map(|i| i.invitation_id).collect();
    ids.sort();
    let mut expected = vec![cashier_invite, manager_invite];
    expected.sort();
    assert_eq!(ids, expected);
    let row = listed
        .iter()
        .find(|i| i.invitation_id == cashier_invite)
        .unwrap();
    assert_eq!(row.phone_e164, phone(32).as_str());
    assert!(!row.expired);

    assert_eq!(
        refused(team::revoke_invitation(&pool, &as_manager, key(33), "req", manager_invite).await),
        "not_permitted",
        "a Manager revokes only Cashier and Viewer invitations"
    );
    assert_eq!(
        refused(team::revoke_invitation(&pool, &as_other, key(34), "req", cashier_invite).await),
        "invitation_not_found"
    );
    let revoked = succeeded(
        team::revoke_invitation(&pool, &as_manager, key(35), "req", cashier_invite).await,
    );
    assert_eq!(revoked["status"], "revoked");
    assert_eq!(
        refused(team::revoke_invitation(&pool, &as_owner, key(36), "req", cashier_invite).await),
        "invitation_not_pending"
    );
    let revoke = |code: &str| ("revoke_invitation".to_owned(), code.to_owned());
    assert_eq!(
        testing::refusal_audits(&options().await, org, manager_invite).await,
        vec![revoke("not_permitted")],
        "each refusal is audited against the invitation it named (05 TX-8)"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, org, cashier_invite).await,
        vec![revoke("invitation_not_pending")]
    );
}

#[tokio::test]
async fn team_02_roles_change_and_members_are_suspended_reinstated_and_removed() {
    let pool = pool().await;
    let owner = user(40).await;
    let org = shop(&owner).await;
    let manager = member(org, 41, "manager").await;
    let cashier = member(org, 42, "cashier").await;
    let second_owner = member(org, 43, "owner").await;
    let as_owner = bound(&pool, &owner, org).await;
    let as_manager = bound(&pool, &manager, org).await;
    let (cashier_m, ..) = membership_of(org, cashier.user_id).await.unwrap();
    let (manager_m, ..) = membership_of(org, manager.user_id).await.unwrap();
    let (owner_m, ..) = membership_of(org, owner.user_id).await.unwrap();
    let (second_m, ..) = membership_of(org, second_owner.user_id).await.unwrap();

    let changed = succeeded(
        team::change_member_role(&pool, &as_manager, key(40), "req", cashier_m, Role::Viewer).await,
    );
    assert_eq!(changed["role_code"], "viewer");
    assert_eq!(
        refused(
            team::change_member_role(&pool, &as_manager, key(41), "req", cashier_m, Role::Manager)
                .await
        ),
        "not_permitted"
    );
    assert_eq!(
        refused(
            team::change_member_role(&pool, &as_owner, key(42), "req", cashier_m, Role::Owner)
                .await
        ),
        "step_up_required"
    );
    assert_eq!(
        refused(
            team::change_member_role(&pool, &as_owner, key(43), "req", cashier_m, Role::Viewer)
                .await
        ),
        "role_unchanged"
    );
    assert_eq!(
        refused(
            team::change_member_role(&pool, &as_manager, key(44), "req", manager_m, Role::Cashier)
                .await
        ),
        "own_membership"
    );
    let role = |code: &str| ("change_member_role".to_owned(), code.to_owned());
    assert_eq!(
        testing::refusal_audits(&options().await, org, cashier_m).await,
        vec![
            role("not_permitted"),
            role("step_up_required"),
            role("role_unchanged")
        ],
        "each refusal is audited against the membership it named (05 TX-8)"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, org, manager_m).await,
        vec![role("own_membership")]
    );
    let role_events = events(org, "membership.role_changed").await;
    assert_eq!(role_events.len(), 1);
    assert_eq!(role_events[0]["from_role_code"], "cashier");
    assert_eq!(role_events[0]["to_role_code"], "viewer");
    assert_eq!(role_events[0]["user_id"], cashier.user_id.to_string());

    let status =
        |n, id, change| team::change_member_status(&pool, &as_manager, key(n), "req", id, change);
    assert_eq!(
        succeeded(status(45, cashier_m, StatusChange::Suspend).await)["status"],
        "suspended"
    );
    assert_eq!(
        refused(status(46, cashier_m, StatusChange::Suspend).await),
        "member_not_active"
    );
    assert_eq!(
        succeeded(status(47, cashier_m, StatusChange::Reinstate).await)["status"],
        "active"
    );
    assert_eq!(
        refused(status(48, cashier_m, StatusChange::Reinstate).await),
        "member_not_suspended"
    );
    assert_eq!(
        refused(status(49, owner_m, StatusChange::Suspend).await),
        "not_permitted",
        "a Manager changes only Cashier and Viewer members"
    );
    assert_eq!(
        testing::refusal_audits(&options().await, org, owner_m).await,
        vec![(
            "change_member_status".to_owned(),
            "not_permitted".to_owned()
        )]
    );
    assert_eq!(
        succeeded(status(50, cashier_m, StatusChange::Remove).await)["status"],
        "revoked"
    );
    assert_eq!(
        refused(status(51, cashier_m, StatusChange::Reinstate).await),
        "member_not_found",
        "a removed membership has ended"
    );
    assert!(membership_of(org, cashier.user_id).await.is_none());

    assert_eq!(
        refused(
            team::change_member_status(
                &pool,
                &as_owner,
                key(52),
                "req",
                second_m,
                StatusChange::Remove,
            )
            .await
        ),
        "no_independent_owner",
        "with two Owners nobody could approve removing the other (TEAM-05, tests/role_change.rs)"
    );
    let status_events = events(org, "membership.status_changed").await;
    assert_eq!(status_events.len(), 3);
    assert_eq!(status_events[0]["to_status"], "suspended");
}

#[tokio::test]
async fn r08_members_of_another_organization_are_out_of_reach() {
    let pool = pool().await;
    let owner = user(60).await;
    let org = shop(&owner).await;
    let cashier = member(org, 61, "cashier").await;
    let (cashier_m, ..) = membership_of(org, cashier.user_id).await.unwrap();
    let other_owner = user(62).await;
    let other = shop(&other_owner).await;
    let as_other = bound(&pool, &other_owner, other).await;

    assert_eq!(
        refused(
            team::change_member_role(&pool, &as_other, key(60), "req", cashier_m, Role::Viewer)
                .await
        ),
        "member_not_found"
    );
    assert_eq!(
        refused(
            team::change_member_status(
                &pool,
                &as_other,
                key(61),
                "req",
                cashier_m,
                StatusChange::Remove
            )
            .await
        ),
        "member_not_found"
    );
    let theirs = team::list_members(&pool, &as_other, None).await.unwrap();
    assert_eq!(theirs.len(), 1, "only their own Owner");
    let as_cashier = bound(&pool, &cashier, org).await;
    assert!(matches!(
        team::list_members(&pool, &as_cashier, None).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}

/// The active Owners of `org`.
async fn active_owners(org: OrganizationId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM organization.memberships \
         WHERE organization_id = $1 AND status = 'active' AND role_code = 'owner'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// One change of one membership by `caller`.
#[derive(Debug, Clone, Copy)]
enum Change {
    Demote,
    Suspend,
    Remove,
}

async fn change(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    membership: Uuid,
    change: Change,
) -> Result<Completed, CommandError> {
    match change {
        Change::Demote => {
            team::change_member_role(
                pool,
                caller,
                key(n),
                "req-team-04",
                membership,
                Role::Manager,
            )
            .await
        }
        Change::Suspend => {
            team::change_member_status(
                pool,
                caller,
                key(n),
                "req-team-04",
                membership,
                StatusChange::Suspend,
            )
            .await
        }
        Change::Remove => {
            team::change_member_status(
                pool,
                caller,
                key(n),
                "req-team-04",
                membership,
                StatusChange::Remove,
            )
            .await
        }
    }
}

#[tokio::test]
async fn team_04_the_only_owner_cannot_demote_suspend_or_remove_themselves() {
    let pool = pool().await;
    let owner = user(100).await;
    let org = shop(&owner).await;
    member(org, 101, "manager").await;
    let as_owner = bound(&pool, &owner, org).await;
    let (own, ..) = membership_of(org, owner.user_id).await.unwrap();
    for (n, kind) in [
        (1001, Change::Demote),
        (1002, Change::Suspend),
        (1003, Change::Remove),
    ] {
        assert_eq!(
            refused(change(&pool, &as_owner, n, own, kind).await),
            "own_membership",
            "{kind:?}"
        );
    }
    assert_eq!(
        membership_of(org, owner.user_id)
            .await
            .map(|(_, role, status)| (role, status)),
        Some(("owner".to_owned(), "active".to_owned()))
    );
    assert_eq!(active_owners(org).await, 1);
}

#[tokio::test]
async fn team_04_a_manager_cannot_demote_suspend_or_remove_an_owner() {
    let pool = pool().await;
    let owner = user(102).await;
    let org = shop(&owner).await;
    let manager = member(org, 103, "manager").await;
    let as_manager = bound(&pool, &manager, org).await;
    let (owners, ..) = membership_of(org, owner.user_id).await.unwrap();
    for (n, kind) in [
        (1004, Change::Demote),
        (1005, Change::Suspend),
        (1006, Change::Remove),
    ] {
        assert_eq!(
            refused(change(&pool, &as_manager, n, owners, kind).await),
            "not_permitted",
            "{kind:?}"
        );
    }
    assert_eq!(active_owners(org).await, 1);
}

/// Two Owners remove themselves in the same instant (TEAM-05 lets an Owner
/// leave while another remains; suspending or removing the other needs a
/// third Owner, tests/role_change.rs). Each command counts the Owners only
/// after taking the organization's access lock, so the second sees the
/// first's removal and is refused; the commit-time check is the guard
/// behind it. Either way one Owner remains.
#[tokio::test]
async fn team_04_two_owners_removing_themselves_at_once_leave_one_active_owner() {
    let pool = testing::app_pool(&options().await, 4).await;
    let mut n = 200;
    for _ in 0..5 {
        let a = user(n).await;
        let org = shop(&a).await;
        let b = member(org, n + 1, "owner").await;
        let (as_a, as_b) = (bound(&pool, &a, org).await, bound(&pool, &b, org).await);
        let (a_membership, ..) = membership_of(org, a.user_id).await.unwrap();
        let (b_membership, ..) = membership_of(org, b.user_id).await.unwrap();
        testing::seed_step_up(
            &options().await,
            &as_a,
            "change_member_status",
            key(2000 + n),
        )
        .await;
        testing::seed_step_up(
            &options().await,
            &as_b,
            "change_member_status",
            key(2001 + n),
        )
        .await;
        let (by_a, by_b) = tokio::join!(
            change(&pool, &as_a, 2000 + n, a_membership, Change::Remove),
            change(&pool, &as_b, 2001 + n, b_membership, Change::Remove),
        );
        let outcomes = [by_a, by_b].map(|result| match result {
            Ok(Completed {
                outcome: Outcome::Succeeded(_),
                ..
            }) => "succeeded".to_owned(),
            other => format!("refused: {}", refused(other)),
        });
        assert_eq!(
            outcomes.iter().filter(|o| *o == "succeeded").count(),
            1,
            "exactly one removal goes through: {outcomes:?}"
        );
        assert_eq!(active_owners(org).await, 1, "{outcomes:?}");
        n += 2;
    }
}
