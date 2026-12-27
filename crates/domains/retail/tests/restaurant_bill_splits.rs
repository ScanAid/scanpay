//! V5 (decided 26 Dec 2026): split bills. An open order is billed as a split
//! of 2 to 20 parts, by lines (each live line whole in exactly one part) or
//! into equal parts (the last takes the remainder); each part is its own bill
//! with its own tenders, tax and receipt number. The order closes, and its
//! tracked products leave stock once, when the last part is paid. Voiding any
//! part voids every part, only while no part has a tender, and reopens the
//! order. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_bill_splits_test`.

use scanpay_retail::{
    db,
    domain::{
        restaurant_bill::BillSplit,
        sale::{TenderIntent, TenderKind},
        tax::{self, TaxRate},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::Product;
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, on_hand, options, pool, product, refused, signed_in, succeeded,
    superuser, user, uuid,
};

struct Cafe {
    org: scanpay_types::OrganizationId,
    owner: SignedIn,
    /// Opened the till session, so takes tenders.
    host: Cashier,
    /// Another cashier at the till: edits orders and produces bills.
    waiter: Cashier,
    till_session: Uuid,
    soda: Uuid,
    bread: Uuid,
}

async fn cafe(n: u32) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        host,
        waiter,
        till_session: uuid(&opened, "till_session_id"),
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
    }
}

/// An open order with two sodas (line 1) and a bread (line 2), K55.
async fn new_order(cafe: &Cafe) -> Uuid {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, None).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 2).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bread, 1).await);
    order
}

async fn split(who: &Cashier, order: Uuid, how: BillSplit) -> Result<Completed, CommandError> {
    db::produce_split_bill(&pool().await, who, key(), "req", order, how).await
}

fn parts(result: &Value) -> Vec<Value> {
    result["bills"].as_array().unwrap().clone()
}

fn cash(payable: i64) -> TenderIntent {
    TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(payable),
            change: k(0),
        },
    }
}

async fn pay(who: &Cashier, bill: Uuid, payable: i64) -> Result<Completed, CommandError> {
    db::tender_bill(&pool().await, who, key(), "req", bill, cash(payable), false).await
}

async fn void(who: &Cashier, bill: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::void_bill(&pool().await, who, key(), "req", bill, reason).await
}

async fn order_status(who: &Cashier, order: Uuid) -> Value {
    db::get_order(&pool().await, who, order)
        .await
        .unwrap()
        .unwrap()["status"]
        .clone()
}

#[tokio::test]
async fn v5_an_equal_split_makes_one_bill_a_part_with_the_remainder_on_the_last() {
    let cafe = cafe(800).await;
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &cafe.owner,
            key(),
            "req",
            TaxRate::parse_percent("16").unwrap(),
            None,
        )
        .await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let order = new_order(&cafe).await;

    let result = succeeded(split(&cafe.waiter, order, BillSplit::Equal(3)).await);
    assert_eq!(uuid(&result, "order_id"), order);
    assert_eq!(result["kind"], "equal");
    let split_id = uuid(&result, "split_id");
    let bills = parts(&result);
    assert_eq!(bills.len(), 3);
    let rate = TaxRate::parse_percent("16").unwrap();
    for (i, (bill, total)) in bills.iter().zip([1_833, 1_833, 1_834]).enumerate() {
        assert_eq!(bill["status"], "open");
        assert_eq!(bill["total_minor"], total);
        assert_eq!(bill["remaining_minor"], total);
        assert_eq!(
            bill["lines"].as_array().unwrap().len(),
            0,
            "an equal part has no lines"
        );
        assert_eq!(bill["tax"]["tax_minor"], tax::split(total, rate).tax_minor);
        assert_eq!(uuid(&bill["split"], "split_id"), split_id);
        assert_eq!(bill["split"]["kind"], "equal");
        assert_eq!(bill["split"]["part_no"], i + 1);
        assert_eq!(bill["split"]["parts"], 3);
    }
    assert_eq!(order_status(&cafe.waiter, order).await, "billed");

    // A part reads back as it was produced.
    let read = db::get_bill(&pool().await, &cafe.waiter, uuid(&bills[2], "bill_id"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, bills[2]);
}

