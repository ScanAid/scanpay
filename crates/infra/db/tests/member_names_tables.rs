//! The names of an organization's members, against real PostgreSQL with the
//! real roles: shared's `member_names_v1`, which organization reads to show
//! the team by name (`GET /v1/members`). It shows the id and name of the
//! live members of the organization in context and nobody else, and widens
//! nothing a role reads from `shared.users` itself. The read is tested in
//! `crates/domains/organization/tests/team.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_member_names_test`.

use scanpay_tx::testing::{seed_member, seed_organization, seed_user};
use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_member_names_test"))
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

const NAMED: &str = "SELECT user_id, display_name FROM shared.member_names_v1 ORDER BY 1";

async fn named(user: Option<Uuid>, org: Option<Uuid>) -> Vec<(Uuid, Option<String>)> {
    let mut conn = acting_as("organization_producer", user, org).await;
    sqlx::query_as(NAMED).fetch_all(&mut conn).await.unwrap()
}

async fn rename(user: Uuid, name: Option<&str>) {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    sqlx::query("UPDATE shared.users SET display_name = $2 WHERE id = $1")
        .bind(user)
        .bind(name)
        .execute(&mut conn)
        .await
        .unwrap();
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

#[tokio::test]
async fn r08_the_view_names_the_live_members_of_the_organization_in_context_only() {
    let options = options().await;
    let owner = seed_user(&options, 1).await.user_id;
    let away = seed_user(&options, 2).await.user_id;
    let gone = seed_user(&options, 3).await.user_id;
    let other = seed_user(&options, 4).await.user_id;
    let viewer = seed_user(&options, 5).await.user_id;
    let ours = seed_organization(&options, owner, "active").await;
    let theirs = seed_organization(&options, other, "active").await;
    seed_member(&options, ours, away, "cashier", "suspended").await;
    seed_member(&options, ours, gone, "cashier", "revoked").await;
    seed_member(&options, ours, viewer, "viewer", "active").await;
    rename(owner, Some("Mwila Banda")).await;
    rename(away, Some("Chanda Phiri")).await;
    rename(viewer, None).await;

    let mut expected = vec![
        (owner, Some("Mwila Banda".to_owned())),
        (away, Some("Chanda Phiri".to_owned())),
        (viewer, None),
    ];
    expected.sort();
    assert_eq!(
        named(Some(owner), Some(ours.as_uuid())).await,
        expected,
        "every role, suspended members too, nobody removed"
    );
    assert_eq!(
        named(Some(owner), Some(theirs.as_uuid())).await,
        vec![(other, Some("Test User".to_owned()))],
        "it follows the organization in context"
    );
    assert!(
        named(Some(owner), None).await.is_empty(),
        "no organization, no names"
    );
    assert!(named(None, None).await.is_empty());
}

#[tokio::test]
async fn only_organization_producer_reads_the_names() {
    for role in [
        "shared_producer",
        "retail_producer",
        "workflow_producer",
        "commerce_producer",
    ] {
        let mut conn = acting_as(role, None, None).await;
        let read = sqlx::query_as::<_, (Uuid, Option<String>)>(NAMED)
            .fetch_all(&mut conn)
            .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
}

#[tokio::test]
async fn organization_still_reads_no_user_row_directly() {
    let options = options().await;
    let owner = seed_user(&options, 11).await.user_id;
    let org = seed_organization(&options, owner, "active").await;
    let mut conn = acting_as("organization_producer", Some(owner), Some(org.as_uuid())).await;
    let read = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM shared.users")
        .fetch_one(&mut conn)
        .await;
    assert_eq!(code(read).as_deref(), Some("42501"));
}
