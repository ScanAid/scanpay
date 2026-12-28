//! V2 (decided by Mwapsam 27 Dec 2026): Transit trips. A trip is a route's
//! scheduled departure with its seats; Owner and Manager schedule and cancel
//! trips (`transit.manage`); anyone holding `till.manage`, at a till or not,
//! marks one departed; departing and cancelling are final; every member and
//! any till reads trips; a route with a scheduled trip can't be retired;
//! everything is refused `product_not_enabled` outside Transit. Against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_trips_test`.

use scanpay_retail::{
    db::{self, SaleReader, TripActor},
    domain::transit::{RouteName, RouteStops, Seats},
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{at_till, key, member, options, pool, refused, signed_in, succeeded, user, uuid};

struct Line {
    org: OrganizationId,
    owner: SignedIn,
    cashier: SignedIn,
    route: Uuid,
    /// A till where the Manager works, and one where the Cashier works.
    manager_at_till: Cashier,
    cashier_at_till: Cashier,
}

async fn line_running(n: u32, product: Product) -> Line {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, product).await;
    let manager = member(org, n + 1, "manager").await;
    let cashier = member(org, n + 2, "cashier").await;
    let owner = signed_in(&pool, &owner_user, org).await;
    let route = if product == Product::Transit {
        uuid(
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
        )
    } else {
        Uuid::now_v7()
    };
    let till = testing::seed_till(&options, org).await;
    Line {
        org,
        owner,
        cashier: signed_in(&pool, &cashier, org).await,
        route,
        manager_at_till: at_till(&pool, &manager, org, till).await,
        cashier_at_till: at_till(&pool, &cashier, org, till).await,
    }
}

async fn line(n: u32) -> Line {
    line_running(n, Product::Transit).await
}

async fn schedule(
    who: &SignedIn,
    route: Uuid,
    at: &str,
    seats: i64,
) -> Result<Completed, CommandError> {
    db::schedule_transit_trip(
        &pool().await,
        who,
        key(),
        "req",
        route,
        at,
        Seats::parse(seats).unwrap(),
        false,
    )
    .await
}

async fn depart(who: TripActor<'_>, trip: Uuid, version: i32) -> Result<Completed, CommandError> {
    db::depart_transit_trip(&pool().await, who, key(), "req", trip, version).await
}

async fn cancel(who: &SignedIn, trip: Uuid, version: i32) -> Result<Completed, CommandError> {
    db::cancel_transit_trip(
        &pool().await,
        who,
        key(),
        "req",
        trip,
        version,
        "bus broke down",
    )
    .await
}

const AT: &str = "2099-01-01T08:00:00Z";

#[tokio::test]
async fn v2_the_owner_schedules_a_trip_and_a_till_reads_it() {
    let line = line(100).await;
    let trip = succeeded(schedule(&line.owner, line.route, AT, 65).await);
    assert_eq!(trip["status"], "scheduled");
    assert_eq!(trip["departs_at"], AT);
    assert_eq!(trip["seats"], 65);
    assert_eq!(trip["route_name"], "Lusaka - Kitwe");
    assert_eq!(trip["version"], 1);
    for empty in ["departed_at", "cancelled_at", "cancel_reason"] {
        assert_eq!(trip[empty], Value::Null, "{empty}");
    }
    let id = uuid(&trip, "trip_id");
    let pool = pool().await;
    let seen = db::read_transit_trip(&pool, SaleReader::Terminal(&line.cashier_at_till), id)
        .await
        .unwrap();
    assert_eq!(seen, trip);
    let page = db::list_transit_trips(
        &pool,
        SaleReader::Member(&line.cashier),
        "scheduled",
        None,
        None,
        50,
    )
    .await
    .unwrap();
    assert_eq!(page.trips, vec![trip]);
    assert_eq!(page.next_cursor, None);
}

#[tokio::test]
async fn v2_a_trip_needs_a_known_active_route_a_future_time_and_a_free_slot() {
    let line = line(110).await;
    assert_eq!(
        refused(schedule(&line.cashier, line.route, AT, 65).await),
        "not_permitted"
    );
    assert_eq!(
        refused(schedule(&line.owner, Uuid::now_v7(), AT, 65).await),
        "route_not_found"
    );
    assert_eq!(
        refused(schedule(&line.owner, line.route, "2001-01-01T08:00:00Z", 65).await),
        "departs_at_in_past"
    );
    succeeded(schedule(&line.owner, line.route, AT, 65).await);
    assert_eq!(
        refused(schedule(&line.owner, line.route, AT, 30).await),
        "trip_exists"
    );
}

