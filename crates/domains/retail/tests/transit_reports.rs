//! POS-17, POS-18 and V2 (Mwapsam, 27 Dec 2026): Transit in the reports and
//! exports. A paid ticket sale counts in the reports as a sale, through the
//! `transit_ticket_sale.completed` event its tender published, once however
//! often it is delivered, on the Africa/Lusaka day it was paid: its amount,
//! recorded part, taxed amount and tax part, by branch, credited in the
//! cashiers report to the till session's opener, who took the payment.
//! Tickets name no product, so the products report has none. A paid-out
//! ticket refund counts as a cash refund, through `ticket_refund.executed`,
//! credited to who paid it out. An Owner's rebuild counts both. The tickets
//! export (`data.export`, Transit only) has one row per ticket of a paid
//! sale, in the order the sales were paid. Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_reports_test`.

use std::collections::BTreeMap;

use scanpay_retail::{
    consumers,
    db::{self, RunningExport},
    domain::{
        export::Export,
        report::ReportPeriod,
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::{self, TaxRate},
        transit::{FareAmount, Leg, RouteName, RouteStops, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, ConsumeError, OutboxEvent, SignedIn, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, recent, shop, signed_in, succeeded, superuser, user,
    uuid,
};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    /// Opened the till session: takes the payments and pays refunds out.
    host: Cashier,
    host_user: Uuid,
    /// Another cashier at the till: sells tickets and asks for refunds.
    seller: Cashier,
    seller_user: Uuid,
    route: Uuid,
    trip: Uuid,
    till_session: Uuid,
}

/// A Transit organization with a three-stop route (Lusaka, Kabwe, Kitwe), a
/// K150 fare from stop 1 to 2, a ten-seat trip and an open till session.
async fn depot(n: u32) -> Depot {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Transit).await;
    let owner = signed_in(&pool, &owner_user, org).await;
    let route = uuid(
        &succeeded(
            db::create_transit_route(
                &pool,
                &owner,
                key(),
                "req",
                &RouteName::parse("Lusaka - Kitwe").unwrap(),
                &RouteStops::parse(&["Lusaka", "Kabwe", "Kitwe"]).unwrap(),
            )
            .await,
        ),
        "route_id",
    );
    succeeded(
        db::set_transit_fare(
            &pool,
            &owner,
            key(),
            "req",
            route,
            Leg::parse(1, 2).unwrap(),
            FareAmount::parse(15_000).unwrap(),
            Currency::Zmw,
            None,
        )
        .await,
    );
    let trip = uuid(
        &succeeded(
            db::schedule_transit_trip(
                &pool,
                &owner,
                key(),
                "req",
                route,
                "2099-01-01T08:00:00Z",
                Seats::parse(10).unwrap(),
                false,
            )
            .await,
        ),
        "trip_id",
    );
    let till = testing::seed_till(&options, org).await;
    let host_user = member(org, n + 1, "cashier").await;
    let seller_user = member(org, n + 2, "cashier").await;
    let host = at_till(&pool, &host_user, org, till).await;
    let seller = at_till(&pool, &seller_user, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    Depot {
        org,
        owner,
        host,
        host_user: host_user.user_id,
        seller,
        seller_user: seller_user.user_id,
        route,
        trip,
        till_session: uuid(&opened, "till_session_id"),
    }
}

/// An open sale of `tickets` tickets from stop 1 to 2.
async fn sell(depot: &Depot, tickets: usize) -> Value {
    let legs = (0..tickets)
        .map(|_| TicketRequest::new(Leg::parse(1, 2).unwrap(), None))
        .collect();
    succeeded(
        db::create_ticket_sale(
            &pool().await,
            &depot.seller,
            "req",
            Uuid::now_v7(),
            depot.trip,
            legs,
        )
        .await,
    )
}

/// Pays an open sale in cash, by the session's opener.
async fn pay(depot: &Depot, sale: &Value) -> Value {
    let total = sale["total_minor"].as_i64().unwrap();
    let intent = TenderIntent {
        payable: k(total),
        amount: None,
        kind: TenderKind::Cash {
            received: k(total),
            change: k(0),
        },
    };
    succeeded(
        db::tender_ticket_sale(
            &pool().await,
            &depot.host,
            key(),
            "req",
            uuid(sale, "sale_id"),
            intent,
            false,
        )
        .await,
    )
}

fn ticket(sale: &Value, i: usize) -> Uuid {
    sale["tickets"][i]["ticket_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// Asks for a ticket's refund, approves it as workflow would and pays it out.
async fn refunded(depot: &Depot, ticket: Uuid) -> Uuid {
    let pool = pool().await;
    let refund = uuid(
        &succeeded(db::request_ticket_refund(&pool, &depot.seller, key(), "req", ticket).await),
        "refund_id",
    );
    succeeded(
        db::record_ticket_refund_decision(
            &pool,
            depot.org,
            Uuid::now_v7(),
            "req",
            db::DecidedRefund {
                approval_id: Uuid::now_v7(),
                refund_id: refund,
                approved: true,
                approver_user_id: Uuid::now_v7(),
            },
        )
        .await,
    );
    succeeded(db::execute_ticket_refund(&pool, &depot.host, key(), "req", refund).await);
    refund
}

/// The organization's events of `kinds`, as the commands published them.
async fn published(org: OrganizationId, kinds: &[&str]) -> Vec<OutboxEvent> {
    type Row = (Uuid, String, i32, String, String, Uuid, i64, String, String);
    let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_owned()).collect();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT event_id, event_type, event_version, producer, aggregate_type, aggregate_id, \
                aggregate_version, correlation_id, payload::text \
         FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = ANY($2) ORDER BY occurred_at",
    )
    .bind(org.as_uuid())
    .bind(kinds)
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

const COUNTED_EVENTS: [&str; 2] = ["transit_ticket_sale.completed", "ticket_refund.executed"];

/// Delivers them as the worker would, twice each.
async fn deliver(org: OrganizationId) {
    let pool = testing::worker_pool(&options().await, 2).await;
    for event in published(org, &COUNTED_EVENTS).await {
        for _ in 0..2 {
            consumers::count_in_reports(&pool, &event).await.unwrap();
        }
    }
}

fn sum(rows: &[Value], field: &str) -> i64 {
    rows.iter().map(|r| r[field].as_i64().unwrap()).sum()
}

async fn sales(depot: &Depot) -> Vec<Value> {
    db::sales_report(&pool().await, &depot.owner, recent().await, None)
        .await
        .unwrap()
}

async fn cashiers(depot: &Depot) -> Vec<Value> {
    db::cashiers_report(&pool().await, &depot.owner, recent().await, None, None, 50)
        .await
        .unwrap()
        .rows
}

async fn today() -> String {
    sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date::text")
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn v2_a_paid_ticket_sale_counts_as_a_sale_credited_to_who_took_the_payment() {
    let depot = depot(100).await;
    let rate = TaxRate::parse_percent("16").unwrap();
    succeeded(db::create_tax_rate(&pool().await, &depot.owner, key(), "req", rate, None).await);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    pay(&depot, &sell(&depot, 2).await).await;
    // An open sale publishes nothing and counts nothing.
    sell(&depot, 1).await;

    assert!(
        sales(&depot).await.is_empty(),
        "nothing until the worker runs"
    );
    deliver(depot.org).await;
    let days = sales(&depot).await;
    for (field, expected) in [
        ("sales_count", 1),
        ("sales_minor", 30_000),
        ("tax_minor", tax::split(30_000, rate).tax_minor),
        ("untaxed_sales_minor", 0),
        ("recorded_external_minor", 0),
        ("refunds_count", 0),
    ] {
        assert_eq!(sum(&days, field), expected, "{field}: {days:?}");
    }
    let products = db::products_report(&pool().await, &depot.owner, recent().await, None, None, 50)
        .await
        .unwrap();
    assert!(products.rows.is_empty(), "tickets name no product");

    let rows = cashiers(&depot).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(uuid(&rows[0], "user_id"), depot.host_user);
    assert_eq!(rows[0]["sales_count"], 1);
    assert_eq!(rows[0]["sales_minor"], 30_000);
}

#[tokio::test]
async fn v2_a_ticket_sale_paid_partly_by_a_recorded_tender_shows_that_part() {
    let depot = depot(110).await;
    let sale = sell(&depot, 2).await;
    let id = uuid(&sale, "sale_id");
    let recorded = TenderIntent {
        payable: k(30_000),
        amount: Some(k(20_000)),
        kind: TenderKind::Recorded {
            method: RecordedMethod::MobileMoney,
            reference: None,
        },
    };
    let pool = pool().await;
    succeeded(db::tender_ticket_sale(&pool, &depot.host, key(), "req", id, recorded, true).await);
    let cash = TenderIntent {
        payable: k(30_000),
        amount: None,
        kind: TenderKind::Cash {
            received: k(10_000),
            change: k(0),
        },
    };
    succeeded(db::tender_ticket_sale(&pool, &depot.host, key(), "req", id, cash, true).await);
    deliver(depot.org).await;
    let days = sales(&depot).await;
    assert_eq!(sum(&days, "sales_minor"), 30_000, "{days:?}");
    assert_eq!(sum(&days, "recorded_external_minor"), 20_000);
    assert_eq!(sum(&days, "untaxed_sales_minor"), 30_000, "no rate set");
}

#[tokio::test]
async fn v2_a_paid_out_ticket_refund_counts_as_a_cash_refund_of_who_paid_it_out() {
    let depot = depot(120).await;
    let sale = pay(&depot, &sell(&depot, 2).await).await;
    refunded(&depot, ticket(&sale, 0)).await;
    // A refund asked for but not paid out counts nothing.
    let pool = pool().await;
    succeeded(
        db::request_ticket_refund(&pool, &depot.seller, key(), "req", ticket(&sale, 1)).await,
    );

    deliver(depot.org).await;
    let days = sales(&depot).await;
    assert_eq!(sum(&days, "sales_count"), 1, "{days:?}");
    assert_eq!(sum(&days, "sales_minor"), 30_000);
    assert_eq!(sum(&days, "refunds_count"), 1);
    assert_eq!(sum(&days, "refunds_minor"), 15_000);
    let rows = cashiers(&depot).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(uuid(&rows[0], "user_id"), depot.host_user);
    assert_eq!(rows[0]["refunds_count"], 1);
    assert_eq!(rows[0]["refunds_minor"], 15_000);
}

async fn rebuild(depot: &Depot) -> Result<Completed, CommandError> {
    db::rebuild_report_totals(&pool().await, &depot.owner, key(), "req", &today().await).await
}

#[tokio::test]
async fn pos17_a_rebuild_counts_ticket_sales_and_refunds_and_the_late_events_add_nothing() {
    let depot = depot(130).await;
    let sale = pay(&depot, &sell(&depot, 2).await).await;
    pay(&depot, &sell(&depot, 1).await).await;
    refunded(&depot, ticket(&sale, 0)).await;
    // Not paid: not counted.
    sell(&depot, 1).await;

    let done = succeeded(rebuild(&depot).await);
    assert_eq!(
        done["rebuilt"],
        json!({ "date": today().await, "sales": 0, "returns": 0, "refunds": 0, "bills": 0,
                "ticket_sales": 2, "ticket_refunds": 1, "bill_refunds": 0 })
    );
    let days = sales(&depot).await;
    assert_eq!(sum(&days, "sales_count"), 2, "{days:?}");
    assert_eq!(sum(&days, "sales_minor"), 45_000);
    assert_eq!(sum(&days, "refunds_minor"), 15_000);

    deliver(depot.org).await;
    assert_eq!(sales(&depot).await, days, "nothing counted twice");
}

#[tokio::test]
async fn v2_an_event_that_names_no_paid_ticket_sale_or_refund_is_never_counted_silently() {
    let depot = depot(140).await;
    let sale = pay(&depot, &sell(&depot, 1).await).await;
    let worker = testing::worker_pool(&options().await, 2).await;

    let mut event = published(depot.org, &["transit_ticket_sale.completed"])
        .await
        .remove(0);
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
    event.payload = json!({ "sale_id": sale["sale_id"] });
    consumers::count_in_reports(&worker, &event).await.unwrap();
    assert_eq!(sum(&sales(&depot).await, "sales_count"), 1);

    refunded(&depot, ticket(&sale, 0)).await;
    let mut event = published(depot.org, &["ticket_refund.executed"])
        .await
        .remove(0);
    event.payload = json!({ "refund_id": Uuid::now_v7() });
    assert!(matches!(
        consumers::count_in_reports(&worker, &event).await,
        Err(ConsumeError::Retryable(_))
    ));
}

async fn export(who: &SignedIn, rows: u16) -> Result<String, CommandError> {
    let day = today().await;
    let mut running = RunningExport::start(
        &pool().await,
        who,
        "req-export",
        Export::TransitTickets(ReportPeriod::parse(&day, &day).unwrap()),
        None,
        rows,
    )
    .await?;
    let mut text = String::new();
    while let Some(page) = running.next_page().await? {
        text += &page;
    }
    Ok(text)
}

/// Its records as (column, value) lookups; no test value holds a comma.
fn records(csv: &str) -> Vec<BTreeMap<String, String>> {
    let mut lines = csv.split_terminator("\r\n");
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    lines
        .map(|line| {
            let values: Vec<&str> = line.split(',').collect();
            assert_eq!(values.len(), header.len(), "{line}");
            header
                .iter()
                .zip(values)
                .map(|(h, v)| (h.to_string(), v.to_owned()))
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn pos18_the_tickets_export_has_each_ticket_of_a_paid_sale_and_no_others() {
    let depot = depot(150).await;
    let first = pay(&depot, &sell(&depot, 2).await).await;
    let second = pay(&depot, &sell(&depot, 1).await).await;
    refunded(&depot, ticket(&first, 1)).await;
    let pool = pool().await;
    succeeded(db::validate_ticket(&pool, &depot.seller, key(), "req", ticket(&second, 0)).await);
    // Open and voided sales are not in it.
    sell(&depot, 1).await;
    let voided = sell(&depot, 1).await;
    succeeded(
        db::void_ticket_sale(
            &pool,
            &depot.seller,
            key(),
            "req",
            uuid(&voided, "sale_id"),
            "left",
        )
        .await,
    );

    // Read two rows a page, so the pages join inside a sale.
    let csv = export(&depot.owner, 2).await.unwrap();
    let rows = records(&csv);
    assert_eq!(rows.len(), 3, "{csv}");
    let header = csv.split("\r\n").next().unwrap();
    assert!(header.starts_with("ticket_id,sale_id,ticket_no,receipt_number,paid_at"));
    assert!(header.ends_with(",branch_id"), "branch_id last: {header}");

    let a = &rows[0];
    for (column, value) in [
        ("ticket_id", ticket(&first, 0).to_string()),
        ("sale_id", first["sale_id"].as_str().unwrap().to_owned()),
        ("ticket_no", "1".into()),
        (
            "receipt_number",
            first["receipt_number"].as_str().unwrap().to_owned(),
        ),
        ("paid_by_user_id", depot.host_user.to_string()),
        ("sold_by_user_id", depot.seller_user.to_string()),
        ("trip_id", depot.trip.to_string()),
        ("route_id", depot.route.to_string()),
        ("route_name", "Lusaka - Kitwe".into()),
        ("origin", "1".into()),
        ("origin_name", "Lusaka".into()),
        ("destination", "2".into()),
        ("destination_name", "Kabwe".into()),
        ("seat_no", String::new()),
        ("amount_minor", "15000".into()),
        ("currency", "ZMW".into()),
        ("status", "valid".into()),
        ("validated_at", String::new()),
        ("refunded_minor", String::new()),
        ("refunded_at", String::new()),
        ("till_session_id", depot.till_session.to_string()),
        // The sale's money and tax are on its first ticket only.
        ("cash_minor", "30000".into()),
        ("recorded_external_minor", "0".into()),
        ("tax_rate_percent", String::new()),
        ("tax_minor", String::new()),
    ] {
        assert_eq!(a[column], value, "{column}");
    }
    assert!(!a["paid_at"].is_empty());
    assert!(!a["departs_at"].is_empty());
    assert!(!a["till_code"].is_empty());
    assert!(!a["branch_id"].is_empty());

    let b = &rows[1];
    assert_eq!(b["ticket_no"], "2");
    assert_eq!(b["status"], "cancelled");
    assert_eq!(b["refunded_minor"], "15000");
    assert!(!b["refunded_at"].is_empty());
    assert_eq!(
        b["cash_minor"], "",
        "the sale's figures are on its first ticket"
    );

    let c = &rows[2];
    assert_eq!(c["sale_id"], second["sale_id"].as_str().unwrap());
    assert_eq!(c["status"], "validated");
    assert!(!c["validated_at"].is_empty());

    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'export_transit_tickets'",
    )
    .bind(depot.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1, "audited before its first row");
}

#[tokio::test]
async fn v2_the_tickets_export_is_refused_outside_transit() {
    let retail = shop(160).await;
    let refused = export(&retail.owner, 50).await;
    assert!(
        matches!(refused, Err(CommandError::Refused("product_not_enabled"))),
        "{refused:?}"
    );
}
