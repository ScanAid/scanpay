//! V5 (decided 26 Dec 2026): Restaurant open orders, at a till by a cashier.
//! An order is the work: it is opened (at one table or none) in a till
//! session, takes lines that are only ever added to as records, and ends
//! here only by being cancelled with a reason. Against real PostgreSQL with
//! the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_orders_test`.

use scanpay_retail::{db, domain::restaurant::TableName};
use scanpay_tx::{Cashier, CommandError, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, refused, signed_in, succeeded, superuser,
    user, uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    waiter: Cashier,
    colleague: Cashier,
    till_session: Uuid,
    soda: Uuid,
    bread: Uuid,
}

async fn cafe_running(n: u32, product_setting: Option<Product>) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    if let Some(setting) = product_setting {
        testing::seed_product(&options, org, setting).await;
    }
    let till = testing::seed_till(&options, org).await;
    let waiter_user = member(org, n + 1, "cashier").await;
    let colleague_user = member(org, n + 2, "cashier").await;
    let waiter = at_till(&pool, &waiter_user, org, till).await;
    let colleague = at_till(&pool, &colleague_user, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &waiter, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        waiter,
        colleague,
        till_session: uuid(&opened, "till_session_id"),
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
    }
}

async fn cafe(n: u32) -> Cafe {
    cafe_running(n, Some(Product::Restaurant)).await
}

fn new_order_id() -> Uuid {
    Uuid::now_v7()
}

async fn table(cafe: &Cafe, text: &str) -> Uuid {
    let made = succeeded(
        db::create_restaurant_table(
            &pool().await,
            &cafe.owner,
            key(),
            "req",
            &TableName::parse(text).unwrap(),
            None,
        )
        .await,
    );
    uuid(&made, "table_id")
}

async fn open(
    who: &Cashier,
    order: Uuid,
    table: Option<Uuid>,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::open_order(&pool().await, who, "req", order, table).await
}

async fn add(
    who: &Cashier,
    order: Uuid,
    product: Uuid,
    quantity: u32,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::add_order_line(&pool().await, who, key(), "req", order, product, quantity).await
}

async fn set_quantity(
    who: &Cashier,
    order: Uuid,
    line_no: i16,
    quantity: u32,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::set_order_line_quantity(&pool().await, who, key(), "req", order, line_no, quantity).await
}

async fn remove(
    who: &Cashier,
    order: Uuid,
    line_no: i16,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::remove_order_line(&pool().await, who, key(), "req", order, line_no).await
}

async fn cancel(
    who: &Cashier,
    order: Uuid,
    reason: &str,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::cancel_order(&pool().await, who, key(), "req", order, reason).await
}

async fn read(who: &Cashier, order: Uuid) -> Option<Value> {
    db::get_order(&pool().await, who, order).await.unwrap()
}

#[tokio::test]
async fn v5_an_order_opens_at_a_table_with_a_call_number_and_no_lines() {
    let cafe = cafe(300).await;
    let t1 = table(&cafe, "T1").await;
    let order = new_order_id();
    let opened = succeeded(open(&cafe.waiter, order, Some(t1)).await);
    assert_eq!(uuid(&opened, "order_id"), order);
    assert_eq!(opened["status"], "open");
    assert_eq!(opened["call_number"], 1);
    assert_eq!(uuid(&opened, "table_id"), t1);
    assert_eq!(uuid(&opened, "till_session_id"), cafe.till_session);
    assert_eq!(opened["lines"].as_array().unwrap().len(), 0);

    let takeaway = succeeded(open(&cafe.waiter, new_order_id(), None).await);
    assert_eq!(
        takeaway["call_number"], 2,
        "the next call number in the session"
    );
    assert!(takeaway["table_id"].is_null());
}

