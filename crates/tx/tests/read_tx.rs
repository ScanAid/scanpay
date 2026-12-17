//! `ReadTx` against real PostgreSQL with the real roles (05 §4: TX-3, TX-4,
//! TX-5, TX-11).
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`: a superuser URL for a disposable cluster
//! (local compose or the CI service). The tests run
//! `ops/postgres/bootstrap.sql` (cluster-wide roles, idempotent), recreate the
//! database `scanpay_tx_test`, migrate it as `scanpay_owner`, and add one probe
//! table in the support schema with row-level security forced, the way every
//! domain table will have it. Handles then run as `scanpay_app` (through
//! `SET SESSION AUTHORIZATION`, so no role passwords are needed).

use scanpay_tx::{Authenticated, ReadTx, domain::Support};
use scanpay_types::OrganizationId;
use sqlx::{
    Connection, Executor, PgConnection, PgPool,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::OnceCell;
use uuid::Uuid;

const BOOTSTRAP: &str = include_str!("../../../ops/postgres/bootstrap.sql");
static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

const ORG_A: &str = "0193b3a0-0000-7000-8000-00000000000a";
const ORG_B: &str = "0193b3a0-0000-7000-8000-00000000000b";
const USER: &str = "0193b3a0-0000-7000-8000-0000000000c1";

const PROBE: &str = "
SET ROLE scanpay_owner;
CREATE TABLE support.tx_probe (organization_id uuid NOT NULL, note text NOT NULL);
ALTER TABLE support.tx_probe ENABLE ROW LEVEL SECURITY;
ALTER TABLE support.tx_probe FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant ON support.tx_probe TO support_producer
    USING (organization_id = current_setting('app.organization_id', true)::uuid)
    WITH CHECK (organization_id = current_setting('app.organization_id', true)::uuid);
GRANT SELECT, INSERT ON support.tx_probe TO support_producer;
RESET ROLE;
INSERT INTO support.tx_probe VALUES
    ('0193b3a0-0000-7000-8000-00000000000a', 'a1'),
    ('0193b3a0-0000-7000-8000-00000000000a', 'a2'),
    ('0193b3a0-0000-7000-8000-00000000000b', 'b1');
";

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn prepared() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| async {
            let admin: PgConnectOptions = std::env::var("SCANPAY_TEST_ADMIN_URL")
                .expect(
                    "SCANPAY_TEST_ADMIN_URL must be a superuser URL for a disposable \
                     PostgreSQL 17; these tests need real PostgreSQL",
                )
                .parse()
                .expect("SCANPAY_TEST_ADMIN_URL is not a valid PostgreSQL URL");
            let mut conn = PgConnection::connect_with(&admin).await.unwrap();
            conn.execute(sqlx::raw_sql(
                "DROP DATABASE IF EXISTS scanpay_tx_test WITH (FORCE)",
            ))
            .await
            .unwrap();
            conn.execute(sqlx::raw_sql("CREATE DATABASE scanpay_tx_test"))
                .await
                .unwrap();
            conn.close().await.unwrap();

            let test_db = admin.database("scanpay_tx_test");
            let mut conn = PgConnection::connect_with(&test_db).await.unwrap();
            conn.execute(sqlx::raw_sql(BOOTSTRAP)).await.unwrap();
            conn.execute(sqlx::raw_sql("SET ROLE scanpay_owner"))
                .await
                .unwrap();
            MIGRATOR.run(&mut conn).await.unwrap();
            conn.execute(sqlx::raw_sql("RESET ROLE")).await.unwrap();
            conn.execute(sqlx::raw_sql(PROBE)).await.unwrap();
            conn.close().await.unwrap();
            test_db
        })
        .await
        .clone()
}

/// A one-connection pool logged in as `scanpay_app`, so a test can see what a
/// pooled connection looks like after a handle ends.
async fn app_pool() -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
                    .await?;
                Ok(())
            })
        })
        .connect_with(prepared().await)
        .await
        .unwrap()
}

fn auth(org: &str) -> Authenticated {
    Authenticated::for_tests(
        org.parse::<OrganizationId>().unwrap(),
        USER.parse::<Uuid>().unwrap(),
    )
}

async fn scalar_text(tx: &mut ReadTx<Support>, sql: &'static str) -> String {
    tx.fetch_scalar(sqlx::query_scalar(sql)).await.unwrap()
}

#[tokio::test]
async fn read_tx_runs_as_the_domain_producer() {
    let pool = app_pool().await;
    let mut tx = ReadTx::<Support>::begin(&pool, &auth(ORG_A)).await.unwrap();
    assert_eq!(
        scalar_text(&mut tx, "SELECT current_user::text").await,
        "support_producer"
    );
    tx.finish().await.unwrap();
}

#[tokio::test]
async fn read_tx_sets_organization_user_and_timeout() {
    let pool = app_pool().await;
    let mut tx = ReadTx::<Support>::begin(&pool, &auth(ORG_A)).await.unwrap();
    assert_eq!(
        scalar_text(&mut tx, "SELECT current_setting('app.organization_id')").await,
        ORG_A
    );
    assert_eq!(
        scalar_text(&mut tx, "SELECT current_setting('app.user_id')").await,
        USER
    );
    assert_eq!(
        scalar_text(&mut tx, "SELECT current_setting('transaction_timeout')").await,
        "5s"
    );
    tx.finish().await.unwrap();
}

#[tokio::test]
async fn read_tx_sees_only_its_organizations_rows() {
    let pool = app_pool().await;
    for (org, expected) in [(ORG_A, 2_i64), (ORG_B, 1)] {
        let mut tx = ReadTx::<Support>::begin(&pool, &auth(org)).await.unwrap();
        let count: i64 = tx
            .fetch_scalar(sqlx::query_scalar("SELECT count(*) FROM support.tx_probe"))
            .await
            .unwrap();
        assert_eq!(count, expected, "rows visible to {org}");
        tx.finish().await.unwrap();
    }
}

#[tokio::test]
async fn shr_16_read_tx_cannot_write() {
    let pool = app_pool().await;
    let mut tx = ReadTx::<Support>::begin(&pool, &auth(ORG_A)).await.unwrap();
    let err = tx
        .fetch_scalar::<i32>(sqlx::query_scalar(
            "INSERT INTO support.tx_probe VALUES ('0193b3a0-0000-7000-8000-00000000000a', 'w') \
             RETURNING 1",
        ))
        .await
        .unwrap_err();
    let code = err.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("25006"), "{err}");
}

/// After a handle ends, by `finish` or by being dropped, the pooled
/// connection is back to the login role with no tenant context.
#[tokio::test]
async fn tx_05_role_and_context_reset_after_commit() {
    let pool = app_pool().await;
    let tx = ReadTx::<Support>::begin(&pool, &auth(ORG_A)).await.unwrap();
    tx.finish().await.unwrap();
    assert_reset(&pool).await;

    let tx = ReadTx::<Support>::begin(&pool, &auth(ORG_B)).await.unwrap();
    drop(tx);
    assert_reset(&pool).await;
}

async fn assert_reset(pool: &PgPool) {
    let (user, org, person): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT current_user::text, \
         nullif(current_setting('app.organization_id', true), ''), \
         nullif(current_setting('app.user_id', true), '')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((user.as_str(), org, person), ("scanpay_app", None, None));
}

/// The login role alone, without a handle, sees no domain table.
#[tokio::test]
async fn tx_02_login_role_alone_reads_nothing() {
    let pool = app_pool().await;
    let err = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM support.tx_probe")
        .fetch_one(&pool)
        .await
        .unwrap_err();
    let code = err.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("42501"), "{err}");
}
