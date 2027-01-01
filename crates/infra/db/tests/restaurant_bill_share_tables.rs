//! Restaurant bill shares (04 §8.4; V32; the menu and guest-ordering design,
//! M2, approved by Mwapsam 31 Dec 2026), against real PostgreSQL with the
//! real roles. One bill takes several payments, each for one share: some
//! dishes, part of a shared dish, an equal part, or all that is owed. These
//! tests write to the tables directly, as the API's own role, so they prove
//! the database refuses even if the code is wrong.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the databases
//! `scanpay_restaurant_bill_shares_test` and `…_upgrade_test`. Each test uses
//! its own organization.

use std::time::Duration;

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_bill_shares_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a6-{o:04x}-7000-8000-{n:012x}")
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const ORDER: u32 = 10;
const BILL: u32 = 20;
/// The bill every test starts from, unless it says otherwise: K100.01, a
/// K50 platter (line 1) and three sodas at K16.67 (line 2), tax 16%.
const TOTAL: i64 = 10_001;
const PLATTER: i16 = 1;
const SODAS: i16 = 2;

async fn as_producer(mut conn: PgConnection, o: u32) -> PgConnection {
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql("SET ROLE retail_producer"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(id(o, 0))
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

async fn producer(o: u32) -> PgConnection {
    as_producer(superuser().await, o).await
}

/// The tax part of `amount`, which includes it, at 16%, half up (V23).
fn tax(amount: i64) -> i64 {
    (amount * 1_600 * 2 + 11_600) / (2 * 11_600)
}

/// Refused by the rule whose message (or constraint) has `why` in it.
#[track_caller]
fn refused(result: Result<(), sqlx::Error>, why: &str) {
    let error = result.expect_err(why).to_string();
    assert!(error.contains(why), "expected {why:?}, got: {error}");
}

async fn seed_till(conn: &mut PgConnection, o: u32) {
    for statement in [
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
           next_receipt_seq, created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T07', 'Till', 'active', 1, \
           $2::uuid, clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version) \
         SELECT $3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, \
           'open', clock_timestamp(), 1 WHERE $4::uuid IS NOT NULL",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         SELECT $4::uuid, $1::uuid, 'Dish', true, 1500, 'ZMW', $2::uuid, clock_timestamp(), \
           clock_timestamp(), 1 WHERE $3::uuid IS NOT NULL",
    ] {
        let mut query = sqlx::query(statement).bind(id(o, 0)).bind(id(o, TILL));
        if statement.contains("$3") {
            query = query.bind(id(o, SESSION)).bind(id(o, PRODUCT));
        }
        query.execute(&mut *conn).await.unwrap();
    }
}

/// An order numbered `order` with `lines` (unit price, quantity).
async fn seed_order(conn: &mut PgConnection, o: u32, order: u32, lines: &[(i64, i32)]) {
    sqlx::query(
        "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, table_id, \
           call_number, created_by_user_id, status, created_at, version) \
         VALUES ($2::uuid, $1::uuid, $3::uuid, NULL, $4, $3::uuid, 'open', clock_timestamp(), 1)",
    )
    .bind(id(o, 0))
    .bind(id(o, order))
    .bind(id(o, SESSION))
    .bind(i32::try_from(order).unwrap())
    .execute(&mut *conn)
    .await
    .unwrap();
    for (no, &(price, quantity)) in (1i32..).zip(lines) {
        sqlx::query(
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $2::uuid, $3, $3::smallint, 'add', $4::uuid, 'Dish', $5, $6, \
               $4::uuid, clock_timestamp())",
        )
        .bind(id(o, 0))
        .bind(id(o, order))
        .bind(no)
        .bind(id(o, PRODUCT))
        .bind(price)
        .bind(quantity)
        .execute(&mut *conn)
        .await
        .unwrap();
    }
}

/// Bills `order` whole as `bill`, at 16% tax, in one transaction.
async fn bill_order(conn: &mut PgConnection, o: u32, order: u32, bill: u32, lines: &[(i64, i32)]) {
    let total: i64 = lines.iter().map(|&(p, q)| p * i64::from(q)).sum();
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, till_session_id, \
           till_id, status, currency, total_minor, tax_rate_bp, tax_minor, produced_by_user_id, \
           produced_at, version) \
         VALUES ($2::uuid, $1::uuid, $3::uuid, $4::uuid, $5::uuid, 'open', 'ZMW', $6, 1600, $7, \
           $5::uuid, clock_timestamp(), 1)",
    )
    .bind(id(o, 0))
    .bind(id(o, bill))
    .bind(id(o, order))
    .bind(id(o, SESSION))
    .bind(id(o, TILL))
    .bind(total)
    .bind(tax(total))
    .execute(&mut *tx)
    .await
    .unwrap();
    for (no, &(price, quantity)) in (1i16..).zip(lines) {
        sqlx::query(
            "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
               product_ref, product_name, base_price_minor, unit_price_minor, quantity, \
               line_total_minor) \
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid, 'Dish', $5, $5, $6, $5 * $6)",
        )
        .bind(id(o, 0))
        .bind(id(o, bill))
        .bind(no)
        .bind(id(o, PRODUCT))
        .bind(price)
        .bind(quantity)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    move_order(&mut tx, o, order, "billed").await.unwrap();
    tx.commit().await.unwrap();
}