#[tokio::test]
async fn v5_a_split_by_lines_puts_each_line_whole_on_its_part_and_stock_leaves_once() {
    let cafe = cafe(810).await;
    let pool = pool().await;
    succeeded(db::start_stock_tracking(&pool, &cafe.owner, key(), "req", cafe.soda, 10).await);
    let order = new_order(&cafe).await;

    let result = succeeded(
        split(
            &cafe.waiter,
            order,
            BillSplit::Lines(vec![vec![2], vec![1]]),
        )
        .await,
    );
    assert_eq!(result["kind"], "lines");
    let bills = parts(&result);
    assert_eq!(bills[0]["total_minor"], 2_500);
    assert_eq!(bills[0]["lines"][0]["product_name"], "Bread");
    assert_eq!(bills[1]["total_minor"], 3_000);
    assert_eq!(bills[1]["lines"][0]["quantity"], 2);
    assert!(bills[0]["tax"].is_null(), "no rate set, no breakdown");

    // The sodas' part is paid first; nothing leaves stock until the last part.
    succeeded(pay(&cafe.host, uuid(&bills[1], "bill_id"), 3_000).await);
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 10);
    succeeded(pay(&cafe.host, uuid(&bills[0], "bill_id"), 2_500).await);
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 8);
    assert_eq!(order_status(&cafe.waiter, order).await, "closed");
}

#[tokio::test]
async fn v5_each_part_is_paid_on_its_own_receipt_and_the_last_closes_the_order() {
    let cafe = cafe(820).await;
    let pool = pool().await;
    succeeded(db::start_stock_tracking(&pool, &cafe.owner, key(), "req", cafe.soda, 10).await);
    let order = new_order(&cafe).await;
    let bills = parts(&succeeded(
        split(&cafe.waiter, order, BillSplit::Equal(2)).await,
    ));
    let (first, second) = (uuid(&bills[0], "bill_id"), uuid(&bills[1], "bill_id"));

    let paid = succeeded(pay(&cafe.host, first, 2_750).await);
    assert_eq!(paid["status"], "paid");
    assert!(
        paid["receipt_number"]
            .as_str()
            .unwrap()
            .ends_with("-000001"),
        "{paid}"
    );
    assert_eq!(order_status(&cafe.waiter, order).await, "billed");
    assert_eq!(
        on_hand(cafe.org, cafe.soda).await,
        10,
        "a half-paid table moves no stock"
    );
    assert_eq!(
        refused(
            db::close_till_session(
                &pool,
                &cafe.host,
                key(),
                "req",
                cafe.till_session,
                k(12_750)
            )
            .await
        ),
        "open_bills_remain"
    );
    assert_eq!(
        refused(void(&cafe.waiter, second, "changed mind").await),
        "bill_has_tender",
        "no part is voided once any part has a tender"
    );

    let last = succeeded(pay(&cafe.host, second, 2_750).await);
    assert!(
        last["receipt_number"]
            .as_str()
            .unwrap()
            .ends_with("-000002"),
        "{last}"
    );
    assert_eq!(order_status(&cafe.waiter, order).await, "closed");
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 8);

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'restaurant_bill.completed' AND aggregate_id = ANY($2)",
    )
    .bind(cafe.org.as_uuid())
    .bind(vec![first, second])
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(events, 2, "one completion a part");
}

