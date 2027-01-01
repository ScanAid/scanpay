//! Offline sales (Phase 3; POS-21, POS-23; V17 and V28, decided by Mwapsam
//! 25 Dec 2026) against real PostgreSQL with the real roles: a device syncs
//! a cash sale it made without a connection, once, with its provisional
//! receipt reference linked to the final receipt number.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_offline_sales_test`.
//! Each test seeds its own organization.

use scanpay_retail::{
    db::{self, OfflineLine},
    domain::{offline::OFFLINE_MAX_AHEAD_MS, sale::ClientFigures, tax::TaxRate},
};
use scanpay_tx::CommandError;
use serde_json::json;
use sqlx::Connection;
use uuid::Uuid;

mod common;
use common::*;

#[tokio::test]
async fn pos21_a_clean_offline_sale_is_completed_with_its_receipt_and_linked_reference() {
    let shop = offline_shop(10).await;
    let sale = two_sodas(&shop, 5 * HOUR_MS, 17).await;
    let done = succeeded(sync(&shop, &sale).await);

    assert_eq!(done["sale_id"], sale.sale_id.to_string());
    assert_eq!(done["state"], "completed");
    assert_eq!(done["payable_minor"], 3_000);
    assert_eq!(done["provisional_reference"], sale.provisional_ref.as_str());
    let number = done["receipt_number"].as_str().unwrap().to_owned();
    assert!(
        number.starts_with(&format!("B01-{}-", till_code(shop.org).await)),
        "the final number is the normal one: {number}"
    );
    assert_eq!(count("pos_sales", shop.org).await, 1);
    assert_eq!(count("offline_sales", shop.org).await, 1);
    let (kind, minor): (String, i64) = sqlx::query_as(
        "SELECT kind, amount_minor FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'sale_in'",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((kind.as_str(), minor), ("sale_in", 5_000));
    let made: i64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM made_at) * 1000)::bigint FROM retail.offline_sales \
         WHERE organization_id = $1",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(made, sale.made_at_ms, "when the device made it is kept");
}

#[tokio::test]
async fn p11_syncing_the_same_sale_again_replays_and_never_duplicates() {
    let shop = offline_shop(20).await;
    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    let first = succeeded(sync(&shop, &sale).await);
    let again = succeeded(sync(&shop, &sale).await);
    assert_eq!(first, again, "the same answer");
    assert_eq!(count("pos_sales", shop.org).await, 1);
    assert_eq!(count("receipts", shop.org).await, 1);
    assert_eq!(count("tenders", shop.org).await, 1);
    assert_eq!(count("offline_sales", shop.org).await, 1);

    let mut other = sale.clone();
    other.lines[0].quantity = 3;
    other.figures = ClientFigures {
        payable: k(4_500),
        cash_received: k(4_500),
        change: k(0),
    };
    assert!(
        matches!(
            sync(&shop, &other).await,
            Err(CommandError::IdempotencyConflict)
        ),
        "the same sale id with a different sale is refused"
    );
    assert_eq!(count("pos_sales", shop.org).await, 1);
}

#[tokio::test]
async fn v28_a_provisional_reference_names_one_sale_of_one_device() {
    let shop = offline_shop(30).await;
    let first = two_sodas(&shop, HOUR_MS, 5).await;
    succeeded(sync(&shop, &first).await);
    let mut second = two_sodas(&shop, HOUR_MS, 5).await;
    second.provisional_ref = first.provisional_ref.clone();
    assert_eq!(
        refused(sync(&shop, &second).await),
        "provisional_reference_taken"
    );
    assert_eq!(count("pos_sales", shop.org).await, 1, "nothing was created");

    let mut wrong = two_sodas(&shop, HOUR_MS, 6).await;
    wrong.provisional_ref = "P-NOPE-000006".to_owned();
    assert_eq!(
        refused(sync(&shop, &wrong).await),
        "provisional_reference_invalid"
    );
    let mut final_number = two_sodas(&shop, HOUR_MS, 7).await;
    final_number.provisional_ref = format!("B01-{}-000007", till_code(shop.org).await);
    assert_eq!(
        refused(sync(&shop, &final_number).await),
        "provisional_reference_invalid",
        "a final number is not a provisional reference"
    );
}

