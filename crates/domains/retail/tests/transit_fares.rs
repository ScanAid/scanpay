//! V2 (decided by Mwapsam 27 Dec 2026): Transit fares. A fare prices a
//! journey forward along one route between two of its stops; each change is
//! a new start-dated row, now or later; the fare in force is the latest that
//! has started and isn't cancelled; a fare that hasn't started may be
//! cancelled, once. Owner and Manager set and cancel (`transit.manage`);
//! every member and any till reads; everything is refused
//! `product_not_enabled` outside Transit. Against real PostgreSQL with the
//! real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_fares_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::transit::{FareAmount, Leg, RouteName, RouteStops},
};
use scanpay_tx::{CommandError, Completed, SignedIn, testing};
use scanpay_types::{Currency, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{at_till, key, member, options, pool, refused, signed_in, succeeded, user, uuid};

struct Line {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    cashier: SignedIn,
    route: Uuid,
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
        let made = succeeded(
            db::create_transit_route(
                &pool,
                &owner,
                key(),
                "req",
                &RouteName::parse("Lusaka - Kitwe").unwrap(),
                &RouteStops::parse(&["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"]).unwrap(),
            )
            .await,
        );
        uuid(&made, "route_id")
    } else {
        Uuid::now_v7()
    };
    Line {
        org,
        owner,
        manager: signed_in(&pool, &manager, org).await,
        cashier: signed_in(&pool, &cashier, org).await,
        route,
    }
}

async fn line(n: u32) -> Line {
    line_running(n, Product::Transit).await
}

async fn set(
    who: &SignedIn,
    route: Uuid,
    (origin, destination): (i64, i64),
    amount: i64,
    from: Option<&str>,
) -> Result<Completed, CommandError> {
    db::set_transit_fare(
        &pool().await,
        who,
        key(),
        "req",
        route,
        Leg::parse(origin, destination).unwrap(),
        FareAmount::parse(amount).unwrap(),
        Currency::Zmw,
        from,
    )
    .await
}

async fn cancel(who: &SignedIn, fare: Uuid) -> Result<Completed, CommandError> {
    db::cancel_transit_fare(&pool().await, who, key(), "req", fare).await
}

async fn list(who: &SignedIn, route: Uuid) -> Vec<Value> {
    db::list_transit_fares(&pool().await, SaleReader::Member(who), route)
        .await
        .unwrap()
}

const LATER: &str = "2099-01-01T00:00:00Z";

#[tokio::test]
async fn v2_the_owner_sets_a_fare_in_force_now_and_a_manager_schedules_one() {
    let line = line(100).await;
    let now = succeeded(set(&line.owner, line.route, (1, 4), 15_000, None).await);
    assert_eq!(now["status"], "in_force");
    assert_eq!(
        (
            &now["origin"],
            &now["destination"],
            &now["amount_minor"],
            &now["currency"]
        ),
        (
            &Value::from(1),
            &Value::from(4),
            &Value::from(15_000),
            &Value::from("ZMW")
        )
    );
    assert_eq!(now["effective_from"], now["created_at"]);
    assert_eq!(now["cancelled_at"], Value::Null);
    let later = succeeded(set(&line.manager, line.route, (1, 4), 17_500, Some(LATER)).await);
    assert_eq!(later["status"], "scheduled");
    assert_eq!(later["effective_from"], LATER);
    let listed = list(&line.cashier, line.route).await;
    assert_eq!(listed, vec![now, later]);
}

#[tokio::test]
async fn v2_a_new_fare_in_force_supersedes_the_old_one_which_leaves_the_list() {
    let line = line(110).await;
    let first = succeeded(set(&line.owner, line.route, (1, 2), 5_000, None).await);
    let second = succeeded(set(&line.owner, line.route, (1, 2), 6_000, None).await);
    let other = succeeded(set(&line.owner, line.route, (2, 4), 9_000, None).await);
    let listed = list(&line.owner, line.route).await;
    assert_eq!(listed, vec![second, other]);
    assert!(!listed.contains(&first));
}

#[tokio::test]
async fn v2_only_the_owner_and_a_manager_set_and_cancel_fares() {
    let line = line(120).await;
    assert_eq!(
        refused(set(&line.cashier, line.route, (1, 2), 5_000, None).await),
        "not_permitted"
    );
    let later = succeeded(set(&line.owner, line.route, (1, 2), 5_000, Some(LATER)).await);
    assert_eq!(
        refused(cancel(&line.cashier, uuid(&later, "fare_id")).await),
        "not_permitted"
    );
}

