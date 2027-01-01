//! Setup shared by the database test files: a disposable database with the
//! ADR-017 roles bootstrapped and every migration applied as `scanpay_owner`.

use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, postgres::PgConnectOptions};

/// `SCANPAY_TEST_ADMIN_URL` from the environment (CI), else the workspace
/// `.env` (local runs from any shell).
pub fn admin_url() -> String {
    let dotenv = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../.env"));
    scanpay_tx::testing::admin_url_from(std::env::var("SCANPAY_TEST_ADMIN_URL").ok(), dotenv)
        .expect(
            "SCANPAY_TEST_ADMIN_URL must be a superuser URL for a disposable PostgreSQL 17 \
             (for example the local compose database), set in the environment or in the \
             workspace .env; these tests need real PostgreSQL",
        )
}

fn admin_options() -> PgConnectOptions {
    admin_url()
        .parse()
        .expect("SCANPAY_TEST_ADMIN_URL is not a valid PostgreSQL URL")
}

/// Recreates `database`, bootstraps the roles (cluster-wide, idempotent) and
/// applies the migrations as `scanpay_migrator` acting as `scanpay_owner`.
/// Returns superuser options for it. Each test file uses its own database.
#[allow(dead_code)]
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

    let test_db = admin.clone().database(database);
    let mut conn = PgConnection::connect_with(&test_db).await.unwrap();
    // Queued behind any other run of the cluster-wide role script.
    scanpay_tx::testing::bootstrap_roles(&admin, &mut conn)
        .await
        .unwrap();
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

/// Like [`migrated_database`] but stops after the last migration older than
/// `before`, so a test can put data into the old schema and then run the
/// rest ([`migrate_rest`]), as `migrate` does on a database that already
/// holds data.
#[allow(dead_code)]
pub async fn database_before(database: &'static str, before: i64) -> PgConnectOptions {
    let admin = admin_options();
    let mut conn = PgConnection::connect_with(&admin).await.unwrap();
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

    let test_db = admin.clone().database(database);
    let mut conn = PgConnection::connect_with(&test_db).await.unwrap();
    // Queued behind any other run of the cluster-wide role script.
    scanpay_tx::testing::bootstrap_roles(&admin, &mut conn)
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
    ))
    .await
    .unwrap();
    let last = scanpay_db::MIGRATOR
        .iter()
        .map(|m| m.version)
        .filter(|v| *v < before)
        .max()
        .unwrap();
    scanpay_db::MIGRATOR.run_to(last, &mut conn).await.unwrap();
    conn.close().await.unwrap();
    test_db
}

/// Applies the pending migrations up to `last`: for a test of what one
/// migration leaves alone, which a later one may change.
#[allow(dead_code)]
pub async fn migrate_to(options: &PgConnectOptions, last: i64) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
    ))
    .await
    .unwrap();
    scanpay_db::MIGRATOR.run_to(last, &mut conn).await.unwrap();
    conn.close().await.unwrap();
}

/// Applies every migration still pending, as `migrate` does.
#[allow(dead_code)]
pub async fn migrate_rest(options: &PgConnectOptions) -> Result<(), sqlx::migrate::MigrateError> {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
    ))
    .await
    .unwrap();
    let result = scanpay_db::MIGRATOR.run(&mut conn).await;
    conn.close().await.unwrap();
    result
}

/// Every table a shop uses (all of retail's but Restaurant's and Transit's):
/// its columns, constraints, own triggers, policies, grants and rows.
#[allow(dead_code)]
pub async fn shop_tables(conn: &mut PgConnection) -> Vec<(String, String)> {
    let mut tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, concat_ws(E'\\n', c.relacl::text, \
           (SELECT string_agg(concat_ws(' ', a.attname, format_type(a.atttypid, a.atttypmod), \
                     a.attnotnull, a.attacl::text, pg_get_expr(d.adbin, d.adrelid)), E'\\n' \
                     ORDER BY a.attnum) \
              FROM pg_attribute a LEFT JOIN pg_attrdef d \
                ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE a.attrelid = c.oid AND a.attnum > 0), \
           (SELECT string_agg(k.conname || ' ' || pg_get_constraintdef(k.oid), E'\\n' \
                     ORDER BY k.conname) FROM pg_constraint k WHERE k.conrelid = c.oid), \
           (SELECT string_agg(pg_get_triggerdef(t.oid) || md5(p.prosrc), E'\\n' ORDER BY t.tgname) \
              FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid \
             WHERE t.tgrelid = c.oid AND NOT t.tgisinternal), \
           (SELECT string_agg(l.polname || pg_get_expr(l.polqual, l.polrelid), E'\\n' \
                     ORDER BY l.polname) FROM pg_policy l WHERE l.polrelid = c.oid)) \
         FROM pg_class c \
         WHERE c.relnamespace = 'retail'::regnamespace AND c.relkind = 'r' \
           AND c.relname !~ '^(restaurant|transit)_' ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    for (name, shape) in &mut tables {
        let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT string_agg(t::text, E'\\n' ORDER BY t::text) FROM retail.{name} t"
        )))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        shape.push_str(&rows.unwrap_or_default());
    }
    tables
}
