//! Restaurant split bills (04 §8.4; V5, decided 26 Dec 2026; the split rules
//! chosen by Mwapsam the same day), against real PostgreSQL with the real
//! roles. A split makes one bill per part, sharing a `split_id`: by lines
//! (each live order line whole in exactly one part) or into equal parts (no
//! lines of their own; the last part takes the remainder). A split's parts
//! add up to the order, an order never holds a whole bill and a split at
//! once, the parts are voided together and only with no tender on any, the
//! order closes when every part is paid, and the stock leaves then, once,
//! for the order's units. Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_bill_splits_test`. Each test uses its own
//! organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_bill_splits_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a1-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const TABLE: u32 = 4;
const ORDER: u32 = 10;
const PART_1: u32 = 21;
const PART_2: u32 = 22;
const WHOLE: u32 = 23;
const SPLIT: u32 = 30;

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

/// Runs `statements` in one transaction, so the checks made at commit run
/// too. Binds: $1 organization, $2 till, $3 session, $4 product, $5 table,
/// $6 order, $7 part 1, $8 part 2, $9 a whole bill, $10 the split.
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
            .bind(id(o, PART_1))
            .bind(id(o, PART_2))
            .bind(id(o, WHOLE))
            .bind(id(o, SPLIT))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Organization `o` with a till, an open session, a product and an open
/// order with two live lines: line 1, two sodas at K15 (K30), and line 2,
/// one soda at K15.01, so the order is K45.01.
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
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($6::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $6::uuid, 1, 1, 'add', $4::uuid, 'Soda', 1500, 2, $2::uuid, \
               clock_timestamp()), \
                    ($1::uuid, $6::uuid, 2, 2, 'add', $4::uuid, 'Soda', 1501, 1, $2::uuid, \
               clock_timestamp())",
        ],
    )
    .await
    .unwrap();
}

macro_rules! part {
    ($bill:literal, $total:literal, $kind:literal, $no:literal, $count:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
               till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
               produced_at, version, split_id, split_kind, part_no, part_count) \
             VALUES (",
            $bill,
            ", $1::uuid, $6::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', ",
            $total,
            ", $2::uuid, clock_timestamp(), 1, $10::uuid, '",
            $kind,
            "', ",
            $no,
            ", ",
            $count,
            ")"
        )
    };
}

const EQUAL_1: &str = part!("$7::uuid", "2250", "equal", "1", "2");
const EQUAL_2: &str = part!("$8::uuid", "2251", "equal", "2", "2");
const LINES_1: &str = part!("$7::uuid", "3000", "lines", "1", "2");
const LINES_2: &str = part!("$8::uuid", "1501", "lines", "2", "2");
const LINE_1_ON_1: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
       line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
     VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 2, 3000)";
const LINE_2_ON_2: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
       line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
     VALUES ($1::uuid, $8::uuid, 2, $4::uuid, 'Soda', 1501, 1501, 1, 1501)";
const BILLED: &str = "UPDATE retail.restaurant_orders SET status = 'billed', version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $6::uuid";
const REOPENED: &str = "UPDATE retail.restaurant_orders SET status = 'open', \
       version = version + 1 WHERE organization_id = $1::uuid AND id = $6::uuid";
const CLOSED: &str = "UPDATE retail.restaurant_orders SET status = 'closed', \
       version = version + 1 WHERE organization_id = $1::uuid AND id = $6::uuid";
const VOID_1: &str = "UPDATE retail.restaurant_bills SET status = 'voided', void_reason = 'redo', \
       voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $7::uuid";
const VOID_2: &str = "UPDATE retail.restaurant_bills SET status = 'voided', void_reason = 'redo', \
       voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $8::uuid";
const CASH_1: &str = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, \
       origin, currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
       recorded_at) \
     VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 2250, 2250, 0, $2::uuid, \
       clock_timestamp())";
