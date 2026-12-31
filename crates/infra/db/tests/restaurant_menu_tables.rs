//! The Restaurant menu (04 §8.4; V33 and the menu design, approved by Mwapsam
//! 31 Dec 2026), against real PostgreSQL with the real roles. A dish is still
//! a product; beside it stand its group, whether the kitchen or the bar makes
//! it, the questions a waiter must ask, and the days it is off. A line keeps
//! the answers as they were, a bill freezes them, and a ticket line says who
//! makes the dish.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_restaurant_menu_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_restaurant_menu_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a4-{o:04x}-7000-8000-{n:012x}")
}

async fn producer(o: u32) -> PgConnection {
    let mut conn = superuser().await;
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

/// Runs `statements` in one transaction, so the checks made at commit run
/// too. Binds: $1 organization, $2 till (also the user), $3 session,
/// $4 the steak, $5 order, $6 group, $7 the question "How cooked?",
/// $8 "Medium" (K0), $9 "Extra thick" (+K20), $10 branch, $11 bill,
/// $12 and $13 tickets, $14 a second question, $15 its option.
async fn run(
    conn: &mut PgConnection,
    o: u32,
    statements: &[&'static str],
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    for &statement in statements {
        let mut query = sqlx::query(statement);
        for n in 0..15 {
            query = query.bind(id(o, n));
        }
        query.execute(&mut *tx).await?;
    }
    tx.commit().await
}

async fn ok(o: u32, statements: &[&'static str]) {
    run(&mut producer(o).await, o, statements)
        .await
        .unwrap_or_else(|e| panic!("{statements:#?}: {e}"));
}

/// Refused, and by the rule whose message (or constraint) has `why` in it.
async fn refused(o: u32, why: &str, statements: &[&'static str]) {
    let error = run(&mut producer(o).await, o, statements)
        .await
        .expect_err(why)
        .to_string();
    assert!(error.contains(why), "expected {why:?}, got: {error}");
}

const GROUP: &str = "INSERT INTO retail.restaurant_menu_groups (id, organization_id, name, \
       position, status, created_by_user_id, created_at, version) \
     VALUES ($6::uuid, $1::uuid, 'Grill', 1, 'active', $2::uuid, clock_timestamp(), 1)";
const RETIRE_GROUP: &str = "UPDATE retail.restaurant_menu_groups SET status = 'retired', \
       retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
     WHERE id = $6::uuid";
const ITEM: &str = "INSERT INTO retail.restaurant_menu_items (organization_id, product_ref, \
       group_id, station, position, updated_by_user_id, updated_at, version) \
     VALUES ($1::uuid, $4::uuid, $6::uuid, 'kitchen', 1, $2::uuid, clock_timestamp(), 1)";
const TO_THE_BAR: &str = "UPDATE retail.restaurant_menu_items SET station = 'bar', \
     version = version + 1 WHERE product_ref = $4::uuid";
const CHOICE: &str = "INSERT INTO retail.restaurant_choices (id, organization_id, name, status, \
       created_by_user_id, created_at, version) \
     VALUES ($7::uuid, $1::uuid, 'How cooked?', 'active', $2::uuid, clock_timestamp(), 1)";
const OPTIONS: &str = "INSERT INTO retail.restaurant_choice_options (id, organization_id, \
       choice_id, name, price_change_minor, currency, position, status, created_by_user_id, \
       created_at, version) \
     VALUES ($8::uuid, $1::uuid, $7::uuid, 'Medium', 0, 'ZMW', 1, 'active', $2::uuid, \
               clock_timestamp(), 1), \
            ($9::uuid, $1::uuid, $7::uuid, 'Extra thick', 2000, 'ZMW', 2, 'active', $2::uuid, \
               clock_timestamp(), 1)";
const SECOND_CHOICE: &str = "INSERT INTO retail.restaurant_choices (id, organization_id, name, \
       status, created_by_user_id, created_at, version) \
     VALUES ($14::uuid, $1::uuid, 'Which side?', 'active', $2::uuid, clock_timestamp(), 1)";
const SECOND_OPTION: &str = "INSERT INTO retail.restaurant_choice_options (id, organization_id, \
       choice_id, name, price_change_minor, currency, position, status, created_by_user_id, \
       created_at, version) \
     VALUES ($15::uuid, $1::uuid, $14::uuid, 'Chips', 0, 'ZMW', 1, 'active', $2::uuid, \
               clock_timestamp(), 1)";
const ASK: &str = "INSERT INTO retail.restaurant_menu_item_choices (organization_id, \
       product_ref, choice_id, position) VALUES ($1::uuid, $4::uuid, $7::uuid, 1)";
const STOP_ASKING: &str = "DELETE FROM retail.restaurant_menu_item_choices \
     WHERE product_ref = $4::uuid AND choice_id = $7::uuid";
const RETIRE_CHOICE: &str = "UPDATE retail.restaurant_choices SET status = 'retired', \
       retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
     WHERE id = $7::uuid";
const RETIRE_THICK: &str = "UPDATE retail.restaurant_choice_options SET status = 'retired', \
       retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), version = version + 1 \
     WHERE id = $9::uuid";

/// Organization `o` with a till, an open session, a K100 steak and an open
/// order with no line.
async fn seed(o: u32) {
    run(
        &mut superuser().await,
        o,
        &[
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($2::uuid, $1::uuid, $10::uuid, 'T05', 'Till', 'active', 1, $2::uuid, \
               clock_timestamp(), 1)",
            "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
               cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
               version) \
             VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, \
               'open', clock_timestamp(), 1)",
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($4::uuid, $1::uuid, 'Steak', true, 10000, 'ZMW', $2::uuid, \
               clock_timestamp(), clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($5::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
        ],
    )
    .await
    .unwrap();
}

/// As `seed`, and the steak is on the menu and asks how it is cooked.
async fn seed_asking(o: u32) {
    seed(o).await;
    ok(o, &[GROUP, ITEM, CHOICE, OPTIONS, ASK]).await;
}

/// Record `$seq` of line 1: the steak, `$quantity` of it.
macro_rules! record {
    ($seq:literal, $action:literal, $quantity:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, line_no, \
               action, product_ref, product_name, unit_price_minor, quantity, \
               recorded_by_user_id, recorded_at, reason) \
             VALUES ($1::uuid, $5::uuid, ",
            $seq,
            ", 1, '",
            $action,
            "', $4::uuid, 'Steak', 10000, ",
            $quantity,
            ", $2::uuid, clock_timestamp(), 'Asked for')"
        )
    };
}

/// An answer to "How cooked?" on record `$seq`.
macro_rules! answer {
    ($seq:literal, $option:literal, $name:literal, $change:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_order_line_choices (organization_id, order_id, seq, \
               position, choice_ref, option_ref, choice_name, option_name, price_change_minor) \
             VALUES ($1::uuid, $5::uuid, ",
            $seq,
            ", 1, $7::uuid, ",
            $option,
            ", 'How cooked?', '",
            $name,
            "', ",
            $change,
            ")"
        )
    };
}

const ADD: &str = record!("1", "add", "2");
const MEDIUM: &str = answer!("1", "$8::uuid", "Medium", "0");
const THICK: &str = answer!("1", "$9::uuid", "Extra thick", "2000");

// --------------------------------------------------------------------------
// The menu itself.
// --------------------------------------------------------------------------

#[tokio::test]
async fn v33_a_group_name_is_used_once_while_active_and_retired_is_final() {
    seed(1).await;
    ok(1, &[GROUP]).await;
    let again = "INSERT INTO retail.restaurant_menu_groups (id, organization_id, name, \
           position, status, created_by_user_id, created_at, version) \
         VALUES (gen_random_uuid(), $1::uuid, 'GRILL', 2, 'active', $2::uuid, \
           clock_timestamp(), 1)";
    refused(1, "restaurant_menu_groups_active_name", &[again]).await;
    let long = "INSERT INTO retail.restaurant_menu_groups (id, organization_id, name, \
           position, status, created_by_user_id, created_at, version) \
         VALUES (gen_random_uuid(), $1::uuid, repeat('x', 41), 2, 'active', $2::uuid, \
           clock_timestamp(), 1)";
    refused(1, "check constraint", &[long]).await;
    ok(
        1,
        &[
            "UPDATE retail.restaurant_menu_groups SET name = 'From the grill', position = 3, \
             version = version + 1 WHERE id = $6::uuid",
        ],
    )
    .await;
    refused(
        1,
        "moves its version by one",
        &["UPDATE retail.restaurant_menu_groups SET position = 4 WHERE id = $6::uuid"],
    )
    .await;
    ok(1, &[RETIRE_GROUP, again]).await;
    refused(
        1,
        "retired is final",
        &[
            "UPDATE retail.restaurant_menu_groups SET name = 'Back', version = version + 1 \
           WHERE id = $6::uuid",
        ],
    )
    .await;
    refused(
        1,
        "permission denied",
        &["DELETE FROM retail.restaurant_menu_groups"],
    )
    .await;
}

#[tokio::test]
async fn v33_a_dish_joins_only_an_active_group_and_keeps_its_place_when_the_group_retires() {
    seed(2).await;
    ok(2, &[GROUP, RETIRE_GROUP]).await;
    refused(2, "active group", &[ITEM]).await;
    seed(3).await;
    ok(3, &[GROUP, ITEM, RETIRE_GROUP]).await;
    // Other changes to the dish still work: its group is simply no longer shown.
    ok(3, &[TO_THE_BAR]).await;
    refused(
        3,
        "check constraint",
        &[
            "UPDATE retail.restaurant_menu_items SET station = 'patio', \
           version = version + 1 WHERE product_ref = $4::uuid",
        ],
    )
    .await;
    // No group at all is allowed: the dish shows under "Other".
    ok(
        3,
        &[
            "UPDATE retail.restaurant_menu_items SET group_id = NULL, version = version + 1 \
           WHERE product_ref = $4::uuid",
        ],
    )
    .await;
}

#[tokio::test]
async fn v33_a_question_always_has_1_to_20_answers_to_choose_from() {
    seed(4).await;
    refused(4, "1 to 20 active options", &[CHOICE]).await;
    ok(4, &[CHOICE, OPTIONS]).await;
    let more = |from_to: &'static str| from_to;
    let eighteen = more(
        "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, name, \
           price_change_minor, currency, position, status, created_by_user_id, created_at, \
           version) \
         SELECT gen_random_uuid(), $1::uuid, $7::uuid, 'Way ' || n, 0, 'ZMW', n, 'active', \
           $2::uuid, clock_timestamp(), 1 FROM generate_series(3, 20) n",
    );
    let one = more(
        "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, name, \
           price_change_minor, currency, position, status, created_by_user_id, created_at, \
           version) \
         VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'One more', 0, 'ZMW', 21, 'active', \
           $2::uuid, clock_timestamp(), 1)",
    );
    ok(4, &[eighteen]).await;
    refused(4, "1 to 20 active options", &[one]).await;
    ok(4, &[RETIRE_THICK, one]).await;
    refused(
        4,
        "1 to 20 active options",
        &[
            "UPDATE retail.restaurant_choice_options SET status = 'retired', \
             retired_by_user_id = $2::uuid, retired_at = clock_timestamp(), \
             version = version + 1 WHERE choice_id = $7::uuid AND status = 'active'",
        ],
    )
    .await;
    // Prices and names are never edited, and never lower the price.
    for statement in [
        "UPDATE retail.restaurant_choice_options SET price_change_minor = 5",
        "UPDATE retail.restaurant_choice_options SET name = 'Rare'",
        "DELETE FROM retail.restaurant_choice_options",
        "DELETE FROM retail.restaurant_choices",
    ] {
        refused(4, "permission denied", &[statement]).await;
    }
    refused(
        4,
        "check constraint",
        &[
            "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, name, \
             price_change_minor, currency, position, status, created_by_user_id, created_at, \
             version) \
           VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'Less', -1, 'ZMW', 22, 'active', \
             $2::uuid, clock_timestamp(), 1)",
        ],
    )
    .await;
}

#[tokio::test]
async fn v33_two_people_adding_the_last_answer_at_once_cannot_pass_20() {
    seed(5).await;
    ok(5, &[CHOICE, OPTIONS]).await;
    ok(
        5,
        &[
            "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, name, \
             price_change_minor, currency, position, status, created_by_user_id, created_at, \
             version) \
           SELECT gen_random_uuid(), $1::uuid, $7::uuid, 'Way ' || n, 0, 'ZMW', n, 'active', \
             $2::uuid, clock_timestamp(), 1 FROM generate_series(3, 19) n",
        ],
    )
    .await;
    let (mut a, mut b) = (producer(5).await, producer(5).await);
    let (a, b) = tokio::join!(
        run(
            &mut a,
            5,
            &[
                "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, \
                 name, price_change_minor, currency, position, status, created_by_user_id, \
                 created_at, version) \
               VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'Last A', 0, 'ZMW', 20, 'active', \
                 $2::uuid, clock_timestamp(), 1)"
            ]
        ),
        run(
            &mut b,
            5,
            &[
                "INSERT INTO retail.restaurant_choice_options (id, organization_id, choice_id, \
                 name, price_change_minor, currency, position, status, created_by_user_id, \
                 created_at, version) \
               VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'Last B', 0, 'ZMW', 20, 'active', \
                 $2::uuid, clock_timestamp(), 1)"
            ]
        )
    );
    assert!(a.is_ok() != b.is_ok(), "one of the two: {a:?} {b:?}");
}

#[tokio::test]
async fn v33_a_dish_asks_at_most_5_questions_each_once_and_only_active_ones() {
    seed(6).await;
    ok(6, &[GROUP, ITEM, CHOICE, OPTIONS, ASK]).await;
    refused(6, "duplicate key", &[ASK]).await;
    refused(
        6,
        "check constraint",
        &[
            SECOND_CHOICE,
            SECOND_OPTION,
            "INSERT INTO retail.restaurant_menu_item_choices (organization_id, product_ref, \
               choice_id, position) VALUES ($1::uuid, $4::uuid, $14::uuid, 6)",
        ],
    )
    .await;
    ok(6, &[STOP_ASKING, RETIRE_CHOICE]).await;
    refused(6, "active question", &[ASK]).await;
}

#[tokio::test]
async fn v33_a_dish_is_off_for_one_branch_and_one_lusaka_day_and_put_back_once() {
    seed(7).await;
    let off = "INSERT INTO retail.restaurant_menu_absences (id, organization_id, branch_ref, \
           product_ref, day, taken_off_by_user_id, taken_off_at) \
         SELECT gen_random_uuid(), $1::uuid, $10::uuid, $4::uuid, \
           (t AT TIME ZONE 'Africa/Lusaka')::date, $2::uuid, t FROM clock_timestamp() t";
    ok(7, &[off]).await;
    refused(7, "restaurant_menu_absences_one_running", &[off]).await;
    refused(
        7,
        "check constraint",
        &[
            "INSERT INTO retail.restaurant_menu_absences (id, organization_id, branch_ref, \
             product_ref, day, taken_off_by_user_id, taken_off_at) \
           VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $4::uuid, '2026-12-30', $2::uuid, \
             '2026-12-30T22:30:00Z')",
        ],
    )
    .await;
    let back = "UPDATE retail.restaurant_menu_absences SET ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid WHERE product_ref = $4::uuid";
    ok(7, &[back]).await;
    refused(7, "already back", &[back]).await;
    ok(7, &[off]).await;
    refused(
        7,
        "permission denied",
        &["DELETE FROM retail.restaurant_menu_absences"],
    )
    .await;
}

// --------------------------------------------------------------------------
// Answers on orders and bills.
// --------------------------------------------------------------------------

#[tokio::test]
async fn v33_a_dish_that_asks_is_not_ordered_until_it_is_answered() {
    seed_asking(8).await;
    refused(8, "every question", &[ADD]).await;
    ok(8, &[ADD, MEDIUM]).await;
    // Answers are records.
    for statement in [
        "UPDATE retail.restaurant_order_line_choices SET price_change_minor = 0",
        "DELETE FROM retail.restaurant_order_line_choices",
    ] {
        refused(8, "permission denied", &[statement]).await;
    }
    // One answer a question.
    seed_asking(9).await;
    refused(9, "duplicate key", &[ADD, MEDIUM, THICK]).await;
}

#[tokio::test]
async fn v33_an_answer_is_copied_as_the_menu_has_it() {
    seed_asking(10).await;
    ok(10, &[SECOND_CHOICE, SECOND_OPTION]).await;
    for wrong in [
        answer!("1", "$9::uuid", "Extra thick", "0"),
        answer!("1", "$9::uuid", "Medium", "2000"),
    ] {
        refused(10, "as the menu has it", &[ADD, wrong]).await;
    }
    // Another question's option, and a question this dish doesn't ask.
    refused(
        10,
        "as the menu has it",
        &[ADD, answer!("1", "$15::uuid", "Chips", "0")],
    )
    .await;
    refused(
        10,
        "as the menu has it",
        &[
            ADD,
            MEDIUM,
            "INSERT INTO retail.restaurant_order_line_choices (organization_id, order_id, seq, \
               position, choice_ref, option_ref, choice_name, option_name, price_change_minor) \
             VALUES ($1::uuid, $5::uuid, 1, 2, $14::uuid, $15::uuid, 'Which side?', 'Chips', 0)",
        ],
    )
    .await;
    ok(10, &[RETIRE_THICK]).await;
    refused(10, "as the menu has it", &[ADD, THICK]).await;
}

#[tokio::test]
async fn v33_a_line_keeps_its_answers_when_its_quantity_changes_even_if_the_menu_moved_on() {
    seed_asking(11).await;
    ok(11, &[ADD, THICK]).await;
    refused(
        11,
        "keeps its answers",
        &[record!("2", "set_quantity", "3")],
    )
    .await;
    refused(
        11,
        "keeps its answers",
        &[
            record!("2", "set_quantity", "3"),
            answer!("2", "$8::uuid", "Medium", "0"),
        ],
    )
    .await;
    ok(11, &[RETIRE_THICK, STOP_ASKING]).await;
    ok(
        11,
        &[
            record!("2", "set_quantity", "3"),
            answer!("2", "$9::uuid", "Extra thick", "2000"),
        ],
    )
    .await;
    // A removal carries none.
    refused(
        11,
        "latest live record",
        &[
            record!("3", "remove", "NULL"),
            answer!("3", "$9::uuid", "Extra thick", "2000"),
        ],
    )
    .await;
    ok(11, &[record!("3", "remove", "NULL")]).await;
}

#[tokio::test]
async fn v33_an_answer_is_changed_by_a_new_record() {
    seed_asking(12).await;
    ok(12, &[ADD, MEDIUM]).await;
    refused(12, "every question", &[record!("2", "set_choices", "2")]).await;
    ok(
        12,
        &[
            record!("2", "set_choices", "2"),
            answer!("2", "$9::uuid", "Extra thick", "2000"),
        ],
    )
    .await;
    refused(12, "latest live record", &[THICK]).await;
}

#[tokio::test]
async fn v33_a_unit_costs_its_dish_plus_extras_plus_answers_and_at_most_k1_000_000() {
    seed_asking(13).await;
    let relish = "INSERT INTO retail.restaurant_modifiers (id, organization_id, name, \
           price_change_minor, currency, status, created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, 'Relish', 500, 'ZMW', 'active', $2::uuid, \
           clock_timestamp(), 1)";
    let with_relish = "INSERT INTO retail.restaurant_order_line_modifiers (organization_id, \
           order_id, seq, position, modifier_ref, modifier_name, price_change_minor) \
         VALUES ($1::uuid, $5::uuid, 1, 1, $2::uuid, 'Relish', 500)";
    ok(13, &[relish, ADD, THICK, with_relish]).await;
    let line: (i64, i64) = sqlx::query_as(
        "SELECT unit_price_minor, base_price_minor \
         FROM retail.restaurant_order_live_lines($1::uuid, $2::uuid)",
    )
    .bind(id(13, 0))
    .bind(id(13, 4))
    .fetch_one(&mut producer(13).await)
    .await
    .unwrap();
    assert_eq!(line, (12_500, 10_000));

    // K999,980 with a K20 answer is the most; then not even K5 of relish.
    let dear = "INSERT INTO retail.restaurant_order_lines (organization_id, order_id, seq, \
           line_no, action, product_ref, product_name, unit_price_minor, quantity, \
           recorded_by_user_id, recorded_at) \
         VALUES ($1::uuid, $5::uuid, 1, 1, 'add', $4::uuid, 'Steak', 99998000, 1, $2::uuid, \
           clock_timestamp())";
    seed_asking(14).await;
    refused(14, "within K1,000,000", &[relish, dear, THICK, with_relish]).await;
    refused(14, "within K1,000,000", &[relish, dear, with_relish, THICK]).await;
    ok(14, &[dear, THICK]).await;
}

#[tokio::test]
async fn v33_a_bill_freezes_the_answers_and_charges_for_them() {
    seed_asking(15).await;
    ok(15, &[ADD, THICK]).await;
    let bill = "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
           till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
           produced_at, version) \
         VALUES ($11::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 24000, \
           $2::uuid, clock_timestamp(), 1)";
    let line = "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
           product_ref, product_name, base_price_minor, unit_price_minor, quantity, \
           line_total_minor) \
         VALUES ($1::uuid, $11::uuid, 1, $4::uuid, 'Steak', 10000, 12000, 2, 24000)";
    let frozen = "INSERT INTO retail.restaurant_bill_line_choices (organization_id, bill_id, \
           line_no, position, choice_ref, option_ref, choice_name, option_name, \
           price_change_minor) \
         VALUES ($1::uuid, $11::uuid, 1, 1, $7::uuid, $9::uuid, 'How cooked?', 'Extra thick', \
           2000)";
    let billed = "UPDATE retail.restaurant_orders SET status = 'billed', \
         version = version + 1 WHERE id = $5::uuid";
    refused(15, "base price plus", &[bill, line, billed]).await;
    ok(15, &[bill, line, frozen, billed]).await;
    refused(
        15,
        "permission denied",
        &["UPDATE retail.restaurant_bill_line_choices SET price_change_minor = 0"],
    )
    .await;
}

// --------------------------------------------------------------------------
// The kitchen and the bar.
// --------------------------------------------------------------------------

/// Ticket `$no` of the order, also number `$no` in the branch.
macro_rules! ticket {
    ($id:literal, $no:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_kitchen_tickets (organization_id, id, order_id, \
               ticket_no, branch_ref, feed_no, till_session_ref, sent_by_user_id, sent_at) \
             VALUES ($1::uuid, ",
            $id,
            ", $5::uuid, ",
            $no,
            ", $10::uuid, ",
            $no,
            ", $3::uuid, $2::uuid, clock_timestamp())"
        )
    };
}

/// Line 1 on a ticket, as an API from before this migration writes it.
macro_rules! told {
    ($ticket:literal, $change:literal, $seq:literal, $quantity:literal, $before:literal) => {
        concat!(
            "INSERT INTO retail.restaurant_kitchen_ticket_lines (organization_id, ticket_id, \
               order_id, line_no, change, seq, quantity, previous_quantity) \
             VALUES ($1::uuid, ",
            $ticket,
            ", $5::uuid, 1, '",
            $change,
            "', ",
            $seq,
            ", ",
            $quantity,
            ", ",
            $before,
            ")"
        )
    };
}

async fn stations(o: u32) -> Vec<Option<String>> {
    sqlx::query_scalar("SELECT station FROM retail.restaurant_kitchen_ticket_lines ORDER BY seq")
        .fetch_all(&mut producer(o).await)
        .await
        .unwrap()
}

#[tokio::test]
async fn v33_a_ticket_line_says_who_makes_it_and_later_changes_go_to_the_same_place() {
    // A dish that is not on the new menu yet is made in the kitchen.
    seed(16).await;
    ok(
        16,
        &[
            ADD,
            ticket!("$12::uuid", "1"),
            told!("$12::uuid", "new", "1", "2", "NULL"),
        ],
    )
    .await;
    assert_eq!(stations(16).await, [Some("kitchen".to_owned())]);

    seed(17).await;
    ok(
        17,
        &[
            GROUP,
            ITEM,
            TO_THE_BAR,
            ADD,
            ticket!("$12::uuid", "1"),
            told!("$12::uuid", "new", "1", "2", "NULL"),
        ],
    )
    .await;
    // The dish moves to the kitchen, but the bar is the one making this line.
    ok(
        17,
        &[
            "UPDATE retail.restaurant_menu_items SET station = 'kitchen', \
             version = version + 1 WHERE product_ref = $4::uuid",
            record!("2", "set_quantity", "3"),
            ticket!("$13::uuid", "2"),
            told!("$13::uuid", "changed", "2", "3", "2"),
        ],
    )
    .await;
    let bar = Some("bar".to_owned());
    assert_eq!(stations(17).await, [bar.clone(), bar]);
}

#[tokio::test]
async fn v33_a_changed_answer_is_owed_to_the_kitchen() {
    seed_asking(18).await;
    ok(
        18,
        &[
            ADD,
            MEDIUM,
            ticket!("$12::uuid", "1"),
            told!("$12::uuid", "new", "1", "2", "NULL"),
        ],
    )
    .await;
    let owed = async || -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM retail.restaurant_order_unsent_lines($1::uuid, $2::uuid)",
        )
        .bind(id(18, 0))
        .bind(id(18, 4))
        .fetch_one(&mut producer(18).await)
        .await
        .unwrap()
    };
    assert_eq!(owed().await, 0);
    ok(
        18,
        &[
            record!("2", "set_choices", "2"),
            answer!("2", "$9::uuid", "Extra thick", "2000"),
        ],
    )
    .await;
    assert_eq!(owed().await, 1);
}

