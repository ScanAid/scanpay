//! ScanPay staff invite staff (slice R2b; decided by Mwapsam 27 Dec 2026:
//! invitations only, accepted by the person), against real PostgreSQL with
//! the real roles: `shared.staff_invitations`, the grant an accepted
//! invitation writes, staff revoking grants and invitations in the scopes
//! they hold, `shared.holds_staff_scope`, and platform audit records (no
//! organization). The commands are tested in
//! `crates/domains/shared/tests/staff_invitations.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_staff_tables_test`. Each test uses its own ids and phones.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_staff_tables_test"))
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
    format!("+2609733{n:05}")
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

async fn staff(n: u32) -> PgConnection {
    acting_as("shared_producer", Some(&user(n)), None).await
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

/// A grant as the staff-grants runbook writes it.
async fn runbook_grant(n: u32, to: u32, scope: &str) {
    sqlx::query(
        "INSERT INTO shared.staff_grants (id, user_id, scope, granted_at) \
         VALUES ($1::uuid, $2::uuid, $3, clock_timestamp())",
    )
    .bind(id(n))
    .bind(user(to))
    .bind(scope)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// Invitation `n` to `phone` for `scope`, from user `by`, inserted by `conn`.
async fn invite(
    conn: &mut PgConnection,
    n: u32,
    phone: &str,
    scope: &str,
    by: u32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.staff_invitations \
         (id, phone_e164, scope, status, invited_by_user_id, created_at, expires_at, version) \
         VALUES ($1::uuid, $2, $3, 'pending', $4::uuid, clock_timestamp(), \
                 clock_timestamp() + interval '7 days', 1)",
    )
    .bind(id(n))
    .bind(phone)
    .bind(scope)
    .bind(user(by))
    .execute(conn)
    .await
    .map(|_| ())
}

/// The invitee ends invitation `n` as accepted, naming grant `grant`.
async fn accept(conn: &mut PgConnection, n: u32, by: u32, grant: u32) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE shared.staff_invitations \
         SET status = 'accepted', ended_at = clock_timestamp(), ended_by_user_id = $2::uuid, \
             grant_id = $3::uuid, version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(n))
    .bind(user(by))
    .bind(id(grant))
    .execute(conn)
    .await
    .map(|r| r.rows_affected())
}

/// Grant `n` to user `to` for `scope`, granted by `by`, inserted by `conn`.
async fn grant(
    conn: &mut PgConnection,
    n: u32,
    to: u32,
    scope: &str,
    by: u32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.staff_grants (id, user_id, scope, granted_at, granted_by_user_id) \
         VALUES ($1::uuid, $2::uuid, $3, clock_timestamp(), $4::uuid)",
    )
    .bind(id(n))
    .bind(user(to))
    .bind(scope)
    .bind(user(by))
    .execute(conn)
    .await
    .map(|_| ())
}

async fn revoke_grant(conn: &mut PgConnection, n: u32, by: u32) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE shared.staff_grants SET revoked_at = clock_timestamp(), \
         revoked_by_user_id = $2::uuid WHERE id = $1::uuid",
    )
    .bind(id(n))
    .bind(user(by))
    .execute(conn)
    .await
    .map(|r| r.rows_affected())
}

async fn visible(conn: &mut PgConnection, table: &'static str) -> Vec<String> {
    let sql = match table {
        "grants" => "SELECT id::text FROM shared.staff_grants ORDER BY id",
        _ => "SELECT id::text FROM shared.staff_invitations ORDER BY id",
    };
    sqlx::query_scalar(sql).fetch_all(conn).await.unwrap()
}

