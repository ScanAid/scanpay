//! Restaurant bills (04 §8.4; V5, decided 26 Dec 2026), against real
//! PostgreSQL with the real roles: `restaurant_bills`, their frozen
//! `restaurant_bill_lines` and their `restaurant_bill_tenders`, the order's
//! `billed` and `closed` states, a bill's cash (`bill_in`) and its stock
//! movements (`bill`). Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_bills_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_bills_test"))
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

async fn status(table: &'static str, o: u32, n: u32) -> String {
    let sql = match table {
        "orders" => "SELECT status FROM retail.restaurant_orders WHERE id = $1::uuid",
        _ => "SELECT status FROM retail.restaurant_bills WHERE id = $1::uuid",
    };
    sqlx::query_scalar(sql)
        .bind(id(o, n))
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn v5_a_bill_is_produced_with_lines_that_add_up_to_its_total() {
    seed(1).await;
    let mut conn = producer(&org(1)).await;
    assert!(
        failed(run(&mut conn, 1, &[PRODUCE, BILLED]).await),
        "a bill needs its lines"
    );
    let wrong = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
           product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
         VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 1, 1500)";
    assert!(
        failed(run(&mut conn, 1, &[PRODUCE, wrong, BILLED]).await),
        "lines add up to the total"
    );
    let bad_line = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
           product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
         VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 2, 2999)";
    assert!(
        failed(run(&mut conn, 1, &[PRODUCE, bad_line, BILLED]).await),
        "a line is price × quantity"
    );
    run(&mut conn, 1, &[PRODUCE, LINE, BILLED]).await.unwrap();
    assert_eq!(status("orders", 1, ORDER).await, "billed");
    assert_eq!(status("bills", 1, BILL).await, "open");
}

#[tokio::test]
async fn v5_an_order_is_billed_only_with_an_open_bill_and_then_takes_no_lines() {
    seed(2).await;
    let mut conn = producer(&org(2)).await;
    assert!(
        failed(run(&mut conn, 2, &[BILLED]).await),
        "billed needs its open bill"
    );
    run(&mut conn, 2, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let more = "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
           action, product_ref, product_name, unit_price_minor, quantity, recorded_by_user_id, \
           recorded_at) \
         VALUES ($1::uuid, $6::uuid, 2, 2, 'add', $4::uuid, 'Soda', 1500, 1, $2::uuid, \
           clock_timestamp())";
    assert!(
        failed(run(&mut conn, 2, &[more]).await),
        "a billed order takes no lines"
    );
    let cancel = "UPDATE retail.restaurant_orders SET status = 'cancelled', cancel_reason = 'x', \
           cancelled_by_user_id = $2::uuid, cancelled_at = clock_timestamp(), \
           version = version + 1 WHERE id = $6::uuid";
    assert!(
        failed(run(&mut conn, 2, &[cancel]).await),
        "a billed order is not cancelled"
    );
}

#[tokio::test]
async fn v5_one_live_bill_per_order_and_a_void_reopens_the_order() {
    seed(3).await;
    let mut conn = producer(&org(3)).await;
    run(&mut conn, 3, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let second = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
           till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
           produced_at, version) \
         VALUES (gen_random_uuid(), $1::uuid, $6::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 3000, \
           $2::uuid, clock_timestamp(), 1)";
    assert!(
        failed(run(&mut conn, 3, &[second]).await),
        "one live bill an order"
    );
    assert!(
        failed(run(&mut conn, 3, &[REOPENED]).await),
        "an order with an open bill stays billed"
    );
    run(&mut conn, 3, &[VOIDED, REOPENED]).await.unwrap();
    assert_eq!(status("bills", 3, BILL).await, "voided");
    assert_eq!(status("orders", 3, ORDER).await, "open");
    let unvoid = "UPDATE retail.restaurant_bills SET status = 'open', version = version + 1 \
         WHERE id = $7::uuid";
    assert!(
        failed(run(&mut conn, 3, &[unvoid]).await),
        "a voided bill is final"
    );
}

#[tokio::test]
async fn v5_a_void_needs_no_tender_and_says_why_who_and_when() {
    seed(4).await;
    let mut conn = producer(&org(4)).await;
    run(&mut conn, 4, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let no_reason = "UPDATE retail.restaurant_bills SET status = 'voided', \
           voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), version = version + 1 \
         WHERE id = $7::uuid";
    assert!(failed(run(&mut conn, 4, &[no_reason]).await));
    let part = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
           currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
           recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 1000, 1000, 0, $2::uuid, \
           clock_timestamp())";
    run(&mut conn, 4, &[part]).await.unwrap();
    assert!(
        failed(run(&mut conn, 4, &[VOIDED]).await),
        "a bill with a tender is never voided"
    );
}

