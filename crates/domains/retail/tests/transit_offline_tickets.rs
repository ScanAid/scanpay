//! Offline ticket sales (V2 and V17 for Transit, decided by Mwapsam 27 Dec
//! 2026): a device sells cash tickets without a connection and syncs each
//! sale later. One whose checks pass becomes a paid sale with a receipt; a
//! ticket the passenger boarded when it was sold arrives validated. One that
//! needs a person (too old, a fare that differs from the one in force when it
//! was made, a full trip, a taken seat, a departed trip unless every ticket
//! was boarded before it departed, a cancelled trip, no open session of the
//! syncing cashier, a sale id in use) is held whole. An Owner or Manager,
//! never the member who synced it unless the only active member, accepts it
//! (a paid sale at the price paid, flagged, over the trip's seats if need be,
//! a taken seat dropped) or rejects it (never a sale). Against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_transit_offline_tickets_test`.

use scanpay_retail::{
    db::{self, OfflineTicket, OfflineTicketSale},
    domain::{
        sale::ClientFigures,
        transit::{FareAmount, Leg, RouteName, RouteStops, SeatNo, Seats, TicketRequest},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, Terminal, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{
    HOUR_MS, at_till, backdate_open_sessions, confirmed, id_at, k, key, member, now_ms, options,
    pool, refused, signed_in, succeeded, superuser, user, uuid,
};

struct Depot {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    manager_user: scanpay_tx::testing::SeededUser,
    /// Opened the till session (an hour-old sale was made during it) and
    /// syncs the device's sales.
    conductor: Cashier,
    /// The conductor's member token, to show nobody reviews their own sync.
    conductor_member: SignedIn,
    route: Uuid,
    till_code: String,
}

/// A Transit organization with a three-stop route, a K150 fare from stop 1
/// to 2 and a till session open for 100 hours.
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
    // In force since well before any sale the tests make.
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
    sqlx::query(
        "UPDATE retail.transit_fares SET effective_from = effective_from - interval '100 hours', \
           created_at = created_at - interval '100 hours' WHERE organization_id = $1",
    )
    .bind(org.as_uuid())
    .execute(&mut no_triggers().await)
    .await
    .unwrap();
    let till = testing::seed_till(&options, org).await;
    let conductor_user = member(org, n + 1, "cashier").await;
    let conductor = at_till(&pool, &conductor_user, org, till).await;
    let conductor_member = signed_in(&pool, &conductor_user, org).await;
    let manager_user = member(org, n + 2, "manager").await;
    let manager = signed_in(&pool, &manager_user, org).await;
    succeeded(db::open_till_session(&pool, &conductor, key(), "req", till, k(10_000)).await);
    backdate_open_sessions(org).await;
    let till_code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    Depot {
        org,
        owner,
        manager,
        manager_user,
        conductor,
        conductor_member,
        route,
        till_code,
    }
}

async fn no_triggers() -> sqlx::PgConnection {
    let mut admin = superuser().await;
    sqlx::query("SET session_replication_role = replica")
        .execute(&mut admin)
        .await
        .unwrap();
    admin
}

/// A trip of `seats` seats on the depot's route at `departs_at`; its id.
async fn trip(depot: &Depot, departs_at: &str, seats: i64, numbered: bool) -> Uuid {
    uuid(
        &succeeded(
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
        ),
        "trip_id",
    )
}

/// One ticket from stop 1 to 2 at `amount`.
fn ticket(amount: i64, boarded: bool, seat: Option<i64>) -> OfflineTicket {
    OfflineTicket {
        leg: Leg::parse(1, 2).unwrap(),
        seat: seat.map(|s| SeatNo::parse(s).unwrap()),
        amount_minor: amount,
        boarded,
    }
}

/// A sale made `ago_ms` ago of `tickets` for `trip`, paid with K500.
async fn made(
    depot: &Depot,
    trip: Uuid,
    ago_ms: i64,
    counter: u32,
    tickets: Vec<OfflineTicket>,
) -> OfflineTicketSale {
    let at = now_ms().await - ago_ms;
    let total: i64 = tickets.iter().map(|t| t.amount_minor).sum();
    OfflineTicketSale {
        sale_id: id_at(at),
        trip_id: trip,
        tickets,
        made_at_ms: at,
        provisional_ref: format!("P-{}-{counter}", depot.till_code),
        figures: ClientFigures {
            payable: k(total),
            cash_received: k(50_000),
            change: k(50_000 - total),
        },
        till_session_id: None,
    }
}

async fn sync(depot: &Depot, sale: &OfflineTicketSale) -> Result<Completed, CommandError> {
    db::sync_ticket_sale(&pool().await, &depot.conductor, "req-sync", sale).await
}

async fn hold(depot: &Depot, sale: &OfflineTicketSale) -> Value {
    let held = succeeded(sync(depot, sale).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    held
}

async fn accept(who: &SignedIn, sale: Uuid) -> Result<Completed, CommandError> {
    db::accept_held_ticket_sale(
        &pool().await,
        who,
        confirmed(who, "accept_held_ticket_sale").await,
        "req-review",
        sale,
        None,
    )
    .await
}

async fn reject(who: &SignedIn, sale: Uuid, reason: &str) -> Result<Completed, CommandError> {
    db::reject_held_ticket_sale(
        &pool().await,
        who,
        confirmed(who, "reject_held_ticket_sale").await,
        "req-review",
        sale,
        reason,
    )
    .await
}

async fn offline_flags(org: OrganizationId, sale: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT flags FROM retail.transit_offline_ticket_sales \
         WHERE organization_id = $1 AND sale_id = $2",
    )
    .bind(org.as_uuid())
    .bind(sale)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

async fn cash_in(org: OrganizationId) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(amount_minor), 0)::bigint FROM retail.cash_movements \
         WHERE organization_id = $1 AND kind = 'ticket_in'",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

fn statuses(sale: &Value) -> Vec<&str> {
    sale["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["status"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn v17_a_clean_offline_sale_is_paid_on_arrival_and_a_boarded_ticket_is_validated() {
    let depot = depot(100).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let sale = made(
        &depot,
        trip,
        HOUR_MS,
        1,
        vec![ticket(15_000, true, None), ticket(15_000, false, None)],
    )
    .await;
    let paid = succeeded(sync(&depot, &sale).await);
    assert_eq!(paid["status"], "paid", "{paid}");
    assert_eq!(paid["sale_id"], sale.sale_id.to_string());
    assert_eq!(paid["total_minor"], 30_000);
    assert!(paid["receipt_number"].is_string(), "{paid}");
    assert_eq!(statuses(&paid), ["validated", "valid"]);
    assert_eq!(cash_in(depot.org).await, 30_000);
    assert!(offline_flags(depot.org, sale.sale_id).await.is_empty());
    assert_eq!(
        succeeded(sync(&depot, &sale).await),
        paid,
        "a retry replays"
    );
}

#[tokio::test]
async fn v17_a_departed_trip_takes_a_sale_whose_tickets_were_all_boarded_before_it_left() {
    let depot = depot(110).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let boarded = made(&depot, trip, HOUR_MS, 1, vec![ticket(15_000, true, None)]).await;
    let waiting = made(&depot, trip, HOUR_MS, 2, vec![ticket(15_000, false, None)]).await;
    succeeded(
        db::depart_transit_trip(
            &pool().await,
            db::TripActor::Member(&depot.manager),
            key(),
            "req",
            trip,
            1,
        )
        .await,
    );
    let paid = succeeded(sync(&depot, &boarded).await);
    assert_eq!(statuses(&paid), ["validated"]);
    assert_eq!(
        hold(&depot, &waiting).await["reasons"],
        json!(["trip_departed"])
    );
}

#[tokio::test]
async fn v17_each_reason_holds_the_sale_whole_and_nothing_is_counted() {
    let depot = depot(120).await;
    let one_seat = trip(&depot, "2099-01-01T08:00:00Z", 1, false).await;
    let numbered = trip(&depot, "2099-01-02T08:00:00Z", 2, true).await;
    let cancelled = trip(&depot, "2099-01-03T08:00:00Z", 5, false).await;
    succeeded(
        db::cancel_transit_trip(
            &pool().await,
            &depot.manager,
            key(),
            "req",
            cancelled,
            1,
            "bus broke",
        )
        .await,
    );

    let old = made(
        &depot,
        one_seat,
        73 * HOUR_MS,
        1,
        vec![ticket(15_000, false, None)],
    )
    .await;
    let held = hold(&depot, &old).await;
    assert_eq!(held["reasons"], json!(["too_old"]));
    assert_eq!(held["provisional_reference"], old.provisional_ref.as_str());
    assert_eq!(hold(&depot, &old).await, held, "a retry replays");

    let cheap = made(
        &depot,
        one_seat,
        HOUR_MS,
        2,
        vec![ticket(12_000, false, None)],
    )
    .await;
    assert_eq!(
        hold(&depot, &cheap).await["reasons"],
        json!(["fare_changed"])
    );

    let two = made(
        &depot,
        one_seat,
        HOUR_MS,
        3,
        vec![ticket(15_000, false, None), ticket(15_000, false, None)],
    )
    .await;
    assert_eq!(hold(&depot, &two).await["reasons"], json!(["trip_full"]));

    // An online sale takes seat 1; the offline one gave it too.
    succeeded(
        db::create_ticket_sale(
            &pool().await,
            &depot.conductor,
            "req",
            Uuid::now_v7(),
            numbered,
            vec![TicketRequest::new(
                Leg::parse(1, 2).unwrap(),
                Some(SeatNo::parse(1).unwrap()),
            )],
        )
        .await,
    );
    let seated = made(
        &depot,
        numbered,
        HOUR_MS,
        4,
        vec![ticket(15_000, false, Some(1))],
    )
    .await;
    assert_eq!(
        hold(&depot, &seated).await["reasons"],
        json!(["seat_taken"])
    );

    let gone = made(
        &depot,
        cancelled,
        HOUR_MS,
        5,
        vec![ticket(15_000, true, None)],
    )
    .await;
    assert_eq!(
        hold(&depot, &gone).await["reasons"],
        json!(["trip_cancelled"])
    );

    assert_eq!(cash_in(depot.org).await, 0, "a held sale moves no cash");
    let tickets: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.transit_tickets WHERE organization_id = $1",
    )
    .bind(depot.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(tickets, 1, "only the online ticket");
}

#[tokio::test]
async fn v17_a_sale_made_before_the_conductors_session_began_is_held() {
    let depot = depot(130).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let before = made(
        &depot,
        trip,
        101 * HOUR_MS,
        1,
        vec![ticket(15_000, false, None)],
    )
    .await;
    assert_eq!(
        hold(&depot, &before).await["reasons"],
        json!(["too_old", "fare_changed", "session_closed"]),
        "the fare began 100 hours ago, after the sale"
    );
}

#[tokio::test]
async fn v17_bad_sales_are_refused_and_stored_but_a_future_one_is_not_stored() {
    let depot = depot(140).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;

    let mut wrong_ref = made(&depot, trip, HOUR_MS, 1, vec![ticket(15_000, false, None)]).await;
    wrong_ref.provisional_ref = "P-NOPE-1".into();
    assert_eq!(
        refused(sync(&depot, &wrong_ref).await),
        "provisional_reference_invalid"
    );
    assert_eq!(
        refused(sync(&depot, &wrong_ref).await),
        "provisional_reference_invalid",
        "stored"
    );

    let mut nowhere = made(&depot, trip, HOUR_MS, 2, vec![ticket(15_000, false, None)]).await;
    nowhere.trip_id = Uuid::now_v7();
    assert_eq!(refused(sync(&depot, &nowhere).await), "trip_not_found");

    let far = made(
        &depot,
        trip,
        HOUR_MS,
        3,
        vec![OfflineTicket {
            leg: Leg::parse(1, 4).unwrap(),
            seat: None,
            amount_minor: 15_000,
            boarded: false,
        }],
    )
    .await;
    assert_eq!(refused(sync(&depot, &far).await), "stop_not_on_route");

    let mut short = made(&depot, trip, HOUR_MS, 4, vec![ticket(15_000, false, None)]).await;
    short.figures.change = k(1);
    assert_eq!(refused(sync(&depot, &short).await), "change_mismatch");

    let seat_on_open = made(
        &depot,
        trip,
        HOUR_MS,
        5,
        vec![ticket(15_000, false, Some(1))],
    )
    .await;
    assert_eq!(
        refused(sync(&depot, &seat_on_open).await),
        "seat_not_numbered"
    );

    let first = made(&depot, trip, HOUR_MS, 6, vec![ticket(15_000, false, None)]).await;
    succeeded(sync(&depot, &first).await);
    let mut again = made(&depot, trip, HOUR_MS, 6, vec![ticket(15_000, false, None)]).await;
    again.provisional_ref = first.provisional_ref.clone();
    assert_eq!(
        refused(sync(&depot, &again).await),
        "provisional_reference_taken"
    );

    let future = made(
        &depot,
        trip,
        -10 * 60 * 1000,
        7,
        vec![ticket(15_000, false, None)],
    )
    .await;
    assert_eq!(refused(sync(&depot, &future).await), "made_at_invalid");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.command_keys WHERE key = $1")
        .bind(future.sale_id)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        stored, 0,
        "a sale from the future is checked again on retry"
    );
}

#[tokio::test]
async fn v17_a_manager_accepts_a_held_sale_over_the_seats_at_the_price_paid_and_flagged() {
    let depot = depot(150).await;
    let numbered = trip(&depot, "2099-01-01T08:00:00Z", 1, true).await;
    succeeded(
        db::create_ticket_sale(
            &pool().await,
            &depot.conductor,
            "req",
            Uuid::now_v7(),
            numbered,
            vec![TicketRequest::new(
                Leg::parse(1, 2).unwrap(),
                Some(SeatNo::parse(1).unwrap()),
            )],
        )
        .await,
    );
    let sale = made(
        &depot,
        numbered,
        HOUR_MS,
        1,
        vec![ticket(12_000, true, Some(1))],
    )
    .await;
    assert_eq!(
        hold(&depot, &sale).await["reasons"],
        json!(["fare_changed", "trip_full", "seat_taken"])
    );
    let accepted = succeeded(accept(&depot.manager, sale.sale_id).await);
    assert_eq!(accepted["status"], "paid", "{accepted}");
    assert_eq!(accepted["total_minor"], 12_000, "the price paid");
    assert_eq!(
        accepted["tickets"][0]["seat_no"],
        Value::Null,
        "a taken seat is dropped"
    );
    assert_eq!(accepted["tickets"][0]["fare_id"], Value::Null);
    assert_eq!(statuses(&accepted), ["validated"]);
    assert_eq!(
        offline_flags(depot.org, sale.sale_id).await,
        ["fare_changed", "trip_full", "seat_taken"]
    );
    assert_eq!(
        cash_in(depot.org).await,
        12_000,
        "the offline sale's cash only"
    );
    assert_eq!(
        refused(accept(&depot.manager, sale.sale_id).await),
        "held_sale_not_open"
    );
}

/// Slice 2f, as for a Retail sale: the manager's PIN at the till, or a step-up
/// on their own phone; a cashier's PIN decides nothing.
#[tokio::test]
async fn slice_2f_a_managers_pin_at_the_till_decides_a_held_ticket_sale() {
    let (pool, depot) = (pool().await, depot(1200).await);
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let (kept, dropped) = (
        made(
            &depot,
            trip,
            80 * HOUR_MS,
            1,
            vec![ticket(15_000, false, None)],
        )
        .await,
        made(
            &depot,
            trip,
            80 * HOUR_MS,
            2,
            vec![ticket(15_000, false, None)],
        )
        .await,
    );
    hold(&depot, &kept).await;
    hold(&depot, &dropped).await;
    let (kept, dropped) = (kept.sale_id, dropped.sale_id);
    let queue = db::list_held_ticket_sales(
        &pool,
        db::SaleReader::Terminal(&depot.conductor),
        Some("held"),
        None,
        10,
    );
    assert_eq!(queue.await.unwrap().held.len(), 2);

    let conductor = Terminal::at_till(&depot.conductor, depot.conductor.user_id());
    let by_cashier = db::accept_held_ticket_sale(&pool, &conductor, key(), "req", kept, None).await;
    assert_eq!(refused(by_cashier), "not_permitted");
    let who = &depot.manager;
    let unconfirmed = db::accept_held_ticket_sale(&pool, who, key(), "req", kept, None).await;
    assert_eq!(refused(unconfirmed), "step_up_required");
    let unconfirmed = db::reject_held_ticket_sale(&pool, who, key(), "req", kept, "no").await;
    assert_eq!(refused(unconfirmed), "step_up_required");

    let manager = Terminal::at_till(&depot.conductor, depot.manager.user_id());
    let accepted = db::accept_held_ticket_sale(&pool, &manager, key(), "req", kept, None).await;
    assert_eq!(succeeded(accepted)["status"], "paid");
    let rejected = db::reject_held_ticket_sale(&pool, &manager, key(), "req", dropped, "no").await;
    assert_eq!(succeeded(rejected)["status"], "rejected");
}

#[tokio::test]
async fn v17_a_rejection_keeps_a_record_and_never_makes_a_sale() {
    let depot = depot(160).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let sale = made(
        &depot,
        trip,
        73 * HOUR_MS,
        1,
        vec![ticket(15_000, false, None)],
    )
    .await;
    hold(&depot, &sale).await;
    assert_eq!(
        refused(reject(&depot.manager, sale.sale_id, " ").await),
        "reason_required"
    );
    let rejected = succeeded(reject(&depot.manager, sale.sale_id, "duplicate").await);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["reject_reason"], "duplicate");
    assert_eq!(cash_in(depot.org).await, 0);
    let sales: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.transit_ticket_sales WHERE organization_id = $1",
    )
    .bind(depot.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(sales, 0);
    assert_eq!(
        refused(accept(&depot.manager, sale.sale_id).await),
        "held_sale_not_open"
    );
}

