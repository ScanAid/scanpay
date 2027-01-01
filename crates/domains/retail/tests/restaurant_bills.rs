//! V5 (decided 26 Dec 2026): Restaurant bills, at a till. A bill is the
//! money: produced from an open order by any cashier at its till, it freezes
//! the order's lines, prices and tax; the till session's opener takes its
//! tenders, by a sale's rules; the covering tender pays it, issues its
//! receipt number from the till's series, closes the order and takes stock
//! out. Before any tender its producer, or anyone at the till holding
//! `till.manage`, voids it with a reason, which reopens the order. Against
//! real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_restaurant_bills_test`.

use scanpay_retail::{
    db,
    domain::{
        restaurant::TableName,
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::TaxRate,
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
    till: Uuid,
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
        till,
        till_session: uuid(&opened, "till_session_id"),
        soda: product(org, "Soda", 1_500).await,
        bread: product(org, "Bread", 2_500).await,
    }
}

/// An open order with two sodas and a bread (K55), by the waiter.
async fn new_order(cafe: &Cafe, table: Option<Uuid>) -> Uuid {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, table).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 2).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.bread, 1).await);
    order
}

async fn produce(who: &Cashier, order: Uuid) -> Result<Completed, CommandError> {
    db::produce_bill(&pool().await, who, key(), "req", order).await
}

fn cash(payable: i64, received: i64, change: i64) -> TenderIntent {
    TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(received),
            change: k(change),
        },
    }
}

async fn tender(
    who: &Cashier,
    bill: Uuid,
    intent: TenderIntent,
    split: bool,
) -> Result<Completed, CommandError> {
    db::tender_bill(&pool().await, who, key(), "req", bill, intent, split).await
}

async fn void(who: &Cashier, bill: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::void_bill(&pool().await, who, key(), "req", bill, reason).await
}

