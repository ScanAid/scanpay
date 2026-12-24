//! U6 slice 4 (decided 23 Dec 2026): a member's optional home branch,
//! informational only (04 §8.4). One row a membership in organization's own
//! table, so the membership's own rules (status or role changes, never
//! neither) are untouched. Against real PostgreSQL with the real roles.
//! Needs `SCANPAY_TEST_ADMIN_URL`; uses `scanpay_home_branch_test`.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_home_branch_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

async fn acting_as(role: &str, org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(role)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(org)
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// An organization (which gets its default branch) and one active member.
/// Returns the organization, the membership and the default branch.
async fn seed(n: u32) -> (String, String, String) {
    let org = id(n);
    let membership = id(n + 1);
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Test Ltd', 'Test', 'active', $1::uuid, clock_timestamp(), 1)",
    )
    .bind(&org)
    .execute(&mut conn)
    .await
    .unwrap();
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO organization.org_access_heads (organization_id, aggregate_version, created_at) \
         VALUES ($1::uuid, 1, clock_timestamp())",
    )
    .bind(&org)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.memberships \
         (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'owner', 'active', clock_timestamp(), true, 1)",
    )
    .bind(&membership)
    .bind(&org)
    .bind(id(n + 2))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, to_status, \
          to_role_code, reason_code, actor_kind, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 1, 'activated', 'active', 'owner', \
                 'test', 'system', clock_timestamp())",
    )
    .bind(&org)
    .bind(&membership)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let (branch,): (String,) = sqlx::query_as(
        "SELECT id::text FROM shared.branches WHERE organization_id = $1::uuid AND is_default",
    )
    .bind(&org)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    (org, membership, branch)
}

async fn set_home(
    conn: &mut PgConnection,
    org: &str,
    membership: &str,
    branch: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO organization.member_home_branches \
         (membership_id, organization_id, branch_ref, set_by_user_id, set_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $2::uuid, clock_timestamp())",
    )
    .bind(membership)
    .bind(org)
    .bind(branch)
    .execute(conn)
    .await
}

#[tokio::test]
async fn u6_a_membership_may_name_one_home_branch() {
    let (org, membership, branch) = seed(9_200).await;
    let mut conn = acting_as("organization_producer", &org).await;
    assert!(
        set_home(&mut conn, &org, &membership, &branch)
            .await
            .is_ok()
    );
    // One row a membership: a second is a conflict, a change is an update.
    let again = set_home(&mut conn, &org, &membership, &branch).await;
    assert_eq!(code(again).as_deref(), Some("23505"));
}

#[tokio::test]
async fn u6_a_home_branch_may_change_and_be_cleared_but_never_move_to_another_member() {
    let (org, membership, branch) = seed(9_210).await;
    let (_, other_membership, _) = seed(9_220).await;
    let mut conn = acting_as("organization_producer", &org).await;
    set_home(&mut conn, &org, &membership, &branch)
        .await
        .unwrap();

    let change = sqlx::query(
        "UPDATE organization.member_home_branches SET branch_ref = $2::uuid, \
         set_at = clock_timestamp(), set_by_user_id = $3::uuid WHERE membership_id = $1::uuid",
    )
    .bind(&membership)
    .bind(id(9_299))
    .bind(id(9_298))
    .execute(&mut conn)
    .await;
    assert!(change.is_ok());

    // The membership and the organization are the row's identity.
    for statement in [
        "UPDATE organization.member_home_branches SET membership_id = gen_random_uuid()",
        "UPDATE organization.member_home_branches SET organization_id = gen_random_uuid()",
    ] {
        assert_eq!(
            code(conn.execute(statement).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }

    // Another organization's membership cannot be named: the composite key
    // does not match, and its row would be outside this organization.
    let foreign = set_home(&mut conn, &org, &other_membership, &branch).await;
    assert_eq!(code(foreign).as_deref(), Some("23503"));

    // Clearing deletes the row.
    let cleared = sqlx::query("DELETE FROM organization.member_home_branches")
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(cleared.rows_affected(), 1);
}

#[tokio::test]
async fn r08_another_organization_sees_and_writes_no_home_branch() {
    let (org, membership, branch) = seed(9_230).await;
    let (other, _, _) = seed(9_240).await;
    let mut mine = acting_as("organization_producer", &org).await;
    set_home(&mut mine, &org, &membership, &branch)
        .await
        .unwrap();

    let mut theirs = acting_as("organization_producer", &other).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM organization.member_home_branches")
        .fetch_one(&mut theirs)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    // Writing a row for another organization is refused by the policy.
    let write = set_home(&mut theirs, &org, &membership, &branch).await;
    assert_eq!(code(write).as_deref(), Some("42501"));
    let delete = sqlx::query("DELETE FROM organization.member_home_branches")
        .execute(&mut theirs)
        .await
        .unwrap();
    assert_eq!(delete.rows_affected(), 0);
}

#[tokio::test]
async fn u6_only_organization_writes_home_branches() {
    let (org, membership, branch) = seed(9_250).await;
    for role in ["retail_producer", "shared_producer", "workflow_producer"] {
        let mut conn = acting_as(role, &org).await;
        let result = set_home(&mut conn, &org, &membership, &branch).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{role}");
    }
}
