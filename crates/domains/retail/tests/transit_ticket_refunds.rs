//! V2 (decided by Mwapsam 27 Dec 2026): cancelling a paid Transit ticket
//! before departure is an approved refund, like a cash refund. A cashier at
//! any till asks for it (`refund.request`): the refund is for the ticket's
//! fare, never past the cash its sale kept less the sale's other refunds.
//! workflow's approval decides it (`approval.decided`, kind
//! `ticket_refund`); the opener of an open till session pays it out
//! (`till.operate`) while the trip is scheduled, and the ticket is cancelled
//! and its seat freed in the same transaction. Against real PostgreSQL with
//! the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_transit_ticket_refunds_test`.

use scanpay_retail::{
    consumers,
    db::{self, SaleReader},
    domain::{
        sale::{RecordedMethod, TenderIntent, TenderKind},
        transit::{FareAmount, Leg, RouteName, RouteStops, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, OutboxEvent, SignedIn, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{at_till, k, key, member, options, pool, refused, signed_in, succeeded, user, uuid};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    /// A two-seat trip; the fare from stop 1 to 2 is K150.
    trip: Uuid,
    /// Opened the till session: takes tenders and pays refunds out.
    host: Cashier,
    /// Another cashier at the till: sells tickets and asks for refunds.
    seller: Cashier,
    /// A Manager at the till: departs the trip.
    manager: Cashier,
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
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    // The fare starts when it is set: let it be in force.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    Depot {
        org,
        owner,
        trip,
        host,
        seller,
        manager,
    }
}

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

fn sale_id(sale: &Value) -> Uuid {
    uuid(sale, "sale_id")
}

fn ticket(sale: &Value, i: usize) -> Uuid {
    sale["tickets"][i]["ticket_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// Sells `tickets` tickets and pays for them in cash.
async fn paid(depot: &Depot, tickets: usize) -> Value {
    let sale = sell(depot, tickets).await;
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
            sale_id(&sale),
            intent,
            false,
        )
        .await,
    )
}

async fn request(who: &Cashier, ticket: Uuid) -> Result<Completed, CommandError> {
    db::request_ticket_refund(&pool().await, who, key(), "req", ticket).await
}

async fn execute(who: &Cashier, refund: Uuid) -> Result<Completed, CommandError> {
    db::execute_ticket_refund(&pool().await, who, key(), "req", refund).await
}

/// workflow's `approval.decided` for refund `refund`, as the worker would
/// deliver it to retail, twice (a redelivery replays).
async fn decided(org: OrganizationId, refund: Uuid, status: &str, approver: Uuid) {
    let approval = Uuid::now_v7();
    let event = OutboxEvent {
        event_id: Uuid::now_v7(),
        event_type: "approval.decided".to_owned(),
        event_version: 1,
        producer: "workflow".to_owned(),
        organization_id: Some(org),
        aggregate_type: "approval_request".to_owned(),
        aggregate_id: approval,
        aggregate_version: 2,
        correlation_id: "req-decided".to_owned(),
        payload: json!({
            "approval_id": approval,
            "kind": "ticket_refund",
            "subject_id": refund,
            "subject_ref": refund,
            "status": status,
            "decided_by_user_id": approver,
        }),
        attempts: 0,
    };
    let pool = pool().await;
    consumers::approval_decided(&pool, &event).await.unwrap();
    consumers::approval_decided(&pool, &event).await.unwrap();
}

async fn read_ticket(depot: &Depot, ticket: Uuid) -> Value {
    db::read_ticket(&pool().await, SaleReader::Member(&depot.owner), ticket)
        .await
        .unwrap()
}

async fn read_refund(depot: &Depot, refund: Uuid) -> Value {
    db::read_ticket_refund(&pool().await, SaleReader::Member(&depot.owner), refund)
        .await
        .unwrap()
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

async fn outbox_count(org: OrganizationId, event_type: &str) -> i64 {
    let mut conn = common::superuser().await;
    sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events \
         WHERE organization_id = $1 AND event_type = $2",
    )
    .bind(org.as_uuid())
    .bind(event_type)
    .fetch_one(&mut conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn v2_a_ticket_refund_is_requested_approved_then_paid_out_and_cancels_the_ticket() {
    let depot = depot(100).await;
    let pool = pool().await;
    let sale = paid(&depot, 2).await;
    let first = ticket(&sale, 0);

    let same = key();
    let requested =
        succeeded(db::request_ticket_refund(&pool, &depot.seller, same, "req", first).await);
    assert_eq!(requested["state"], "requested");
    assert_eq!(requested["ticket_id"], first.to_string());
    assert_eq!(requested["sale_id"], sale_id(&sale).to_string());
    assert_eq!(requested["amount_minor"], 15_000);
    assert_eq!(requested["currency"], "ZMW");
    let refund = uuid(&requested, "refund_id");
    let again = db::request_ticket_refund(&pool, &depot.seller, same, "req", first)
        .await
        .unwrap();
    assert!(again.replayed, "the same key replays");
    assert_eq!(outbox_count(depot.org, "ticket_refund.requested").await, 1);

    // While a refund is open the ticket can't board, nor be asked for twice.
    assert_eq!(
        refused(db::validate_ticket(&pool, &depot.seller, key(), "req", first).await),
        "ticket_refund_pending"
    );
    assert_eq!(
        refused(request(&depot.seller, first).await),
        "ticket_refund_pending"
    );
    assert_eq!(
        refused(execute(&depot.host, refund).await),
        "refund_not_authorized"
    );

    decided(depot.org, refund, "approved", depot.owner.user_id()).await;
    assert_eq!(read_refund(&depot, refund).await["state"], "authorized");

    // Only the session's opener pays out.
    assert_eq!(
        refused(execute(&depot.seller, refund).await),
        "not_permitted"
    );
    // The trip is full until the refund is paid out.
    assert_eq!(
        refused(
            db::create_ticket_sale(
                &pool,
                &depot.seller,
                "req",
                Uuid::now_v7(),
                depot.trip,
                vec![TicketRequest::new(Leg::parse(1, 2).unwrap(), None)],
            )
            .await
        ),
        "trip_full"
    );
    let executed = succeeded(execute(&depot.host, refund).await);
    assert_eq!(executed["state"], "executed");
    assert_eq!(
        executed["executed_by_user_id"],
        depot.host.user_id().to_string()
    );
    assert_eq!(read_ticket(&depot, first).await["status"], "cancelled");
    assert_eq!(
        read_ticket(&depot, ticket(&sale, 1)).await["status"],
        "valid"
    );
    assert_eq!(outbox_count(depot.org, "ticket_refund.executed").await, 1);
    assert_eq!(
        refused(execute(&depot.host, refund).await),
        "refund_not_authorized"
    );
    assert_eq!(
        refused(db::validate_ticket(&pool, &depot.seller, key(), "req", first).await),
        "ticket_not_valid"
    );
    // Its seat is free again.
    sell(&depot, 1).await;

    let mut conn = common::superuser().await;
    let out: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'refund_out' AND source_ref = $2",
    )
    .bind(depot.org.as_uuid())
    .bind(refund)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(out, 15_000, "one refund_out of the refund's amount");
}

#[tokio::test]
async fn v2_refunds_are_refused_for_unpaid_validated_unknown_and_departed_tickets() {
    let depot = depot(110).await;
    let pool = pool().await;
    let open = sell(&depot, 1).await;
    assert_eq!(
        refused(request(&depot.seller, ticket(&open, 0)).await),
        "ticket_not_valid"
    );
    succeeded(
        db::void_ticket_sale(&pool, &depot.seller, key(), "req", sale_id(&open), "left").await,
    );

    let sale = paid(&depot, 2).await;
    let (boarded, waiting) = (ticket(&sale, 0), ticket(&sale, 1));
    succeeded(db::validate_ticket(&pool, &depot.seller, key(), "req", boarded).await);
    assert_eq!(
        refused(request(&depot.seller, boarded).await),
        "ticket_already_validated"
    );
    assert_eq!(
        refused(request(&depot.seller, Uuid::now_v7()).await),
        "ticket_not_found"
    );

    let refund = uuid(
        &succeeded(request(&depot.seller, waiting).await),
        "refund_id",
    );
    decided(depot.org, refund, "approved", depot.owner.user_id()).await;
    depart(&depot).await;
    assert_eq!(refused(execute(&depot.host, refund).await), "trip_departed");
    assert_eq!(read_ticket(&depot, waiting).await["status"], "expired");
}

#[tokio::test]
async fn v2_a_ticket_refund_gives_back_only_the_cash_the_sale_kept() {
    let depot = depot(120).await;
    let pool = pool().await;
    let sale = sell(&depot, 2).await;
    let id = sale_id(&sale);
    let recorded = TenderIntent {
        payable: k(30_000),
        amount: Some(k(20_000)),
        kind: TenderKind::Recorded {
            method: RecordedMethod::MobileMoney,
            reference: None,
        },
    };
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

    let first = succeeded(request(&depot.seller, ticket(&sale, 0)).await);
    assert_eq!(first["amount_minor"], 10_000, "only the cash the sale kept");
    assert_eq!(
        refused(request(&depot.seller, ticket(&sale, 1)).await),
        "exceeds_cash_paid"
    );

    // A rejected refund frees its cash and leaves the ticket valid.
    decided(
        depot.org,
        uuid(&first, "refund_id"),
        "rejected",
        depot.owner.user_id(),
    )
    .await;
    assert_eq!(
        read_ticket(&depot, ticket(&sale, 0)).await["status"],
        "valid"
    );
    let second = succeeded(request(&depot.seller, ticket(&sale, 1)).await);
    assert_eq!(second["amount_minor"], 10_000);
}

#[tokio::test]
async fn v2_a_refund_waits_for_enough_cash_in_the_paying_till() {
    let depot = depot(130).await;
    let pool = pool().await;
    let options = options().await;
    let sale = paid(&depot, 1).await;
    let refund = uuid(
        &succeeded(request(&depot.seller, ticket(&sale, 0)).await),
        "refund_id",
    );
    decided(depot.org, refund, "approved", depot.owner.user_id()).await;
    // Another till of the organization, opened with no float.
    let till = testing::seed_till(&options, depot.org).await;
    let other = at_till(
        &pool,
        &member(depot.org, 134, "cashier").await,
        depot.org,
        till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &other, key(), "req", till, k(0)).await);
    assert_eq!(refused(execute(&other, refund).await), "insufficient_cash");
    succeeded(execute(&depot.host, refund).await);
}

#[tokio::test]
async fn r08_another_organization_never_sees_or_refunds_a_ticket() {
    let elsewhere = depot(150).await;
    let depot = depot(140).await;
    let sale = paid(&depot, 1).await;
    let first = ticket(&sale, 0);
    assert_eq!(
        refused(request(&elsewhere.seller, first).await),
        "ticket_not_found"
    );
    let refund = uuid(&succeeded(request(&depot.seller, first).await), "refund_id");
    assert!(
        db::read_ticket_refund(&pool().await, SaleReader::Member(&elsewhere.owner), refund)
            .await
            .unwrap()
            .is_none()
    );
    decided(depot.org, refund, "approved", depot.owner.user_id()).await;
    assert_eq!(
        refused(execute(&elsewhere.host, refund).await),
        "refund_not_found"
    );
}

#[tokio::test]
async fn v2_ticket_refunds_are_refused_outside_transit() {
    let pool = pool().await;
    let options = options().await;
    let owner = user(160).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let cashier = at_till(&pool, &member(org, 161, "cashier").await, org, till).await;
    assert_eq!(
        refused(request(&cashier, Uuid::now_v7()).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(execute(&cashier, Uuid::now_v7()).await),
        "product_not_enabled"
    );
}