#[tokio::test]
async fn v17_a_sale_from_the_future_or_with_an_odd_id_is_refused_whole_and_an_old_one_is_held() {
    let shop = offline_shop(40).await;
    let old = two_sodas(&shop, 73 * HOUR_MS, 1).await;
    assert_eq!(
        succeeded(sync(&shop, &old).await)["status"],
        "held_for_review",
        "older than 72 hours waits for review"
    );
    let future = two_sodas(&shop, -10 * 60_000, 2).await;
    assert_eq!(refused(sync(&shop, &future).await), "made_at_invalid");
    let mut skewed = two_sodas(&shop, HOUR_MS, 3).await;
    skewed.sale_id = id_at(skewed.made_at_ms - HOUR_MS);
    assert_eq!(refused(sync(&shop, &skewed).await), "sale_id_invalid");
    assert_eq!(count("pos_sales", shop.org).await, 0);
    assert_eq!(count("offline_sales", shop.org).await, 0);
    assert_eq!(count("held_sales", shop.org).await, 1);
}

#[tokio::test]
async fn pos22_a_changed_price_or_a_deactivated_product_is_held_not_made_a_sale() {
    let shop = offline_shop(50).await;
    let mut changed = two_sodas(&shop, HOUR_MS, 1).await;
    changed.lines[0].unit_price_minor = 1_400;
    changed.figures = ClientFigures {
        payable: k(2_800),
        cash_received: k(2_800),
        change: k(0),
    };
    assert_eq!(
        succeeded(sync(&shop, &changed).await)["reasons"],
        serde_json::json!(["price_changed"])
    );

    sqlx::query("UPDATE retail.products SET active = false, version = version + 1 WHERE id = $1")
        .bind(shop.bread)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let mut gone = two_sodas(&shop, HOUR_MS, 2).await;
    gone.lines[0].product_id = shop.bread;
    gone.lines[0].unit_price_minor = 2_500;
    gone.figures = ClientFigures {
        payable: k(5_000),
        cash_received: k(5_000),
        change: k(0),
    };
    assert_eq!(
        succeeded(sync(&shop, &gone).await)["reasons"],
        serde_json::json!(["product_inactive"])
    );
    assert_eq!(count("pos_sales", shop.org).await, 0);
    assert_eq!(count("held_sales", shop.org).await, 2);
}

#[tokio::test]
async fn pos21_the_servers_figures_are_checked_not_trusted() {
    let shop = offline_shop(60).await;
    let mut wrong = two_sodas(&shop, HOUR_MS, 1).await;
    wrong.figures.payable = k(2_999);
    assert_eq!(refused(sync(&shop, &wrong).await), "total_mismatch");
    let mut short = two_sodas(&shop, HOUR_MS, 2).await;
    short.figures = ClientFigures {
        payable: k(3_000),
        cash_received: k(2_000),
        change: k(0),
    };
    assert_eq!(refused(sync(&shop, &short).await), "underpaid");
    let mut bad_change = two_sodas(&shop, HOUR_MS, 3).await;
    bad_change.figures.change = k(1_000);
    assert_eq!(refused(sync(&shop, &bad_change).await), "change_mismatch");
    assert_eq!(
        count("pos_sales", shop.org).await,
        0,
        "a refusal records no sale"
    );
}

#[tokio::test]
async fn v17_a_line_priced_at_zero_or_over_the_limit_is_refused_not_held() {
    let shop = offline_shop(70).await;
    let mut free = two_sodas(&shop, HOUR_MS, 1).await;
    free.lines.push(OfflineLine {
        product_id: shop.bread,
        quantity: 1,
        unit_price_minor: 0,
    });
    free.figures = ClientFigures {
        payable: k(3_000),
        cash_received: k(3_000),
        change: k(0),
    };
    assert_eq!(refused(sync(&shop, &free).await), "amount_out_of_range");

    let mut dear = two_sodas(&shop, HOUR_MS, 2).await;
    dear.lines[0].unit_price_minor = 100_000_001;
    dear.figures = ClientFigures {
        payable: k(200_000_002),
        cash_received: k(200_000_002),
        change: k(0),
    };
    assert_eq!(refused(sync(&shop, &dear).await), "amount_out_of_range");
    assert_eq!(count("held_sales", shop.org).await, 0, "nothing was held");
}

