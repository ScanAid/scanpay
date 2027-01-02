//! Reports (Phase 2; POS-17) against real PostgreSQL with the real roles: a
//! completed sale, a return and a paid-out refund each reach the daily
//! totals through the event their command published, once however often it
//! is delivered, on their own Africa/Lusaka day; the sales, products and
//! cashiers reports read only those totals (`sale.read`).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_reports_test`. Each
//! test seeds its own users, organization, till, products and devices.

use common::*;
use scanpay_retail::{
    consumers,
    db::{self, SaleLineRequest},
    domain::{report::ReportPeriod, tax::TaxRate},
};
use scanpay_tx::{CommandError, ConsumeError, OutboxEvent, testing};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use uuid::Uuid;

mod common;

/// The organization's own report events as the commands published them.
async fn published(org: OrganizationId) -> Vec<OutboxEvent> {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type IN ('pos_sale.completed', 'return.authorized', 'cash_refund.executed') \
         ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    rows.into_iter()
        .map(|r| OutboxEvent {
            event_id: r.0,
            event_type: r.1,
            event_version: r.2,
            producer: r.3,
            organization_id: Some(org),
            aggregate_type: r.4,
            aggregate_id: r.5,
            aggregate_version: r.6,
            correlation_id: r.7,
            payload: serde_json::from_str(&r.8).unwrap(),
            attempts: 0,
        })
        .collect()
}

/// Delivers them as the worker would, twice each.
async fn deliver(org: OrganizationId) {
    let pool = testing::worker_pool(&options().await, 2).await;
    for event in published(org).await {
        for _ in 0..2 {
            consumers::count_in_reports(&pool, &event).await.unwrap();
        }
    }
}

fn sum(rows: &[Value], field: &str) -> i64 {
    rows.iter().map(|r| r[field].as_i64().unwrap()).sum()
}

#[tokio::test]
async fn pos17_a_completed_sale_publishes_its_event_and_an_open_or_voided_one_does_not() {
    let pool = pool().await;
    let shop = shop(10).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let voided = Uuid::now_v7();
    let line = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool, &shop.cashier, "req", voided, &line).await);
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", voided, "customer left").await);

    let events = published(shop.org).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].event_type, "pos_sale.completed");
    assert_eq!(
        (events[0].event_version, events[0].aggregate_version),
        (1, 2)
    );
    assert_eq!(events[0].aggregate_id, sale);
    assert_eq!(
        events[0].payload,
        json!({ "sale_id": sale, "currency": "ZMW", "amount_minor": 3_000,
                "cash_minor": 3_000, "recorded_external_minor": 0 })
    );
}

#[tokio::test]
async fn pos17_the_sales_report_adds_up_sales_returns_and_refunds_once_each() {
    let pool = pool().await;
    let shop = shop(20).await;
    let sale = sell(&shop, &[(shop.soda, 2), (shop.bread, 1)], 5_500).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_000).await;

    let period = recent().await;
    assert!(
        db::sales_report(&pool, &shop.owner, period, None)
            .await
            .unwrap()
            .is_empty(),
        "nothing until the worker delivers the events"
    );
    deliver(shop.org).await;
    let days = db::sales_report(&pool, &shop.owner, period, None)
        .await
        .unwrap();
    for (field, expected) in [
        ("sales_count", 2),
        ("sales_minor", 7_000),
        ("returns_count", 1),
        ("returns_minor", 1_500),
        ("net_sales_minor", 5_500),
        ("refunds_count", 1),
        ("refunds_minor", 1_000),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }
    assert_eq!(days[0]["currency"], "ZMW");
}

