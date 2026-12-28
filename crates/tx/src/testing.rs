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

use scanpay_types::{IdempotencyKey, OrganizationId, Product};
use uuid::Uuid;

use crate::{AccessToken, SignedIn};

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

/// Runs the role script (`ops/postgres/bootstrap.sql`) on `target`, one run at
/// a time. The script is cluster-wide, so two runs at once, in this process or
/// another (a second `cargo test`), fail with "tuple concurrently updated".
/// An advisory lock queues them. Advisory locks belong to one database, so it
/// is taken on a connection to the admin database (`admin`'s own), never on
/// `target`; closing that connection releases it, even if the script fails.
pub async fn bootstrap_roles(
    admin: &PgConnectOptions,
    target: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    let mut lock = PgConnection::connect_with(admin).await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(BOOTSTRAP_LOCK)
        .execute(&mut lock)
        .await?;
    let outcome = target.execute(sqlx::raw_sql(BOOTSTRAP)).await.map(|_| ());
    lock.close().await?;
    outcome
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

    conn.close().await.unwrap();
    let test_db = admin.clone().database(database);
    let mut conn = PgConnection::connect_with(&test_db).await.unwrap();
    bootstrap_roles(&admin, &mut conn).await.unwrap();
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
    .bind(seeded_phone(n))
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

/// Gives `user_id` an active ScanPay staff grant for `scope`
/// (`register_business` or `manage_owners`), as the staff-grants runbook
/// does, as superuser.
pub async fn seed_staff_grant(options: &PgConnectOptions, user_id: Uuid, scope: &str) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.staff_grants (id, user_id, scope, granted_at) \
         VALUES ($1, $2, $3, clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(scope)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
}

/// The phone number `seed_user(options, n)` gives its user.
pub fn seeded_phone(n: u32) -> String {
    format!("+2609700{n:05}")
}

/// Seeds a pending Cashier invitation to `phone` from an organization of its
/// own, as superuser, so a number nobody has registered may sign in and
/// become a user (closed sign-up, slice 1a). Returns the organization.
pub async fn seed_invitation(options: &PgConnectOptions, phone: &str) -> Uuid {
    let organization_id = Uuid::now_v7();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO organization.invitations \
         (id, organization_id, organization_name, phone_e164, role_code, status, \
          invited_by_user_id, created_at, expires_at, version) \
         VALUES ($1, $2, 'Test Shop', $3, 'cashier', 'pending', $4, clock_timestamp(), \
                 clock_timestamp() + interval '7 days', 1)",
    )
    .bind(Uuid::now_v7())
    .bind(organization_id)
    .bind(phone)
    .bind(Uuid::now_v7())
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    organization_id
}

