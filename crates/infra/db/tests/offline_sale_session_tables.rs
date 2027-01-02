//! The till session an offline sale was made in (Phase 3, slice 2f; decided
//! by Mwapsam 27 Dec 2026 and 1 Jan 2027), against real PostgreSQL with the
//! real roles: a held sale, Retail's or Transit's, may name the session its
//! app says it was made in, only one of its own till, and never changes it.
//! One whose session didn't check out names none and says so
//! (`made_by_unverified`), a reason an accepted sale keeps.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the databases
//! `scanpay_offline_sale_session_test` and
//! `scanpay_offline_sale_session_upgrade_test`.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

/// This slice's migration.
const MIGRATION: i64 = 20270103000000;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_offline_sale_session_test"))
        .await
        .clone()
}

/// A UUID v7 numbered `n` within organization number `o`; `n` 0 is the
/// organization itself.
fn id(o: u32, n: u32) -> String {
    format!("0193b3ad-{o:04x}-7000-8000-{n:012x}")
}
const TILL: u32 = 1;
const OTHER_TILL: u32 = 2;
const SESSION: u32 = 3;
const OTHER_SESSION: u32 = 4;
const TRIP: u32 = 5;
const SALE: u32 = 6;

/// As the API's role, in organization `o`.
async fn producer(options: &PgConnectOptions, o: u32) -> PgConnection {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_app; SET ROLE retail_producer",
    ))
    .await
    .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(id(o, 0))
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// Binds: $1 organization, $2 till, $3 session, $4 trip, $5 sale.
async fn run(
    conn: &mut PgConnection,
    o: u32,
    session: Option<String>,
    statement: &'static str,
) -> Result<(), sqlx::Error> {
    sqlx::query(statement)
        .bind(id(o, 0))
        .bind(id(o, TILL))
        .bind(session)
        .bind(id(o, TRIP))
        .bind(id(o, SALE))
        .execute(conn)
        .await
        .map(|_| ())
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// Organization `o` with two tills, a session on each, and a trip, as
/// superuser behind the triggers.
async fn seed(options: &PgConnectOptions, o: u32) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    let (org, route, trip) = (id(o, 0), id(o, 7), id(o, TRIP));
    let mut script = format!(
        "SET session_replication_role = replica; \
         INSERT INTO retail.transit_routes (id, organization_id, name, stop_count, status, \
           version, created_by_user_id, created_at) \
         VALUES ('{route}', '{org}', 'Lusaka - Kitwe', 2, 'active', 1, '{org}', now()); \
         INSERT INTO retail.transit_trips (id, organization_id, route_id, departs_at, seats, \
           status, version, created_by_user_id, created_at) \
         VALUES ('{trip}', '{org}', '{route}', '2099-01-01 08:00:00+00', 1, 'scheduled', 1, \
           '{org}', now());"
    );
    for (till, session, name) in [(TILL, SESSION, "T01"), (OTHER_TILL, OTHER_SESSION, "T02")] {
        let (till, session) = (id(o, till), id(o, session));
        script.push_str(&format!(
            "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, \
               next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ('{till}', '{org}', '{org}', '{name}', '{name}', 'active', 1, '{org}', \
               now(), 1); \
             INSERT INTO retail.till_sessions (id, organization_id, till_id, branch_ref, \
               device_ref, cashier_session_ref, opened_by_user_id, currency, float_minor, state, \
               opened_at, version) \
             VALUES ('{session}', '{org}', '{till}', '{org}', '{till}', '{till}', '{org}', \
               'ZMW', 0, 'open', now(), 1);"
        ));
    }
    conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(script)))
        .await
        .unwrap();
}

macro_rules! held {
    ($column:literal, $value:literal, $reason:literal) => {
        [
            concat!(
                "INSERT INTO retail.held_sales (organization_id, sale_id, device_ref, till_id, \
                   synced_by_user_id, cashier_session_ref, provisional_ref, made_at, held_at, \
                   reasons, currency, lines, payable_minor, cash_received_minor, change_minor",
                $column,
                ") SELECT $1::uuid, $5::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'P-T01-1', \
                   now(), now(), ARRAY['",
                $reason,
                "'], 'ZMW', '[{}]', 1500, 1500, 0",
                $value,
                " WHERE $3::text IS NOT DISTINCT FROM $3 AND $4::uuid IS NOT NULL"
            ),
            concat!(
                "INSERT INTO retail.transit_held_ticket_sales (organization_id, sale_id, \
                   trip_id, device_ref, till_id, synced_by_user_id, cashier_session_ref, \
                   provisional_ref, made_at, held_at, reasons, currency, tickets, payable_minor, \
                   cash_received_minor, change_minor",
                $column,
                ") SELECT $1::uuid, $5::uuid, $4::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, \
                   'P-T01-1', now(), now(), ARRAY['",
                $reason,
                "'], 'ZMW', '[{}]', 1500, 1500, 0",
                $value,
                " WHERE $3::text IS NOT DISTINCT FROM $3"
            ),
        ]
    };
}
/// A held sale of each product naming session $3.
const NAMED: [&str; 2] = held!(", till_session_ref", ", $3::uuid", "session_closed");
/// One whose session didn't check out, naming $3 (none, or wrongly one).
const UNVERIFIED: [&str; 2] = held!(", till_session_ref", ", $3::uuid", "made_by_unverified");
/// One from before this migration, or from an older API.
const OLDER: [&str; 2] = held!("", "", "session_closed");

