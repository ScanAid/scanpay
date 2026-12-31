//! Stock (Phase 2; POS-13; decided by Mwapsam 21 Dec 2026) against real
//! PostgreSQL with the real roles: tracking a product from an opening count,
//! receiving and adjusting, sales and returns moving it in their own
//! transactions, and who may see and change it.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_stock_test`. Each
//! test seeds its own users, organization, till and products.

use scanpay_retail::{
    db::{self, ProductReader, SaleLineRequest},
    domain::{
        product::ProductFilter,
        refund::ReturnLine,
        sale::ClientFigures,
        stock::{RecordedKind, RecordedMovement},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::OrganizationId;
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::*;

async fn track(who: &SignedIn, product: Uuid, count: i64) -> Result<Completed, CommandError> {
    db::start_stock_tracking(&pool().await, who, key(), "req-stock", product, count).await
}

fn received(quantity: i64) -> RecordedMovement {
    RecordedMovement::parse(RecordedKind::Received, quantity, None).unwrap()
}

fn adjusted(quantity: i64, reason: &str) -> RecordedMovement {
    RecordedMovement::parse(RecordedKind::Adjustment, quantity, Some(reason)).unwrap()
}

async fn record(
    who: &SignedIn,
    product: Uuid,
    movement: &RecordedMovement,
) -> Result<Completed, CommandError> {
    db::record_stock_movement(&pool().await, who, key(), "req-stock", product, movement).await
}

/// What the product list says is on hand; `None` when it isn't tracked.
async fn on_hand(who: &SignedIn, product: Uuid) -> Option<i64> {
    db::list_products(
        &pool().await,
        ProductReader::Member(who),
        None,
        100,
        &ProductFilter::default(),
    )
    .await
    .unwrap()
    .products
    .into_iter()
    .find(|p| p.product_id == product)
    .unwrap()
    .stock_on_hand
}

/// The product's movements, newest first, as (kind, quantity, on hand).
async fn history(who: &SignedIn, product: Uuid) -> Vec<(String, i64, i64)> {
    db::list_stock_movements(&pool().await, who, product, None, 100)
        .await
        .unwrap()
        .movements
        .iter()
        .map(|m| {
            (
                m["kind"].as_str().unwrap().to_owned(),
                m["quantity"].as_i64().unwrap(),
                m["on_hand"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn step(kind: &str, quantity: i64, on_hand: i64) -> (String, i64, i64) {
    (kind.to_owned(), quantity, on_hand)
}

/// The org's audit records for `action`, as (outcome, reason).
async fn audits(org: OrganizationId, action: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT outcome, reason FROM shared.audit_records \
         WHERE organization_id = $1 AND action = $2 AND outcome = 'succeeded' \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(action)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

/// The org's refused audit records for `action`, as (outcome, refusal code).
async fn refusals(org: OrganizationId, action: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT outcome, refusal_code FROM shared.audit_records \
         WHERE organization_id = $1 AND action = $2 ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(action)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn pos13_a_product_is_tracked_from_its_opening_count_and_not_before() {
    let shop = shop(1).await;
    assert_eq!(on_hand(&shop.owner, shop.soda).await, None);
    assert_eq!(
        refused(record(&shop.owner, shop.soda, &received(5)).await),
        "stock_not_tracked"
    );
    let pool = pool().await;
    let k = key();
    let start = |count| db::start_stock_tracking(&pool, &shop.owner, k, "req", shop.soda, count);
    let started = succeeded(start(12).await);
    assert_eq!(uuid(&started, "product_id"), shop.soda);
    assert_eq!(started["stock_on_hand"], 12);
    let again = start(12).await.unwrap();
    assert!(again.replayed);
    assert!(matches!(
        start(13).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(
        refused(track(&shop.owner, shop.soda, 3).await),
        "stock_already_tracked"
    );
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(12));
    assert_eq!(on_hand(&shop.owner, shop.bread).await, None);
    assert_eq!(
        history(&shop.owner, shop.soda).await,
        [step("opening_count", 12, 12)]
    );
}

#[tokio::test]
async fn pos13_receiving_and_adjusting_move_the_level_and_an_adjustment_is_audited_with_its_reason()
{
    let shop = shop(10).await;
    succeeded(track(&shop.owner, shop.soda, 2).await);
    let pool = pool().await;
    let k = key();
    let ten = received(10);
    let receive = || db::record_stock_movement(&pool, &shop.manager_in, k, "req", shop.soda, &ten);
    let got = succeeded(receive().await);
    assert_eq!(
        (&got["kind"], &got["quantity"], &got["on_hand"]),
        (&Value::from("received"), &Value::from(10), &Value::from(12))
    );
    assert_eq!(got["recorded_by_user_id"], shop.manager.user_id.to_string());
    assert!(
        receive().await.unwrap().replayed,
        "a retry receives nothing"
    );

    let broken = succeeded(record(&shop.owner, shop.soda, &adjusted(-3, "Broken")).await);
    assert_eq!(broken["reason"], "Broken");
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(9));
    assert_eq!(
        audits(shop.org, "record_stock_movement").await,
        [
            ("succeeded".to_owned(), None),
            ("succeeded".to_owned(), Some("Broken".to_owned()))
        ]
    );
}

#[tokio::test]
async fn pos13_a_completed_sale_takes_out_what_it_sold_even_below_zero() {
    let shop = shop(20).await;
    succeeded(track(&shop.owner, shop.soda, 4).await);
    // Soda on two lines is one movement; the bread isn't tracked.
    let sale = sell(
        &shop,
        &[(shop.soda, 2), (shop.bread, 1), (shop.soda, 1)],
        7_000,
    )
    .await;
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(1));
    assert_eq!(on_hand(&shop.owner, shop.bread).await, None);
    sell(&shop, &[(shop.soda, 3)], 4_500).await;
    assert_eq!(
        history(&shop.owner, shop.soda).await,
        [
            step("sale", -3, -2),
            step("sale", -3, 1),
            step("opening_count", 4, 4)
        ],
        "a wrong count never stops a sale"
    );
    let page = db::list_stock_movements(&pool().await, &shop.owner, shop.soda, None, 100)
        .await
        .unwrap();
    assert_eq!(uuid(&page.movements[1], "sale_id"), sale);
    assert_eq!(
        page.movements[1]["recorded_by_user_id"],
        shop.cashier_user.user_id.to_string()
    );
}

#[tokio::test]
async fn pos13_an_open_or_voided_sale_moves_nothing() {
    let shop = shop(30).await;
    succeeded(track(&shop.owner, shop.soda, 4).await);
    let pool = pool().await;
    let sale = Uuid::now_v7();
    let lines = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool, &shop.cashier, "req", sale, &lines).await);
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(4));
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", sale, "Left").await);
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(4));
}

#[tokio::test]
async fn pos13_a_return_restocks_only_the_lines_its_recorder_says() {
    let shop = shop(40).await;
    succeeded(track(&shop.owner, shop.soda, 10).await);
    succeeded(track(&shop.owner, shop.bread, 10).await);
    let sale = sell(&shop, &[(shop.soda, 3), (shop.bread, 2)], 9_500).await;
    let line = |line_no, quantity, restock| ReturnLine {
        line_no,
        quantity,
        restock,
    };
    let returned = return_lines(&shop, sale, &[line(1, 2, true), line(2, 1, false)]).await;
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(9));
    assert_eq!(on_hand(&shop.owner, shop.bread).await, Some(8));
    let read = db::read_return(&pool().await, db::SaleReader::Member(&shop.owner), returned)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (&read["lines"][0]["restock"], &read["lines"][1]["restock"]),
        (&Value::from(true), &Value::from(false))
    );
    let newest = db::list_stock_movements(&pool().await, &shop.owner, shop.soda, None, 1)
        .await
        .unwrap();
    assert_eq!(uuid(&newest.movements[0], "return_id"), returned);
}

/// Whether the return's first line says its goods went back on the shelf.
async fn restocked(who: &SignedIn, return_id: Uuid) -> Value {
    db::read_return(&pool().await, db::SaleReader::Member(who), return_id)
        .await
        .unwrap()
        .unwrap()["lines"][0]["restock"]
        .clone()
}

#[tokio::test]
async fn pos13_a_return_restocks_when_the_product_is_tracked_now_and_says_whether_it_did() {
    let shop = shop(110).await;
    let line = ReturnLine {
        line_no: 1,
        quantity: 2,
        restock: true,
    };

    // Never tracked: nothing moves, and the return doesn't claim it did, not
    // even once tracking starts later.
    let sale = sell(&shop, &[(shop.bread, 2)], 5_000).await;
    let returned = return_lines(&shop, sale, &[line]).await;
    assert_eq!(restocked(&shop.owner, returned).await, false);
    assert_eq!(on_hand(&shop.owner, shop.bread).await, None);
    succeeded(track(&shop.owner, shop.bread, 7).await);
    assert_eq!(restocked(&shop.owner, returned).await, false);
    assert_eq!(history(&shop.owner, shop.bread).await.len(), 1);

    // Sold before tracking began: the count was taken while the customer had
    // them, so goods coming back on the shelf add to it.
    let sale = sell(&shop, &[(shop.soda, 5)], 7_500).await;
    succeeded(track(&shop.owner, shop.soda, 10).await);
    let returned = return_lines(&shop, sale, &[line]).await;
    assert_eq!(restocked(&shop.owner, returned).await, true);
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(12));
    assert_eq!(
        history(&shop.owner, shop.soda).await[0],
        step("return", 2, 12)
    );

    // Sold while tracked, but tracking has since stopped: nothing moves, and
    // the return says so; the next count starts afresh.
    let sale = sell(&shop, &[(shop.soda, 3)], 4_500).await;
    assert_eq!(on_hand(&shop.owner, shop.soda).await, Some(9));
    let stopped =
        db::stop_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda).await;
    succeeded(stopped);
    let returned = return_lines(&shop, sale, &[line]).await;
    assert_eq!(restocked(&shop.owner, returned).await, false);
    let restarted = succeeded(track(&shop.owner, shop.soda, 4).await);
    assert_eq!(restarted["stock_on_hand"], 4);
    assert_eq!(history(&shop.owner, shop.soda).await[0].0, "opening_count");

    // Sold while tracked, then stopped and restarted with a new count before
    // the return: the new count left them out too, so they add to it.
    let sale = sell(&shop, &[(shop.bread, 3)], 7_500).await;
    assert_eq!(on_hand(&shop.owner, shop.bread).await, Some(4));
    let stopped =
        db::stop_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.bread).await;
    succeeded(stopped);
    succeeded(track(&shop.owner, shop.bread, 6).await);
    let returned = return_lines(&shop, sale, &[line]).await;
    assert_eq!(restocked(&shop.owner, returned).await, true);
    assert_eq!(on_hand(&shop.owner, shop.bread).await, Some(8));
    assert_eq!(
        history(&shop.owner, shop.bread).await[0],
        step("return", 2, 8)
    );
}