#[tokio::test]
async fn v17_a_sale_from_a_fast_clock_is_not_refused_for_good() {
    let shop = offline_shop(80).await;
    let fast = two_sodas(&shop, -5 * 60_000, 1).await;
    assert_eq!(refused(sync(&shop, &fast).await), "made_at_invalid");

    // The refusal depends on the server's clock, so it is not stored under
    // the sale id: the same sale, stated at a time that is fine, goes through.
    let mut fixed = fast.clone();
    fixed.made_at_ms = now_ms().await - 60_000;
    assert_eq!(succeeded(sync(&shop, &fixed).await)["state"], "completed");
}

#[tokio::test]
async fn v23_an_offline_sale_takes_the_rate_in_force_when_it_was_made() {
    let shop = offline_shop(90).await;
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &shop.owner,
            key(),
            "req",
            TaxRate::parse_percent("16").unwrap(),
            None,
        )
        .await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let before = two_sodas(&shop, HOUR_MS, 1).await;
    let made_before = succeeded(sync(&shop, &before).await);
    assert!(
        made_before["tax"].is_null(),
        "made before the rate started: no breakdown, {made_before}"
    );
    let after = two_sodas(&shop, 0, 2).await;
    let made_after = succeeded(sync(&shop, &after).await);
    assert_eq!(made_after["tax"]["rate_percent"], "16.00");
}

#[tokio::test]
async fn v28_two_syncs_at_once_with_one_reference_leave_one_sale_and_one_refusal() {
    // clean/clean, held/clean and held/held, each pair sent together.
    for (case, (first_age, second_age)) in [
        (HOUR_MS, HOUR_MS),
        (80 * HOUR_MS, HOUR_MS),
        (80 * HOUR_MS, 81 * HOUR_MS),
    ]
    .into_iter()
    .enumerate()
    {
        let shop = offline_shop(310 + 10 * u32::try_from(case).unwrap()).await;
        let first = two_sodas(&shop, first_age, 7).await;
        let second = two_sodas(&shop, second_age, 7).await;
        assert_eq!(first.provisional_ref, second.provisional_ref);
        let (a, b) = tokio::join!(sync(&shop, &first), sync(&shop, &second));
        let (a, b) = (a.unwrap(), b.unwrap());
        let refusals: Vec<_> = [a, b]
            .into_iter()
            .filter_map(|c| match c.outcome {
                scanpay_tx::Outcome::Refused(code) => Some(code),
                scanpay_tx::Outcome::Succeeded(_) => None,
            })
            .collect();
        assert_eq!(
            refusals,
            ["provisional_reference_taken"],
            "case {case}: one is refused, the other stands"
        );
        assert_eq!(
            count("pos_sales", shop.org).await + count("held_sales", shop.org).await,
            1,
            "case {case}: one reference names one sale"
        );
    }
}

#[tokio::test]
async fn v17_the_two_minute_allowance_is_exact_and_its_refusal_is_not_stored() {
    let shop = offline_shop(400).await;
    let clock = now_ms().await - HOUR_MS;
    let at = |made_at_ms: i64, counter: u32| {
        let shop = &shop;
        async move {
            let mut sale = two_sodas(shop, HOUR_MS, counter).await;
            sale.made_at_ms = made_at_ms;
            sale.sale_id = id_at(made_at_ms);
            sale
        }
    };
    let sync_at = |sale: scanpay_retail::db::OfflineSale| {
        let (pool, cashier) = (pool(), shop.cashier.clone());
        async move { db::sync_sale_at(&pool.await, &cashier, "req", &sale, clock).await }
    };

    // One millisecond too far ahead: refused, and not stored under the id.
    let over = at(clock + OFFLINE_MAX_AHEAD_MS + 1, 1).await;
    assert_eq!(refused(sync_at(over.clone()).await), "made_at_invalid");
    assert_eq!(count("pos_sales", shop.org).await, 0);

    // The same sale id at the last allowed millisecond goes through, and so
    // does one millisecond earlier.
    let mut exact = over.clone();
    exact.made_at_ms = clock + OFFLINE_MAX_AHEAD_MS;
    assert_eq!(succeeded(sync_at(exact).await)["state"], "completed");
    let inside = at(clock + OFFLINE_MAX_AHEAD_MS - 1, 2).await;
    assert_eq!(succeeded(sync_at(inside).await)["state"], "completed");
}

