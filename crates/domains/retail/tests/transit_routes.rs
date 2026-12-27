//! V2 (decided by Mwapsam 27 Dec 2026): Transit routes. A route is the
//! organization's, with 2 to 50 ordered stops fixed when it is created;
//! Owner and Manager create, rename and retire routes (`transit.manage`);
//! every active member reads them, and so does a till's cashier token (to
//! sell tickets, a later slice); everything is refused `product_not_enabled`
//! outside Transit. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_transit_routes_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::transit::{RouteName, RouteStops},
};
use scanpay_tx::{CommandError, Completed, SignedIn, testing};
use scanpay_types::{OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{at_till, key, member, options, pool, refused, signed_in, succeeded, user, uuid};

struct Line {
    org: OrganizationId,
    owner: SignedIn,
    manager: SignedIn,
    cashier: SignedIn,
}

async fn line_running(n: u32, product: Option<Product>) -> Line {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    if let Some(product) = product {
        testing::seed_product(&options, org, product).await;
    }
    let manager = member(org, n + 1, "manager").await;
    let cashier = member(org, n + 2, "cashier").await;
    Line {
        org,
        owner: signed_in(&pool, &owner_user, org).await,
        manager: signed_in(&pool, &manager, org).await,
        cashier: signed_in(&pool, &cashier, org).await,
    }
}

async fn line(n: u32) -> Line {
    line_running(n, Some(Product::Transit)).await
}

const STOPS: [&str; 4] = ["Lusaka", "Kabwe", "Kapiri Mposhi", "Kitwe"];

async fn create(who: &SignedIn, name: &str, stops: &[&str]) -> Result<Completed, CommandError> {
    db::create_transit_route(
        &pool().await,
        who,
        key(),
        "req",
        &RouteName::parse(name).unwrap(),
        &RouteStops::parse(stops).unwrap(),
    )
    .await
}

async fn rename(
    who: &SignedIn,
    route: Uuid,
    version: i32,
    name: &str,
) -> Result<Completed, CommandError> {
    db::rename_transit_route(
        &pool().await,
        who,
        key(),
        "req",
        route,
        version,
        &RouteName::parse(name).unwrap(),
    )
    .await
}

async fn retire(who: &SignedIn, route: Uuid, version: i32) -> Result<Completed, CommandError> {
    db::retire_transit_route(&pool().await, who, key(), "req", route, version).await
}

async fn list(who: &SignedIn, retired: bool) -> Vec<Value> {
    db::list_transit_routes(&pool().await, SaleReader::Member(who), retired)
        .await
        .unwrap()
}

fn stop_names(route: &Value) -> Vec<String> {
    route["stops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn v2_the_owner_creates_a_route_with_its_stops_in_order() {
    let line = line(100).await;
    let made = succeeded(create(&line.owner, " Lusaka - Kitwe ", &STOPS).await);
    assert_eq!(made["name"], "Lusaka - Kitwe");
    assert_eq!(made["status"], "active");
    assert_eq!(made["version"], 1);
    assert!(made["created_at"].is_string());
    assert_eq!(made["retired_at"], Value::Null);
    assert_eq!(stop_names(&made), STOPS.map(String::from));
    let positions: Vec<i64> = made["stops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["position"].as_i64().unwrap())
        .collect();
    assert_eq!(positions, vec![1, 2, 3, 4]);
    let _ = uuid(&made, "route_id");
}

#[tokio::test]
async fn v2_only_the_owner_and_a_manager_manage_routes() {
    let line = line(110).await;
    let made = succeeded(create(&line.manager, "Lusaka - Ndola", &STOPS).await);
    let route = uuid(&made, "route_id");
    assert_eq!(
        refused(create(&line.cashier, "Lusaka - Chipata", &STOPS).await),
        "not_permitted"
    );
    assert_eq!(
        refused(rename(&line.cashier, route, 1, "Other").await),
        "not_permitted"
    );
    assert_eq!(
        refused(retire(&line.cashier, route, 1).await),
        "not_permitted"
    );
    succeeded(rename(&line.manager, route, 1, "Lusaka to Ndola").await);
}

#[tokio::test]
async fn v2_an_active_route_name_is_taken_ignoring_case_and_a_retired_one_frees_it() {
    let line = line(120).await;
    let made = succeeded(create(&line.owner, "Lusaka - Kitwe", &STOPS).await);
    assert_eq!(
        refused(create(&line.owner, "LUSAKA - KITWE", &STOPS).await),
        "route_name_taken"
    );
    let greek = succeeded(create(&line.owner, "ΟΔΟΣ", &STOPS).await);
    assert_eq!(
        refused(create(&line.owner, "ΟΔΟΣ", &STOPS).await),
        "route_name_taken"
    );
    assert_eq!(
        refused(rename(&line.owner, uuid(&greek, "route_id"), 1, "lusaka - kitwe").await),
        "route_name_taken"
    );
    succeeded(retire(&line.owner, uuid(&made, "route_id"), 1).await);
    succeeded(create(&line.owner, "Lusaka - Kitwe", &STOPS).await);
}

#[tokio::test]
async fn v2_stops_repeated_in_postgresqls_lowering_are_refused_stops_duplicate() {
    // Rust lowers the final sigma differently from PostgreSQL; the command
    // checks again with PostgreSQL's lowering, which the unique index uses.
    let line = line(130).await;
    let stops = ["ΟΔΟΣ", "οδοσ"];
    match RouteStops::parse(&stops) {
        Ok(parsed) => {
            let refusal = db::create_transit_route(
                &pool().await,
                &line.owner,
                key(),
                "req",
                &RouteName::parse("Greek").unwrap(),
                &parsed,
            )
            .await;
            assert_eq!(refused(refusal), "stops_duplicate");
        }
        Err(err) => assert_eq!(err.code(), "stops_duplicate"),
    }
}

#[tokio::test]
async fn v2_a_retry_returns_the_same_route_and_a_different_body_conflicts() {
    let line = line(140).await;
    let pool = pool().await;
    let same = key();
    let name = RouteName::parse("Lusaka - Kitwe").unwrap();
    let stops = RouteStops::parse(&STOPS).unwrap();
    let first = db::create_transit_route(&pool, &line.owner, same, "req", &name, &stops)
        .await
        .unwrap();
    let again = db::create_transit_route(&pool, &line.owner, same, "req", &name, &stops)
        .await
        .unwrap();
    assert_eq!(first.outcome, again.outcome);
    assert!(again.replayed);
    let fewer = RouteStops::parse(&STOPS[..2]).unwrap();
    let other = db::create_transit_route(&pool, &line.owner, same, "req", &name, &fewer).await;
    assert!(
        matches!(other, Err(CommandError::IdempotencyConflict)),
        "{other:?}"
    );
    assert_eq!(list(&line.owner, true).await.len(), 1);
}

#[tokio::test]
async fn v2_renaming_needs_the_current_version_and_keeps_the_stops() {
    let line = line(150).await;
    let route = uuid(
        &succeeded(create(&line.owner, "Lusaka - Kitwe", &STOPS).await),
        "route_id",
    );
    assert_eq!(
        refused(rename(&line.owner, route, 2, "Lusaka to Kitwe").await),
        "version_conflict"
    );
    let renamed = succeeded(rename(&line.owner, route, 1, "Lusaka to Kitwe").await);
    assert_eq!(renamed["name"], "Lusaka to Kitwe");
    assert_eq!(renamed["version"], 2);
    assert_eq!(stop_names(&renamed), STOPS.map(String::from));
    assert_eq!(
        refused(rename(&line.owner, Uuid::now_v7(), 1, "Nowhere").await),
        "route_not_found"
    );
}

#[tokio::test]
async fn v2_retiring_is_final_and_a_retired_route_cannot_change() {
    let line = line(160).await;
    let route = uuid(
        &succeeded(create(&line.owner, "Lusaka - Kitwe", &STOPS).await),
        "route_id",
    );
    assert_eq!(
        refused(retire(&line.owner, route, 7).await),
        "version_conflict"
    );
    let retired = succeeded(retire(&line.owner, route, 1).await);
    assert_eq!(retired["status"], "retired");
    assert!(retired["retired_at"].is_string());
    assert_eq!(
        refused(retire(&line.owner, route, 2).await),
        "route_retired"
    );
    assert_eq!(
        refused(rename(&line.owner, route, 2, "Again").await),
        "route_retired"
    );
    assert_eq!(
        refused(retire(&line.owner, Uuid::now_v7(), 1).await),
        "route_not_found"
    );
}

#[tokio::test]
async fn v2_every_member_and_a_till_read_routes_by_name_and_retired_ones_are_hidden_by_default() {
    let line = line(170).await;
    let pool = pool().await;
    succeeded(create(&line.owner, "b route", &STOPS).await);
    let gone = uuid(
        &succeeded(create(&line.owner, "A route", &STOPS).await),
        "route_id",
    );
    succeeded(create(&line.owner, "C route", &STOPS[..2]).await);
    succeeded(retire(&line.owner, gone, 1).await);
    let names = |routes: &[Value]| -> Vec<String> {
        routes
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(&list(&line.cashier, false).await),
        ["b route", "C route"]
    );
    assert_eq!(
        names(&list(&line.manager, true).await),
        ["A route", "b route", "C route"]
    );
    let viewer = member(line.org, 179, "viewer").await;
    let viewer = signed_in(&pool, &viewer, line.org).await;
    assert_eq!(list(&viewer, false).await.len(), 2);

    let options = options().await;
    let till = testing::seed_till(&options, line.org).await;
    let seller = member(line.org, 178, "cashier").await;
    let terminal = at_till(&pool, &seller, line.org, till).await;
    let at_till_routes = db::list_transit_routes(&pool, SaleReader::Terminal(&terminal), false)
        .await
        .unwrap();
    assert_eq!(names(&at_till_routes), ["b route", "C route"]);
}

#[tokio::test]
async fn v2_routes_are_refused_outside_transit_and_another_organizations_are_not_seen() {
    let shop = line_running(180, None).await;
    assert_eq!(
        refused(create(&shop.owner, "Lusaka - Kitwe", &STOPS).await),
        "product_not_enabled"
    );
    let read = db::list_transit_routes(&pool().await, SaleReader::Member(&shop.owner), false).await;
    assert!(matches!(
        read,
        Err(CommandError::Refused("product_not_enabled"))
    ));

    let ours = line(190).await;
    let theirs = line(200).await;
    let their_route = uuid(
        &succeeded(create(&theirs.owner, "Lusaka - Kitwe", &STOPS).await),
        "route_id",
    );
    assert!(list(&ours.owner, true).await.is_empty());
    assert_eq!(
        refused(rename(&ours.owner, their_route, 1, "Mine").await),
        "route_not_found"
    );
    assert_eq!(
        refused(retire(&ours.owner, their_route, 1).await),
        "route_not_found"
    );
}