#[tokio::test]
async fn pos17_a_sale_counts_on_its_lusaka_day_and_a_period_includes_both_ends() {
    let pool = pool().await;
    let shop = shop(30).await;
    for (at, price) in [
        ("2026-03-09 21:59:59+00", 1), // 23:59:59 on the 9th in Lusaka
        ("2026-03-09 22:00:00+00", 2), // midnight: the 10th
        ("2026-03-11 21:59:59+00", 1), // the 11th
    ] {
        let sale = sell(&shop, &[(shop.soda, price)], 1_500 * i64::from(price)).await;
        completed_at(sale, at).await;
    }
    deliver(shop.org).await;
    let report = async |from: &str, to: &str| -> Vec<(String, i64)> {
        let period = ReportPeriod::parse(from, to).unwrap();
        db::sales_report(&pool, &shop.owner, period, None)
            .await
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["date"].as_str().unwrap().to_owned(),
                    d["sales_minor"].as_i64().unwrap(),
                )
            })
            .collect()
    };
    let (ninth, tenth, eleventh) = (
        ("2026-03-09".to_owned(), 1_500),
        ("2026-03-10".to_owned(), 3_000),
        ("2026-03-11".to_owned(), 1_500),
    );
    assert_eq!(
        report("2026-03-01", "2026-03-31").await,
        [ninth, tenth.clone(), eleventh.clone()],
        "oldest first; days with nothing are left out"
    );
    assert_eq!(
        report("2026-03-10", "2026-03-11").await,
        [tenth.clone(), eleventh]
    );
    assert_eq!(report("2026-03-10", "2026-03-10").await, [tenth]);
}

#[tokio::test]
async fn pos17_the_products_report_ranks_products_and_pages() {
    let pool = pool().await;
    let shop = shop(40).await;
    // Two lines of one product add up; soda K45 less one returned, bread K50.
    let sale = sell(
        &shop,
        &[(shop.soda, 2), (shop.soda, 1), (shop.bread, 2)],
        9_500,
    )
    .await;
    give_back(&shop, sale, 1).await;
    deliver(shop.org).await;

    let period = recent().await;
    let page = async |after, limit| {
        db::products_report(&pool, &shop.owner, period, None, after, limit)
            .await
            .unwrap()
    };
    let all = page(None, 50).await;
    assert_eq!(
        all.rows,
        [
            json!({ "product_id": shop.bread, "name": "Bread", "currency": "ZMW",
                    "quantity_sold": 2, "sales_minor": 5_000, "quantity_returned": 0,
                    "returns_minor": 0, "net_sales_minor": 5_000 }),
            json!({ "product_id": shop.soda, "name": "Soda", "currency": "ZMW",
                    "quantity_sold": 3, "sales_minor": 4_500, "quantity_returned": 1,
                    "returns_minor": 1_500, "net_sales_minor": 3_000 }),
        ]
    );
    assert_eq!(all.next_cursor, None);

    let first = page(None, 1).await;
    assert_eq!(
        (&first.rows[..], first.next_cursor),
        (&all.rows[..1], Some(shop.bread))
    );
    let second = page(first.next_cursor, 1).await;
    assert_eq!(
        (&second.rows[..], second.next_cursor),
        (&all.rows[1..], None)
    );
    assert!(
        page(Some(Uuid::now_v7()), 50).await.rows.is_empty(),
        "unknown cursor"
    );
}