#[tokio::test]
async fn v2_a_manager_at_a_till_or_the_owner_marks_a_trip_departed_once() {
    let line = line(120).await;
    let first = uuid(
        &succeeded(schedule(&line.owner, line.route, AT, 65).await),
        "trip_id",
    );
    assert_eq!(
        refused(depart(TripActor::Terminal(&line.cashier_at_till), first, 1).await),
        "not_permitted"
    );
    assert_eq!(
        refused(depart(TripActor::Terminal(&line.manager_at_till), first, 2).await),
        "version_conflict"
    );
    let departed = succeeded(depart(TripActor::Terminal(&line.manager_at_till), first, 1).await);
    assert_eq!(departed["status"], "departed");
    assert_eq!(departed["version"], 2);
    assert!(departed["departed_at"].is_string());
    assert_eq!(
        refused(depart(TripActor::Member(&line.owner), first, 2).await),
        "trip_departed"
    );
    assert_eq!(
        refused(cancel(&line.owner, first, 2).await),
        "trip_departed"
    );
    let second = uuid(
        &succeeded(schedule(&line.owner, line.route, "2099-01-01T09:00:00Z", 65).await),
        "trip_id",
    );
    assert_eq!(
        succeeded(depart(TripActor::Member(&line.owner), second, 1).await)["status"],
        "departed"
    );
    assert_eq!(
        refused(depart(TripActor::Member(&line.owner), Uuid::now_v7(), 1).await),
        "trip_not_found"
    );
}

#[tokio::test]
async fn v2_a_trip_is_cancelled_with_a_reason_once_and_frees_its_time() {
    let line = line(130).await;
    let trip = uuid(
        &succeeded(schedule(&line.owner, line.route, AT, 65).await),
        "trip_id",
    );
    assert_eq!(
        refused(cancel(&line.cashier, trip, 1).await),
        "not_permitted"
    );
    let cancelled = succeeded(cancel(&line.owner, trip, 1).await);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancel_reason"], "bus broke down");
    assert_eq!(
        refused(cancel(&line.owner, trip, 2).await),
        "trip_cancelled"
    );
    assert_eq!(
        refused(depart(TripActor::Member(&line.owner), trip, 2).await),
        "trip_cancelled"
    );
    succeeded(schedule(&line.owner, line.route, AT, 65).await);
}

#[tokio::test]
async fn v2_trips_are_listed_by_departure_a_page_at_a_time() {
    let line = line(140).await;
    let pool = pool().await;
    let other_route = uuid(
        &succeeded(
            db::create_transit_route(
                &pool,
                &line.owner,
                key(),
                "req",
                &RouteName::parse("Kitwe - Lusaka").unwrap(),
                &RouteStops::parse(&["Kitwe", "Lusaka"]).unwrap(),
            )
            .await,
        ),
        "route_id",
    );
    let late = succeeded(schedule(&line.owner, line.route, "2099-01-03T08:00:00Z", 65).await);
    let early = succeeded(schedule(&line.owner, line.route, "2099-01-01T08:00:00Z", 65).await);
    let middle = succeeded(schedule(&line.owner, other_route, "2099-01-02T08:00:00Z", 65).await);
    let reader = SaleReader::Member(&line.owner);
    let first = db::list_transit_trips(&pool, reader, "scheduled", None, None, 2)
        .await
        .unwrap();
    assert_eq!(first.trips, vec![early.clone(), middle.clone()]);
    assert_eq!(first.next_cursor, Some(uuid(&middle, "trip_id")));
    let rest = db::list_transit_trips(
        &pool,
        SaleReader::Member(&line.owner),
        "scheduled",
        None,
        first.next_cursor,
        2,
    )
    .await
    .unwrap();
    assert_eq!(rest.trips, vec![late.clone()]);
    assert_eq!(rest.next_cursor, None);
    let one_route = db::list_transit_trips(
        &pool,
        SaleReader::Member(&line.owner),
        "scheduled",
        Some(line.route),
        None,
        50,
    )
    .await
    .unwrap();
    assert_eq!(one_route.trips, vec![early.clone(), late]);
    succeeded(depart(TripActor::Member(&line.owner), uuid(&early, "trip_id"), 1).await);
    let departed = db::list_transit_trips(
        &pool,
        SaleReader::Member(&line.owner),
        "departed",
        None,
        None,
        50,
    )
    .await
    .unwrap();
    assert_eq!(departed.trips.len(), 1);
    assert_eq!(departed.trips[0]["trip_id"], early["trip_id"]);
}