#[tokio::test]
async fn v17_only_an_owner_or_manager_reviews_and_never_the_one_who_synced_it() {
    let depot = depot(170).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let sale = made(
        &depot,
        trip,
        73 * HOUR_MS,
        1,
        vec![ticket(15_000, false, None)],
    )
    .await;
    hold(&depot, &sale).await;
    assert_eq!(
        refused(accept(&depot.conductor_member, sale.sale_id).await),
        "not_permitted"
    );
    // A Manager who syncs a sale at a till of their own cannot review it.
    let till = testing::seed_till(&options().await, depot.org).await;
    let at = at_till(&pool().await, &depot.manager_user, depot.org, till).await;
    succeeded(db::open_till_session(&pool().await, &at, key(), "req", till, k(1_000)).await);
    let code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    let mut own = made(&depot, trip, HOUR_MS, 2, vec![ticket(15_000, false, None)]).await;
    own.provisional_ref = format!("P-{code}-1");
    let held = succeeded(db::sync_ticket_sale(&pool().await, &at, "req", &own).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(
        refused(accept(&depot.manager, own.sale_id).await),
        "self_review"
    );
    assert_eq!(
        refused(reject(&depot.manager, own.sale_id, "mine").await),
        "self_review"
    );
    succeeded(accept(&depot.owner, own.sale_id).await);
    succeeded(accept(&depot.owner, sale.sale_id).await);
    assert_eq!(
        refused(accept(&depot.manager, Uuid::now_v7()).await),
        "held_sale_not_found"
    );
}

#[tokio::test]
async fn v17_the_queue_lists_held_ticket_sales_and_is_the_organizations_own() {
    let other = depot(190).await;
    let depot = depot(180).await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let first = made(
        &depot,
        trip,
        73 * HOUR_MS,
        1,
        vec![ticket(15_000, false, None)],
    )
    .await;
    let second = made(
        &depot,
        trip,
        73 * HOUR_MS - 1000,
        2,
        vec![ticket(12_000, true, None)],
    )
    .await;
    hold(&depot, &first).await;
    hold(&depot, &second).await;
    let page = db::list_held_ticket_sales(
        &pool().await,
        db::SaleReader::Member(&depot.manager),
        Some("held"),
        None,
        1,
    )
    .await
    .unwrap();
    assert_eq!(page.held.len(), 1);
    assert_eq!(
        page.held[0]["sale_id"],
        second.sale_id.to_string(),
        "newest first"
    );
    assert_eq!(page.held[0]["trip_id"], trip.to_string());
    assert_eq!(page.held[0]["tickets"][0]["boarded"], true);
    assert_eq!(page.held[0]["reasons"], json!(["too_old", "fare_changed"]));
    let rest = db::list_held_ticket_sales(
        &pool().await,
        db::SaleReader::Member(&depot.manager),
        Some("held"),
        page.next_cursor,
        10,
    )
    .await
    .unwrap();
    assert_eq!(rest.held.len(), 1);
    assert_eq!(rest.next_cursor, None);
    let theirs = db::list_held_ticket_sales(
        &pool().await,
        db::SaleReader::Member(&other.manager),
        None,
        None,
        10,
    )
    .await
    .unwrap();
    assert!(theirs.held.is_empty());
    assert_eq!(
        refused(accept(&other.manager, first.sale_id).await),
        "held_sale_not_found"
    );
}

#[tokio::test]
async fn v2_offline_ticket_sales_are_refused_outside_transit() {
    let pool = pool().await;
    let options = options().await;
    let owner = user(200).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let cashier = at_till(&pool, &member(org, 201, "cashier").await, org, till).await;
    let at = now_ms().await - HOUR_MS;
    let sale = OfflineTicketSale {
        sale_id: id_at(at),
        trip_id: Uuid::now_v7(),
        tickets: vec![ticket(15_000, false, None)],
        made_at_ms: at,
        provisional_ref: "P-T01-1".into(),
        figures: ClientFigures {
            payable: k(15_000),
            cash_received: k(15_000),
            change: k(0),
        },
        till_session_id: None,
    };
    assert_eq!(
        refused(db::sync_ticket_sale(&pool, &cashier, "req", &sale).await),
        "product_not_enabled"
    );
}

/// Mwapsam, 1 Jan 2027: one cashier's cash never lands on another's.
#[tokio::test]
async fn accountability_an_accepted_ticket_sale_waits_for_its_makers_own_session() {
    let depot = depot(900).await;
    let pool = pool().await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let one = || vec![ticket(15_000, false, None)];
    let sale = made(&depot, trip, 73 * HOUR_MS, 1, one()).await;
    let unsent = made(&depot, trip, HOUR_MS, 2, one()).await;
    let session = db::current_till_session(&pool, &depot.conductor).await;
    let session = session.unwrap().unwrap().till_session_id;
    let till = depot.conductor.till_id();
    let closed =
        db::close_till_session(&pool, &depot.conductor, key(), "req", session, k(10_000)).await;
    assert_eq!(succeeded(closed)["state"], "closed");
    hold(&depot, &sale).await;

    let next = at_till(
        &pool,
        &member(depot.org, 909, "cashier").await,
        depot.org,
        till,
    )
    .await;
    succeeded(db::open_till_session(&pool, &next, key(), "req", till, k(1_000)).await);
    assert_eq!(
        refused(accept(&depot.manager, sale.sale_id).await),
        "session_not_makers"
    );
    // One the last conductor made, uploaded by the next.
    let held = succeeded(db::sync_ticket_sale(&pool, &next, "req", &unsent).await);
    assert_eq!(held["status"], "held_for_review", "{held}");
    assert_eq!(
        refused(accept(&depot.manager, unsent.sale_id).await),
        "maker_unclear"
    );
    let named = |maker| {
        let (pool, who) = (pool.clone(), &depot.manager);
        async move {
            db::accept_held_ticket_sale(
                &pool,
                who,
                confirmed(who, "accept_held_ticket_sale").await,
                "req",
                unsent.sale_id,
                Some(maker),
            )
            .await
        }
    };
    let last = depot.conductor.user_id();
    assert_eq!(refused(named(last).await), "session_not_makers");
    assert_eq!(refused(named(Uuid::now_v7()).await), "not_a_possible_maker");
    let page = db::list_held_ticket_sales(
        &pool,
        db::SaleReader::Member(&depot.manager),
        None,
        None,
        50,
    )
    .await;
    let held = page.unwrap().held;
    let row = held
        .iter()
        .find(|h| h["sale_id"] == unsent.sale_id.to_string());
    let makers = row.unwrap()["possible_maker_user_ids"].as_array().unwrap();
    assert!(makers.contains(&json!(last)) && makers.contains(&json!(next.user_id())));
}

/// As for a Retail sale: one who may have made it drops it only when nobody
/// else could review it, and the audit says so.
#[tokio::test]
async fn accountability_one_who_may_have_made_a_ticket_sale_rejects_it_only_when_nobody_else_can() {
    let depot = depot(910).await;
    let pool = pool().await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let sale = made(&depot, trip, 0, 1, vec![ticket(14_000, false, None)]).await;
    let session = db::current_till_session(&pool, &depot.conductor).await;
    let session = session.unwrap().unwrap().till_session_id;
    let counted = k(10_000);
    succeeded(
        db::close_till_session(&pool, &depot.conductor, key(), "req", session, counted).await,
    );
    let till = depot.conductor.till_id();
    let manager = at_till(&pool, &depot.manager_user, depot.org, till).await;
    succeeded(db::open_till_session(&pool, &manager, key(), "req", till, k(1_000)).await);
    hold(&depot, &sale).await;
    assert_eq!(
        refused(reject(&depot.manager, sale.sale_id, "never sold").await),
        "self_review",
        "the Owner could review it"
    );
    sqlx::query(
        "UPDATE organization.memberships SET status = 'suspended' \
         WHERE organization_id = $1 AND user_id = $2",
    )
    .bind(depot.org.as_uuid())
    .bind(depot.owner.user_id())
    .execute(&mut no_triggers().await)
    .await
    .unwrap();
    succeeded(reject(&depot.manager, sale.sale_id, "never sold").await);
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM shared.audit_records \
         WHERE action = 'reject_held_ticket_sale' AND target_id = $1 \
         ORDER BY occurred_at DESC LIMIT 1",
    )
    .bind(sale.sale_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        reason.as_deref(),
        Some("the reviewer may have made this sale; nobody else here could review it")
    );
}

