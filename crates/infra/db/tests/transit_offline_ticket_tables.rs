//! Offline ticket sales (04 §8.4; V2 and V17 for Transit, decided by Mwapsam
//! 27 Dec 2026), against real PostgreSQL with the real roles:
//! `transit_offline_ticket_sales` marks a ticket sale a device made offline,
//! recorded while the sale is open and never changed; its tickets may join a
//! trip that has departed or is full, at the price paid (with or without a
//! fare), without a seat number on a numbered trip, and become valid or
//! validated whatever the trip's status. An online sale keeps every rule.
//! `transit_held_ticket_sales` keeps a sale that waits for a person, decided
//! once. The commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_offline_ticket_tables_test`. Each test uses its own
//! organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_offline_ticket_tables_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3ac-{o:04x}-7000-8000-{n:012x}")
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

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.into_owned()),
        _ => None,
    }
}

/// Organization `o` with a till, an open session, a three-stop route, a
/// one-seat trip on it (numbered or not) and a fare of K150 from stop 1 to
/// stop 2, as superuser.
async fn seed(o: u32, numbered: bool) {
    let trip = if numbered {
        "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
           numbered_seats, status, version, created_by_user_id, created_at) \
         VALUES ($5::uuid, $1::uuid, $4::uuid, '2099-01-01 08:00:00+00', 1, true, 'scheduled', \
           1, $2::uuid, now())"
    } else {
        "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
           status, version, created_by_user_id, created_at) \
         VALUES ($5::uuid, $1::uuid, $4::uuid, '2099-01-01 08:00:00+00', 1, 'scheduled', 1, \
           $2::uuid, now())"
    };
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

/// Marks the seeded trip departed, as superuser.
async fn depart(o: u32) {
    run_as(
        &mut superuser().await,
        o,
        &[
            "UPDATE retail.transit_trips SET status = 'departed', departed_at = now(), \
             departed_by_user_id = $2::uuid, version = version + 1 WHERE id = $5::uuid",
        ],
    )
    .await
    .unwrap();
}

/// An open sale `$7` of K120 for the seeded trip.
const SALE_120: &str = "INSERT INTO retail.transit_ticket_sales (id, organization_id, trip_id, \
       till_session_id, till_id, status, currency, total_minor, created_by_user_id, device_ref, \
       cashier_session_ref, created_at, version) \
     VALUES ($7::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 12000, $2::uuid, \
       $2::uuid, $2::uuid, clock_timestamp(), 1)";
/// An open sale `$7` of K150 for the seeded trip.
const SALE_150: &str = "INSERT INTO retail.transit_ticket_sales (id, organization_id, trip_id, \
       till_session_id, till_id, status, currency, total_minor, created_by_user_id, device_ref, \
       cashier_session_ref, created_at, version) \
     VALUES ($7::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 15000, $2::uuid, \
       $2::uuid, $2::uuid, clock_timestamp(), 1)";
/// Sale `$7` marked as made offline.
const OFFLINE: &str = "INSERT INTO retail.transit_offline_ticket_sales (organization_id, \
       sale_id, device_ref, till_id, provisional_ref, made_at, synced_at, flags) \
     VALUES ($1::uuid, $7::uuid, $2::uuid, $2::uuid, 'P-T03-1', clock_timestamp(), \
       clock_timestamp(), '{}')";
/// Ticket A of sale `$7` at the fare, K150, with no seat.
const TICKET_AT_FARE: &str = "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, \
       ticket_no, trip_id, origin, destination, fare_id, currency, amount_minor, status, version) \
     VALUES ($8::uuid, $1::uuid, $7::uuid, 1, $5::uuid, 1, 2, $6::uuid, 'ZMW', 15000, 'pending', 1)";
/// Ticket A of sale `$7` at K120, the price the device charged, no fare.
const TICKET_NO_FARE: &str = "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, \
       ticket_no, trip_id, origin, destination, fare_id, currency, amount_minor, status, version) \
     VALUES ($8::uuid, $1::uuid, $7::uuid, 1, $5::uuid, 1, 2, NULL, 'ZMW', 12000, 'pending', 1)";
/// Sale `$7` paid in cash, its tickets valid.
const PAY: [&str; 3] = [
    "INSERT INTO retail.transit_ticket_tenders (id, organization_id, sale_id, origin, currency, \
       amount_minor, cash_received_minor, change_minor, recorded_by_user_id, recorded_at) \
     SELECT gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', total_minor, total_minor, 0, \
       $2::uuid, clock_timestamp() FROM retail.transit_ticket_sales WHERE id = $7::uuid",
    "UPDATE retail.transit_ticket_sales SET status = 'paid', receipt_number = 'T03-T03-000001', \
       completed_at = clock_timestamp(), version = version + 1 WHERE id = $7::uuid",
    "UPDATE retail.transit_tickets SET status = 'valid', version = version + 1 \
     WHERE sale_id = $7::uuid",
];
/// Ticket A validated.
const VALIDATE_A: &str = "UPDATE retail.transit_tickets SET status = 'validated', \
       validated_at = clock_timestamp(), validated_by_user_id = $2::uuid, \
       validated_device_ref = $2::uuid, version = version + 1 WHERE id = $8::uuid";

