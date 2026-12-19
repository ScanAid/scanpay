//! Step-up records (TEAM-05; decided by Mwapsam 19 Dec 2026: step-up is a
//! fresh signature from the session's sign-in device key over a one-time
//! server challenge), against real PostgreSQL with the real roles.
//!
//! `shared.session_step_ups` holds one row per used challenge: its id is the
//! challenge's, so a challenge steps up once. Sign-in's `AuthTx` writes it as
//! `shared_producer` with `app.user_id` set, for one of the user's own
//! sessions. Organization and workflow read it through
//! `shared.session_step_up_v1`, inside the command that needs it.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses
//! `scanpay_step_up_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_step_up_test"))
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

/// As `scanpay_app` acting as `<domain>_producer`, with `app.user_id` set if
/// given.
async fn producer(domain: &str, user: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(format!("{domain}_producer"))
        .execute(&mut conn)
        .await
        .unwrap();
    if let Some(user) = user {
        sqlx::query("SELECT set_config('app.user_id', $1, false)")
            .bind(user)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn
}

/// A user with a key and one live session whose id is the user's; returns
/// the id.
async fn seed_user(n: u32) -> String {
    let user = id(n);
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.users (id, display_name, status, created_at, version) \
         VALUES ($1::uuid, 'Test User', 'active', clock_timestamp(), 1)",
    )
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shared.user_credentials (id, user_id, kind, public_key, created_at) \
         VALUES ($1::uuid, $1::uuid, 'device_key', '\\x01'::bytea, clock_timestamp())",
    )
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    let mut hash = vec![0_u8; 28];
    hash.extend_from_slice(&n.to_be_bytes());
    let mut refresh = vec![1_u8; 28];
    refresh.extend_from_slice(&n.to_be_bytes());
    sqlx::query(
        "INSERT INTO shared.user_sessions \
         (id, user_id, device_credential_id, organization_id, access_token_hash, access_expires_at, \
          refresh_token_hash, family_id, expires_at, created_at) \
         VALUES ($1::uuid, $1::uuid, $1::uuid, NULL, $2, clock_timestamp() + interval '15 minutes', \
                 $3, $1::uuid, clock_timestamp() + interval '30 days', clock_timestamp())",
    )
    .bind(&user)
    .bind(hash)
    .bind(refresh)
    .execute(&mut conn)
    .await
    .unwrap();
    user
}

const INSERT: &str = "INSERT INTO shared.session_step_ups \
     (id, user_id, session_id, stepped_up_at, expires_at) \
     SELECT $1::uuid, $2::uuid, $3::uuid, at, at + $4::interval \
     FROM (SELECT clock_timestamp() AS at) AS instant";

async fn insert(
    conn: &mut PgConnection,
    challenge: u32,
    user: &str,
    session: &str,
    lasts: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(INSERT)
        .bind(id(challenge))
        .bind(user)
        .bind(session)
        .bind(lasts)
        .execute(conn)
        .await
}

#[tokio::test]
async fn step_ups_are_owned_by_scanpay_owner_with_rls_forced() {
    let mut conn = superuser().await;
    let (owner, enabled, forced): (String, bool, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(c.relowner)::text, c.relrowsecurity, c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'shared' AND c.relname = 'session_step_ups'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        (owner.as_str(), enabled, forced),
        ("scanpay_owner", true, true)
    );
}

#[tokio::test]
async fn a_user_steps_up_only_their_own_session_and_each_challenge_once() {
    let own = seed_user(1).await;
    let other = seed_user(2).await;
    let mut conn = producer("shared", Some(&own)).await;

    insert(&mut conn, 100, &own, &own, "5 minutes")
        .await
        .unwrap();
    assert_eq!(
        code(insert(&mut conn, 100, &own, &own, "5 minutes").await).as_deref(),
        Some("23505"),
        "a challenge steps up once"
    );
    assert_eq!(
        code(insert(&mut conn, 101, &other, &other, "5 minutes").await).as_deref(),
        Some("42501"),
        "another user's step-up"
    );
    assert_eq!(
        code(insert(&mut conn, 102, &own, &other, "5 minutes").await).as_deref(),
        Some("23503"),
        "another user's session, claimed as one's own"
    );
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.session_step_ups")
        .fetch_one(&mut producer("shared", Some(&other)).await)
        .await
        .unwrap();
    assert_eq!(visible, 0, "a user sees only their own step-ups");
}

#[tokio::test]
async fn a_step_up_lasts_at_most_fifteen_minutes_and_never_changes() {
    let own = seed_user(3).await;
    let mut conn = producer("shared", Some(&own)).await;
    assert_eq!(
        code(insert(&mut conn, 200, &own, &own, "16 minutes").await).as_deref(),
        Some("23514"),
        "too long"
    );
    assert_eq!(
        code(insert(&mut conn, 201, &own, &own, "0 seconds").await).as_deref(),
        Some("23514"),
        "already over"
    );
    insert(&mut conn, 202, &own, &own, "5 minutes")
        .await
        .unwrap();
    for statement in [
        "UPDATE shared.session_step_ups SET expires_at = expires_at + interval '1 minute'",
        "DELETE FROM shared.session_step_ups",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn organization_and_workflow_read_the_context_users_step_ups_through_the_view() {
    let own = seed_user(4).await;
    let other = seed_user(5).await;
    insert(
        &mut producer("shared", Some(&own)).await,
        300,
        &own,
        &own,
        "5 minutes",
    )
    .await
    .unwrap();
    insert(
        &mut producer("shared", Some(&other)).await,
        301,
        &other,
        &other,
        "5 minutes",
    )
    .await
    .unwrap();

    for domain in ["organization", "workflow"] {
        let mut conn = producer(domain, Some(&own)).await;
        let sessions: Vec<String> = sqlx::query_scalar(
            "SELECT session_id::text FROM shared.session_step_up_v1 \
             WHERE expires_at > clock_timestamp()",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            sessions,
            vec![own.clone()],
            "{domain} sees the context user's only"
        );
        assert_eq!(
            code(
                conn.execute(sqlx::raw_sql(
                    "SELECT count(*) FROM shared.session_step_ups"
                ))
                .await
            )
            .as_deref(),
            Some("42501"),
            "{domain} reads only the view"
        );
        let none: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.session_step_up_v1")
            .fetch_one(&mut producer(domain, None).await)
            .await
            .unwrap();
        assert_eq!(none, 0, "{domain} with no user context sees nothing");
    }
    assert_eq!(
        code(
            producer("retail", Some(&own))
                .await
                .execute(sqlx::raw_sql(
                    "SELECT count(*) FROM shared.session_step_up_v1"
                ))
                .await
        )
        .as_deref(),
        Some("42501"),
        "retail has no step-up command"
    );
}
