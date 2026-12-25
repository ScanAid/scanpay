//! U6 slice 4 (decided by Mwapsam 23 Dec 2026): a member's optional home
//! branch. An Owner (`team.manage`) sets, changes or clears it; it is
//! informational: it shows on the member, filters the member list, and never
//! changes the member's role, status or permissions. Against real PostgreSQL
//! with the real roles. Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_organization_home_branch_test`.

use scanpay_organization::db::team;
use scanpay_tx::{
    CommandError, Completed, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_organization_home_branch_test"))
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

async fn membership_of(org: OrganizationId, user: Uuid) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM organization.memberships WHERE organization_id = $1 AND user_id = $2",
    )
    .bind(org.as_uuid())
    .bind(user)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// The organization's default branch, and a second active branch.
async fn branches(org: OrganizationId, n: u32) -> (Uuid, Uuid) {
    let mut conn = superuser().await;
    let default: Uuid = sqlx::query_scalar(
        "SELECT id FROM shared.branches WHERE organization_id = $1 AND is_default",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut conn)
    .await
    .unwrap();
    let second = Uuid::parse_str(&format!("0193b3a0-0000-7000-8000-{n:012x}")).unwrap();
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, version) \
         VALUES ($1, $2, 'B02', 'Second', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(second)
    .bind(org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    (default, second)
}

async fn set(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    membership: Uuid,
    branch: Option<Uuid>,
) -> Result<Completed, CommandError> {
    team::set_home_branch(pool, caller, key(n), "req-home", membership, branch).await
}

async fn homes(
    pool: &PgPool,
    caller: &SignedIn,
    branch: Option<Uuid>,
) -> Vec<(Uuid, Option<Uuid>)> {
    team::list_members(pool, caller, branch)
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.user_id, m.home_branch_id))
        .collect()
}

#[tokio::test]
async fn u6_an_owner_sets_changes_and_clears_a_home_branch() {
    let pool = pool().await;
    let owner = user(10).await;
    let org = shop(&owner).await;
    let cashier = member(org, 11, "cashier").await;
    let as_owner = bound(&pool, &owner, org).await;
    let cashier_m = membership_of(org, cashier.user_id).await;
    let (main, second) = branches(org, 9_300).await;

    // Nobody has one to begin with.
    assert!(
        homes(&pool, &as_owner, None)
            .await
            .iter()
            .all(|(_, h)| h.is_none())
    );

    let result = succeeded(set(&pool, &as_owner, 1, cashier_m, Some(second)).await);
    assert_eq!(result["membership_id"], cashier_m.to_string());
    assert_eq!(result["home_branch_id"], second.to_string());
    let listed = homes(&pool, &as_owner, None).await;
    assert!(listed.contains(&(cashier.user_id, Some(second))));
    assert!(listed.contains(&(owner.user_id, None)));

    // A change replaces it; clearing removes it.
    succeeded(set(&pool, &as_owner, 2, cashier_m, Some(main)).await);
    assert!(
        homes(&pool, &as_owner, None)
            .await
            .contains(&(cashier.user_id, Some(main)))
    );
    let cleared = succeeded(set(&pool, &as_owner, 3, cashier_m, None).await);
    assert_eq!(cleared["home_branch_id"], Value::Null);
    assert!(
        homes(&pool, &as_owner, None)
            .await
            .contains(&(cashier.user_id, None))
    );

    // Each command is audited with the target membership.
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'set_home_branch' AND target_id = $2",
    )
    .bind(org.as_uuid())
    .bind(cashier_m)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 3);

    // And each says which branch it went from and to.
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'set_home_branch' ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        reasons,
        [
            format!("from none to {second}"),
            format!("from {second} to {main}"),
            format!("from {main} to none"),
        ]
    );
}

#[tokio::test]
async fn u6_a_home_branch_changes_nothing_about_the_member() {
    let pool = pool().await;
    let owner = user(20).await;
    let org = shop(&owner).await;
    let cashier = member(org, 21, "cashier").await;
    let as_owner = bound(&pool, &owner, org).await;
    let cashier_m = membership_of(org, cashier.user_id).await;
    let (_, second) = branches(org, 9_310).await;

    let before: (String, String, i32) = sqlx::query_as(
        "SELECT role_code, status, version FROM organization.memberships WHERE id = $1",
    )
    .bind(cashier_m)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    succeeded(set(&pool, &as_owner, 1, cashier_m, Some(second)).await);
    let after: (String, String, i32) = sqlx::query_as(
        "SELECT role_code, status, version FROM organization.memberships WHERE id = $1",
    )
    .bind(cashier_m)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    // Permissions come from the role alone, so they are the organization-wide
    // ones whatever the branch.
    assert_eq!(before, after, "role, status and version are untouched");
}

