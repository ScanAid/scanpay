//! Migrations on a database that already holds data (U6, 24 Dec 2026): the
//! test databases are migrated empty, so a backfill is only proved here. The
//! schema is built up to just before U6's first migration, organizations,
//! tills, till sessions (open and closed) and report totals are put in, and
//! the rest is applied as `migrate` would. Needs `SCANPAY_TEST_ADMIN_URL`;
//! uses `scanpay_upgrade_test`.

use sqlx::{Connection, PgConnection};

mod common;

/// U6's first migration (`branch.manage`).
const BEFORE_U6: i64 = 20_261_223_000_001;

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

#[tokio::test]
async fn u6_migrations_backfill_a_database_that_already_holds_data() {
    let options = common::database_before("scanpay_upgrade_test", BEFORE_U6).await;
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    let (org, other) = (id(9_500), id(9_501));
    for o in [&org, &other] {
        sqlx::query(
            "INSERT INTO shared.organizations \
             (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
             VALUES ($1::uuid, 'Test Ltd', 'Test', 'active', $1::uuid, clock_timestamp(), 1)",
        )
        .bind(o)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    // One till with an open session, one with a closed session, one with none.
    for (till, code) in [(9_510_u32, "T1"), (9_511, "T2"), (9_512, "T3")] {
        sqlx::query(
            "INSERT INTO retail.tills (id, organization_id, code, name, status, \
             next_receipt_seq, created_by_user_id, created_at, version) \
             VALUES ($1::uuid, $2::uuid, $3, 'Till', 'active', 1, $2::uuid, clock_timestamp(), 1)",
        )
        .bind(id(till))
        .bind(&org)
        .bind(code)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    for (session, till) in [(9_520_u32, 9_510_u32), (9_521, 9_511)] {
        sqlx::query(
            "INSERT INTO retail.till_sessions \
             (id, organization_id, till_id, device_ref, cashier_session_ref, opened_by_user_id, \
              currency, float_minor, state, opened_at, version) \
             VALUES ($1::uuid, $2::uuid, $3::uuid, $1::uuid, $1::uuid, $1::uuid, 'ZMW', 5000, \
                     'open', clock_timestamp(), 1)",
        )
        .bind(id(session))
        .bind(&org)
        .bind(id(till))
        .execute(&mut conn)
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 5000, \
         counted_cash_minor = 5000, variance_minor = 0, closed_at = clock_timestamp(), \
         closed_by_user_id = organization_id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(9_521))
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retail.daily_member_totals \
         (organization_id, day, currency, user_ref, sales_count, sales_minor) \
         VALUES ($1::uuid, '2026-12-01', 'ZMW', $1::uuid, 1, 100)",
    )
    .bind(&org)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();

    common::migrate_rest(&options)
        .await
        .expect("the U6 migrations apply on a database that holds data");

    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    let defaults: Vec<(String, String)> = sqlx::query_as(
        "SELECT organization_id::text, id::text FROM shared.branches WHERE is_default \
         ORDER BY organization_id",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        defaults.len(),
        2,
        "every existing organization has a default branch"
    );
    let main = &defaults.iter().find(|(o, _)| *o == org).unwrap().1;

    let tills: Vec<String> =
        sqlx::query_scalar("SELECT branch_ref::text FROM retail.tills ORDER BY code")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        tills,
        [main.clone(), main.clone(), main.clone()],
        "every till is in its default branch"
    );
    let sessions: Vec<(String, String)> =
        sqlx::query_as("SELECT state, branch_ref::text FROM retail.till_sessions ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        sessions,
        [
            ("open".to_owned(), main.clone()),
            ("closed".to_owned(), main.clone())
        ],
        "open and closed sessions both took their till's branch, and stayed what they were"
    );
    let totals: Vec<(String, i64)> =
        sqlx::query_as("SELECT branch_ref::text, sales_minor FROM retail.daily_member_totals")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(totals, [(main.clone(), 100)]);

    // The session transition trigger and forced row-level security are back.
    let trigger: String = sqlx::query_scalar(
        "SELECT tgenabled::text FROM pg_trigger WHERE tgname = 'transition' \
         AND tgrelid = 'retail.till_sessions'::regclass",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(trigger, "O");
    let forced: Vec<(String, bool)> = sqlx::query_as(
        "SELECT relname::text, relforcerowsecurity FROM pg_class \
         WHERE oid IN ('shared.organizations'::regclass, 'shared.branches'::regclass, \
                       'retail.tills'::regclass, 'retail.till_sessions'::regclass, \
                       'retail.daily_member_totals'::regclass)",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(forced.len(), 5);
    assert!(forced.iter().all(|(_, f)| *f), "{forced:?}");
}