#[tokio::test]
async fn v17_an_offline_sale_made_before_the_opening_count_is_held_not_guessed_at() {
    let shop = offline_shop(360).await;
    let before = two_sodas(&shop, HOUR_MS, 1).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 100).await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // The count's time is when it was recorded, not when the shelf was
    // counted: whether it holds these two sodas is for a person to say.
    let held = succeeded(sync(&shop, &before).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(held["reasons"], json!(["stock_count_unclear"]));
    assert_eq!(
        succeeded(sync(&shop, &before).await),
        held,
        "a retry replays"
    );
    assert_eq!(
        on_hand(shop.org, shop.soda).await,
        100,
        "stock is untouched"
    );
    assert_eq!(count("pos_sales", shop.org).await, 0, "no sale yet");
    assert_eq!(count("held_sales", shop.org).await, 1);
    assert_eq!(
        count("stock_skips", shop.org).await,
        0,
        "nothing is skipped on a guess"
    );

    // A sale made after the count is clear: it completes and takes its units.
    let after = two_sodas(&shop, 0, 2).await;
    succeeded(sync(&shop, &after).await);
    assert_eq!(on_hand(shop.org, shop.soda).await, 98);
    assert_eq!(count("stock_skips", shop.org).await, 0);
}

#[tokio::test]
async fn v17_a_sale_of_an_untracked_product_is_never_held_for_a_count() {
    let shop = offline_shop(364).await;
    // Bread is not tracked at all; a count of soda says nothing about it.
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 100).await,
    );
    let mut sale = two_sodas(&shop, HOUR_MS, 1).await;
    sale.lines[0].product_id = shop.bread;
    sale.lines[0].unit_price_minor = 2_500;
    sale.figures = ClientFigures {
        payable: k(5_000),
        cash_received: k(5_000),
        change: k(0),
    };
    assert_eq!(succeeded(sync(&shop, &sale).await)["state"], "completed");
    assert_eq!(on_hand(shop.org, shop.soda).await, 100);
}

