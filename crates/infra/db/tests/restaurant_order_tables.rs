//! Restaurant orders (04 §8.4; V5, decided 26 Dec 2026), against real
//! PostgreSQL with the real roles: `restaurant_orders` and the append-only
//! `restaurant_order_lines`. Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_orders_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_orders_test"))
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
const TABLE_A: u32 = 4;
const TABLE_B: u32 = 5;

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

/// Organization `o` with a till, an open till session, a product and two
/// tables, as superuser.
async fn seed(o: u32) -> String {
    let org = org(o);
    let mut conn = superuser().await;
    for statement in [
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
           next_receipt_seq, created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 1, $2::uuid, \
           clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version) \
         VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, 'open', \
           clock_timestamp(), 1)",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($4::uuid, $1::uuid, 'Soda', true, 1500, 'ZMW', $2::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
        "INSERT INTO retail.restaurant_tables (id, organization_id, branch_ref, name, status, \
           version, created_by_user_id, created_at) \
         VALUES ($5::uuid, $1::uuid, \
               (SELECT branch_ref FROM retail.tills WHERE id = $2::uuid), 'T1', 'active', 1, $2::uuid, \
           clock_timestamp())",
        "INSERT INTO retail.restaurant_tables (id, organization_id, branch_ref, name, status, \
           version, created_by_user_id, created_at) \
         VALUES ($6::uuid, $1::uuid, \
               (SELECT branch_ref FROM retail.tills WHERE id = $2::uuid), 'T2', 'active', 1, $2::uuid, \
           clock_timestamp())",
    ] {
        sqlx::query(statement)
            .bind(&org)
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, PRODUCT))
            .bind(id(o, TABLE_A))
            .bind(id(o, TABLE_B))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    org
}

async fn insert_order(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    order: &str,
    table: Option<&str>,
    call_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, table_id, \
           call_number, created_by_user_id, device_ref, cashier_session_ref, status, created_at, \
           version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, $6::uuid, $6::uuid, $6::uuid, \
           'open', clock_timestamp(), 1)",
    )
    .bind(order)
    .bind(org)
    .bind(id(o, SESSION))
    .bind(table)
    .bind(call_number)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

async fn insert_line_event(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    order: &str,
    // (seq, line_no, action, quantity)
    record: (i32, i16, &str, Option<i32>),
) -> Result<(), sqlx::Error> {
    let (seq, line_no, action, quantity) = record;
    sqlx::query(
        "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
           action, product_ref, product_name, unit_price_minor, quantity, recorded_by_user_id, \
           recorded_at) \
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::uuid, 'Soda', 1500, $7, $8::uuid, \
           clock_timestamp())",
    )
    .bind(org)
    .bind(order)
    .bind(seq)
    .bind(line_no)
    .bind(action)
    .bind(id(o, PRODUCT))
    .bind(quantity)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