async fn read_order(who: &Cashier, order: Uuid) -> Value {
    db::get_order(&pool().await, who, order)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn v5_a_bill_freezes_the_orders_live_lines_and_the_order_is_billed() {
    let cafe = cafe(600).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    // The bread's quantity goes to 2, then a soda line is added and removed:
    // the bill takes the lines as they stand.
    succeeded(db::set_order_line_quantity(&pool, &cafe.waiter, key(), "req", order, 2, 2).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 5).await);
    succeeded(db::remove_order_line(&pool, &cafe.waiter, key(), "req", order, 3).await);

    let bill = succeeded(produce(&cafe.waiter, order).await);
    assert_eq!(bill["status"], "open");
    assert_eq!(uuid(&bill, "order_id"), order);
    assert_eq!(bill["total_minor"], 8_000);
    assert_eq!(bill["paid_minor"], 0);
    assert_eq!(bill["remaining_minor"], 8_000);
    assert!(bill["tax"].is_null(), "no rate set, no breakdown");
    assert!(bill["receipt_number"].is_null());
    let lines = bill["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["quantity"], 2);
    assert_eq!(lines[0]["line_total_minor"], 3_000);
    assert_eq!(lines[1]["product_name"], "Bread");
    assert_eq!(lines[1]["quantity"], 2);
    assert_eq!(read_order(&cafe.waiter, order).await["status"], "billed");

    // A price change now never reaches the bill.
    sqlx::query(
        "UPDATE retail.products SET unit_price_minor = 9999, version = version + 1 WHERE id = $1",
    )
    .bind(cafe.soda)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let again = db::get_bill(&pool, &cafe.waiter, uuid(&bill, "bill_id"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again["total_minor"], 8_000);
}

#[tokio::test]
async fn v5_a_bill_keeps_the_tax_rate_in_force_when_it_is_produced() {
    let cafe = cafe(610).await;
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
    let order = new_order(&cafe, None).await;
    let bill = succeeded(produce(&cafe.waiter, order).await);
    assert_eq!(bill["tax"]["rate_percent"], "16.00");
    assert_eq!(bill["tax"]["tax_minor"], 759);
    assert_eq!(bill["tax"]["net_minor"], 4_741);
}

#[tokio::test]
async fn v5_producing_a_bill_is_refused_for_an_empty_cancelled_or_billed_order() {
    let cafe = cafe(620).await;
    let pool = pool().await;
    let empty = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", empty, None).await);
    assert_eq!(refused(produce(&cafe.waiter, empty).await), "order_empty");
    succeeded(db::cancel_order(&pool, &cafe.waiter, key(), "req", empty, "mistake").await);
    assert_eq!(
        refused(produce(&cafe.waiter, empty).await),
        "order_not_open"
    );
    let order = new_order(&cafe, None).await;
    succeeded(produce(&cafe.waiter, order).await);
    assert_eq!(
        refused(produce(&cafe.waiter, order).await),
        "order_not_open"
    );
    assert_eq!(
        refused(produce(&cafe.waiter, Uuid::now_v7()).await),
        "order_not_found"
    );
}

#[tokio::test]
async fn v5_a_bill_retry_returns_the_same_bill() {
    let cafe = cafe(630).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let same = key();
    let first = succeeded(db::produce_bill(&pool, &cafe.waiter, same, "req", order).await);
    let again = succeeded(db::produce_bill(&pool, &cafe.waiter, same, "req", order).await);
    assert_eq!(first, again);
}

#[tokio::test]
async fn v5_a_billed_order_takes_no_line_changes_and_is_not_cancelled() {
    let cafe = cafe(640).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    succeeded(produce(&cafe.waiter, order).await);
    assert_eq!(
        refused(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 1).await),
        "order_not_open"
    );
    assert_eq!(
        refused(db::cancel_order(&pool, &cafe.waiter, key(), "req", order, "no").await),
        "order_not_open"
    );
}

#[tokio::test]
async fn v5_one_cash_tender_pays_the_bill_issues_its_receipt_and_closes_the_order() {
    let cafe = cafe(650).await;
    let table = succeeded(
        db::create_restaurant_table(
            &pool().await,
            &cafe.owner,
            key(),
            "req",
            &TableName::parse("T1").unwrap(),
            None,
        )
        .await,
    );
    let table = uuid(&table, "table_id");
    let order = new_order(&cafe, Some(table)).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");

    let paid = succeeded(tender(&cafe.host, bill, cash(5_500, 6_000, 500), false).await);
    assert_eq!(paid["status"], "paid");
    assert_eq!(paid["paid_minor"], 5_500);
    assert_eq!(paid["remaining_minor"], 0);
    let number = paid["receipt_number"].as_str().unwrap().to_owned();
    assert!(
        number.starts_with("B01-") && number.ends_with("-000001"),
        "{number}"
    );
    assert_eq!(paid["tenders"][0]["cash_received_minor"], 6_000);
    assert_eq!(paid["tenders"][0]["change_minor"], 500);
    assert_eq!(read_order(&cafe.waiter, order).await["status"], "closed");

    // The till keeps K55 of it, and the table is free again.
    let kept: i64 = sqlx::query_scalar(
        "SELECT sum(amount_minor)::bigint FROM retail.cash_movements \
         WHERE till_session_id = $1 AND kind = 'bill_in'",
    )
    .bind(cafe.till_session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(kept, 5_500);
    succeeded(
        db::open_order(
            &pool().await,
            &cafe.waiter,
            "req",
            Uuid::now_v7(),
            Some(table),
        )
        .await,
    );

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'restaurant_bill.completed' AND aggregate_id = $2",
    )
    .bind(cafe.org.as_uuid())
    .bind(bill)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(events, 1);

    // The next bill at this till takes the next number in the series.
    let next = new_order(&cafe, None).await;
    let next_bill = uuid(&succeeded(produce(&cafe.waiter, next).await), "bill_id");
    let next_paid = succeeded(tender(&cafe.host, next_bill, cash(5_500, 5_500, 0), false).await);
    assert!(
        next_paid["receipt_number"]
            .as_str()
            .unwrap()
            .ends_with("-000002"),
        "{next_paid}"
    );
}

#[tokio::test]
async fn v5_a_tender_retry_returns_the_same_answer() {
    let cafe = cafe(660).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    let same = key();
    let first = succeeded(
        db::tender_bill(
            &pool,
            &cafe.host,
            same,
            "req",
            bill,
            cash(5_500, 5_500, 0),
            false,
        )
        .await,
    );
    let again = succeeded(
        db::tender_bill(
            &pool,
            &cafe.host,
            same,
            "req",
            bill,
            cash(5_500, 5_500, 0),
            false,
        )
        .await,
    );
    assert_eq!(first, again);
}

#[tokio::test]
async fn v5_tender_refusals_are_stored_and_the_bill_stays_open() {
    let cafe = cafe(670).await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    for (intent, code) in [
        (cash(5_000, 6_000, 1_000), "total_mismatch"),
        (cash(5_500, 6_000, 400), "change_mismatch"),
        (cash(5_500, 5_000, 0), "underpaid"),
    ] {
        assert_eq!(refused(tender(&cafe.host, bill, intent, false).await), code);
    }
    let card = TenderIntent {
        payable: k(5_500),
        amount: None,
        kind: TenderKind::Recorded {
            method: RecordedMethod::Card,
            reference: None,
        },
    };
    assert_eq!(
        refused(tender(&cafe.host, bill, card, false).await),
        "tender_kind_disabled"
    );
    assert_eq!(
        refused(tender(&cafe.waiter, bill, cash(5_500, 5_500, 0), false).await),
        "not_permitted",
        "only the till session's opener takes tenders"
    );
    assert_eq!(
        refused(tender(&cafe.host, Uuid::now_v7(), cash(5_500, 5_500, 0), false).await),
        "bill_not_found"
    );
    let still = db::get_bill(&pool().await, &cafe.host, bill)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still["status"], "open");
    succeeded(tender(&cafe.host, bill, cash(5_500, 5_500, 0), false).await);
    assert_eq!(
        refused(tender(&cafe.host, bill, cash(5_500, 5_500, 0), false).await),
        "bill_not_open"
    );
}

