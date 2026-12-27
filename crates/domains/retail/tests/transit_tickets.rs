//! V2 (decided by Mwapsam 27 Dec 2026): Transit ticket sales, at a till. A
//! cashier creates an open sale for one scheduled trip with 1 to 20 tickets,
//! each a forward stop pair priced from the fare in force; it holds their
//! seats. The till session's opener tenders it by a sale's rules; the
//! covering tender pays it, issues its receipt number and makes the tickets
//! valid. Before any tender its creator, or anyone at the till holding
//! `till.manage`, voids it, freeing the seats. A valid ticket is validated
//! once at any till while its trip is scheduled; after departure it is
//! expired. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_tickets_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::{
        sale::{RecordedMethod, TenderIntent, TenderKind},
        tax::TaxRate,
        transit::{FareAmount, Leg, RouteName, RouteStops, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, refused, signed_in, succeeded, superuser, user, uuid,
};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    route: Uuid,
    /// A two-seat trip.
    trip: Uuid,
    /// Opened the till session, so takes tenders.
    host: Cashier,
    /// Another cashier at the till: sells tickets.
    seller: Cashier,
    /// A Manager at the till: may void anyone's sale.
    manager: Cashier,
    till_session: Uuid,
}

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
                Seats::parse(2).unwrap(),
                false,
            )
            .await,
        ),
        "trip_id",
    );
    let till = testing::seed_till(&options, org).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let seller = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    let manager = at_till(&pool, &member(org, n + 3, "manager").await, org, till).await;
    let opened =
        succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    // The fare starts when it is set: let it be in force.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    Depot {
        org,
        owner,
        route,
        trip,
        host,
        seller,
        manager,
        till_session: uuid(&opened, "till_session_id"),
    }
}

fn legs(pairs: &[(i64, i64)]) -> Vec<TicketRequest> {
    pairs
        .iter()
        .map(|&(o, d)| TicketRequest::new(Leg::parse(o, d).unwrap(), None))
        .collect()
}

async fn sell_as(
    who: &Cashier,
    sale: Uuid,
    trip: Uuid,
    pairs: &[(i64, i64)],
) -> Result<Completed, CommandError> {
    db::create_ticket_sale(&pool().await, who, "req", sale, trip, legs(pairs)).await
}

async fn sell(depot: &Depot, pairs: &[(i64, i64)]) -> Uuid {
    let sale = Uuid::now_v7();
    succeeded(sell_as(&depot.seller, sale, depot.trip, pairs).await);
    sale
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
    sale: Uuid,
    intent: TenderIntent,
    split: bool,
) -> Result<Completed, CommandError> {
    db::tender_ticket_sale(&pool().await, who, key(), "req", sale, intent, split).await
}

async fn void(who: &Cashier, sale: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::void_ticket_sale(&pool().await, who, key(), "req", sale, reason).await
}

async fn validate(who: &Cashier, ticket: Uuid) -> Result<Completed, CommandError> {
    db::validate_ticket(&pool().await, who, key(), "req", ticket).await
}

fn ticket(sale: &Value, i: usize) -> Uuid {
    sale["tickets"][i]["ticket_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn depart(depot: &Depot) {
    let trip = db::read_transit_trip(&pool().await, SaleReader::Member(&depot.owner), depot.trip)
        .await
        .unwrap();
    succeeded(
        db::depart_transit_trip(
            &pool().await,
            db::TripActor::Terminal(&depot.manager),
            key(),
            "req",
            depot.trip,
            i32::try_from(trip["version"].as_i64().unwrap()).unwrap(),
        )
        .await,
    );
}

#[tokio::test]
async fn v2_a_ticket_sale_is_priced_from_the_fare_and_paid_by_the_sessions_opener() {
    let depot = depot(100).await;
    let sale_id = Uuid::now_v7();
    let open = succeeded(sell_as(&depot.seller, sale_id, depot.trip, &[(1, 2), (1, 2)]).await);
    assert_eq!(open["status"], "open");
    assert_eq!(open["total_minor"], 30_000);
    assert_eq!(open["remaining_minor"], 30_000);
    assert_eq!(open["tickets"][0]["status"], "pending");
    assert_eq!(open["tickets"][0]["origin_name"], "Lusaka");
    assert_eq!(open["tickets"][0]["destination_name"], "Kabwe");
    assert_eq!(open["tickets"][1]["ticket_no"], 2);
    assert!(open["receipt_number"].is_null());

    // The device's sale id is the key: a retry returns the stored result, the
    // same id for other tickets is refused.
    let again = succeeded(sell_as(&depot.seller, sale_id, depot.trip, &[(1, 2), (1, 2)]).await);
    assert_eq!(again["sale_id"], open["sale_id"]);
    assert!(matches!(
        sell_as(&depot.seller, sale_id, depot.trip, &[(1, 2)]).await,
        Err(CommandError::IdempotencyConflict)
    ));

    assert_eq!(
        refused(tender(&depot.seller, sale_id, cash(30_000, 30_000, 0), false).await),
        "not_permitted"
    );
    assert_eq!(
        refused(tender(&depot.host, sale_id, cash(29_000, 30_000, 1_000), false).await),
        "total_mismatch"
    );
    let paid = succeeded(tender(&depot.host, sale_id, cash(30_000, 35_000, 5_000), false).await);
    assert_eq!(paid["status"], "paid");
    assert_eq!(paid["tenders"][0]["change_minor"], 5_000);
    assert!(paid["receipt_number"].as_str().unwrap().starts_with("B01-"));
    assert_eq!(paid["tickets"][0]["status"], "valid");
    assert_eq!(paid["tickets"][1]["status"], "valid");
    assert_eq!(
        refused(tender(&depot.host, sale_id, cash(30_000, 30_000, 0), false).await),
        "ticket_sale_not_open"
    );

    let mut conn = superuser().await;
    let kept: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE source_ref = $1 AND kind = 'ticket_in'",
    )
    .bind(sale_id)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(kept, 30_000, "the till keeps the fare, not the change");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events WHERE organization_id = $1 \
           AND event_type = 'transit_ticket_sale.completed' AND aggregate_id = $2",
    )
    .bind(depot.org.as_uuid())
    .bind(sale_id)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(events, 1);

    let read = db::get_ticket_sale(&pool().await, &depot.seller, sale_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read["status"], "paid");
}