async fn move_order(
    conn: &mut PgConnection,
    o: u32,
    order: u32,
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.restaurant_orders SET status = $2, version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(o, order))
    .bind(status)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Organization `o` with its till, product and the K100.01 bill.
async fn seed(o: u32) -> PgConnection {
    let lines = [(5_000, 1), (1_667, 3)];
    let mut admin = superuser().await;
    seed_till(&mut admin, o).await;
    seed_order(&mut admin, o, ORDER, &lines).await;
    bill_order(&mut admin, o, ORDER, BILL, &lines).await;
    producer(o).await
}

#[derive(Clone, Copy)]
enum For<'a> {
    /// (line, unit, amount)
    Items(&'a [(i16, i32, i64)]),
    /// What was owed when the people agreed to split, and how many they are.
    Equal(i64, i16),
    All,
}

async fn insert_share(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    amount: i64,
    what: For<'_>,
) -> Result<(), sqlx::Error> {
    let (kind, equal) = match what {
        For::Items(_) => ("items", None),
        For::Equal(of, count) => ("equal", Some((of, count))),
        For::All => ("all", None),
    };
    sqlx::query(
        // An equal share joins the bill's latest split of the same sum
        // between as many, or begins one.
        "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, kind, \
           currency, amount_minor, equal_of_minor, equal_count, state, held_until, \
           created_by_user_id, created_at, version, equal_first_share_id) \
         VALUES ($2::uuid, $1::uuid, $3::uuid, $4, 'ZMW', $5, $6, $7, 'held', \
           clock_timestamp() + interval '10 minutes', $2::uuid, clock_timestamp(), 1, \
           CASE WHEN $4 = 'equal' THEN coalesce( \
             (SELECT s.equal_first_share_id FROM retail.restaurant_bill_shares s \
              WHERE s.bill_id = $3::uuid AND s.equal_of_minor = $6 AND s.equal_count = $7 \
              ORDER BY s.created_at DESC LIMIT 1), $2::uuid) END)",
    )
    .bind(id(o, 0))
    .bind(id(o, share))
    .bind(id(o, BILL))
    .bind(kind)
    .bind(amount)
    .bind(equal.map(|e| e.0))
    .bind(equal.map(|e| e.1))
    .execute(&mut *conn)
    .await?;
    if let For::Items(items) = what {
        for &(line, unit, part) in items {
            insert_item(conn, o, share, line, unit, part).await?;
        }
    }
    Ok(())
}

async fn insert_item(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    line: i16,
    unit: i32,
    amount: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.restaurant_bill_share_items (organization_id, bill_id, share_id, \
           line_no, unit_no, amount_minor) VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6)",
    )
    .bind(id(o, 0))
    .bind(id(o, BILL))
    .bind(id(o, share))
    .bind(line)
    .bind(unit)
    .bind(amount)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Makes a share in its own transaction, so the checks at commit run.
async fn hold(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    amount: i64,
    what: For<'_>,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    insert_share(&mut tx, o, share, amount, what).await?;
    tx.commit().await
}

/// A tender of `amount`, naming `share` if any. `method` none is cash.
async fn insert_tender(
    conn: &mut PgConnection,
    o: u32,
    bill: u32,
    share: Option<u32>,
    amount: i64,
    method: Option<&str>,
) -> Result<(), sqlx::Error> {
    let cash = if method.is_none() { amount } else { 0 };
    sqlx::query(
        "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, share_id, \
           origin, currency, amount_minor, cash_received_minor, change_minor, method, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3::uuid, $4, 'ZMW', $5, $6, 0, $7, \
           $1::uuid, clock_timestamp())",
    )
    .bind(id(o, 0))
    .bind(id(o, bill))
    .bind(share.map(|s| id(o, s)))
    .bind(if method.is_none() {
        "cash"
    } else {
        "recorded_external"
    })
    .bind(amount)
    .bind(cash)
    .bind(method)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn mark_share_paid(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    tax_minor: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.restaurant_bill_shares SET state = 'paid', tax_minor = $2, \
           receipt_number = 'B01-T07-' || lpad($3::text, 6, '0'), paid_at = clock_timestamp(), \
           version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, share))
    .bind(tax_minor)
    .bind(i32::try_from(share).unwrap())
    .execute(conn)
    .await
    .map(|_| ())
}

