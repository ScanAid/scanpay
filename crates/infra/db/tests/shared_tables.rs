//! The first shared-domain tables (04 §8.0.2, §8.0.5–8.0.7), against real
//! PostgreSQL with the real roles: `organizations`, `audit_records`,
//! `outbox_events` and the `organization_v1` contract view. These are also
//! ADR-017's gate tests that need tables: another schema refused, append-only
//! refused, `ALTER TABLE` refused, contract views filtered by organization.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_shared_test`. Each test seeds its own organizations, so the tests
//! can run in parallel against one database.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

const DOMAINS: [&str; 10] = [
    "shared",
    "organization",
    "workflow",
    "messaging",
    "commerce",
    "payments",
    "retail",
    "finance",
    "notifications",
    "support",
];

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_shared_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A test organization id, unique per `n`.
fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

/// Logs in as `login`, then acts as `role` with `org` as the tenant context,
/// as a transaction from `scanpay-tx` would.
async fn acting_as(login: &'static str, role: &str, org: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    let session = match login {
        "scanpay_app" => "SET SESSION AUTHORIZATION scanpay_app",
        "scanpay_worker" => "SET SESSION AUTHORIZATION scanpay_worker",
        other => panic!("no login {other}"),
    };
    conn.execute(sqlx::raw_sql(session)).await.unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(role)
        .execute(&mut conn)
        .await
        .unwrap();
    if let Some(org) = org {
        sqlx::query("SELECT set_config('app.organization_id', $1, false)")
            .bind(org)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn
}

async fn producer(domain: &str, org: Option<&str>) -> PgConnection {
    acting_as("scanpay_app", &format!("{domain}_producer"), org).await
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

async fn seed_organization(n: u32, status: &str) -> String {
    let org = id(n);
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Test Ltd', 'Test', $2, $1::uuid, clock_timestamp(), 1)",
    )
    .bind(&org)
    .bind(status)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    org
}

async fn insert_audit(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    producer: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.audit_records \
         (id, organization_id, producer, actor_kind, action, outcome, correlation_id, occurred_at) \
         VALUES ($1::uuid, $2::uuid, $3, 'user', 'test.action', 'succeeded', 'req-1', clock_timestamp())",
    )
    .bind(id(n))
    .bind(org)
    .bind(producer)
    .execute(conn)
    .await
}

async fn insert_event(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    producer: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.outbox_events \
         (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
          aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload) \
         VALUES ($1::uuid, 'test.happened', 1, $3, $2::uuid, 'test', $1::uuid, 1, \
                 clock_timestamp(), 'req-1', 'user', '{}'::jsonb)",
    )
    .bind(id(n))
    .bind(org)
    .bind(producer)
    .execute(conn)
    .await
}

