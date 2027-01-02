//! Refunds of a paid Restaurant bill (04 §8.4; V5; POS-14, POS-15), against
//! real PostgreSQL with the real roles: `restaurant_bill_refunds` and
//! `restaurant_bill_refund_lines`. A refund names dishes of a paid bill at
//! the prices billed, never more of one than was billed, and stays within
//! the cash the bill kept; the parts of an equal split are refunded together;
//! a refund is decided once, then paid out once. These tests write to the
//! tables directly, as the API's own role, so they prove the database refuses
//! even if the code is wrong.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_bill_refunds_test`. Each test uses its own
//! organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_bill_refunds_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3b7-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const ORDER: u32 = 10;
const BILL: u32 = 21;
const PART_2: u32 = 22;
const SPLIT: u32 = 30;
const REFUND: u32 = 41;
const AGAIN: u32 = 42;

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

/// Runs `statements` in one transaction, so the checks made at commit run
/// too. Binds: $1 organization, $2 till, $3 session, $4 product, $5 order,
/// $6 the bill (or part 1), $7 part 2, $8 the split, $9 a refund, $10
/// another refund.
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
            .bind(id(o, ORDER))
            .bind(id(o, BILL))
            .bind(id(o, PART_2))
            .bind(id(o, SPLIT))
            .bind(id(o, REFUND))
            .bind(id(o, AGAIN))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Refused by a check, not by a mistake in the statement.
fn refused(result: Result<(), sqlx::Error>, why: &str) {
    let error = result.expect_err(why);
    let code = error.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("23514"), "{why}: {error}");
}

/// Organization `o` with a till, an open session, a product and an order
/// with two live lines: line 1, two sodas at K15, and line 2, one at K15.01,
/// so K45.01.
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
             VALUES ($5::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $5::uuid, 1, 1, 'add', $4::uuid, 'Soda', 1500, 2, $2::uuid, \
               clock_timestamp()), \
                    ($1::uuid, $5::uuid, 2, 2, 'add', $4::uuid, 'Soda', 1501, 1, $2::uuid, \
               clock_timestamp())",
        ],
    )
    .await
    .unwrap();
}

const WHOLE: &str = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
       till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
       produced_at, version) \
     VALUES ($6::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 4501, \
       $2::uuid, clock_timestamp(), 1)";
const WHOLE_LINES: &str = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, \
       line_no, product_ref, product_name, base_price_minor, unit_price_minor, quantity, \
       line_total_minor) \
     VALUES ($1::uuid, $6::uuid, 1, $4::uuid, 'Soda', 1500, 1500, 2, 3000), \
            ($1::uuid, $6::uuid, 2, $4::uuid, 'Soda', 1501, 1501, 1, 1501)";
const EQUAL_PARTS: &str = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
       till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
       produced_at, version, split_id, split_kind, part_no, part_count) \
     VALUES ($6::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 2250, $2::uuid, \
       clock_timestamp(), 1, $8::uuid, 'equal', 1, 2), \
            ($7::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 2251, $2::uuid, \
       clock_timestamp(), 1, $8::uuid, 'equal', 2, 2)";
const BILLED: &str = "UPDATE retail.restaurant_orders SET status = 'billed', \
       version = version + 1 WHERE organization_id = $1::uuid AND id = $5::uuid";
const CLOSED: &str = "UPDATE retail.restaurant_orders SET status = 'closed', \
       version = version + 1 WHERE organization_id = $1::uuid AND id = $5::uuid";

