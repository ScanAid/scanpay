//! retail's receipt reprints (04 §8.4; POS-09), against real PostgreSQL with
//! the real roles: `receipt_reprints` and each receipt's reprint counter.
//! The reprint command is tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_reprint_test`. Each test uses its own organization and ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_reprint_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a0-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const SALE: u32 = 4;
const RECEIPT: u32 = 5;

/// Logs in as `scanpay_app`, then acts as `retail_producer` with `org` as
/// the tenant context, as a transaction from `scanpay-tx` would.
async fn producer(org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql("SET ROLE retail_producer"))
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

/// Organization `o` with a till, a till session and one completed K15 sale
/// with receipt `B01-T03-000001`, as superuser, in one transaction.
async fn seed(o: u32) -> String {
    let org = org(o);
    let mut conn = superuser().await;
    let mut tx = conn.begin().await.unwrap();
    for statement in [
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
           created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 2, $2::uuid, clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version) \
         VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, 'open', \
           clock_timestamp(), 1)",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($4::uuid, $1::uuid, 'Soda', true, 1500, 'ZMW', $2::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version) \
         VALUES ($5::uuid, $1::uuid, $3::uuid, $2::uuid, $2::uuid, $2::uuid, 'open', 'ZMW', 1500, \
           clock_timestamp(), 1)",
        "INSERT INTO retail.sale_lines (organization_id, sale_id, line_no, product_ref, \
           product_name, quantity, unit_price_minor, line_total_minor) \
         VALUES ($1::uuid, $5::uuid, 1, $4::uuid, 'Soda', 1, 1500, 1500)",
        "INSERT INTO retail.tenders (id, organization_id, sale_id, origin, currency, \
           amount_minor, cash_received_minor, change_minor, cash_returned_minor, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $5::uuid, 'cash', 'ZMW', 1500, 1500, 0, 0, \
           $2::uuid, clock_timestamp())",
        "INSERT INTO retail.receipts (id, organization_id, sale_id, till_id, number, issued_at) \
         VALUES ($6::uuid, $1::uuid, $5::uuid, $2::uuid, 'B01-T03-000001', clock_timestamp())",
        "UPDATE retail.pos_sales SET state = 'completed', completed_at = clock_timestamp(), \
           version = version + 1 WHERE id = $5::uuid",
    ] {
        sqlx::query(statement)
            .bind(&org)
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, PRODUCT))
            .bind(id(o, SALE))
            .bind(id(o, RECEIPT))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    org
}

async fn bump(conn: &mut PgConnection, o: u32, by: i32) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE retail.receipts SET reprint_count = reprint_count + $2 WHERE id = $1::uuid \
         RETURNING reprint_count",
    )
    .bind(id(o, RECEIPT))
    .bind(by)
    .fetch_one(conn)
    .await
}

async fn insert_reprint(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    receipt_org: u32,
    reprint_no: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.receipt_reprints (id, organization_id, receipt_id, reprint_no, \
           till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, $4::uuid, $4::uuid, $4::uuid, \
           $4::uuid, clock_timestamp())",
    )
    .bind(org)
    .bind(id(receipt_org, RECEIPT))
    .bind(reprint_no)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

/// One reprint as the command records it: the count, then its row.
async fn reprint(conn: &mut PgConnection, org: &str, o: u32) -> Result<i32, sqlx::Error> {
    let mut tx = conn.begin().await?;
    let n = bump(&mut tx, o, 1).await?;
    insert_reprint(&mut tx, org, o, o, n).await?;
    tx.commit().await?;
    Ok(n)
}

#[tokio::test]
async fn pos09_each_reprint_takes_its_receipts_next_number() {
    let o = 1;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    assert_eq!(reprint(&mut conn, &org, o).await.unwrap(), 1);
    assert_eq!(reprint(&mut conn, &org, o).await.unwrap(), 2);
    let rows: Vec<i32> =
        sqlx::query_scalar("SELECT reprint_no FROM retail.receipt_reprints ORDER BY reprint_no")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(rows, [1, 2]);
}

