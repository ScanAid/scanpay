//! Ordering by guests (04 §8.4; V32; M3 of the menu and guest-ordering
//! design, approved by Mwapsam 31 Dec 2026), against real PostgreSQL with the
//! real roles: settings, table codes, sittings, guests' phones and their
//! orders. These tests write to the tables directly, as the API's own role,
//! so they prove the database refuses even if the code is wrong.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_guests_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_guests_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a7-{o:04x}-7000-8000-{n:012x}")
}

const BRANCH: u32 = 1;
const OTHER_BRANCH: u32 = 2;
const TILL: u32 = 3;
const OTHER_TILL: u32 = 4;
const SESSION: u32 = 5;
const OTHER_SESSION: u32 = 6;
const DISH: u32 = 7;
const TABLE: u32 = 8;
const OTHER_TABLE: u32 = 9;
const USER: u32 = 10;
const SITTING: u32 = 20;
const PHONE: u32 = 30;
const ORDER: u32 = 40;
const GUEST_ORDER: u32 = 50;

/// Runs `sql` with each `{name}` put in as that organization's id, as whoever
/// `conn` is.
async fn run(conn: &mut PgConnection, o: u32, sql: &str) -> Result<u64, sqlx::Error> {
    let mut sql = sql.replace("{org}", &format!("'{}'::uuid", id(o, 0)));
    for (name, n) in [
        ("{branch}", BRANCH),
        ("{other_branch}", OTHER_BRANCH),
        ("{till}", TILL),
        ("{other_till}", OTHER_TILL),
        ("{session}", SESSION),
        ("{other_session}", OTHER_SESSION),
        ("{dish}", DISH),
        ("{table}", TABLE),
        ("{other_table}", OTHER_TABLE),
        ("{user}", USER),
        ("{sitting}", SITTING),
        ("{sitting2}", SITTING + 1),
        ("{phone}", PHONE),
        ("{phone2}", PHONE + 1),
        ("{order}", ORDER),
        ("{guest_order}", GUEST_ORDER),
        ("{guest_order2}", GUEST_ORDER + 1),
    ] {
        sql = sql.replace(name, &format!("'{}'::uuid", id(o, n)));
    }
    conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)))
        .await
        .map(|done| done.rows_affected())
}

/// All of `statements` in one transaction, with the checks at its commit.
async fn together(conn: &mut PgConnection, o: u32, statements: &[&str]) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    for sql in statements {
        run(&mut tx, o, sql).await?;
    }
    tx.commit().await
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, sqlx::Error>, why: &str) {
    let error = result.expect_err(why).to_string();
    assert!(error.contains(why), "expected {why:?}, got: {error}");
}

const SETTING: &str = "INSERT INTO retail.restaurant_guest_settings VALUES \
    ({org}, {branch}, 'order', {till}, {user}, clock_timestamp(), 1)";
const NEW_SITTING: &str = "INSERT INTO retail.restaurant_sittings \
    (organization_id, id, table_id, till_session_id, state, started_at, version) \
    VALUES ({org}, {sitting}, {table}, {session}, 'waiting', clock_timestamp(), 1)";
const NEW_PHONE: &str = "INSERT INTO retail.restaurant_guest_phones \
    (organization_id, id, sitting_id, token_hash, joined_at) \
    VALUES ({org}, {phone}, {sitting}, sha256({phone}::text::bytea), clock_timestamp())";
const NEW_GUEST_ORDER: &str = "INSERT INTO retail.restaurant_guest_orders \
    (organization_id, id, sitting_id, guest_phone_id, state, line_count, sent_at, version) \
    VALUES ({org}, {guest_order}, {sitting}, {phone}, 'waiting', 1, clock_timestamp(), 1)";
const NEW_GUEST_LINE: &str = "INSERT INTO retail.restaurant_guest_order_lines VALUES \
    ({org}, {guest_order}, 1, {dish}, 'Nshima', 1500, 2, '{}', '{}', 'No onions')";
