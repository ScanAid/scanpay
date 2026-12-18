//! shared's device tables (04 §8.0.2–8.0.4; R-06, decided 17 Dec 2026),
//! against real PostgreSQL with the real roles: `devices`,
//! `device_enrollment_codes`, `device_enrollment_failures` and the
//! `shared.enroll_device` lookup function. Its behaviour is tested in
//! `crates/domains/shared/tests/devices.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_device_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_device_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}
fn org(n: u32) -> String {
    id(0x0100_0000 + n)
}

async fn acting_as(role: &str, org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.organization_id', $2, false)",
    )
    .bind(role)
    .bind(org)
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

async fn producer(org: &str) -> PgConnection {
    acting_as("shared_producer", org).await
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// A code issued in `org`, as the producer: `n` makes its id and hash unique.
async fn issue(conn: &mut PgConnection, org: &str, n: u32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.device_enrollment_codes \
         (id, organization_id, till_ref, code_hash, issued_by_user_id, created_at, expires_at) \
         VALUES ($1::uuid, $2::uuid, $1::uuid, sha256($1::bytea), $1::uuid, clock_timestamp(), \
                 clock_timestamp() + interval '10 minutes')",
    )
    .bind(id(n))
    .bind(org)
    .execute(conn)
    .await
    .map(|_| ())
}

/// A device row as the enrollment function writes it, inserted as superuser.
async fn seed_device(org: &str, n: u32, public_key: &[u8]) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.devices \
         (id, organization_id, kind, till_ref, public_key, status, enrolled_by_user_id, \
          enrollment_code_id, enrolled_at, version) \
         VALUES ($1::uuid, $2::uuid, 'pos_terminal', $1::uuid, $3, 'active', $1::uuid, $1::uuid, \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(public_key)
    .execute(&mut superuser().await)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn the_device_tables_are_owned_by_scanpay_owner_and_force_row_level_security() {
    let tables: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text, c.relrowsecurity, \
                c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'shared' AND c.relkind = 'r' AND c.relname LIKE 'device%' ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        [
            "device_enrollment_codes",
            "device_enrollment_failures",
            "devices"
        ]
    );
    assert!(
        tables.iter().all(|t| t.1 == "scanpay_owner" && t.2 && t.3),
        "{tables:?}"
    );
}

#[tokio::test]
async fn shr_19_codes_and_devices_stay_in_their_organization() {
    let (a, b) = (org(1), org(2));
    issue(&mut producer(&a).await, &a, 1).await.unwrap();
    let elsewhere = issue(&mut producer(&a).await, &b, 2).await;
    assert_eq!(code(elsewhere).as_deref(), Some("42501"), "RLS check");
    seed_device(&a, 3, b"key-3").await.unwrap();

    let mut other = producer(&b).await;
    for sql in [
        "SELECT count(*) FROM shared.device_enrollment_codes",
        "SELECT count(*) FROM shared.devices",
    ] {
        let seen: i64 = sqlx::query_scalar(sql).fetch_one(&mut other).await.unwrap();
        assert_eq!(seen, 0, "{sql}: invisible to another organization");
    }
}

#[tokio::test]
async fn a_code_hash_and_a_public_key_are_each_used_once() {
    let o = org(3);
    issue(&mut producer(&o).await, &o, 4).await.unwrap();
    let same_hash = sqlx::query(
        "INSERT INTO shared.device_enrollment_codes \
         (id, organization_id, till_ref, code_hash, issued_by_user_id, created_at, expires_at) \
         VALUES ($1::uuid, $2::uuid, $1::uuid, sha256($3::uuid::text::bytea), $1::uuid, \
                 clock_timestamp(), clock_timestamp() + interval '10 minutes')",
    )
    .bind(id(5))
    .bind(&o)
    .bind(id(4))
    .execute(&mut producer(&o).await)
    .await;
    assert_eq!(code(same_hash).as_deref(), Some("23505"));

    seed_device(&o, 6, b"key-6").await.unwrap();
    let again = seed_device(&o, 7, b"key-6").await;
    assert_eq!(code(again).as_deref(), Some("23505"), "a key binds once");
}

#[tokio::test]
async fn the_producer_changes_only_a_devices_status_columns_and_never_deletes() {
    let o = org(4);
    seed_device(&o, 8, b"key-8").await.unwrap();
    let revoke = sqlx::query(
        "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
         revoked_by_user_id = id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(8))
    .execute(&mut producer(&o).await)
    .await;
    assert!(revoke.is_ok(), "{revoke:?}");
    for statement in [
        "UPDATE shared.devices SET public_key = 'x' WHERE id = $1::uuid",
        "UPDATE shared.devices SET till_ref = gen_random_uuid() WHERE id = $1::uuid",
        "UPDATE shared.devices SET organization_id = gen_random_uuid() WHERE id = $1::uuid",
        "DELETE FROM shared.devices WHERE id = $1::uuid",
        "UPDATE shared.device_enrollment_codes SET used_at = now() WHERE id = $1::uuid",
        "DELETE FROM shared.device_enrollment_codes WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(statement)
            .bind(id(8))
            .execute(&mut producer(&o).await)
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{statement}");
    }
}

#[tokio::test]
async fn a_revoked_device_stays_revoked() {
    let o = org(5);
    seed_device(&o, 9, b"key-9").await.unwrap();
    let mut conn = producer(&o).await;
    sqlx::query(
        "UPDATE shared.devices SET status = 'revoked', revoked_at = clock_timestamp(), \
         revoked_by_user_id = id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(9))
    .execute(&mut conn)
    .await
    .unwrap();
    let back =
        sqlx::query("UPDATE shared.devices SET status = 'active', version = 3 WHERE id = $1::uuid")
            .bind(id(9))
            .execute(&mut conn)
            .await;
    assert_eq!(code(back).as_deref(), Some("23514"));
}

#[tokio::test]
async fn only_the_enrollment_function_reaches_failures_and_only_shared_may_call_it() {
    let o = org(6);
    let direct = sqlx::query("SELECT count(*) FROM shared.device_enrollment_failures")
        .execute(&mut producer(&o).await)
        .await;
    assert_eq!(code(direct).as_deref(), Some("42501"));

    let (owner, definer): (String, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(proowner)::text, prosecdef FROM pg_proc \
         WHERE oid = 'shared.enroll_device(bytea, bytea, uuid, bytea, text)'::regprocedure",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((owner.as_str(), definer), ("shared_auth", true));
    for (role, allowed) in [
        ("shared_producer", true),
        ("retail_producer", false),
        ("scanpay_app", false),
        ("public", false),
    ] {
        let can: bool = sqlx::query_scalar(
            "SELECT has_function_privilege($1, \
             'shared.enroll_device(bytea, bytea, uuid, bytea, text)', 'EXECUTE')",
        )
        .bind(role)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
        assert_eq!(can, allowed, "{role}");
    }
}
