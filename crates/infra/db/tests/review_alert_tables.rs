//! `shared.review_alert_phones` (20270104000003; slice 2f) against real
//! PostgreSQL with the real roles: the verified phones of the context
//! organization's active Owners and Managers, for shared only.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_review_alert_test`.

mod common;

use scanpay_tx::testing::{seed_member, seed_organization, seed_user};
use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_review_alert_test"))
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

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

async fn phones(role: &str, org: Option<Uuid>) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT p FROM shared.review_alert_phones() p ORDER BY p")
        .fetch_all(&mut acting_as(role, None, org).await)
        .await
}

async fn phone_of(user: Uuid) -> String {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    sqlx::query_scalar("SELECT value_e164 FROM shared.user_identifiers WHERE user_id = $1")
        .bind(user)
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_2f_only_the_organizations_active_owners_and_managers_are_texted() {
    let options = options().await;
    let owner = seed_user(&options, 1).await.user_id;
    let org = seed_organization(&options, owner, "active").await;
    let manager = seed_user(&options, 2).await.user_id;
    seed_member(&options, org, manager, "manager", "active").await;
    for (n, role, status) in [
        (3, "cashier", "active"),
        (4, "finance", "active"),
        (5, "viewer", "active"),
        (6, "manager", "suspended"),
        (7, "manager", "revoked"),
    ] {
        let user = seed_user(&options, n).await.user_id;
        seed_member(&options, org, user, role, status).await;
    }
    let stranger = seed_user(&options, 8).await.user_id;
    seed_organization(&options, stranger, "active").await;
    let mut expected = vec![phone_of(owner).await, phone_of(manager).await];
    expected.sort();
    let found = phones("shared_producer", Some(org.as_uuid())).await;
    assert_eq!(found.unwrap(), expected);
    assert!(phones("shared_producer", None).await.unwrap().is_empty());
}

#[tokio::test]
async fn slice_2f_no_other_domain_reads_the_phones() {
    for role in [
        "retail_producer",
        "organization_producer",
        "messaging_producer",
    ] {
        let read = phones(role, Some(Uuid::now_v7())).await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
}
