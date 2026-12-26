//! ADR-017 gate tests (option B, accepted 17 Dec 2026), against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`: a superuser URL for a disposable cluster
//! (local compose or the CI service). The tests run `ops/postgres/bootstrap.sql`
//! (cluster-wide roles, idempotent), recreate the database
//! `scanpay_roles_test`, and apply the migrations as `scanpay_migrator`. Each
//! check then runs as the role under test via `SET SESSION AUTHORIZATION`, so
//! PostgreSQL applies that role's own privileges and memberships, and no role
//! passwords are needed.
//!
//! Tests that need domain tables (another schema refused with 42501,
//! append-only UPDATE and DELETE refused, contract views filtered by
//! organization) join with the first domain tables.

use sqlx::{
    Connection, Executor, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::OnceCell;

mod common;

const TEST_DATABASE: &str = "scanpay_roles_test";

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
const LOGIN_ROLES: [&str; 3] = ["scanpay_app", "scanpay_worker", "scanpay_migrator"];
const PLATFORM_ROLES: [&str; 3] = ["shared_auth", "shared_dispatcher", "shared_job_runner"];

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

/// Bootstraps the roles, recreates the test database and migrates it, once
/// per test run. Returns the superuser options for the test database.
async fn prepared() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database(TEST_DATABASE))
        .await
        .clone()
}

/// A connection to the test database acting as `role`.
async fn connect_as(role: &str) -> PgConnection {
    let mut conn = PgConnection::connect_with(&prepared().await).await.unwrap();
    conn.execute(sqlx::raw_sql(set_session(role)))
        .await
        .unwrap();
    conn
}

fn set_session(role: &str) -> &'static str {
    // Role names are fixed constants; a match keeps every SQL string static.
    match role {
        "scanpay_app" => "SET SESSION AUTHORIZATION scanpay_app",
        "scanpay_worker" => "SET SESSION AUTHORIZATION scanpay_worker",
        "scanpay_migrator" => "SET SESSION AUTHORIZATION scanpay_migrator",
        other => panic!("no session for {other}"),
    }
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&prepared().await).await.unwrap()
}

/// (can log in, superuser, bypasses RLS, create role, create db)
async fn attributes(conn: &mut PgConnection, role: &str) -> (bool, bool, bool, bool, bool) {
    sqlx::query_as(
        "SELECT rolcanlogin, rolsuper, rolbypassrls, rolcreaterole, rolcreatedb \
         FROM pg_roles WHERE rolname = $1",
    )
    .bind(role)
    .fetch_optional(&mut *conn)
    .await
    .unwrap()
    .unwrap_or_else(|| panic!("role {role} does not exist"))
}

/// (inherit, set) for a direct membership of `member` in `role`, if any.
async fn membership(conn: &mut PgConnection, role: &str, member: &str) -> Option<(bool, bool)> {
    sqlx::query_as(
        "SELECT m.inherit_option, m.set_option FROM pg_auth_members m \
         JOIN pg_roles r ON r.oid = m.roleid JOIN pg_roles u ON u.oid = m.member \
         WHERE r.rolname = $1 AND u.rolname = $2",
    )
    .bind(role)
    .bind(member)
    .fetch_optional(&mut *conn)
    .await
    .unwrap()
}

