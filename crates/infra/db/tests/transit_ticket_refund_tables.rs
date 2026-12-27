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
//! `scanpay_transit_ticket_refunds_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_ticket_refunds_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a9-{o:04x}-7000-8000-{n:012x}")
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
const DEPART: &str = "UPDATE retail.transit_trips SET status = 'departed', \
       departed_at = clock_timestamp(), departed_by_user_id = $2::uuid, version = version + 1 \
     WHERE id = $5::uuid";

const PAID_IN_CASH: [&str; 6] = [
    SALE_OF_TWO[0],
    SALE_OF_TWO[1],
    SALE_OF_TWO[2],
    CASH_30000,
    PAY,
    TICKETS_VALID,
];

/// A refund `$id` of ticket A for `$amount`.
macro_rules! refund {
    ($id:literal, $amount:literal) => {
        concat!(
            "INSERT INTO retail.transit_ticket_refunds (id, organization_id, ticket_id, \
               sale_id, currency, amount_minor, requested_by_user_id, device_ref, \
               cashier_session_ref, state, requested_at, version) \
             VALUES ('",
            $id,
            "', $1::uuid, $8::uuid, $7::uuid, 'ZMW', ",
            $amount,
            ", $2::uuid, $2::uuid, $2::uuid, 'requested', clock_timestamp(), 1)"
        )
    };
}

const REFUND: &str = refund!("0193b3a9-0000-7000-8000-0000000000a1", "15000");
const AUTHORIZE: &str = "UPDATE retail.transit_ticket_refunds SET state = 'authorized', \
       approval_ref = gen_random_uuid(), decided_at = clock_timestamp(), \
       version = version + 1 WHERE ticket_id = $8::uuid AND state = 'requested'";
const REJECT: &str = "UPDATE retail.transit_ticket_refunds SET state = 'rejected', \
       approval_ref = gen_random_uuid(), decided_at = clock_timestamp(), \
       version = version + 1 WHERE ticket_id = $8::uuid AND state <> 'rejected'";
const EXECUTE: &str = "UPDATE retail.transit_ticket_refunds SET state = 'executed', \
       executed_by_user_id = $2::uuid, executed_at = clock_timestamp(), \
       till_session_id = $3::uuid, version = version + 1 \
     WHERE ticket_id = $8::uuid AND state <> 'rejected'";
const CANCEL_A: &str = "UPDATE retail.transit_tickets SET status = 'cancelled', \
       version = version + 1 WHERE id = $8::uuid";

#[tokio::test]
async fn v2_a_refund_is_for_a_valid_ticket_within_its_fare_once() {
    seed(1).await;
    run(1, &SALE_OF_TWO).await.unwrap();
    refused(run(1, &[REFUND]).await, "a pending ticket isn't refunded");
    run(1, &[CASH_30000, PAY, TICKETS_VALID]).await.unwrap();
    refused(
        run(
            1,
            &[refund!("0193b3a9-0000-7000-8000-0000000000a2", "15001")],
        )
        .await,
        "a refund is at most its ticket's fare",
    );
    run(1, &[REFUND]).await.unwrap();
    refused(
        run(1, &[refund!("0193b3a9-0000-7000-8000-0000000000a3", "100")]).await,
        "one refund a ticket",
    );
    run(1, &[REJECT]).await.unwrap();
    run(
        1,
        &[refund!("0193b3a9-0000-7000-8000-0000000000a4", "15000")],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v2_refunds_stay_within_the_cash_the_sale_kept() {
    seed(2).await;
    run(
        2,
        &[
            SALE_OF_TWO[0],
            SALE_OF_TWO[1],
            SALE_OF_TWO[2],
            "INSERT INTO retail.transit_ticket_tenders (id, organization_id, sale_id, origin, \
               currency, amount_minor, cash_received_minor, change_minor, method, \
               recorded_by_user_id, recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'recorded_external', 'ZMW', 20000, \
               0, 0, 'mobile_money', $2::uuid, clock_timestamp())",
            "INSERT INTO retail.transit_ticket_tenders (id, organization_id, sale_id, origin, \
               currency, amount_minor, cash_received_minor, change_minor, \
               recorded_by_user_id, recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, $7::uuid, 'cash', 'ZMW', 10000, 10000, 0, \
               $2::uuid, clock_timestamp())",
            PAY,
            TICKETS_VALID,
        ],
    )
    .await
    .unwrap();
    refused(run(2, &[REFUND]).await, "only the cash kept goes back");
    run(
        2,
        &[refund!("0193b3a9-0000-7000-8000-0000000000b1", "10000")],
    )
    .await
    .unwrap();
    refused(
        run(
            2,
            &[
                "INSERT INTO retail.transit_ticket_refunds (id, organization_id, ticket_id, \
                 sale_id, currency, amount_minor, requested_by_user_id, device_ref, \
                 cashier_session_ref, state, requested_at, version) \
               VALUES ('0193b3a9-0000-7000-8000-0000000000b2', $1::uuid, $9::uuid, $7::uuid, \
                 'ZMW', 1, $2::uuid, $2::uuid, $2::uuid, 'requested', clock_timestamp(), 1)",
            ],
        )
        .await,
        "the sale's cash is spent",
    );
}

#[tokio::test]
async fn v2_an_executed_refund_cancels_its_ticket_in_the_same_transaction() {
    seed(3).await;
    run(3, &PAID_IN_CASH).await.unwrap();
    refused(
        run(3, &[CANCEL_A]).await,
        "a ticket is cancelled only by a refund",
    );
    run(3, &[REFUND]).await.unwrap();
    refused(
        run(3, &[VALIDATE_A]).await,
        "an open refund blocks validation",
    );
    refused(
        run(3, &[EXECUTE]).await,
        "a refund is authorized before it is executed",
    );
    run(3, &[AUTHORIZE]).await.unwrap();
    refused(
        run(3, &[EXECUTE]).await,
        "an executed refund cancels its ticket",
    );
    run(3, &[EXECUTE, CANCEL_A]).await.unwrap();
    refused(run(3, &[REJECT]).await, "an executed refund is final");
    // The cancelled ticket's seat is free again on the two-seat trip.
    run(
        3,
        &[
            sale!("$10", "15000"),
            "INSERT INTO retail.transit_tickets (id, organization_id, sale_id, ticket_no, \
               trip_id, origin, destination, fare_id, currency, amount_minor, status, version) \
             VALUES ('0193b3a9-0003-7000-8000-0000000000fe', $1::uuid, $10::uuid, 1, $5::uuid, \
               1, 2, $6::uuid, 'ZMW', 15000, 'pending', 1)",
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn v2_no_refund_once_the_trip_has_departed() {
    seed(4).await;
    run(4, &PAID_IN_CASH).await.unwrap();
    run(4, &[REFUND, AUTHORIZE]).await.unwrap();
    run(4, &[DEPART]).await.unwrap();
    refused(
        run(4, &[EXECUTE, CANCEL_A]).await,
        "a ticket of a departed trip isn't cancelled",
    );
}

#[tokio::test]
async fn r08_another_organization_sees_no_refund() {
    seed(5).await;
    run(5, &PAID_IN_CASH).await.unwrap();
    run(5, &[REFUND]).await.unwrap();
    let mut other = producer(&org(6)).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.transit_ticket_refunds")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let changed = sqlx::query(
        "UPDATE retail.transit_ticket_refunds SET state = 'rejected', \
           approval_ref = gen_random_uuid(), decided_at = clock_timestamp(), \
           version = version + 1",
    )
    .execute(&mut other)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 0);
}
