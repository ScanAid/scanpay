//! V5 and POS-17 (Mwapsam, 27 Dec 2026): a paid Restaurant bill counts in the
//! reports as a sale, through the `restaurant_bill.completed` event its
//! tender published, once however often it is delivered, on the
//! Africa/Lusaka day it was paid: its amount, recorded part, taxed amount and
//! tax part, by branch, credited in the cashiers report to the till
//! session's opener, who took the payment. Each paid part of a split counts as
//! one sale on its own day; the order's products count once, from its lines,
//! when its last part is paid. An Owner's rebuild counts paid bills too.
//! Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_restaurant_bill_reports_test`.

use scanpay_retail::{
    consumers, db,
    domain::{
        restaurant_bill::BillSplit,
        sale::{TenderIntent, TenderKind},
        tax::{self, TaxRate},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, ConsumeError, OutboxEvent, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, recent, signed_in, succeeded, superuser, user,
    uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    /// Opened the till session, so takes the payments.
    host: Cashier,
    host_user: Uuid,
    /// Another cashier at the till: edits orders and produces bills.
    waiter: Cashier,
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
    let host_user = member(org, n + 1, "cashier").await;
    let host = at_till(&pool, &host_user, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Cafe {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        host,
        host_user: host_user.user_id,
        waiter,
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

async fn pay(cafe: &Cafe, bill: Uuid, payable: i64) {
    let cash = TenderIntent {
        payable: k(payable),
        amount: None,
        kind: TenderKind::Cash {
            received: k(payable),
            change: k(0),
        },
    };
    succeeded(db::tender_bill(&pool().await, &cafe.host, key(), "req", bill, cash, false).await);
}

/// A whole bill for a new order, paid in cash by the host.
async fn whole_bill_paid(cafe: &Cafe) -> Uuid {
    let order = new_order(cafe).await;
    let bill = succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", order).await);
    let bill = uuid(&bill, "bill_id");
    pay(cafe, bill, 5_500).await;
    bill
}

/// A split of a new order: its parts' ids and totals, in part order.
async fn split(cafe: &Cafe, how: BillSplit) -> Vec<(Uuid, i64)> {
    let order = new_order(cafe).await;
    let result = succeeded(
        db::produce_split_bill(&pool().await, &cafe.waiter, key(), "req", order, how).await,
    );
    result["bills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (uuid(b, "bill_id"), b["total_minor"].as_i64().unwrap()))
        .collect()
}

/// The organization's bill events as the tenders published them.
async fn published(org: OrganizationId) -> Vec<OutboxEvent> {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'restaurant_bill.completed' ORDER BY occurred_at",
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

async fn sales(cafe: &Cafe) -> Vec<Value> {
    db::sales_report(&pool().await, &cafe.owner, recent().await, None)
        .await
        .unwrap()
}

/// The products report as (name, quantity sold, sales), by name.
async fn products(cafe: &Cafe) -> Vec<(String, i64, i64)> {
    let page = db::products_report(&pool().await, &cafe.owner, recent().await, None, None, 50)
        .await
        .unwrap();
    let mut rows: Vec<_> = page
        .rows
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_owned(),
                r["quantity_sold"].as_i64().unwrap(),
                r["sales_minor"].as_i64().unwrap(),
            )
        })
        .collect();
    rows.sort();
    rows
}

fn soda_and_bread(times: i64) -> Vec<(String, i64, i64)> {
    vec![
        ("Bread".into(), times, 2_500 * times),
        ("Soda".into(), 2 * times, 3_000 * times),
    ]
}

#[tokio::test]
async fn v5_a_paid_bill_counts_as_a_sale_credited_to_who_took_the_payment() {
    let cafe = cafe(900).await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool().await, &cafe.owner, key(), "req", rate, None).await);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    whole_bill_paid(&cafe).await;
    // An unpaid bill publishes nothing and counts nothing.
    let unpaid = new_order(&cafe).await;
    succeeded(db::produce_bill(&pool().await, &cafe.waiter, key(), "req", unpaid).await);

    assert!(
        sales(&cafe).await.is_empty(),
        "nothing until the worker runs"
    );
    deliver(cafe.org).await;
    let days = sales(&cafe).await;
    for (field, expected) in [
        ("sales_count", 1),
        ("sales_minor", 5_500),
        ("tax_minor", tax::split(5_500, rate).tax_minor),
        ("untaxed_sales_minor", 0),
        ("recorded_external_minor", 0),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }
    assert_eq!(products(&cafe).await, soda_and_bread(1));

    let cashiers = db::cashiers_report(&pool().await, &cafe.owner, recent().await, None, None, 50)
        .await
        .unwrap();
    assert_eq!(cashiers.rows.len(), 1, "{:?}", cashiers.rows);
    assert_eq!(uuid(&cashiers.rows[0], "user_id"), cafe.host_user);
    assert_eq!(cashiers.rows[0]["sales_count"], 1);
    assert_eq!(cashiers.rows[0]["sales_minor"], 5_500);
}

#[tokio::test]
async fn v5_each_paid_part_is_a_sale_and_the_products_count_once_when_the_last_is_paid() {
    let cafe = cafe(910).await;
    let parts = split(&cafe, BillSplit::Equal(3)).await;
    for &(bill, total) in &parts[..2] {
        pay(&cafe, bill, total).await;
    }
    deliver(cafe.org).await;
    let days = sales(&cafe).await;
    assert_eq!(sum(&days, "sales_count"), 2, "{days:?}");
    assert_eq!(sum(&days, "sales_minor"), 3_666);
    assert!(
        products(&cafe).await.is_empty(),
        "the products wait for the last part"
    );

    let (last, total) = parts[2];
    pay(&cafe, last, total).await;
    deliver(cafe.org).await;
    let days = sales(&cafe).await;
    assert_eq!(sum(&days, "sales_count"), 3, "{days:?}");
    assert_eq!(sum(&days, "sales_minor"), 5_500);
    assert_eq!(products(&cafe).await, soda_and_bread(1));
}

#[tokio::test]
async fn v5_a_split_by_lines_counts_its_products_once_not_per_part() {
    let cafe = cafe(920).await;
    let parts = split(&cafe, BillSplit::Lines(vec![vec![2], vec![1]])).await;
    for &(bill, total) in &parts {
        pay(&cafe, bill, total).await;
    }
    deliver(cafe.org).await;
    assert_eq!(sum(&sales(&cafe).await, "sales_count"), 2);
    assert_eq!(products(&cafe).await, soda_and_bread(1));
}

async fn today() -> String {
    sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

async fn rebuild(cafe: &Cafe) -> Result<Completed, CommandError> {
    db::rebuild_report_totals(&pool().await, &cafe.owner, key(), "req", &today().await).await
}

#[tokio::test]
async fn pos17_a_rebuild_counts_paid_bills_and_the_late_events_add_nothing() {
    let cafe = cafe(930).await;
    whole_bill_paid(&cafe).await;
    for (bill, total) in split(&cafe, BillSplit::Equal(2)).await {
        pay(&cafe, bill, total).await;
    }
    // Paid by nobody yet: not counted.
    split(&cafe, BillSplit::Equal(2)).await;

    let done = succeeded(rebuild(&cafe).await);
    assert_eq!(
        done["rebuilt"],
        json!({ "date": today().await, "sales": 0, "returns": 0, "refunds": 0, "bills": 3, "ticket_sales": 0, "ticket_refunds": 0, "bill_refunds": 0 })
    );
    let days = sales(&cafe).await;
    assert_eq!(sum(&days, "sales_count"), 3, "{days:?}");
    assert_eq!(sum(&days, "sales_minor"), 11_000);
    assert_eq!(products(&cafe).await, soda_and_bread(2));

    deliver(cafe.org).await;
    assert_eq!(sales(&cafe).await, days, "nothing counted twice");
    assert_eq!(products(&cafe).await, soda_and_bread(2));
}

#[tokio::test]
async fn v5_an_event_that_names_no_paid_bill_is_never_counted_silently() {
    let cafe = cafe(940).await;
    let bill = whole_bill_paid(&cafe).await;
    let mut event = published(cafe.org).await.remove(0);
    let worker = testing::worker_pool(&options().await, 2).await;

    event.payload = json!({ "currency": "ZMW" });
    assert_eq!(
        consumers::count_in_reports(&worker, &event).await,
        Err(ConsumeError::Malformed)
    );
    event.payload = json!({ "bill_id": Uuid::now_v7() });
    assert!(
        matches!(
            consumers::count_in_reports(&worker, &event).await,
            Err(ConsumeError::Retryable(_))
        ),
        "retried, then dead-lettered with an alert"
    );
    event.payload = json!({ "bill_id": bill });
    consumers::count_in_reports(&worker, &event).await.unwrap();
    assert_eq!(sum(&sales(&cafe).await, "sales_count"), 1);
}