#[tokio::test]
async fn pos13_restocking_is_part_of_what_a_returns_key_stands_for() {
    let shop = shop(50).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let pool = pool().await;
    let k = key();
    let record = |restock| {
        let lines = [ReturnLine {
            line_no: 1,
            quantity: 1,
            restock,
        }];
        let (pool, who) = (pool.clone(), shop.owner.clone());
        async move { db::record_return(&pool, &who, k, "req", sale, &lines, "Damaged").await }
    };
    succeeded(record(false).await);
    assert!(record(false).await.unwrap().replayed);
    assert!(matches!(
        record(true).await,
        Err(CommandError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn pos13_tracking_stops_and_starts_again_with_a_new_count() {
    let shop = shop(60).await;
    let pool = pool().await;
    let stop = || db::stop_stock_tracking(&pool, &shop.owner, key(), "req", shop.soda);
    assert_eq!(refused(stop().await), "stock_not_tracked");
    succeeded(track(&shop.owner, shop.soda, 5).await);
    let stopped = succeeded(stop().await);
    assert_eq!(stopped["stock_on_hand"], Value::Null);
    assert_eq!(on_hand(&shop.owner, shop.soda).await, None);
    assert_eq!(refused(stop().await), "stock_not_tracked");
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let restarted = succeeded(track(&shop.owner, shop.soda, 3).await);
    assert_eq!(restarted["stock_on_hand"], 3);
    assert_eq!(
        history(&shop.owner, shop.soda).await,
        [step("opening_count", -2, 3), step("opening_count", 5, 5)],
        "sales made while it wasn't tracked are not counted"
    );
}

#[tokio::test]
async fn dec31_only_an_owner_or_manager_changes_stock_and_a_cashier_reads_no_history() {
    let shop = shop(70).await;
    let pool = pool().await;
    succeeded(track(&shop.manager_in, shop.soda, 5).await);
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    let finance = member(shop.org, 75, "finance").await;
    let viewer = member(shop.org, 76, "viewer").await;
    let finance = signed_in(&pool, &finance, shop.org).await;
    let viewer = signed_in(&pool, &viewer, shop.org).await;
    for who in [&cashier, &finance, &viewer] {
        assert_eq!(refused(track(who, shop.bread, 1).await), "not_permitted");
        assert_eq!(
            refused(record(who, shop.soda, &adjusted(1, "x")).await),
            "not_permitted"
        );
        let stop = db::stop_stock_tracking(&pool, who, key(), "req", shop.soda).await;
        assert_eq!(refused(stop), "not_permitted");
        assert_eq!(on_hand(who, shop.soda).await, Some(5), "every role sees it");
    }
    assert_eq!(
        refusals(shop.org, "record_stock_movement").await,
        vec![("refused".to_owned(), Some("not_permitted".to_owned())); 3],
        "a refused adjustment is audited"
    );
    for who in [&finance, &viewer] {
        assert_eq!(history(who, shop.soda).await.len(), 1);
    }
    let history = db::list_stock_movements(&pool, &cashier, shop.soda, None, 10).await;
    assert!(matches!(
        history,
        Err(CommandError::Refused("not_permitted"))
    ));
}

#[tokio::test]
async fn r08_another_organizations_product_is_unknown() {
    let (a, b) = (shop(80).await, shop(85).await);
    succeeded(track(&a.owner, a.soda, 5).await);
    let pool = pool().await;
    assert_eq!(
        refused(track(&b.owner, a.soda, 1).await),
        "product_not_found"
    );
    assert_eq!(
        refused(record(&b.owner, a.soda, &received(1)).await),
        "product_not_found"
    );
    assert_eq!(
        refused(db::stop_stock_tracking(&pool, &b.owner, key(), "req", a.soda).await),
        "product_not_found"
    );
    let history = db::list_stock_movements(&pool, &b.owner, a.soda, None, 10).await;
    assert!(matches!(
        history,
        Err(CommandError::Refused("product_not_found"))
    ));
    assert_eq!(on_hand(&a.owner, a.soda).await, Some(5));
}

#[tokio::test]
async fn pos13_the_history_pages_newest_first() {
    let shop = shop(90).await;
    let pool = pool().await;
    succeeded(track(&shop.owner, shop.soda, 0).await);
    for quantity in 1..=4 {
        succeeded(record(&shop.owner, shop.soda, &received(quantity)).await);
    }
    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = db::list_stock_movements(&pool, &shop.owner, shop.soda, before, 2)
            .await
            .unwrap();
        assert!(page.movements.len() <= 2);
        seen.extend(
            page.movements
                .iter()
                .map(|m| m["quantity"].as_i64().unwrap()),
        );
        before = page.next_cursor;
        if before.is_none() {
            break;
        }
    }
    assert_eq!(seen, [4, 3, 2, 1, 0]);
}

/// Sells one of each of `products` at `cashier`'s till, in that order.
async fn quick_sale(cashier: &Cashier, products: [Uuid; 2]) {
    let pool = pool().await;
    let sale = Uuid::now_v7();
    let lines = products.map(|product_id| SaleLineRequest {
        product_id,
        quantity: 1,
    });
    succeeded(db::create_sale(&pool, cashier, "req", sale, &lines).await);
    let figures = ClientFigures {
        payable: k(4_000),
        cash_received: k(4_000),
        change: k(0),
    };
    succeeded(db::tender_sale(&pool, cashier, key(), "req", sale, figures).await);
}

#[tokio::test]
async fn pos13_two_tills_selling_the_same_products_at_once_never_lose_a_unit_or_deadlock() {
    let shop = shop(100).await;
    let pool = pool().await;
    succeeded(track(&shop.owner, shop.soda, 100).await);
    succeeded(track(&shop.owner, shop.bread, 100).await);
    let till = testing::seed_till(&options().await, shop.org).await;
    let second = member(shop.org, 105, "cashier").await;
    let second = at_till(&pool, &second, shop.org, till).await;
    succeeded(db::open_till_session(&pool, &second, key(), "req", till, k(0)).await);
    let (soda, bread) = (shop.soda, shop.bread);
    tokio::join!(
        async {
            for _ in 0..10 {
                quick_sale(&shop.cashier, [soda, bread]).await;
            }
        },
        async {
            for _ in 0..10 {
                quick_sale(&second, [bread, soda]).await;
            }
        },
        async {
            for _ in 0..10 {
                succeeded(record(&shop.owner, soda, &received(1)).await);
            }
        },
    );
    assert_eq!(on_hand(&shop.owner, soda).await, Some(90));
    assert_eq!(on_hand(&shop.owner, bread).await, Some(80));
}
