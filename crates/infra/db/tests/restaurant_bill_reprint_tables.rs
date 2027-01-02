//! Restaurant bill reprints (04 §8.4; V5; POS-09, decided by Mwapsam 27 Dec
//! 2026), against real PostgreSQL with the real roles:
//! `restaurant_bill_reprints`, append-only, numbered per receipt 1, 2, 3 ...: a
//! paid bill's, or each paid share's of a bill paid by shares (V32). Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_bill_reprints_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_bill_reprints_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a4-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const TABLE: u32 = 4;
const ORDER: u32 = 10;
const BILL: u32 = 20;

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

fn failed(result: Result<impl Sized, sqlx::Error>) -> bool {
    result.is_err()
}

/// Runs `statements` in one transaction, as `conn`'s role, so the checks
/// made at commit run too. Each statement binds the organization number's
/// ids: $1 organization, $2 till, $3 session, $4 product, $5 table, $6
/// order, $7 bill.
async fn run(
    conn: &mut PgConnection,
    o: u32,
    statements: &[&'static str],
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    for &statement in statements {
        sqlx::query(statement)
            .bind(org(o))
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, PRODUCT))
            .bind(id(o, TABLE))
            .bind(id(o, ORDER))
            .bind(id(o, BILL))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Organization `o` with a till, an open session, a product, a table and an
/// open order at that table with two sodas (K30), as superuser.
async fn seed(o: u32) {
    run(
        &mut superuser().await,
        o,
        &[
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 1, \
               $2::uuid, clock_timestamp(), 1)",
            "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
               cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
               version) \
             VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, \
               'open', clock_timestamp(), 1)",
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($4::uuid, $1::uuid, 'Soda', true, 1500, 'ZMW', $2::uuid, \
               clock_timestamp(), clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_tables (id, organization_id, branch_ref, name, status, \
               version, created_by_user_id, created_at) \
             VALUES ($5::uuid, $1::uuid, \
               (SELECT branch_ref FROM retail.tills WHERE id = $2::uuid), 'T1', 'active', 1, $2::uuid, \
               clock_timestamp())",
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($6::uuid, $1::uuid, $3::uuid, $5::uuid, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $6::uuid, 1, 1, 'add', $4::uuid, 'Soda', 1500, 2, $2::uuid, \
               clock_timestamp())",
        ],
    )
    .await
    .unwrap();
}

const PRODUCE: &str = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
       till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
       produced_at, version) \
     VALUES ($7::uuid, $1::uuid, $6::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 3000, $2::uuid, \
       clock_timestamp(), 1)";
const LINE: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
       product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
     VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 2, 3000)";
const BILLED: &str = "UPDATE retail.restaurant_orders SET status = 'billed', version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $6::uuid";
const CASH: &str = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, \
       origin, currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
       recorded_at) \
     VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 3000, 3000, 0, $2::uuid, \
       clock_timestamp())";
const PAID: &str = "UPDATE retail.restaurant_bills SET status = 'paid', \
       receipt_number = 'B01-T03-000001', completed_at = clock_timestamp(), version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $7::uuid";
const CLOSED: &str = "UPDATE retail.restaurant_orders SET status = 'closed', version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $6::uuid";
const VOIDED: &str = "UPDATE retail.restaurant_bills SET status = 'voided', \
       void_reason = 'wrong table', voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), \
       version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $7::uuid";
const REOPENED: &str = "UPDATE retail.restaurant_orders SET status = 'open', version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $6::uuid";

/// Reprint number `$8` of the bill, at its till.
const REPRINT: &str = "INSERT INTO retail.restaurant_bill_reprints (id, organization_id, bill_id, \
       reprint_no, till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
     VALUES (gen_random_uuid(), $1::uuid, $7::uuid, $8, $2::uuid, $2::uuid, $2::uuid, $2::uuid, \
       clock_timestamp())";

async fn reprint(conn: &mut PgConnection, o: u32, n: i32) -> Result<(), sqlx::Error> {
    sqlx::query(REPRINT)
        .bind(org(o))
        .bind(id(o, TILL))
        .bind(id(o, SESSION))
        .bind(id(o, PRODUCT))
        .bind(id(o, TABLE))
        .bind(id(o, ORDER))
        .bind(id(o, BILL))
        .bind(n)
        .execute(conn)
        .await
        .map(|_| ())
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.into_owned()),
        _ => None,
    }
}