/// What confirming does, in its order.
const CONFIRM: [&str; 6] = [
    "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, table_id, \
       call_number, created_by_user_id, status, created_at, version) \
     VALUES ({order}, {org}, {session}, {table}, 1, {user}, 'open', clock_timestamp(), 1)",
    "UPDATE retail.restaurant_sittings SET state = 'open', order_id = {order}, \
       confirmed_by_user_id = {user}, confirmed_at = clock_timestamp(), version = version + 1 \
     WHERE id = {sitting}",
    "UPDATE retail.restaurant_guest_phones SET confirmed_by_user_id = {user}, \
       confirmed_at = clock_timestamp() WHERE id = {phone}",
    "UPDATE retail.restaurant_guest_orders SET state = 'accepted', decided_by_user_id = {user}, \
       decided_at = clock_timestamp(), version = version + 1 WHERE id = {guest_order}",
    "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, action, \
       product_ref, product_name, unit_price_minor, quantity, guest_order_id, guest_line_no, \
       recorded_at) \
     VALUES ({org}, {order}, 1, 1, 'add', {dish}, 'Nshima', 1500, 2, {guest_order}, 1, \
       clock_timestamp())",
    "WITH t AS (INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
         ticket_no, branch_ref, feed_no, till_session_ref, guest_order_id, sent_at) \
       VALUES ({org}, {guest_order2}, {order}, 1, {branch}, 1, {session}, {guest_order}, \
         clock_timestamp()) RETURNING 1) SELECT * FROM t",
];
const TICKET_LINE: &str = "INSERT INTO retail.restaurant_kitchen_ticket_lines \
    (organization_id, ticket_id, order_id, line_no, change, seq, quantity) \
    VALUES ({org}, {guest_order2}, {order}, 1, 'new', 1, 2)";

async fn producer(o: u32) -> PgConnection {
    let mut conn = superuser().await;
    for sql in [
        "SET SESSION AUTHORIZATION scanpay_app",
        "SET ROLE retail_producer",
    ] {
        conn.execute(sqlx::raw_sql(sql)).await.unwrap();
    }
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(id(o, 0))
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// Organization `o`: two branches, each with an open till and a table, and a
/// dish. The first branch's till takes guests' orders.
async fn seed(o: u32) -> PgConnection {
    let mut admin = superuser().await;
    for (branch, till, session, table) in [
        ("{branch}", "{till}", "{session}", "{table}"),
        (
            "{other_branch}",
            "{other_till}",
            "{other_session}",
            "{other_table}",
        ),
    ] {
        for sql in [
            format!(
                "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
                   next_receipt_seq, created_by_user_id, created_at, version) \
                 VALUES ({till}, {{org}}, {branch}, 'T' || right({till}::text, 2), 'Till', \
                   'active', 1, {{user}}, clock_timestamp(), 1)"
            ),
            format!(
                "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
                   cashier_session_ref, opened_by_user_id, currency, float_minor, state, \
                   opened_at, version) \
                 VALUES ({session}, {{org}}, {till}, {till}, {till}, {{user}}, 'ZMW', 0, 'open', \
                   clock_timestamp(), 1)"
            ),
            format!(
                "INSERT INTO retail.restaurant_tables (id, organization_id, branch_ref, name, \
                   status, version, created_by_user_id, created_at) \
                 VALUES ({table}, {{org}}, {branch}, 'Table 1', 'active', 1, {{user}}, \
                   clock_timestamp())"
            ),
        ] {
            run(&mut admin, o, &sql).await.unwrap();
        }
    }
    run(
        &mut admin,
        o,
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ({dish}, {org}, 'Nshima', true, 1500, 'ZMW', {user}, clock_timestamp(), \
           clock_timestamp(), 1)",
    )
    .await
    .unwrap();
    let mut conn = producer(o).await;
    run(&mut conn, o, SETTING).await.unwrap();
    conn
}