async fn mark_bill_paid(conn: &mut PgConnection, o: u32, bill: u32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.restaurant_bills SET status = 'paid', \
           receipt_number = 'B01-T07-' || lpad($2::text, 6, '0'), \
           completed_at = clock_timestamp(), version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, bill))
    .bind(i32::try_from(bill).unwrap() + 900_000)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Pays a held share by card, `before` being paid already; the last one pays
/// the bill and closes the order.
async fn pay(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    amount: i64,
    before: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    insert_tender(&mut tx, o, BILL, Some(share), amount, Some("card")).await?;
    mark_share_paid(&mut tx, o, share, tax(before + amount) - tax(before)).await?;
    if before + amount == TOTAL {
        mark_bill_paid(&mut tx, o, BILL).await?;
        move_order(&mut tx, o, ORDER, "closed").await?;
    }
    tx.commit().await
}

async fn release(conn: &mut PgConnection, o: u32, share: u32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.restaurant_bill_shares SET state = 'released', \
           released_at = clock_timestamp(), version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, share))
    .execute(conn)
    .await
    .map(|_| ())
}

async fn bill_status(conn: &mut PgConnection, o: u32) -> String {
    sqlx::query_scalar("SELECT status FROM retail.restaurant_bills WHERE id = $1::uuid")
        .bind(id(o, BILL))
        .fetch_one(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn v32_a_bill_split_three_ways_adds_up_to_the_ngwee_and_so_does_its_tax() {
    let mut conn = seed(1).await;
    let of = For::Equal(TOTAL, 3);
    refused(
        hold(&mut conn, 1, 31, 3_334, of).await,
        "an equal share is rounded down",
    );
    hold(&mut conn, 1, 31, 3_333, of).await.unwrap();
    hold(&mut conn, 1, 32, 3_333, of).await.unwrap();
    refused(
        hold(&mut conn, 1, 33, 3_333, of).await,
        "the last takes what is left",
    );
    hold(&mut conn, 1, 33, 3_335, of).await.unwrap();

    // Paid in another order than made: each tax part is what the running
    // total adds.
    pay(&mut conn, 1, 33, 3_335, 0).await.unwrap();
    assert_eq!(bill_status(&mut conn, 1).await, "open");
    pay(&mut conn, 1, 31, 3_333, 3_335).await.unwrap();
    assert_eq!(bill_status(&mut conn, 1).await, "open");
    pay(&mut conn, 1, 32, 3_333, 6_668).await.unwrap();
    assert_eq!(bill_status(&mut conn, 1).await, "paid");

    let (paid, taxes, least, bill_tax): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT sum(s.amount_minor)::bigint, sum(s.tax_minor)::bigint, min(s.tax_minor), \
                min(b.tax_minor) \
         FROM retail.restaurant_bill_shares s JOIN retail.restaurant_bills b ON b.id = s.bill_id",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!((paid, taxes), (TOTAL, bill_tax));
    assert!(least >= 0);
}

#[tokio::test]
async fn v32_the_rest_can_be_split_again_after_someone_has_paid() {
    let mut conn = seed(2).await;
    // One pays for the platter's first K40, then two split what is owed.
    hold(&mut conn, 2, 31, 4_000, For::Items(&[(PLATTER, 1, 4_000)]))
        .await
        .unwrap();
    pay(&mut conn, 2, 31, 4_000, 0).await.unwrap();
    let rest = For::Equal(6_001, 2);
    hold(&mut conn, 2, 32, 3_000, rest).await.unwrap();
    pay(&mut conn, 2, 32, 3_000, 4_000).await.unwrap();
    hold(&mut conn, 2, 33, 3_001, rest).await.unwrap();
    pay(&mut conn, 2, 33, 3_001, 7_000).await.unwrap();
    assert_eq!(bill_status(&mut conn, 2).await, "paid");
}

#[tokio::test]
async fn v32_every_equal_split_of_awkward_totals_adds_up_and_ends_with_the_last_person() {
    let mut admin = superuser().await;
    let o = 3;
    seed_till(&mut admin, o).await;
    let mut conn = producer(o).await;
    let mut n = 100;
    for (total, people) in [(5i64, 3i16), (7, 2), (101, 50), (10_001, 7), (99_999, 50)] {
        seed_order(&mut admin, o, n, &[(total, 1)]).await;
        bill_order(&mut admin, o, n, n + 1, &[(total, 1)]).await;
        let (each, mut owed) = (total / i64::from(people), total);
        let first = uuid::Uuid::now_v7();
        for person in 1..=people {
            let amount = if person == people { owed } else { each };
            sqlx::query(
                "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, kind, \
                   currency, amount_minor, equal_of_minor, equal_count, state, held_until, \
                   created_by_user_id, created_at, version, equal_first_share_id) \
                 VALUES ($6, $1::uuid, $2::uuid, 'equal', 'ZMW', $3, $4, $5, \
                   'held', clock_timestamp() + interval '10 minutes', $1::uuid, \
                   clock_timestamp(), 1, $7)",
            )
            .bind(id(o, 0))
            .bind(id(o, n + 1))
            .bind(amount)
            .bind(total)
            .bind(people)
            .bind(if person == 1 {
                first
            } else {
                uuid::Uuid::now_v7()
            })
            .bind(first)
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("{total} by {people}, person {person}: {e}"));
            owed -= amount;
        }
        assert_eq!(owed, 0, "{total} by {people}");
        n += 2;
    }
}

#[tokio::test]
async fn v32_held_and_paid_shares_never_pass_the_bills_total() {
    let mut conn = seed(4).await;
    hold(&mut conn, 4, 31, 5_000, For::Items(&[(PLATTER, 1, 5_000)]))
        .await
        .unwrap();
    pay(&mut conn, 4, 31, 5_000, 0).await.unwrap();
    refused(
        hold(&mut conn, 4, 32, 5_002, For::All).await,
        "can't add up to more than it charges",
    );
    refused(
        hold(&mut conn, 4, 32, 5_000, For::All).await,
        "pays what is still owed",
    );
    hold(&mut conn, 4, 32, 5_001, For::All).await.unwrap();
    refused(
        hold(&mut conn, 4, 33, 1, For::Items(&[(SODAS, 1, 1)])).await,
        "can't add up to more than it charges",
    );
}

#[tokio::test]
async fn v32_a_dish_is_shared_by_unit_and_never_past_its_price() {
    let mut conn = seed(5).await;
    // The platter by three: 16.66, 16.66 and 16.68.
    for (share, part) in [(31, 1_666), (32, 1_666)] {
        hold(&mut conn, 5, share, part, For::Items(&[(PLATTER, 1, part)]))
            .await
            .unwrap();
    }
    refused(
        hold(&mut conn, 5, 33, 1_669, For::Items(&[(PLATTER, 1, 1_669)])).await,
        "can't be shared past its price",
    );
    // The last of the platter, and all three sodas.
    let rest = [
        (PLATTER, 1, 1_668),
        (SODAS, 1, 1_667),
        (SODAS, 2, 1_667),
        (SODAS, 3, 1_667),
    ];
    refused(
        hold(&mut conn, 5, 33, 1_667, For::Items(&[(SODAS, 4, 1_667)])).await,
        "line 2 has no unit 4",
    );
    refused(
        hold(&mut conn, 5, 33, 6_668, For::Items(&rest)).await,
        "adds up to its dishes",
    );
    refused(
        hold(&mut conn, 5, 33, 100, For::Items(&[])).await,
        "adds up to its dishes",
    );
    hold(&mut conn, 5, 33, 6_669, For::Items(&rest))
        .await
        .unwrap();
    pay(&mut conn, 5, 31, 1_666, 0).await.unwrap();
    pay(&mut conn, 5, 32, 1_666, 1_666).await.unwrap();
    pay(&mut conn, 5, 33, 6_669, 3_332).await.unwrap();
    assert_eq!(bill_status(&mut conn, 5).await, "paid");
}

#[tokio::test]
async fn v32_only_a_share_by_items_names_dishes_and_only_as_it_is_made() {
    let mut conn = seed(6).await;
    let mut tx = conn.begin().await.unwrap();
    insert_share(&mut tx, 6, 31, TOTAL, For::All).await.unwrap();
    insert_item(&mut tx, 6, 31, PLATTER, 1, 5_000)
        .await
        .unwrap();
    refused(tx.commit().await, "no other names any");

    hold(&mut conn, 6, 31, 1_000, For::Items(&[(PLATTER, 1, 1_000)]))
        .await
        .unwrap();
    refused(
        insert_item(&mut conn, 6, 31, SODAS, 1, 500).await,
        "adds up to its dishes",
    );
    pay(&mut conn, 6, 31, 1_000, 0).await.unwrap();
    refused(
        insert_item(&mut conn, 6, 31, SODAS, 1, 500).await,
        "its dishes are written when it is made",
    );
}

/// An equal share of 50.00 naming `first` as its split's first share.
async fn join(
    conn: &mut PgConnection,
    o: u32,
    share: u32,
    first: u32,
    of: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, kind, \
           currency, amount_minor, equal_of_minor, equal_count, state, held_until, \
           created_by_user_id, created_at, version, equal_first_share_id) \
         VALUES ($2::uuid, $1::uuid, $3::uuid, 'equal', 'ZMW', $5 / 2, $5, 2, 'held', \
           clock_timestamp() + interval '10 minutes', $2::uuid, clock_timestamp(), 1, $4::uuid)",
    )
    .bind(id(o, 0))
    .bind(id(o, share))
    .bind(id(o, BILL))
    .bind(id(o, first))
    .bind(of)
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn v32_an_equal_split_gives_out_no_more_than_it_was_made_for() {
    let o = 30;
    let mut conn = seed(o).await;
    // 16.67 held for a soda, then the other 83.34 split by two.
    let soda = For::Items(&[(SODAS, 1, 1_667)]);
    hold(&mut conn, o, 31, 1_667, soda).await.unwrap();
    refused(
        join(&mut conn, o, 32, 32, 8_336).await,
        "a new equal split is of what is owed",
    );
    join(&mut conn, o, 32, 32, 8_334).await.unwrap();
    refused(
        join(&mut conn, o, 33, 31, 8_334).await,
        "an equal share names its split's first share",
    );
    sqlx::query(
        "UPDATE retail.restaurant_bill_shares SET state = 'released', \
           released_at = clock_timestamp(), version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, 31))
    .execute(&mut conn)
    .await
    .unwrap();
    // 58.34 is owed, and the split has 41.67 left to give.
    refused(
        join(&mut conn, o, 33, 32, 8_334).await,
        "more is owed than this equal split has left",
    );
    hold(&mut conn, o, 34, 1_667, soda).await.unwrap();
    join(&mut conn, o, 33, 32, 8_334).await.unwrap();
}

#[tokio::test]
async fn v32_an_equal_split_seats_no_more_people_than_it_was_made_for() {
    let o = 31;
    let mut conn = seed(o).await;
    let split = For::Equal(TOTAL, 2);
    hold(&mut conn, o, 31, 5_000, split).await.unwrap();
    let soda = For::Items(&[(SODAS, 1, 1_667)]);
    hold(&mut conn, o, 32, 1_667, soda).await.unwrap();
    // The soda is someone else's, so the second person pays less than half.
    hold(&mut conn, o, 33, 3_334, split).await.unwrap();
    sqlx::query(
        "UPDATE retail.restaurant_bill_shares SET state = 'released', \
           released_at = clock_timestamp(), version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, 32))
    .execute(&mut conn)
    .await
    .unwrap();
    refused(
        hold(&mut conn, o, 34, 1_667, split).await,
        "everyone this equal split was made for has a share",
    );
    hold(&mut conn, o, 34, 1_667, For::All).await.unwrap();
}

#[tokio::test]
async fn v32_no_share_by_items_once_an_equal_share_is_paid() {
    let mut conn = seed(7).await;
    hold(&mut conn, 7, 31, 5_000, For::Equal(TOTAL, 2))
        .await
        .unwrap();
    pay(&mut conn, 7, 31, 5_000, 0).await.unwrap();
    refused(
        hold(&mut conn, 7, 32, 1_667, For::Items(&[(SODAS, 1, 1_667)])).await,
        "no share by items once an equal share is paid",
    );
    hold(&mut conn, 7, 32, 5_001, For::All).await.unwrap();
    pay(&mut conn, 7, 32, 5_001, 5_000).await.unwrap();
}

#[tokio::test]
async fn r2_a_share_is_paid_once_by_a_payment_for_exactly_its_amount() {
    let mut conn = seed(8).await;
    hold(&mut conn, 8, 31, 5_000, For::Equal(TOTAL, 2))
        .await
        .unwrap();
    for amount in [4_999, 5_001] {
        refused(
            insert_tender(&mut conn, 8, BILL, Some(31), amount, Some("card")).await,
            "its payment is exactly its amount",
        );
    }
    refused(
        insert_tender(&mut conn, 8, BILL, Some(99), 5_000, Some("card")).await,
        "only a held share of this bill is paid",
    );
    refused(
        insert_tender(&mut conn, 8, BILL, None, 5_000, Some("card")).await,
        "it is paid by its shares",
    );
    refused(
        insert_tender(&mut conn, 8, BILL, Some(31), 5_000, Some("card")).await,
        "must be paid with its receipt",
    );
    // Approval or a request is not a payment: no tender, not paid.
    refused(
        mark_share_paid(&mut conn, 8, 31, tax(5_000)).await,
        "it is paid only by its payment",
    );
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, 8, BILL, Some(31), 5_000, Some("card"))
        .await
        .unwrap();
    refused(
        mark_share_paid(&mut tx, 8, 31, tax(5_000) + 1).await,
        "its tax is the tax on all paid so far",
    );
    tx.rollback().await.unwrap();

    pay(&mut conn, 8, 31, 5_000, 0).await.unwrap();
    refused(
        insert_tender(&mut conn, 8, BILL, Some(31), 5_000, Some("card")).await,
        "only a held share of this bill is paid",
    );
    refused(release(&mut conn, 8, 31).await, "is paid");
}

#[tokio::test]
async fn v32_part_of_a_bill_is_paid_by_card_or_mobile_money_only() {
    let mut conn = seed(9).await;
    hold(&mut conn, 9, 31, 5_000, For::Equal(TOTAL, 2))
        .await
        .unwrap();
    for method in [None, Some("bank_transfer"), Some("other")] {
        refused(
            insert_tender(&mut conn, 9, BILL, Some(31), 5_000, method).await,
            "part of a bill is paid by card or mobile money only",
        );
    }
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, 9, BILL, Some(31), 5_000, Some("mobile_money"))
        .await
        .unwrap();
    mark_share_paid(&mut tx, 9, 31, tax(5_000)).await.unwrap();
    tx.commit().await.unwrap();
    // The rest is still part of the bill, though it is all that is owed.
    hold(&mut conn, 9, 32, 5_001, For::All).await.unwrap();
    refused(
        insert_tender(&mut conn, 9, BILL, Some(32), 5_001, None).await,
        "part of a bill is paid by card or mobile money only",
    );
}

