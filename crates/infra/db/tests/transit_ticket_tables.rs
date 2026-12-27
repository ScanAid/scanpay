//! Transit ticket sales (04 §8.4; V2, decided by Mwapsam 27 Dec 2026),
//! against real PostgreSQL with the real roles: `transit_ticket_sales`,
//! `transit_tickets` and `transit_ticket_tenders`. A ticket holds a seat on
//! its scheduled trip at the fare in force; a trip's live tickets never pass
//! its seats; tenders cover a sale exactly before it is paid; its tickets
//! follow it; a valid ticket is validated once while its trip is scheduled;
//! a trip with a live ticket can't be cancelled. The commands are tested in
//! the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_tickets_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_tickets_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a8-{o:04x}-7000-8000-{n:012x}")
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
async fn seed(o: u32) {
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
            "INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
               status, version, created_by_user_id, created_at) \
             VALUES ($5::uuid, $1::uuid, $4::uuid, '2099-01-01 08:00:00+00', 2, 'scheduled', 1, \
               $2::uuid, now())",
            "INSERT INTO retail.transit_fares (id, organization_id, route_id, origin, \
               destination, amount_minor, currency, effective_from, created_by_user_id, \
               created_at) \
             VALUES ($6::uuid, $1::uuid, $4::uuid, 1, 2, 15000, 'ZMW', now(), $2::uuid, now())",
        ],
    )
    .await
    .unwrap();
}

/// An open ticket sale `$sale` totalling `$total`.
macro_rules! sale {
    ($sale:literal, $total:literal) => {
        concat!(
            "INSERT INTO retail.transit_ticket_sales (id, organization_id, trip_id, \
               till_session_id, till_id, status, currency, total_minor, created_by_user_id, \
               device_ref, cashier_session_ref, created_at, version) \
             VALUES (",
            $sale,
            "::uuid, $1::uuid, $5::uuid, $3::uuid, $2::uuid, 'open', 'ZMW', ",
            $total,
            ", $2::uuid, $2::uuid, $2::uuid, clock_timestamp(), 1)"
        )
    };
}

/// Ticket `$ticket` number `$no` of sale `$sale`, stop 1 to 2 at `$amount`.
macro_rules! ticket {
    ($ticket:literal, $sale:literal, $no:literal, $amount:literal) => {
        concat!(
            "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
               trip_id, origin, destination, fare_id, currency, amount_minor, status, version) \
             VALUES (",
            $ticket,
            "::uuid, $1::uuid, ",
            $sale,
            "::uuid, ",
            $no,
            ", $5::uuid, 1, 2, $6::uuid, 'ZMW', ",
            $amount,
            ", 'pending', 1)"
        )
    };
}

const SALE_OF_TWO: [&str; 3] = [
    sale!("$7", "30000"),
    ticket!("$8", "$7", "1", "15000"),
    ticket!("$9", "$7", "2", "15000"),
];
const CASH_30000: &str = "INSERT INTO retail.transit_ticket_tenders (id, organization_id, \
       sale_id, origin, currency, amount_minor, cash_received_minor, change_minor, \
       recorded_by_user_id, recorded_at) \
     VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 30000, 30000, 0, $2::uuid, \
       clock_timestamp())";
const PAY: &str = "UPDATE retail.transit_ticket_sales SET status = 'paid', \
       receipt_number = 'B01-T03-000001', completed_at = clock_timestamp(), \
       version = version + 1 WHERE id = $7::uuid";
const TICKETS_VALID: &str = "UPDATE retail.transit_tickets SET status = 'valid', \
       version = version + 1 WHERE sale_id = $7::uuid";
const VALIDATE_A: &str = "UPDATE retail.transit_tickets SET status = 'validated', \
       validated_at = clock_timestamp(), validated_by_user_id = $2::uuid, \
       validated_device_ref = $2::uuid, version = version + 1 WHERE id = $8::uuid";