#[tokio::test]
async fn v32_cash_pays_a_whole_bill_never_what_a_card_left() {
    let cafe = cafe(680).await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    let recorded = |method, amount| TenderIntent {
        payable: k(5_500),
        amount,
        kind: TenderKind::Recorded {
            method,
            reference: Some("AUTH-7".into()),
        },
    };
    let some_cash = TenderIntent {
        amount: Some(k(2_000)),
        ..cash(5_500, 2_000, 0)
    };
    assert_eq!(
        refused(tender(&cafe.host, bill, some_cash, true).await),
        "split_tender_not_allowed"
    );
    let card = recorded(RecordedMethod::Card, Some(k(2_000)));
    let part = succeeded(tender(&cafe.host, bill, card, true).await);
    assert_eq!(part["status"], "open");
    assert_eq!(part["remaining_minor"], 3_500);
    for rest in [
        cash(5_500, 4_000, 500),
        recorded(RecordedMethod::BankTransfer, None),
    ] {
        assert_eq!(
            refused(tender(&cafe.host, bill, rest, true).await),
            "split_tender_not_allowed"
        );
    }
    let rest = recorded(RecordedMethod::MobileMoney, None);
    let paid = succeeded(tender(&cafe.host, bill, rest, true).await);
    assert_eq!(paid["status"], "paid");
    let kept: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE till_session_id = $1 AND kind = 'bill_in'",
    )
    .bind(cafe.till_session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(kept, 0, "a recorded tender moves no cash");
}

#[tokio::test]
async fn v5_a_paid_bill_takes_its_tracked_products_out_of_stock() {
    let cafe = cafe(690).await;
    let pool = pool().await;
    succeeded(db::start_stock_tracking(&pool, &cafe.owner, key(), "req", cafe.soda, 10).await);
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    assert_eq!(
        on_hand(cafe.org, cafe.soda).await,
        10,
        "producing a bill moves no stock"
    );
    succeeded(tender(&cafe.host, bill, cash(5_500, 5_500, 0), false).await);
    assert_eq!(on_hand(cafe.org, cafe.soda).await, 8);
}

#[tokio::test]
async fn v5_a_void_reopens_the_order_which_can_be_billed_again() {
    let cafe = cafe(700).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    assert_eq!(
        refused(void(&cafe.waiter, bill, "  ").await),
        "reason_required"
    );
    let voided = succeeded(void(&cafe.waiter, bill, "wrong table").await);
    assert_eq!(voided["status"], "voided");
    assert_eq!(voided["void_reason"], "wrong table");
    assert_eq!(read_order(&cafe.waiter, order).await["status"], "open");
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 1).await);
    let second = succeeded(produce(&cafe.waiter, order).await);
    assert_eq!(second["total_minor"], 7_000);
    assert_ne!(uuid(&second, "bill_id"), bill);
    assert_eq!(
        refused(void(&cafe.waiter, bill, "again").await),
        "bill_not_open"
    );
}