async fn holds(conn: &mut PgConnection, scope: &str) -> bool {
    sqlx::query_scalar("SELECT shared.holds_staff_scope($1)")
        .bind(scope)
        .fetch_one(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn holds_staff_scope_answers_for_the_context_users_active_grants_only() {
    seed_user(1, true).await;
    seed_user(2, true).await;
    runbook_grant(101, 1, "register_business").await;

    let mut one = staff(1).await;
    assert!(holds(&mut one, "register_business").await);
    assert!(!holds(&mut one, "manage_owners").await);
    let mut two = staff(2).await;
    assert!(!holds(&mut two, "register_business").await);
    let mut nobody = acting_as("shared_producer", None, None).await;
    assert!(!holds(&mut nobody, "register_business").await);

    sqlx::query(
        "UPDATE shared.staff_grants SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(id(101))
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert!(!holds(&mut one, "register_business").await, "revoked");

    let mut retail = acting_as("retail_producer", Some(&user(1)), None).await;
    assert_eq!(
        code(
            sqlx::query("SELECT shared.holds_staff_scope('register_business')")
                .execute(&mut retail)
                .await
        )
        .as_deref(),
        Some("42501"),
        "only shared's producer asks"
    );
}

#[tokio::test]
async fn staff_see_and_revoke_grants_only_in_scopes_they_hold() {
    for n in [10, 11, 12] {
        seed_user(n, true).await;
    }
    runbook_grant(110, 10, "register_business").await;
    runbook_grant(111, 11, "manage_owners").await;
    runbook_grant(112, 12, "register_business").await;

    let mut ten = staff(10).await;
    // Other tests' grants share the database: look at this test's only.
    let mine = [id(110), id(111), id(112)];
    let seen = |all: Vec<String>| {
        all.into_iter()
            .filter(|g| mine.contains(g))
            .collect::<Vec<_>>()
    };
    assert_eq!(seen(visible(&mut ten, "grants").await), [id(110), id(112)]);
    assert_eq!(
        revoke_grant(&mut ten, 111, 10).await.unwrap(),
        0,
        "not their scope"
    );
    assert_eq!(
        code(revoke_grant(&mut ten, 112, 11).await).as_deref(),
        Some("42501"),
        "the revoker is the caller"
    );
    assert_eq!(revoke_grant(&mut ten, 112, 10).await.unwrap(), 1);

    // In an organization's context, only their own, as before.
    let mut in_org = acting_as("shared_producer", Some(&user(10)), Some(&org(1))).await;
    assert_eq!(seen(visible(&mut in_org, "grants").await), [id(110)]);
    assert_eq!(revoke_grant(&mut in_org, 110, 10).await.unwrap(), 0);
}

#[tokio::test]
async fn a_grant_is_written_only_by_accepting_an_invitation_once() {
    for n in [20, 21, 22] {
        seed_user(n, true).await;
    }
    runbook_grant(120, 20, "register_business").await;

    // Staff never grant directly, not even in a scope they hold.
    let mut twenty = staff(20).await;
    assert_eq!(
        code(grant(&mut twenty, 121, 21, "register_business", 20).await).as_deref(),
        Some("42501")
    );
    // Nobody grants themselves without an accepted invitation.
    let mut twenty_one = staff(21).await;
    assert_eq!(
        code(grant(&mut twenty_one, 122, 21, "register_business", 20).await).as_deref(),
        Some("42501")
    );

    invite(&mut twenty, 220, &phone(21), "register_business", 20)
        .await
        .unwrap();
    assert_eq!(accept(&mut twenty_one, 220, 21, 123).await.unwrap(), 1);
    // The grant must be the one the invitation names, from its inviter.
    assert_eq!(
        code(grant(&mut twenty_one, 124, 21, "register_business", 20).await).as_deref(),
        Some("42501"),
        "another grant id"
    );
    assert_eq!(
        code(grant(&mut twenty_one, 123, 21, "manage_owners", 20).await).as_deref(),
        Some("42501"),
        "another scope"
    );
    assert_eq!(
        code(grant(&mut twenty_one, 123, 21, "register_business", 22).await).as_deref(),
        Some("42501"),
        "another granter"
    );
    grant(&mut twenty_one, 123, 21, "register_business", 20)
        .await
        .unwrap();
    assert!(holds(&mut twenty_one, "register_business").await);

    // Revoked, the old invitation never writes another grant.
    assert_eq!(revoke_grant(&mut twenty, 123, 20).await.unwrap(), 1);
    assert_eq!(
        code(grant(&mut twenty_one, 125, 21, "register_business", 20).await).as_deref(),
        Some("42501")
    );
}

#[tokio::test]
async fn staff_invite_only_in_scopes_they_hold_one_pending_per_phone_and_scope() {
    seed_user(30, true).await;
    seed_user(31, true).await;
    runbook_grant(130, 30, "register_business").await;
    let mut thirty = staff(30).await;

    invite(&mut thirty, 230, &phone(39), "register_business", 30)
        .await
        .unwrap();
    assert_eq!(
        code(invite(&mut thirty, 231, &phone(39), "register_business", 30).await).as_deref(),
        Some("23505"),
        "one pending per phone and scope"
    );
    assert_eq!(
        code(invite(&mut thirty, 232, &phone(39), "manage_owners", 30).await).as_deref(),
        Some("42501"),
        "not their scope"
    );
    assert_eq!(
        code(invite(&mut thirty, 233, &phone(38), "register_business", 31).await).as_deref(),
        Some("42501"),
        "the inviter is the caller"
    );
    let mut thirty_one = staff(31).await;
    assert_eq!(
        code(invite(&mut thirty_one, 234, &phone(38), "register_business", 31).await).as_deref(),
        Some("42501"),
        "no grant, no invitation"
    );
    assert_eq!(
        visible(&mut thirty_one, "invitations").await,
        Vec::<String>::new()
    );
    // A holder sees every invitation in the scope, and other tests' share the
    // database: look at this test's only.
    let mine = [id(230), id(231), id(232), id(233), id(234)];
    let seen: Vec<String> = visible(&mut thirty, "invitations")
        .await
        .into_iter()
        .filter(|i| mine.contains(i))
        .collect();
    assert_eq!(seen, [id(230)]);

    // A holder of the scope revokes it; it ends once.
    let revoked = sqlx::query(
        "UPDATE shared.staff_invitations SET status = 'revoked', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(230))
    .bind(user(30))
    .execute(&mut thirty)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(revoked, 1);
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.staff_invitations SET status = 'pending', ended_at = NULL, \
                 ended_by_user_id = NULL, version = version + 1 WHERE id = $1::uuid",
            )
            .bind(id(230))
            .execute(&mut thirty)
            .await
        )
        .as_deref(),
        Some("23514"),
        "an ended invitation never changes"
    );
    for (n, phone) in [(235, "0971"), (236, "+26097")] {
        assert_eq!(
            code(invite(&mut thirty, n, phone, "register_business", 30).await).as_deref(),
            Some("23514"),
            "{phone}"
        );
    }
}

#[tokio::test]
async fn an_invitee_sees_and_accepts_only_invitations_to_their_own_verified_phone() {
    seed_user(40, true).await;
    seed_user(41, true).await;
    seed_user(42, true).await;
    seed_user(43, false).await;
    runbook_grant(140, 40, "register_business").await;
    let mut forty = staff(40).await;
    invite(&mut forty, 240, &phone(41), "register_business", 40)
        .await
        .unwrap();
    invite(&mut forty, 241, &phone(43), "register_business", 40)
        .await
        .unwrap();

    let mut invitee = staff(41).await;
    assert_eq!(visible(&mut invitee, "invitations").await, [id(240)]);
    let mut other = staff(42).await;
    assert_eq!(
        visible(&mut other, "invitations").await,
        Vec::<String>::new()
    );
    assert_eq!(accept(&mut other, 240, 42, 142).await.unwrap(), 0);
    let mut unverified = staff(43).await;
    assert_eq!(
        visible(&mut unverified, "invitations").await,
        Vec::<String>::new(),
        "an unverified phone sees nothing"
    );

    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.staff_invitations SET status = 'revoked', \
                 ended_at = clock_timestamp(), ended_by_user_id = $2::uuid, \
                 version = version + 1 WHERE id = $1::uuid",
            )
            .bind(id(240))
            .bind(user(41))
            .execute(&mut invitee)
            .await
        )
        .as_deref(),
        Some("42501"),
        "the invitee only accepts"
    );
    assert_eq!(accept(&mut invitee, 240, 41, 141).await.unwrap(), 1);
    // Accepted, it stays visible to them, read only.
    assert_eq!(visible(&mut invitee, "invitations").await, [id(240)]);
}

