//! `shared.command_keys` (04 §8.0.2; 05 §4 TX-7) against real PostgreSQL with
//! the real roles.
//!
//! Decided 17 Dec 2026 (Mwapsam): one table with two scopes. Organization
//! keys are unique per (organization, command, key); `create_organization`,
//! which runs before any organization exists, is keyed to the signed-in user.
//! A key commits only with its outcome, and the outcome never changes.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses
//! `scanpay_command_keys_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_command_keys_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// As `scanpay_app` acting as `<domain>_producer`, with the context given.
async fn producer(domain: &str, user: Option<&str>, org: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), \
                set_config('app.user_id', coalesce($2, ''), false), \
                set_config('app.organization_id', coalesce($3, ''), false)",
    )
    .bind(format!("{domain}_producer"))
    .bind(user)
    .bind(org)
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

/// Inserts a key and, if `outcome` is given, completes it, in one statement
/// each, outside an explicit transaction.
async fn insert_key(
    conn: &mut PgConnection,
    row: u32,
    org: Option<&str>,
    user: &str,
    kind: &str,
    key: u32,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.command_keys \
         (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
          outcome, result, created_at, completed_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5::uuid, 1, sha256('request'::bytea), \
                 'succeeded', '{}'::jsonb, clock_timestamp(), clock_timestamp())",
    )
    .bind(id(row))
    .bind(org)
    .bind(user)
    .bind(kind)
    .bind(id(key))
    .execute(conn)
    .await
}

#[tokio::test]
async fn command_keys_is_owned_by_scanpay_owner_with_rls_forced_for_shared_only() {
    let mut conn = superuser().await;
    let (owner, rls, forced): (String, bool, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner)::text, relrowsecurity, relforcerowsecurity \
         FROM pg_class WHERE oid = 'shared.command_keys'::regclass",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!((owner.as_str(), rls, forced), ("scanpay_owner", true, true));

    for (role, expected) in [
        ("shared_producer", true),
        ("organization_producer", false),
        ("retail_producer", false),
        ("scanpay_app", false),
        ("shared_auth", false),
    ] {
        let can: bool = sqlx::query_scalar(
            "SELECT has_table_privilege($1, 'shared.command_keys', 'SELECT, INSERT')",
        )
        .bind(role)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(can, expected, "{role}");
    }
    let no_delete: bool = sqlx::query_scalar(
        "SELECT NOT has_table_privilege('shared_producer', 'shared.command_keys', 'DELETE')",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert!(no_delete, "keys are never deleted by a producer (N12)");
}

#[tokio::test]
async fn a_user_scoped_key_is_unique_per_user_and_only_for_create_organization() {
    let (user_a, user_b) = (id(101), id(102));
    let mut a = producer("shared", Some(&user_a), None).await;
    insert_key(&mut a, 1001, None, &user_a, "create_organization", 1)
        .await
        .unwrap();
    assert_eq!(
        code(insert_key(&mut a, 1002, None, &user_a, "create_organization", 1).await),
        Some("23505".into()),
        "same user, command and key"
    );
    assert_eq!(
        code(insert_key(&mut a, 1003, None, &user_a, "select_organization", 2).await),
        Some("23514".into()),
        "only create_organization runs before an organization exists"
    );

    let mut b = producer("shared", Some(&user_b), None).await;
    insert_key(&mut b, 1004, None, &user_b, "create_organization", 1)
        .await
        .expect("another user's identical key never collides");
}

#[tokio::test]
async fn an_organization_key_is_unique_per_organization() {
    let (user, org_a, org_b) = (id(201), id(202), id(203));
    let mut a = producer("shared", Some(&user), Some(&org_a)).await;
    insert_key(&mut a, 2001, Some(&org_a), &user, "select_organization", 1)
        .await
        .unwrap();
    assert_eq!(
        code(
            insert_key(
                &mut a,
                2002,
                Some(&org_a),
                &id(204),
                "select_organization",
                1
            )
            .await
        ),
        Some("23505".into()),
        "the scope is the organization, whoever sends it"
    );
    let mut b = producer("shared", Some(&user), Some(&org_b)).await;
    insert_key(&mut b, 2003, Some(&org_b), &user, "select_organization", 1)
        .await
        .expect("another organization's identical key never collides");
}

#[tokio::test]
async fn keys_are_visible_and_writable_only_in_their_own_scope() {
    let (user_a, user_b, org_a, org_b) = (id(301), id(302), id(303), id(304));
    let mut conn = producer("shared", Some(&user_a), Some(&org_a)).await;
    insert_key(&mut conn, 3001, None, &user_a, "create_organization", 1)
        .await
        .unwrap();
    insert_key(
        &mut conn,
        3002,
        Some(&org_a),
        &user_a,
        "select_organization",
        2,
    )
    .await
    .unwrap();
    assert_eq!(
        code(insert_key(&mut conn, 3003, None, &user_b, "create_organization", 3).await),
        Some("42501".into()),
        "another user's scope"
    );
    assert_eq!(
        code(
            insert_key(
                &mut conn,
                3004,
                Some(&org_b),
                &user_a,
                "select_organization",
                4
            )
            .await
        ),
        Some("42501".into()),
        "another organization's scope"
    );

    let count = "SELECT count(*) FROM shared.command_keys WHERE id IN ($1::uuid, $2::uuid)";
    let mut other = producer("shared", Some(&user_b), Some(&org_b)).await;
    let seen: i64 = sqlx::query_scalar(count)
        .bind(id(3001))
        .bind(id(3002))
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0, "another user in another organization sees neither");

    // No context at all, on a connection that had one: nothing, and no error.
    let mut none = producer("shared", None, None).await;
    let seen: i64 = sqlx::query_scalar(count)
        .bind(id(3001))
        .bind(id(3002))
        .fetch_one(&mut none)
        .await
        .unwrap();
    assert_eq!(seen, 0);
}