#[tokio::test]
async fn pos17_the_cashiers_report_credits_each_member_with_what_they_did() {
    let pool = pool().await;
    let shop = shop(50).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_500).await;
    deliver(shop.org).await;

    let period = recent().await;
    let all = db::cashiers_report(&pool, &shop.owner, period, None, None, 50)
        .await
        .unwrap();
    assert_eq!(
        all.rows,
        [
            json!({ "user_id": shop.cashier_user.user_id, "currency": "ZMW", "sales_count": 1,
                    "sales_minor": 3_000, "returns_count": 0, "returns_minor": 0,
                    "refunds_count": 1, "refunds_minor": 1_500, "recorded_external_minor": 0,
                    "tax_minor": 0, "returns_tax_minor": 0, "untaxed_sales_minor": 3_000,
                    "untaxed_returns_minor": 0 }),
            json!({ "user_id": shop.manager.user_id, "currency": "ZMW", "sales_count": 0,
                    "sales_minor": 0, "returns_count": 1, "returns_minor": 1_500,
                    "refunds_count": 0, "refunds_minor": 0, "recorded_external_minor": 0,
                    "tax_minor": 0, "returns_tax_minor": 0, "untaxed_sales_minor": 0,
                    "untaxed_returns_minor": 1_500 }),
        ]
    );
    let first = db::cashiers_report(&pool, &shop.owner, period, None, None, 1)
        .await
        .unwrap();
    assert_eq!(first.next_cursor, Some(shop.cashier_user.user_id));
    let second = db::cashiers_report(&pool, &shop.owner, period, None, first.next_cursor, 1)
        .await
        .unwrap();
    assert_eq!(
        (&second.rows[..], second.next_cursor),
        (&all.rows[1..], None)
    );
}

#[tokio::test]
async fn dec31_reports_need_sale_read_and_r08_show_only_ones_own_organization() {
    let pool = pool().await;
    let shop = shop(60).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    deliver(shop.org).await;
    let period = recent().await;

    for (n, role) in [(63, "finance"), (64, "viewer")] {
        let who = member(shop.org, n, role).await;
        let who = signed_in(&pool, &who, shop.org).await;
        assert_eq!(
            db::sales_report(&pool, &who, period, None)
                .await
                .unwrap()
                .len(),
            1,
            "{role}"
        );
    }
    let cashier = signed_in(&pool, &shop.cashier_user, shop.org).await;
    let refused = |result: Result<(), CommandError>| {
        assert!(
            matches!(result, Err(CommandError::Refused("not_permitted"))),
            "{result:?}"
        );
    };
    refused(
        db::sales_report(&pool, &cashier, period, None)
            .await
            .map(|_| ()),
    );
    refused(
        db::products_report(&pool, &cashier, period, None, None, 50)
            .await
            .map(|_| ()),
    );
    refused(
        db::cashiers_report(&pool, &cashier, period, None, None, 50)
            .await
            .map(|_| ()),
    );

    // The same owner in another organization of theirs sees none of it.
    let other =
        testing::seed_organization(&options().await, shop.owner_user.user_id, "active").await;
    let elsewhere = signed_in(&pool, &shop.owner_user, other).await;
    assert!(
        db::sales_report(&pool, &elsewhere, period, None)
            .await
            .unwrap()
            .is_empty()
    );
    let products = db::products_report(&pool, &elsewhere, period, None, None, 50)
        .await
        .unwrap();
    let cashiers = db::cashiers_report(&pool, &elsewhere, period, None, None, 50)
        .await
        .unwrap();
    assert!(products.rows.is_empty() && cashiers.rows.is_empty());
}

#[tokio::test]
async fn pos17_an_event_that_names_no_completed_sale_is_never_counted_silently() {
    let shop = shop(70).await;
    let sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let mut event = published(shop.org).await.remove(0);
    let worker = testing::worker_pool(&options().await, 2).await;

    event.payload = json!({ "currency": "ZMW" });
    assert_eq!(
        consumers::count_in_reports(&worker, &event).await,
        Err(ConsumeError::Malformed)
    );
    event.payload = json!({ "sale_id": Uuid::now_v7() });
    assert!(
        matches!(
            consumers::count_in_reports(&worker, &event).await,
            Err(ConsumeError::Retryable(_))
        ),
        "retried, then dead-lettered with an alert"
    );
    // The failure stored nothing, so the real event still counts.
    event.payload = json!({ "sale_id": sale });
    consumers::count_in_reports(&worker, &event).await.unwrap();
}

