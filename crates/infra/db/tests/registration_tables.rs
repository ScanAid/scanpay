//! ScanPay registers businesses (decided by Mwapsam 27 Dec 2026), against
//! real PostgreSQL with the real roles: `shared.staff_grants`, which
//! shared's producer reads only for the context user, and
//! `shared.founding_claims`, which a claimant sees across organizations only
//! when it is addressed to their verified phone. Also the TPIN's format on
//! `shared.organizations`. The commands are tested in
//! `crates/domains/shared/tests/founding_claims.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_registration_test`. Each test uses its own ids and phones.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_registration_test"))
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
fn user(n: u32) -> String {
    id(0x0200_0000 + n)
}
fn phone(n: u32) -> String {
    format!("+2609722{n:05}")
}

/// Logs in as `scanpay_app` and acts as `role`, with the given user and
/// organization context, as a `scanpay-tx` transaction would.
async fn acting_as(role: &str, user: Option<&str>, org: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), \
                set_config('app.user_id', coalesce($2, ''), false), \
                set_config('app.organization_id', coalesce($3, ''), false)",
    )
    .bind(role)
    .bind(user)
    .bind(org)
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// User `n` with phone `n`, verified unless `verified` is false.
async fn seed_user(n: u32, verified: bool) {
    sqlx::query(
        "WITH u AS (INSERT INTO shared.users (id, display_name, status, created_at, version) \
                    VALUES ($1::uuid, 'Test', 'active', clock_timestamp(), 1) RETURNING id) \
         INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at) \
         SELECT id, 'phone', $2, CASE WHEN $3 THEN clock_timestamp() END, clock_timestamp() \
         FROM u",
    )
    .bind(user(n))
    .bind(phone(n))
    .bind(verified)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn seed_org(n: u32, by: &str) {
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Shop Ltd', 'active', $2::uuid, clock_timestamp(), 1)",
    )
    .bind(org(n))
    .bind(by)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn grant(conn: &mut PgConnection, n: u32, to: &str, scope: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.staff_grants (id, user_id, scope, granted_at) \
         VALUES ($1::uuid, $2::uuid, $3, clock_timestamp())",
    )
    .bind(id(n))
    .bind(to)
    .bind(scope)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Claim `n` in `org` for `phone`, created by `by`, inserted by `conn`.
async fn claim(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    phone: &str,
    by: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.founding_claims \
         (id, organization_id, phone_e164, legal_name, tpin, product, status, \
          created_by_user_id, created_at, expires_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, 'Shop Ltd', '1002003004', 'retail', 'pending', \
                 $4::uuid, clock_timestamp(), clock_timestamp() + interval '30 days', 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(phone)
    .bind(by)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn visible_claims(conn: &mut PgConnection) -> Vec<String> {
    sqlx::query_scalar("SELECT id::text FROM shared.founding_claims ORDER BY id")
        .fetch_all(conn)
        .await
        .unwrap()
}

/// Since 20261228000003 (slice R2b) a holder of a scope also reads every
/// grant of that scope, with no organization context (`staff_tables.rs`).
/// Otherwise a user reads only their own grants.
#[tokio::test]
async fn shared_producer_reads_only_the_context_users_own_staff_grants() {
    seed_user(1, true).await;
    seed_user(2, true).await;
    let mut admin = superuser().await;
    grant(&mut admin, 101, &user(1), "register_business")
        .await
        .unwrap();
    grant(&mut admin, 102, &user(2), "manage_owners")
        .await
        .unwrap();

    // Another scope's holder doesn't see this grant.
    let mut other_scope = acting_as("shared_producer", Some(&user(2)), None).await;
    let seen: Vec<String> = sqlx::query_scalar("SELECT id::text FROM shared.staff_grants")
        .fetch_all(&mut other_scope)
        .await
        .unwrap();
    assert!(
        seen.contains(&id(102)) && !seen.contains(&id(101)),
        "{seen:?}"
    );

    // In an organization's context, only their own.
    let mut in_org = acting_as("shared_producer", Some(&user(1)), Some(&org(1))).await;
    let seen: Vec<String> = sqlx::query_scalar("SELECT id::text FROM shared.staff_grants")
        .fetch_all(&mut in_org)
        .await
        .unwrap();
    assert_eq!(seen, [id(101)]);

    let mut nobody = acting_as("shared_producer", None, None).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.staff_grants")
        .fetch_one(&mut nobody)
        .await
        .unwrap();
    assert_eq!(seen, 0, "no user context shows nothing and raises nothing");
}

/// Shared's producer writes a grant only by accepting an invitation, and
/// revokes only as a holder of the scope (`staff_tables.rs`); no other
/// runtime role writes one at all.
#[tokio::test]
async fn no_runtime_role_writes_a_staff_grant() {
    seed_user(3, true).await;
    for role in [
        "shared_producer",
        "organization_producer",
        "retail_producer",
    ] {
        let mut conn = acting_as(role, Some(&user(3)), None).await;
        assert_eq!(
            code(grant(&mut conn, 103, &user(3), "register_business").await).as_deref(),
            Some("42501"),
            "{role}"
        );
    }
    let mut admin = superuser().await;
    grant(&mut admin, 104, &user(3), "register_business")
        .await
        .unwrap();
    for role in ["organization_producer", "retail_producer"] {
        let mut conn = acting_as(role, Some(&user(3)), None).await;
        assert_eq!(
            code(
                sqlx::query("UPDATE shared.staff_grants SET revoked_at = clock_timestamp()")
                    .execute(&mut conn)
                    .await
            )
            .as_deref(),
            Some("42501"),
            "{role}"
        );
    }
}

#[tokio::test]
async fn a_user_holds_one_active_grant_per_scope_and_a_revoked_grant_never_changes() {
    seed_user(4, true).await;
    let mut admin = superuser().await;
    grant(&mut admin, 105, &user(4), "register_business")
        .await
        .unwrap();
    assert_eq!(
        code(grant(&mut admin, 106, &user(4), "register_business").await).as_deref(),
        Some("23505")
    );
    grant(&mut admin, 107, &user(4), "manage_owners")
        .await
        .unwrap();
    assert_eq!(
        code(grant(&mut admin, 108, &user(4), "admin").await).as_deref(),
        Some("23514")
    );

    sqlx::query(
        "UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(id(105))
    .execute(&mut admin)
    .await
    .unwrap();
    assert_eq!(
        code(
            sqlx::query("UPDATE shared.staff_grants SET revoked_at = NULL WHERE id = $1::uuid")
                .bind(id(105))
                .execute(&mut admin)
                .await
        )
        .as_deref(),
        Some("23514"),
        "a revoked grant is final"
    );
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.staff_grants SET scope = 'register_business' WHERE id = $1::uuid"
            )
            .bind(id(107))
            .execute(&mut admin)
            .await
        )
        .as_deref(),
        Some("23514"),
        "only the revocation changes"
    );
    grant(&mut admin, 109, &user(4), "register_business")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_claimant_sees_pending_claims_to_their_own_verified_phone_only() {
    seed_user(10, true).await; // staff
    seed_user(11, true).await; // the owner
    seed_user(12, false).await; // unverified
    seed_user(13, true).await; // someone else
    seed_org(10, &user(10)).await;
    seed_org(11, &user(10)).await;
    seed_org(12, &user(10)).await;

    for (n, o, p) in [(201, 10, 11), (202, 11, 12), (203, 12, 13)] {
        let mut staff = acting_as("shared_producer", Some(&user(10)), Some(&org(o))).await;
        claim(&mut staff, n, &org(o), &phone(p), &user(10))
            .await
            .unwrap();
    }

    let mut owner = acting_as("shared_producer", Some(&user(11)), None).await;
    assert_eq!(visible_claims(&mut owner).await, [id(201)]);
    let mut unverified = acting_as("shared_producer", Some(&user(12)), None).await;
    assert!(visible_claims(&mut unverified).await.is_empty());
    let mut nobody = acting_as("shared_producer", None, None).await;
    assert!(visible_claims(&mut nobody).await.is_empty());
    let mut other_org = acting_as("organization_producer", Some(&user(11)), None).await;
    assert_eq!(
        code(
            sqlx::query("SELECT 1 FROM shared.founding_claims")
                .execute(&mut other_org)
                .await
        )
        .as_deref(),
        Some("42501"),
        "only shared's producer reads claims"
    );

    // Accepted by them: still theirs to see; ended any other way: gone.
    let mut in_org = acting_as("shared_producer", Some(&user(11)), Some(&org(10))).await;
    sqlx::query(
        "UPDATE shared.founding_claims SET status = 'accepted', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(201))
    .bind(user(11))
    .execute(&mut in_org)
    .await
    .unwrap();
    assert_eq!(visible_claims(&mut owner).await, [id(201)]);
    let mut someone = acting_as("shared_producer", Some(&user(13)), None).await;
    assert_eq!(visible_claims(&mut someone).await, [id(203)]);
    let mut in_org = acting_as("shared_producer", Some(&user(10)), Some(&org(12))).await;
    sqlx::query(
        "UPDATE shared.founding_claims SET status = 'cancelled', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, end_reason = 'wrong number', version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(203))
    .bind(user(10))
    .execute(&mut in_org)
    .await
    .unwrap();
    assert!(visible_claims(&mut someone).await.is_empty());
}

#[tokio::test]
async fn an_organization_has_one_pending_claim_and_an_ended_claim_is_final() {
    seed_user(20, true).await;
    seed_org(20, &user(20)).await;
    let mut staff = acting_as("shared_producer", Some(&user(20)), Some(&org(20))).await;
    claim(&mut staff, 301, &org(20), &phone(21), &user(20))
        .await
        .unwrap();
    assert_eq!(
        code(claim(&mut staff, 302, &org(20), &phone(22), &user(20)).await).as_deref(),
        Some("23505")
    );
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.founding_claims SET phone_e164 = '+260977000000', version = 2"
            )
            .execute(&mut staff)
            .await
        )
        .as_deref(),
        Some("42501"),
        "the phone is not an updatable column"
    );
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.founding_claims SET status = 'cancelled', \
                 ended_at = clock_timestamp(), ended_by_user_id = $1::uuid, version = 2",
            )
            .bind(user(20))
            .execute(&mut staff)
            .await
        )
        .as_deref(),
        Some("23514"),
        "a cancellation needs its reason"
    );
    sqlx::query(
        "UPDATE shared.founding_claims SET status = 'cancelled', ended_at = clock_timestamp(), \
         ended_by_user_id = $1::uuid, end_reason = 'wrong number', version = 2",
    )
    .bind(user(20))
    .execute(&mut staff)
    .await
    .unwrap();
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.founding_claims SET status = 'accepted', \
                 end_reason = NULL, version = 3",
            )
            .execute(&mut staff)
            .await
        )
        .as_deref(),
        Some("23514"),
        "an ended claim is final"
    );
    claim(&mut staff, 303, &org(20), &phone(21), &user(20))
        .await
        .unwrap();

    let mut elsewhere = acting_as("shared_producer", Some(&user(20)), Some(&org(21))).await;
    assert_eq!(
        code(claim(&mut elsewhere, 304, &org(20), &phone(21), &user(20)).await).as_deref(),
        Some("42501"),
        "a claim is written only in its own organization's context"
    );
}