/// As `seed`, with a guest's first order waiting at the table.
async fn waiting(o: u32) -> PgConnection {
    let mut conn = seed(o).await;
    together(
        &mut conn,
        o,
        &[NEW_SITTING, NEW_PHONE, NEW_GUEST_ORDER, NEW_GUEST_LINE],
    )
    .await
    .unwrap();
    conn
}

/// As `waiting`, confirmed by a waiter.
async fn confirmed(o: u32) -> PgConnection {
    let mut conn = waiting(o).await;
    let mut all = CONFIRM.to_vec();
    all.push(TICKET_LINE);
    together(&mut conn, o, &all).await.unwrap();
    conn
}

#[tokio::test]
async fn v32_a_branch_orders_at_its_own_active_till() {
    let mut conn = seed(1).await;
    let change = "UPDATE retail.restaurant_guest_settings SET ";
    refused(
        run(
            &mut conn,
            1,
            &format!("{change} till_id = {{other_till}}, version = 2"),
        )
        .await,
        "an active till of their branch",
    );
    refused(
        run(
            &mut conn,
            1,
            &format!("{change} mode = 'menu', version = 2"),
        )
        .await,
        "violates check constraint",
    );
    refused(
        run(
            &mut conn,
            1,
            &format!("{change} mode = 'off', till_id = NULL"),
        )
        .await,
        "moves its version by one",
    );
    run(
        &mut conn,
        1,
        &format!("{change} mode = 'off', till_id = NULL, version = 2"),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v32_a_table_has_one_working_code_and_a_revoked_one_never_works_again() {
    let mut conn = seed(2).await;
    let code = |n: u32, branch: &str, table: &str| {
        format!(
            "INSERT INTO retail.restaurant_table_codes (organization_id, id, branch_ref, table_id, \
               code, status, created_by_user_id, created_at) \
             VALUES ({{org}}, '{}', {branch}, {table}, lpad('{n}', 22, 'a'), 'active', {{user}}, \
               clock_timestamp())",
            id(2, 100 + n)
        )
    };
    run(&mut conn, 2, &code(1, "{branch}", "{table}"))
        .await
        .unwrap();
    refused(
        run(&mut conn, 2, &code(2, "{branch}", "{table}")).await,
        "one_per_table",
    );
    refused(
        run(&mut conn, 2, &code(3, "{branch}", "{other_table}")).await,
        "an active table of its branch",
    );
    run(&mut conn, 2, &code(4, "{branch}", "NULL"))
        .await
        .unwrap();
    refused(
        run(&mut conn, 2, &code(5, "{branch}", "NULL")).await,
        "one_menu_per_branch",
    );
    run(
        &mut conn,
        2,
        "UPDATE retail.restaurant_table_codes SET status = 'revoked', revoked_at = clock_timestamp(), \
           revoked_by_user_id = {user} WHERE table_id = {table}",
    )
    .await
    .unwrap();
    refused(
        run(
            &mut conn,
            2,
            "UPDATE retail.restaurant_table_codes SET status = 'active', revoked_at = NULL, \
               revoked_by_user_id = NULL WHERE table_id = {table}",
        )
        .await,
        "a revoked code never changes",
    );
    run(&mut conn, 2, &code(6, "{branch}", "{table}"))
        .await
        .unwrap();
}

#[tokio::test]
async fn r8_a_code_and_a_token_each_find_only_their_own_row() {
    let mut ours = waiting(3).await;
    for (n, code) in [(1, "a"), (2, "b")] {
        run(
            &mut ours,
            3,
            &format!(
                "INSERT INTO retail.restaurant_table_codes (organization_id, id, branch_ref, \
                   table_id, code, status, created_by_user_id, created_at) \
                 VALUES ({{org}}, '{}', {{branch}}, {}, repeat('{code}', 22), 'active', {{user}}, \
                   clock_timestamp())",
                id(3, 100 + n),
                if n == 1 { "{table}" } else { "NULL" },
            ),
        )
        .await
        .unwrap();
    }
    run(
        &mut ours,
        3,
        "INSERT INTO retail.restaurant_guest_phones VALUES \
           ({org}, {phone2}, {sitting}, sha256('another'), clock_timestamp())",
    )
    .await
    .unwrap();

    // No organization, as when a guest's request arrives.
    for (setting, value, table) in [
        ("", "", ""),
        ("app.guest_code", "a".repeat(22).as_str(), "codes"),
        ("app.guest_token_hash", "", "phones"),
    ] {
        let mut conn = superuser().await;
        for sql in [
            "SET SESSION AUTHORIZATION scanpay_app",
            "SET ROLE retail_producer",
        ] {
            conn.execute(sqlx::raw_sql(sql)).await.unwrap();
        }
        if !setting.is_empty() {
            sqlx::query(
                "SELECT set_config($1, CASE WHEN $2 = '' THEN \
                   encode(sha256($3::text::bytea), 'hex') ELSE $2 END, false)",
            )
            .bind(setting)
            .bind(value)
            .bind(id(3, PHONE))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        let (codes, phones, sittings, orders): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM retail.restaurant_table_codes), \
                    (SELECT count(*) FROM retail.restaurant_guest_phones), \
                    (SELECT count(*) FROM retail.restaurant_sittings), \
                    (SELECT count(*) FROM retail.restaurant_guest_orders)",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            (codes, phones, sittings, orders),
            (
                i64::from(table == "codes"),
                i64::from(table == "phones"),
                0,
                0
            ),
            "{setting}"
        );
    }

    let mut theirs = producer(4).await;
    for table in [
        "restaurant_guest_settings",
        "restaurant_table_codes",
        "restaurant_sittings",
        "restaurant_guest_phones",
        "restaurant_guest_orders",
        "restaurant_guest_order_lines",
    ] {
        let count = |conn| async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM retail.{table}"
            )))
            .fetch_one(conn)
            .await
            .unwrap()
        };
        assert!(count(&mut ours).await > 0, "{table} has rows to hide");
        assert_eq!(count(&mut theirs).await, 0, "{table}");
    }
}