#[tokio::test]
async fn v32_cash_pays_a_whole_bill_in_one_payment() {
    let mut conn = seed(10).await;
    hold(&mut conn, 10, 31, TOTAL, For::All).await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, 10, BILL, Some(31), TOTAL, None)
        .await
        .unwrap();
    mark_share_paid(&mut tx, 10, 31, tax(TOTAL)).await.unwrap();
    mark_bill_paid(&mut tx, 10, BILL).await.unwrap();
    move_order(&mut tx, 10, ORDER, "closed").await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn v32_a_released_share_cannot_be_paid_and_is_owed_again() {
    let mut conn = seed(11).await;
    let platter = For::Items(&[(PLATTER, 1, 5_000)]);
    hold(&mut conn, 11, 31, 5_000, platter).await.unwrap();
    release(&mut conn, 11, 31).await.unwrap();
    refused(
        insert_tender(&mut conn, 11, BILL, Some(31), 5_000, Some("card")).await,
        "only a held share of this bill is paid",
    );
    refused(release(&mut conn, 11, 31).await, "is released");
    hold(&mut conn, 11, 32, 5_000, platter).await.unwrap();
    hold(&mut conn, 11, 33, 5_001, For::All).await.unwrap();
}

#[tokio::test]
async fn v32_a_bill_is_not_paid_or_voided_with_a_share_still_held() {
    let mut conn = seed(12).await;
    hold(&mut conn, 12, 31, 5_000, For::Equal(TOTAL, 2))
        .await
        .unwrap();
    const VOID: &str = "UPDATE retail.restaurant_bills SET status = 'voided', \
           void_reason = 'redo', voided_by_user_id = id, voided_at = clock_timestamp(), \
           version = version + 1 WHERE id = $1::uuid";
    let void = async |conn: &mut PgConnection| {
        sqlx::query(VOID)
            .bind(id(12, BILL))
            .execute(conn)
            .await
            .map(|_| ())
    };
    refused(void(&mut conn).await, "a share is still held");
    refused(
        mark_bill_paid(&mut conn, 12, BILL).await,
        "its tenders must cover it exactly",
    );
    release(&mut conn, 12, 31).await.unwrap();
    void(&mut conn).await.unwrap();
    refused(
        hold(&mut conn, 12, 32, TOTAL, For::All).await,
        "is not open",
    );
}