#[tokio::test]
async fn v5_tenders_stay_within_the_bill_and_the_covering_one_pays_it() {
    seed(5).await;
    let mut conn = producer(&org(5)).await;
    run(&mut conn, 5, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let over = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
           currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
           recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 3001, 3001, 0, $2::uuid, \
           clock_timestamp())";
    assert!(
        failed(run(&mut conn, 5, &[over]).await),
        "tenders never exceed the bill"
    );
    assert!(
        failed(run(&mut conn, 5, &[CASH]).await),
        "a covered bill is paid in the same transaction"
    );
    let early = "UPDATE retail.restaurant_bills SET status = 'paid', \
           receipt_number = 'B01-T03-000001', completed_at = clock_timestamp(), \
           version = version + 1 WHERE id = $7::uuid";
    assert!(
        failed(run(&mut conn, 5, &[early]).await),
        "paid needs tenders that cover it"
    );
    let no_receipt = "UPDATE retail.restaurant_bills SET status = 'paid', \
           completed_at = clock_timestamp(), version = version + 1 WHERE id = $7::uuid";
    assert!(
        failed(run(&mut conn, 5, &[CASH, no_receipt]).await),
        "paid has its receipt number"
    );
    run(&mut conn, 5, &[CASH, PAID, CLOSED]).await.unwrap();
    assert_eq!(status("bills", 5, BILL).await, "paid");
    assert_eq!(status("orders", 5, ORDER).await, "closed");
    let after = "UPDATE retail.restaurant_bills SET version = version + 1 WHERE id = $7::uuid";
    assert!(
        failed(run(&mut conn, 5, &[after]).await),
        "a paid bill is final"
    );
    let reopen = "UPDATE retail.restaurant_orders SET status = 'open', version = version + 1 \
         WHERE id = $6::uuid";
    assert!(
        failed(run(&mut conn, 5, &[reopen]).await),
        "a closed order is final"
    );
}

#[tokio::test]
async fn v5_an_order_closes_only_when_its_bill_is_paid() {
    seed(6).await;
    let mut conn = producer(&org(6)).await;
    run(&mut conn, 6, &[PRODUCE, LINE, BILLED]).await.unwrap();
    assert!(failed(run(&mut conn, 6, &[CLOSED]).await));
}

#[tokio::test]
async fn v5_a_recorded_tender_names_its_method_and_takes_no_cash() {
    seed(7).await;
    let mut conn = producer(&org(7)).await;
    run(&mut conn, 7, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let no_method = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, \
           origin, currency, amount_minor, cash_received_minor, change_minor, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'recorded_external', 'ZMW', 1000, 0, 0, \
           $2::uuid, clock_timestamp())";
    assert!(failed(run(&mut conn, 7, &[no_method]).await));
    let card = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
           currency, amount_minor, cash_received_minor, change_minor, method, reference, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'recorded_external', 'ZMW', 1000, 0, 0, \
           'card', 'AUTH-1', $2::uuid, clock_timestamp())";
    run(&mut conn, 7, &[card]).await.unwrap();
}

#[tokio::test]
async fn v5_a_table_holds_one_open_or_billed_order() {
    seed(8).await;
    let mut conn = producer(&org(8)).await;
    run(&mut conn, 8, &[PRODUCE, LINE, BILLED]).await.unwrap();
    let another = "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
           table_id, call_number, created_by_user_id, status, created_at, version) \
         VALUES ('0193b3a0-0008-7000-8000-0000000000ff', $1::uuid, $3::uuid, $5::uuid, 2, \
           $2::uuid, 'open', clock_timestamp(), 1)";
    assert!(
        failed(run(&mut conn, 8, &[another]).await),
        "a billed order still holds its table"
    );
}

#[tokio::test]
async fn v5_a_bills_cash_is_a_bill_in_movement() {
    seed(9).await;
    let mut conn = producer(&org(9)).await;
    let cash_in = "INSERT INTO retail.cash_movements (id, organization_id, till_session_id, kind, \
           amount_minor, source_ref, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $3::uuid, 'bill_in', 3000, $7::uuid, \
           clock_timestamp())";
    run(&mut conn, 9, &[cash_in]).await.unwrap();
}

