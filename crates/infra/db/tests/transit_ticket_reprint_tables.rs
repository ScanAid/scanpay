//! Transit ticket sale reprints (04 §8.4; V2; POS-09, decided by Mwapsam 27
//! Dec 2026), against real PostgreSQL with the real roles:
//! `transit_ticket_sale_reprints`, append-only, numbered per sale 1, 2, 3 ...,
//! only for a paid sale. Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_transit_ticket_reprints_test`. Each test uses its own organization.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_transit_ticket_reprints_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3aa-{o:04x}-7000-8000-{n:012x}")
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
const PAID_IN_CASH: [&str; 6] = [
    SALE_OF_TWO[0],
    SALE_OF_TWO[1],
    SALE_OF_TWO[2],
    CASH_30000,
    PAY,
    TICKETS_VALID,
];

const VOID: &str = "UPDATE retail.transit_ticket_sales SET status = 'voided', \
       void_reason = 'wrong trip', voided_by_user_id = $2::uuid, voided_at = clock_timestamp(), \
       version = version + 1 WHERE id = $7::uuid";
const TICKETS_VOIDED: &str = "UPDATE retail.transit_tickets SET status = 'voided', \
       version = version + 1 WHERE sale_id = $7::uuid";

/// Reprint number `n` of sale `$7`, at its till.
async fn reprint(o: u32, n: i32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.transit_ticket_sale_reprints (id, organization_id, sale_id, \
           reprint_no, till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, $4::uuid, $4::uuid, $4::uuid, \
           $4::uuid, clock_timestamp())",
    )
    .bind(org(o))
    .bind(id(o, SALE))
    .bind(n)
    .bind(id(o, TILL))
    .execute(&mut producer(&org(o)).await)
    .await
    .map(|_| ())
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.into_owned()),
        _ => None,
    }
}

#[tokio::test]
async fn pos09_a_paid_ticket_sale_is_reprinted_1_2_3_and_never_out_of_turn() {
    seed(1).await;
    run(1, &SALE_OF_TWO).await.unwrap();
    refused(
        reprint(1, 1).await,
        "an open sale has no receipt to reprint",
    );
    run(1, &[CASH_30000, PAY, TICKETS_VALID]).await.unwrap();
    refused(reprint(1, 2).await, "the first is 1");
    reprint(1, 1).await.unwrap();
    refused(reprint(1, 1).await, "1 is taken");
    refused(reprint(1, 3).await, "2 comes next");
    reprint(1, 2).await.unwrap();
}

#[tokio::test]
async fn pos09_a_ticket_sale_reprint_is_never_changed_or_removed() {
    seed(2).await;
    run(2, &PAID_IN_CASH).await.unwrap();
    reprint(2, 1).await.unwrap();
    let mut conn = producer(&org(2)).await;
    for statement in [
        "UPDATE retail.transit_ticket_sale_reprints SET reprint_no = 5",
        "DELETE FROM retail.transit_ticket_sale_reprints",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn r08_another_organization_sees_no_ticket_reprint_and_cannot_add_one() {
    seed(3).await;
    run(3, &PAID_IN_CASH).await.unwrap();
    reprint(3, 1).await.unwrap();
    let mut other = producer(&org(4)).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.transit_ticket_sale_reprints")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let theirs = sqlx::query(
        "INSERT INTO retail.transit_ticket_sale_reprints (id, organization_id, sale_id, \
           reprint_no, till_id, printed_by_user_id, device_ref, cashier_session_ref, printed_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 2, $3::uuid, $3::uuid, $3::uuid, \
           $3::uuid, clock_timestamp())",
    )
    .bind(org(3))
    .bind(id(3, SALE))
    .bind(id(3, TILL))
    .execute(&mut other)
    .await;
    assert!(theirs.is_err(), "row-level security");
}

#[tokio::test]
async fn pos09_a_voided_ticket_sale_is_never_reprinted() {
    seed(5).await;
    run(5, &SALE_OF_TWO).await.unwrap();
    run(5, &[VOID, TICKETS_VOIDED]).await.unwrap();
    refused(
        reprint(5, 1).await,
        "a voided sale has no receipt to reprint",
    );
}