#[tokio::test]
async fn v32_a_bill_takes_at_most_50_shares_and_released_ones_do_not_count() {
    let mut conn = seed(13).await;
    for n in 0..50 {
        hold(&mut conn, 13, 100 + n, 1, For::Items(&[(PLATTER, 1, 1)]))
            .await
            .unwrap();
    }
    let one_more = For::Items(&[(PLATTER, 1, 1)]);
    refused(
        hold(&mut conn, 13, 200, 1, one_more).await,
        "at most 50 shares",
    );
    release(&mut conn, 13, 100).await.unwrap();
    hold(&mut conn, 13, 200, 1, one_more).await.unwrap();
    // More than the 10 payments a bill without shares may take.
    for n in 1..=11 {
        pay(&mut conn, 13, 100 + n, 1, i64::from(n) - 1)
            .await
            .unwrap();
    }
}

/// Runs `second` while `first` holds the bill, and answers it once `first`
/// has committed.
async fn while_held<F>(mut first: PgConnection, o: u32, amount: i64, what: For<'_>, second: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut tx = first.begin().await.unwrap();
    insert_share(&mut tx, o, 31, amount, what).await.unwrap();
    let waiting = tokio::spawn(second);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !waiting.is_finished(),
        "the second waits for the first's bill"
    );
    tx.commit().await.unwrap();
    waiting.await.unwrap();
}

