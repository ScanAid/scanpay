//! retail's `receipt_shops` (04 §8.4; slice 2d): the shop's details as they
//! were when a receipt was issued, against real PostgreSQL with the real
//! roles. The commands that fill it are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_receipt_shop_test`.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_receipt_shop_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(o: u32, n: u32) -> String {
    format!("0193b3a0-{o:04x}-7000-8000-{n:012x}")
}

/// `scanpay_app` acting as `domain`'s producer for organization `o`.
async fn producer(domain: &str, o: u32) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    for (setting, value) in [
        ("role", format!("{domain}_producer")),
        ("app.organization_id", id(o, 0)),
    ] {
        sqlx::query("SELECT set_config($1, $2, false)")
            .bind(setting)
            .bind(value)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn
}

async fn till(o: u32) {
    sqlx::query(
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
           next_receipt_seq, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, $2::uuid, gen_random_uuid(), 'T01', 'Till', 'active', 1, $1::uuid, \
                 clock_timestamp(), 1)",
    )
    .bind(id(o, 1))
    .bind(id(o, 0))
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn record(
    conn: &mut PgConnection,
    o: u32,
    till_of: u32,
    number: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.receipt_shops (organization_id, number, till_id, branch_ref, \
           business_name, tpin, branch_phone, branch_address, recorded_at) \
         VALUES ($1::uuid, $2, $3::uuid, $3::uuid, 'Kabwe Mart', '1002003004', \
                 '+260211234567', 'Plot 5', clock_timestamp())",
    )
    .bind(id(o, 0))
    .bind(number)
    .bind(id(till_of, 1))
    .execute(conn)
    .await
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

#[tokio::test]
async fn slice_2d_a_receipts_details_are_recorded_once_and_never_change() {
    till(1).await;
    let mut retail = producer("retail", 1).await;
    record(&mut retail, 1, 1, "B01-T01-000001").await.unwrap();
    assert_eq!(
        code(record(&mut retail, 1, 1, "B01-T01-000001").await).as_deref(),
        Some("23505"),
        "once a number"
    );
    assert_eq!(
        code(record(&mut retail, 1, 1, "not a number").await).as_deref(),
        Some("23514")
    );
    for change in [
        "UPDATE retail.receipt_shops SET branch_address = 'Plot 6'",
        "DELETE FROM retail.receipt_shops",
    ] {
        let refused = sqlx::query(change).execute(&mut retail).await;
        assert_eq!(code(refused).as_deref(), Some("42501"), "R3: {change}");
    }
}

#[tokio::test]
async fn r08_a_receipts_details_stay_in_their_organization() {
    till(2).await;
    till(3).await;
    let mut two = producer("retail", 2).await;
    record(&mut two, 2, 2, "B01-T01-000001").await.unwrap();
    assert_eq!(
        code(record(&mut two, 3, 3, "B01-T01-000009").await).as_deref(),
        Some("42501"),
        "another organization's row"
    );
    assert_eq!(
        code(record(&mut two, 2, 3, "B01-T01-000002").await).as_deref(),
        Some("23503"),
        "another organization's till"
    );
    let mut three = producer("retail", 3).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.receipt_shops")
        .fetch_one(&mut three)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let mut shared = producer("shared", 2).await;
    let refused = sqlx::query("SELECT 1 FROM retail.receipt_shops")
        .fetch_all(&mut shared)
        .await;
    assert_eq!(code(refused).as_deref(), Some("42501"));
}

#[tokio::test]
async fn receipt_shops_is_owned_by_scanpay_owner_with_rls_forced() {
    let row: (String, bool, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner)::text, relrowsecurity, relforcerowsecurity \
         FROM pg_class WHERE oid = 'retail.receipt_shops'::regclass",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(row, ("scanpay_owner".to_owned(), true, true));
}