#[tokio::test]
async fn u6_reports_read_for_one_branch_or_for_all() {
    let pool = pool().await;
    let shop = shop(80).await;
    let (first, second, there) = second_branch(&shop, 83).await;
    sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let sold_there = sell_there(&shop, &there, shop.bread, 2_500).await;
    let returned = give_back(&shop, sold_there, 1).await;
    refund(&shop, returned, 1_000).await;
    deliver(shop.org).await;

    let period = recent().await;
    let all = db::sales_report(&pool, &shop.owner, period, None)
        .await
        .unwrap();
    assert_eq!(sum(&all, "sales_minor"), 5_500, "{all:?}");
    let one = db::sales_report(&pool, &shop.owner, period, Some(first))
        .await
        .unwrap();
    assert_eq!(sum(&one, "sales_minor"), 3_000, "{one:?}");
    assert_eq!(sum(&one, "returns_minor"), 0);
    // The refund was paid out at the first branch's till, though the return
    // belongs to the sale made in the second.
    assert_eq!(sum(&one, "refunds_minor"), 1_000);
    let two = db::sales_report(&pool, &shop.owner, period, Some(second))
        .await
        .unwrap();
    assert_eq!(sum(&two, "sales_minor"), 2_500, "{two:?}");
    assert_eq!(
        sum(&two, "returns_minor"),
        2_500,
        "a return counts in its sale's branch"
    );
    assert_eq!(sum(&two, "refunds_minor"), 0);

    let products = db::products_report(&pool, &shop.owner, period, Some(second), None, 50)
        .await
        .unwrap();
    assert_eq!(products.rows.len(), 1, "{products:?}");
    assert_eq!(products.rows[0]["name"], "Bread");
    let cashiers = db::cashiers_report(&pool, &shop.owner, period, Some(second), None, 50)
        .await
        .unwrap();
    assert_eq!(sum(&cashiers.rows, "sales_minor"), 2_500, "{cashiers:?}");
}

#[tokio::test]
async fn u6_a_branch_that_is_not_the_organizations_is_refused() {
    let pool = pool().await;
    let shop = shop(90).await;
    let period = recent().await;
    let unknown = Some(Uuid::now_v7());
    for refused in [
        db::sales_report(&pool, &shop.owner, period, unknown)
            .await
            .err(),
        db::products_report(&pool, &shop.owner, period, unknown, None, 50)
            .await
            .err(),
        db::cashiers_report(&pool, &shop.owner, period, unknown, None, 50)
            .await
            .err(),
    ] {
        assert!(
            matches!(refused, Some(CommandError::Refused("branch_not_found"))),
            "{refused:?}"
        );
    }
}

async fn set_rate(shop: &Shop, percent: &str) {
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &shop.owner,
            key(),
            "req",
            TaxRate::parse_percent(percent).unwrap(),
            None,
        )
        .await,
    );
}

#[tokio::test]
async fn v23_the_sales_report_shows_the_tax_part_of_sales_and_returns() {
    let pool = pool().await;
    let shop = shop(300).await;
    // Before any rate: a sale with no breakdown.
    let before = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    set_rate(&shop, "16").await;
    // K30.00 at 16%: tax 414. One soda back (K15.00): 206.9, half up 207.
    let taxed = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    give_back(&shop, taxed, 1).await;
    // A return of the sale made before the rate has no tax part, even though
    // a rate is set now: the sale's own rate decides.
    give_back(&shop, before, 1).await;
    deliver(shop.org).await;

    let days = db::sales_report(&pool, &shop.owner, recent().await, None)
        .await
        .unwrap();
    for (field, expected) in [
        ("sales_minor", 4_500),
        ("tax_minor", 414),
        ("untaxed_sales_minor", 1_500),
        ("returns_minor", 3_000),
        ("returns_tax_minor", 207),
        ("untaxed_returns_minor", 1_500),
        ("net_tax_minor", 207),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }
}