#[tokio::test]
async fn v5_an_order_open_retry_returns_the_same_order_and_a_different_body_conflicts() {
    let cafe = cafe(310).await;
    let t1 = table(&cafe, "T1").await;
    let t2 = table(&cafe, "T2").await;
    let order = new_order_id();
    let first = succeeded(open(&cafe.waiter, order, Some(t1)).await);
    let again = succeeded(open(&cafe.waiter, order, Some(t1)).await);
    assert_eq!(first, again, "a retry returns the stored result");
    let other = open(&cafe.waiter, order, Some(t2)).await;
    assert!(matches!(other, Err(CommandError::IdempotencyConflict)));
}

#[tokio::test]
async fn v5_an_order_id_must_be_a_recent_v7_id() {
    let cafe = cafe(320).await;
    let v4 = Uuid::parse_str("3f2b8c1e-5d4a-4b6c-9e7f-1a2b3c4d5e6f").unwrap();
    let v4 = open(&cafe.waiter, v4, None).await;
    assert_eq!(refused(v4), "order_id_invalid");
}

#[tokio::test]
async fn v5_a_table_has_one_open_order_and_a_cancelled_one_frees_it() {
    let cafe = cafe(330).await;
    let t1 = table(&cafe, "T1").await;
    let first = new_order_id();
    succeeded(open(&cafe.waiter, first, Some(t1)).await);
    let second = open(&cafe.colleague, new_order_id(), Some(t1)).await;
    assert_eq!(refused(second), "table_has_open_order");
    succeeded(cancel(&cafe.waiter, first, "guests left").await);
    succeeded(open(&cafe.colleague, new_order_id(), Some(t1)).await);
}

#[tokio::test]
async fn v5_an_unknown_or_closed_table_takes_no_order() {
    let cafe = cafe(340).await;
    let missing = open(&cafe.waiter, new_order_id(), Some(Uuid::now_v7())).await;
    assert_eq!(refused(missing), "table_not_found");
    let t1 = table(&cafe, "T1").await;
    succeeded(db::close_restaurant_table(&pool().await, &cafe.owner, key(), "req", t1, 1).await);
    let closed = open(&cafe.waiter, new_order_id(), Some(t1)).await;
    assert_eq!(refused(closed), "table_closed");
}

#[tokio::test]
async fn v5_a_table_with_an_open_order_cannot_be_closed() {
    let cafe = cafe(350).await;
    let t1 = table(&cafe, "T1").await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, Some(t1)).await);
    let refusal =
        refused(db::close_restaurant_table(&pool().await, &cafe.owner, key(), "req", t1, 1).await);
    assert_eq!(refusal, "table_has_open_order");
    succeeded(cancel(&cafe.waiter, order, "walked out").await);
    succeeded(db::close_restaurant_table(&pool().await, &cafe.owner, key(), "req", t1, 1).await);
}

#[tokio::test]
async fn v5_orders_are_refused_outside_restaurant() {
    for (n, setting) in [(360, None), (365, Some(Product::Retail))] {
        let cafe = cafe_running(n, setting).await;
        let refusal = refused(open(&cafe.waiter, new_order_id(), None).await);
        assert_eq!(refusal, "product_not_enabled");
    }
}