async fn cancel(conn: &mut PgConnection, order: &str, o: u32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.restaurant_orders SET status = 'cancelled', cancel_reason = 'left', \
           cancelled_by_user_id = $2::uuid, cancelled_at = clock_timestamp(), version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(order)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn v5_a_table_has_one_open_order_at_a_time_and_a_cancelled_one_frees_it() {
    let org = seed(10).await;
    let mut conn = producer(&org).await;
    let table_a = id(10, TABLE_A);
    insert_order(&mut conn, &org, 10, &id(10, 100), Some(&table_a), 1)
        .await
        .unwrap();
    let second = insert_order(&mut conn, &org, 10, &id(10, 101), Some(&table_a), 2).await;
    assert_eq!(code(second).as_deref(), Some("23505"));
    insert_order(&mut conn, &org, 10, &id(10, 102), Some(&id(10, TABLE_B)), 2)
        .await
        .expect("another table may have its own order");
    cancel(&mut conn, &id(10, 100), 10).await.unwrap();
    insert_order(&mut conn, &org, 10, &id(10, 103), Some(&table_a), 3)
        .await
        .expect("a cancelled order frees its table");
}

#[tokio::test]
async fn v5_takeaway_orders_have_no_table_and_no_limit() {
    let org = seed(11).await;
    let mut conn = producer(&org).await;
    for n in 0..3 {
        insert_order(&mut conn, &org, 11, &id(11, 100 + n), None, 1 + n as i32)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn v5_a_call_number_is_unique_within_its_till_session() {
    let org = seed(12).await;
    let mut conn = producer(&org).await;
    insert_order(&mut conn, &org, 12, &id(12, 100), None, 1)
        .await
        .unwrap();
    let same = insert_order(&mut conn, &org, 12, &id(12, 101), None, 1).await;
    assert_eq!(code(same).as_deref(), Some("23505"));
    let zero = insert_order(&mut conn, &org, 12, &id(12, 102), None, 0).await;
    assert_eq!(code(zero).as_deref(), Some("23514"));
}

#[tokio::test]
async fn v5_an_order_id_is_a_uuid_v7_and_a_table_must_exist() {
    let org = seed(13).await;
    let mut conn = producer(&org).await;
    let v4 = "0193b3a0-000d-4000-8000-000000000100";
    let bad = insert_order(&mut conn, &org, 13, v4, None, 1).await;
    assert_eq!(code(bad).as_deref(), Some("23514"));
    let nowhere = insert_order(&mut conn, &org, 13, &id(13, 101), Some(&id(13, 999)), 1).await;
    assert_eq!(code(nowhere).as_deref(), Some("23503"));
}

#[tokio::test]
async fn v5_a_cancelled_order_never_changes_and_the_producer_never_deletes_one() {
    let org = seed(14).await;
    let mut conn = producer(&org).await;
    let order = id(14, 100);
    insert_order(&mut conn, &org, 14, &order, None, 1)
        .await
        .unwrap();
    cancel(&mut conn, &order, 14).await.unwrap();
    for change in [
        "UPDATE retail.restaurant_orders SET cancel_reason = 'other' WHERE id = $1::uuid",
        "UPDATE retail.restaurant_orders SET status = 'open', cancel_reason = NULL, \
           cancelled_by_user_id = NULL, cancelled_at = NULL WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(change).bind(&order).execute(&mut conn).await;
        assert!(
            result.is_err(),
            "a cancelled order must not change: {change}"
        );
    }
    let delete = sqlx::query("DELETE FROM retail.restaurant_orders WHERE id = $1::uuid")
        .bind(&order)
        .execute(&mut conn)
        .await;
    assert_eq!(code(delete).as_deref(), Some("42501"));
}

#[tokio::test]
async fn v5_a_cancel_needs_a_reason_who_and_when() {
    let org = seed(15).await;
    let mut conn = producer(&org).await;
    let order = id(15, 100);
    insert_order(&mut conn, &org, 15, &order, None, 1)
        .await
        .unwrap();
    let bare =
        sqlx::query("UPDATE retail.restaurant_orders SET status = 'cancelled' WHERE id = $1::uuid")
            .bind(&order)
            .execute(&mut conn)
            .await;
    assert_eq!(code(bare).as_deref(), Some("23514"));
    let blank = sqlx::query(
        "UPDATE retail.restaurant_orders SET status = 'cancelled', cancel_reason = '  ', \
           cancelled_by_user_id = $2::uuid, cancelled_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(&order)
    .bind(id(15, TILL))
    .execute(&mut conn)
    .await;
    assert_eq!(code(blank).as_deref(), Some("23514"));
}

#[tokio::test]
async fn v5_order_lines_are_only_ever_added_as_records() {
    let org = seed(16).await;
    let mut conn = producer(&org).await;
    let order = id(16, 100);
    insert_order(&mut conn, &org, 16, &order, None, 1)
        .await
        .unwrap();
    insert_line_event(&mut conn, &org, 16, &order, (1, 1, "add", Some(2)))
        .await
        .unwrap();
    insert_line_event(&mut conn, &org, 16, &order, (2, 1, "set_quantity", Some(3)))
        .await
        .unwrap();
    insert_line_event(&mut conn, &org, 16, &order, (3, 1, "remove", None))
        .await
        .unwrap();
    let update = sqlx::query("UPDATE retail.restaurant_order_lines SET quantity = 9")
        .execute(&mut conn)
        .await;
    assert_eq!(code(update).as_deref(), Some("42501"));
    let delete = sqlx::query("DELETE FROM retail.restaurant_order_lines")
        .execute(&mut conn)
        .await;
    assert_eq!(code(delete).as_deref(), Some("42501"));
    let again = insert_line_event(&mut conn, &org, 16, &order, (3, 2, "add", Some(1))).await;
    assert_eq!(code(again).as_deref(), Some("23505"), "a seq is used once");
}

#[tokio::test]
async fn v5_a_line_record_has_a_quantity_unless_it_removes_the_line() {
    let org = seed(17).await;
    let mut conn = producer(&org).await;
    let order = id(17, 100);
    insert_order(&mut conn, &org, 17, &order, None, 1)
        .await
        .unwrap();
    for (seq, action, quantity) in [
        (1, "add", None),
        (2, "add", Some(0)),
        (3, "add", Some(10_000)),
        (4, "set_quantity", None),
        (5, "remove", Some(1)),
        (6, "delete", Some(1)),
    ] {
        let result = insert_line_event(
            &mut conn,
            &org,
            17,
            &order,
            (seq, seq as i16, action, quantity),
        )
        .await;
        assert_eq!(
            code(result).as_deref(),
            Some("23514"),
            "{action} {quantity:?}"
        );
    }
}

#[tokio::test]
async fn v5_no_line_is_added_to_a_cancelled_order() {
    let org = seed(18).await;
    let mut conn = producer(&org).await;
    let order = id(18, 100);
    insert_order(&mut conn, &org, 18, &order, None, 1)
        .await
        .unwrap();
    cancel(&mut conn, &order, 18).await.unwrap();
    let late = insert_line_event(&mut conn, &org, 18, &order, (1, 1, "add", Some(1))).await;
    assert!(late.is_err(), "a cancelled order takes no line");
}

#[tokio::test]
async fn r8_orders_and_lines_are_reached_only_in_their_own_organization() {
    let ours = seed(19).await;
    let theirs = seed(20).await;
    let order = id(19, 100);
    let mut conn = producer(&ours).await;
    insert_order(&mut conn, &ours, 19, &order, None, 1)
        .await
        .unwrap();
    insert_line_event(&mut conn, &ours, 19, &order, (1, 1, "add", Some(1)))
        .await
        .unwrap();
    let mut other = producer(&theirs).await;
    for query in [
        "SELECT count(*) FROM retail.restaurant_orders",
        "SELECT count(*) FROM retail.restaurant_order_lines",
    ] {
        let seen: i64 = sqlx::query_scalar(query)
            .fetch_one(&mut other)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{query}");
    }
    let planted = insert_line_event(&mut other, &theirs, 20, &order, (2, 2, "add", Some(1))).await;
    assert!(
        planted.is_err(),
        "a line can't be added to another organization's order"
    );
}