#[tokio::test]
async fn v17_a_recount_that_commits_while_a_sale_syncs_is_not_missed() {
    let shop = offline_shop(370).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 100).await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // Made after the first count, so that count does not cover it.
    let sale = two_sodas(&shop, 0, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // A manager's recount holds the product's level while the sale syncs.
    let mut admin = superuser().await;
    let mut recount = admin.begin().await.unwrap();
    let (org, soda) = (shop.org.as_uuid(), shop.soda);
    sqlx::query(
        "SELECT 1 FROM retail.stock_levels WHERE organization_id = $1 AND product_id = $2 \
         FOR UPDATE",
    )
    .bind(org)
    .bind(soda)
    .execute(&mut *recount)
    .await
    .unwrap();
    let syncing = {
        let (pool, cashier, sale) = (pool().await, shop.cashier.clone(), sale.clone());
        tokio::spawn(async move { db::sync_sale(&pool, &cashier, "req", &sale).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
    for step in [
        "UPDATE retail.stock_levels SET tracked = false, updated_at = clock_timestamp() \
         WHERE organization_id = $1 AND product_id = $2",
        "UPDATE retail.stock_levels SET tracked = true, on_hand = 10, last_seq = last_seq + 1, \
         updated_at = clock_timestamp() WHERE organization_id = $1 AND product_id = $2",
    ] {
        sqlx::query(step)
            .bind(org)
            .bind(soda)
            .execute(&mut *recount)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
           quantity, on_hand_after, recorded_by_user_id, recorded_at, branch_ref) \
         VALUES ($1, $2, $3, 2, 'opening_count', -90, 10, $4, clock_timestamp(), \
                 (SELECT branch_ref FROM retail.stock_levels \
                  WHERE organization_id = $2 AND product_id = $3))",
    )
    .bind(Uuid::now_v7())
    .bind(org)
    .bind(soda)
    .bind(shop.owner_user.user_id)
    .execute(&mut *recount)
    .await
    .unwrap();
    recount.commit().await.unwrap();

    // The sale sees the new count, so it waits for a person; it neither
    // takes the units out of the new count nor skips them on a guess.
    let held = succeeded(syncing.await.unwrap());
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(held["reasons"], json!(["stock_count_unclear"]));
    assert_eq!(on_hand(shop.org, shop.soda).await, 10);
    assert_eq!(count("stock_skips", shop.org).await, 0);
}

fn by_reference(reference: &str) -> db::SaleQuery {
    db::SaleQuery {
        after: None,
        limit: 50,
        till_session_id: None,
        state: None,
        customer_id: None,
        provisional_reference: Some(reference.to_owned()),
        mine: false,
    }
}

#[tokio::test]
async fn pos23_a_synced_sale_is_found_by_the_reference_on_its_provisional_receipt() {
    let shop = offline_shop(460).await;
    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    let other = two_sodas(&shop, HOUR_MS / 2, 2).await;
    succeeded(sync(&shop, &sale).await);
    succeeded(sync(&shop, &other).await);
    // An online sale has no provisional reference.
    let online = sell(&shop, &[(shop.soda, 1)], 1_500).await;

    let page = |reference: String| {
        let owner = shop.owner.clone();
        async move {
            db::list_sales(
                &pool().await,
                db::SaleReader::Member(&owner),
                by_reference(&reference),
            )
            .await
            .unwrap()
        }
    };
    let found = page(sale.provisional_ref.clone()).await;
    assert_eq!(found.sales.len(), 1, "{:?}", found.sales);
    assert_eq!(uuid(&found.sales[0], "sale_id"), sale.sale_id);
    assert_eq!(
        found.sales[0]["provisional_reference"],
        sale.provisional_ref
    );
    assert!(
        found.sales[0]["receipt_number"]
            .as_str()
            .unwrap()
            .starts_with("B01-"),
        "linked to the final number: {}",
        found.sales[0]
    );
    assert!(page("P-NOSUCH-000009".into()).await.sales.is_empty());

    // Without the filter every sale is listed, the online one with no reference.
    let all = db::list_sales(
        &pool().await,
        db::SaleReader::Member(&shop.owner),
        db::SaleQuery {
            provisional_reference: None,
            ..by_reference("P-X-1")
        },
    )
    .await
    .unwrap();
    assert_eq!(all.sales.len(), 3);
    let plain = all
        .sales
        .iter()
        .find(|s| uuid(s, "sale_id") == online)
        .unwrap();
    assert_eq!(plain["provisional_reference"], serde_json::Value::Null);
}

/// Lock order (retail's TX-6): a tender holds the till and, last, the stock
/// levels; a syncing sale must take the till first too.
#[tokio::test]
async fn v17_a_syncing_sale_takes_the_till_before_the_stock_levels() {
    let shop = offline_shop(480).await;
    succeeded(
        db::start_stock_tracking(&pool().await, &shop.owner, key(), "req", shop.soda, 100).await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let sale = two_sodas(&shop, 0, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let till: Uuid = sqlx::query_scalar("SELECT till_id FROM retail.till_sessions WHERE id = $1")
        .bind(shop.till_session)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();

    let mut admin = superuser().await;
    let mut tender = admin.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM retail.tills WHERE id = $1 FOR UPDATE")
        .bind(till)
        .execute(&mut *tender)
        .await
        .unwrap();
    let syncing = {
        let (pool, cashier, sale) = (pool().await, shop.cashier.clone(), sale.clone());
        tokio::spawn(async move { db::sync_sale(&pool, &cashier, "req", &sale).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *tender)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM retail.stock_levels WHERE organization_id = $1 AND product_id = $2 \
         FOR UPDATE",
    )
    .bind(shop.org.as_uuid())
    .bind(shop.soda)
    .execute(&mut *tender)
    .await
    .expect("the sync waits for the till without holding the stock levels");
    tender.commit().await.unwrap();
    assert_eq!(succeeded(syncing.await.unwrap())["state"], "completed");
}

/// What a first opening count holds while it is being written: a per-product
/// advisory lock keyed `stock:<organization>:<product>`.
const FIRST_COUNT_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

fn first_count_key(shop: &Shop, product: Uuid) -> String {
    format!("stock:{}:{product}", shop.org.as_uuid())
}

/// A product's first count commits between a sync's look at the counts and
/// its deduction: the look cannot see a level still being inserted, so the
/// sync waits for the first count's lock and sees it.
#[tokio::test]
async fn v17_a_sale_waits_for_a_first_count_being_written_and_is_then_held() {
    let shop = offline_shop(484).await;
    // Made before the count below, and the product is not tracked yet.
    let sale = two_sodas(&shop, HOUR_MS, 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut admin = superuser().await;
    let mut counting = admin.begin().await.unwrap();
    sqlx::query(FIRST_COUNT_LOCK)
        .bind(first_count_key(&shop, shop.soda))
        .execute(&mut *counting)
        .await
        .unwrap();
    let syncing = {
        let (pool, cashier, sale) = (pool().await, shop.cashier.clone(), sale.clone());
        tokio::spawn(async move { db::sync_sale(&pool, &cashier, "req", &sale).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!syncing.is_finished(), "the sync must wait for the count");

    let (org, soda) = (shop.org.as_uuid(), shop.soda);
    sqlx::query(
        "INSERT INTO retail.stock_levels (organization_id, product_id, tracked, on_hand, \
           last_seq, updated_at, branch_ref) \
         VALUES ($1, $2, true, 50, 1, clock_timestamp(), \
                 (SELECT branch_ref FROM retail.till_sessions WHERE id = $3))",
    )
    .bind(org)
    .bind(soda)
    .bind(shop.till_session)
    .execute(&mut *counting)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
           quantity, on_hand_after, recorded_by_user_id, recorded_at, branch_ref) \
         VALUES ($1, $2, $3, 1, 'opening_count', 50, 50, $4, clock_timestamp(), \
                 (SELECT branch_ref FROM retail.stock_levels \
                  WHERE organization_id = $2 AND product_id = $3))",
    )
    .bind(Uuid::now_v7())
    .bind(org)
    .bind(soda)
    .bind(shop.owner_user.user_id)
    .execute(&mut *counting)
    .await
    .unwrap();
    counting.commit().await.unwrap();

    let held = succeeded(syncing.await.unwrap());
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(held["reasons"], json!(["stock_count_unclear"]));
    assert_eq!(on_hand(shop.org, shop.soda).await, 50);
    assert_eq!(count("stock_skips", shop.org).await, 0);
}

/// The same lock, from the other side: the real first count takes it.
#[tokio::test]
async fn v17_a_first_count_takes_the_product_lock_a_syncing_sale_waits_on() {
    let shop = offline_shop(488).await;
    let mut admin = superuser().await;
    let mut other = admin.begin().await.unwrap();
    sqlx::query(FIRST_COUNT_LOCK)
        .bind(first_count_key(&shop, shop.soda))
        .execute(&mut *other)
        .await
        .unwrap();
    let counting = {
        let (pool, owner, soda) = (pool().await, shop.owner.clone(), shop.soda);
        tokio::spawn(async move {
            db::start_stock_tracking(&pool, &owner, key(), "req", soda, 100).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!counting.is_finished(), "a first count takes the lock");
    other.rollback().await.unwrap();
    succeeded(counting.await.unwrap());
    assert_eq!(on_hand(shop.org, shop.soda).await, 100);
}