#[tokio::test]
async fn v17_an_offline_sales_tickets_join_a_departed_trip_and_are_validated() {
    seed(1, false).await;
    depart(1).await;
    refused(
        run(1, &[SALE_150, TICKET_AT_FARE]).await,
        "an online ticket needs a scheduled trip",
    );
    run(
        1,
        &[
            SALE_150,
            OFFLINE,
            TICKET_AT_FARE,
            PAY[0],
            PAY[1],
            PAY[2],
            VALIDATE_A,
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v17_an_offline_ticket_may_be_at_the_price_paid_on_a_full_trip() {
    seed(2, false).await;
    // An online ticket fills the one seat.
    run(
        2,
        &[
            "INSERT INTO retail.transit_ticket_sales (id, organization_id, trip_id, \
             till_session_id, till_id, status, currency, total_minor, created_by_user_id, \
             device_ref, cashier_session_ref, created_at, version) \
           VALUES ($10::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', 15000, \
             $2::uuid, $2::uuid, $2::uuid, clock_timestamp(), 1)",
            "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, trip_id, \
             origin, destination, fare_id, currency, amount_minor, status, version) \
           VALUES ($9::uuid, $1::uuid, $10::uuid, 1, $5::uuid, 1, 2, $6::uuid, 'ZMW', 15000, \
             'pending', 1)",
        ],
    )
    .await
    .unwrap();
    refused(
        run(2, &[SALE_150, TICKET_AT_FARE]).await,
        "an online ticket needs a free seat",
    );
    run(
        2,
        &[SALE_120, OFFLINE, TICKET_NO_FARE, PAY[0], PAY[1], PAY[2]],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v17_an_online_ticket_keeps_its_fare() {
    seed(3, false).await;
    refused(
        run(3, &[SALE_120, TICKET_NO_FARE]).await,
        "an online ticket is at the fare in force",
    );
}

#[tokio::test]
async fn v17_an_offline_ticket_on_a_numbered_trip_may_have_no_seat() {
    seed(4, true).await;
    refused(
        run(4, &[SALE_150, TICKET_AT_FARE]).await,
        "an online ticket on a numbered trip takes a seat",
    );
    run(4, &[SALE_150, OFFLINE, TICKET_AT_FARE]).await.unwrap();
}

#[tokio::test]
async fn v17_a_sale_is_marked_offline_while_open_and_the_mark_never_changes() {
    seed(5, false).await;
    run(5, &[SALE_150, TICKET_AT_FARE, PAY[0], PAY[1], PAY[2]])
        .await
        .unwrap();
    refused(run(5, &[OFFLINE]).await, "a paid sale can't become offline");
    let mut conn = producer(&org(5)).await;
    for statement in [
        "UPDATE retail.transit_offline_ticket_sales SET flags = '{}'",
        "DELETE FROM retail.transit_offline_ticket_sales",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

/// A held sale `$7` of one K150 ticket, from stop 1 to stop 2, boarded.
const HOLD: &str = "INSERT INTO retail.transit_held_ticket_sales (organization_id, sale_id, \
       trip_id, device_ref, till_id, synced_by_user_id, cashier_session_ref, provisional_ref, \
       made_at, held_at, reasons, currency, tickets, payable_minor, cash_received_minor, \
       change_minor) \
     VALUES ($1::uuid, $7::uuid, $5::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'P-T03-1', \
       clock_timestamp(), clock_timestamp(), '{trip_full}', 'ZMW', \
       '[{\"origin\": 1, \"destination\": 2, \"amount_minor\": 15000, \"boarded\": true}]', \
       15000, 15000, 0)";

#[tokio::test]
async fn v17_a_held_ticket_sale_is_decided_once_and_nothing_else_changes() {
    seed(6, false).await;
    refused(
        run(
            6,
            &[
                "INSERT INTO retail.transit_held_ticket_sales (organization_id, sale_id, trip_id, \
                 device_ref, till_id, synced_by_user_id, cashier_session_ref, provisional_ref, \
                 made_at, held_at, reasons, currency, tickets, payable_minor, \
                 cash_received_minor, change_minor) \
               VALUES ($1::uuid, $7::uuid, $5::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, \
                 'P-T03-1', clock_timestamp(), clock_timestamp(), '{}', 'ZMW', '[{}]', 15000, \
                 15000, 0)",
            ],
        )
        .await,
        "a held sale says why",
    );
    run(6, &[HOLD]).await.unwrap();
    run(
        6,
        &[
            "UPDATE retail.transit_held_ticket_sales SET status = 'rejected', \
             resolved_by_user_id = $2::uuid, resolved_at = clock_timestamp(), \
             reject_reason = 'duplicate', version = version + 1 WHERE sale_id = $7::uuid",
        ],
    )
    .await
    .unwrap();
    refused(
        run(
            6,
            &[
                "UPDATE retail.transit_held_ticket_sales SET status = 'accepted', \
                 reject_reason = NULL, version = version + 1 WHERE sale_id = $7::uuid",
            ],
        )
        .await,
        "decided once",
    );
    let mut conn = producer(&org(6)).await;
    for statement in [
        "UPDATE retail.transit_held_ticket_sales SET tickets = '[]'",
        "DELETE FROM retail.transit_held_ticket_sales",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}