#[tokio::test]
async fn v5_a_paid_bill_takes_exactly_its_units_out_of_stock_once() {
    seed(10).await;
    run(
        &mut superuser().await,
        10,
        &[
            "INSERT INTO retail.stock_levels (organization_id, product_id, tracked, on_hand, \
               last_seq, updated_at, branch_ref) \
             VALUES ($1::uuid, $4::uuid, true, 10, 1, clock_timestamp(), \
                     (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)), \
                    ($1::uuid, $4::uuid, true, 10, 1, clock_timestamp(), $2::uuid)",
            "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
               quantity, on_hand_after, recorded_by_user_id, recorded_at, branch_ref) \
             SELECT gen_random_uuid(), $1::uuid, $4::uuid, 1, 'opening_count', 10, 10, $2::uuid, \
               clock_timestamp(), branch_ref FROM retail.stock_levels WHERE product_id = $4::uuid",
        ],
    )
    .await
    .unwrap();
    let mut conn = producer(&org(10)).await;
    run(&mut conn, 10, &[PRODUCE, LINE, BILLED]).await.unwrap();
    const LEVEL: &str = "UPDATE retail.stock_levels SET on_hand = on_hand - 2, \
           last_seq = last_seq + 1 \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    const TAKE: &str = "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, \
           kind, quantity, on_hand_after, bill_id, recorded_by_user_id, recorded_at, \
           branch_ref) \
         SELECT gen_random_uuid(), $1::uuid, $4::uuid, last_seq, 'bill', -2, on_hand, $7::uuid, \
           $2::uuid, clock_timestamp(), branch_ref FROM retail.stock_levels \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    assert!(
        failed(run(&mut conn, 10, &[LEVEL, TAKE]).await),
        "only a paid bill moves stock"
    );
    // The same bill out of the other branch's stock ($2 stands for it).
    const LEVEL_THERE: &str = "UPDATE retail.stock_levels SET on_hand = on_hand - 2, \
           last_seq = last_seq + 1 WHERE product_id = $4::uuid AND branch_ref = $2::uuid";
    const TAKE_THERE: &str = "INSERT INTO retail.stock_movements (id, organization_id, \
           product_id, seq, kind, quantity, on_hand_after, bill_id, recorded_by_user_id, \
           recorded_at, branch_ref) \
         SELECT gen_random_uuid(), $1::uuid, $4::uuid, last_seq, 'bill', -2, on_hand, $7::uuid, \
           $2::uuid, clock_timestamp(), branch_ref FROM retail.stock_levels \
         WHERE product_id = $4::uuid AND branch_ref = $2::uuid";
    let elsewhere = [CASH, PAID, CLOSED, LEVEL_THERE, TAKE_THERE];
    let refused = run(&mut conn, 10, &elsewhere).await.unwrap_err();
    assert!(
        refused.to_string().contains("in its own branch"),
        "{refused}"
    );
    run(&mut conn, 10, &[CASH, PAID, CLOSED, LEVEL, TAKE])
        .await
        .unwrap();
    assert!(
        failed(run(&mut conn, 10, &[LEVEL, TAKE]).await),
        "once per bill and product"
    );
    let wrong = "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
           quantity, on_hand_after, recorded_by_user_id, recorded_at, branch_ref) \
         SELECT gen_random_uuid(), $1::uuid, $4::uuid, last_seq, 'bill', -2, on_hand, $2::uuid, \
           clock_timestamp(), branch_ref FROM retail.stock_levels \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    assert!(
        failed(run(&mut conn, 10, &[LEVEL, wrong]).await),
        "a bill movement names its bill"
    );
}

#[tokio::test]
async fn v5_bill_records_are_never_deleted_or_rewritten_by_the_producer() {
    seed(11).await;
    let mut conn = producer(&org(11)).await;
    run(&mut conn, 11, &[PRODUCE, LINE, BILLED]).await.unwrap();
    for statement in [
        "DELETE FROM retail.restaurant_bills WHERE id = $7::uuid",
        "DELETE FROM retail.restaurant_bill_lines WHERE bill_id = $7::uuid",
        "UPDATE retail.restaurant_bills SET total_minor = 1 WHERE id = $7::uuid",
        "UPDATE retail.restaurant_bill_lines SET quantity = 1 WHERE bill_id = $7::uuid",
    ] {
        assert!(
            failed(run(&mut conn, 11, &[statement]).await),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn r8_bills_lines_and_tenders_are_reached_only_in_their_own_organization() {
    seed(12).await;
    let mut conn = producer(&org(12)).await;
    run(&mut conn, 12, &[PRODUCE, LINE, BILLED, CASH, PAID, CLOSED])
        .await
        .unwrap();
    let mut other = producer(&org(13)).await;
    for sql in [
        "SELECT count(*) FROM retail.restaurant_bills",
        "SELECT count(*) FROM retail.restaurant_bill_lines",
        "SELECT count(*) FROM retail.restaurant_bill_tenders",
    ] {
        let seen: i64 = sqlx::query_scalar(sql).fetch_one(&mut other).await.unwrap();
        assert_eq!(seen, 0, "{sql}");
        let own: i64 = sqlx::query_scalar(sql).fetch_one(&mut conn).await.unwrap();
        assert_eq!(own, 1, "{sql}");
    }
}