#[tokio::test]
async fn v2_a_fare_needs_a_known_active_route_with_those_stops_and_no_past_start() {
    let line = line(130).await;
    assert_eq!(
        refused(set(&line.owner, Uuid::now_v7(), (1, 2), 5_000, None).await),
        "route_not_found"
    );
    assert_eq!(
        refused(set(&line.owner, line.route, (1, 5), 5_000, None).await),
        "stop_not_on_route"
    );
    assert_eq!(
        refused(
            set(
                &line.owner,
                line.route,
                (1, 2),
                5_000,
                Some("2001-01-01T00:00:00Z")
            )
            .await
        ),
        "effective_from_in_past"
    );
    succeeded(
        db::retire_transit_route(&pool().await, &line.owner, key(), "req", line.route, 1).await,
    );
    assert_eq!(
        refused(set(&line.owner, line.route, (1, 2), 5_000, None).await),
        "route_retired"
    );
}

#[tokio::test]
async fn v2_a_scheduled_fare_is_cancelled_once_and_a_started_one_never() {
    let line = line(140).await;
    let later = succeeded(set(&line.owner, line.route, (1, 3), 8_000, Some(LATER)).await);
    let later_id = uuid(&later, "fare_id");
    let cancelled = succeeded(cancel(&line.manager, later_id).await);
    assert_eq!(cancelled["status"], "cancelled");
    assert!(cancelled["cancelled_at"].is_string());
    assert_eq!(
        refused(cancel(&line.owner, later_id).await),
        "fare_cancelled"
    );
    assert!(list(&line.owner, line.route).await.is_empty());
    let now = succeeded(set(&line.owner, line.route, (1, 3), 8_000, None).await);
    assert_eq!(
        refused(cancel(&line.owner, uuid(&now, "fare_id")).await),
        "fare_already_started"
    );
    assert_eq!(
        refused(cancel(&line.owner, Uuid::now_v7()).await),
        "fare_not_found"
    );
}

#[tokio::test]
async fn v2_a_retry_returns_the_same_fare_and_a_different_body_conflicts() {
    let line = line(150).await;
    let pool = pool().await;
    let retry = key();
    let leg = Leg::parse(1, 2).unwrap();
    let first = succeeded(
        db::set_transit_fare(
            &pool,
            &line.owner,
            retry,
            "req",
            line.route,
            leg,
            FareAmount::parse(5_000).unwrap(),
            Currency::Zmw,
            None,
        )
        .await,
    );
    let again = db::set_transit_fare(
        &pool,
        &line.owner,
        retry,
        "req",
        line.route,
        leg,
        FareAmount::parse(5_000).unwrap(),
        Currency::Zmw,
        None,
    )
    .await
    .unwrap();
    assert!(again.replayed);
    assert_eq!(succeeded(Ok(again)), first);
    let other = db::set_transit_fare(
        &pool,
        &line.owner,
        retry,
        "req",
        line.route,
        leg,
        FareAmount::parse(5_001).unwrap(),
        Currency::Zmw,
        None,
    )
    .await;
    assert!(
        matches!(other, Err(CommandError::IdempotencyConflict)),
        "{other:?}"
    );
}

#[tokio::test]
async fn v2_a_till_reads_fares_and_another_organization_sees_none() {
    let line = line(160).await;
    let fare = succeeded(set(&line.owner, line.route, (1, 2), 5_000, None).await);
    let pool = pool().await;
    let options = options().await;
    let till = testing::seed_till(&options, line.org).await;
    let cashier_user = user(163).await;
    testing::seed_member(
        &options,
        line.org,
        cashier_user.user_id,
        "cashier",
        "active",
    )
    .await;
    let terminal = at_till(&pool, &cashier_user, line.org, till).await;
    let seen = db::list_transit_fares(&pool, SaleReader::Terminal(&terminal), line.route)
        .await
        .unwrap();
    assert_eq!(seen, vec![fare.clone()]);
    let other = line_running(170, Product::Transit).await;
    assert!(matches!(
        db::list_transit_fares(&pool, SaleReader::Member(&other.owner), line.route).await,
        Err(CommandError::Refused("route_not_found"))
    ));
    assert_eq!(
        refused(cancel(&other.owner, uuid(&fare, "fare_id")).await),
        "fare_not_found"
    );
    assert_eq!(
        refused(set(&other.owner, line.route, (1, 2), 5_000, None).await),
        "route_not_found"
    );
}

#[tokio::test]
async fn pos_26_fares_are_refused_outside_transit() {
    let cafe = line_running(180, Product::Restaurant).await;
    assert_eq!(
        refused(set(&cafe.owner, cafe.route, (1, 2), 5_000, None).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(cancel(&cafe.owner, Uuid::now_v7()).await),
        "product_not_enabled"
    );
    assert!(matches!(
        db::list_transit_fares(&pool().await, SaleReader::Member(&cafe.owner), cafe.route).await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
}