#[tokio::test]
async fn v5_lines_are_added_with_the_catalogue_price_and_numbered() {
    let cafe = cafe(370).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    let shown = succeeded(add(&cafe.waiter, order, cafe.soda, 2).await);
    let lines = shown["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["line_no"], 1);
    assert_eq!(uuid(&lines[0], "product_id"), cafe.soda);
    assert_eq!(lines[0]["product_name"], "Soda");
    assert_eq!(lines[0]["unit_price_minor"], 1_500);
    assert_eq!(lines[0]["quantity"], 2);
    let shown = succeeded(add(&cafe.waiter, order, cafe.bread, 1).await);
    assert_eq!(shown["lines"].as_array().unwrap().len(), 2);
    assert_eq!(shown["lines"][1]["line_no"], 2);
    assert_eq!(shown["total_minor"], 2 * 1_500 + 2_500);
}

#[tokio::test]
async fn v5_a_line_keeps_the_price_it_was_added_at() {
    let cafe = cafe(380).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    sqlx::query(
        "UPDATE retail.products SET unit_price_minor = 2000, version = version + 1 WHERE id = $1",
    )
    .bind(cafe.soda)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let shown = read(&cafe.waiter, order).await.unwrap();
    assert_eq!(shown["lines"][0]["unit_price_minor"], 1_500);
    let later = succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    assert_eq!(
        later["lines"][1]["unit_price_minor"], 2_000,
        "a new line is at today's price"
    );
}

#[tokio::test]
async fn v5_a_line_quantity_changes_and_a_line_is_removed_as_records() {
    let cafe = cafe(390).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 2).await);
    succeeded(add(&cafe.waiter, order, cafe.bread, 1).await);
    let changed = succeeded(set_quantity(&cafe.colleague, order, 1, 5).await);
    assert_eq!(changed["lines"][0]["quantity"], 5);
    assert_eq!(changed["total_minor"], 5 * 1_500 + 2_500);
    let removed = succeeded(remove(&cafe.waiter, order, 2).await);
    assert_eq!(
        removed["lines"].as_array().unwrap().len(),
        1,
        "a removed line is no longer shown"
    );
    assert_eq!(removed["total_minor"], 5 * 1_500);

    let mut conn = superuser().await;
    let records: Vec<(i32, i16, String)> = sqlx::query_as(
        "SELECT seq, line_no, action FROM retail.restaurant_order_lines \
         WHERE order_id = $1 ORDER BY seq",
    )
    .bind(order)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        records,
        vec![
            (1, 1, "add".to_owned()),
            (2, 2, "add".to_owned()),
            (3, 1, "set_quantity".to_owned()),
            (4, 2, "remove".to_owned()),
        ],
        "every change is a new record, none edited or deleted (R3)"
    );
}

#[tokio::test]
async fn v5_a_removed_line_cannot_be_changed_or_removed_again() {
    let cafe = cafe(400).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    succeeded(remove(&cafe.waiter, order, 1).await);
    assert_eq!(
        refused(set_quantity(&cafe.waiter, order, 1, 2).await),
        "line_not_found"
    );
    assert_eq!(
        refused(remove(&cafe.waiter, order, 1).await),
        "line_not_found"
    );
    assert_eq!(
        refused(remove(&cafe.waiter, order, 9).await),
        "line_not_found"
    );
}

#[tokio::test]
async fn v5_line_refusals_are_stored() {
    let cafe = cafe(410).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    assert_eq!(
        refused(add(&cafe.waiter, order, cafe.soda, 0).await),
        "quantity_invalid"
    );
    assert_eq!(
        refused(add(&cafe.waiter, order, cafe.soda, 10_000).await),
        "quantity_invalid"
    );
    assert_eq!(
        refused(add(&cafe.waiter, order, Uuid::now_v7(), 1).await),
        "product_not_found"
    );
    sqlx::query("UPDATE retail.products SET active = false, version = version + 1 WHERE id = $1")
        .bind(cafe.bread)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        refused(add(&cafe.waiter, order, cafe.bread, 1).await),
        "product_inactive"
    );
    assert_eq!(
        refused(add(&cafe.waiter, Uuid::now_v7(), cafe.soda, 1).await),
        "order_not_found"
    );
    let a_retry_key = key();
    let first = db::add_order_line(
        &pool().await,
        &cafe.waiter,
        a_retry_key,
        "req",
        order,
        cafe.soda,
        0,
    )
    .await;
    let again = db::add_order_line(
        &pool().await,
        &cafe.waiter,
        a_retry_key,
        "req",
        order,
        cafe.soda,
        0,
    )
    .await;
    assert_eq!(
        refused(first),
        refused(again),
        "a retry returns the same refusal"
    );
}

