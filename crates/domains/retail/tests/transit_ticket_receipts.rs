//! POS-08, POS-09 and V2 (decided by Mwapsam 27 Dec 2026): a paid Transit
//! ticket sale's receipt, found by its number and reprinted at a till by the
//! same rule as a sale's and a Restaurant bill's. A member reads it with
//! `sale.read`; at a till, `sale.read`, or `sale.read_own` for a till session
//! the cashier opened, reads and (with `receipt.reprint`) reprints it.
//! Anything else learns nothing (`receipt_not_found` / no receipt), and
//! another product's organization is refused `product_not_enabled`. A
//! reprint is numbered per ticket sale and never makes a sale, a ticket or a
//! number. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_transit_ticket_receipts_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::{
        sale::{TenderIntent, TenderKind},
        transit::{FareAmount, Leg, RouteName, RouteStops, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{Currency, IdempotencyKey, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, refused, shop, shop_address, signed_in, succeeded,
    superuser, user, uuid,
};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    /// The owner at the till: holds `sale.read`.
    owner_at_till: Cashier,
    /// Opened the till session and takes the payments.
    host: Cashier,
    /// Another cashier at the till, who didn't open the session.
    seller: Cashier,
    till_code: String,
    trip: Uuid,
}

/// A Transit organization with a three-stop route, a K150 fare from stop 1
/// to 2, a ten-seat trip and an open till session.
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
    let owner_at_till = at_till(&pool, &owner_user, org, till).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let seller = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    let till_code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    Depot {
        org,
        owner,
        owner_at_till,
        host,
        seller,
        till_code,
        trip,
    }
}

/// A paid sale of two tickets from stop 1 to 2 (K300): its id and receipt
/// number.
async fn paid_sale(depot: &Depot) -> (Uuid, String) {
    let pool = pool().await;
    let legs = vec![
        TicketRequest::new(Leg::parse(1, 2).unwrap(), None),
        TicketRequest::new(Leg::parse(1, 2).unwrap(), None),
    ];
    let sale = succeeded(
        db::create_ticket_sale(
            &pool,
            &depot.seller,
            "req",
            Uuid::now_v7(),
            depot.trip,
            legs,
        )
        .await,
    );
    let sale = uuid(&sale, "sale_id");
    let cash = TenderIntent {
        payable: k(30_000),
        amount: None,
        kind: TenderKind::Cash {
            received: k(50_000),
            change: k(20_000),
        },
    };
    let paid = succeeded(
        db::tender_ticket_sale(&pool, &depot.host, key(), "req", sale, cash, false).await,
    );
    let number = paid["receipt_number"].as_str().unwrap().to_owned();
    (sale, number)
}

async fn read(reader: SaleReader<'_>, number: &str) -> Result<Option<Value>, CommandError> {
    db::read_ticket_receipt(&pool().await, reader, number).await
}

async fn reprint_with(
    who: &Cashier,
    key: IdempotencyKey,
    number: &str,
) -> Result<Completed, CommandError> {
    db::reprint_ticket_receipt(&pool().await, who, key, "req-reprint", number).await
}

#[tokio::test]
async fn pos08_a_paid_ticket_sales_receipt_is_found_by_its_number() {
    let depot = depot(10).await;
    shop_address(depot.org, "Plot 1").await;
    let (sale, number) = paid_sale(&depot).await;
    // Slice 2d: later changes never reach a receipt already issued.
    shop_address(depot.org, "Plot 2").await;

    let receipt = read(SaleReader::Member(&depot.owner), &number)
        .await
        .unwrap()
        .expect("the owner reads it");
    assert_eq!(receipt["receipt_number"], number.as_str());
    assert_eq!(uuid(&receipt, "sale_id"), sale);
    assert_eq!(receipt["status"], "paid");
    assert_eq!(receipt["total_minor"], 30_000);
    assert_eq!(receipt["till"]["code"], depot.till_code.as_str());
    assert!(receipt["organization_name"].is_string(), "{receipt}");
    assert!(receipt["issued_at"].is_string(), "{receipt}");
    assert_eq!(receipt["tpin"], "1002003004");
    assert_eq!(receipt["branch_phone"], "+260211234567");
    assert_eq!(receipt["branch_address"], "Plot 1");
    assert_eq!(receipt["tickets"][0]["route_name"], "Lusaka - Kitwe");
    assert_eq!(receipt["tickets"][1]["origin_name"], "Lusaka");
    assert_eq!(receipt["tenders"][0]["change_minor"], 20_000);
    assert_eq!(receipt["reprint_count"], 0);
    assert!(receipt["reprint"].is_null());

    // At the till: the session's opener, and anyone with sale.read.
    assert_eq!(
        read(SaleReader::Terminal(&depot.host), &number)
            .await
            .unwrap(),
        Some(receipt.clone())
    );
    assert!(
        read(SaleReader::Terminal(&depot.owner_at_till), &number)
            .await
            .unwrap()
            .is_some()
    );
    // A cashier who didn't open the session learns nothing; nor does a
    // number nobody issued.
    assert_eq!(
        read(SaleReader::Terminal(&depot.seller), &number)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        read(SaleReader::Member(&depot.owner), "B01-T99-000001")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn pos09_a_ticket_reprint_is_numbered_per_sale_and_a_retry_replays() {
    let depot = depot(20).await;
    let (sale, number) = paid_sale(&depot).await;
    let first_key = key();
    let first = succeeded(reprint_with(&depot.host, first_key, &number).await);
    assert_eq!(uuid(&first, "sale_id"), sale);
    assert_eq!(first["reprint"]["reprint_no"], 1);
    assert_eq!(first["reprint"]["till_code"], depot.till_code.as_str());
    assert!(first["reprint"]["printed_at"].is_string());
    assert_eq!(first["reprint_count"], 1);
    assert_eq!(
        succeeded(reprint_with(&depot.host, first_key, &number).await),
        first,
        "a retry replays"
    );
    let second = succeeded(reprint_with(&depot.owner_at_till, key(), &number).await);
    assert_eq!(second["reprint"]["reprint_no"], 2);
    assert_eq!(
        read(SaleReader::Member(&depot.owner), &number)
            .await
            .unwrap()
            .unwrap()["reprint_count"],
        2
    );
    let (reprints, tickets): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM retail.transit_ticket_sale_reprints \
                 WHERE organization_id = $1), \
                (SELECT count(*) FROM retail.transit_tickets WHERE organization_id = $1)",
    )
    .bind(depot.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (reprints, tickets),
        (2, 2),
        "a reprint makes no ticket and no number"
    );
}

#[tokio::test]
async fn pos09_only_the_sessions_opener_or_sale_read_reprints_a_ticket_receipt() {
    let depot = depot(30).await;
    let (_, number) = paid_sale(&depot).await;
    let seller_key = key();
    assert_eq!(
        refused(reprint_with(&depot.seller, seller_key, &number).await),
        "not_permitted"
    );
    assert_eq!(
        refused(reprint_with(&depot.seller, seller_key, &number).await),
        "not_permitted",
        "stored"
    );
    assert_eq!(
        refused(reprint_with(&depot.host, key(), "B01-T99-000001").await),
        "receipt_not_found"
    );
}

#[tokio::test]
async fn v2_ticket_receipts_are_refused_outside_transit() {
    let retail = shop(40).await;
    assert!(matches!(
        read(SaleReader::Member(&retail.owner), "B01-T01-000001").await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
    assert_eq!(
        refused(reprint_with(&retail.cashier, key(), "B01-T01-000001").await),
        "product_not_enabled"
    );
}
