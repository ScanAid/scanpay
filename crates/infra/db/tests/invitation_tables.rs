//! Invitations (Organization Draft 0.4 §3; 04 §8.0.5 CR-4; decided by
//! Mwapsam 19 Dec 2026: invite by phone, the invitee accepts), against real
//! PostgreSQL with the real roles: shared's `user_identifiers_v1`, which
//! shows the context user their own verified phone, and organization's
//! `invitations`, which an invitee sees across organizations only when it is
//! addressed to that phone. Their commands are tested in
//! `crates/domains/organization/tests/team.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_invitation_test`. Each test uses its own ids and phones.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_invitation_test"))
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
    format!("+2609711{n:05}")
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

/// Invitation `n` in `org` to `phone`, inserted by `conn`.
async fn invite(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    phone: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO organization.invitations \
         (id, organization_id, organization_name, phone_e164, role_code, status, \
          invited_by_user_id, created_at, expires_at, version) \
         VALUES ($1::uuid, $2::uuid, 'Shop', $3, 'cashier', 'pending', $1::uuid, \
                 clock_timestamp(), clock_timestamp() + interval '7 days', 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(phone)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn visible(conn: &mut PgConnection) -> Vec<String> {
    sqlx::query_scalar("SELECT id::text FROM organization.invitations ORDER BY id")
        .fetch_all(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn shr_22_user_identifiers_v1_shows_the_context_user_only_their_verified_phone() {
    seed_user(1, true).await;
    seed_user(2, true).await;
    seed_user(3, false).await;
    let mine = user(1);
    let mut conn = acting_as("organization_producer", Some(&mine), None).await;
    let seen: Vec<String> = sqlx::query_scalar("SELECT value_e164 FROM shared.user_identifiers_v1")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(seen, [phone(1)]);

    let unverified = user(3);
    let mut conn = acting_as("organization_producer", Some(&unverified), None).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.user_identifiers_v1")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(seen, 0, "an unverified phone is not shown");

    let mut nobody = acting_as("organization_producer", None, None).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.user_identifiers_v1")
        .fetch_one(&mut nobody)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let direct = sqlx::query("SELECT 1 FROM shared.user_identifiers")
        .fetch_all(&mut nobody)
        .await;
    assert_eq!(code(direct).as_deref(), Some("42501"));
}

#[tokio::test]
async fn an_invitee_sees_only_pending_invitations_to_their_verified_phone() {
    seed_user(10, true).await;
    let (a, b) = (org(10), org(11));
    let mut admin = superuser().await;
    invite(&mut admin, 10, &a, &phone(10)).await.unwrap();
    invite(&mut admin, 11, &b, &phone(10)).await.unwrap();
    invite(&mut admin, 12, &a, &phone(19)).await.unwrap();
    invite(&mut admin, 13, &b, &phone(18)).await.unwrap();
    sqlx::query(
        "UPDATE organization.invitations SET status = 'revoked', ended_at = clock_timestamp(), \
         ended_by_user_id = id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(11))
    .execute(&mut admin)
    .await
    .unwrap();
    invite(&mut admin, 14, &b, &phone(10)).await.unwrap();

    let invitee = user(10);
    let mut conn = acting_as("organization_producer", Some(&invitee), None).await;
    assert_eq!(visible(&mut conn).await, [id(10), id(14)]);

    let mut inviter = acting_as("organization_producer", Some(&user(19)), Some(&a)).await;
    assert_eq!(
        visible(&mut inviter).await,
        [id(10), id(12)],
        "an organization sees its own invitations"
    );
}

#[tokio::test]
async fn an_invitation_ends_once_as_accepted_revoked_or_expired_and_nothing_else_changes() {
    let a = org(20);
    let mut producer = acting_as("organization_producer", Some(&user(20)), Some(&a)).await;
    for n in [20, 21, 22, 23] {
        invite(&mut producer, n, &a, &phone(n)).await.unwrap();
    }
    sqlx::query(
        "UPDATE organization.invitations SET status = 'revoked', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(20))
    .bind(user(20))
    .execute(&mut producer)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE organization.invitations SET status = 'expired', ended_at = clock_timestamp(), \
         version = 2 WHERE id = $1::uuid",
    )
    .bind(id(21))
    .execute(&mut producer)
    .await
    .unwrap();

    let reopened = sqlx::query(
        "UPDATE organization.invitations SET status = 'pending', ended_at = NULL, \
         ended_by_user_id = NULL, version = 3 WHERE id = $1::uuid",
    )
    .bind(id(20))
    .execute(&mut producer)
    .await;
    assert_eq!(
        code(reopened).as_deref(),
        Some("23514"),
        "an ended one stays ended"
    );
    let accepted_without_membership = sqlx::query(
        "UPDATE organization.invitations SET status = 'accepted', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(22))
    .bind(user(22))
    .execute(&mut producer)
    .await;
    assert_eq!(code(accepted_without_membership).as_deref(), Some("23514"));
    let skipped_version = sqlx::query(
        "UPDATE organization.invitations SET status = 'revoked', ended_at = clock_timestamp(), \
         ended_by_user_id = $2::uuid, version = 3 WHERE id = $1::uuid",
    )
    .bind(id(23))
    .bind(user(20))
    .execute(&mut producer)
    .await;
    assert_eq!(code(skipped_version).as_deref(), Some("23514"));

    let mut admin = superuser().await;
    let role_change = sqlx::query(
        "UPDATE organization.invitations SET role_code = 'owner', status = 'revoked', \
         ended_at = clock_timestamp(), ended_by_user_id = id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(23))
    .execute(&mut admin)
    .await;
    assert_eq!(
        code(role_change).as_deref(),
        Some("23514"),
        "the invited role, phone and the rest never change, even as superuser"
    );
}

#[tokio::test]
async fn one_pending_invitation_per_phone_and_organization_and_no_deletes() {
    let a = org(30);
    let mut producer = acting_as("organization_producer", Some(&user(30)), Some(&a)).await;
    invite(&mut producer, 30, &a, &phone(30)).await.unwrap();
    let again = invite(&mut producer, 31, &a, &phone(30)).await;
    assert_eq!(code(again).as_deref(), Some("23505"));
    invite(&mut producer, 32, &org(31), &phone(30))
        .await
        .map(|_| ())
        .expect_err("only in the session's organization");
    let deleted = producer
        .execute("DELETE FROM organization.invitations")
        .await;
    assert_eq!(code(deleted).as_deref(), Some("42501"));
    let bad_phone = invite(&mut producer, 33, &a, "0971000000").await;
    assert_eq!(code(bad_phone).as_deref(), Some("23514"));
}
