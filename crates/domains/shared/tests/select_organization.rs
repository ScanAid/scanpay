//! `select_organization` (04 §8.0.4; R-01, decided 17 Dec 2026): a live
//! member gets a new session bound to the organization; the calling session
//! stays as it was (decided 18 Dec 2026). Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_shared_select_org_test`.

use scanpay_shared::db::auth::{self, SelectRefusal, Session};
use scanpay_tx::{
    SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::OrganizationId;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_shared_select_org_test"))
        .await
        .clone()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(founder: &SeededUser, status: &str) -> OrganizationId {
    testing::seed_organization(&options().await, founder.user_id, status).await
}

async fn signed_in(pool: &PgPool, token: &str) -> Option<SignedIn> {
    authenticate(pool, &token.parse().unwrap()).await.unwrap()
}

async fn select(
    pool: &PgPool,
    caller: &SeededUser,
    organization_id: OrganizationId,
) -> Result<Session, SelectRefusal> {
    let caller = authenticate(pool, &caller.token).await.unwrap().unwrap();
    auth::select_organization(pool, &caller, organization_id)
        .await
        .unwrap()
}

async fn sessions_of(user: &SeededUser) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM shared.user_sessions WHERE user_id = $1")
        .bind(user.user_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_active_member_gets_a_session_bound_to_the_organization() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner, "active").await;

    let session = select(&pool, &owner, org).await.unwrap();
    assert_eq!(session.user_id, owner.user_id);
    assert_eq!(session.organization_id, Some(org));
    let bound = signed_in(&pool, &session.access_token).await.unwrap();
    let context = bound.organization().expect("bound to the organization");
    assert_eq!(context.organization_id(), org);
    assert_eq!(context.user_id(), owner.user_id);

    let caller = authenticate(&pool, &owner.token).await.unwrap();
    let caller = caller.expect("the calling session stays live");
    assert!(caller.organization().is_none(), "and is never bound");
}

#[tokio::test]
async fn selecting_again_issues_another_session_and_harms_nothing() {
    let pool = pool().await;
    let owner = user(2).await;
    let org = organization(&owner, "active").await;
    let first = select(&pool, &owner, org).await.unwrap();
    let second = select(&pool, &owner, org).await.unwrap();
    assert_ne!(first.access_token, second.access_token);
    assert!(signed_in(&pool, &first.access_token).await.is_some());
    assert!(signed_in(&pool, &second.access_token).await.is_some());
}

#[tokio::test]
async fn the_new_session_joins_the_callers_family_and_keeps_its_expiry() {
    let pool = pool().await;
    let owner = user(3).await;
    let org = organization(&owner, "active").await;
    let session = select(&pool, &owner, org).await.unwrap();

    let (family, expires): (Uuid, bool) = sqlx::query_as(
        "SELECT n.family_id, n.expires_at = c.expires_at \
         FROM shared.user_sessions n, shared.user_sessions c \
         WHERE n.id = $1 AND c.id = $2 AND n.family_id = c.family_id",
    )
    .bind(session.session_id)
    .bind(owner.session_id)
    .fetch_one(&mut superuser().await)
    .await
    .expect("same family");
    assert!(expires, "the family's expiry, not a new 30 days");

    sqlx::query(
        "UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE family_id = $1",
    )
    .bind(family)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(
        signed_in(&pool, &session.access_token).await.is_none(),
        "revoking the family ends the bound session too"
    );
}

#[tokio::test]
async fn refreshing_the_bound_session_keeps_its_organization() {
    let pool = pool().await;
    let owner = user(4).await;
    let org = organization(&owner, "active").await;
    let session = select(&pool, &owner, org).await.unwrap();

    let refreshed = auth::refresh_session(&pool, &session.refresh_token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.organization_id, Some(org));
    let bound = signed_in(&pool, &refreshed.access_token).await.unwrap();
    assert_eq!(bound.organization().unwrap().organization_id(), org);
}

#[tokio::test]
async fn a_non_member_or_an_unknown_organization_is_not_permitted_alike() {
    let pool = pool().await;
    let owner = user(5).await;
    let other_owner = user(6).await;
    let org = organization(&owner, "active").await;
    organization(&other_owner, "active").await;
    let unknown = OrganizationId::try_from(Uuid::now_v7()).unwrap();

    assert_eq!(
        select(&pool, &other_owner, org).await.unwrap_err(),
        SelectRefusal::NotPermitted,
        "a member elsewhere is no member here"
    );
    assert_eq!(
        select(&pool, &other_owner, unknown).await.unwrap_err(),
        SelectRefusal::NotPermitted,
        "the same answer, so existence isn't revealed"
    );
    assert_eq!(sessions_of(&other_owner).await, 1, "nothing issued");
}

#[tokio::test]
async fn a_suspended_member_is_refused_membership_inactive() {
    let pool = pool().await;
    let owner = user(7).await;
    let cashier = user(8).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(
        &options().await,
        org,
        cashier.user_id,
        "cashier",
        "suspended",
    )
    .await;

    assert_eq!(
        select(&pool, &cashier, org).await.unwrap_err(),
        SelectRefusal::MembershipInactive
    );
    assert_eq!(sessions_of(&cashier).await, 1, "nothing issued");
}

#[tokio::test]
async fn an_active_cashier_may_select_too() {
    let pool = pool().await;
    let owner = user(9).await;
    let cashier = user(10).await;
    let org = organization(&owner, "active").await;
    testing::seed_member(&options().await, org, cashier.user_id, "cashier", "active").await;

    let session = select(&pool, &cashier, org).await.unwrap();
    assert_eq!(session.organization_id, Some(org));
}

#[tokio::test]
async fn a_member_of_a_suspended_or_closed_organization_is_refused_organization_inactive() {
    let pool = pool().await;
    for (n, status) in [(11, "suspended"), (12, "closed")] {
        let owner = user(n).await;
        let org = organization(&owner, status).await;
        assert_eq!(
            select(&pool, &owner, org).await.unwrap_err(),
            SelectRefusal::OrganizationInactive,
            "{status}"
        );
        assert_eq!(sessions_of(&owner).await, 1, "nothing issued");
    }
}

#[test]
fn refusal_codes_are_stable() {
    assert_eq!(SelectRefusal::NotPermitted.code(), "not_permitted");
    assert_eq!(
        SelectRefusal::MembershipInactive.code(),
        "membership_inactive"
    );
    assert_eq!(
        SelectRefusal::OrganizationInactive.code(),
        "organization_inactive"
    );
    assert_eq!(SelectRefusal::Unauthenticated.code(), "unauthenticated");
}

#[tokio::test]
async fn a_caller_whose_session_ended_after_authenticating_is_unauthenticated() {
    let pool = pool().await;
    let owner = user(13).await;
    let org = organization(&owner, "active").await;
    let caller = authenticate(&pool, &owner.token).await.unwrap().unwrap();
    sqlx::query("UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1")
        .bind(owner.session_id)
        .execute(&mut superuser().await)
        .await
        .unwrap();

    let refused = auth::select_organization(&pool, &caller, org)
        .await
        .unwrap();
    assert_eq!(refused.unwrap_err(), SelectRefusal::Unauthenticated);
    assert_eq!(sessions_of(&owner).await, 1, "nothing issued");
}