/// Puts a till session's start and end at these many minutes ago.
async fn set_times(session: Uuid, opened: i32, closed: Option<i32>) {
    sqlx::query(
        "UPDATE retail.till_sessions SET \
           opened_at = clock_timestamp() - make_interval(mins => $2), \
           closed_at = clock_timestamp() - make_interval(mins => $3) WHERE id = $1",
    )
    .bind(session)
    .bind(opened)
    .bind(closed)
    .execute(&mut no_triggers().await)
    .await
    .unwrap();
}

const MINUTE_MS: i64 = 60_000;

/// The same for ticket sales as for Retail's (slice 2f): the session a sale
/// names says who made it, whatever the clock says, and one that doesn't
/// check out is never anyone's until a reviewer names them.
#[tokio::test]
async fn accountability_a_ticket_sale_goes_by_the_session_it_was_made_in() {
    let depot = depot(950).await;
    let pool = pool().await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let one = || vec![ticket(15_000, false, None)];
    let till = depot.conductor.till_id();
    let session = db::current_till_session(&pool, &depot.conductor).await;
    let hers = session.unwrap().unwrap().till_session_id;

    // On her own open session it is paid, and a retry replays.
    let mut own = made(&depot, trip, HOUR_MS, 1, one()).await;
    own.till_session_id = Some(hers);
    let paid = succeeded(sync(&depot, &own).await);
    assert_eq!(paid["status"], "paid", "{paid}");
    assert_eq!(succeeded(sync(&depot, &own).await), paid);
    let mut other = own.clone();
    other.till_session_id = None;
    assert!(matches!(
        sync(&depot, &other).await,
        Err(CommandError::IdempotencyConflict)
    ));

    let closed =
        db::close_till_session(&pool, &depot.conductor, key(), "req", hers, k(25_000)).await;
    assert_eq!(succeeded(closed)["state"], "closed");
    set_times(hers, 200, Some(25)).await;
    let next = member(depot.org, 959, "cashier").await;
    let next = at_till(&pool, &next, depot.org, till).await;
    let opened = db::open_till_session(&pool, &next, key(), "req", till, k(1_000)).await;
    let his = uuid(&succeeded(opened), "till_session_id");
    set_times(his, 20, None).await;

    // Made on hers 40 minutes ago; a clock 30 minutes fast says 10.
    let mut fast = made(&depot, trip, 10 * MINUTE_MS, 2, one()).await;
    fast.till_session_id = Some(hers);
    let held = succeeded(db::sync_ticket_sale(&pool, &next, "req", &fast).await);
    assert_eq!(held["reasons"], json!(["made_by_unverified"]), "{held}");
    assert_eq!(
        refused(accept(&depot.manager, fast.sale_id).await),
        "maker_unclear"
    );
    // One whose time fits is hers without anyone saying so.
    let mut fits = made(&depot, trip, HOUR_MS, 3, one()).await;
    fits.till_session_id = Some(hers);
    let held = succeeded(db::sync_ticket_sale(&pool, &next, "req", &fits).await);
    assert_eq!(held["reasons"], json!(["session_closed"]), "{held}");
    assert_eq!(
        refused(accept(&depot.manager, fits.sale_id).await),
        "session_not_makers"
    );
    let page = db::list_held_ticket_sales(
        &pool,
        db::SaleReader::Member(&depot.manager),
        None,
        None,
        50,
    )
    .await;
    let rows = page.unwrap().held;
    let row = |sale: Uuid| {
        let row = rows.iter().find(|h| h["sale_id"] == sale.to_string());
        let row = row.unwrap();
        (row["till_session_id"].clone(), row["maker_user_id"].clone())
    };
    let ann = depot.conductor.user_id();
    assert_eq!(row(fits.sale_id), (json!(hers), json!(ann)));
    assert_eq!(row(fast.sale_id), (Value::Null, Value::Null));

    // Neither keeps the next conductor from closing; each keeps her.
    let count = async |who: &Cashier, session, counted| {
        db::close_till_session(&pool, who, key(), "req", session, k(counted)).await
    };
    assert_eq!(succeeded(count(&next, his, 1_000).await)["state"], "closed");
    let opened = db::open_till_session(&pool, &depot.conductor, key(), "req", till, k(0)).await;
    let again = uuid(&succeeded(opened), "till_session_id");
    assert_eq!(
        refused(count(&depot.conductor, again, 0).await),
        "held_sales_remain"
    );
    let done = succeeded(accept(&depot.manager, fits.sale_id).await);
    assert_eq!(done["status"], "paid", "{done}");
    assert_eq!(
        offline_flags(depot.org, fits.sale_id).await,
        ["session_closed"]
    );
    let named = db::accept_held_ticket_sale(
        &pool,
        &depot.manager,
        confirmed(&depot.manager, "accept_held_ticket_sale").await,
        "req",
        fast.sale_id,
        Some(ann),
    );
    succeeded(named.await);
    assert_eq!(
        offline_flags(depot.org, fast.sale_id).await,
        ["made_by_unverified"]
    );
    assert_eq!(
        succeeded(count(&depot.conductor, again, 30_000).await)["state"],
        "closed"
    );
}