macro_rules! cash {
    ($bill:literal, $amount:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
               currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
               recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, ",
            $bill,
            "::uuid, 'cash', 'ZMW', ",
            $amount,
            ", ",
            $amount,
            ", 0, $2::uuid, clock_timestamp())"
        )
    };
}
macro_rules! card {
    ($bill:literal, $amount:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
               currency, amount_minor, cash_received_minor, change_minor, method, \
               recorded_by_user_id, recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, ",
            $bill,
            "::uuid, 'recorded_external', 'ZMW', ",
            $amount,
            ", 0, 0, 'card', $2::uuid, clock_timestamp())"
        )
    };
}
macro_rules! paid {
    ($bill:literal, $number:literal) => {
        concat!(
            "UPDATE retail.restaurant_bills SET status = 'paid', receipt_number = 'B01-T03-",
            $number,
            "', completed_at = clock_timestamp(), version = version + 1 \
             WHERE organization_id = $1::uuid AND id = ",
            $bill,
            "::uuid"
        )
    };
}
macro_rules! refund {
    ($id:literal, $bill:literal, $value:literal, $amount:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_bill_refunds (id, organization_id, bill_id, currency, \
               value_minor, amount_minor, reason, requested_by_user_id, device_ref, \
               cashier_session_ref, state, requested_at, version) \
             VALUES (",
            $id,
            "::uuid, $1::uuid, ",
            $bill,
            "::uuid, 'ZMW', ",
            $value,
            ", ",
            $amount,
            ", 'cold', $2::uuid, $2::uuid, $2::uuid, 'requested', clock_timestamp(), 1)"
        )
    };
}
macro_rules! dish {
    ($refund:literal, $line:literal, $price:literal, $quantity:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_bill_refund_lines (organization_id, refund_id, \
               line_no, product_ref, product_name, unit_price_minor, quantity, amount_minor) \
             VALUES ($1::uuid, ",
            $refund,
            "::uuid, ",
            $line,
            ", $4::uuid, 'Soda', ",
            $price,
            ", ",
            $quantity,
            ", ",
            $price,
            " * ",
            $quantity,
            ")"
        )
    };
}
macro_rules! decide {
    ($state:literal) => {
        concat!(
            "UPDATE retail.restaurant_bill_refunds SET state = '",
            $state,
            "', approval_ref = gen_random_uuid(), decided_by_user_id = $2::uuid, \
             decided_at = clock_timestamp(), version = version + 1 \
             WHERE organization_id = $1::uuid AND id = $9::uuid"
        )
    };
}
const EXECUTE: &str = "UPDATE retail.restaurant_bill_refunds SET state = 'executed', \
       executed_by_user_id = $2::uuid, executed_at = clock_timestamp(), \
       till_session_id = $3::uuid, version = version + 1 \
     WHERE organization_id = $1::uuid AND id = $9::uuid";

const PAID_IN_CASH: [&str; 6] = [
    WHOLE,
    WHOLE_LINES,
    BILLED,
    cash!("$6", "4501"),
    paid!("$6", "000001"),
    CLOSED,
];

/// Organization `o`'s order on one bill, paid in cash.
async fn paid_bill(o: u32) -> PgConnection {
    seed(o).await;
    let mut conn = producer(&org(o)).await;
    run(&mut conn, o, &PAID_IN_CASH).await.unwrap();
    conn
}

#[tokio::test]
async fn v5_a_refund_names_dishes_of_a_paid_bill_at_the_prices_billed() {
    seed(1).await;
    let mut conn = producer(&org(1)).await;
    let one_soda = [
        refund!("$9", "$6", "1500", "1500"),
        dish!("$9", "1", "1500", "1"),
    ];
    run(&mut conn, 1, &[WHOLE, WHOLE_LINES, BILLED])
        .await
        .unwrap();
    refused(
        run(&mut conn, 1, &one_soda).await,
        "an unpaid bill has nothing to refund",
    );
    run(&mut conn, 1, &PAID_IN_CASH[3..]).await.unwrap();
    for (statements, why) in [
        (vec![one_soda[0]], "a refund names its dishes"),
        (
            vec![one_soda[0], dish!("$9", "2", "1500", "1")],
            "a dish has the price it was billed at",
        ),
        (
            vec![one_soda[0], dish!("$9", "3", "1500", "1")],
            "the bill has no such line",
        ),
        (
            vec![
                refund!("$9", "$6", "1600", "1600"),
                dish!("$9", "1", "1500", "1"),
            ],
            "its dishes add up to its value",
        ),
        (
            vec![
                refund!("$9", "$6", "1500", "1501"),
                dish!("$9", "1", "1500", "1"),
            ],
            "never more cash than the dishes cost",
        ),
    ] {
        refused(run(&mut conn, 1, &statements).await, why);
    }
    run(&mut conn, 1, &one_soda).await.unwrap();
    refused(
        run(&mut conn, 1, &[dish!("$9", "2", "1501", "1")]).await,
        "no dish is added to a refund afterwards",
    );
}

#[tokio::test]
async fn v5_no_dish_is_refunded_more_often_than_it_was_billed() {
    let mut conn = paid_bill(2).await;
    run(
        &mut conn,
        2,
        &[
            refund!("$9", "$6", "3000", "3000"),
            dish!("$9", "1", "1500", "2"),
        ],
    )
    .await
    .unwrap();
    let again = [
        refund!("$10", "$6", "1500", "1500"),
        dish!("$10", "1", "1500", "1"),
    ];
    refused(
        run(&mut conn, 2, &again).await,
        "both sodas are already in a refund",
    );
    run(&mut conn, 2, &[decide!("rejected")]).await.unwrap();
    run(&mut conn, 2, &again)
        .await
        .expect("a rejected refund frees its dishes");
}