const VOID: &str = "UPDATE retail.transit_ticket_sales SET status = 'voided', \
       void_reason = 'wrong trip', voided_by_user_id = $2::uuid, \
       voided_at = clock_timestamp(), version = version + 1 WHERE id = $7::uuid";
const TICKETS_VOIDED: &str = "UPDATE retail.transit_tickets SET status = 'voided', \
       version = version + 1 WHERE sale_id = $7::uuid";
const DEPART: &str = "UPDATE retail.transit_trips SET status = 'departed', \
       departed_at = clock_timestamp(), departed_by_user_id = $2::uuid, version = version + 1 \
     WHERE id = $5::uuid";
const CANCEL_TRIP: &str = "UPDATE retail.transit_trips SET status = 'cancelled', \
       cancelled_at = clock_timestamp(), cancelled_by_user_id = $2::uuid, \
       cancel_reason = 'bus broke down', version = version + 1 WHERE id = $5::uuid";

#[tokio::test]
async fn v2_a_ticket_is_priced_at_the_fare_in_force_and_its_sale_adds_up() {
    seed(1).await;
    refused(
        run(
            1,
            &[sale!("$7", "15000"), ticket!("$8", "$7", "1", "14000")],
        )
        .await,
        "a ticket's amount is its fare's",
    );
    refused(
        run(
            1,
            &[sale!("$7", "20000"), ticket!("$8", "$7", "1", "15000")],
        )
        .await,
        "a sale's tickets add up to its total",
    );
    refused(
        run(1, &[sale!("$7", "15000")]).await,
        "a sale holds at least one ticket",
    );
    refused(
        run(
            1,
            &[
                sale!("$7", "15000"),
                "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
                   trip_id, origin, destination, fare_id, currency, amount_minor, status, \
                   version) \
                 VALUES ($8::uuid, $1::uuid, $7::uuid, 1, $5::uuid, 2, 3, $6::uuid, 'ZMW', \
                   15000, 'pending', 1)",
            ],
        )
        .await,
        "a ticket's fare is the one for its stops",
    );
    refused(
        run(
            1,
            &[
                sale!("$7", "15000"),
                "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
                   trip_id, origin, destination, fare_id, currency, amount_minor, status, \
                   version) \
                 VALUES ($8::uuid, $1::uuid, $7::uuid, 1, $5::uuid, 1, 2, $6::uuid, 'ZMW', \
                   15000, 'valid', 1)",
            ],
        )
        .await,
        "a ticket starts pending",
    );
    run(1, &SALE_OF_TWO).await.unwrap();
}