#[tokio::test]
async fn v17_a_held_sale_names_a_session_of_its_own_till_only() {
    let options = options().await;
    for (n, statement) in NAMED.into_iter().enumerate() {
        let o = 1 + n as u32;
        seed(&options, o).await;
        seed(&options, 100 + o).await;
        let mut conn = producer(&options, o).await;
        for (what, session) in [
            ("another till's", id(o, OTHER_SESSION)),
            ("another organization's", id(100 + o, SESSION)),
            ("an unknown one", id(o, 99)),
        ] {
            let refused = run(&mut conn, o, Some(session), statement).await;
            assert_eq!(code(refused).as_deref(), Some("23503"), "{what}");
        }
        run(&mut conn, o, Some(id(o, SESSION)), statement)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn v17_an_unverified_maker_is_a_reason_and_names_no_session() {
    let options = options().await;
    for (n, statement) in UNVERIFIED.into_iter().enumerate() {
        let o = 11 + n as u32;
        seed(&options, o).await;
        let mut conn = producer(&options, o).await;
        let both = run(&mut conn, o, Some(id(o, SESSION)), statement).await;
        assert_eq!(code(both).as_deref(), Some("23514"));
        run(&mut conn, o, None, statement).await.unwrap();
    }
}

#[tokio::test]
async fn v17_the_session_named_never_changes() {
    let options = options().await;
    let change = [
        "UPDATE retail.held_sales SET till_session_ref = NULL",
        "UPDATE retail.transit_held_ticket_sales SET till_session_ref = NULL",
    ];
    for (n, statement) in NAMED.into_iter().enumerate() {
        let o = 21 + n as u32;
        seed(&options, o).await;
        let mut conn = producer(&options, o).await;
        run(&mut conn, o, Some(id(o, SESSION)), statement)
            .await
            .unwrap();
        let refused = sqlx::query(change[n]).execute(&mut conn).await;
        assert_eq!(code(refused).as_deref(), Some("42501"));
    }
}

/// An accepted sale keeps its reasons as flags.
#[tokio::test]
async fn v17_an_accepted_sale_keeps_the_new_reason_and_no_unknown_one() {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    let checks: Vec<(String, String)> = sqlx::query_as(
        "SELECT conrelid::regclass::text, pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE contype = 'c' AND pg_get_constraintdef(oid) LIKE '%session_closed%' \
         ORDER BY 1",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let tables: Vec<&str> = checks.iter().map(|(table, _)| table.as_str()).collect();
    assert_eq!(
        tables,
        [
            "retail.held_sales",
            "retail.offline_sales",
            "retail.transit_held_ticket_sales",
            "retail.transit_offline_ticket_sales",
        ],
        "one list of reasons a table"
    );
    for (table, check) in &checks {
        assert!(check.contains("'made_by_unverified'"), "{table}: {check}");
        let earlier: &[&str] = if table.contains("transit") {
            &[
                "too_old",
                "fare_changed",
                "trip_full",
                "seat_taken",
                "trip_departed",
                "trip_cancelled",
            ]
        } else {
            &[
                "too_old",
                "price_changed",
                "product_inactive",
                "stock_count_unclear",
            ]
        };
        for reason in earlier {
            assert!(check.contains(&format!("'{reason}'")), "{table}: {reason}");
        }
        assert_eq!(
            check.contains("'sale_exists'"),
            table.contains("held"),
            "{table}"
        );
    }
}

/// Sales already waiting stay as they are and can still be decided; an API
/// from before this migration still holds new ones.
#[tokio::test]
async fn v17_sales_already_waiting_are_kept_and_an_older_api_still_works() {
    let options =
        common::database_before("scanpay_offline_sale_session_upgrade_test", MIGRATION).await;
    for (n, statement) in OLDER.into_iter().enumerate() {
        let o = 1 + n as u32;
        seed(&options, o).await;
        seed(&options, 10 + o).await;
        run(&mut producer(&options, o).await, o, None, statement)
            .await
            .unwrap();
    }
    common::migrate_rest(&options).await.unwrap();
    for (n, statement) in OLDER.into_iter().enumerate() {
        let o = 11 + n as u32;
        run(&mut producer(&options, o).await, o, None, statement)
            .await
            .unwrap();
    }
    for (o, decide) in [
        (
            1,
            "UPDATE retail.held_sales SET status = 'rejected', resolved_by_user_id = $2::uuid, \
             resolved_at = now(), reject_reason = 'x', version = version + 1 \
             WHERE sale_id = $5::uuid AND till_session_ref IS NULL \
               AND $1::uuid IS NOT NULL AND $3::text IS NULL AND $4::uuid IS NOT NULL",
        ),
        (
            2,
            "UPDATE retail.transit_held_ticket_sales SET status = 'rejected', \
             resolved_by_user_id = $2::uuid, resolved_at = now(), reject_reason = 'x', \
             version = version + 1 \
             WHERE sale_id = $5::uuid AND till_session_ref IS NULL \
               AND $1::uuid IS NOT NULL AND $3::text IS NULL AND $4::uuid IS NOT NULL",
        ),
    ] {
        let mut conn = producer(&options, o).await;
        run(&mut conn, o, None, decide).await.unwrap();
        let waiting: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM retail.held_sales WHERE status = 'held') \
                  + (SELECT count(*) FROM retail.transit_held_ticket_sales WHERE status = 'held')",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(waiting, 0);
    }
}
