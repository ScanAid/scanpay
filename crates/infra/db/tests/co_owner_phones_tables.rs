//! `organization.live_members_v1` and `shared.co_owner_phones`
//! (20270104000011 and 20270104000012; slice S) against real PostgreSQL with
//! the real roles: once a number has moved, the staff member who approved it
//! gets the other Owners' numbers to text, and nobody else ever does.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_co_owner_phones_test`.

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
        .get_or_init(|| common::migrated_database("scanpay_co_owner_phones_test"))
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

async fn phones(conn: &mut PgConnection, action: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT shared.co_owner_phones($1)")
        .bind(action)
        .fetch_all(conn)
        .await
        .unwrap()
}

/// An action of `kind`, asked by `one` and decided by `two`, as superuser.
async fn decided(org: Uuid, kind: &str, owner: Uuid, one: Uuid, two: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.owner_actions \
         (id, organization_id, kind, owner_user_id, old_phone_e164, new_phone_e164, \
          identity_check, reason, requested_by_user_id, status, created_at, \
          decided_by_user_id, decided_at, ended_at, version) \
         VALUES ($1, $2, $3, $4, \
                 CASE WHEN $3 = 'move_number' THEN '+260970000801' END, \
                 CASE WHEN $3 = 'move_number' THEN '+260970000802' END, \
                 'document_in_person', 'test', $5, 'applied', clock_timestamp(), \
                 $6, clock_timestamp(), clock_timestamp(), 3)",
    )
    .bind(id)
    .bind(org)
    .bind(kind)
    .bind(owner)
    .bind(one)
    .bind(two)
    .execute(&mut conn)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn slice_s_only_the_staff_member_who_moved_a_number_gets_the_other_owners_phones() {
    let options = options().await;
    let person = seed_user(&options, 1).await.user_id;
    let org = seed_organization(&options, person, "active").await;
    let co_owner = seed_user(&options, 2).await.user_id;
    let other = seed_organization(&options, co_owner, "active").await;
    seed_member(&options, other, person, "cashier", "suspended").await;
    let mut staff = Vec::new();
    for n in [3, 4, 5] {
        let user = seed_user(&options, n).await.user_id;
        seed_staff_grant(&options, user, "manage_owners").await;
        staff.push(user);
    }
    let org = org.as_uuid();
    let moved = decided(org, "move_number", person, staff[0], staff[1]).await;
    let suspended = decided(org, "suspend", person, staff[0], staff[1]).await;

    let mut approver = acting_as("shared_producer", staff[1], None).await;
    assert_eq!(phones(&mut approver, moved).await, [seeded_phone(2)]);
    assert!(phones(&mut approver, suspended).await.is_empty());
    assert!(phones(&mut approver, Uuid::now_v7()).await.is_empty());
    // Not while acting in a business.
    let mut inside = acting_as("shared_producer", staff[1], Some(org)).await;
    assert!(phones(&mut inside, moved).await.is_empty());
    for user in [staff[0], staff[2], person, co_owner] {
        let mut conn = acting_as("shared_producer", user, None).await;
        assert!(phones(&mut conn, moved).await.is_empty());
    }
    // Nor once the approver's own grant is gone.
    let mut superuser = PgConnection::connect_with(&options).await.unwrap();
    sqlx::query("UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE user_id = $1")
        .bind(staff[1])
        .execute(&mut superuser)
        .await
        .unwrap();
    assert!(phones(&mut approver, moved).await.is_empty());
}

#[tokio::test]
async fn slice_s_no_runtime_role_reads_members_across_businesses() {
    let options = options().await;
    let owner = seed_user(&options, 11).await.user_id;
    seed_organization(&options, owner, "active").await;
    let staff = seed_user(&options, 12).await.user_id;
    seed_staff_grant(&options, staff, "manage_owners").await;
    for role in [
        "shared_producer",
        "organization_producer",
        "retail_producer",
    ] {
        let mut conn = acting_as(role, staff, None).await;
        let direct = sqlx::query("SELECT * FROM organization.live_members_v1")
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
    let call = sqlx::query("SELECT shared.co_owner_phones($1)")
        .bind(Uuid::now_v7())
        .fetch_all(&mut conn)
        .await;
    assert!(call.is_err());
}