#[tokio::test]
async fn a_platform_audit_record_has_no_organization_and_names_its_actor() {
    seed_user(50, true).await;
    seed_user(51, true).await;
    let insert = |actor: u32| {
        sqlx::query(
            "INSERT INTO shared.audit_records \
             (id, organization_id, producer, actor_kind, actor_ref, action, outcome, \
              correlation_id, occurred_at) \
             VALUES (gen_random_uuid(), NULL, 'shared', 'user', $1::uuid, 'invite_staff', \
                     'succeeded', 'req', clock_timestamp())",
        )
        .bind(user(actor))
    };
    let mut fifty = staff(50).await;
    insert(50).execute(&mut fifty).await.unwrap();
    assert_eq!(
        code(insert(51).execute(&mut fifty).await).as_deref(),
        Some("42501"),
        "the actor is the context user"
    );
    let mut in_org = acting_as("shared_producer", Some(&user(50)), Some(&org(5))).await;
    assert_eq!(
        code(insert(50).execute(&mut in_org).await).as_deref(),
        Some("42501"),
        "in an organization's context the record names it"
    );
    let mut retail = acting_as("retail_producer", Some(&user(50)), None).await;
    assert_eq!(
        code(insert(50).execute(&mut retail).await).as_deref(),
        Some("42501"),
        "only shared writes platform records"
    );
}