const CASH_2: &str = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, \
       origin, currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
       recorded_at) \
     VALUES (gen_random_uuid(), $1::uuid, $8::uuid, 'cash', 'ZMW', 2251, 2251, 0, $2::uuid, \
       clock_timestamp())";
const PART_OF_2: &str = "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, \
       origin, currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
       recorded_at) \
     VALUES (gen_random_uuid(), $1::uuid, $8::uuid, 'cash', 'ZMW', 1000, 1000, 0, $2::uuid, \
       clock_timestamp())";
const PAID_1: &str = "UPDATE retail.restaurant_bills SET status = 'paid', \
       receipt_number = 'B01-T03-000001', completed_at = clock_timestamp(), version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $7::uuid";
const PAID_2: &str = "UPDATE retail.restaurant_bills SET status = 'paid', \
       receipt_number = 'B01-T03-000002', completed_at = clock_timestamp(), version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $8::uuid";

#[tokio::test]
async fn v5_an_equal_split_puts_the_remainder_on_the_last_part() {
    seed(1).await;
    let mut conn = producer(&org(1)).await;
    let wrong_way_round: &str = part!("$7::uuid", "2251", "equal", "1", "2");
    let short: &str = part!("$8::uuid", "2250", "equal", "2", "2");
    assert!(
        failed(run(&mut conn, 1, &[wrong_way_round, short, BILLED]).await),
        "every part but the last is the total divided by the parts, rounded down"
    );
    run(&mut conn, 1, &[EQUAL_1, EQUAL_2, BILLED])
        .await
        .unwrap();
}

#[tokio::test]
async fn v5_a_split_has_all_its_parts_and_they_add_up_to_the_order() {
    seed(2).await;
    let mut conn = producer(&org(2)).await;
    assert!(
        failed(run(&mut conn, 2, &[EQUAL_1, BILLED]).await),
        "a split of two has two parts"
    );
    let three: &str = part!("$8::uuid", "2251", "equal", "2", "3");
    assert!(
        failed(run(&mut conn, 2, &[EQUAL_1, three, BILLED]).await),
        "every part names the same count"
    );
    let over: &str = part!("$8::uuid", "2300", "equal", "2", "2");
    assert!(
        failed(run(&mut conn, 2, &[EQUAL_1, over, BILLED]).await),
        "the parts add up to the order"
    );
}

#[tokio::test]
async fn v5_equal_parts_have_no_lines_of_their_own() {
    seed(3).await;
    let mut conn = producer(&org(3)).await;
    let line: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
           line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
         VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 2250, 2250, 1, 2250)";
    assert!(failed(
        run(&mut conn, 3, &[EQUAL_1, line, EQUAL_2, BILLED]).await
    ));
}

#[tokio::test]
async fn v5_a_split_by_lines_places_each_live_line_whole_in_one_part() {
    seed(4).await;
    let mut conn = producer(&org(4)).await;
    // Line 1 as one soda at K30: the same total, but not the order's line.
    let reshaped: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
           line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
         VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Soda', 3000, 3000, 1, 3000)";
    assert!(
        failed(
            run(
                &mut conn,
                4,
                &[LINES_1, reshaped, LINES_2, LINE_2_ON_2, BILLED]
            )
            .await
        ),
        "a part's line is the order's line as it stands"
    );
    run(
        &mut conn,
        4,
        &[LINES_1, LINE_1_ON_1, LINES_2, LINE_2_ON_2, BILLED],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_an_order_never_holds_a_whole_bill_and_a_split_at_once() {
    seed(5).await;
    let mut conn = producer(&org(5)).await;
    let whole: &str = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
           till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
           produced_at, version) \
         VALUES ($9::uuid, $1::uuid, $6::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 4501, \
           $2::uuid, clock_timestamp(), 1)";
    let whole_lines: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
           line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, line_total_minor) \
         VALUES ($1::uuid, $9::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 2, 3000), \
                ($1::uuid, $9::uuid, 2, $4::uuid, 'Soda', 1501, 1501, 1, 1501)";
    assert!(failed(
        run(
            &mut conn,
            5,
            &[whole, whole_lines, EQUAL_1, EQUAL_2, BILLED]
        )
        .await
    ));
}

