//! Restaurant kitchen tickets (04 §8.4; V5, decided 26 Dec 2026; the ticket
//! rules chosen by Mwapsam 27 Dec 2026), against real PostgreSQL with the
//! real roles. A ticket reports what changed on an order since the last one,
//! numbered per order and fed per branch in order; each ticket line reports
//! the line's latest record against what the kitchen last had; a ticket
//! leaves nothing unsent; and a sent line is cut only with a reason. The
//! commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_kitchen_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_kitchen_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a3-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const ORDER: u32 = 10;
const TICKET_1: u32 = 20;
const TICKET_2: u32 = 21;
const BRANCH: u32 = 30;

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
/// too. Binds: $1 organization, $2 till (also the user), $3 session,
/// $4 product, $5 order, $6 ticket 1, $7 ticket 2, $8 branch.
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
            .bind(id(o, TICKET_1))
            .bind(id(o, TICKET_2))
            .bind(id(o, BRANCH))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

async fn as_producer(o: u32, statements: &[&'static str]) -> Result<(), sqlx::Error> {
    run(&mut producer(&org(o)).await, o, statements).await
}

/// Organization `o` with a till in branch $8, an open session, a K50
/// burger, and an open order whose line 1 (record 1) is two burgers.
async fn seed(o: u32) {
    run(
        &mut superuser().await,
        o,
        &[
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($2::uuid, $1::uuid, $8::uuid, 'T04', 'Till', 'active', 1, \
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
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($5::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $5::uuid, 1, 1, 'add', $4::uuid, 'Burger', 5000, 2, $2::uuid, \
               clock_timestamp())",
        ],
    )
    .await
    .unwrap();
}

/// A ticket: id, ticket number, branch and feed number.
macro_rules! ticket {
    ($id:literal, $no:literal, $branch:literal, $feed:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
               ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, device_ref, \
               cashier_session_ref, sent_at) \
             VALUES ($1::uuid, ",
            $id,
            ", $5::uuid, ",
            $no,
            ", ",
            $branch,
            ", ",
            $feed,
            ", $3::uuid, $2::uuid, NULL, NULL, clock_timestamp())"
        )
    };
}

/// A ticket line: ticket, line number, change, record, quantity and the
/// quantity the kitchen had.
macro_rules! ticket_line {
    ($ticket:literal, $line:literal, $change:literal, $seq:literal, $quantity:literal, $previous:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_kitchen_ticket_lines (organization_id, ticket_id, \
               order_id, line_no, change, seq, quantity, previous_quantity) \
             VALUES ($1::uuid, ",
            $ticket,
            ", $5::uuid, ",
            $line,
            ", '",
            $change,
            "', ",
            $seq,
            ", ",
            $quantity,
            ", ",
            $previous,
            ")"
        )
    };
}

/// A record of line `$line` at `$seq`: an action, a quantity and a reason.
macro_rules! record {
    ($seq:literal, $line:literal, $action:literal, $quantity:literal, $reason:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, reason, \
               recorded_by_user_id, recorded_at) \
             VALUES ($1::uuid, $5::uuid, ",
            $seq,
            ", ",
            $line,
            ", '",
            $action,
            "', $4::uuid, 'Burger', 5000, ",
            $quantity,
            ", ",
            $reason,
            ", $2::uuid, clock_timestamp())"
        )
    };
}

const FIRST: &str = ticket!("$6::uuid", "1", "$8::uuid", "1");
const FIRST_LINE_1: &str = ticket_line!("$6::uuid", "1", "new", "1", "2", "NULL");
const SECOND: &str = ticket!("$7::uuid", "2", "$8::uuid", "2");

fn refused(result: Result<(), sqlx::Error>, why: &str) {
    assert!(result.is_err(), "{why}");
}

