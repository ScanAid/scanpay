//! V2 numbered seats (decided by Mwapsam 27 Dec 2026): when a trip is
//! scheduled its seats may be numbered. On a numbered trip every ticket
//! takes a seat from 1 to the trip's seat count, and a seat a live ticket
//! holds is refused `seat_taken`; a void or a paid-out refund frees it. An
//! unnumbered trip takes no seat numbers (`seat_not_numbered`) and works as
//! before. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_seats_test`.

use scanpay_retail::{
    db,
    domain::{
        sale::{TenderIntent, TenderKind},
        transit::{FareAmount, Leg, RouteName, RouteStops, SeatNo, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{at_till, k, key, member, options, pool, refused, signed_in, succeeded, user, uuid};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    /// Opened the till session: takes the payments and pays refunds out.
    host: Cashier,
    /// Another cashier at the till: sells tickets.
    seller: Cashier,
    route: Uuid,
}

/// A Transit organization with a three-stop route, a K150 fare from stop 1
/// to 2 and an open till session.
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
    let till = testing::seed_till(&options, org).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let seller = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    Depot {
        org,
        owner,
        host,
        seller,
        route,
    }
}

/// A trip of `seats` seats at `departs_at`, numbered or not; its id.
async fn trip(depot: &Depot, departs_at: &str, seats: i64, numbered: bool) -> Uuid {
    let scheduled = succeeded(
        db::schedule_transit_trip(
            &pool().await,
            &depot.owner,
            key(),
            "req",
            depot.route,
            departs_at,
            Seats::parse(seats).unwrap(),
            numbered,
        )
        .await,
    );
    assert_eq!(scheduled["numbered_seats"], numbered, "{scheduled}");
    uuid(&scheduled, "trip_id")
}

fn seat(n: i64) -> Option<SeatNo> {
    Some(SeatNo::parse(n).unwrap())
}

/// Tickets from stop 1 to 2, one for each seat given (`None` for no seat).
fn tickets(seats: &[Option<SeatNo>]) -> Vec<TicketRequest> {
    seats
        .iter()
        .map(|s| TicketRequest::new(Leg::parse(1, 2).unwrap(), *s))
        .collect()
}

async fn sell_as(
    who: &Cashier,
    sale: Uuid,
    trip: Uuid,
    seats: &[Option<SeatNo>],
) -> Result<Completed, CommandError> {
    db::create_ticket_sale(&pool().await, who, "req", sale, trip, tickets(seats)).await
}

async fn sell(depot: &Depot, trip: Uuid, seats: &[Option<SeatNo>]) -> Value {
    succeeded(sell_as(&depot.seller, Uuid::now_v7(), trip, seats).await)
}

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

#[test]
fn v2_a_seat_number_is_1_to_200() {
    assert!(SeatNo::parse(0).is_err());
    assert!(SeatNo::parse(201).is_err());
    assert_eq!(SeatNo::parse(200).unwrap().number(), 200);
    assert_eq!(SeatNo::parse(-1).unwrap_err().code(), "seat_invalid");
}

#[tokio::test]
async fn v2_a_numbered_trips_tickets_take_their_seats() {
    let depot = depot(10).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, true).await;
    let sale = sell(&depot, trip, &[seat(3), seat(4)]).await;
    assert_eq!(sale["tickets"][0]["seat_no"], 3);
    assert_eq!(sale["tickets"][1]["seat_no"], 4);
    let paid = pay(&depot, &sale).await;
    assert_eq!(paid["tickets"][1]["seat_no"], 4, "{paid}");
    let ticket = uuid(&paid["tickets"][0], "ticket_id");
    let shown = db::read_ticket(&pool().await, db::SaleReader::Member(&depot.owner), ticket)
        .await
        .unwrap();
    assert_eq!(shown["seat_no"], 3);
}

#[tokio::test]
async fn v2_seat_refusals_are_stored() {
    let depot = depot(20).await;
    let numbered = trip(&depot, "2099-01-01T08:00:00Z", 10, true).await;
    let open = trip(&depot, "2099-01-01T09:00:00Z", 10, false).await;
    sell(&depot, numbered, &[seat(5)]).await;
    for (trip, seats, code) in [
        (numbered, vec![None], "seat_required"),
        (numbered, vec![seat(11)], "seat_out_of_range"),
        (numbered, vec![seat(6), seat(6)], "seat_repeated"),
        (numbered, vec![seat(7), seat(5)], "seat_taken"),
        (open, vec![seat(1)], "seat_not_numbered"),
    ] {
        let sale = Uuid::now_v7();
        assert_eq!(
            refused(sell_as(&depot.seller, sale, trip, &seats).await),
            code
        );
        assert_eq!(
            refused(sell_as(&depot.seller, sale, trip, &seats).await),
            code,
            "stored"
        );
    }
    // An unnumbered trip works as before: no seat, none shown.
    let sale = sell(&depot, open, &[None, None]).await;
    assert!(sale["tickets"][0]["seat_no"].is_null(), "{sale}");
}

#[tokio::test]
async fn v2_a_void_or_a_paid_out_refund_frees_its_seat() {
    let depot = depot(30).await;
    let pool = pool().await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, true).await;
    let voided = sell(&depot, trip, &[seat(1)]).await;
    succeeded(
        db::void_ticket_sale(
            &pool,
            &depot.seller,
            key(),
            "req",
            uuid(&voided, "sale_id"),
            "wrong seat",
        )
        .await,
    );
    let again = sell(&depot, trip, &[seat(1)]).await;
    let paid = pay(&depot, &again).await;
    let ticket = uuid(&paid["tickets"][0], "ticket_id");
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
    assert_eq!(
        refused(sell_as(&depot.seller, Uuid::now_v7(), trip, &[seat(1)]).await),
        "seat_taken",
        "held until the refund is paid out"
    );
    succeeded(db::execute_ticket_refund(&pool, &depot.host, key(), "req", refund).await);
    let third = sell(&depot, trip, &[seat(1)]).await;
    assert_eq!(third["tickets"][0]["seat_no"], 1);
}