#[tokio::test]
async fn v5_an_order_takes_at_most_200_lines() {
    let cafe = cafe(420).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    for _ in 0..200 {
        succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    }
    assert_eq!(
        refused(add(&cafe.waiter, order, cafe.soda, 1).await),
        "too_many_lines"
    );
    succeeded(remove(&cafe.waiter, order, 7).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
}

#[tokio::test]
async fn v5_a_cancelled_order_takes_no_more_changes() {
    let cafe = cafe(430).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    let cancelled = succeeded(cancel(&cafe.waiter, order, "  changed their mind ").await);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancel_reason"], "changed their mind");
    assert_eq!(
        refused(add(&cafe.waiter, order, cafe.soda, 1).await),
        "order_not_open"
    );
    assert_eq!(
        refused(set_quantity(&cafe.waiter, order, 1, 3).await),
        "order_not_open"
    );
    assert_eq!(
        refused(remove(&cafe.waiter, order, 1).await),
        "order_not_open"
    );
    assert_eq!(
        refused(cancel(&cafe.waiter, order, "again").await),
        "order_not_open"
    );
}

#[tokio::test]
async fn v5_a_cancel_needs_a_reason_and_only_its_opener_cancels_at_a_till() {
    let cafe = cafe(440).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    assert_eq!(
        refused(cancel(&cafe.waiter, order, "   ").await),
        "reason_required"
    );
    assert_eq!(
        refused(cancel(&cafe.waiter, order, &"x".repeat(201)).await),
        "reason_too_long"
    );
    assert_eq!(
        refused(cancel(&cafe.colleague, order, "not mine").await),
        "cancel_not_allowed"
    );
    succeeded(cancel(&cafe.waiter, order, "mistake").await);
}

#[tokio::test]
async fn v5_a_colleague_at_the_till_edits_an_order_and_the_record_names_who() {
    let cafe = cafe(450).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.colleague, order, cafe.soda, 1).await);
    let by: Uuid = sqlx::query_scalar(
        "SELECT recorded_by_user_id FROM retail.restaurant_order_lines WHERE order_id = $1",
    )
    .bind(order)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(by, cafe.colleague.user_id());
}

#[tokio::test]
async fn v5_an_order_at_another_till_session_is_not_reached() {
    let cafe = cafe(460).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);

    let pool = pool().await;
    let options = options().await;
    let other_till = testing::seed_till(&options, cafe.org).await;
    let other_user = member(cafe.org, 469, "cashier").await;
    let elsewhere = at_till(&pool, &other_user, cafe.org, other_till).await;
    succeeded(db::open_till_session(&pool, &elsewhere, key(), "req", other_till, k(0)).await);
    assert_eq!(
        refused(add(&elsewhere, order, cafe.soda, 1).await),
        "order_not_found"
    );
    assert_eq!(
        refused(cancel(&elsewhere, order, "no").await),
        "order_not_found"
    );
    assert!(read(&elsewhere, order).await.is_none());
}

#[tokio::test]
async fn v5_another_organizations_order_is_not_found() {
    let ours = cafe(470).await;
    let theirs = cafe(480).await;
    let order = new_order_id();
    succeeded(open(&theirs.waiter, order, None).await);
    assert!(read(&ours.waiter, order).await.is_none());
    assert_eq!(
        refused(add(&ours.waiter, order, ours.soda, 1).await),
        "order_not_found"
    );
    assert_eq!(
        refused(cancel(&ours.waiter, order, "no").await),
        "order_not_found"
    );
}

#[tokio::test]
async fn v5_a_till_session_with_an_open_order_cannot_close() {
    let cafe = cafe(490).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    let close = |counted| {
        let waiter = &cafe.waiter;
        let session = cafe.till_session;
        async move {
            db::close_till_session(&pool().await, waiter, key(), "req", session, k(counted)).await
        }
    };
    assert_eq!(refused(close(10_000).await), "open_orders_remain");
    succeeded(cancel(&cafe.waiter, order, "none today").await);
    succeeded(close(10_000).await);
}

#[tokio::test]
async fn v5_an_order_opens_only_in_an_open_session() {
    let cafe = cafe(500).await;
    succeeded(
        db::close_till_session(
            &pool().await,
            &cafe.waiter,
            key(),
            "req",
            cafe.till_session,
            k(10_000),
        )
        .await,
    );
    assert_eq!(
        refused(open(&cafe.waiter, new_order_id(), None).await),
        "session_closed"
    );
}