#[tokio::test]
async fn v32_two_phones_taking_the_last_of_a_bill_at_once_get_it_once() {
    let first = seed(14).await;
    let mut second = producer(14).await;
    while_held(first, 14, TOTAL, For::All, async move {
        refused(
            hold(&mut second, 14, 32, TOTAL, For::All).await,
            "can't add up to more than it charges",
        );
    })
    .await;
}

#[tokio::test]
async fn v32_two_phones_taking_the_same_dish_at_once_get_it_once() {
    let first = seed(15).await;
    let mut second = producer(15).await;
    let platter = For::Items(&[(PLATTER, 1, 5_000)]);
    while_held(first, 15, 5_000, platter, async move {
        refused(
            hold(
                &mut second,
                15,
                32,
                5_000,
                For::Items(&[(PLATTER, 1, 5_000)]),
            )
            .await,
            "can't be shared past its price",
        );
    })
    .await;
}

#[tokio::test]
async fn r2_two_payments_of_the_last_share_at_once_pay_it_once() {
    let mut first = seed(16).await;
    hold(&mut first, 16, 31, TOTAL, For::All).await.unwrap();
    let mut second = producer(16).await;
    let (a, b) = tokio::join!(
        pay(&mut first, 16, 31, TOTAL, 0),
        pay(&mut second, 16, 31, TOTAL, 0)
    );
    assert!(a.is_ok() != b.is_ok(), "one payment wins: {a:?} {b:?}");
    let tenders: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.restaurant_bill_tenders")
        .fetch_one(&mut first)
        .await
        .unwrap();
    assert_eq!(tenders, 1);
    assert_eq!(bill_status(&mut first, 16).await, "paid");
}