#[tokio::test]
async fn v5_only_the_producer_or_a_manager_at_the_till_voids_and_never_after_a_tender() {
    let cafe = cafe(710).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    assert_eq!(
        refused(void(&cafe.host, bill, "not mine").await),
        "void_not_allowed"
    );
    let manager = at_till(
        &pool,
        &member(cafe.org, 719, "manager").await,
        cafe.org,
        cafe.till,
    )
    .await;
    succeeded(void(&manager, bill, "guest left").await);

    let order2 = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order2, None).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order2, cafe.soda, 2).await);
    let bill2 = uuid(&succeeded(produce(&cafe.waiter, order2).await), "bill_id");
    let part = TenderIntent {
        payable: k(3_000),
        amount: Some(k(1_000)),
        kind: TenderKind::Recorded {
            method: RecordedMethod::Card,
            reference: None,
        },
    };
    succeeded(tender(&cafe.host, bill2, part, true).await);
    assert_eq!(
        refused(void(&cafe.waiter, bill2, "too late").await),
        "bill_has_tender"
    );
}

#[tokio::test]
async fn v5_a_till_session_with_an_unpaid_bill_cannot_close() {
    let cafe = cafe(720).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");
    assert_eq!(
        refused(
            db::close_till_session(
                &pool,
                &cafe.host,
                key(),
                "req",
                cafe.till_session,
                k(10_000)
            )
            .await
        ),
        "open_bills_remain"
    );
    succeeded(tender(&cafe.host, bill, cash(5_500, 5_500, 0), false).await);
    succeeded(
        db::close_till_session(
            &pool,
            &cafe.host,
            key(),
            "req",
            cafe.till_session,
            k(15_500),
        )
        .await,
    );
}

#[tokio::test]
async fn v5_bills_are_refused_outside_restaurant_and_another_tills_bill_is_not_found() {
    let cafe = cafe(730).await;
    let pool = pool().await;
    let order = new_order(&cafe, None).await;
    let bill = uuid(&succeeded(produce(&cafe.waiter, order).await), "bill_id");

    let options = options().await;
    let other_till = testing::seed_till(&options, cafe.org).await;
    let elsewhere = at_till(
        &pool,
        &member(cafe.org, 739, "cashier").await,
        cafe.org,
        other_till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &elsewhere, key(), "req", other_till, k(0)).await);
    assert_eq!(
        refused(tender(&elsewhere, bill, cash(5_500, 5_500, 0), false).await),
        "bill_not_found"
    );
    assert_eq!(
        refused(void(&elsewhere, bill, "no").await),
        "bill_not_found"
    );
    assert!(
        db::get_bill(&pool, &elsewhere, bill)
            .await
            .unwrap()
            .is_none()
    );

    testing::seed_product(&options, cafe.org, Product::Retail).await;
    assert_eq!(
        refused(tender(&cafe.host, bill, cash(5_500, 5_500, 0), false).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(produce(&cafe.waiter, Uuid::now_v7()).await),
        "product_not_enabled"
    );
}

async fn unpaid(who: &Cashier) -> Vec<Uuid> {
    db::list_unpaid_bills(&pool().await, who, None, 50)
        .await
        .unwrap()
        .orders
        .iter()
        .map(|order| uuid(order, "order_id"))
        .collect()
}

/// V5: a till lists the unpaid bills of its own branch, whichever till there
/// they sit at, and never another branch's.
#[tokio::test]
async fn v5_unpaid_bills_are_the_tills_own_branchs() {
    let cafe = cafe(960).await;
    let pool = pool().await;
    let options = options().await;
    let here = new_order(&cafe, None).await;
    succeeded(produce(&cafe.waiter, here).await);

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
    let next_till = testing::seed_till(&options, cafe.org).await;
    let next_user = member(cafe.org, 968, "cashier").await;
    let next = at_till(&pool, &next_user, cafe.org, next_till).await;
    assert_eq!(unpaid(&next).await, vec![here], "same branch, another till");

    let patio_till = testing::seed_till(&options, cafe.org).await;
    sqlx::query("UPDATE retail.tills SET branch_ref = $1 WHERE id = $2")
        .bind(branch)
        .bind(patio_till)
        .execute(&mut conn)
        .await
        .unwrap();
    let patio_user = member(cafe.org, 969, "cashier").await;
    let patio = at_till(&pool, &patio_user, cafe.org, patio_till).await;
    assert_eq!(unpaid(&patio).await, Vec::<Uuid>::new());
    assert_eq!(unpaid(&cafe.host).await, vec![here]);
}