#[tokio::test]
async fn a_reprint_number_is_the_receipts_count() {
    let o = 2;
    let org = seed(o).await;
    let mut conn = producer(&org).await;

    let unbumped = insert_reprint(&mut conn, &org, o, o, 1).await;
    assert_eq!(code(unbumped).as_deref(), Some("23514"), "count still 0");

    let mut tx = conn.begin().await.unwrap();
    bump(&mut tx, o, 1).await.unwrap();
    let skipped = insert_reprint(&mut tx, &org, o, o, 2).await;
    assert_eq!(code(skipped).as_deref(), Some("23514"));
    tx.rollback().await.unwrap();

    reprint(&mut conn, &org, o).await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    bump(&mut tx, o, 1).await.unwrap();
    let reused = insert_reprint(&mut tx, &org, o, o, 1).await;
    assert_eq!(code(reused).as_deref(), Some("23514"), "1 is taken");
}

#[tokio::test]
async fn the_count_never_moves_without_its_reprint() {
    let o = 3;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    let mut tx = conn.begin().await.unwrap();
    bump(&mut tx, o, 1).await.unwrap();
    assert_eq!(code(tx.commit().await).as_deref(), Some("23514"));

    let count: i32 =
        sqlx::query_scalar("SELECT reprint_count FROM retail.receipts WHERE id = $1::uuid")
            .bind(id(o, RECEIPT))
            .fetch_one(&mut conn)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn the_count_moves_forward_by_one_and_nothing_else_of_a_receipt_changes() {
    let o = 4;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    assert_eq!(code(bump(&mut conn, o, 2).await).as_deref(), Some("23514"));
    assert_eq!(code(bump(&mut conn, o, -1).await).as_deref(), Some("23514"));
    assert_eq!(code(bump(&mut conn, o, 0).await).as_deref(), Some("23514"));

    // Even the owner can't rewrite a receipt.
    let rewritten = sqlx::query(
        "UPDATE retail.receipts SET number = 'B01-T03-000009', reprint_count = 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(o, RECEIPT))
    .execute(&mut superuser().await)
    .await;
    assert_eq!(code(rewritten).as_deref(), Some("23514"));
}

#[tokio::test]
async fn the_producer_never_edits_or_deletes_a_reprint_or_a_receipt() {
    let o = 5;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    reprint(&mut conn, &org, o).await.unwrap();
    for statement in [
        "UPDATE retail.receipt_reprints SET reprint_no = 9 WHERE receipt_id = $1::uuid",
        "UPDATE retail.receipt_reprints SET printed_at = clock_timestamp() \
         WHERE receipt_id = $1::uuid",
        "DELETE FROM retail.receipt_reprints WHERE receipt_id = $1::uuid",
        "UPDATE retail.receipts SET issued_at = clock_timestamp() WHERE id = $1::uuid",
        "DELETE FROM retail.receipts WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(statement)
            .bind(id(o, RECEIPT))
            .execute(&mut conn)
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{statement}");
    }
}

#[tokio::test]
async fn r8_reprints_are_reached_only_in_their_own_organization() {
    let (a, b) = (6, 7);
    let org_a = seed(a).await;
    let org_b = seed(b).await;
    reprint(&mut producer(&org_a).await, &org_a, a)
        .await
        .unwrap();

    let mut other = producer(&org_b).await;
    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.receipt_reprints WHERE receipt_id = $1::uuid) \
              + (SELECT count(*) FROM retail.receipts WHERE id = $1::uuid)",
    )
    .bind(id(a, RECEIPT))
    .fetch_one(&mut other)
    .await
    .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");

    let into_other = insert_reprint(&mut other, &org_a, a, a, 2).await;
    assert_eq!(code(into_other).as_deref(), Some("42501"), "RLS check");
    let bumped_other = bump(&mut other, a, 1).await;
    assert!(
        matches!(bumped_other, Err(sqlx::Error::RowNotFound)),
        "another organization's receipt matches no row"
    );
}