async fn schema_privilege(
    conn: &mut PgConnection,
    role: &str,
    schema: &str,
    privilege: &str,
) -> bool {
    sqlx::query_scalar("SELECT has_schema_privilege($1, $2, $3)")
        .bind(role)
        .bind(schema)
        .bind(privilege)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn adr017_login_roles_are_unprivileged() {
    let mut conn = superuser().await;
    for role in LOGIN_ROLES {
        assert_eq!(
            attributes(&mut conn, role).await,
            (true, false, false, false, false),
            "{role}: login, and no superuser, BYPASSRLS, CREATEROLE or CREATEDB"
        );
    }
}

#[tokio::test]
async fn adr017_owners_producers_contracts_and_platform_roles_cannot_log_in() {
    let mut conn = superuser().await;
    let mut roles = vec!["scanpay_owner".to_owned(), "scanpay_ledger".to_owned()];
    roles.extend(PLATFORM_ROLES.map(str::to_owned));
    for domain in DOMAINS {
        roles.push(format!("{domain}_producer"));
        roles.push(format!("{domain}_contract"));
    }
    for role in &roles {
        assert_eq!(
            attributes(&mut conn, role).await,
            (false, false, false, false, false),
            "{role}: NOLOGIN, and no superuser, BYPASSRLS, CREATEROLE or CREATEDB"
        );
    }
}

#[tokio::test]
async fn adr017_app_reaches_each_producer_only_by_set_role() {
    let mut conn = superuser().await;
    for domain in DOMAINS {
        assert_eq!(
            membership(&mut conn, &format!("{domain}_producer"), "scanpay_app").await,
            Some((false, true)),
            "scanpay_app → {domain}_producer must be INHERIT FALSE, SET TRUE"
        );
        assert_eq!(
            membership(&mut conn, &format!("{domain}_contract"), "scanpay_app").await,
            None
        );
    }
    for role in ["scanpay_owner", "scanpay_ledger"]
        .into_iter()
        .chain(PLATFORM_ROLES)
    {
        assert_eq!(
            membership(&mut conn, role, "scanpay_app").await,
            None,
            "{role}"
        );
    }
}

#[tokio::test]
async fn adr017_worker_reaches_producers_and_its_platform_roles_only_by_set_role() {
    let mut conn = superuser().await;
    for domain in DOMAINS {
        assert_eq!(
            membership(&mut conn, &format!("{domain}_producer"), "scanpay_worker").await,
            Some((false, true)),
            "{domain}_producer"
        );
    }
    for role in ["shared_dispatcher", "shared_job_runner"] {
        assert_eq!(
            membership(&mut conn, role, "scanpay_worker").await,
            Some((false, true)),
            "{role}"
        );
    }
    for role in ["scanpay_owner", "scanpay_ledger", "shared_auth"] {
        assert_eq!(
            membership(&mut conn, role, "scanpay_worker").await,
            None,
            "{role}"
        );
    }
}

/// A migration runs as `scanpay_owner` and hands each contract view to its
/// domain's contract role (ADR-017 option B; owner, 17 Dec 2026). The owner
/// can only SET ROLE to it; no runtime role reaches it.
#[tokio::test]
async fn adr017_owner_reaches_contract_roles_and_shared_auth_only_by_set_role() {
    let mut conn = superuser().await;
    for domain in DOMAINS {
        let contract = format!("{domain}_contract");
        assert_eq!(
            membership(&mut conn, &contract, "scanpay_owner").await,
            Some((false, true)),
            "scanpay_owner → {contract} must be INHERIT FALSE, SET TRUE"
        );
        for role in ["scanpay_app", "scanpay_worker"] {
            assert_eq!(
                membership(&mut conn, &contract, role).await,
                None,
                "{role} → {contract}"
            );
        }
    }
    // The same for shared_auth, which owns the authentication lookups (A2).
    assert_eq!(
        membership(&mut conn, "shared_auth", "scanpay_owner").await,
        Some((false, true)),
        "scanpay_owner → shared_auth must be INHERIT FALSE, SET TRUE"
    );
}

#[tokio::test]
async fn adr017_migrator_acts_as_owner_and_ledger() {
    let mut conn = superuser().await;
    for role in ["scanpay_owner", "scanpay_ledger"] {
        assert_eq!(
            membership(&mut conn, role, "scanpay_migrator").await,
            Some((true, true)),
            "{role}"
        );
    }
    let default_role: Option<String> = sqlx::query_scalar(
        "SELECT cfg FROM pg_db_role_setting s JOIN pg_roles r ON r.oid = s.setrole, \
         unnest(s.setconfig) cfg WHERE r.rolname = 'scanpay_migrator' AND s.setdatabase = 0 \
         AND cfg LIKE 'role=%'",
    )
    .fetch_optional(&mut conn)
    .await
    .unwrap();
    assert_eq!(default_role.as_deref(), Some("role=scanpay_owner"));
}

#[tokio::test]
async fn adr017_domain_schemas_are_owned_by_scanpay_owner() {
    let mut conn = superuser().await;
    for domain in DOMAINS {
        let owner: Option<String> = sqlx::query_scalar(
            "SELECT pg_get_userbyid(nspowner)::text FROM pg_namespace WHERE nspname = $1",
        )
        .bind(domain)
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert_eq!(owner.as_deref(), Some("scanpay_owner"), "schema {domain}");
    }
}

#[tokio::test]
async fn adr017_login_roles_alone_reach_no_domain_schema() {
    let mut conn = superuser().await;
    for role in LOGIN_ROLES.into_iter().filter(|r| *r != "scanpay_migrator") {
        for domain in DOMAINS {
            for privilege in ["USAGE", "CREATE"] {
                assert!(
                    !schema_privilege(&mut conn, role, domain, privilege).await,
                    "{role} has {privilege} on {domain} without SET ROLE"
                );
            }
        }
    }
}

#[tokio::test]
/// Every producer also uses `shared`, where it inserts its audit records and
/// outbox events and reads shared's contract views (04 §8.0.5–8.0.7; owner,
/// 17 Dec 2026). The readers of organization's `member_permissions_v1`
/// (Organization 0.4 §7, plus shared for authorization) use `organization`.
/// Table grants, not schema usage, limit what each can do there.
async fn adr017_each_producer_uses_its_own_schema_and_shared_and_creates_nothing() {
    const MEMBERSHIP_READERS: [&str; 7] = [
        "shared",
        "workflow",
        "payments",
        "commerce",
        "retail",
        "finance",
        "messaging",
    ];
    let mut conn = superuser().await;
    for producer_domain in DOMAINS {
        let producer = format!("{producer_domain}_producer");
        for domain in DOMAINS {
            assert_eq!(
                schema_privilege(&mut conn, &producer, domain, "USAGE").await,
                domain == producer_domain
                    || domain == "shared"
                    || (domain == "organization" && MEMBERSHIP_READERS.contains(&producer_domain))
                    // shared checks a till through retail.till_v1 (04 §8.0.3).
                    || (domain == "retail" && producer_domain == "shared")
                    // retail names a customer on a sale through commerce.customer_v1 (V24).
                    || (domain == "commerce" && producer_domain == "retail"),
                "{producer} USAGE on {domain}"
            );
            assert!(
                !schema_privilege(&mut conn, &producer, domain, "CREATE").await,
                "{producer} CREATE on {domain}"
            );
        }
    }
}

#[tokio::test]
async fn adr017_app_can_become_a_producer_but_not_an_owner_or_platform_role() {
    let mut conn = connect_as("scanpay_app").await;
    conn.execute(sqlx::raw_sql("SET ROLE retail_producer; RESET ROLE"))
        .await
        .unwrap();
    for statement in [
        "SET ROLE scanpay_owner",
        "SET ROLE scanpay_ledger",
        "SET ROLE shared_auth",
        "SET ROLE shared_dispatcher",
        "SET ROLE retail_contract",
    ] {
        let err = conn.execute(sqlx::raw_sql(statement)).await.unwrap_err();
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn adr017_runtime_roles_pass_the_schema_check() {
    for role in ["scanpay_app", "scanpay_worker"] {
        let statement = set_session(role);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                Box::pin(async move {
                    conn.execute(sqlx::raw_sql(statement)).await?;
                    Ok(())
                })
            })
            .connect_with(prepared().await)
            .await
            .unwrap();
        scanpay_db::check_schema(&pool)
            .await
            .unwrap_or_else(|e| panic!("{role}: {e}"));
        pool.close().await;
    }
}

/// A superuser or BYPASSRLS role is refused at connect, with no opt-in, in
/// every deployment including local (ADR-017 A6).
#[tokio::test]
async fn adr017_a_superuser_is_refused_at_connect() {
    let url = common::admin_url();
    let env =
        std::collections::HashMap::from([("DATABASE_URL", url.as_str()), ("SCANPAY_ENV", "local")]);
    let config = scanpay_config::DbConfig::from_env(&env).unwrap();
    let err = scanpay_db::connect(config).await.unwrap_err();
    assert!(matches!(err, scanpay_db::DbError::PrivilegedRole), "{err}");
}

/// A pool whose every connection acts as a role, as a binary's would.
async fn pool_as(statement: &'static str) -> sqlx::PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            Box::pin(async move {
                conn.execute(sqlx::raw_sql(statement)).await?;
                Ok(())
            })
        })
        .connect_with(prepared().await)
        .await
        .unwrap()
}