#[tokio::test]
async fn v5_refunds_stay_within_the_cash_the_bill_kept() {
    seed(3).await;
    let mut conn = producer(&org(3)).await;
    run(
        &mut conn,
        3,
        &[
            WHOLE,
            WHOLE_LINES,
            BILLED,
            card!("$6", "3501"),
            cash!("$6", "1000"),
            paid!("$6", "000001"),
            CLOSED,
        ],
    )
    .await
    .unwrap();
    refused(
        run(
            &mut conn,
            3,
            &[
                refund!("$9", "$6", "1500", "1001"),
                dish!("$9", "1", "1500", "1"),
            ],
        )
        .await,
        "K10 was paid in cash",
    );
    run(
        &mut conn,
        3,
        &[
            refund!("$9", "$6", "1500", "1000"),
            dish!("$9", "1", "1500", "1"),
        ],
    )
    .await
    .unwrap();
    refused(
        run(
            &mut conn,
            3,
            &[
                refund!("$10", "$6", "1501", "1"),
                dish!("$10", "2", "1501", "1"),
            ],
        )
        .await,
        "the bill's cash is spent",
    );
}

#[tokio::test]
async fn v5_an_equal_splits_parts_are_refunded_together() {
    seed(4).await;
    let mut conn = producer(&org(4)).await;
    run(
        &mut conn,
        4,
        &[
            EQUAL_PARTS,
            BILLED,
            cash!("$6", "2250"),
            paid!("$6", "000001"),
        ],
    )
    .await
    .unwrap();
    let both_sodas = [
        refund!("$9", "$6", "3000", "3000"),
        dish!("$9", "1", "1500", "2"),
    ];
    refused(
        run(&mut conn, 4, &both_sodas).await,
        "one part is still to be paid",
    );
    run(
        &mut conn,
        4,
        &[cash!("$7", "2251"), paid!("$7", "000002"), CLOSED],
    )
    .await
    .unwrap();
    // K30 is more than part 1 kept, but not more than the order's guests paid.
    run(&mut conn, 4, &both_sodas).await.unwrap();
    refused(
        run(
            &mut conn,
            4,
            &[
                refund!("$10", "$7", "1500", "1500"),
                dish!("$10", "1", "1500", "1"),
            ],
        )
        .await,
        "the same dish again, on the other part",
    );
}

#[tokio::test]
async fn pos15_a_refund_is_decided_once_then_paid_out_once_and_never_changes() {
    let mut conn = paid_bill(5).await;
    run(
        &mut conn,
        5,
        &[
            refund!("$9", "$6", "1500", "1500"),
            dish!("$9", "1", "1500", "1"),
        ],
    )
    .await
    .unwrap();
    refused(run(&mut conn, 5, &[EXECUTE]).await, "approved first");
    run(&mut conn, 5, &[decide!("authorized")]).await.unwrap();
    refused(
        run(&mut conn, 5, &[decide!("rejected")]).await,
        "one decision",
    );
    run(&mut conn, 5, &[EXECUTE]).await.unwrap();
    refused(run(&mut conn, 5, &[EXECUTE]).await, "paid out once");

    for forbidden in [
        "UPDATE retail.restaurant_bill_refunds SET amount_minor = 1 \
         WHERE organization_id = $1::uuid",
        "UPDATE retail.restaurant_bill_refund_lines SET quantity = 2 \
         WHERE organization_id = $1::uuid",
        "DELETE FROM retail.restaurant_bill_refunds WHERE organization_id = $1::uuid",
        "DELETE FROM retail.restaurant_bill_refund_lines WHERE organization_id = $1::uuid",
    ] {
        let error = sqlx::query(forbidden)
            .bind(org(5))
            .execute(&mut conn)
            .await
            .unwrap_err();
        let code = error.as_database_error().and_then(|e| e.code());
        assert_eq!(code.as_deref(), Some("42501"), "{forbidden}");
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_bill_refund() {
    let mut conn = paid_bill(6).await;
    run(
        &mut conn,
        6,
        &[
            refund!("$9", "$6", "1500", "1500"),
            dish!("$9", "1", "1500", "1"),
        ],
    )
    .await
    .unwrap();
    let mut other = producer(&org(7)).await;
    for count in [
        "SELECT count(*) FROM retail.restaurant_bill_refunds",
        "SELECT count(*) FROM retail.restaurant_bill_refund_lines",
    ] {
        let seen: i64 = sqlx::query_scalar(count)
            .fetch_one(&mut other)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{count}");
    }
}
