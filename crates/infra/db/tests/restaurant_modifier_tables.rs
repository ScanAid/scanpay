//! Restaurant modifiers (04 §8.4; V5, decided 26 Dec 2026; the modifier rules
//! chosen by Mwapsam the same day), against real PostgreSQL with the real
//! roles. An organization keeps a list of modifiers (a name and a price
//! change of zero or more), retired for good; a line record carries the
//! modifiers chosen for it, each as it was then; a bill line freezes them,
//! and its unit price is its product's price plus their changes. Their
//! commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_modifiers_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_modifiers_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a2-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const CHEESE: u32 = 4;
const ORDER: u32 = 10;
const BILL: u32 = 20;
const ONION: u32 = 5;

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
/// too. Binds: $1 organization, $2 till, $3 session, $4 product, $5 the
/// cheese modifier, $6 order, $7 bill, $8 the onion modifier.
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
            .bind(id(o, CHEESE))
            .bind(id(o, ORDER))
            .bind(id(o, BILL))
            .bind(id(o, ONION))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Organization `o` with a till, an open session, a K50 burger, the
/// modifiers "Extra cheese" (+K5) and "No onion" (K0), and an open order
/// whose line 1 (record 1) is one burger.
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
             VALUES ($4::uuid, $1::uuid, 'Burger', true, 5000, 'ZMW', $2::uuid, \
               clock_timestamp(), clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_modifiers (id, organization_id, name, \
               price_change_minor, currency, status, created_by_user_id, created_at, version) \
             VALUES ($5::uuid, $1::uuid, 'Extra cheese', 500, 'ZMW', 'active', $2::uuid, \
               clock_timestamp(), 1), \
                    ($8::uuid, $1::uuid, 'No onion', 0, 'ZMW', 'active', $2::uuid, \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($6::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $6::uuid, 1, 1, 'add', $4::uuid, 'Burger', 5000, 2, $2::uuid, \
               clock_timestamp())",
        ],
    )
    .await
    .unwrap();
}

/// A modifier on record `$seq` at `$position`, as the list has it.
macro_rules! on_record {
    ($seq:literal, $position:literal, $modifier:literal, $name:literal, $change:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_order_line_modifiers (organization_id, order_id, seq, \
               position, modifier_ref, modifier_name, price_change_minor) \
             VALUES ($1::uuid, $6::uuid, ",
            $seq,
            ", ",
            $position,
            ", ",
            $modifier,
            ", '",
            $name,
            "', ",
            $change,
            ")"
        )
    };
}

const CHEESE_ON_1: &str = on_record!("1", "1", "$5::uuid", "Extra cheese", "500");
const ONION_ON_1: &str = on_record!("1", "2", "$8::uuid", "No onion", "0");

const MODIFIER: &str = "INSERT INTO retail.restaurant_modifiers (id, organization_id, name, \
       price_change_minor, currency, status, created_by_user_id, created_at, version) \
     VALUES (gen_random_uuid(), $1::uuid, $9, $10, 'ZMW', 'active', $2::uuid, \
       clock_timestamp(), 1)";