#[tokio::test]
async fn pos09_a_paid_bill_is_reprinted_1_2_3_and_never_out_of_turn() {
    seed(1).await;
    let mut conn = producer(&org(1)).await;
    run(&mut conn, 1, &[PRODUCE, LINE, BILLED]).await.unwrap();
    assert!(
        failed(reprint(&mut conn, 1, 1).await),
        "an unpaid bill has no receipt to reprint"
    );
    run(&mut conn, 1, &[CASH, PAID, CLOSED]).await.unwrap();
    assert!(failed(reprint(&mut conn, 1, 2).await), "the first is 1");
    reprint(&mut conn, 1, 1).await.unwrap();
    assert!(failed(reprint(&mut conn, 1, 1).await), "1 is taken");
    assert!(failed(reprint(&mut conn, 1, 3).await), "2 comes next");
    reprint(&mut conn, 1, 2).await.unwrap();
}

#[tokio::test]
async fn pos09_a_reprint_is_never_changed_or_removed() {
    seed(2).await;
    let mut conn = producer(&org(2)).await;
    run(&mut conn, 2, &[PRODUCE, LINE, BILLED, CASH, PAID, CLOSED])
        .await
        .unwrap();
    reprint(&mut conn, 2, 1).await.unwrap();
    for statement in [
        "UPDATE retail.restaurant_bill_reprints SET reprint_no = 5",
        "DELETE FROM retail.restaurant_bill_reprints",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_reprint_and_cannot_add_one() {
    seed(3).await;
    let mut conn = producer(&org(3)).await;
    run(&mut conn, 3, &[PRODUCE, LINE, BILLED, CASH, PAID, CLOSED])
        .await
        .unwrap();
    reprint(&mut conn, 3, 1).await.unwrap();
    let mut other = producer(&org(4)).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.restaurant_bill_reprints")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let theirs = sqlx::query(
        "INSERT INTO retail.restaurant_bill_reprints (id, organization_id, bill_id, reprint_no, \
           till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 2, $3::uuid, $3::uuid, $3::uuid, \
           $3::uuid, clock_timestamp())",
    )
    .bind(org(3))
    .bind(id(3, BILL))
    .bind(id(3, TILL))
    .execute(&mut other)
    .await;
    assert!(failed(theirs), "row-level security");
}

#[tokio::test]
async fn pos09_a_voided_bill_is_never_reprinted() {
    seed(5).await;
    let mut conn = producer(&org(5)).await;
    run(&mut conn, 5, &[PRODUCE, LINE, BILLED, VOIDED, REOPENED])
        .await
        .unwrap();
    assert!(
        failed(reprint(&mut conn, 5, 1).await),
        "a voided bill has no receipt to reprint"
    );
}

const SHARE: &str = "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, \
       kind, currency, amount_minor, state, held_until, created_by_user_id, created_at, version) \
     VALUES ($4::uuid, $1::uuid, $7::uuid, 'all', 'ZMW', 3000, 'held', \
       clock_timestamp() + interval '10 minutes', $2::uuid, clock_timestamp(), 1)";
const SHARE_CASH: &str = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, \
       bill_id, origin, currency, amount_minor, cash_received_minor, change_minor, \
       recorded_by_user_id, recorded_at, share_id) \
     VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 3000, 3000, 0, $2::uuid, \
       clock_timestamp(), $4::uuid)";
const SHARE_PAID: &str = "UPDATE retail.restaurant_bill_shares SET state = 'paid', \
       paid_at = clock_timestamp(), receipt_number = 'B01-T03-000001', version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $4::uuid";

/// Reprint `n` of the receipt of the share, which has the product's id here.
async fn reprint_share(conn: &mut PgConnection, o: u32, n: i32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.restaurant_bill_reprints (id, organization_id, bill_id, share_id, \
           reprint_no, till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3::uuid, $4, $5::uuid, $5::uuid, \
           $5::uuid, $5::uuid, clock_timestamp())",
    )
    .bind(org(o))
    .bind(id(o, BILL))
    .bind(id(o, PRODUCT))
    .bind(n)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn pos09_a_bill_paid_by_shares_is_reprinted_by_the_share_once_it_is_paid() {
    seed(6).await;
    let mut conn = producer(&org(6)).await;
    run(&mut conn, 6, &[PRODUCE, LINE, BILLED, SHARE])
        .await
        .unwrap();
    assert!(
        failed(reprint_share(&mut conn, 6, 1).await),
        "a held share has no receipt"
    );
    run(&mut conn, 6, &[SHARE_CASH, SHARE_PAID, PAID, CLOSED])
        .await
        .unwrap();
    assert!(
        failed(reprint(&mut conn, 6, 1).await),
        "the reprint must say whose receipt it is"
    );
    assert!(
        failed(reprint_share(&mut conn, 6, 2).await),
        "the first is 1"
    );
    reprint_share(&mut conn, 6, 1).await.unwrap();
    reprint_share(&mut conn, 6, 2).await.unwrap();
}