#[tokio::test]
async fn a_key_commits_only_with_its_outcome_and_the_outcome_is_final() {
    let user = id(401);
    let mut conn = producer("shared", Some(&user), None).await;
    let insert_open = "INSERT INTO shared.command_keys \
         (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, created_at) \
         VALUES ($1::uuid, NULL, $2::uuid, 'create_organization', $1::uuid, 1, \
                 sha256('request'::bytea), clock_timestamp())";

    conn.execute(sqlx::raw_sql("BEGIN")).await.unwrap();
    sqlx::query(insert_open)
        .bind(id(4001))
        .bind(&user)
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        code(conn.execute(sqlx::raw_sql("COMMIT")).await),
        Some("23514".into()),
        "a key without an outcome never commits"
    );

    conn.execute(sqlx::raw_sql("BEGIN")).await.unwrap();
    sqlx::query(insert_open)
        .bind(id(4002))
        .bind(&user)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE shared.command_keys SET outcome = 'refused', refusal_code = 'user_held', \
         completed_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(id(4002))
    .execute(&mut conn)
    .await
    .unwrap();
    conn.execute(sqlx::raw_sql("COMMIT")).await.unwrap();

    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.command_keys SET outcome = 'succeeded', refusal_code = NULL, \
                 result = '{}'::jsonb WHERE id = $1::uuid",
            )
            .bind(id(4002))
            .execute(&mut conn)
            .await
        ),
        Some("23514".into()),
        "a stored outcome never changes"
    );
    assert_eq!(
        code(
            sqlx::query(
                "UPDATE shared.command_keys SET key = gen_random_uuid() WHERE id = $1::uuid"
            )
            .bind(id(4002))
            .execute(&mut conn)
            .await
        ),
        Some("42501".into()),
        "the key itself is not updatable"
    );
}

#[tokio::test]
async fn an_outcome_is_either_a_result_or_a_refusal_code() {
    let user = id(501);
    let mut conn = producer("shared", Some(&user), None).await;
    for (n, outcome, refusal, result) in [
        (5001, "refused", None, None),
        (5002, "succeeded", Some("user_held"), Some("{}")),
        (5003, "succeeded", None, None),
    ] {
        let err = sqlx::query(
            "INSERT INTO shared.command_keys \
             (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
              outcome, refusal_code, result, created_at, completed_at) \
             VALUES ($1::uuid, NULL, $2::uuid, 'create_organization', $1::uuid, 1, \
                     sha256('request'::bytea), $3, $4, $5::jsonb, clock_timestamp(), clock_timestamp())",
        )
        .bind(id(n))
        .bind(&user)
        .bind(outcome)
        .bind(refusal)
        .bind(result)
        .execute(&mut conn)
        .await;
        assert_eq!(
            code(err),
            Some("23514".into()),
            "{outcome} {refusal:?} {result:?}"
        );
    }
}

#[tokio::test]
async fn a_system_command_keys_without_a_user_only_in_an_organization() {
    let org = id(0x0900);
    let mut shared = producer("shared", None, Some(&org)).await;
    let system = sqlx::query(
        "INSERT INTO shared.command_keys \
         (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
          outcome, result, created_at, completed_at) \
         VALUES ($1::uuid, $2::uuid, NULL, 'end_member_cashier_sessions', $3::uuid, 1, \
                 sha256('event'::bytea), 'succeeded', '{}'::jsonb, clock_timestamp(), \
                 clock_timestamp())",
    )
    .bind(id(0x0901))
    .bind(&org)
    .bind(id(0x0902))
    .execute(&mut shared)
    .await;
    assert!(system.is_ok(), "{system:?}");
    let nobody = sqlx::query(
        "INSERT INTO shared.command_keys \
         (id, organization_id, user_id, command_kind, key, fingerprint_version, fingerprint, \
          created_at) \
         VALUES ($1::uuid, NULL, NULL, 'create_organization', $2::uuid, 1, \
                 sha256('x'::bytea), clock_timestamp())",
    )
    .bind(id(0x0903))
    .bind(id(0x0904))
    .execute(&mut superuser().await)
    .await;
    assert_eq!(code(nobody).as_deref(), Some("23514"));
}