#[tokio::test]
async fn v5_a_ticket_reports_new_then_changed_and_removed_lines() {
    seed(1).await;
    as_producer(1, &[FIRST, FIRST_LINE_1]).await.unwrap();
    as_producer(
        1,
        &[
            record!("2", "1", "set_quantity", "3", "NULL"),
            record!("3", "2", "add", "1", "NULL"),
            SECOND,
            ticket_line!("$7::uuid", "1", "changed", "2", "3", "2"),
            ticket_line!("$7::uuid", "2", "new", "3", "1", "NULL"),
        ],
    )
    .await
    .unwrap();
    // Removed after it was sent: reported once, with a reason for the cut.
    as_producer(
        1,
        &[
            record!("4", "2", "remove", "NULL", "'customer changed mind'"),
            "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
               ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, sent_at) \
             VALUES ($1::uuid, '0193b3a3-0001-7000-8000-000000000099', $5::uuid, 3, $8::uuid, \
               3, $3::uuid, $2::uuid, clock_timestamp())",
            "INSERT INTO retail.restaurant_kitchen_ticket_lines (organization_id, ticket_id, \
               order_id, line_no, change, seq, quantity, previous_quantity) \
             VALUES ($1::uuid, '0193b3a3-0001-7000-8000-000000000099', $5::uuid, 2, 'removed', \
               4, NULL, 1)",
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_tickets_are_numbered_per_order_and_fed_per_branch_in_order() {
    seed(2).await;
    refused(
        as_producer(
            2,
            &[
                ticket!("$6::uuid", "2", "$8::uuid", "1"),
                ticket_line!("$6::uuid", "1", "new", "1", "2", "NULL"),
            ],
        )
        .await,
        "the first ticket is number 1",
    );
    refused(
        as_producer(
            2,
            &[
                ticket!("$6::uuid", "1", "$8::uuid", "2"),
                ticket_line!("$6::uuid", "1", "new", "1", "2", "NULL"),
            ],
        )
        .await,
        "the branch's first ticket is feed number 1",
    );
    refused(
        as_producer(
            2,
            &[
                ticket!("$6::uuid", "1", "gen_random_uuid()", "1"),
                ticket_line!("$6::uuid", "1", "new", "1", "2", "NULL"),
            ],
        )
        .await,
        "a ticket is in its order's branch",
    );
    as_producer(2, &[FIRST, FIRST_LINE_1]).await.unwrap();
}

#[tokio::test]
async fn v5_a_cancelled_order_takes_no_ticket() {
    seed(3).await;
    run(
        &mut superuser().await,
        3,
        &[
            "UPDATE retail.restaurant_orders SET status = 'cancelled', cancel_reason = 'gone', \
             cancelled_by_user_id = $2::uuid, cancelled_at = clock_timestamp(), \
             version = version + 1 WHERE id = $5::uuid",
        ],
    )
    .await
    .unwrap();
    refused(
        as_producer(3, &[FIRST, FIRST_LINE_1]).await,
        "a cancelled order is never sent",
    );
}

#[tokio::test]
async fn v5_a_ticket_line_reports_the_line_as_it_stands_against_what_was_sent() {
    seed(4).await;
    for (line, why) in [
        (
            ticket_line!("$6::uuid", "1", "changed", "1", "2", "NULL"),
            "a line never sent is new",
        ),
        (
            ticket_line!("$6::uuid", "1", "new", "1", "3", "NULL"),
            "the quantity is the record's",
        ),
        (
            ticket_line!("$6::uuid", "1", "removed", "1", "NULL", "NULL"),
            "a live line is not removed",
        ),
    ] {
        refused(as_producer(4, &[FIRST, line]).await, why);
    }
    refused(
        as_producer(
            4,
            &[
                record!("2", "1", "set_quantity", "3", "NULL"),
                FIRST,
                ticket_line!("$6::uuid", "1", "new", "1", "2", "NULL"),
            ],
        )
        .await,
        "a ticket line reports the line's latest record",
    );
    as_producer(4, &[FIRST, FIRST_LINE_1]).await.unwrap();
    refused(
        as_producer(
            4,
            &[
                record!("2", "1", "set_quantity", "3", "NULL"),
                SECOND,
                ticket_line!("$7::uuid", "1", "changed", "2", "3", "1"),
            ],
        )
        .await,
        "the previous quantity is what the kitchen had",
    );
}

#[tokio::test]
async fn v5_a_ticket_has_lines_and_leaves_nothing_unsent() {
    seed(5).await;
    refused(as_producer(5, &[FIRST]).await, "a ticket has a line");
    refused(
        as_producer(
            5,
            &[record!("2", "2", "add", "1", "NULL"), FIRST, FIRST_LINE_1],
        )
        .await,
        "a ticket leaves no change unsent",
    );
    // A line removed before it was ever sent is not owed to the kitchen.
    as_producer(
        5,
        &[
            record!("2", "2", "add", "1", "NULL"),
            record!("3", "2", "remove", "NULL", "NULL"),
            FIRST,
            FIRST_LINE_1,
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_cutting_a_sent_line_needs_a_reason() {
    seed(6).await;
    // Unsent: cut freely.
    as_producer(6, &[record!("2", "1", "set_quantity", "1", "NULL")])
        .await
        .unwrap();
    as_producer(
        6,
        &[
            FIRST,
            ticket_line!("$6::uuid", "1", "new", "2", "1", "NULL"),
        ],
    )
    .await
    .unwrap();
    refused(
        as_producer(6, &[record!("3", "1", "remove", "NULL", "NULL")]).await,
        "removing a sent line needs a reason",
    );
    // Raised, then lowered back to what the kitchen has: no cut.
    as_producer(
        6,
        &[
            record!("3", "1", "set_quantity", "4", "NULL"),
            record!("4", "1", "set_quantity", "1", "NULL"),
        ],
    )
    .await
    .unwrap();
    refused(
        as_producer(6, &[record!("5", "1", "remove", "NULL", "'   '")]).await,
        "a reason is trimmed, not blank",
    );
    as_producer(6, &[record!("5", "1", "remove", "NULL", "'wrong table'")])
        .await
        .unwrap();
}

#[tokio::test]
async fn v5_a_cut_below_the_kitchens_quantity_without_a_reason_is_refused() {
    seed(7).await;
    as_producer(7, &[FIRST, FIRST_LINE_1]).await.unwrap();
    refused(
        as_producer(7, &[record!("2", "1", "set_quantity", "1", "NULL")]).await,
        "lowering a sent line below what was sent needs a reason",
    );
    as_producer(
        7,
        &[record!("2", "1", "set_quantity", "1", "'one sent back'")],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_tickets_are_only_ever_added() {
    seed(8).await;
    as_producer(8, &[FIRST, FIRST_LINE_1]).await.unwrap();
    for statement in [
        "UPDATE retail.restaurant_kitchen_tickets SET feed_no = 9 WHERE id = $6::uuid",
        "DELETE FROM retail.restaurant_kitchen_tickets WHERE id = $6::uuid",
        "UPDATE retail.restaurant_kitchen_ticket_lines SET quantity = 9 WHERE ticket_id = $6::uuid",
        "DELETE FROM retail.restaurant_kitchen_ticket_lines WHERE ticket_id = $6::uuid",
    ] {
        let mut conn = producer(&org(8)).await;
        let result = sqlx::query(statement)
            .bind(org(8))
            .bind(id(8, TILL))
            .bind(id(8, SESSION))
            .bind(id(8, PRODUCT))
            .bind(id(8, ORDER))
            .bind(id(8, TICKET_1))
            .execute(&mut conn)
            .await;
        let err = result.expect_err(statement);
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn v5_another_organization_sees_no_ticket() {
    seed(9).await;
    as_producer(9, &[FIRST, FIRST_LINE_1]).await.unwrap();
    let mut conn = producer(&org(99)).await;
    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.restaurant_kitchen_tickets) \
              + (SELECT count(*) FROM retail.restaurant_kitchen_ticket_lines)",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(seen, 0);
}

// V5 (decided by Mwapsam 27 Dec 2026): cancelling an order the kitchen has
// seen sends one last ticket, marked `cancel` with the reason, removing every
// line the kitchen has against what it had.

/// A cancel ticket: id, ticket number, feed number and the reason (SQL).
macro_rules! cancel_ticket {
    ($id:literal, $no:literal, $feed:literal, $reason:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
               ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, device_ref, \
               cashier_session_ref, sent_at, kind, cancel_reason) \
             VALUES ($1::uuid, ",
            $id,
            ", $5::uuid, ",
            $no,
            ", $8::uuid, ",
            $feed,
            ", $3::uuid, $2::uuid, NULL, NULL, clock_timestamp(), 'cancel', ",
            $reason,
            ")"
        )
    };
}

const CANCELLED: &str = "UPDATE retail.restaurant_orders SET status = 'cancelled', \
       cancel_reason = 'guest left', cancelled_by_user_id = $2::uuid, \
       cancelled_at = clock_timestamp(), version = version + 1 \
     WHERE id = $5::uuid";
const CANCEL: &str = cancel_ticket!("$7::uuid", "2", "2", "'guest left'");
const CANCEL_LINE_1: &str = ticket_line!("$7::uuid", "1", "removed", "1", "NULL", "2");

#[tokio::test]
async fn v5_a_cancelled_order_sends_one_cancel_ticket_removing_what_the_kitchen_has() {
    seed(10).await;
    as_producer(10, &[FIRST, FIRST_LINE_1]).await.unwrap();
    as_producer(10, &[CANCELLED, CANCEL, CANCEL_LINE_1])
        .await
        .unwrap();
    refused(
        as_producer(
            10,
            &[
                cancel_ticket!("gen_random_uuid()", "3", "3", "'again'"),
                ticket_line!("$7::uuid", "1", "removed", "1", "NULL", "2"),
            ],
        )
        .await,
        "an order has one cancel ticket",
    );
    let kinds: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, cancel_reason FROM retail.restaurant_kitchen_tickets \
         WHERE organization_id = $1::uuid ORDER BY ticket_no",
    )
    .bind(org(10))
    .fetch_all(&mut producer(&org(10)).await)
    .await
    .unwrap();
    assert_eq!(
        kinds,
        vec![
            ("send".to_owned(), None),
            ("cancel".to_owned(), Some("guest left".to_owned()))
        ]
    );
}

#[tokio::test]
async fn v5_a_cancel_ticket_is_only_for_a_cancelled_order() {
    seed(11).await;
    as_producer(11, &[FIRST, FIRST_LINE_1]).await.unwrap();
    refused(
        as_producer(11, &[CANCEL, CANCEL_LINE_1]).await,
        "an open order is not cancelled to the kitchen",
    );
}

#[tokio::test]
async fn v5_a_cancel_ticket_lists_every_line_the_kitchen_has() {
    seed(12).await;
    as_producer(
        12,
        &[
            record!("2", "2", "add", "1", "NULL"),
            FIRST,
            FIRST_LINE_1,
            ticket_line!("$6::uuid", "2", "new", "2", "1", "NULL"),
        ],
    )
    .await
    .unwrap();
    refused(
        as_producer(12, &[CANCELLED, CANCEL, CANCEL_LINE_1]).await,
        "line 2 is still in the kitchen",
    );
    refused(
        as_producer(12, &[CANCELLED, CANCEL]).await,
        "a cancel ticket has a line",
    );
    as_producer(
        12,
        &[
            CANCELLED,
            CANCEL,
            CANCEL_LINE_1,
            ticket_line!("$7::uuid", "2", "removed", "2", "NULL", "1"),
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_a_cancel_ticket_reports_each_line_removed_against_what_the_kitchen_had() {
    seed(13).await;
    as_producer(13, &[FIRST, FIRST_LINE_1]).await.unwrap();
    as_producer(
        13,
        &[
            record!("2", "1", "set_quantity", "3", "NULL"),
            record!("3", "2", "add", "1", "NULL"),
        ],
    )
    .await
    .unwrap();
    for (line, why) in [
        (
            ticket_line!("$7::uuid", "1", "removed", "1", "NULL", "2"),
            "a cancel line is at the line's latest record",
        ),
        (
            ticket_line!("$7::uuid", "1", "changed", "2", "3", "2"),
            "a cancel line is removed",
        ),
        (
            ticket_line!("$7::uuid", "1", "removed", "2", "NULL", "3"),
            "against what the kitchen had",
        ),
    ] {
        refused(as_producer(13, &[CANCELLED, CANCEL, line]).await, why);
    }
    refused(
        as_producer(
            13,
            &[
                CANCELLED,
                CANCEL,
                ticket_line!("$7::uuid", "1", "removed", "2", "NULL", "2"),
                ticket_line!("$7::uuid", "2", "removed", "3", "NULL", "1"),
            ],
        )
        .await,
        "line 2 never reached the kitchen",
    );
    as_producer(
        13,
        &[
            CANCELLED,
            CANCEL,
            ticket_line!("$7::uuid", "1", "removed", "2", "NULL", "2"),
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_a_cancel_ticket_says_why_and_a_send_ticket_doesnt() {
    seed(14).await;
    as_producer(14, &[FIRST, FIRST_LINE_1]).await.unwrap();
    for (ticket, why) in [
        (
            cancel_ticket!("$7::uuid", "2", "2", "NULL"),
            "a cancel ticket has a reason",
        ),
        (
            cancel_ticket!("$7::uuid", "2", "2", "' padded '"),
            "a reason is trimmed",
        ),
    ] {
        refused(
            as_producer(14, &[CANCELLED, ticket, CANCEL_LINE_1]).await,
            why,
        );
    }
    refused(
        as_producer(
            14,
            &[
                record!("2", "1", "set_quantity", "3", "NULL"),
                "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
                   ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, sent_at, \
                   kind, cancel_reason) \
                 VALUES ($1::uuid, $7::uuid, $5::uuid, 2, $8::uuid, 2, $3::uuid, $2::uuid, \
                   clock_timestamp(), 'send', 'why')",
                ticket_line!("$7::uuid", "1", "changed", "2", "3", "2"),
            ],
        )
        .await,
        "a send ticket has no cancel reason",
    );
    refused(
        as_producer(
            14,
            &[
                record!("2", "1", "set_quantity", "3", "NULL"),
                "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
                   ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, sent_at, \
                   kind) \
                 VALUES ($1::uuid, $7::uuid, $5::uuid, 2, $8::uuid, 2, $3::uuid, $2::uuid, \
                   clock_timestamp(), 'other')",
                ticket_line!("$7::uuid", "1", "changed", "2", "3", "2"),
            ],
        )
        .await,
        "a ticket is a send or a cancel",
    );
}