#[tokio::test]
async fn v5_an_order_is_shown_as_it_stands() {
    let cafe = cafe(510).await;
    let t1 = table(&cafe, "T1").await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, Some(t1)).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 2).await);
    let shown = read(&cafe.colleague, order).await.unwrap();
    assert_eq!(uuid(&shown, "order_id"), order);
    assert_eq!(shown["status"], "open");
    assert_eq!(shown["total_minor"], 3_000);
    assert_eq!(shown["currency"], "ZMW");
    assert!(read(&cafe.waiter, Uuid::now_v7()).await.is_none());
}

/// V5: a table is a named place in one branch, so a till takes orders only at
/// its own branch's tables; another branch's table is as if not there.
#[tokio::test]
async fn v5_a_table_in_another_branch_takes_no_order_from_this_till() {
    let cafe = cafe(560).await;
    let branch = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Patio', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(cafe.org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let made = succeeded(
        db::create_restaurant_table(
            &pool().await,
            &cafe.owner,
            key(),
            "req",
            &TableName::parse("P1").unwrap(),
            Some(branch),
        )
        .await,
    );
    let patio = uuid(&made, "table_id");
    let refusal = refused(open(&cafe.waiter, new_order_id(), Some(patio)).await);
    assert_eq!(refusal, "table_not_found");
}

/// V5 (finding 3, Mwapsam 26 Dec 2026): as for closing a till session, an
/// open order is cancelled by its opener or by anyone at that till holding
/// `till.manage`, so a Manager can clear a departed waiter's order and close
/// the session. A plain colleague still cannot.
#[tokio::test]
async fn v5_a_manager_at_the_till_cancels_another_cashiers_order_and_the_session_closes() {
    let cafe = cafe(570).await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);

    let pool = pool().await;
    let till: Uuid = sqlx::query_scalar("SELECT till_id FROM retail.till_sessions WHERE id = $1")
        .bind(cafe.till_session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let manager_user = member(cafe.org, 579, "manager").await;
    let manager = at_till(&pool, &manager_user, cafe.org, till).await;

    assert_eq!(
        refused(cancel(&cafe.colleague, order, "not mine").await),
        "cancel_not_allowed"
    );
    succeeded(cancel(&manager, order, "waiter went home").await);
    let by: Uuid = sqlx::query_scalar(
        "SELECT cancelled_by_user_id FROM retail.restaurant_orders WHERE id = $1",
    )
    .bind(order)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(by, manager.user_id());
    succeeded(
        db::close_till_session(&pool, &manager, key(), "req", cafe.till_session, k(10_000)).await,
    );
}

// V5 (decided by Mwapsam 27 Dec 2026): a till lists its branch's open
// orders, oldest first, as summaries, a page at a time.

async fn open_orders(who: &Cashier, after: Option<Uuid>, limit: u16) -> db::OrderPage {
    db::list_open_orders(&pool().await, who, after, limit)
        .await
        .unwrap()
}

fn ids(page: &db::OrderPage) -> Vec<Uuid> {
    page.orders.iter().map(|o| uuid(o, "order_id")).collect()
}

/// Another till in the cafe's default branch, with its own open session.
async fn second_till(cafe: &Cafe, n: u32) -> Cashier {
    let pool = pool().await;
    let options = options().await;
    let till = testing::seed_till(&options, cafe.org).await;
    let user = member(cafe.org, n, "cashier").await;
    let cashier = at_till(&pool, &user, cafe.org, till).await;
    succeeded(db::open_till_session(&pool, &cashier, key(), "req", till, k(0)).await);
    cashier
}