#[tokio::test]
async fn r3_shares_are_never_deleted_or_rewritten_by_the_producer() {
    let mut conn = seed(17).await;
    hold(&mut conn, 17, 31, 5_000, For::Items(&[(PLATTER, 1, 5_000)]))
        .await
        .unwrap();
    for statement in [
        "DELETE FROM retail.restaurant_bill_shares",
        "DELETE FROM retail.restaurant_bill_share_items",
        "UPDATE retail.restaurant_bill_shares SET amount_minor = 1",
        "UPDATE retail.restaurant_bill_shares SET held_until = clock_timestamp()",
        "UPDATE retail.restaurant_bill_share_items SET amount_minor = 1",
        "UPDATE retail.restaurant_bill_tenders SET share_id = NULL",
    ] {
        refused(
            conn.execute(statement).await.map(|_| ()),
            "permission denied",
        );
    }
}

#[tokio::test]
async fn r8_shares_are_reached_only_in_their_own_organization() {
    let mut ours = seed(18).await;
    let mut theirs = seed(19).await;
    hold(&mut ours, 18, 31, 5_000, For::Items(&[(PLATTER, 1, 5_000)]))
        .await
        .unwrap();
    for count in [
        "SELECT count(*) FROM retail.restaurant_bill_shares",
        "SELECT count(*) FROM retail.restaurant_bill_share_items",
    ] {
        let seen: i64 = sqlx::query_scalar(count)
            .fetch_one(&mut theirs)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{count}");
    }
    // Organization 19 writing rows that say they are organization 18's.
    refused(
        insert_share(&mut theirs, 18, 32, 5_001, For::All).await,
        "is not open",
    );
    refused(
        insert_item(&mut theirs, 18, 31, SODAS, 1, 1).await,
        "its dishes are written when it is made",
    );
    let released = sqlx::query(
        "UPDATE retail.restaurant_bill_shares SET state = 'released', \
           released_at = clock_timestamp(), version = version + 1",
    )
    .execute(&mut theirs)
    .await
    .unwrap();
    assert_eq!(released.rows_affected(), 0);
    // Its own row, naming the other's bill.
    let error = sqlx::query(
        "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, kind, \
           currency, amount_minor, state, held_until, created_by_user_id, created_at, version) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'all', 'ZMW', 1, 'held', \
           clock_timestamp() + interval '1 minute', $1::uuid, clock_timestamp(), 1)",
    )
    .bind(id(19, 0))
    .bind(id(18, BILL))
    .execute(&mut theirs)
    .await
    .map(|_| ());
    refused(error, "is not open");
}