#[tokio::test]
async fn shared_tables_are_owned_by_scanpay_owner_with_rls_forced() {
    let mut conn = superuser().await;
    for table in ["organizations", "audit_records", "outbox_events"] {
        let (owner, enabled, forced): (String, bool, bool) = sqlx::query_as(
            "SELECT pg_get_userbyid(c.relowner)::text, c.relrowsecurity, c.relforcerowsecurity \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'shared' AND c.relname = $1",
        )
        .bind(table)
        .fetch_one(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("shared.{table}: {e}"));
        assert_eq!(
            (owner.as_str(), enabled, forced),
            ("scanpay_owner", true, true),
            "shared.{table}"
        );
    }
    let view_owner: String = sqlx::query_scalar(
        "SELECT viewowner::text FROM pg_views WHERE schemaname = 'shared' AND viewname = 'organization_v1'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(view_owner, "shared_contract");
}

#[tokio::test]
async fn shr_01_no_tenant_context_reads_nothing() {
    seed_organization(1, "active").await;
    let mut conn = producer("shared", None).await;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.organizations")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(visible, 0);
}

#[tokio::test]
async fn shr_02_cross_tenant_read_denied() {
    let own = seed_organization(2, "active").await;
    let other = seed_organization(3, "active").await;
    let mut conn = producer("shared", Some(&own)).await;
    for (org, expected) in [(&own, 1_i64), (&other, 0)] {
        let visible: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shared.organizations WHERE id = $1::uuid")
                .bind(org)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(visible, expected, "organization {org}");
    }
}

#[tokio::test]
async fn shr_03_cross_tenant_write_denied() {
    let own = id(4);
    let other = seed_organization(5, "active").await;
    let mut conn = producer("shared", Some(&own)).await;
    let insert = |org: String| {
        sqlx::query(
            "INSERT INTO shared.organizations \
             (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
             VALUES ($1::uuid, 'New Ltd', 'New', 'active', $1::uuid, clock_timestamp(), 1)",
        )
        .bind(org)
    };
    assert_eq!(
        code(insert(id(6)).execute(&mut conn).await).as_deref(),
        Some("42501"),
        "insert for another organization"
    );
    insert(own.clone()).execute(&mut conn).await.unwrap();

    let updated =
        sqlx::query("UPDATE shared.organizations SET status = 'suspended' WHERE id = $1::uuid")
            .bind(&other)
            .execute(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        updated.rows_affected(),
        0,
        "another organization's row is invisible"
    );
}

#[tokio::test]
async fn organization_identity_cannot_change() {
    let org = seed_organization(7, "active").await;
    let mut conn = producer("shared", Some(&org)).await;
    // The names and TPIN became correctable by staff in 20261228000002
    // (slice R2); see `registration_tables.rs`. Identity never changes.
    for statement in [
        "UPDATE shared.organizations SET id = gen_random_uuid()",
        "UPDATE shared.organizations SET created_at = clock_timestamp()",
        "UPDATE shared.organizations SET created_by_user_id = gen_random_uuid()",
        "DELETE FROM shared.organizations",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn organization_status_moves_only_forward() {
    let org = seed_organization(8, "active").await;
    let mut conn = producer("shared", Some(&org)).await;
    let set = |status: &'static str| {
        sqlx::query("UPDATE shared.organizations SET status = $1 WHERE id = $2::uuid")
            .bind(status)
            .bind(org.clone())
    };
    set("suspended").execute(&mut conn).await.unwrap();
    assert_eq!(
        code(set("active").execute(&mut conn).await).as_deref(),
        Some("23514"),
        "no reinstatement until it has its own command"
    );
    set("closed").execute(&mut conn).await.unwrap();
    for status in ["active", "suspended"] {
        assert_eq!(
            code(set(status).execute(&mut conn).await).as_deref(),
            Some("23514"),
            "closed → {status}"
        );
    }

    let direct = seed_organization(9, "active").await;
    let mut conn = producer("shared", Some(&direct)).await;
    sqlx::query("UPDATE shared.organizations SET status = 'closed' WHERE id = $1::uuid")
        .bind(&direct)
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn shr_08_producer_cannot_write_another_schema() {
    let org = seed_organization(10, "active").await;
    let mut conn = producer("retail", Some(&org)).await;
    for statement in [
        "SELECT count(*) FROM shared.organizations",
        "UPDATE shared.organizations SET status = 'closed'",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn alter_table_refused_to_every_runtime_role() {
    let mut roles: Vec<(&'static str, String)> = DOMAINS
        .iter()
        .map(|d| ("scanpay_app", format!("{d}_producer")))
        .collect();
    roles.push(("scanpay_worker", "shared_dispatcher".to_owned()));
    for (login, role) in roles {
        let mut conn = acting_as(login, &role, None).await;
        for table in ["organizations", "audit_records", "outbox_events"] {
            let statement = match table {
                "organizations" => "ALTER TABLE shared.organizations DISABLE ROW LEVEL SECURITY",
                "audit_records" => "ALTER TABLE shared.audit_records DISABLE ROW LEVEL SECURITY",
                _ => "ALTER TABLE shared.outbox_events DISABLE ROW LEVEL SECURITY",
            };
            assert_eq!(
                code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
                Some("42501"),
                "{role}: {statement}"
            );
        }
    }
}

#[tokio::test]
async fn audit_and_outbox_take_inserts_only_for_own_producer_and_organization() {
    let own = id(11);
    let other = id(12);
    let mut conn = producer("retail", Some(&own)).await;

    insert_audit(&mut conn, 100, &own, "retail").await.unwrap();
    insert_event(&mut conn, 200, &own, "retail").await.unwrap();

    for (n, org, as_producer) in [(101, &other, "retail"), (102, &own, "finance")] {
        assert_eq!(
            code(insert_audit(&mut conn, n, org, as_producer).await).as_deref(),
            Some("42501"),
            "audit for {org} as {as_producer}"
        );
        assert_eq!(
            code(insert_event(&mut conn, n + 100, org, as_producer).await).as_deref(),
            Some("42501"),
            "event for {org} as {as_producer}"
        );
    }

    assert_eq!(
        code(
            sqlx::query(
                "INSERT INTO shared.outbox_events \
                 (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
                  aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload, \
                  published_at) \
                 VALUES ($1::uuid, 'test.happened', 1, 'retail', $2::uuid, 'test', $1::uuid, 1, \
                         clock_timestamp(), 'req-1', 'user', '{}'::jsonb, clock_timestamp())",
            )
            .bind(id(203))
            .bind(&own)
            .execute(&mut conn)
            .await
        )
        .as_deref(),
        Some("42501"),
        "a producer can't set delivery columns"
    );
}

#[tokio::test]
async fn shr_09_producer_cannot_read_update_or_delete_audit_or_outbox() {
    let org = id(13);
    let mut conn = producer("retail", Some(&org)).await;
    for statement in [
        "SELECT count(*) FROM shared.audit_records",
        "UPDATE shared.audit_records SET reason = 'x'",
        "DELETE FROM shared.audit_records",
        "SELECT count(*) FROM shared.outbox_events",
        "UPDATE shared.outbox_events SET payload = '{}'::jsonb",
        "DELETE FROM shared.outbox_events",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn dispatcher_sees_every_organization_and_updates_delivery_columns_only() {
    let mut admin = superuser().await;
    for (n, org) in [(300, id(14)), (301, id(15))] {
        insert_event(&mut admin, n, &org, "retail").await.unwrap();
    }
    let mut conn = acting_as("scanpay_worker", "shared_dispatcher", None).await;
    let visible: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.outbox_events WHERE event_id IN ($1::uuid, $2::uuid)",
    )
    .bind(id(300))
    .bind(id(301))
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        visible, 2,
        "the dispatcher reads across organizations (ADR-017 A3)"
    );

    let updated = sqlx::query(
        "UPDATE shared.outbox_events SET published_at = clock_timestamp(), attempts = attempts + 1, \
         last_error = NULL, dead_lettered_at = NULL, next_attempt_at = clock_timestamp() \
         WHERE event_id = $1::uuid",
    )
    .bind(id(300))
    .execute(&mut conn)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);

    for statement in [
        "UPDATE shared.outbox_events SET payload = '{}'::jsonb",
        "UPDATE shared.outbox_events SET organization_id = NULL",
        "DELETE FROM shared.outbox_events",
        "SELECT count(*) FROM shared.audit_records",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn only_the_dispatcher_schedules_the_next_attempt() {
    let org = id(18);
    let mut conn = producer("retail", Some(&org)).await;
    let result = conn
        .execute(
            sqlx::query(
                "INSERT INTO shared.outbox_events \
                 (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
                  aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload, \
                  next_attempt_at) \
                 VALUES ($1::uuid, 'test.happened', 1, 'retail', $2::uuid, 'test', $2::uuid, 1, \
                         clock_timestamp(), 'req-1', 'user', '{}', clock_timestamp())",
            )
            .bind(id(302))
            .bind(&org),
        )
        .await;
    assert_eq!(code(result).as_deref(), Some("42501"), "a producer sets it");

    insert_event(&mut superuser().await, 303, &org, "retail")
        .await
        .unwrap();
    let due: bool = sqlx::query_scalar(
        "SELECT next_attempt_at IS NULL FROM shared.outbox_events WHERE event_id = $1::uuid",
    )
    .bind(id(303))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert!(due, "a new event is due at once");
}

#[tokio::test]
async fn organization_v1_shows_only_the_sessions_organization() {
    let own = seed_organization(16, "active").await;
    let other = seed_organization(17, "active").await;
    for domain in DOMAINS {
        let mut conn = producer(domain, Some(&own)).await;
        let visible: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM shared.organization_v1 WHERE id IN ($1::uuid, $2::uuid)",
        )
        .bind(&own)
        .bind(&other)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(visible, std::slice::from_ref(&own), "{domain}_producer");
    }

    let mut conn = producer("retail", None).await;
    let without_context: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.organization_v1")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(without_context, 0);
    assert_eq!(
        code(
            conn.execute(sqlx::raw_sql(
                "UPDATE shared.organization_v1 SET status = 'closed'"
            ))
            .await
        )
        .as_deref(),
        Some("42501")
    );
}
