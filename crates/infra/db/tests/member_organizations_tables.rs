//! The organizations a signed-in person belongs to, against real PostgreSQL
//! with the real roles: organization's `own_memberships_v1` (the context
//! user's own live memberships, read only by `shared_contract`) and shared's
//! `member_organizations_v1` over it, which adds each organization's names
//! and status for `shared_producer`. Both show rows only when no organization
//! is in context, and neither widens what a role reads from the base tables.
//! The read is tested in `crates/domains/shared/tests/my_organizations.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_member_organizations_test`.

use scanpay_tx::testing::{seed_member, seed_organization, seed_user};
use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_member_organizations_test"))
        .await
        .clone()
}

/// Logs in as `scanpay_app` and acts as `role` with the given context.
async fn acting_as(role: &str, user: Option<Uuid>, org: Option<Uuid>) -> PgConnection {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.user_id', $2, false), \
         set_config('app.organization_id', $3, false)",
    )
    .bind(role)
    .bind(user.map(|u| u.to_string()).unwrap_or_default())
    .bind(org.map(|o| o.to_string()).unwrap_or_default())
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

const LISTED: &str = "SELECT organization_id FROM shared.member_organizations_v1 ORDER BY 1";

async fn listed(user: Option<Uuid>, org: Option<Uuid>) -> Vec<Uuid> {
    let mut conn = acting_as("shared_producer", user, org).await;
    sqlx::query_scalar(LISTED)
        .fetch_all(&mut conn)
        .await
        .unwrap()
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

#[tokio::test]
async fn the_view_shows_only_the_context_users_organizations_and_only_outside_one() {
    let options = options().await;
    let member = seed_user(&options, 1).await.user_id;
    let other = seed_user(&options, 2).await.user_id;
    let first = seed_organization(&options, member, "active").await;
    let second = seed_organization(&options, other, "active").await;
    let theirs = seed_organization(&options, other, "active").await;
    seed_member(&options, second, member, "cashier", "suspended").await;

    let mut mine = vec![first.as_uuid(), second.as_uuid()];
    mine.sort();
    assert_eq!(listed(Some(member), None).await, mine);
    assert!(!mine.contains(&theirs.as_uuid()));
    assert!(listed(None, None).await.is_empty(), "no user, no rows");
    assert!(
        listed(Some(member), Some(first.as_uuid())).await.is_empty(),
        "an organization's context never sees across organizations"
    );
}

#[tokio::test]
async fn only_shared_producer_reads_the_list_and_no_runtime_role_the_memberships_view() {
    for role in [
        "organization_producer",
        "retail_producer",
        "workflow_producer",
    ] {
        let mut conn = acting_as(role, None, None).await;
        let read = sqlx::query_scalar::<_, Uuid>(LISTED)
            .fetch_all(&mut conn)
            .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
    for role in [
        "shared_producer",
        "organization_producer",
        "retail_producer",
    ] {
        let mut conn = acting_as(role, None, None).await;
        let read = sqlx::query_scalar::<_, Uuid>(
            "SELECT organization_id FROM organization.own_memberships_v1",
        )
        .fetch_all(&mut conn)
        .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
}

#[tokio::test]
async fn a_member_still_reads_no_organization_or_membership_row_directly() {
    let options = options().await;
    let member = seed_user(&options, 11).await.user_id;
    seed_organization(&options, member, "active").await;
    for (role, sql) in [
        (
            "shared_producer",
            "SELECT count(*) FROM shared.organizations",
        ),
        (
            "organization_producer",
            "SELECT count(*) FROM organization.memberships",
        ),
        (
            "organization_producer",
            "SELECT count(*) FROM organization.member_permissions_v1",
        ),
        (
            "retail_producer",
            "SELECT count(*) FROM organization.organization_product_v1",
        ),
        (
            "retail_producer",
            "SELECT count(*) FROM shared.organization_v1",
        ),
    ] {
        let mut conn = acting_as(role, Some(member), None).await;
        let rows: i64 = sqlx::query_scalar(sql).fetch_one(&mut conn).await.unwrap();
        assert_eq!(rows, 0, "{role}: {sql}");
    }
}