#[tokio::test]
async fn v2_a_sale_needs_a_fare_a_stop_on_the_route_a_seat_and_one_to_twenty_tickets() {
    let depot = depot(110).await;
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 3)]).await),
        "fare_not_set"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 4)]).await),
        "stop_not_on_route"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[]).await),
        "ticket_count_invalid"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2); 21]).await),
        "ticket_count_invalid"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2); 3]).await),
        "trip_full"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), Uuid::now_v7(), &[(1, 2)]).await),
        "trip_not_found"
    );
    assert_eq!(
        refused(
            sell_as(
                &depot.seller,
                "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                depot.trip,
                &[(1, 2)]
            )
            .await
        ),
        "ticket_sale_id_invalid"
    );
    // An open sale holds its seats; voiding it frees them.
    let held = sell(&depot, &[(1, 2), (1, 2)]).await;
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2)]).await),
        "trip_full"
    );
    succeeded(void(&depot.seller, held, "wrong trip").await);
    sell(&depot, &[(1, 2)]).await;
}

#[tokio::test]
async fn v2_a_ticket_sale_keeps_the_tax_rate_in_force() {
    let depot = depot(120).await;
    succeeded(
        db::create_tax_rate(
            &pool().await,
            &depot.owner,
            key(),
            "req",
            TaxRate::parse_percent("16").unwrap(),
            None,
        )
        .await,
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let sale = succeeded(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2)]).await);
    assert_eq!(sale["tax"]["rate_percent"], "16.00");
    assert_eq!(sale["tax"]["tax_minor"], 2_069);
}

#[tokio::test]
async fn v2_only_the_creator_or_a_manager_voids_and_only_before_a_tender() {
    let depot = depot(130).await;
    let sale = sell(&depot, &[(1, 2)]).await;
    assert_eq!(
        refused(void(&depot.host, sale, "no").await),
        "void_not_allowed"
    );
    assert_eq!(
        refused(void(&depot.seller, sale, " ").await),
        "reason_required"
    );
    let voided = succeeded(void(&depot.manager, sale, "customer left").await);
    assert_eq!(voided["status"], "voided");
    assert_eq!(voided["tickets"][0]["status"], "voided");
    assert_eq!(
        refused(void(&depot.seller, sale, "again").await),
        "ticket_sale_not_open"
    );

    let split = sell(&depot, &[(1, 2), (1, 2)]).await;
    let part = TenderIntent {
        payable: k(30_000),
        amount: Some(k(10_000)),
        kind: TenderKind::Recorded {
            method: RecordedMethod::MobileMoney,
            reference: None,
        },
    };
    assert_eq!(
        refused(tender(&depot.host, split, part.clone(), false).await),
        "tender_kind_disabled"
    );
    let partly = succeeded(tender(&depot.host, split, part, true).await);
    assert_eq!(partly["remaining_minor"], 20_000);
    assert_eq!(partly["tickets"][0]["status"], "pending");
    assert_eq!(
        refused(void(&depot.seller, split, "too late").await),
        "ticket_sale_has_tender"
    );
}

