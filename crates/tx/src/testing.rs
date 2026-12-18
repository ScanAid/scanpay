//! Test support, behind the `test-support` feature, which only tests enable.
//!
//! It lives here because only this crate may set roles and session
//! authorization (TX-1; `tests/boundaries.rs` checks every domain crate,
//! tests included). Needs `SCANPAY_TEST_ADMIN_URL`: a superuser URL for a
//! disposable PostgreSQL 17 cluster, from the environment (CI) or else the
//! workspace `.env` (local runs from any shell).

use sqlx::{
    AssertSqlSafe, Connection, Executor, PgConnection, PgPool,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::path::Path;

use uuid::Uuid;

use crate::AccessToken;

const BOOTSTRAP: &str = include_str!("../../../ops/postgres/bootstrap.sql");
static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

const ADMIN_URL: &str = "SCANPAY_TEST_ADMIN_URL";

/// The advisory-lock key that serializes runs of the role script.
const BOOTSTRAP_LOCK: i64 = 0x5343_414e_5041_5901;

/// `SCANPAY_TEST_ADMIN_URL`: `from_env` if set, else the value in `dotenv`.
/// The file is only read, never loaded into the process environment.
pub fn admin_url_from(from_env: Option<String>, dotenv: &Path) -> Option<String> {
    from_env.or_else(|| {
        dotenvy::from_path_iter(dotenv)
            .ok()?
            .filter_map(Result::ok)
            .find_map(|(key, value)| (key == ADMIN_URL).then_some(value))
    })
}

/// Superuser options from `SCANPAY_TEST_ADMIN_URL` ([`admin_url_from`]).
pub fn admin_options() -> PgConnectOptions {
    let dotenv = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.env"));
    admin_url_from(std::env::var(ADMIN_URL).ok(), dotenv)
        .expect(
            "SCANPAY_TEST_ADMIN_URL must be a superuser URL for a disposable PostgreSQL 17, \
             set in the environment or in the workspace .env; these tests need real PostgreSQL",
        )
        .parse()
        .expect("SCANPAY_TEST_ADMIN_URL is not a valid PostgreSQL URL")
}

/// Recreates `database`, bootstraps the roles (cluster-wide, idempotent) and
/// applies every migration as `scanpay_migrator` acting as `scanpay_owner`.
/// Returns superuser options for it. Give each test file its own database.
pub async fn database(database: &'static str) -> PgConnectOptions {
    let admin = admin_options();
    let mut conn = PgConnection::connect_with(&admin).await.unwrap();
    // The name is a constant from the test file, never input.
    conn.execute(sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database} WITH (FORCE)"
    ))))
    .await
    .unwrap();
    conn.execute(sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE DATABASE {database}"
    ))))
    .await
    .unwrap();

    // The role script is cluster-wide: two runs at once fail with "tuple
    // concurrently updated". An advisory lock in the admin database queues
    // every preparation, in this process or another; closing the admin
    // connection releases it.
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(BOOTSTRAP_LOCK)
        .execute(&mut conn)
        .await
        .unwrap();
    let test_db = admin.database(database);
    let mut test_conn = PgConnection::connect_with(&test_db).await.unwrap();
    test_conn.execute(sqlx::raw_sql(BOOTSTRAP)).await.unwrap();
    conn.close().await.unwrap();
    let mut conn = test_conn;
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
    ))
    .await
    .unwrap();
    MIGRATOR.run(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    test_db
}

/// A pool whose connections log in as `scanpay_app`, as the API's do.
pub async fn app_pool(options: &PgConnectOptions, max_connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .after_connect(|conn, _| {
            Box::pin(async move {
                conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
                    .await?;
                Ok(())
            })
        })
        .connect_with(options.clone())
        .await
        .unwrap()
}

/// A pool whose connections log in as `scanpay_worker`, as the worker's do.
pub async fn worker_pool(options: &PgConnectOptions, max_connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .after_connect(|conn, _| {
            Box::pin(async move {
                conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_worker"))
                    .await?;
                Ok(())
            })
        })
        .connect_with(options.clone())
        .await
        .unwrap()
}

/// A user as sign-in leaves one: `active`, a verified phone, an app key and
/// one live session with no organization.
pub struct SeededUser {
    pub user_id: Uuid,
    pub session_id: Uuid,
    pub token: AccessToken,
    /// The `Authorization` header value for HTTP tests: `Bearer <token>`.
    pub bearer: String,
}

/// Seeds a user as superuser. `n` makes the phone number unique: give each
/// test its own.
pub async fn seed_user(options: &PgConnectOptions, n: u32) -> SeededUser {
    let (user_id, session_id) = (Uuid::now_v7(), Uuid::now_v7());
    let text = format!("test-token-{}", Uuid::now_v7().simple());
    let token: AccessToken = text.parse().unwrap();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "WITH u AS (INSERT INTO shared.users (id, display_name, status, created_at, version) \
                    VALUES ($1, 'Test User', 'active', clock_timestamp(), 1) RETURNING id), \
              i AS (INSERT INTO shared.user_identifiers \
                    (user_id, kind, value_e164, verified_at, created_at) \
                    SELECT id, 'phone', $2, clock_timestamp(), clock_timestamp() FROM u), \
              c AS (INSERT INTO shared.user_credentials (id, user_id, kind, public_key, created_at) \
                    SELECT id, id, 'device_key', '\\x01'::bytea, clock_timestamp() FROM u \
                    RETURNING id, user_id) \
         INSERT INTO shared.user_sessions \
             (id, user_id, device_credential_id, organization_id, access_token_hash, \
              access_expires_at, refresh_token_hash, family_id, expires_at, created_at) \
         SELECT $3, user_id, id, NULL, $4, clock_timestamp() + interval '15 minutes', \
                sha256($4), $3, clock_timestamp() + interval '30 days', clock_timestamp() FROM c",
    )
    .bind(user_id)
    .bind(format!("+2609700{n:05}"))
    .bind(session_id)
    .bind(token.hash().as_slice())
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    SeededUser {
        user_id,
        session_id,
        token,
        bearer: format!("Bearer {text}"),
    }
}