/// ADR-017: the API and worker refuse a login role that owns, or can act as
/// a role that owns, any schema or table. `scanpay_app` and `scanpay_worker`
/// reach only the producer roles, which own nothing.
#[tokio::test]
async fn adr017_runtime_roles_pass_the_ownership_check() {
    for role in ["scanpay_app", "scanpay_worker"] {
        let pool = pool_as(set_session(role)).await;
        scanpay_db::check_runtime_role(&pool)
            .await
            .unwrap_or_else(|e| panic!("{role}: {e}"));
        pool.close().await;
    }
}

/// The migrator's credentials given to the API or worker by mistake: as it
/// logs in (its default role is `scanpay_owner`) and without that default.
#[tokio::test]
async fn adr017_the_migrator_is_refused_as_a_runtime_role() {
    for statement in [
        "SET SESSION AUTHORIZATION scanpay_migrator; SET ROLE scanpay_owner",
        "SET SESSION AUTHORIZATION scanpay_migrator",
    ] {
        let pool = pool_as(statement).await;
        let err = scanpay_db::check_runtime_role(&pool).await.unwrap_err();
        assert!(
            matches!(err, scanpay_db::DbError::OwnerRole),
            "{statement}: {err}"
        );
        pool.close().await;
    }
}

/// The ownership check follows indirect memberships too, including ones
/// granted `INHERIT FALSE, SET FALSE`: a role two steps from `scanpay_owner`
/// is still refused. The two roles are test-only, and dropped afterwards.
#[tokio::test]
async fn adr017_an_indirect_owner_member_is_refused_as_a_runtime_role() {
    let mut admin = superuser().await;
    admin
        .execute(sqlx::raw_sql(
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'scanpay_test_middle') THEN \
                 CREATE ROLE scanpay_test_middle NOLOGIN; END IF; \
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'scanpay_test_indirect') THEN \
                 CREATE ROLE scanpay_test_indirect NOLOGIN; END IF; \
             END $$; \
             GRANT scanpay_owner TO scanpay_test_middle WITH INHERIT FALSE, SET FALSE; \
             GRANT scanpay_test_middle TO scanpay_test_indirect WITH INHERIT FALSE, SET FALSE",
        ))
        .await
        .unwrap();

    let pool = pool_as("SET SESSION AUTHORIZATION scanpay_test_indirect").await;
    let result = scanpay_db::check_runtime_role(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(
            "DROP ROLE scanpay_test_indirect; DROP ROLE scanpay_test_middle",
        ))
        .await
        .unwrap();
    assert!(
        matches!(result, Err(scanpay_db::DbError::OwnerRole)),
        "{result:?}"
    );
}

