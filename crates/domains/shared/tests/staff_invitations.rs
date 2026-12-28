//! ScanPay staff invite staff (slice R2b; decided by Mwapsam 27 Dec 2026:
//! invitations only). A staff member holding a scope invites a phone to it;
//! the person signs in and accepts, which gives them the scope. Staff list
//! and revoke invitations and grants in the scopes they hold. Against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_staff_test`.

use scanpay_shared::{
    db,
    domain::{registration::EndReason, staff::StaffScope},
};
use scanpay_tx::{CommandError, Completed, Outcome, SignedIn, authenticate, testing};
use scanpay_types::{IdempotencyKey, PhoneE164};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_staff_test"))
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
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

/// User `n`, signed in.
async fn signed_in(n: u32) -> (Uuid, SignedIn) {
    let seeded = testing::seed_user(&options().await, n).await;
    let signed_in = authenticate(&pool().await, &seeded.token)
        .await
        .unwrap()
        .unwrap();
    (seeded.user_id, signed_in)
}

/// User `n`, signed in, holding `scope` from the runbook.
async fn staff(n: u32, scope: &str) -> (Uuid, SignedIn) {
    let (id, signed_in) = signed_in(n).await;
    testing::seed_staff_grant(&options().await, id, scope).await;
    (id, signed_in)
}

fn phone(n: u32) -> PhoneE164 {
    PhoneE164::parse(&testing::seeded_phone(n)).unwrap()
}