#[tokio::test]
async fn v5_a_till_lists_its_branchs_open_orders_oldest_first_as_summaries() {
    let cafe = cafe(700).await;
    let t1 = table(&cafe, "T1").await;
    let first = new_order_id();
    succeeded(open(&cafe.waiter, first, Some(t1)).await);
    succeeded(add(&cafe.waiter, first, cafe.soda, 2).await);
    let second = new_order_id();
    succeeded(open(&cafe.colleague, second, None).await);
    succeeded(add(&cafe.colleague, second, cafe.bread, 1).await);
    let there = second_till(&cafe, 709).await;
    let third = new_order_id();
    succeeded(open(&there, third, None).await);
    let cancelled = new_order_id();
    succeeded(open(&cafe.waiter, cancelled, None).await);
    succeeded(cancel(&cafe.waiter, cancelled, "wrong table").await);

    let page = open_orders(&cafe.waiter, None, 50).await;
    assert_eq!(ids(&page), vec![first, second, third]);
    assert_eq!(page.next_cursor, None);
    assert_eq!(
        ids(&open_orders(&there, None, 50).await),
        vec![first, second, third]
    );

    let summary = &page.orders[0];
    assert_eq!(summary["status"], "open");
    assert_eq!(summary["call_number"], 1);
    assert_eq!(uuid(summary, "table_id"), t1);
    assert_eq!(summary["table_name"], "T1");
    assert_eq!(uuid(summary, "till_session_id"), cafe.till_session);
    assert!(summary["till_code"].is_string());
    assert_eq!(uuid(summary, "opened_by_user_id"), cafe.waiter.user_id());
    assert!(summary["created_at"].is_string());
    assert_eq!(summary["line_count"], 1);
    assert_eq!(summary["total_minor"], 3_000);
    assert_eq!(summary["currency"], "ZMW");
    assert!(summary.get("lines").is_none());
    assert_eq!(page.orders[1]["table_id"], Value::Null);
    assert_eq!(page.orders[1]["table_name"], Value::Null);
    assert_eq!(page.orders[1]["total_minor"], 2_500);
    assert_eq!(page.orders[2]["line_count"], 0);
    assert_eq!(page.orders[2]["total_minor"], 0);
}

#[tokio::test]
async fn v5_open_orders_leave_out_billed_orders_and_other_branches() {
    let cafe = cafe(710).await;
    let billed = new_order_id();
    succeeded(open(&cafe.waiter, billed, None).await);
    succeeded(add(&cafe.waiter, billed, cafe.soda, 1).await);
    succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", billed).await);
    let open_here = new_order_id();
    succeeded(open(&cafe.waiter, open_here, None).await);

    let pool = pool().await;
    let options = options().await;
    let branch = Uuid::now_v7();
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, \
          version) \
         VALUES ($1, $2, 'B02', 'Patio', 'active', false, $2, clock_timestamp(), 1)",
    )
    .bind(branch)
    .bind(cafe.org.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    let patio_till = testing::seed_till(&options, cafe.org).await;
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(patio_till)
        .execute(&mut conn)
        .await
        .unwrap();
    let patio_user = member(cafe.org, 719, "cashier").await;
    let patio = at_till(&pool, &patio_user, cafe.org, patio_till).await;
    succeeded(db::open_till_session(&pool, &patio, key(), "req", patio_till, k(0)).await);
    let patio_order = new_order_id();
    succeeded(open(&patio, patio_order, None).await);

    assert_eq!(
        ids(&open_orders(&cafe.waiter, None, 50).await),
        vec![open_here]
    );
    assert_eq!(ids(&open_orders(&patio, None, 50).await), vec![patio_order]);
}

#[tokio::test]
async fn v5_open_orders_come_a_page_at_a_time() {
    let cafe = cafe(720).await;
    let mut opened = Vec::new();
    for _ in 0..3 {
        let order = new_order_id();
        succeeded(open(&cafe.waiter, order, None).await);
        opened.push(order);
    }
    let first = open_orders(&cafe.waiter, None, 2).await;
    assert_eq!(ids(&first), opened[..2].to_vec());
    assert_eq!(first.next_cursor, Some(opened[1]));
    let rest = open_orders(&cafe.waiter, first.next_cursor, 2).await;
    assert_eq!(ids(&rest), opened[2..].to_vec());
    assert_eq!(rest.next_cursor, None);
}

