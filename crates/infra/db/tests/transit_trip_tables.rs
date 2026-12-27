//! Transit trips (04 §8.4; V2, decided by Mwapsam 27 Dec 2026), against real
//! PostgreSQL with the real roles: `transit_trips`, a route's scheduled
//! departure with its seats, scheduled ahead on an active route, then
//! departed or cancelled with a reason, once and for good. The commands are
//! tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_trips_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_trips_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a7-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const ROUTE: u32 = 1;
const TRIP: u32 = 2;
const OTHER_TRIP: u32 = 3;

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
/// `o`. Binds: $1 organization, $2 route, $3 trip, $4 another trip.
async fn run(o: u32, statements: &[&'static str]) -> Result<(), sqlx::Error> {
    let mut conn = producer(&org(o)).await;
    let mut tx = conn.begin().await?;
    for &statement in statements {
        sqlx::query(statement)
            .bind(org(o))
            .bind(id(o, ROUTE))
            .bind(id(o, TRIP))
            .bind(id(o, OTHER_TRIP))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

const ROUTE_2: &str = "INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, \
       status, version, created_by_user_id, created_at) \
     VALUES ($2::uuid, $1::uuid, 'Lusaka - Kitwe', 2, 'active', 1, $1::uuid, clock_timestamp())";
const STOPS_2: &str = "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
     SELECT $1::uuid, $2::uuid, p, 'Stop ' || p FROM generate_series(1, 2) AS p";

/// Trip `$id` (`$3` or `$4`) departing at `$at` (an SQL expression).
macro_rules! trip {
    ($id:literal, $at:literal) => {
        concat!(
            "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
               status, version, created_by_user_id, created_at) \
             VALUES (",
            $id,
            "::uuid, $1::uuid, $2::uuid, ",
            $at,
            ", 65, 'scheduled', 1, $1::uuid, now())"
        )
    };
}

const TRIP_TOMORROW: &str = trip!("$3", "'2099-01-01 08:00:00+00'");
const DEPART: &str = "UPDATE retail.transit_trips SET status = 'departed', \
       departed_at = clock_timestamp(), departed_by_user_id = $1::uuid, version = version + 1 \
     WHERE id = $3::uuid";
const CANCEL: &str = "UPDATE retail.transit_trips SET status = 'cancelled', \
       cancelled_at = clock_timestamp(), cancelled_by_user_id = $1::uuid, \
       cancel_reason = 'bus broke down', version = version + 1 \
     WHERE id = $3::uuid";

async fn route(o: u32) {
    run(o, &[ROUTE_2, STOPS_2]).await.unwrap();
}

fn refused(result: Result<(), sqlx::Error>, why: &str) {
    assert!(result.is_err(), "{why}");
}

#[tokio::test]
async fn v2_a_trip_is_scheduled_ahead_on_an_active_route_once_per_departure() {
    route(1).await;
    run(1, &[TRIP_TOMORROW]).await.unwrap();
    refused(
        run(1, &[trip!("$4", "'2099-01-01 08:00:00+00'")]).await,
        "one trip per route per departure time",
    );
    run(1, &[trip!("$4", "'2099-01-01 09:00:00+00'")])
        .await
        .unwrap();
    route(2).await;
    refused(
        run(2, &[trip!("$3", "now() - interval '1 minute'")]).await,
        "a trip is scheduled ahead",
    );
    refused(
        run(
            2,
            &[
                "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, \
                 seats, status, version, created_by_user_id, created_at) \
               VALUES ($3::uuid, $1::uuid, $2::uuid, now() + interval '1 day', 0, 'scheduled', \
                       1, $1::uuid, now())",
            ],
        )
        .await,
        "a trip has at least one seat",
    );
    refused(
        run(
            2,
            &[
                "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, \
                 seats, status, version, created_by_user_id, created_at, departed_at, \
                 departed_by_user_id) \
               VALUES ($3::uuid, $1::uuid, $2::uuid, now() + interval '1 day', 9, 'departed', \
                       1, $1::uuid, now(), now(), $1::uuid)",
            ],
        )
        .await,
        "a trip starts scheduled",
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
    refused(
        run(2, &[TRIP_TOMORROW]).await,
        "a retired route takes no trip",
    );
}

#[tokio::test]
async fn v2_a_trip_departs_or_is_cancelled_once_and_for_good() {
    route(3).await;
    run(3, &[TRIP_TOMORROW]).await.unwrap();
    run(3, &[DEPART]).await.unwrap();
    refused(
        run(3, &[CANCEL]).await,
        "a departed trip is never cancelled",
    );
    refused(run(3, &[DEPART]).await, "a trip departs once");
    route(4).await;
    run(4, &[TRIP_TOMORROW]).await.unwrap();
    refused(
        run(
            4,
            &["UPDATE retail.transit_trips SET status = 'cancelled', \
               cancelled_at = clock_timestamp(), cancelled_by_user_id = $1::uuid, \
               version = version + 1 WHERE id = $3::uuid"],
        )
        .await,
        "a cancelled trip has a reason",
    );
    run(4, &[CANCEL]).await.unwrap();
    refused(run(4, &[DEPART]).await, "a cancelled trip never departs");
    // The cancelled trip frees its departure time.
    run(4, &[trip!("$4", "'2099-01-01 08:00:00+00'")])
        .await
        .unwrap();
}

#[tokio::test]
async fn v2_a_trip_is_never_deleted_moved_or_given_other_seats() {
    route(5).await;
    run(5, &[TRIP_TOMORROW]).await.unwrap();
    for (statement, why) in [
        (
            "UPDATE retail.transit_trips SET seats = 70 WHERE id = $3::uuid",
            "a trip's seats never change",
        ),
        (
            "UPDATE retail.transit_trips SET departs_at = departs_at + interval '1 hour' \
             WHERE id = $3::uuid",
            "a trip's time never changes",
        ),
        (
            "DELETE FROM retail.transit_trips WHERE id = $3::uuid",
            "a trip is never deleted",
        ),
    ] {
        refused(run(5, &[statement]).await, why);
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_trip_and_cannot_change_one() {
    route(6).await;
    run(6, &[TRIP_TOMORROW]).await.unwrap();
    let mut other = producer(&org(7)).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.transit_trips")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let changed = sqlx::query(
        "UPDATE retail.transit_trips SET status = 'departed', departed_at = clock_timestamp(), \
           departed_by_user_id = $2::uuid, version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(6, TRIP))
    .bind(org(7))
    .execute(&mut other)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 0);
}