#[tokio::test]
async fn v5_an_orders_table_is_in_its_tills_branch() {
    let mut conn = seed(5).await;
    let order = |table: &str| {
        format!(
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, table_id, \
               call_number, created_by_user_id, status, created_at, version) \
             VALUES ({{order}}, {{org}}, {{session}}, {table}, 1, {{user}}, 'open', \
               clock_timestamp(), 1)"
        )
    };
    refused(
        run(&mut conn, 5, &order("{other_table}")).await,
        "table is in its till's branch",
    );
    run(&mut conn, 5, &order("{table}")).await.unwrap();
}

#[tokio::test]
async fn v32_a_table_has_one_sitting_on_the_till_that_takes_orders() {
    let mut conn = seed(6).await;
    refused(
        run(
            &mut conn,
            6,
            &NEW_SITTING.replace("{table}", "{other_table}"),
        )
        .await,
        "a sitting is at an active table",
    );
    refused(
        run(
            &mut conn,
            6,
            &NEW_SITTING.replace("{session}", "{other_session}"),
        )
        .await,
        "a sitting is at an active table",
    );
    run(&mut conn, 6, NEW_SITTING).await.unwrap();
    refused(
        run(
            &mut conn,
            6,
            &NEW_SITTING.replace("{sitting}", "{sitting2}"),
        )
        .await,
        "one_live_per_table",
    );
    // Counting the drawer stops new ones.
    let mut counting = seed(7).await;
    run(
        &mut superuser().await,
        7,
        "ALTER TABLE retail.till_sessions DISABLE TRIGGER USER; \
         UPDATE retail.till_sessions SET state = 'counting' WHERE id = {session}; \
         ALTER TABLE retail.till_sessions ENABLE TRIGGER USER",
    )
    .await
    .unwrap();
    refused(
        run(&mut counting, 7, NEW_SITTING).await,
        "a sitting is at an active table",
    );
}