/// As for a Retail sale (review of PR 35): a second Manager doesn't take a
/// Manager's ticket sale past the Owner by naming the conductor.
#[tokio::test]
async fn slice_2f_naming_a_conductor_does_not_get_around_the_owner() {
    let depot = depot(960).await;
    let pool = pool().await;
    let trip = trip(&depot, "2099-01-01T08:00:00Z", 10, false).await;
    let till = depot.conductor.till_id();
    let session = db::current_till_session(&pool, &depot.conductor).await;
    let session = session.unwrap().unwrap().till_session_id;
    let close = async |who: &Cashier, session, counted| {
        succeeded(db::close_till_session(&pool, who, key(), "req", session, k(counted)).await);
    };
    let open = async |who: &Cashier| {
        let opened = db::open_till_session(&pool, who, key(), "req", till, k(0)).await;
        uuid(&succeeded(opened), "till_session_id")
    };
    close(&depot.conductor, session, 10_000).await;
    let manager = at_till(&pool, &depot.manager_user, depot.org, till).await;
    let theirs = open(&manager).await;
    let one = || vec![ticket(15_000, false, None)];
    let mut sale = made(&depot, trip, 0, 1, one()).await;
    sale.till_session_id = Some(theirs);
    close(&manager, theirs, 0).await;
    open(&depot.conductor).await;
    hold(&depot, &sale).await;

    let second = signed_in(&pool, &member(depot.org, 969, "manager").await, depot.org).await;
    let named = async |who: &SignedIn| {
        let key = confirmed(who, "accept_held_ticket_sale").await;
        let conductor = Some(depot.conductor.user_id());
        db::accept_held_ticket_sale(&pool, who, key, "req", sale.sale_id, conductor).await
    };
    assert_eq!(refused(named(&second).await), "owner_required");
    assert_eq!(succeeded(named(&depot.owner).await)["status"], "paid");
}