#[tokio::test]
async fn v2_a_trips_live_tickets_never_pass_its_seats_and_a_void_frees_them() {
    seed(2).await;
    run(2, &SALE_OF_TWO).await.unwrap();
    refused(
        run(
            2,
            &[
                sale!("$10", "15000"),
                "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
                   trip_id, origin, destination, fare_id, currency, amount_minor, status, \
                   version) \
                 VALUES ('0193b3a8-0000-7000-8000-0000000000fe', $1::uuid, $10::uuid, 1, $5::uuid, 1, 2, $6::uuid, \
                   'ZMW', 15000, 'pending', 1)",
            ],
        )
        .await,
        "a two-seat trip takes no third ticket",
    );
    refused(
        run(2, &[VOID]).await,
        "a voided sale's tickets are voided with it",
    );
    run(2, &[VOID, TICKETS_VOIDED]).await.unwrap();
    run(
        2,
        &[
            sale!("$10", "15000"),
            "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
               trip_id, origin, destination, fare_id, currency, amount_minor, status, version) \
             VALUES ('0193b3a8-0002-7000-8000-0000000000ff', $1::uuid, $10::uuid, 1, $5::uuid, \
               1, 2, $6::uuid, 'ZMW', 15000, 'pending', 1)",
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v2_a_sale_is_paid_only_when_covered_and_its_tickets_become_valid() {
    seed(3).await;
    run(3, &SALE_OF_TWO).await.unwrap();
    refused(
        run(3, &[PAY, TICKETS_VALID]).await,
        "a paid sale is covered",
    );
    refused(
        run(3, &[CASH_30000]).await,
        "a covered sale is paid in the same transaction",
    );
    refused(
        run(3, &[CASH_30000, PAY]).await,
        "a paid sale's tickets are valid",
    );
    run(3, &[CASH_30000, PAY, TICKETS_VALID]).await.unwrap();
    refused(
        run(3, &[VOID, TICKETS_VOIDED]).await,
        "a paid sale is final",
    );
}

#[tokio::test]
async fn v2_a_valid_ticket_is_validated_once_while_its_trip_is_scheduled() {
    seed(4).await;
    run(4, &SALE_OF_TWO).await.unwrap();
    refused(
        run(4, &[VALIDATE_A]).await,
        "a pending ticket isn't validated",
    );
    run(4, &[CASH_30000, PAY, TICKETS_VALID]).await.unwrap();
    run(4, &[VALIDATE_A]).await.unwrap();
    refused(run(4, &[VALIDATE_A]).await, "a ticket is validated once");
    run(4, &[DEPART]).await.unwrap();
    refused(
        run(
            4,
            &["UPDATE retail.transit_tickets SET status = 'validated', \
               validated_at = clock_timestamp(), validated_by_user_id = $2::uuid, \
               validated_device_ref = $2::uuid, version = version + 1 WHERE id = $9::uuid"],
        )
        .await,
        "a ticket of a departed trip is expired",
    );
}

#[tokio::test]
async fn v2_a_trip_with_a_live_ticket_cant_be_cancelled_and_a_departed_one_sells_none() {
    seed(5).await;
    run(5, &SALE_OF_TWO).await.unwrap();
    refused(run(5, &[CANCEL_TRIP]).await, "a trip with tickets stays");
    run(5, &[VOID, TICKETS_VOIDED]).await.unwrap();
    run(5, &[DEPART]).await.unwrap();
    refused(
        run(
            5,
            &[
                sale!("$10", "15000"),
                "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
                   trip_id, origin, destination, fare_id, currency, amount_minor, status, \
                   version) \
                 VALUES ('0193b3a8-0000-7000-8000-0000000000fe', $1::uuid, $10::uuid, 1, $5::uuid, 1, 2, $6::uuid, \
                   'ZMW', 15000, 'pending', 1)",
            ],
        )
        .await,
        "a departed trip sells no ticket",
    );
}

#[tokio::test]
async fn v2_tickets_and_sales_are_never_deleted_or_moved() {
    seed(6).await;
    run(6, &SALE_OF_TWO).await.unwrap();
    for (statement, why) in [
        (
            "UPDATE retail.transit_tickets SET destination = 3 WHERE id = $8::uuid",
            "a ticket's stops never change",
        ),
        (
            "UPDATE retail.transit_ticket_sales SET total_minor = 1 WHERE id = $7::uuid",
            "a sale's total never changes",
        ),
        (
            "DELETE FROM retail.transit_tickets WHERE id = $8::uuid",
            "a ticket is never deleted",
        ),
        (
            "DELETE FROM retail.transit_ticket_sales WHERE id = $7::uuid",
            "a sale is never deleted",
        ),
    ] {
        refused(run(6, &[statement]).await, why);
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_ticket_and_cannot_change_one() {
    seed(7).await;
    run(7, &SALE_OF_TWO).await.unwrap();
    let mut other = producer(&org(8)).await;
    for table in [
        "SELECT count(*) FROM retail.transit_ticket_sales",
        "SELECT count(*) FROM retail.transit_tickets",
    ] {
        let seen: i64 = sqlx::query_scalar(table)
            .fetch_one(&mut other)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{table}");
    }
    let changed = sqlx::query(
        "UPDATE retail.transit_tickets SET status = 'voided', version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(7, TICKET_A))
    .execute(&mut other)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 0);
}
