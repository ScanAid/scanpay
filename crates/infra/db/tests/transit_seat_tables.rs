//! Numbered seats (04 §8.4; V2, decided by Mwapsam 27 Dec 2026), against
//! real PostgreSQL with the real roles: a trip's `numbered_seats`, fixed when
//! it is scheduled, and a ticket's `seat_no`. On a numbered trip every ticket
//! has a seat from 1 to the trip's seats that no other live ticket holds; an
//! unnumbered trip's tickets have none; a voided ticket frees its seat; a
//! seat and the numbering never change. The commands are tested in the
//! retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_seat_tables_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_seat_tables_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3ab-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const ROUTE: u32 = 3;
const TRIP: u32 = 4;
const FARE: u32 = 5;
const SALE: u32 = 6;
const TICKET_A: u32 = 7;
const TICKET_B: u32 = 8;
const OTHER_SALE: u32 = 9;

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

/// Runs `statements` in one transaction as `conn`'s role, so the checks made
/// at commit run too. Binds: $1 organization, $2 till, $3 session, $4 route,
/// $5 trip, $6 fare, $7 sale, $8 ticket A, $9 ticket B, $10 another sale.
async fn run_as(
    conn: &mut PgConnection,
    o: u32,
    statements: &[&'static str],
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    for &statement in statements {
        sqlx::query(statement)
            .bind(org(o))
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, ROUTE))
            .bind(id(o, TRIP))
            .bind(id(o, FARE))
            .bind(id(o, SALE))
            .bind(id(o, TICKET_A))
            .bind(id(o, TICKET_B))
            .bind(id(o, OTHER_SALE))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

async fn run(o: u32, statements: &[&'static str]) -> Result<(), sqlx::Error> {
    run_as(&mut producer(&org(o)).await, o, statements).await
}

fn refused(result: Result<(), sqlx::Error>, why: &str) {
    assert!(result.is_err(), "{why}");
}

/// Organization `o` with a till, an open session, a three-stop route, a
/// two-seat trip on it and a fare of K150 from stop 1 to stop 2, as
/// superuser.
async fn seed(o: u32, numbered: bool) {
    let trip = if numbered { NUMBERED_TRIP } else { OPEN_TRIP };
    run_as(
        &mut superuser().await,
        o,
        &[
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 1, \
               $2::uuid, clock_timestamp(), 1)",
            "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
               cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
               version) \
             VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, \
               'open', clock_timestamp(), 1)",
            "INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, status, \
               version, created_by_user_id, created_at) \
             VALUES ($4::uuid, $1::uuid, 'Lusaka - Kitwe', 3, 'active', 1, $2::uuid, \
               clock_timestamp())",
            "INSERT INTO retail.transit_route_stops (organization_id, route_id, position, name) \
             SELECT $1::uuid, $4::uuid, p, 'Stop ' || p FROM generate_series(1, 3) AS p",
            trip,
            "INSERT INTO retail.transit_fares (id, organization_id, route_id, origin, \
               destination, amount_minor, currency, effective_from, created_by_user_id, \
               created_at) \
             VALUES ($6::uuid, $1::uuid, $4::uuid, 1, 2, 15000, 'ZMW', now(), $2::uuid, now())",
        ],
    )
    .await
    .unwrap();
}

/// The seeded trip: two seats, numbered or not.
const NUMBERED_TRIP: &str = "INSERT INTO retail.transit_trips (id, organization_id, route_id, \
       departs_at, seats, numbered_seats, status, version, created_by_user_id, created_at) \
     VALUES ($5::uuid, $1::uuid, $4::uuid, '2099-01-01 08:00:00+00', 2, true, 'scheduled', 1, \
       $2::uuid, now())";
const OPEN_TRIP: &str = "INSERT INTO retail.transit_trips (id, organization_id, route_id, \
       departs_at, seats, status, version, created_by_user_id, created_at) \
     VALUES ($5::uuid, $1::uuid, $4::uuid, '2099-01-01 08:00:00+00', 2, 'scheduled', 1, \
       $2::uuid, now())";

/// An open sale `$sale` of one K150 ticket `$ticket` with seat `$seat` (an
/// SQL expression).
macro_rules! sale_with_seat {
    ($sale:literal, $ticket:literal, $seat:literal) => {
        [
            concat!(
                "INSERT INTO retail.transit_ticket_sales (id, organization_id, trip_id, \
                   till_session_id, till_id, status, currency, total_minor, created_by_user_id, \
                   device_ref, cashier_session_ref, created_at, version) \
                 VALUES (",
                $sale,
                "::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 15000, $2::uuid, \
                   $2::uuid, $2::uuid, clock_timestamp(), 1)"
            ),
            concat!(
                "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
                   trip_id, origin, destination, fare_id, currency, amount_minor, status, \
                   version, seat_no) \
                 VALUES (",
                $ticket,
                "::uuid, $1::uuid, ",
                $sale,
                "::uuid, 1, $5::uuid, 1, 2, $6::uuid, 'ZMW', 15000, 'pending', 1, ",
                $seat,
                ")"
            ),
        ]
    };
}

const VOID_A: [&str; 2] = [
    "UPDATE retail.transit_ticket_sales SET status = 'voided', void_reason = 'wrong seat', \
       voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), version = version + 1 \
     WHERE id = $7::uuid",
    "UPDATE retail.transit_tickets SET status = 'voided', version = version + 1 \
     WHERE sale_id = $7::uuid",
];

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.into_owned()),
        _ => None,
    }
}

#[tokio::test]
async fn v2_a_numbered_trips_ticket_holds_a_seat_of_its_trip_that_is_free() {
    seed(1, true).await;
    refused(
        run(1, &sale_with_seat!("$7", "$8", "NULL")).await,
        "a numbered trip's ticket has a seat",
    );
    refused(
        run(1, &sale_with_seat!("$7", "$8", "3")).await,
        "the trip has two seats",
    );
    run(1, &sale_with_seat!("$7", "$8", "2")).await.unwrap();
    refused(
        run(1, &sale_with_seat!("$10", "$9", "2")).await,
        "seat 2 is held",
    );
    run(1, &VOID_A).await.unwrap();
    run(1, &sale_with_seat!("$10", "$9", "2")).await.unwrap();
}

#[tokio::test]
async fn v2_an_unnumbered_trips_ticket_has_no_seat() {
    seed(2, false).await;
    refused(
        run(2, &sale_with_seat!("$7", "$8", "1")).await,
        "an unnumbered trip takes no seat",
    );
    run(2, &sale_with_seat!("$7", "$8", "NULL")).await.unwrap();
}

#[tokio::test]
async fn v2_a_seat_and_a_trips_numbering_never_change() {
    seed(3, true).await;
    run(3, &sale_with_seat!("$7", "$8", "1")).await.unwrap();
    let mut conn = producer(&org(3)).await;
    for statement in [
        "UPDATE retail.transit_tickets SET seat_no = 2",
        "UPDATE retail.transit_trips SET numbered_seats = false",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}