#[tokio::test]
async fn v2_a_valid_ticket_is_validated_once_at_any_till_and_expires_at_departure() {
    let depot = depot(140).await;
    let pool = pool().await;
    let sale_id = Uuid::now_v7();
    let open = succeeded(sell_as(&depot.seller, sale_id, depot.trip, &[(1, 2), (1, 2)]).await);
    let (first, second) = (ticket(&open, 0), ticket(&open, 1));
    assert_eq!(
        refused(validate(&depot.seller, first).await),
        "ticket_not_valid"
    );
    succeeded(tender(&depot.host, sale_id, cash(30_000, 30_000, 0), false).await);

    // A conductor's device: another till of the organization.
    let options = options().await;
    let bus = testing::seed_till(&options, depot.org).await;
    let conductor = at_till(
        &pool,
        &member(depot.org, 149, "cashier").await,
        depot.org,
        bus,
    )
    .await;
    let checked = db::read_ticket(&pool, SaleReader::Terminal(&conductor), first)
        .await
        .unwrap();
    assert_eq!(checked["status"], "valid");
    let boarded = succeeded(validate(&conductor, first).await);
    assert_eq!(boarded["status"], "validated");
    assert!(boarded["validated_at"].is_string());
    assert_eq!(
        refused(validate(&conductor, first).await),
        "ticket_already_validated"
    );

    depart(&depot).await;
    assert_eq!(
        refused(validate(&conductor, second).await),
        "ticket_expired"
    );
    let expired = db::read_ticket(&pool, SaleReader::Member(&depot.owner), second)
        .await
        .unwrap();
    assert_eq!(expired["status"], "expired");
}

#[tokio::test]
async fn v2_a_departed_trip_takes_no_payment_and_a_trip_with_tickets_is_not_cancelled() {
    let depot = depot(150).await;
    let pool = pool().await;
    let sale = sell(&depot, &[(1, 2)]).await;
    let trip = db::read_transit_trip(&pool, SaleReader::Member(&depot.owner), depot.trip)
        .await
        .unwrap();
    assert_eq!(
        refused(
            db::cancel_transit_trip(
                &pool,
                &depot.owner,
                key(),
                "req",
                depot.trip,
                i32::try_from(trip["version"].as_i64().unwrap()).unwrap(),
                "bus broke down",
            )
            .await
        ),
        "trip_has_tickets"
    );
    depart(&depot).await;
    assert_eq!(
        refused(tender(&depot.host, sale, cash(15_000, 15_000, 0), false).await),
        "trip_departed"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2)]).await),
        "trip_departed"
    );
}

#[tokio::test]
async fn v2_a_till_session_with_an_open_ticket_sale_cannot_close() {
    let depot = depot(160).await;
    let pool = pool().await;
    let sale = sell(&depot, &[(1, 2)]).await;
    assert_eq!(
        refused(
            db::close_till_session(
                &pool,
                &depot.host,
                key(),
                "req",
                depot.till_session,
                k(10_000)
            )
            .await
        ),
        "open_ticket_sales_remain"
    );
    succeeded(tender(&depot.host, sale, cash(15_000, 15_000, 0), false).await);
    succeeded(
        db::close_till_session(
            &pool,
            &depot.host,
            key(),
            "req",
            depot.till_session,
            k(25_000),
        )
        .await,
    );
}

#[tokio::test]
async fn v2_tickets_are_refused_outside_transit_and_another_tills_or_organizations_are_unknown() {
    let stranger = depot(180).await;
    let depot = depot(170).await;
    let pool = pool().await;
    let sale_id = Uuid::now_v7();
    let open = succeeded(sell_as(&depot.seller, sale_id, depot.trip, &[(1, 2)]).await);
    let first = ticket(&open, 0);

    let options = options().await;
    let other_till = testing::seed_till(&options, depot.org).await;
    let elsewhere = at_till(
        &pool,
        &member(depot.org, 179, "cashier").await,
        depot.org,
        other_till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &elsewhere, key(), "req", other_till, k(0)).await);
    assert_eq!(
        refused(tender(&elsewhere, sale_id, cash(15_000, 15_000, 0), false).await),
        "ticket_sale_not_found"
    );
    assert_eq!(
        refused(void(&elsewhere, sale_id, "no").await),
        "ticket_sale_not_found"
    );
    assert!(
        db::get_ticket_sale(&pool, &elsewhere, sale_id)
            .await
            .unwrap()
            .is_none()
    );

    assert_eq!(
        refused(validate(&stranger.seller, first).await),
        "ticket_not_found"
    );
    assert!(matches!(
        db::read_ticket(&pool, SaleReader::Member(&stranger.owner), first).await,
        Err(CommandError::Refused("ticket_not_found"))
    ));
    assert_eq!(
        refused(sell_as(&stranger.seller, Uuid::now_v7(), depot.trip, &[(1, 2)]).await),
        "trip_not_found"
    );

    testing::seed_product(&options, depot.org, Product::Retail).await;
    assert_eq!(
        refused(tender(&depot.host, sale_id, cash(15_000, 15_000, 0), false).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), depot.trip, &[(1, 2)]).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(validate(&depot.seller, first).await),
        "product_not_enabled"
    );
    let _ = depot.route;
}