/// Seeds an organization founded by `founder`, with the founder as its active
/// Owner and running Retail, as superuser. `status` is the organization's:
/// `active`, `suspended` or `closed`.
pub async fn seed_organization(
    options: &PgConnectOptions,
    founder: Uuid,
    status: &str,
) -> OrganizationId {
    let id = OrganizationId::try_from(Uuid::now_v7()).expect("a new id is never nil");
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, status, created_by_user_id, created_at, version) \
         VALUES ($1, 'Test Organization Ltd', 'active', $2, clock_timestamp(), 1)",
    )
    .bind(id.as_uuid())
    .bind(founder)
    .execute(&mut conn)
    .await
    .unwrap();
    add_member(&mut conn, id, founder, "owner", true, "active").await;
    // As the founding command does (POS-26); `seed_product` replaces it.
    sqlx::query(
        "INSERT INTO organization.business_settings (organization_id, product, set_at) \
         VALUES ($1, 'retail', clock_timestamp())",
    )
    .bind(id.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
    if status != "active" {
        sqlx::query("UPDATE shared.organizations SET status = $2, version = 2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(status)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn.close().await.unwrap();
    id
}

/// Makes a seeded organization run `product` instead of Retail (POS-26), as
/// superuser. A stored product is final, even to its owner role, so this
/// bypasses that trigger for its own transaction only: tests alone do this.
pub async fn seed_product(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    product: Product,
) {
    replace_product(options, organization_id, Some(product)).await;
}

/// Removes a seeded organization's product, as superuser, to test that a
/// product check fails closed when no setting exists.
pub async fn clear_product(options: &PgConnectOptions, organization_id: OrganizationId) {
    replace_product(options, organization_id, None).await;
}

async fn replace_product(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    product: Option<Product>,
) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM organization.business_settings WHERE organization_id = $1")
        .bind(organization_id.as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    if let Some(product) = product {
        sqlx::query(
            "INSERT INTO organization.business_settings (organization_id, product, set_at) \
             VALUES ($1, $2, clock_timestamp())",
        )
        .bind(organization_id.as_uuid())
        .bind(product.as_str())
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    conn.close().await.unwrap();
}

/// Adds a member to a seeded organization, as superuser, with its history:
/// `status` is `active` or `suspended`.
pub async fn seed_member(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    user_id: Uuid,
    role: &str,
    status: &str,
) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    add_member(&mut conn, organization_id, user_id, role, false, status).await;
    conn.close().await.unwrap();
}

/// One transaction, so the commit-time checks see the history rows.
async fn add_member(
    conn: &mut PgConnection,
    organization_id: OrganizationId,
    user_id: Uuid,
    role: &str,
    founding: bool,
    status: &str,
) {
    let (org, membership) = (organization_id.as_uuid(), Uuid::now_v7());
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO organization.org_access_heads (organization_id, aggregate_version, created_at) \
         VALUES ($1, 0, clock_timestamp()) ON CONFLICT DO NOTHING",
    )
    .bind(org)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE organization.org_access_heads SET aggregate_version = aggregate_version + 1 \
         WHERE organization_id = $1",
    )
    .bind(org)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.memberships \
         (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
         VALUES ($1, $2, $3, $4, 'active', clock_timestamp(), $5, 1)",
    )
    .bind(membership)
    .bind(org)
    .bind(user_id)
    .bind(role)
    .bind(founding)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, to_status, \
          to_role_code, reason_code, actor_kind, occurred_at) \
         VALUES ($1, $2, $3, 1, 'activated', 'active', $4, 'test', 'system', clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(org)
    .bind(membership)
    .bind(role)
    .execute(&mut *tx)
    .await
    .unwrap();
    if status != "active" {
        sqlx::query("UPDATE organization.memberships SET status = $2, version = 2 WHERE id = $1")
            .bind(membership)
            .bind(status)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO organization.membership_transitions \
             (id, organization_id, membership_id, membership_version, transition_type, \
              from_status, to_status, reason_code, actor_kind, occurred_at) \
             VALUES ($1, $2, $3, 2, 'status_changed', 'active', $4, 'test', 'system', \
                     clock_timestamp())",
        )
        .bind(Uuid::now_v7())
        .bind(org)
        .bind(membership)
        .bind(status)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

/// A step-up result for `caller`'s command `action` with idempotency key
/// `key`, valid for 2 minutes, as `POST /v1/sessions/step-up` records one
/// (TEAM-05, CR-5), as superuser. `caller` must be bound to an organization.
pub async fn seed_step_up(
    options: &PgConnectOptions,
    caller: &SignedIn,
    action: &str,
    key: IdempotencyKey,
) {
    let organization = caller
        .organization()
        .expect("a step-up is for a bound session")
        .organization_id()
        .as_uuid();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.step_up_results \
         (id, user_id, session_id, organization_id, action, request_key, completed_at, \
          expires_at) \
         SELECT $1, $2, $3, $4, $5, $6, at, at + interval '2 minutes' \
         FROM (SELECT clock_timestamp() AS at) AS instant",
    )
    .bind(Uuid::now_v7())
    .bind(caller.user_id())
    .bind(caller.session_id())
    .bind(organization)
    .bind(action.to_owned())
    .bind(key.as_uuid())
    .execute(&mut conn)
    .await
    .unwrap();
}

/// Issues `user` another session, bound to `organization_id`, as
/// `select_organization` leaves one, as superuser. It doesn't check the
/// membership: tests use it to reach the checks that run per command.
pub async fn seed_bound_session(
    options: &PgConnectOptions,
    user: &SeededUser,
    organization_id: OrganizationId,
) -> AccessToken {
    bound_session(options, user, organization_id).await.0
}

/// As `seed_bound_session`, for HTTP tests: the `Authorization` header
/// value, `Bearer <token>`.
pub async fn seed_bound_bearer(
    options: &PgConnectOptions,
    user: &SeededUser,
    organization_id: OrganizationId,
) -> String {
    bound_session(options, user, organization_id).await.1
}

async fn bound_session(
    options: &PgConnectOptions,
    user: &SeededUser,
    organization_id: OrganizationId,
) -> (AccessToken, String) {
    let text = format!("test-token-{}", Uuid::now_v7().simple());
    let token: AccessToken = text.parse().unwrap();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.user_sessions \
             (id, user_id, device_credential_id, organization_id, access_token_hash, \
              access_expires_at, refresh_token_hash, family_id, expires_at, created_at) \
         SELECT $1, user_id, device_credential_id, $2, $3, clock_timestamp() + interval '15 minutes', \
                sha256($3), family_id, expires_at, clock_timestamp() \
         FROM shared.user_sessions WHERE id = $4",
    )
    .bind(Uuid::now_v7())
    .bind(organization_id.as_uuid())
    .bind(token.hash().as_slice())
    .bind(user.session_id)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    (token, format!("Bearer {text}"))
}