/// The migration on a database holding a bill split the old way with one
/// part paid in cash, and a whole bill part paid: both are finished the old
/// way, neither takes shares, and nothing a shop uses changes.
#[tokio::test]
async fn v32_the_shares_migration_leaves_running_bills_and_retail_as_they_were() {
    let options = common::database_before(
        "scanpay_restaurant_bill_shares_upgrade_test",
        20_270_101_000_000,
    )
    .await;
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    let o = 21;
    const PART_1: u32 = 41;
    const PART_2: u32 = 42;
    seed_till(&mut conn, o).await;
    seed_order(&mut conn, o, ORDER, &[(5_000, 1)]).await;
    bill_order(&mut conn, o, ORDER, BILL, &[(5_000, 1)]).await;
    seed_order(&mut conn, o, 11, &[(4_501, 1)]).await;
    let mut tx = conn.begin().await.unwrap();
    for (part, no, total) in [(PART_1, 1i16, 2_250i64), (PART_2, 2, 2_251)] {
        sqlx::query(
            "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
               till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
               produced_at, version, split_id, split_kind, part_no, part_count) \
             VALUES ($2::uuid, $1::uuid, $3::uuid, $4::uuid, $5::uuid, 'open', 'ZMW', $6, \
               $5::uuid, clock_timestamp(), 1, $3::uuid, 'equal', $7, 2)",
        )
        .bind(id(o, 0))
        .bind(id(o, part))
        .bind(id(o, 11))
        .bind(id(o, SESSION))
        .bind(id(o, TILL))
        .bind(total)
        .bind(no)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    move_order(&mut tx, o, 11, "billed").await.unwrap();
    tx.commit().await.unwrap();
    // Before the migration there is no `share_id` to name.
    for (bill, amount) in [(PART_1, 2_250i64), (BILL, 2_000)] {
        let mut tx = conn.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO retail.restaurant_bill_tenders (id, organization_id, bill_id, origin, \
               currency, amount_minor, cash_received_minor, change_minor, recorded_by_user_id, \
               recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'cash', 'ZMW', $3, $3, 0, $1::uuid, \
               clock_timestamp())",
        )
        .bind(id(o, 0))
        .bind(id(o, bill))
        .bind(amount)
        .execute(&mut *tx)
        .await
        .unwrap();
        if bill == PART_1 {
            mark_bill_paid(&mut tx, o, bill).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    let before = common::shop_tables(&mut conn).await;
    assert!(before.iter().any(|(name, _)| name == "products"));
    conn.close().await.unwrap();
    common::migrate_to(&options, 20_270_101_000_002).await;

    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    assert_eq!(
        common::shop_tables(&mut conn).await,
        before,
        "no table a shop uses changed in shape or in rows"
    );
    let mut conn = as_producer(conn, o).await;
    refused(
        hold(&mut conn, o, 31, 3_000, For::All).await,
        "it already has a payment without a share",
    );
    let part = sqlx::query(
        "INSERT INTO retail.restaurant_bill_shares (id, organization_id, bill_id, kind, \
           currency, amount_minor, state, held_until, created_by_user_id, created_at, version) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'all', 'ZMW', 2251, 'held', \
           clock_timestamp() + interval '1 minute', $1::uuid, clock_timestamp(), 1)",
    )
    .bind(id(o, 0))
    .bind(id(o, PART_2))
    .execute(&mut conn)
    .await
    .map(|_| ());
    refused(part, "a part of a split takes no shares");
    for (bill, order, amount) in [(PART_2, 11, 2_251), (BILL, ORDER, 3_000)] {
        let mut tx = conn.begin().await.unwrap();
        insert_tender(&mut tx, o, bill, None, amount, None)
            .await
            .unwrap();
        mark_bill_paid(&mut tx, o, bill).await.unwrap();
        move_order(&mut tx, o, order, "closed").await.unwrap();
        tx.commit().await.unwrap();
    }
}