// --------------------------------------------------------------------------
// Isolation, and an upgrade over real data.
// --------------------------------------------------------------------------

#[tokio::test]
async fn r8_a_menu_is_reached_only_in_its_own_organization() {
    seed_asking(19).await;
    ok(19, &[ADD, MEDIUM]).await;
    seed(20).await;
    let mut other = producer(20).await;
    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.restaurant_menu_groups) \
              + (SELECT count(*) FROM retail.restaurant_menu_items) \
              + (SELECT count(*) FROM retail.restaurant_choices) \
              + (SELECT count(*) FROM retail.restaurant_choice_options) \
              + (SELECT count(*) FROM retail.restaurant_menu_item_choices) \
              + (SELECT count(*) FROM retail.restaurant_menu_absences) \
              + (SELECT count(*) FROM retail.restaurant_order_line_choices) \
              + (SELECT count(*) FROM retail.restaurant_bill_line_choices)",
    )
    .fetch_one(&mut other)
    .await
    .unwrap();
    assert_eq!(seen, 0);
    // Nor can one organization write in another's name.
    let error = run(&mut other, 19, &[SECOND_CHOICE, SECOND_OPTION])
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("row-level security"), "{error}");
}

/// Every table a shop uses (all of retail's but Restaurant's and Transit's):
/// its columns, constraints, own triggers, policies, grants and rows.
async fn shop_tables(conn: &mut PgConnection) -> Vec<(String, String)> {
    let mut tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, concat_ws(E'\\n', c.relacl::text, \
           (SELECT string_agg(concat_ws(' ', a.attname, format_type(a.atttypid, a.atttypmod), \
                     a.attnotnull, a.attacl::text, pg_get_expr(d.adbin, d.adrelid)), E'\\n' \
                     ORDER BY a.attnum) \
              FROM pg_attribute a LEFT JOIN pg_attrdef d \
                ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE a.attrelid = c.oid AND a.attnum > 0), \
           (SELECT string_agg(k.conname || ' ' || pg_get_constraintdef(k.oid), E'\\n' \
                     ORDER BY k.conname) FROM pg_constraint k WHERE k.conrelid = c.oid), \
           (SELECT string_agg(pg_get_triggerdef(t.oid) || md5(p.prosrc), E'\\n' ORDER BY t.tgname) \
              FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid \
             WHERE t.tgrelid = c.oid AND NOT t.tgisinternal), \
           (SELECT string_agg(l.polname || pg_get_expr(l.polqual, l.polrelid), E'\\n' \
                     ORDER BY l.polname) FROM pg_policy l WHERE l.polrelid = c.oid)) \
         FROM pg_class c \
         WHERE c.relnamespace = 'retail'::regnamespace AND c.relkind = 'r' \
           AND c.relname !~ '^(restaurant|transit)_' ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    for (name, shape) in &mut tables {
        let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT string_agg(t::text, E'\\n' ORDER BY t::text) FROM retail.{name} t"
        )))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        shape.push_str(&rows.unwrap_or_default());
    }
    tables
}