#[tokio::test]
async fn v32_a_guest_order_is_whole_and_one_waits_for_each_phone() {
    let mut conn = seed(8).await;
    refused(
        together(&mut conn, 8, &[NEW_SITTING, NEW_PHONE, NEW_GUEST_ORDER]).await,
        "has the lines it says",
    );
    let mut conn2 = waiting(9).await;
    refused(
        run(
            &mut conn2,
            9,
            &NEW_GUEST_ORDER.replace("{guest_order}", "{guest_order2}"),
        )
        .await,
        "one_waiting_per_phone",
    );
    refused(
        run(
            &mut conn2,
            9,
            "UPDATE retail.restaurant_sittings SET state = 'closed', closed_at = clock_timestamp(), \
               closed_by_user_id = {user}, close_reason = 'left', version = 2",
        )
        .await,
        "no order waiting",
    );
    refused(
        run(
            &mut conn2,
            9,
            "UPDATE retail.restaurant_guest_orders SET state = 'accepted', version = 2, \
               decided_by_user_id = {user}, decided_at = clock_timestamp()",
        )
        .await,
        "from a confirmed phone",
    );
}

#[tokio::test]
async fn v32_an_accepted_order_reaches_the_table_and_the_kitchen_whole_or_not_at_all() {
    let mut conn = waiting(10).await;
    for left_out in [vec![4, 5], vec![5]] {
        let some: Vec<&str> = (0..6)
            .filter(|n| !left_out.contains(n))
            .map(|n| CONFIRM[n])
            .collect();
        refused(
            together(&mut conn, 10, &some).await,
            "accepted whole, with its kitchen ticket",
        );
    }
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.restaurant_guest_orders WHERE state = 'waiting'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(waiting, 1, "nothing of a half-done confirmation stays");
    let mut all = CONFIRM.to_vec();
    all.push(TICKET_LINE);
    together(&mut conn, 10, &all).await.unwrap();
    refused(
        run(
            &mut conn,
            10,
            "UPDATE retail.restaurant_guest_orders SET state = 'refused', refuse_reason = 'No', \
               version = version + 1",
        )
        .await,
        "decided once",
    );
}

#[tokio::test]
async fn v32_a_line_names_staff_or_a_guest_and_each_guest_line_lands_once() {
    let mut conn = confirmed(11).await;
    let line = |recorder: &str, guest: &str, quantity: u8| {
        format!(
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, guest_order_id, guest_line_no, recorded_at) \
             VALUES ({{org}}, {{order}}, 2, 2, 'add', {{dish}}, 'Nshima', 1500, {quantity}, \
               {recorder}, {guest}, clock_timestamp())"
        )
    };
    refused(
        run(&mut conn, 11, &line("NULL", "NULL, NULL", 1)).await,
        "one_recorder",
    );
    refused(
        run(&mut conn, 11, &line("{user}", "{guest_order}, 1", 2)).await,
        "one_recorder",
    );
    refused(
        run(&mut conn, 11, &line("NULL", "{guest_order}, 1", 3)).await,
        "as they sent it",
    );
    refused(
        run(&mut conn, 11, &line("NULL", "{guest_order}, 1", 2)).await,
        "guest_line_once",
    );
    run(&mut conn, 11, &line("{user}", "NULL, NULL", 1))
        .await
        .unwrap();
}

