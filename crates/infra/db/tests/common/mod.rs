//! Setup shared by the database test files: a disposable database with the
//! ADR-017 roles bootstrapped and every migration applied as `scanpay_owner`.

use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, postgres::PgConnectOptions};

const BOOTSTRAP: &str = include_str!("../../../../../ops/postgres/bootstrap.sql");

fn admin_options() -> PgConnectOptions {
    let url = std::env::var("SCANPAY_TEST_ADMIN_URL").expect(
        "SCANPAY_TEST_ADMIN_URL must be a superuser URL for a disposable PostgreSQL 17 \
         (for example the local compose database); these tests need real PostgreSQL",
    );
    url.parse()
        .expect("SCANPAY_TEST_ADMIN_URL is not a valid PostgreSQL URL")
}

/// Recreates `database`, bootstraps the roles (cluster-wide, idempotent) and
/// applies the migrations as `scanpay_migrator` acting as `scanpay_owner`.
/// Returns superuser options for it. Each test file uses its own database.
pub async fn migrated_database(database: &'static str) -> PgConnectOptions {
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
    conn.close().await.unwrap();

    let test_db = admin.database(database);
    let mut conn = PgConnection::connect_with(&test_db).await.unwrap();
    conn.execute(sqlx::raw_sql(BOOTSTRAP)).await.unwrap();
    // As scanpay_migrator logs in: its role default is scanpay_owner.
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
    ))
    .await
    .unwrap();
    scanpay_db::MIGRATOR.run(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    test_db
}