#[tokio::test]
async fn v5_voiding_a_part_voids_the_whole_split_and_reopens_the_order() {
    let cafe = cafe(830).await;
    let order = new_order(&cafe).await;
    let bills = parts(&succeeded(
        split(&cafe.waiter, order, BillSplit::Equal(3)).await,
    ));
    assert_eq!(
        refused(split(&cafe.waiter, order, BillSplit::Equal(2)).await),
        "order_not_open",
        "no re-split while a split is live"
    );
    assert_eq!(
        refused(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", order).await),
        "order_not_open"
    );

    let voided = succeeded(
        void(
            &cafe.waiter,
            uuid(&bills[1], "bill_id"),
            "split differently",
        )
        .await,
    );
    assert_eq!(voided["status"], "voided");
    for bill in &bills {
        let now = db::get_bill(&pool().await, &cafe.waiter, uuid(bill, "bill_id"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(now["status"], "voided");
        assert_eq!(now["void_reason"], "split differently");
    }
    assert_eq!(order_status(&cafe.waiter, order).await, "open");

    // Billed anew, whole this time.
    let whole = succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", order).await);
    assert_eq!(whole["total_minor"], 5_500);
    assert!(whole["split"].is_null());
}

#[tokio::test]
async fn v5_a_split_is_refused_unless_its_parts_fit_the_order() {
    let cafe = cafe(840).await;
    let pool = pool().await;
    let order = new_order(&cafe).await;
    for (how, code) in [
        (BillSplit::Equal(1), "split_parts_invalid"),
        (BillSplit::Equal(21), "split_parts_invalid"),
        (BillSplit::Lines(vec![vec![1, 2]]), "split_parts_invalid"),
        (
            BillSplit::Lines(vec![vec![1], vec![]]),
            "split_lines_mismatch",
        ),
        (
            BillSplit::Lines(vec![vec![1], vec![1, 2]]),
            "split_lines_mismatch",
        ),
        (
            BillSplit::Lines(vec![vec![1], vec![3]]),
            "split_lines_mismatch",
        ),
        (BillSplit::Lines(vec![vec![1]; 2]), "split_lines_mismatch"),
    ] {
        assert_eq!(
            refused(split(&cafe.waiter, order, how.clone()).await),
            code,
            "{how:?}"
        );
    }
    // A removed line is no longer the order's.
    succeeded(db::remove_order_line(&pool, &cafe.waiter, key(), "req", order, 2).await);
    assert_eq!(
        refused(
            split(
                &cafe.waiter,
                order,
                BillSplit::Lines(vec![vec![1], vec![2]])
            )
            .await
        ),
        "split_lines_mismatch"
    );
    assert_eq!(order_status(&cafe.waiter, order).await, "open");

    // K0.19 can't go into 20 parts of at least 1 ngwee.
    let mint = product(cafe.org, "Mint", 19).await;
    let small = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", small, None).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", small, mint, 1).await);
    assert_eq!(
        refused(split(&cafe.waiter, small, BillSplit::Equal(20)).await),
        "split_too_small"
    );
    succeeded(split(&cafe.waiter, small, BillSplit::Equal(19)).await);

    let empty = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", empty, None).await);
    assert_eq!(
        refused(split(&cafe.waiter, empty, BillSplit::Equal(2)).await),
        "order_empty"
    );
    assert_eq!(
        refused(split(&cafe.waiter, Uuid::now_v7(), BillSplit::Equal(2)).await),
        "order_not_found"
    );
}

#[tokio::test]
async fn v5_a_split_retry_returns_the_same_parts_and_another_body_is_refused() {
    let cafe = cafe(850).await;
    let pool = pool().await;
    let order = new_order(&cafe).await;
    let same = key();
    let first = succeeded(
        db::produce_split_bill(&pool, &cafe.waiter, same, "req", order, BillSplit::Equal(2)).await,
    );
    let again = succeeded(
        db::produce_split_bill(&pool, &cafe.waiter, same, "req", order, BillSplit::Equal(2)).await,
    );
    assert_eq!(first, again);
    let other =
        db::produce_split_bill(&pool, &cafe.waiter, same, "req", order, BillSplit::Equal(3)).await;
    assert!(
        matches!(other, Err(CommandError::IdempotencyConflict)),
        "{other:?}"
    );
}

#[tokio::test]
async fn v5_splits_are_refused_outside_restaurant_and_at_another_till() {
    let cafe = cafe(860).await;
    let pool = pool().await;
    let order = new_order(&cafe).await;
    let options = options().await;
    let other_till = testing::seed_till(&options, cafe.org).await;
    let elsewhere = at_till(
        &pool,
        &member(cafe.org, 869, "cashier").await,
        cafe.org,
        other_till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &elsewhere, key(), "req", other_till, k(0)).await);
    assert_eq!(
        refused(split(&elsewhere, order, BillSplit::Equal(2)).await),
        "order_not_found"
    );

    testing::seed_product(&options, cafe.org, Product::Retail).await;
    assert_eq!(
        refused(split(&cafe.waiter, order, BillSplit::Equal(2)).await),
        "product_not_enabled"
    );
}
