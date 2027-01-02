//! `organization.active_owners_v1` and shared's two lookup functions
//! (20270104000009 and 20270104000010; slice S) against real PostgreSQL with
//! the real roles: only `manage_owners` staff find a business by its Owner's
//! number, and nobody reads Owners across businesses any other way.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_business_lookup_test`.

mod common;

use scanpay_tx::testing::{
    seed_member, seed_organization, seed_staff_grant, seed_user, seeded_phone,
};
use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_business_lookup_test"))
        .await
        .clone()
}

/// Logs in as `scanpay_app` and acts as `role` with the given context.
async fn acting_as(role: &str, user: Uuid, org: Option<Uuid>) -> PgConnection {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.user_id', $2, false), \
         set_config('app.organization_id', $3, false)",
    )
    .bind(role)
    .bind(user.to_string())
    .bind(org.map(|o| o.to_string()).unwrap_or_default())
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

async fn found(conn: &mut PgConnection, n: u32) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT shared.businesses_owned_by_phone($1)")
        .bind(seeded_phone(n))
        .fetch_all(conn)
        .await
        .unwrap()
}

async fn owners(conn: &mut PgConnection, org: Uuid) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT user_id FROM shared.owners_of_businesses(ARRAY[$1])")
        .bind(org)
        .fetch_all(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_s_only_manage_owners_staff_find_businesses_by_an_owners_number() {
    let options = options().await;
    let owner = seed_user(&options, 1).await.user_id;
    let org = seed_organization(&options, owner, "active").await;
    let other = seed_user(&options, 2).await.user_id;
    seed_organization(&options, other, "active").await;
    for (n, role, status) in [(3, "manager", "active"), (4, "owner", "suspended")] {
        let member = seed_user(&options, n).await.user_id;
        seed_member(&options, org, member, role, status).await;
    }
    let org = org.as_uuid();
    let (staff, registrar) = (
        seed_user(&options, 5).await.user_id,
        seed_user(&options, 6).await.user_id,
    );
    seed_staff_grant(&options, staff, "manage_owners").await;
    seed_staff_grant(&options, registrar, "register_business").await;

    let mut conn = acting_as("shared_producer", staff, None).await;
    assert_eq!(found(&mut conn, 1).await, [org]);
    assert_eq!(owners(&mut conn, org).await, [owner]);
    // A Manager's, a suspended Owner's and an unknown number find nothing.
    for n in [3, 4, 99] {
        assert!(found(&mut conn, n).await.is_empty(), "{n}");
    }
    for user in [registrar, owner, other] {
        let mut conn = acting_as("shared_producer", user, None).await;
        assert!(found(&mut conn, 1).await.is_empty());
        assert!(owners(&mut conn, org).await.is_empty());
    }
    // Not while acting in a business.
    let mut inside = acting_as("shared_producer", staff, Some(org)).await;
    assert!(found(&mut inside, 1).await.is_empty());
}

#[tokio::test]
async fn slice_s_no_runtime_role_reads_owners_across_businesses() {
    let options = options().await;
    let user = seed_user(&options, 11).await.user_id;
    seed_organization(&options, user, "active").await;
    let staff = seed_user(&options, 12).await.user_id;
    seed_staff_grant(&options, staff, "manage_owners").await;
    for role in [
        "shared_producer",
        "organization_producer",
        "retail_producer",
    ] {
        let mut conn = acting_as(role, staff, None).await;
        let direct = sqlx::query("SELECT * FROM organization.active_owners_v1")
            .fetch_all(&mut conn)
            .await;
        let err = direct.expect_err(role);
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("42501"),
            "{role}"
        );
        // The older view still shows nobody without a business in context.
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM organization.member_permissions_v1")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(members, 0, "{role}");
    }
    let mut conn = acting_as("retail_producer", staff, None).await;
    let call = sqlx::query("SELECT shared.businesses_owned_by_phone('+260970000011')")
        .fetch_all(&mut conn)
        .await;
    assert!(call.is_err());
}