/// The menu migration, on a database that already has an order at the
/// kitchen and a bill: nothing there changes, and the order goes on.
#[tokio::test]
async fn v33_the_menu_migration_leaves_running_orders_and_bills_as_they_were() {
    let options =
        common::database_before("scanpay_restaurant_menu_upgrade_test", 20_261_231_000_000).await;
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    let o = 21;
    run(
        &mut conn,
        o,
        &[
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($2::uuid, $1::uuid, $10::uuid, 'T05', 'Till', 'active', 1, $2::uuid, \
               clock_timestamp(), 1)",
            "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
               cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
               version) \
             VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, \
               'open', clock_timestamp(), 1)",
            "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ($4::uuid, $1::uuid, 'Steak', true, 10000, 'ZMW', $2::uuid, \
               clock_timestamp(), clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_orders (id, organization_id, till_session_id, \
               table_id, call_number, created_by_user_id, status, created_at, version) \
             VALUES ($5::uuid, $1::uuid, $3::uuid, NULL, 1, $2::uuid, 'open', \
               clock_timestamp(), 1)",
            ADD,
            ticket!("$12::uuid", "1"),
            told!("$12::uuid", "new", "1", "2", "NULL"),
        ],
    )
    .await
    .unwrap();
    let before = shop_tables(&mut conn).await;
    assert!(
        before
            .iter()
            .any(|(name, shape)| name == "products" && shape.contains("Steak"))
    );
    conn.close().await.unwrap();
    common::migrate_rest(&options).await.unwrap();

    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    assert_eq!(
        shop_tables(&mut conn).await,
        before,
        "no table a shop uses changed in shape or in rows"
    );
    run(
        &mut conn,
        o,
        &[
            record!("2", "set_quantity", "3"),
            ticket!("$13::uuid", "2"),
            told!("$13::uuid", "changed", "2", "3", "2"),
            "INSERT INTO retail.restaurant_bills (id, organization_id, order_id, \
               till_session_id, till_id, status, currency, total_minor, produced_by_user_id, \
               produced_at, version) \
             VALUES ($11::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 30000, \
               $2::uuid, clock_timestamp(), 1)",
            "INSERT INTO retail.restaurant_bill_lines (organization_id, bill_id, line_no, \
               product_ref, product_name, base_price_minor, unit_price_minor, quantity, \
               line_total_minor) \
             VALUES ($1::uuid, $11::uuid, 1, $4::uuid, 'Steak', 10000, 10000, 3, 30000)",
            "UPDATE retail.restaurant_orders SET status = 'billed', version = version + 1 \
             WHERE id = $5::uuid",
        ],
    )
    .await
    .unwrap();
    let stations: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT station FROM retail.restaurant_kitchen_ticket_lines ORDER BY seq",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        stations,
        [None, Some("kitchen".to_owned())],
        "an old ticket line stays as it was and reads as the kitchen's"
    );
}
