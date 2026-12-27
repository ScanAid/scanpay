//! Transit routes (04 §8.4; V2, decided by Mwapsam 27 Dec 2026), against real
//! PostgreSQL with the real roles: `transit_routes`, the organization's, with
//! a name unique among its active routes ignoring case, retired once and for
//! good; and `transit_route_stops`, 2 to 50 ordered stops written with the
//! route and never changed. The commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_routes_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_routes_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a5-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const ROUTE: u32 = 1;
const OTHER: u32 = 2;

async fn producer(org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql("SET ROLE retail_producer"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(org)
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// Runs `statements` in one transaction as the producer, so the checks made
/// at commit run too. Binds: $1 organization, $2 route, $3 other route.
async fn run(o: u32, statements: &[&'static str]) -> Result<(), sqlx::Error> {
    let mut conn = producer(&org(o)).await;
    let mut tx = conn.begin().await?;
    for &statement in statements {
        sqlx::query(statement)
            .bind(org(o))
            .bind(id(o, ROUTE))
            .bind(id(o, OTHER))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// A route (`$2` or `$3`) named `$name` with `$count` stops.
macro_rules! route {
    ($id:literal, $name:literal, $count:literal) => {
        concat!(
            "INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, status, \
               version, created_by_user_id, created_at) \
             VALUES (",
            $id,
            "::uuid, $1::uuid, '",
            $name,
            "', ",
            $count,
            ", 'active', 1, $1::uuid, clock_timestamp())"
        )
    };
}

/// Stop `$position` of route `$id`, named `$name`.
macro_rules! stop {
    ($id:literal, $position:literal, $name:literal) => {
        concat!(
            "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
             VALUES ($1::uuid, ",
            $id,
            "::uuid, ",
            $position,
            ", '",
            $name,
            "')"
        )
    };
}

const ROUTE_2: &str = route!("$2", "Lusaka - Kitwe", "2");
const LUSAKA: &str = stop!("$2", "1", "Lusaka");
const KITWE: &str = stop!("$2", "2", "Kitwe");

fn refused(result: Result<(), sqlx::Error>, why: &str) {
    assert!(result.is_err(), "{why}");
}

#[tokio::test]
async fn v2_a_route_is_written_with_its_stops_in_order() {
    run(1, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
    let stops: Vec<(i16, String)> = sqlx::query_as(
        "SELECT position, name FROM retail.transit_route_stops \
         WHERE route_id = $1::uuid ORDER BY position",
    )
    .bind(id(1, ROUTE))
    .fetch_all(&mut producer(&org(1)).await)
    .await
    .unwrap();
    assert_eq!(stops, vec![(1, "Lusaka".into()), (2, "Kitwe".into())]);
}

#[tokio::test]
async fn v2_a_route_has_exactly_its_stops_numbered_from_1() {
    refused(run(2, &[ROUTE_2, LUSAKA]).await, "too few stops");
    refused(
        run(2, &[ROUTE_2, LUSAKA, stop!("$2", "3", "Kitwe")]).await,
        "stops are numbered 1 to n",
    );
    refused(
        run(2, &[ROUTE_2, LUSAKA, KITWE, stop!("$2", "3", "Ndola")]).await,
        "more stops than the route has",
    );
    refused(
        run(2, &[route!("$2", "Short", "1"), LUSAKA]).await,
        "a route has at least 2 stops",
    );
    refused(
        run(2, &[ROUTE_2, LUSAKA, stop!("$2", "2", "LUSAKA")]).await,
        "a stop is named once on its route, ignoring case",
    );
    refused(
        run(2, &[ROUTE_2, LUSAKA, stop!("$2", "2", " Kitwe")]).await,
        "a stop name is trimmed",
    );
    run(2, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
}

#[tokio::test]
async fn v2_a_stop_is_never_added_changed_or_removed_later() {
    run(3, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
    refused(
        run(3, &[stop!("$2", "3", "Ndola")]).await,
        "a route's stops are fixed when it is created",
    );
    for statement in [
        "UPDATE retail.transit_route_stops SET name = 'Ndola' WHERE route_id = $2::uuid",
        "DELETE FROM retail.transit_route_stops WHERE route_id = $2::uuid",
        "UPDATE retail.transit_routes SET stop_count = 3 WHERE id = $2::uuid",
        "DELETE FROM retail.transit_routes WHERE id = $2::uuid",
    ] {
        let err = run(3, &[statement]).await.expect_err(statement);
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn v2_an_active_route_name_is_unique_ignoring_case_and_a_retired_one_frees_it() {
    run(4, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
    let again = &[
        route!("$3", "LUSAKA - KITWE", "2"),
        stop!("$3", "1", "Lusaka"),
        stop!("$3", "2", "Kitwe"),
    ];
    refused(run(4, again).await, "an active route's name is taken");
    run(
        4,
        &[
            "UPDATE retail.transit_routes SET status = 'retired', retired_at = clock_timestamp(), \
           version = 2 WHERE id = $2::uuid",
        ],
    )
    .await
    .unwrap();
    run(4, again).await.unwrap();
}

#[tokio::test]
async fn v2_retiring_a_route_is_final() {
    run(5, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
    run(
        5,
        &[
            "UPDATE retail.transit_routes SET name = 'Lusaka to Kitwe', version = 2 \
           WHERE id = $2::uuid",
        ],
    )
    .await
    .expect("an active route is renamed");
    refused(
        run(
            5,
            &[
                "UPDATE retail.transit_routes SET status = 'retired', version = 3 \
               WHERE id = $2::uuid",
            ],
        )
        .await,
        "a retired route says when",
    );
    run(
        5,
        &[
            "UPDATE retail.transit_routes SET status = 'retired', retired_at = clock_timestamp(), \
           version = 3 WHERE id = $2::uuid",
        ],
    )
    .await
    .unwrap();
    for statement in [
        "UPDATE retail.transit_routes SET name = 'Again', version = 4 WHERE id = $2::uuid",
        "UPDATE retail.transit_routes SET status = 'active', retired_at = NULL, version = 4 \
         WHERE id = $2::uuid",
    ] {
        refused(run(5, &[statement]).await, statement);
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_route_and_cannot_add_a_stop_to_one() {
    run(6, &[ROUTE_2, LUSAKA, KITWE]).await.unwrap();
    let mut other = producer(&org(7)).await;
    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.transit_routes) \
              + (SELECT count(*) FROM retail.transit_route_stops)",
    )
    .fetch_one(&mut other)
    .await
    .unwrap();
    assert_eq!(seen, 0);
    let foreign = sqlx::query(
        "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
         VALUES ($1::uuid, $2::uuid, 3, 'Ndola')",
    )
    .bind(org(6))
    .bind(id(6, ROUTE))
    .execute(&mut other)
    .await;
    assert!(foreign.is_err(), "another organization's row is refused");
}