#[tokio::test]
async fn v5_open_orders_are_refused_outside_restaurant_and_another_organizations_are_not_listed() {
    let shop = cafe_running(730, None).await;
    let refusal = db::list_open_orders(&pool().await, &shop.waiter, None, 50).await;
    assert!(matches!(
        refusal,
        Err(CommandError::Refused("product_not_enabled"))
    ));

    let ours = cafe(740).await;
    let theirs = cafe(750).await;
    succeeded(open(&theirs.waiter, new_order_id(), None).await);
    assert!(open_orders(&ours.waiter, None, 50).await.orders.is_empty());
}

// V5 (decided by Mwapsam 27 Dec 2026): an Owner or a Manager cancels an open
// order from the business workspace with their own member token
// (`till.manage`), with a reason; lines still change only at the till.

async fn cancel_as(
    who: &SignedIn,
    key: scanpay_types::IdempotencyKey,
    order: Uuid,
    reason: &str,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::cancel_order_as_member(&pool().await, who, key, "req", order, reason).await
}

#[tokio::test]
async fn v5_an_owner_or_a_manager_cancels_an_order_with_a_member_token() {
    let cafe = cafe(760).await;
    let pool = pool().await;
    let order = new_order_id();
    succeeded(open(&cafe.waiter, order, None).await);
    succeeded(add(&cafe.waiter, order, cafe.soda, 1).await);
    let retry = key();
    let cancelled = succeeded(cancel_as(&cafe.owner, retry, order, " stuck ").await);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancel_reason"], "stuck");
    assert_eq!(
        succeeded(cancel_as(&cafe.owner, retry, order, "stuck").await),
        cancelled,
        "a retry returns the stored result"
    );
    assert!(matches!(
        cancel_as(&cafe.owner, retry, order, "other").await,
        Err(CommandError::IdempotencyConflict)
    ));
    let cancelled_by: Uuid = sqlx::query_scalar(
        "SELECT cancelled_by_user_id FROM retail.restaurant_orders WHERE id = $1",
    )
    .bind(order)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(cancelled_by, cafe.owner.user_id());

    let manager_user = member(cafe.org, 769, "manager").await;
    let manager = signed_in(&pool, &manager_user, cafe.org).await;
    let second = new_order_id();
    succeeded(open(&cafe.waiter, second, None).await);
    succeeded(cancel_as(&manager, key(), second, "duplicate").await);
    // Both gone, the waiter's till session closes.
    succeeded(
        db::close_till_session(
            &pool,
            &cafe.waiter,
            key(),
            "req",
            cafe.till_session,
            k(10_000),
        )
        .await,
    );
}

#[tokio::test]
async fn v5_member_cancel_refusals() {
    let ours = cafe(770).await;
    let pool = pool().await;
    let order = new_order_id();
    succeeded(open(&ours.waiter, order, None).await);
    assert_eq!(
        refused(cancel_as(&ours.owner, key(), order, "  ").await),
        "reason_required"
    );
    let cashier_user = member(ours.org, 779, "cashier").await;
    let cashier = signed_in(&pool, &cashier_user, ours.org).await;
    assert_eq!(
        refused(cancel_as(&cashier, key(), order, "mine now").await),
        "not_permitted"
    );
    assert_eq!(
        refused(cancel_as(&ours.owner, key(), Uuid::now_v7(), "who").await),
        "order_not_found"
    );
    succeeded(cancel_as(&ours.owner, key(), order, "stuck").await);
    assert_eq!(
        refused(cancel_as(&ours.owner, key(), order, "again").await),
        "order_not_open"
    );

    let theirs = cafe(780).await;
    let their_order = new_order_id();
    succeeded(open(&theirs.waiter, their_order, None).await);
    assert_eq!(
        refused(cancel_as(&ours.owner, key(), their_order, "not ours").await),
        "order_not_found"
    );
    let shop = cafe_running(790, None).await;
    assert_eq!(
        refused(cancel_as(&shop.owner, key(), Uuid::now_v7(), "no").await),
        "product_not_enabled"
    );
}