#[tokio::test]
async fn v23_a_report_with_no_rate_ever_set_shows_all_of_it_as_untaxed() {
    let pool = pool().await;
    let shop = shop(310).await;
    sell(&shop, &[(shop.soda, 2)], 3_000).await;
    deliver(shop.org).await;
    let days = db::sales_report(&pool, &shop.owner, recent().await, None)
        .await
        .unwrap();
    assert_eq!(sum(&days, "tax_minor"), 0);
    assert_eq!(sum(&days, "untaxed_sales_minor"), 3_000);
    assert_eq!(sum(&days, "net_tax_minor"), 0);
}

#[tokio::test]
async fn v23_the_cashiers_report_credits_the_tax_to_the_member_who_sold() {
    let pool = pool().await;
    let shop = shop(320).await;
    set_rate(&shop, "16").await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    give_back(&shop, sale, 1).await;
    deliver(shop.org).await;
    let rows = db::cashiers_report(&pool, &shop.owner, recent().await, None, None, 50)
        .await
        .unwrap()
        .rows;
    let of = |user: Uuid| {
        rows.iter()
            .find(|r| r["user_id"] == user.to_string())
            .unwrap()
            .clone()
    };
    let cashier = of(shop.cashier_user.user_id);
    assert_eq!(
        (&cashier["tax_minor"], &cashier["returns_tax_minor"]),
        (&json!(414), &json!(0))
    );
    let manager = of(shop.manager.user_id);
    assert_eq!(
        (&manager["tax_minor"], &manager["returns_tax_minor"]),
        (&json!(0), &json!(207))
    );
}