/// What the migration guard does and does not guarantee. It checks
/// `current_user`, so it refuses a superuser (or any role) that runs the
/// migrations as itself. It cannot stop a superuser who first runs
/// `SET ROLE scanpay_owner`: a superuser can become any role. That case is
/// covered by who holds superuser credentials, not by the migrations.
#[tokio::test]
async fn adr017_migrations_refuse_to_run_as_any_role_but_scanpay_owner() {
    let admin = prepared().await;
    let mut conn = PgConnection::connect_with(&admin).await.unwrap();
    conn.execute(sqlx::raw_sql(
        "DROP DATABASE IF EXISTS scanpay_guard_test WITH (FORCE)",
    ))
    .await
    .unwrap();
    conn.execute(sqlx::raw_sql("CREATE DATABASE scanpay_guard_test"))
        .await
        .unwrap();
    conn.close().await.unwrap();

    let mut conn = PgConnection::connect_with(&admin.clone().database("scanpay_guard_test"))
        .await
        .unwrap();
    let err = scanpay_db::MIGRATOR.run(&mut conn).await.unwrap_err();
    assert!(
        err.to_string().contains("current role is"),
        "a superuser running migrations as itself must hit the guard: {err}"
    );
    let schemas: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace WHERE nspname IN \
         ('shared','organization','workflow','messaging','commerce','payments','retail','finance','notifications','support')",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(schemas, 0, "no schema is created when the guard refuses");
    conn.close().await.unwrap();
}