#[tokio::test]
async fn v2_a_route_with_a_scheduled_trip_is_not_retired() {
    let line = line(150).await;
    let trip = uuid(
        &succeeded(schedule(&line.owner, line.route, AT, 65).await),
        "trip_id",
    );
    let pool = pool().await;
    assert_eq!(
        refused(db::retire_transit_route(&pool, &line.owner, key(), "req", line.route, 1).await),
        "route_has_scheduled_trips"
    );
    succeeded(depart(TripActor::Member(&line.owner), trip, 1).await);
    let retired =
        succeeded(db::retire_transit_route(&pool, &line.owner, key(), "req", line.route, 1).await);
    assert_eq!(retired["status"], "retired");
    assert_eq!(
        refused(schedule(&line.owner, line.route, "2099-02-01T08:00:00Z", 65).await),
        "route_retired"
    );
}

#[tokio::test]
async fn v2_a_retry_returns_the_same_trip_and_a_different_body_conflicts() {
    let line = line(160).await;
    let pool = pool().await;
    let retry = key();
    let seats = Seats::parse(65).unwrap();
    let first = succeeded(
        db::schedule_transit_trip(
            &pool,
            &line.owner,
            retry,
            "req",
            line.route,
            AT,
            seats,
            false,
        )
        .await,
    );
    let again = db::schedule_transit_trip(
        &pool,
        &line.owner,
        retry,
        "req",
        line.route,
        AT,
        seats,
        false,
    )
    .await
    .unwrap();
    assert!(again.replayed);
    assert_eq!(succeeded(Ok(again)), first);
    let other = db::schedule_transit_trip(
        &pool,
        &line.owner,
        retry,
        "req",
        line.route,
        AT,
        Seats::parse(66).unwrap(),
        false,
    )
    .await;
    assert!(
        matches!(other, Err(CommandError::IdempotencyConflict)),
        "{other:?}"
    );
}

#[tokio::test]
async fn r08_another_organization_reaches_no_trip() {
    let line = line(170).await;
    let trip = uuid(
        &succeeded(schedule(&line.owner, line.route, AT, 65).await),
        "trip_id",
    );
    let other = line_running(180, Product::Transit).await;
    let pool = pool().await;
    assert!(matches!(
        db::read_transit_trip(&pool, SaleReader::Member(&other.owner), trip).await,
        Err(CommandError::Refused("trip_not_found"))
    ));
    let theirs = db::list_transit_trips(
        &pool,
        SaleReader::Member(&other.owner),
        "scheduled",
        None,
        None,
        50,
    )
    .await
    .unwrap();
    assert!(theirs.trips.is_empty());
    assert_eq!(
        refused(depart(TripActor::Terminal(&other.manager_at_till), trip, 1).await),
        "trip_not_found"
    );
    assert_eq!(
        refused(cancel(&other.owner, trip, 1).await),
        "trip_not_found"
    );
    assert_eq!(
        refused(schedule(&other.owner, line.route, AT, 65).await),
        "route_not_found"
    );
    let _ = line.org;
}

#[tokio::test]
async fn pos_26_trips_are_refused_outside_transit() {
    let cafe = line_running(190, Product::Restaurant).await;
    let nobody = Uuid::now_v7();
    assert_eq!(
        refused(schedule(&cafe.owner, nobody, AT, 65).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(depart(TripActor::Member(&cafe.owner), nobody, 1).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(cancel(&cafe.owner, nobody, 1).await),
        "product_not_enabled"
    );
    assert!(matches!(
        db::read_transit_trip(&pool().await, SaleReader::Member(&cafe.owner), nobody).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
}