fn succeeded(completed: &Completed) -> &Value {
    match &completed.outcome {
        Outcome::Succeeded(result) => result,
        Outcome::Refused(code) => panic!("refused {code}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result {
        Err(CommandError::Refused(code)) => code.to_owned(),
        Ok(Completed {
            outcome: Outcome::Refused(code),
            ..
        }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn uuid(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

async fn invite(
    by: &SignedIn,
    n: u32,
    to: u32,
    scope: StaffScope,
) -> Result<Completed, CommandError> {
    db::invite_staff(&pool().await, by, key(n), "req-invite", &phone(to), scope).await
}

async fn accept(by: &SignedIn, n: u32, invitation: Uuid) -> Result<Completed, CommandError> {
    db::accept_staff_invitation(&pool().await, by, key(n), "req-accept", invitation).await
}

async fn invited(by: &SignedIn, n: u32, to: u32) -> Uuid {
    let completed = invite(by, n, to, StaffScope::RegisterBusiness)
        .await
        .unwrap();
    uuid(&succeeded(&completed)["staff_invitation_id"])
}

async fn holds(user: Uuid, scope: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM shared.staff_grants \
                        WHERE user_id = $1 AND scope = $2 AND revoked_at IS NULL)",
    )
    .bind(user)
    .bind(scope)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn invitation_status(id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM shared.staff_invitations WHERE id = $1")
        .bind(id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// The organization and actor of the audit record for `action` on `target`.
async fn audited(action: &str, target: Uuid) -> (Option<Uuid>, Uuid, Option<String>) {
    sqlx::query_as(
        "SELECT organization_id, actor_ref, reason FROM shared.audit_records \
         WHERE action = $1 AND target_id = $2 AND outcome = 'succeeded'",
    )
    .bind(action)
    .bind(target)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn usr_01_staff_invite_a_phone_and_its_owner_accepts_and_holds_the_scope() {
    let (staff_id, registrar) = staff(100, "register_business").await;
    let (newcomer_id, newcomer) = signed_in(101).await;

    let completed = invite(&registrar, 1, 101, StaffScope::RegisterBusiness)
        .await
        .unwrap();
    let result = succeeded(&completed);
    assert_eq!(result["scope"], "register_business");
    assert!(result["expires_at"].is_string(), "{result}");
    let invitation = uuid(&result["staff_invitation_id"]);
    assert_eq!(
        audited("invite_staff", invitation).await,
        (None, staff_id, None)
    );

    let listed = db::staff_invitations(&pool().await, &registrar)
        .await
        .unwrap()
        .unwrap();
    let mine = listed
        .iter()
        .find(|i| i.staff_invitation_id == invitation)
        .unwrap();
    assert_eq!(mine.phone_e164, testing::seeded_phone(101));

    let theirs = db::my_staff_invitations(&pool().await, &newcomer)
        .await
        .unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].staff_invitation_id, invitation);
    assert_eq!(theirs[0].scope, "register_business");

    let accepted = accept(&newcomer, 2, invitation).await.unwrap();
    let grant = uuid(&succeeded(&accepted)["staff_grant_id"]);
    assert_eq!(succeeded(&accepted)["scope"], "register_business");
    assert!(holds(newcomer_id, "register_business").await);
    assert_eq!(invitation_status(invitation).await, "accepted");
    assert_eq!(
        audited("accept_staff_invitation", grant).await,
        (None, newcomer_id, None)
    );
    let again = accept(&newcomer, 2, invitation).await.unwrap();
    assert!(again.replayed);
    assert_eq!(succeeded(&again), succeeded(&accepted));

    // The new grant shows to staff of the scope, with the invited phone.
    let grants = db::staff_grants(&pool().await, &registrar)
        .await
        .unwrap()
        .unwrap();
    let listed = grants.iter().find(|g| g.staff_grant_id == grant).unwrap();
    assert_eq!(listed.user_id, newcomer_id);
    assert_eq!(listed.granted_by_user_id, Some(staff_id));
    assert_eq!(
        listed.phone_e164.as_deref(),
        Some(testing::seeded_phone(101).as_str())
    );
    // No longer pending, so no longer listed for the newcomer.
    assert!(
        db::my_staff_invitations(&pool().await, &newcomer)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn inviting_needs_the_scope_and_one_pending_invitation_per_phone_and_scope() {
    let (_, registrar) = staff(110, "register_business").await;
    let (_, shopkeeper) = signed_in(111).await;

    assert_eq!(
        refused(invite(&shopkeeper, 10, 119, StaffScope::RegisterBusiness).await),
        "not_permitted"
    );
    assert_eq!(
        refused(invite(&registrar, 11, 119, StaffScope::ManageOwners).await),
        "not_permitted",
        "only a scope they hold"
    );
    let first = invite(&registrar, 12, 119, StaffScope::RegisterBusiness)
        .await
        .unwrap();
    let again = invite(&registrar, 12, 119, StaffScope::RegisterBusiness)
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(succeeded(&again), succeeded(&first));
    assert!(matches!(
        invite(&registrar, 12, 118, StaffScope::RegisterBusiness).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(
        refused(invite(&registrar, 13, 119, StaffScope::RegisterBusiness).await),
        "invitation_pending"
    );
}

#[tokio::test]
async fn an_expired_invitation_is_ended_and_replaced() {
    let (staff_id, registrar) = staff(120, "register_business").await;
    let expired = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.staff_invitations \
         (id, phone_e164, scope, status, invited_by_user_id, created_at, expires_at, version) \
         VALUES ($1, $2, 'register_business', 'pending', $3, \
                 clock_timestamp() - interval '8 days', clock_timestamp() - interval '1 day', 1)",
    )
    .bind(expired)
    .bind(testing::seeded_phone(121))
    .bind(staff_id)
    .execute(&mut superuser().await)
    .await
    .unwrap();

    let (_, owner) = signed_in(121).await;
    assert_eq!(
        refused(accept(&owner, 20, expired).await),
        "invitation_not_found"
    );
    let fresh = invited(&registrar, 21, 121).await;
    assert_eq!(invitation_status(expired).await, "expired");
    assert_eq!(invitation_status(fresh).await, "pending");
}

#[tokio::test]
async fn accepting_is_for_the_invited_phone_only_and_once() {
    let (_, registrar) = staff(130, "register_business").await;
    let invitation = invited(&registrar, 30, 131).await;
    let (_, stranger) = signed_in(132).await;
    assert_eq!(
        refused(accept(&stranger, 31, invitation).await),
        "invitation_not_found"
    );
    assert_eq!(
        refused(accept(&stranger, 32, Uuid::now_v7()).await),
        "invitation_not_found"
    );
    assert_eq!(invitation_status(invitation).await, "pending");

    // The registrar's own invitation to someone else isn't theirs to accept.
    assert_eq!(
        refused(accept(&registrar, 33, invitation).await),
        "invitation_not_found"
    );

    // Someone who already holds the scope can't hold it twice.
    let (_, colleague) = staff(133, "register_business").await;
    let twice = invited(&registrar, 34, 133).await;
    assert_eq!(
        refused(accept(&colleague, 35, twice).await),
        "already_granted"
    );
    assert_eq!(invitation_status(twice).await, "pending");
}

#[tokio::test]
async fn staff_revoke_a_pending_invitation_in_a_scope_they_hold() {
    let (staff_id, registrar) = staff(140, "register_business").await;
    let (_, other_scope) = staff(141, "manage_owners").await;
    let (_, shopkeeper) = signed_in(142).await;
    let invitation = invited(&registrar, 40, 143).await;
    let revoke = |by: SignedIn, n: u32, id: Uuid| async move {
        db::revoke_staff_invitation(&pool().await, &by, key(n), "req-revoke", id).await
    };

    assert_eq!(
        refused(revoke(shopkeeper.clone(), 41, invitation).await),
        "not_permitted"
    );
    assert_eq!(
        refused(revoke(other_scope.clone(), 42, invitation).await),
        "invitation_not_found"
    );
    assert_eq!(
        refused(revoke(registrar.clone(), 43, Uuid::now_v7()).await),
        "invitation_not_found"
    );
    let completed = revoke(registrar.clone(), 44, invitation).await.unwrap();
    assert_eq!(succeeded(&completed)["status"], "revoked");
    assert_eq!(invitation_status(invitation).await, "revoked");
    assert_eq!(
        audited("revoke_staff_invitation", invitation).await,
        (None, staff_id, None)
    );
    assert_eq!(
        refused(revoke(registrar.clone(), 45, invitation).await),
        "invitation_not_pending"
    );

    let (_, invitee) = signed_in(143).await;
    assert_eq!(
        refused(accept(&invitee, 46, invitation).await),
        "invitation_not_found"
    );
}

#[tokio::test]
async fn staff_revoke_a_grant_with_a_reason_ending_its_holders_pending_invitations() {
    let (staff_id, registrar) = staff(150, "register_business").await;
    let (colleague_id, colleague) = staff(151, "register_business").await;
    let (_, other_scope) = staff(152, "manage_owners").await;
    let (_, shopkeeper) = signed_in(153).await;
    let grant: Uuid = sqlx::query_scalar(
        "SELECT id FROM shared.staff_grants WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(colleague_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    let pending = invited(&colleague, 50, 159).await;
    let reason = EndReason::parse("left ScanPay").unwrap();
    let revoke = |by: SignedIn, n: u32, id: Uuid| {
        let reason = reason.clone();
        async move {
            db::revoke_staff_grant(&pool().await, &by, key(n), "req-revoke", id, &reason).await
        }
    };

    assert_eq!(
        refused(revoke(shopkeeper.clone(), 51, grant).await),
        "not_permitted"
    );
    assert_eq!(
        refused(revoke(other_scope.clone(), 52, grant).await),
        "grant_not_found"
    );
    assert_eq!(
        refused(revoke(registrar.clone(), 53, Uuid::now_v7()).await),
        "grant_not_found"
    );

    let completed = revoke(registrar.clone(), 54, grant).await.unwrap();
    assert_eq!(succeeded(&completed)["status"], "revoked");
    assert!(!holds(colleague_id, "register_business").await);
    assert_eq!(invitation_status(pending).await, "revoked");
    assert_eq!(
        audited("revoke_staff_grant", grant).await,
        (None, staff_id, Some("left ScanPay".into()))
    );
    assert_eq!(
        refused(revoke(registrar.clone(), 55, grant).await),
        "grant_not_active"
    );
    // Revoked, they can't invite any more.
    assert_eq!(
        refused(invite(&colleague, 56, 158, StaffScope::RegisterBusiness).await),
        "not_permitted"
    );
    // Revoked grants leave the list.
    let grants = db::staff_grants(&pool().await, &registrar)
        .await
        .unwrap()
        .unwrap();
    assert!(grants.iter().all(|g| g.staff_grant_id != grant));
}

#[tokio::test]
async fn only_staff_list_invitations_and_grants() {
    let (_, shopkeeper) = signed_in(160).await;
    assert!(
        db::staff_invitations(&pool().await, &shopkeeper)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db::staff_grants(&pool().await, &shopkeeper)
            .await
            .unwrap()
            .is_none()
    );
    // A holder of one scope sees only that scope's.
    let (_, owners_staff) = staff(161, "manage_owners").await;
    let grants = db::staff_grants(&pool().await, &owners_staff)
        .await
        .unwrap()
        .unwrap();
    assert!(
        grants.iter().all(|g| g.scope == "manage_owners"),
        "{grants:?}"
    );
}

#[test]
fn a_scope_is_one_of_the_two_names() {
    assert_eq!(
        StaffScope::parse("register_business"),
        Ok(StaffScope::RegisterBusiness)
    );
    assert_eq!(
        StaffScope::parse("manage_owners"),
        Ok(StaffScope::ManageOwners)
    );
    for bad in ["", "Register_business", "owner", "register_business "] {
        assert_eq!(
            StaffScope::parse(bad).unwrap_err().code(),
            "invalid_scope",
            "{bad:?}"
        );
    }
    assert_eq!(StaffScope::ManageOwners.as_str(), "manage_owners");
}

/// Revoking their own grant ends their own pending invitations too, which
/// they can end only while they still hold the scope.
#[tokio::test]
async fn revoking_ones_own_grant_ends_ones_own_pending_invitations() {
    let (staff_id, registrar) = staff(170, "register_business").await;
    let pending = invited(&registrar, 70, 179).await;
    let grant: Uuid = sqlx::query_scalar(
        "SELECT id FROM shared.staff_grants WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(staff_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    let reason = EndReason::parse("stepping down").unwrap();
    let completed = db::revoke_staff_grant(
        &pool().await,
        &registrar,
        key(71),
        "req-self",
        grant,
        &reason,
    )
    .await
    .unwrap();
    assert_eq!(succeeded(&completed)["status"], "revoked");
    assert!(!holds(staff_id, "register_business").await);
    assert_eq!(invitation_status(pending).await, "revoked");
}