#[tokio::test]
async fn u6_the_member_list_can_be_limited_to_one_home_branch() {
    let pool = pool().await;
    let owner = user(30).await;
    let org = shop(&owner).await;
    let one = member(org, 31, "cashier").await;
    let two = member(org, 32, "cashier").await;
    let as_owner = bound(&pool, &owner, org).await;
    let (main, second) = branches(org, 9_320).await;
    succeed_both(&pool, &as_owner, org, &one, &two, main, second).await;

    let in_main = homes(&pool, &as_owner, Some(main)).await;
    assert_eq!(in_main, vec![(one.user_id, Some(main))]);
    let in_second = homes(&pool, &as_owner, Some(second)).await;
    assert_eq!(in_second, vec![(two.user_id, Some(second))]);
    assert_eq!(homes(&pool, &as_owner, None).await.len(), 3);
    // A branch that is not the organization's matches no one.
    assert!(
        homes(&pool, &as_owner, Some(Uuid::now_v7()))
            .await
            .is_empty()
    );
}

async fn succeed_both(
    pool: &PgPool,
    as_owner: &SignedIn,
    org: OrganizationId,
    one: &SeededUser,
    two: &SeededUser,
    main: Uuid,
    second: Uuid,
) {
    succeeded(
        set(
            pool,
            as_owner,
            1,
            membership_of(org, one.user_id).await,
            Some(main),
        )
        .await,
    );
    succeeded(
        set(
            pool,
            as_owner,
            2,
            membership_of(org, two.user_id).await,
            Some(second),
        )
        .await,
    );
}

#[tokio::test]
async fn u6_refusals_each_have_a_code() {
    let pool = pool().await;
    let owner = user(40).await;
    let org = shop(&owner).await;
    let cashier = member(org, 41, "cashier").await;
    let manager = member(org, 42, "manager").await;
    let as_owner = bound(&pool, &owner, org).await;
    let as_manager = bound(&pool, &manager, org).await;
    let as_cashier = bound(&pool, &cashier, org).await;
    let cashier_m = membership_of(org, cashier.user_id).await;
    let (_, second) = branches(org, 9_330).await;

    // Another organization's branch, an unknown one and a closed one.
    let other_owner = user(43).await;
    let other = shop(&other_owner).await;
    let (_, others) = branches(other, 9_340).await;
    for (n, branch) in [(1, others), (2, Uuid::now_v7())] {
        assert_eq!(
            refused(set(&pool, &as_owner, n, cashier_m, Some(branch)).await),
            "branch_not_found"
        );
    }
    sqlx::query(
        "UPDATE shared.branches SET status = 'closed', version = version + 1 WHERE id = $1",
    )
    .bind(second)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        refused(set(&pool, &as_owner, 3, cashier_m, Some(second)).await),
        "branch_not_found",
        "a closed branch cannot be a home"
    );

    // Not a live member of this organization.
    assert_eq!(
        refused(set(&pool, &as_owner, 4, Uuid::now_v7(), None).await),
        "member_not_found"
    );
    let as_other = bound(&pool, &other_owner, other).await;
    assert_eq!(
        refused(set(&pool, &as_other, 5, cashier_m, None).await),
        "member_not_found",
        "another organization's member is unknown"
    );

    // Only an Owner (team.manage) sets one; a Manager and a Cashier may not.
    assert_eq!(
        refused(set(&pool, &as_manager, 6, cashier_m, None).await),
        "not_permitted"
    );
    assert_eq!(
        refused(set(&pool, &as_cashier, 7, cashier_m, None).await),
        "not_permitted"
    );
}

#[tokio::test]
async fn u6_a_retry_replays_and_another_body_with_the_key_conflicts() {
    let pool = pool().await;
    let owner = user(50).await;
    let org = shop(&owner).await;
    let cashier = member(org, 51, "cashier").await;
    let as_owner = bound(&pool, &owner, org).await;
    let cashier_m = membership_of(org, cashier.user_id).await;
    let (main, second) = branches(org, 9_350).await;

    let first = set(&pool, &as_owner, 1, cashier_m, Some(second))
        .await
        .unwrap();
    assert!(!first.replayed);
    let again = set(&pool, &as_owner, 1, cashier_m, Some(second))
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.outcome, first.outcome);
    assert!(matches!(
        set(&pool, &as_owner, 1, cashier_m, Some(main)).await,
        Err(CommandError::IdempotencyConflict)
    ));
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'set_home_branch'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1, "a replay is not audited again");
}
