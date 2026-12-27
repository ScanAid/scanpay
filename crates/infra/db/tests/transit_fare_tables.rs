//! Transit fares (04 §8.4; V2, decided by Mwapsam 27 Dec 2026), against real
//! PostgreSQL with the real roles: `transit_fares`, start-dated rows priced
//! forward between two stops of an active route, never backdated, repriced
//! or deleted; a fare that hasn't started may be cancelled, once. The
//! commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_fares_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_fares_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a6-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const ROUTE: u32 = 1;
const FARE: u32 = 2;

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

/// Runs `statements` in one transaction as the producer of organization
/// `o`. Binds: $1 organization, $2 route, $3 fare.
async fn run(o: u32, statements: &[&'static str]) -> Result<(), sqlx::Error> {
    let mut conn = producer(&org(o)).await;
    let mut tx = conn.begin().await?;
    for &statement in statements {
        sqlx::query(statement)
            .bind(org(o))
            .bind(id(o, ROUTE))
            .bind(id(o, FARE))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// A three-stop route, `$2`.
const ROUTE_3: &str = "INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, \
       status, version, created_by_user_id, created_at) \
     VALUES ($2::uuid, $1::uuid, 'Lusaka - Kitwe', 3, 'active', 1, $1::uuid, clock_timestamp())";
const STOPS_3: &str = "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
     SELECT $1::uuid, $2::uuid, p, 'Stop ' || p FROM generate_series(1, 3) AS p";

/// Fare `$3` on route `$2` from stop `$o` to stop `$d`, starting `$from`
/// (an SQL expression).
macro_rules! fare {
    ($o:literal, $d:literal, $from:literal) => {
        concat!(
            "INSERT INTO retail.transit_fares (id, organization_id, route_id, origin, \
               destination, amount_minor, currency, effective_from, created_by_user_id, \
               created_at) \
             VALUES ($3::uuid, $1::uuid, $2::uuid, ",
            $o,
            ", ",
            $d,
            ", 15000, 'ZMW', ",
            $from,
            ", $1::uuid, now())"
        )
    };
}

const FARE_NOW: &str = fare!("1", "3", "now()");
const FARE_LATER: &str = fare!("1", "3", "now() + interval '1 day'");
const CANCEL: &str = "UPDATE retail.transit_fares \
     SET cancelled_at = clock_timestamp(), cancelled_by_user_id = $1::uuid WHERE id = $3::uuid";

async fn route(o: u32) {
    run(o, &[ROUTE_3, STOPS_3]).await.unwrap();
}

fn refused(result: Result<(), sqlx::Error>, why: &str) {
    assert!(result.is_err(), "{why}");
}

#[tokio::test]
async fn v2_a_fare_is_set_forward_between_two_stops_of_an_active_route() {
    route(1).await;
    run(1, &[FARE_NOW]).await.unwrap();
    route(2).await;
    refused(
        run(2, &[fare!("2", "1", "now()")]).await,
        "a fare goes forward along its route",
    );
    refused(
        run(2, &[fare!("2", "2", "now()")]).await,
        "a fare joins two different stops",
    );
    refused(
        run(2, &[fare!("1", "4", "now()")]).await,
        "a fare's stops are the route's",
    );
    run(
        2,
        &[
            "UPDATE retail.transit_routes SET status = 'retired', retired_at = clock_timestamp(), \
           version = version + 1 WHERE id = $2::uuid",
        ],
    )
    .await
    .unwrap();
    refused(run(2, &[FARE_NOW]).await, "a retired route takes no fare");
}

#[tokio::test]
async fn v2_a_fare_is_never_backdated_repriced_moved_or_deleted() {
    route(3).await;
    refused(
        run(3, &[fare!("1", "3", "now() - interval '1 hour'")]).await,
        "a fare is never backdated",
    );
    run(3, &[FARE_LATER]).await.unwrap();
    for (statement, why) in [
        (
            "UPDATE retail.transit_fares SET amount_minor = 1 WHERE id = $3::uuid",
            "a fare is never repriced",
        ),
        (
            "UPDATE retail.transit_fares SET destination = 2 WHERE id = $3::uuid",
            "a fare never moves",
        ),
        (
            "UPDATE retail.transit_fares SET effective_from = clock_timestamp() + interval '2 days' \
             WHERE id = $3::uuid",
            "a fare's start never changes",
        ),
        (
            "DELETE FROM retail.transit_fares WHERE id = $3::uuid",
            "a fare is never deleted",
        ),
    ] {
        refused(run(3, &[statement]).await, why);
    }
}

#[tokio::test]
async fn v2_only_a_fare_that_has_not_started_is_cancelled_and_only_once() {
    route(4).await;
    run(4, &[FARE_NOW]).await.unwrap();
    refused(
        run(4, &[CANCEL]).await,
        "a fare that has started is never cancelled",
    );
    route(5).await;
    run(5, &[FARE_LATER]).await.unwrap();
    run(5, &[CANCEL]).await.unwrap();
    refused(run(5, &[CANCEL]).await, "a fare is cancelled once");
    refused(
        run(
            5,
            &[
                "UPDATE retail.transit_fares SET cancelled_at = NULL, cancelled_by_user_id = NULL \
               WHERE id = $3::uuid",
            ],
        )
        .await,
        "a cancellation is never undone",
    );
}

#[tokio::test]
async fn r08_another_organization_sees_no_fare_and_cannot_price_its_route() {
    route(6).await;
    run(6, &[FARE_NOW]).await.unwrap();
    let mut other = producer(&org(7)).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.transit_fares")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let priced = sqlx::query(
        "INSERT INTO retail.transit_fares (id, organization_id, route_id, origin, destination, \
           amount_minor, currency, effective_from, created_by_user_id, created_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 1, 2, 100, 'ZMW', now(), $2::uuid, now())",
    )
    .bind(id(7, FARE))
    .bind(org(6))
    .bind(id(6, ROUTE))
    .execute(&mut other)
    .await;
    assert!(priced.is_err(), "RLS keeps another organization out");
}