async fn new_modifier(o: u32, name: &str, change: i64) -> Result<(), sqlx::Error> {
    let mut conn = producer(&org(o)).await;
    sqlx::query(MODIFIER)
        .bind(org(o))
        .bind(id(o, TILL))
        .bind(id(o, SESSION))
        .bind(id(o, PRODUCT))
        .bind(id(o, CHEESE))
        .bind(id(o, ORDER))
        .bind(id(o, BILL))
        .bind(id(o, ONION))
        .bind(name)
        .bind(change)
        .execute(&mut conn)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn v5_a_modifier_has_a_name_and_a_price_change_of_zero_or_more() {
    seed(1).await;
    assert!(new_modifier(1, "Extra bacon", 1_000).await.is_ok());
    assert!(new_modifier(1, "Free sauce", 0).await.is_ok());
    assert!(
        new_modifier(1, "Discount", -100).await.is_err(),
        "never below zero"
    );
    assert!(
        new_modifier(1, "Gold leaf", 10_000_001).await.is_err(),
        "at most K100,000"
    );
    assert!(new_modifier(1, "", 0).await.is_err());
    assert!(
        new_modifier(1, &"x".repeat(61), 0).await.is_err(),
        "1 to 60 characters"
    );
}

#[tokio::test]
async fn v5_an_active_name_is_used_once_ignoring_case_and_a_retired_one_frees_it() {
    seed(2).await;
    assert!(new_modifier(2, "extra CHEESE", 700).await.is_err());
    let mut conn = producer(&org(2)).await;
    run(
        &mut conn,
        2,
        &[
            "UPDATE retail.restaurant_modifiers SET status = 'retired', \
             retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
           WHERE id = $5::uuid",
        ],
    )
    .await
    .unwrap();
    assert!(new_modifier(2, "Extra cheese", 700).await.is_ok());
}

#[tokio::test]
async fn v5_a_retired_modifier_is_final_and_a_modifier_never_changes_its_name_or_price() {
    seed(3).await;
    let mut conn = producer(&org(3)).await;
    for statement in [
        "UPDATE retail.restaurant_modifiers SET name = 'Cheese' WHERE id = $5::uuid",
        "UPDATE retail.restaurant_modifiers SET price_change_minor = 1 WHERE id = $5::uuid",
        "DELETE FROM retail.restaurant_modifiers WHERE id = $5::uuid",
        // A retirement says who and when, and moves the version by one.
        "UPDATE retail.restaurant_modifiers SET status = 'retired', version = version + 1 \
         WHERE id = $5::uuid",
        "UPDATE retail.restaurant_modifiers SET status = 'retired', \
           retired_by_user_id = $2::uuid, retired_at = clock_timestamp() WHERE id = $5::uuid",
    ] {
        assert!(
            run(&mut conn, 3, &[statement]).await.is_err(),
            "{statement}"
        );
    }
    let retire = "UPDATE retail.restaurant_modifiers SET status = 'retired', \
       retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
     WHERE id = $5::uuid";
    run(&mut conn, 3, &[retire]).await.unwrap();
    assert!(
        run(
            &mut conn,
            3,
            &["UPDATE retail.restaurant_modifiers SET status = 'active', \
                 retired_by_user_id = NULL, retired_at = NULL, version = version + 1 \
               WHERE id = $5::uuid"],
        )
        .await
        .is_err(),
        "retired is final"
    );
}

#[tokio::test]
async fn r8_modifiers_and_their_records_are_reached_only_in_their_own_organization() {
    seed(4).await;
    seed(5).await;
    run(&mut producer(&org(4)).await, 4, &[CHEESE_ON_1])
        .await
        .unwrap();
    let mut conn = producer(&org(5)).await;
    for table in [
        "retail.restaurant_modifiers",
        "retail.restaurant_order_line_modifiers",
        "retail.restaurant_bill_line_modifiers",
    ] {
        let sql: &'static str = match table {
            "retail.restaurant_modifiers" => {
                "SELECT count(*) FROM retail.restaurant_modifiers WHERE organization_id <> $1::uuid"
            }
            "retail.restaurant_order_line_modifiers" => {
                "SELECT count(*) FROM retail.restaurant_order_line_modifiers \
                 WHERE organization_id <> $1::uuid"
            }
            _ => {
                "SELECT count(*) FROM retail.restaurant_bill_line_modifiers \
                 WHERE organization_id <> $1::uuid"
            }
        };
        let seen: i64 = sqlx::query_scalar(sql)
            .bind(org(5))
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{table}");
    }
    // Organization 5 can't put organization 4's modifier on its own line.
    let foreign = on_record!("1", "1", "$9::uuid", "Extra cheese", "500");
    let mut tx = conn.begin().await.unwrap();
    let result = sqlx::query(foreign)
        .bind(org(5))
        .bind(id(5, TILL))
        .bind(id(5, SESSION))
        .bind(id(5, PRODUCT))
        .bind(id(5, CHEESE))
        .bind(id(5, ORDER))
        .bind(id(5, BILL))
        .bind(id(5, ONION))
        .bind(id(4, CHEESE))
        .execute(&mut *tx)
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn v5_a_line_record_carries_its_modifiers_as_the_list_has_them() {
    seed(6).await;
    let mut conn = producer(&org(6)).await;
    for statement in [
        // Not as the list has it.
        on_record!("1", "1", "$5::uuid", "Extra cheese", "400"),
        on_record!("1", "1", "$5::uuid", "Cheese", "500"),
        // Positions 1 to 10.
        on_record!("1", "11", "$5::uuid", "Extra cheese", "500"),
        // No record 2.
        on_record!("2", "1", "$5::uuid", "Extra cheese", "500"),
    ] {
        assert!(
            run(&mut conn, 6, &[statement]).await.is_err(),
            "{statement}"
        );
    }
    // The same modifier twice on one record.
    assert!(
        run(
            &mut conn,
            6,
            &[
                CHEESE_ON_1,
                on_record!("1", "2", "$5::uuid", "Extra cheese", "500")
            ]
        )
        .await
        .is_err()
    );
    run(&mut conn, 6, &[CHEESE_ON_1, ONION_ON_1]).await.unwrap();
    for statement in [
        "UPDATE retail.restaurant_order_line_modifiers SET price_change_minor = 0",
        "DELETE FROM retail.restaurant_order_line_modifiers",
    ] {
        assert!(
            run(&mut conn, 6, &[statement]).await.is_err(),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn v5_only_the_orders_latest_live_record_takes_modifiers_and_never_a_retired_one() {
    seed(7).await;
    let mut conn = producer(&org(7)).await;
    run(
        &mut conn,
        7,
        &[
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
             action, product_ref, product_name, unit_price_minor, quantity, \
             recorded_by_user_id, recorded_at) \
           VALUES ($1::uuid, $6::uuid, 2, 1, 'set_quantity', $4::uuid, 'Burger', 5000, 3, \
             $2::uuid, clock_timestamp())",
        ],
    )
    .await
    .unwrap();
    assert!(
        run(&mut conn, 7, &[CHEESE_ON_1]).await.is_err(),
        "record 1 is no longer the latest"
    );
    run(
        &mut conn,
        7,
        &[on_record!("2", "1", "$5::uuid", "Extra cheese", "500")],
    )
    .await
    .unwrap();

    run(
        &mut superuser().await,
        7,
        &[
            "UPDATE retail.restaurant_modifiers SET status = 'retired', \
             retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
           WHERE id = $8::uuid",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
             action, product_ref, product_name, unit_price_minor, quantity, \
             recorded_by_user_id, recorded_at) \
           VALUES ($1::uuid, $6::uuid, 3, 1, 'remove', $4::uuid, 'Burger', 5000, NULL, \
             $2::uuid, clock_timestamp())",
        ],
    )
    .await
    .unwrap();
    assert!(
        run(
            &mut conn,
            7,
            &[on_record!("3", "1", "$5::uuid", "Extra cheese", "500")]
        )
        .await
        .is_err(),
        "a removal carries no modifier"
    );
    run(
        &mut superuser().await,
        7,
        &[
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
             action, product_ref, product_name, unit_price_minor, quantity, \
             recorded_by_user_id, recorded_at) \
           VALUES ($1::uuid, $6::uuid, 4, 2, 'add', $4::uuid, 'Burger', 5000, 1, \
             $2::uuid, clock_timestamp())",
        ],
    )
    .await
    .unwrap();
    assert!(
        run(
            &mut conn,
            7,
            &[on_record!("4", "1", "$8::uuid", "No onion", "0")]
        )
        .await
        .is_err(),
        "a retired modifier goes on no new record"
    );
}

#[tokio::test]
async fn v5_a_unit_price_with_its_modifiers_stays_within_k1_000_000() {
    seed(8).await;
    let mut conn = superuser().await;
    // A dear line: K999,996.
    run(
        &mut conn,
        8,
        &[
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
             action, product_ref, product_name, unit_price_minor, quantity, \
             recorded_by_user_id, recorded_at) \
           VALUES ($1::uuid, $6::uuid, 2, 2, 'add', $4::uuid, 'Burger', 99999600, 1, \
             $2::uuid, clock_timestamp())",
        ],
    )
    .await
    .unwrap();
    let mut producer = producer(&org(8)).await;
    assert!(
        run(
            &mut producer,
            8,
            &[on_record!("2", "1", "$5::uuid", "Extra cheese", "500")]
        )
        .await
        .is_err()
    );
    run(
        &mut producer,
        8,
        &[on_record!("2", "1", "$8::uuid", "No onion", "0")],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_an_orders_live_lines_price_each_unit_with_its_modifiers() {
    seed(9).await;
    run(&mut producer(&org(9)).await, 9, &[CHEESE_ON_1, ONION_ON_1])
        .await
        .unwrap();
    let row: (i16, i64, i64, i32, i32) = sqlx::query_as(
        "SELECT line_no, unit_price_minor, base_price_minor, quantity, seq \
         FROM retail.restaurant_order_live_lines($1::uuid, $2::uuid)",
    )
    .bind(org(9))
    .bind(id(9, ORDER))
    .fetch_one(&mut producer(&org(9)).await)
    .await
    .unwrap();
    assert_eq!(row, (1, 5_500, 5_000, 2, 1));
}

/// A whole bill for the seeded order, with line 1 at `unit` and base K50.
macro_rules! bill_with_line {
    ($unit:literal, $total:literal) => {
        [
            concat!(
                "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
                   till_session_id, till_id, status, currency, total_minor, \
                   produced_by_user_id, produced_at, version) \
                 VALUES ($7::uuid, $1::uuid, $6::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', ",
                $total,
                ", $2::uuid, clock_timestamp(), 1)"
            ),
            concat!(
                "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
                   product_ref, product_name, base_price_minor, unit_price_minor, quantity, \
                   line_total_minor) \
                 VALUES ($1::uuid, $7::uuid, 1, $4::uuid, 'Burger', 5000, ",
                $unit,
                ", 2, ",
                $total,
                ")"
            ),
            "UPDATE retail.restaurant_orders SET status = 'billed', version = version + 1 \
             WHERE id = $6::uuid",
        ]
    };
}

const CHEESE_ON_BILL: &str = "INSERT INTO retail.restaurant_bill_line_modifiers \
       (organization_id, bill_id, line_no, position, modifier_ref, modifier_name, \
        price_change_minor) \
     VALUES ($1::uuid, $7::uuid, 1, 1, $5::uuid, 'Extra cheese', 500)";

#[tokio::test]
async fn v5_a_bill_lines_unit_price_is_its_base_price_plus_its_frozen_modifiers() {
    seed(10).await;
    let mut conn = producer(&org(10)).await;
    let [bill, line, billed] = bill_with_line!("5500", "11000");
    assert!(
        run(&mut conn, 10, &[bill, line, billed]).await.is_err(),
        "K5 more than the base with no modifier to say why"
    );
    run(&mut conn, 10, &[bill, line, CHEESE_ON_BILL, billed])
        .await
        .unwrap();
    for statement in [
        "UPDATE retail.restaurant_bill_line_modifiers SET price_change_minor = 0",
        "DELETE FROM retail.restaurant_bill_line_modifiers",
        "UPDATE retail.restaurant_bill_lines SET base_price_minor = 5500",
    ] {
        assert!(
            run(&mut conn, 10, &[statement]).await.is_err(),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn v5_a_bill_line_without_modifiers_is_charged_its_base_price() {
    seed(11).await;
    let mut conn = producer(&org(11)).await;
    let [bill, line, billed] = bill_with_line!("5000", "10000");
    run(&mut conn, 11, &[bill, line, billed]).await.unwrap();
    // No modifier joins a bill line later.
    assert!(run(&mut conn, 11, &[CHEESE_ON_BILL]).await.is_err());
}

#[tokio::test]
async fn v5_a_lines_modifiers_change_by_a_new_record_that_keeps_its_quantity() {
    seed(12).await;
    let mut conn = producer(&org(12)).await;
    let change = |quantity: &'static str| -> &'static str {
        match quantity {
            "none" => {
                "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, \
                   line_no, action, product_ref, product_name, unit_price_minor, quantity, \
                   recorded_by_user_id, recorded_at) \
                 VALUES ($1::uuid, $6::uuid, 2, 1, 'set_modifiers', $4::uuid, 'Burger', 5000, \
                   NULL, $2::uuid, clock_timestamp())"
            }
            _ => {
                "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, \
                   line_no, action, product_ref, product_name, unit_price_minor, quantity, \
                   recorded_by_user_id, recorded_at) \
                 VALUES ($1::uuid, $6::uuid, 2, 1, 'set_modifiers', $4::uuid, 'Burger', 5000, \
                   2, $2::uuid, clock_timestamp())"
            }
        }
    };
    assert!(run(&mut conn, 12, &[change("none")]).await.is_err());
    run(
        &mut conn,
        12,
        &[
            change("2"),
            on_record!("2", "1", "$5::uuid", "Extra cheese", "500"),
        ],
    )
    .await
    .unwrap();
}

/// Record `$seq` of line `$line`, the burger, two of it.
macro_rules! burger {
    ($seq:literal, $line:literal, $action:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $6::uuid, ",
            $seq,
            ", ",
            $line,
            ", '",
            $action,
            "', $4::uuid, 'Burger', 5000, 2, $2::uuid, clock_timestamp())"
        )
    };
}

/// Retiring a modifier leaves the lines that carry it as they are, and they
/// still change (found 31 Dec 2026): a new record that isn't about modifiers
/// keeps it exactly as the line's record before had it. It goes on nothing
/// else.
#[tokio::test]
async fn v5_a_line_keeps_a_modifier_retired_since_when_something_else_changes() {
    seed(40).await;
    let mut conn = producer(&org(40)).await;
    run(
        &mut conn,
        40,
        &[
            CHEESE_ON_1,
            "UPDATE retail.restaurant_modifiers SET status = 'retired', \
               retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), \
               version = version + 1 WHERE id = $5::uuid",
        ],
    )
    .await
    .unwrap();
    for (why, statements) in [
        (
            "not at another price",
            [
                burger!("2", "1", "set_quantity"),
                on_record!("2", "1", "$5::uuid", "Extra cheese", "0"),
            ],
        ),
        (
            "not under another name",
            [
                burger!("2", "1", "set_quantity"),
                on_record!("2", "1", "$5::uuid", "Cheese", "500"),
            ],
        ),
        (
            "not when the modifiers are chosen anew",
            [
                burger!("2", "1", "set_modifiers"),
                on_record!("2", "1", "$5::uuid", "Extra cheese", "500"),
            ],
        ),
        (
            "not on a new line",
            [
                burger!("2", "2", "add"),
                on_record!("2", "1", "$5::uuid", "Extra cheese", "500"),
            ],
        ),
    ] {
        let error = run(&mut conn, 40, &statements)
            .await
            .expect_err(why)
            .to_string();
        assert!(error.contains("a modifier is copied"), "{why}: {error}");
    }
    run(
        &mut conn,
        40,
        &[
            burger!("2", "1", "set_quantity"),
            on_record!("2", "1", "$5::uuid", "Extra cheese", "500"),
            burger!("3", "1", "set_choices"),
            on_record!("3", "1", "$5::uuid", "Extra cheese", "500"),
            // Another line never had it, though its neighbour does.
            burger!("4", "2", "add"),
        ],
    )
    .await
    .unwrap();
    assert!(
        run(
            &mut conn,
            40,
            &[
                burger!("5", "2", "set_quantity"),
                on_record!("5", "1", "$5::uuid", "Extra cheese", "500"),
            ],
        )
        .await
        .is_err(),
        "a line's own modifiers only"
    );
    // Once off the line, it doesn't come back.
    run(&mut conn, 40, &[burger!("5", "1", "set_modifiers")])
        .await
        .unwrap();
    assert!(
        run(
            &mut conn,
            40,
            &[
                burger!("6", "1", "set_quantity"),
                on_record!("6", "1", "$5::uuid", "Extra cheese", "500"),
            ],
        )
        .await
        .is_err()
    );
}