/// Today in Africa/Lusaka, as the totals count it.
async fn today() -> String {
    sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// A rebuild is allowed once a minute; the tests that run one after another
/// take the last one's key away, as if the minute had passed. (A key's time
/// can't be changed, which is the point of it.)
async fn forget_the_last_rebuild(shop: &Shop) {
    sqlx::query(
        "DELETE FROM retail.command_keys \
         WHERE organization_id = $1 AND command_kind = 'rebuild_report_totals'",
    )
    .bind(shop.org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn rebuild_day(shop: &Shop, day: &str) -> Result<scanpay_tx::Completed, CommandError> {
    forget_the_last_rebuild(shop).await;
    db::rebuild_report_totals(&pool().await, &shop.owner, key(), "req", day).await
}

async fn rebuild(shop: &Shop) -> Result<scanpay_tx::Completed, CommandError> {
    rebuild_day(shop, &today().await).await
}

async fn report(shop: &Shop) -> Vec<Value> {
    db::sales_report(&pool().await, &shop.owner, recent().await, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn pos17_a_rebuild_counts_what_the_worker_has_not_yet_and_the_late_events_add_nothing() {
    let shop = shop(400).await;
    set_rate(&shop, "16").await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let returned = give_back(&shop, sale, 1).await;
    refund(&shop, returned, 1_000).await;
    assert!(report(&shop).await.is_empty(), "the worker hasn't run");

    let done = succeeded(rebuild(&shop).await);
    assert_eq!(
        done["rebuilt"],
        json!({ "date": today().await, "sales": 1, "returns": 1, "refunds": 1, "bills": 0, "ticket_sales": 0, "ticket_refunds": 0, "bill_refunds": 0 })
    );
    let days = report(&shop).await;
    for (field, expected) in [
        ("sales_count", 1),
        ("sales_minor", 3_000),
        ("tax_minor", 414),
        ("returns_count", 1),
        ("returns_minor", 1_500),
        ("returns_tax_minor", 207),
        ("refunds_count", 1),
        ("refunds_minor", 1_000),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }

    // The worker's events arrive afterwards: nothing is counted twice.
    deliver(shop.org).await;
    assert_eq!(report(&shop).await, days);
}

#[tokio::test]
async fn pos17_a_rebuild_puts_a_wrong_total_right_and_can_be_repeated() {
    let shop = shop(410).await;
    sell(&shop, &[(shop.soda, 2)], 3_000).await;
    deliver(shop.org).await;
    let right = report(&shop).await;
    sqlx::query(
        "UPDATE retail.daily_member_totals SET sales_minor = 999999, sales_count = 77 \
         WHERE organization_id = $1",
    )
    .bind(shop.org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_ne!(report(&shop).await, right);

    succeeded(rebuild(&shop).await);
    assert_eq!(report(&shop).await, right);
    succeeded(rebuild(&shop).await);
    assert_eq!(report(&shop).await, right, "again changes nothing");
    let products = db::products_report(&pool().await, &shop.owner, recent().await, None, None, 50)
        .await
        .unwrap();
    assert_eq!(products.rows[0]["quantity_sold"], 2);
}

#[tokio::test]
async fn pos17_a_rebuild_leaves_out_what_was_never_completed() {
    let shop = shop(420).await;
    let line = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    let (open, voided) = (Uuid::now_v7(), Uuid::now_v7());
    let pool = pool().await;
    succeeded(db::create_sale(&pool, &shop.cashier, "req", open, &line).await);
    succeeded(db::create_sale(&pool, &shop.cashier, "req", voided, &line).await);
    succeeded(db::void_sale(&pool, &shop.cashier, key(), "req", voided, "left").await);
    let done = succeeded(rebuild(&shop).await);
    assert_eq!(
        done["rebuilt"],
        json!({ "date": today().await, "sales": 0, "returns": 0, "refunds": 0, "bills": 0, "ticket_sales": 0, "ticket_refunds": 0, "bill_refunds": 0 })
    );
    assert!(report(&shop).await.is_empty());
}

#[tokio::test]
async fn dec31_only_the_owner_rebuilds_and_r08_only_their_own_organization() {
    let shop = shop(430).await;
    let other = common::shop(440).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    sell(&other, &[(other.soda, 1)], 1_500).await;
    deliver(shop.org).await;
    deliver(other.org).await;
    let theirs = report(&other).await;
    sqlx::query("UPDATE retail.daily_member_totals SET sales_minor = 5 WHERE organization_id = $1")
        .bind(other.org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let broken = report(&other).await;

    for who in [&shop.manager_in] {
        assert!(matches!(
            db::rebuild_report_totals(&pool().await, who, key(), "req", &today().await).await,
            Err(CommandError::Refused("not_permitted"))
        ));
    }
    succeeded(rebuild(&shop).await);
    assert_eq!(
        report(&other).await,
        broken,
        "another organization's totals are not touched"
    );
    assert_ne!(broken, theirs);
}

#[tokio::test]
async fn pos17_a_rebuild_retry_replays_and_is_audited() {
    let shop = shop(450).await;
    sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let k = key();
    let pool = pool().await;
    let day = today().await;
    let first = succeeded(db::rebuild_report_totals(&pool, &shop.owner, k, "req", &day).await);
    let again = db::rebuild_report_totals(&pool, &shop.owner, k, "req", &day)
        .await
        .unwrap();
    assert!(again.replayed);
    let scanpay_tx::Outcome::Succeeded(again) = again.outcome else {
        panic!("{again:?}")
    };
    assert_eq!(first, again);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'rebuild_report_totals'",
    )
    .bind(shop.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn pos17_a_rebuild_is_one_day_and_leaves_the_other_days_alone() {
    let shop = shop(460).await;
    sell(&shop, &[(shop.soda, 2)], 3_000).await;
    deliver(shop.org).await;
    let right = report(&shop).await;
    sqlx::query("UPDATE retail.daily_member_totals SET sales_minor = 5 WHERE organization_id = $1")
        .bind(shop.org.as_uuid())
        .execute(&mut superuser().await)
        .await
        .unwrap();
    let broken = report(&shop).await;
    // Another day's rebuild does not touch today.
    let yesterday: String = sqlx::query_scalar(
        "SELECT ((clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date - 1)::text",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    succeeded(rebuild_day(&shop, &yesterday).await);
    assert_eq!(report(&shop).await, broken);
    succeeded(rebuild(&shop).await);
    assert_eq!(report(&shop).await, right);
}

#[tokio::test]
async fn pos17_a_rebuild_needs_a_real_day() {
    let shop = shop(470).await;
    for day in [
        "",
        "today",
        "2026-13-01",
        "2026-02-30",
        "1999-12-31",
        "2026-03-01 ",
    ] {
        assert!(
            matches!(
                db::rebuild_report_totals(&pool().await, &shop.owner, key(), "req", day).await,
                Err(CommandError::Refused("invalid_request"))
            ),
            "{day:?}"
        );
    }
}

#[tokio::test]
async fn pos17_a_rebuild_may_run_once_a_minute() {
    let shop = shop(480).await;
    let pool = pool().await;
    let day = today().await;
    succeeded(db::rebuild_report_totals(&pool, &shop.owner, key(), "req", &day).await);
    let soon = db::rebuild_report_totals(&pool, &shop.owner, key(), "req", &day).await;
    assert_eq!(refused(soon), "rebuild_too_soon");
    // Once the minute has passed a new key goes through.
    forget_the_last_rebuild(&shop).await;
    succeeded(db::rebuild_report_totals(&pool, &shop.owner, key(), "req", &day).await);
}

#[tokio::test]
async fn pos17_the_worker_never_waits_for_a_rebuild_it_tries_again_later() {
    let shop = shop(490).await;
    let pool = pool().await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    // A rebuild holds the organization's lock.
    let mut holder = superuser().await;
    sqlx::query("SELECT pg_advisory_lock(hashtextextended('report_totals:' || $1::text, 0))")
        .bind(shop.org.as_uuid().to_string())
        .execute(&mut holder)
        .await
        .unwrap();
    let began = std::time::Instant::now();
    let counted = db::count_in_reports(
        &pool,
        shop.org,
        Uuid::now_v7(),
        "req",
        db::Counted::Sale(sale),
    )
    .await;
    assert!(
        matches!(counted, Err(CommandError::Database(_))),
        "the event goes back to be retried: {counted:?}"
    );
    assert!(
        began.elapsed() < std::time::Duration::from_secs(3),
        "it did not wait for the lock: {:?}",
        began.elapsed()
    );
    assert!(report(&shop).await.is_empty(), "and counted nothing");

    sqlx::query("SELECT pg_advisory_unlock(hashtextextended('report_totals:' || $1::text, 0))")
        .bind(shop.org.as_uuid().to_string())
        .execute(&mut holder)
        .await
        .unwrap();
    succeeded(
        db::count_in_reports(
            &pool,
            shop.org,
            Uuid::now_v7(),
            "req",
            db::Counted::Sale(sale),
        )
        .await,
    );
    assert_eq!(sum(&report(&shop).await, "sales_count"), 1);
}

#[tokio::test]
async fn pos17_workers_counting_one_organization_at_once_do_not_fail_each_other() {
    let shop = shop(495).await;
    let pool = pool().await;
    let first = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    let second = sell(&shop, &[(shop.bread, 1)], 2_500).await;
    // Another worker is counting for this organization: it holds the lock
    // shared, as every counter does. Only a rebuild holds it exclusively.
    let mut other_worker = superuser().await;
    sqlx::query(
        "SELECT pg_advisory_lock_shared(hashtextextended('report_totals:' || $1::text, 0))",
    )
    .bind(shop.org.as_uuid().to_string())
    .execute(&mut other_worker)
    .await
    .unwrap();
    let (a, b) = tokio::join!(
        db::count_in_reports(
            &pool,
            shop.org,
            Uuid::now_v7(),
            "req",
            db::Counted::Sale(first)
        ),
        db::count_in_reports(
            &pool,
            shop.org,
            Uuid::now_v7(),
            "req",
            db::Counted::Sale(second)
        ),
    );
    succeeded(a);
    succeeded(b);
    assert_eq!(sum(&report(&shop).await, "sales_count"), 2);
}