#[tokio::test]
async fn a_tpin_is_ten_digits() {
    seed_user(30, true).await;
    let mut admin = superuser().await;
    for (n, tpin, ok) in [
        (30, "1002003004", true),
        (31, "100200300", false),
        (32, "10020030045", false),
        (33, "10020030a4", false),
    ] {
        let result = sqlx::query(
            "INSERT INTO shared.organizations \
             (id, legal_name, status, created_by_user_id, created_at, version, tpin) \
             VALUES ($1::uuid, 'Shop Ltd', 'active', $2::uuid, clock_timestamp(), 1, $3)",
        )
        .bind(org(n))
        .bind(user(30))
        .bind(tpin)
        .execute(&mut admin)
        .await;
        assert_eq!(code(result).is_none(), ok, "{tpin}");
    }
}

// Slice R2: staff correct a registration before it is accepted.

#[tokio::test]
async fn staff_read_every_organization_and_claim_only_without_an_organization_context() {
    seed_user(40, true).await; // staff
    seed_user(41, true).await; // not staff
    seed_org(40, &user(40)).await;
    seed_org(41, &user(40)).await;
    let mut admin = superuser().await;
    grant(&mut admin, 140, &user(40), "register_business")
        .await
        .unwrap();
    for (n, o) in [(401, 40), (402, 41)] {
        let mut in_org = acting_as("shared_producer", Some(&user(40)), Some(&org(o))).await;
        claim(&mut in_org, n, &org(o), &phone(49), &user(40))
            .await
            .unwrap();
    }

    let mut staff = acting_as("shared_producer", Some(&user(40)), None).await;
    let orgs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.organizations WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(org(40))
    .bind(org(41))
    .fetch_one(&mut staff)
    .await
    .unwrap();
    assert_eq!(orgs, 2);
    let claims: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.founding_claims WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(id(401))
    .bind(id(402))
    .fetch_one(&mut staff)
    .await
    .unwrap();
    assert_eq!(claims, 2);

    // In an organization's context, only that organization, as before.
    let mut in_org = acting_as("shared_producer", Some(&user(40)), Some(&org(40))).await;
    let orgs: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM shared.organizations WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(org(40))
    .bind(org(41))
    .fetch_all(&mut in_org)
    .await
    .unwrap();
    assert_eq!(orgs, [org(40)]);

    let mut nobody = acting_as("shared_producer", Some(&user(41)), None).await;
    let orgs: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.organizations")
        .fetch_one(&mut nobody)
        .await
        .unwrap();
    assert_eq!(orgs, 0, "a user without the grant reads no organization");

    sqlx::query(
        "UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(id(140))
    .execute(&mut admin)
    .await
    .unwrap();
    let orgs: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.organizations")
        .fetch_one(&mut staff)
        .await
        .unwrap();
    assert_eq!(orgs, 0, "a revoked grant reads nothing");
}

#[tokio::test]
async fn the_producer_may_correct_an_organizations_names_and_tpin_in_its_context_only() {
    seed_user(50, true).await;
    seed_org(50, &user(50)).await;
    seed_org(51, &user(50)).await;
    let mut in_org = acting_as("shared_producer", Some(&user(50)), Some(&org(50))).await;
    let updated = sqlx::query(
        "UPDATE shared.organizations SET legal_name = 'Shop Two Ltd', trading_name = 'Two', \
         tpin = '2003004005', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(org(50))
    .execute(&mut in_org)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(updated, 1);
    let elsewhere =
        sqlx::query("UPDATE shared.organizations SET legal_name = 'X' WHERE id = $1::uuid")
            .bind(org(51))
            .execute(&mut in_org)
            .await
            .unwrap()
            .rows_affected();
    assert_eq!(elsewhere, 0, "another organization's row is out of reach");
    assert_eq!(
        code(
            sqlx::query("UPDATE shared.organizations SET created_by_user_id = $1::uuid")
                .bind(user(50))
                .execute(&mut in_org)
                .await
        )
        .as_deref(),
        Some("42501"),
        "who created it never changes"
    );
}