#[tokio::test]
async fn v32_a_sitting_closes_with_its_order_and_then_takes_nothing() {
    let mut conn = confirmed(12).await;
    let close = "UPDATE retail.restaurant_sittings SET state = 'closed', \
        closed_at = clock_timestamp(), closed_by_user_id = {user}, close_reason = 'Order cancelled', \
        version = version + 1";
    refused(run(&mut conn, 12, close).await, "paid or cancelled");
    run(
        &mut conn,
        12,
        "UPDATE retail.restaurant_orders SET status = 'cancelled', cancel_reason = 'Left', \
           cancelled_by_user_id = {user}, cancelled_at = clock_timestamp(), version = version + 1",
    )
    .await
    .unwrap();
    run(&mut conn, 12, close).await.unwrap();
    refused(
        run(
            &mut conn,
            12,
            &NEW_GUEST_ORDER.replace("{guest_order}", "{guest_order2}"),
        )
        .await,
        "takes no orders",
    );
    refused(
        run(
            &mut conn,
            12,
            "INSERT INTO retail.restaurant_guest_phones VALUES \
               ({org}, {phone2}, {sitting}, sha256('late'), clock_timestamp())",
        )
        .await,
        "joins a live sitting",
    );
    refused(
        run(
            &mut conn,
            12,
            "UPDATE retail.restaurant_sittings SET state = 'open', version = version + 1",
        )
        .await,
        "cannot move",
    );
    run(
        &mut conn,
        12,
        &NEW_SITTING.replace("{sitting}", "{sitting2}"),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v32_a_blocked_phone_orders_nothing_more() {
    let mut conn = confirmed(13).await;
    run(
        &mut conn,
        13,
        "UPDATE retail.restaurant_guest_phones SET blocked_at = clock_timestamp(), \
           blocked_by_user_id = {user}",
    )
    .await
    .unwrap();
    refused(
        run(
            &mut conn,
            13,
            &NEW_GUEST_ORDER.replace("{guest_order}", "{guest_order2}"),
        )
        .await,
        "takes no orders",
    );
}

/// The guest-ordering migration, on a database that already has an order at
/// the kitchen: nothing a shop uses changes, staff's records pass the new
/// checks, and the order goes on.
#[tokio::test]
async fn v32_the_guest_migration_leaves_running_orders_as_they_were() {
    let options =
        common::database_before("scanpay_restaurant_guests_upgrade_test", 20_270_104_000_007).await;
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    let o = 90;
    for sql in [
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
           next_receipt_seq, created_by_user_id, created_at, version) \
         VALUES ({till}, {org}, {branch}, 'T01', 'Till', 'active', 1, {user}, \
           clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, version) \
         VALUES ({session}, {org}, {till}, {till}, {till}, {user}, 'ZMW', 0, 'open', \
           clock_timestamp(), 1)",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ({dish}, {org}, 'Steak', true, 10000, 'ZMW', {user}, clock_timestamp(), \
           clock_timestamp(), 1)",
        "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, table_id, \
           call_number, created_by_user_id, status, created_at, version) \
         VALUES ({order}, {org}, {session}, NULL, 1, {user}, 'open', clock_timestamp(), 1)",
        "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
           action, product_ref, product_name, unit_price_minor, quantity, recorded_by_user_id, \
           recorded_at) \
         VALUES ({org}, {order}, 1, 1, 'add', {dish}, 'Steak', 10000, 2, {user}, \
           clock_timestamp())",
    ] {
        run(&mut conn, o, sql).await.unwrap();
    }
    let before = common::shop_tables(&mut conn).await;
    conn.close().await.unwrap();
    common::migrate_to(&options, 20_270_104_000_007).await;

    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    assert_eq!(
        common::shop_tables(&mut conn).await,
        before,
        "no table a shop uses changed in shape or in rows"
    );
    run(
        &mut conn,
        o,
        "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
           action, product_ref, product_name, unit_price_minor, quantity, recorded_by_user_id, \
           recorded_at) \
         VALUES ({org}, {order}, 2, 1, 'set_quantity', {dish}, 'Steak', 10000, 3, {user}, \
           clock_timestamp())",
    )
    .await
    .unwrap();
    let by_staff: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.restaurant_order_lines \
         WHERE recorded_by_user_id IS NOT NULL AND guest_order_id IS NULL",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(by_staff, 2);
}