/// Changes a seeded member's status, with its history row, as superuser.
pub async fn set_member_status(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    user_id: Uuid,
    status: &str,
) {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    let (membership, from, version): (Uuid, String, i32) = sqlx::query_as(
        "UPDATE organization.memberships m SET status = $3, version = m.version + 1 \
         FROM (SELECT id, status FROM organization.memberships \
               WHERE organization_id = $1 AND user_id = $2 \
                 AND status IN ('active', 'suspended') FOR UPDATE) old \
         WHERE m.id = old.id RETURNING m.id, old.status, m.version",
    )
    .bind(organization_id.as_uuid())
    .bind(user_id)
    .bind(status)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, \
          from_status, to_status, reason_code, actor_kind, occurred_at) \
         VALUES ($1, $2, $3, $4, 'status_changed', $5, $6, 'test', 'system', clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(organization_id.as_uuid())
    .bind(membership)
    .bind(version)
    .bind(from)
    .bind(status)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// The refusal audit records in `organization_id` that name `target`, as
/// (action, refusal code), oldest first; read as superuser.
pub async fn refusal_audits(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    target: Uuid,
) -> Vec<(String, String)> {
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    let rows = sqlx::query_as(
        "SELECT action, refusal_code FROM shared.audit_records \
         WHERE organization_id = $1 AND target_id = $2 AND outcome = 'refused' \
         ORDER BY occurred_at",
    )
    .bind(organization_id.as_uuid())
    .bind(target)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    rows
}

/// Seeds an active till in `organization_id`, as superuser, with a code of
/// its own.
pub async fn seed_till(options: &PgConnectOptions, organization_id: OrganizationId) -> Uuid {
    let id = Uuid::now_v7();
    let code = format!("T{}", &id.simple().to_string()[25..32]).to_uppercase();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
         created_by_user_id, created_at, version) \
         VALUES ($1, $2, (SELECT id FROM shared.branches WHERE organization_id = $2 AND is_default), $3, 'Front', 'active', 1, $1, clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(organization_id.as_uuid())
    .bind(code)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    id
}

/// Seeds an active terminal for `till_id`, as enrollment leaves one, as
/// superuser. `public_key` is its SPKI DER key, unique per device.
pub async fn seed_device(
    options: &PgConnectOptions,
    organization_id: OrganizationId,
    till_id: Uuid,
    public_key: &[u8],
) -> Uuid {
    let id = Uuid::now_v7();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "INSERT INTO shared.devices \
         (id, organization_id, kind, till_ref, public_key, status, enrolled_by_user_id, \
          enrollment_code_id, enrolled_at, version) \
         VALUES ($1, $2, 'pos_terminal', $3, $4, 'active', $1, $1, clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(organization_id.as_uuid())
    .bind(till_id)
    .bind(public_key)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    id
}

/// A cashier session as `start_cashier_session` leaves one.
pub struct SeededCashier {
    pub cashier_session_id: Uuid,
    pub token: AccessToken,
    /// The `Authorization` header value for HTTP tests: `Bearer <token>`.
    pub bearer: String,
}

/// Starts a cashier session for `user` on `device_id`, as superuser, ending
/// any active one there. It doesn't check the membership or R-10: tests use
/// it to reach the checks that run per command.
pub async fn seed_cashier_session(
    options: &PgConnectOptions,
    user: &SeededUser,
    organization_id: OrganizationId,
    device_id: Uuid,
) -> SeededCashier {
    let id = Uuid::now_v7();
    let text = format!("cashier-token-{}", id.simple());
    let token: AccessToken = text.parse().unwrap();
    let mut conn = PgConnection::connect_with(options).await.unwrap();
    sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'ended', ended_at = clock_timestamp(), \
         ended_reason = 'replaced', version = version + 1 \
         WHERE device_id = $1 AND state = 'active'",
    )
    .bind(device_id)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shared.cashier_sessions \
         (id, organization_id, device_id, till_ref, user_id, user_session_ref, method, \
          challenge_id, token_hash, state, started_at, last_seen_at, expires_at, version) \
         SELECT $1, $2, d.id, d.till_ref, $3, $4, 'session', $1, $5, 'active', clock_timestamp(), \
                clock_timestamp(), clock_timestamp() + interval '12 hours', 1 \
         FROM shared.devices d WHERE d.id = $6",
    )
    .bind(id)
    .bind(organization_id.as_uuid())
    .bind(user.user_id)
    .bind(user.session_id)
    .bind(token.hash().as_slice())
    .bind(device_id)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    SeededCashier {
        cashier_session_id: id,
        token,
        bearer: format!("Bearer {text}"),
    }
}
