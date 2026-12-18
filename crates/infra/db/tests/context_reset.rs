//! A missing context matches nothing and never raises (05 §4 TX-5).
//!
//! On a pooled connection that once had a `SET LOCAL app.*` setting, the
//! setting reads as '' after the transaction, not NULL, and `''::uuid`
//! raises `22P02`. Every policy and view must read the settings through
//! `nullif(…, '')` so that such a query returns no rows and a write is
//! refused by row-level security (`42501`), not by a cast error.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses
//! `scanpay_context_reset_test`.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_context_reset_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// As `scanpay_app` acting as `<domain>_producer`, after a transaction that
/// set both settings locally, so both now read as ''.
async fn after_a_reset(domain: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql(
        "BEGIN; \
         SELECT set_config('app.organization_id', '0193b3a0-0000-7000-8000-000000000001', true), \
                set_config('app.user_id', '0193b3a0-0000-7000-8000-000000000002', true); \
         COMMIT",
    ))
    .await
    .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(format!("{domain}_producer"))
        .execute(&mut conn)
        .await
        .unwrap();
    let (org, user): (String, String) = sqlx::query_as(
        "SELECT current_setting('app.organization_id', true), current_setting('app.user_id', true)",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        (org.as_str(), user.as_str()),
        ("", ""),
        "the settings read as ''"
    );
    conn
}

#[tokio::test]
async fn every_policy_and_view_reads_settings_through_nullif() {
    let mut conn = superuser().await;
    let unguarded: Vec<String> = sqlx::query_scalar(
        "WITH texts AS ( \
             SELECT format('policy %s.%s %s', schemaname, tablename, policyname) AS object, \
                    coalesce(qual, '') || ' ' || coalesce(with_check, '') AS body \
             FROM pg_policies \
             UNION ALL \
             SELECT format('view %s.%s', schemaname, viewname), definition FROM pg_views \
             WHERE schemaname NOT IN ('pg_catalog', 'information_schema')) \
         SELECT object FROM texts \
         WHERE (length(body) - length(replace(lower(body), 'current_setting(', ''))) \
            <> (length(body) - length(replace(lower(body), 'nullif(current_setting(', ''))) \
               * length('current_setting(') / length('nullif(current_setting(') \
         ORDER BY object",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert!(
        unguarded.is_empty(),
        "settings read without nullif:\n{}",
        unguarded.join("\n")
    );
}

#[tokio::test]
async fn reads_after_a_reset_return_no_rows_without_an_error() {
    let mut conn = after_a_reset("shared").await;
    for sql in [
        "SELECT count(*) FROM shared.organizations",
        "SELECT count(*) FROM shared.organization_v1",
        "SELECT count(*) FROM shared.users",
        "SELECT count(*) FROM shared.user_identifiers",
        "SELECT count(*) FROM shared.user_credentials",
        "SELECT count(*) FROM shared.user_sessions",
        "SELECT count(*) FROM shared.command_keys",
    ] {
        let rows: Result<i64, _> = sqlx::query_scalar(sql).fetch_one(&mut conn).await;
        assert_eq!(rows.map_err(|e| e.to_string()), Ok(0), "{sql}");
    }

    let mut organization = after_a_reset("organization").await;
    for sql in [
        "SELECT count(*) FROM organization.memberships",
        "SELECT count(*) FROM organization.membership_transitions",
        "SELECT count(*) FROM organization.org_access_heads",
        "SELECT count(*) FROM organization.command_keys",
    ] {
        let rows: Result<i64, _> = sqlx::query_scalar(sql).fetch_one(&mut organization).await;
        assert_eq!(rows.map_err(|e| e.to_string()), Ok(0), "{sql}");
    }
    let mut reader = after_a_reset("retail").await;
    let rows: Result<i64, _> =
        sqlx::query_scalar("SELECT count(*) FROM organization.member_permissions_v1")
            .fetch_one(&mut reader)
            .await;
    assert_eq!(
        rows.map_err(|e| e.to_string()),
        Ok(0),
        "member_permissions_v1"
    );

    let mut retail = after_a_reset("retail").await;
    let rows: Result<i64, _> = sqlx::query_scalar("SELECT count(*) FROM shared.organization_v1")
        .fetch_one(&mut retail)
        .await;
    assert_eq!(
        rows.map_err(|e| e.to_string()),
        Ok(0),
        "another domain's view read"
    );
}

#[tokio::test]
async fn writes_after_a_reset_are_refused_by_row_level_security() {
    let mut conn = after_a_reset("retail").await;
    for sql in [
        "INSERT INTO shared.audit_records \
         (id, organization_id, producer, actor_kind, action, outcome, correlation_id, occurred_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), 'retail', 'user', 'x', 'succeeded', 'r', \
                 clock_timestamp())",
        "INSERT INTO shared.outbox_events \
         (event_id, event_type, event_version, producer, organization_id, aggregate_type, \
          aggregate_id, aggregate_version, occurred_at, correlation_id, actor_kind, payload) \
         VALUES (gen_random_uuid(), 'x', 1, 'retail', gen_random_uuid(), 'x', gen_random_uuid(), 1, \
                 clock_timestamp(), 'r', 'user', '{}')",
    ] {
        let err = conn.execute(sqlx::raw_sql(sql)).await.unwrap_err();
        let code = err.as_database_error().and_then(|e| e.code());
        assert_eq!(code.as_deref(), Some("42501"), "{sql}: {err}");
    }
}

#[tokio::test]
async fn organization_v1_keeps_its_owner_barrier_and_grants_after_the_replace() {
    let mut conn = superuser().await;
    let (owner, options): (String, Vec<String>) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner)::text, coalesce(reloptions, '{}') \
         FROM pg_class WHERE oid = 'shared.organization_v1'::regclass",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(owner, "shared_contract");
    assert!(
        options.contains(&"security_barrier=true".to_owned()),
        "{options:?}"
    );
    let readers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_roles \
         WHERE rolname LIKE '%\\_producer' \
           AND has_table_privilege(rolname, 'shared.organization_v1', 'SELECT')",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(readers, 10, "every producer still reads the view");
}