#[tokio::test]
async fn v5_a_splits_parts_are_voided_together_and_never_with_a_tender() {
    seed(6).await;
    let mut conn = producer(&org(6)).await;
    run(&mut conn, 6, &[EQUAL_1, EQUAL_2, BILLED])
        .await
        .unwrap();
    assert!(
        failed(run(&mut conn, 6, &[VOID_1]).await),
        "one part alone is never voided"
    );
    run(&mut conn, 6, &[PART_OF_2]).await.unwrap();
    assert!(
        failed(run(&mut conn, 6, &[VOID_1, VOID_2, REOPENED]).await),
        "no part is voided once any part holds a tender"
    );
}

#[tokio::test]
async fn v5_a_split_with_no_tender_is_voided_whole_and_the_order_reopens() {
    seed(7).await;
    let mut conn = producer(&org(7)).await;
    run(&mut conn, 7, &[EQUAL_1, EQUAL_2, BILLED])
        .await
        .unwrap();
    run(&mut conn, 7, &[VOID_1, VOID_2, REOPENED])
        .await
        .unwrap();
}

#[tokio::test]
async fn v5_a_split_order_closes_only_when_every_part_is_paid() {
    seed(8).await;
    let mut conn = producer(&org(8)).await;
    run(&mut conn, 8, &[EQUAL_1, EQUAL_2, BILLED])
        .await
        .unwrap();
    assert!(
        failed(run(&mut conn, 8, &[CASH_1, PAID_1, CLOSED]).await),
        "one paid part doesn't close the order"
    );
    run(&mut conn, 8, &[CASH_1, PAID_1]).await.unwrap();
    run(&mut conn, 8, &[CASH_2, PAID_2, CLOSED]).await.unwrap();
}

#[tokio::test]
async fn v5_a_split_takes_the_orders_units_out_of_stock_once_every_part_is_paid() {
    seed(9).await;
    run(
        &mut superuser().await,
        9,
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
    let mut conn = producer(&org(9)).await;
    run(&mut conn, 9, &[EQUAL_1, EQUAL_2, BILLED])
        .await
        .unwrap();
    const LEVEL: &str = "UPDATE retail.stock_levels SET on_hand = on_hand - 3, \
           last_seq = last_seq + 1 \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    const TAKE_1: &str = "INSERT INTO retail.stock_movements (id, organization_id, product_id, \
           seq, kind, quantity, on_hand_after, bill_id, recorded_by_user_id, recorded_at, \
           branch_ref) \
         SELECT gen_random_uuid(), $1::uuid, $4::uuid, last_seq, 'bill', -3, on_hand, $7::uuid, \
           $2::uuid, clock_timestamp(), branch_ref FROM retail.stock_levels \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    const TAKE_2: &str = "INSERT INTO retail.stock_movements (id, organization_id, product_id, \
           seq, kind, quantity, on_hand_after, bill_id, recorded_by_user_id, recorded_at, \
           branch_ref) \
         SELECT gen_random_uuid(), $1::uuid, $4::uuid, last_seq, 'bill', -3, on_hand, $8::uuid, \
           $2::uuid, clock_timestamp(), branch_ref FROM retail.stock_levels \
         WHERE product_id = $4::uuid AND branch_ref = (SELECT branch_ref FROM retail.till_sessions WHERE id = $3::uuid)";
    assert!(
        failed(run(&mut conn, 9, &[CASH_1, PAID_1, LEVEL, TAKE_1]).await),
        "stock waits for the last part"
    );
    run(&mut conn, 9, &[CASH_1, PAID_1]).await.unwrap();
    run(&mut conn, 9, &[CASH_2, PAID_2, CLOSED, LEVEL, TAKE_2])
        .await
        .unwrap();
}
