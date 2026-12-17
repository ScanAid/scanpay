//! Users, identifiers, credentials, sessions and OTP challenges (04 §8.0.2;
//! 05 §4 authentication protocol), with ADR-017 A2's `shared_auth` lookup
//! functions, against real PostgreSQL with the real roles.
//!
//! Decided with the migration (owner, 17 Dec 2026): access tokens are opaque,
//! stored as hashes and checked in the database on every request; sign-in
//! looks up through `shared_auth` functions, then writes as `shared_producer`
//! with `app.user_id` set, under row-level security keyed to that user; OTP
//! challenges are reached only through two `shared_auth` functions.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses `scanpay_auth_test`.
//! Each test uses its own ids, so the tests can run in parallel.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

const TABLES: [&str; 5] = [
    "users",
    "user_identifiers",
    "user_credentials",
    "user_sessions",
    "otp_challenges",
];
const FUNCTIONS: [&str; 5] = [
    "request_otp",
    "verify_otp",
    "user_by_phone",
    "session_by_access_token",
    "session_by_refresh_token",
];

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_auth_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

fn phone(n: u32) -> String {
    format!("+2609700{n:05}")
}

/// 32 bytes standing in for a token or code hash computed in Rust.
fn hash(n: u32) -> Vec<u8> {
    let mut bytes = vec![0_u8; 28];
    bytes.extend_from_slice(&n.to_be_bytes());
    bytes
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// As `scanpay_app` acting as `<domain>_producer`, with `app.user_id` set if
/// given, as a sign-in transaction would after its lookup.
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

/// A user with a verified phone, an app key and one live session, written as
/// sign-in would write them. Returns the user id.
async fn seed_user(n: u32) -> String {
    let user = id(n);
    let mut conn = producer("shared", Some(&user)).await;
    sqlx::query(
        "INSERT INTO shared.users (id, display_name, status, created_at, version) \
         VALUES ($1::uuid, 'Test User', 'active', clock_timestamp(), 1)",
    )
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at) \
         VALUES ($1::uuid, 'phone', $2, clock_timestamp(), clock_timestamp())",
    )
    .bind(&user)
    .bind(phone(n))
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
    insert_session(&mut conn, n, &user, n, n + 1_000_000, "15 minutes")
        .await
        .unwrap();
    user
}

async fn insert_session(
    conn: &mut PgConnection,
    session: u32,
    user: &str,
    access: u32,
    refresh: u32,
    access_valid_for: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.user_sessions \
         (id, user_id, device_credential_id, organization_id, access_token_hash, access_expires_at, \
          refresh_token_hash, family_id, expires_at, created_at) \
         VALUES ($1::uuid, $2::uuid, $2::uuid, NULL, $3, clock_timestamp() + $5::interval, \
                 $4, $1::uuid, clock_timestamp() + interval '30 days', clock_timestamp())",
    )
    .bind(id(session))
    .bind(user)
    .bind(hash(access))
    .bind(hash(refresh))
    .bind(access_valid_for)
    .execute(conn)
    .await
}

#[tokio::test]
async fn auth_tables_are_owned_by_scanpay_owner_with_rls_forced() {
    let mut conn = superuser().await;
    for table in TABLES {
        let (owner, enabled, forced): (String, bool, bool) = sqlx::query_as(
            "SELECT pg_get_userbyid(c.relowner)::text, c.relrowsecurity, c.relforcerowsecurity \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'shared' AND c.relname = $1",
        )
        .bind(table)
        .fetch_one(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("shared.{table}: {e}"));
        assert_eq!(
            (owner.as_str(), enabled, forced),
            ("scanpay_owner", true, true),
            "shared.{table}"
        );
    }
}

/// ADR-017 A2: definer functions owned by `shared_auth`, with a fixed
/// `search_path`, callable by `shared_producer` only (the login role alone
/// reaches no schema).
#[tokio::test]
async fn auth_functions_are_definer_owned_by_shared_auth_for_shared_producer_only() {
    let mut conn = superuser().await;
    let unlimited: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname = 'shared' AND p.proname = 'issue_otp')",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert!(!unlimited, "issue_otp, which had no limits, is gone");
    for function in FUNCTIONS {
        let (owner, definer, config): (String, bool, Option<Vec<String>>) = sqlx::query_as(
            "SELECT pg_get_userbyid(p.proowner)::text, p.prosecdef, p.proconfig \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'shared' AND p.proname = $1",
        )
        .bind(function)
        .fetch_one(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("shared.{function}: {e}"));
        assert_eq!(
            (owner.as_str(), definer),
            ("shared_auth", true),
            "{function}"
        );
        assert_eq!(
            config.as_deref(),
            Some(&["search_path=pg_catalog".to_owned()][..]),
            "{function}"
        );
        for (role, allowed) in [
            ("shared_producer", true),
            ("retail_producer", false),
            ("scanpay_app", false),
            ("public", false),
        ] {
            let can: bool = sqlx::query_scalar(
                "SELECT has_function_privilege($1, p.oid, 'EXECUTE') \
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = 'shared' AND p.proname = $2",
            )
            .bind(role)
            .bind(function)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(can, allowed, "{role} EXECUTE {function}");
        }
    }
}

#[tokio::test]
async fn a_user_sees_and_writes_only_their_own_rows() {
    let own = seed_user(1).await;
    let other = seed_user(2).await;
    let mut conn = producer("shared", Some(&own)).await;
    for (table, column) in [
        ("users", "id"),
        ("user_identifiers", "user_id"),
        ("user_credentials", "user_id"),
        ("user_sessions", "user_id"),
    ] {
        let sql = match table {
            "users" => "SELECT array_agg(DISTINCT id::text) FROM shared.users",
            "user_identifiers" => {
                "SELECT array_agg(DISTINCT user_id::text) FROM shared.user_identifiers"
            }
            "user_credentials" => {
                "SELECT array_agg(DISTINCT user_id::text) FROM shared.user_credentials"
            }
            _ => "SELECT array_agg(DISTINCT user_id::text) FROM shared.user_sessions",
        };
        let visible: Option<Vec<String>> =
            sqlx::query_scalar(sql).fetch_one(&mut conn).await.unwrap();
        assert_eq!(visible, Some(vec![own.clone()]), "{table}.{column}");
    }
    assert_eq!(
        code(
            sqlx::query(
                "INSERT INTO shared.user_credentials (id, user_id, kind, public_key, created_at) \
                 VALUES ($1::uuid, $2::uuid, 'passkey', '\\x02'::bytea, clock_timestamp())",
            )
            .bind(id(3))
            .bind(&other)
            .execute(&mut conn)
            .await
        )
        .as_deref(),
        Some("42501"),
        "a credential for another user"
    );

    let mut no_context = producer("shared", None).await;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.users")
        .fetch_one(&mut no_context)
        .await
        .unwrap();
    assert_eq!(visible, 0, "no user context, no rows");
}

#[tokio::test]
async fn other_domains_reach_no_identity_table_or_function() {
    let mut conn = producer("retail", Some(&id(4))).await;
    for statement in [
        "SELECT count(*) FROM shared.users",
        "SELECT count(*) FROM shared.user_identifiers",
        "SELECT count(*) FROM shared.user_credentials",
        "SELECT count(*) FROM shared.user_sessions",
        "SELECT count(*) FROM shared.otp_challenges",
        "SELECT * FROM shared.user_by_phone('+260970000001')",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn otp_challenges_are_reached_only_through_functions() {
    let mut conn = producer("shared", Some(&id(5))).await;
    for statement in [
        "SELECT count(*) FROM shared.otp_challenges",
        "INSERT INTO shared.otp_challenges (id) VALUES (gen_random_uuid())",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn a_verified_phone_belongs_to_one_user_and_is_e164() {
    seed_user(6).await;
    let second = id(7);
    let mut conn = producer("shared", Some(&second)).await;
    sqlx::query(
        "INSERT INTO shared.users (id, status, created_at, version) \
         VALUES ($1::uuid, 'active', clock_timestamp(), 1)",
    )
    .bind(&second)
    .execute(&mut conn)
    .await
    .unwrap();
    let identify = |value: String| {
        sqlx::query(
            "INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at) \
             VALUES ($1::uuid, 'phone', $2, clock_timestamp(), clock_timestamp())",
        )
        .bind(second.clone())
        .bind(value)
    };
    assert_eq!(
        code(identify(phone(6)).execute(&mut conn).await).as_deref(),
        Some("23505"),
        "verified phone already taken"
    );
    assert_eq!(
        code(identify("0970000006".to_owned()).execute(&mut conn).await).as_deref(),
        Some("23514"),
        "not E.164"
    );
}

#[tokio::test]
async fn no_pin_credentials_until_adr_018() {
    let user = seed_user(8).await;
    let mut conn = producer("shared", Some(&user)).await;
    assert_eq!(
        code(
            sqlx::query(
                "INSERT INTO shared.user_credentials (id, user_id, kind, public_key, created_at) \
                 VALUES ($1::uuid, $2::uuid, 'pos_pin', '\\x03'::bytea, clock_timestamp())",
            )
            .bind(id(9))
            .bind(&user)
            .execute(&mut conn)
            .await
        )
        .as_deref(),
        Some("23514")
    );
}

/// Revocation, rotation and closing are final; a session's organization is
/// set when it is issued and never changes (R-01).
#[tokio::test]
async fn revocations_and_closure_are_final_and_session_organization_is_fixed() {
    let user = seed_user(10).await;
    let session = id(10);
    let mut conn = producer("shared", Some(&user)).await;

    assert_eq!(
        code(
            sqlx::query("UPDATE shared.user_sessions SET organization_id = gen_random_uuid() WHERE id = $1::uuid")
                .bind(&session)
                .execute(&mut conn)
                .await
        )
        .as_deref(),
        Some("42501"),
        "organization_id is never updated"
    );

    for (set, clear) in [
        (
            "UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
            "UPDATE shared.user_sessions SET revoked_at = NULL WHERE id = $1::uuid",
        ),
        (
            "UPDATE shared.user_sessions SET rotated_at = clock_timestamp() WHERE id = $1::uuid",
            "UPDATE shared.user_sessions SET rotated_at = NULL WHERE id = $1::uuid",
        ),
        (
            "UPDATE shared.user_credentials SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
            "UPDATE shared.user_credentials SET revoked_at = NULL WHERE id = $1::uuid",
        ),
    ] {
        sqlx::query(set)
            .bind(&session)
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            code(sqlx::query(clear).bind(&session).execute(&mut conn).await).as_deref(),
            Some("23514"),
            "{clear}"
        );
    }

    sqlx::query("UPDATE shared.users SET status = 'closed' WHERE id = $1::uuid")
        .bind(&user)
        .execute(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        code(
            sqlx::query("UPDATE shared.users SET status = 'active' WHERE id = $1::uuid")
                .bind(&user)
                .execute(&mut conn)
                .await
        )
        .as_deref(),
        Some("23514"),
        "closed is final"
    );
}

#[tokio::test]
async fn user_by_phone_finds_verified_identifiers_only() {
    let user = seed_user(11).await;
    let mut conn = producer("shared", None).await;
    let found: Option<(String, String)> =
        sqlx::query_as("SELECT user_id::text, status FROM shared.user_by_phone($1)")
            .bind(phone(11))
            .fetch_optional(&mut conn)
            .await
            .unwrap();
    assert_eq!(found, Some((user.clone(), "active".to_owned())));

    let mut own = producer("shared", Some(&user)).await;
    sqlx::query(
        "INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at) \
         VALUES ($1::uuid, 'phone', $2, NULL, clock_timestamp())",
    )
    .bind(&user)
    .bind(phone(12))
    .execute(&mut own)
    .await
    .unwrap();
    let unverified: Option<(String, String)> =
        sqlx::query_as("SELECT user_id::text, status FROM shared.user_by_phone($1)")
            .bind(phone(12))
            .fetch_optional(&mut conn)
            .await
            .unwrap();
    assert_eq!(unverified, None);
}

#[tokio::test]
async fn an_access_token_authenticates_only_while_live() {
    let user = seed_user(13).await;
    let mut lookup = producer("shared", None).await;
    let find = |token: u32| {
        sqlx::query_as::<_, (String, String, Option<String>, String)>(
            "SELECT session_id::text, user_id::text, organization_id::text, user_status \
             FROM shared.session_by_access_token($1)",
        )
        .bind(hash(token))
    };
    assert_eq!(
        find(13).fetch_optional(&mut lookup).await.unwrap(),
        Some((id(13), user.clone(), None, "active".to_owned()))
    );
    assert_eq!(
        find(999_999).fetch_optional(&mut lookup).await.unwrap(),
        None,
        "unknown"
    );

    let mut own = producer("shared", Some(&user)).await;
    insert_session(&mut own, 14, &user, 14, 1_000_014, "-1 second")
        .await
        .unwrap();
    assert_eq!(
        find(14).fetch_optional(&mut lookup).await.unwrap(),
        None,
        "expired"
    );

    for (session, column) in [(15_u32, "rotated_at"), (16, "revoked_at")] {
        insert_session(
            &mut own,
            session,
            &user,
            session,
            1_000_000 + session,
            "15 minutes",
        )
        .await
        .unwrap();
        let sql = match column {
            "rotated_at" => {
                "UPDATE shared.user_sessions SET rotated_at = clock_timestamp() WHERE id = $1::uuid"
            }
            _ => {
                "UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1::uuid"
            }
        };
        sqlx::query(sql)
            .bind(id(session))
            .execute(&mut own)
            .await
            .unwrap();
        assert_eq!(
            find(session).fetch_optional(&mut lookup).await.unwrap(),
            None,
            "{column}"
        );
    }
}

/// A refresh lookup returns rotated sessions too, so the server can detect
/// reuse of a spent refresh token and revoke the family (05 §4).
#[tokio::test]
async fn a_refresh_token_lookup_reports_rotation() {
    let user = seed_user(17).await;
    let mut own = producer("shared", Some(&user)).await;
    sqlx::query(
        "UPDATE shared.user_sessions SET rotated_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(id(17))
    .execute(&mut own)
    .await
    .unwrap();
    let mut lookup = producer("shared", None).await;
    let (session, owner, family, rotated): (String, String, String, bool) = sqlx::query_as(
        "SELECT session_id::text, user_id::text, family_id::text, rotated_at IS NOT NULL \
         FROM shared.session_by_refresh_token($1)",
    )
    .bind(hash(1_000_017))
    .fetch_one(&mut lookup)
    .await
    .unwrap();
    assert_eq!(
        (session, owner, family, rotated),
        (id(17), user, id(17), true)
    );
}

#[tokio::test]
async fn an_otp_verifies_once_with_at_most_five_attempts() {
    let mut conn = producer("shared", None).await;
    let issue = |challenge: u32, identifier: u32, valid_for: &'static str| {
        sqlx::query_scalar::<_, String>("SELECT shared.request_otp($1::uuid, $2, $3, $4::interval)")
            .bind(id(challenge))
            .bind(hash(identifier))
            .bind(hash(42))
            .bind(valid_for)
    };
    let verify = |challenge: u32, identifier: u32, attempt: u32| {
        sqlx::query_scalar::<_, String>("SELECT shared.verify_otp($1::uuid, $2, $3)")
            .bind(id(challenge))
            .bind(hash(identifier))
            .bind(hash(attempt))
    };

    assert_eq!(
        issue(20, 500, "5 minutes")
            .fetch_one(&mut conn)
            .await
            .unwrap(),
        "issued"
    );
    assert_eq!(
        verify(20, 501, 42).fetch_one(&mut conn).await.unwrap(),
        "invalid",
        "other phone"
    );
    assert_eq!(
        verify(20, 500, 42).fetch_one(&mut conn).await.unwrap(),
        "verified"
    );
    assert_eq!(
        verify(20, 500, 42).fetch_one(&mut conn).await.unwrap(),
        "used"
    );

    issue(21, 502, "5 minutes")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    for _ in 0..4 {
        assert_eq!(
            verify(21, 502, 7).fetch_one(&mut conn).await.unwrap(),
            "invalid"
        );
    }
    assert_eq!(
        verify(21, 502, 7).fetch_one(&mut conn).await.unwrap(),
        "locked"
    );
    assert_eq!(
        verify(21, 502, 42).fetch_one(&mut conn).await.unwrap(),
        "locked",
        "the right code after five failures"
    );

    issue(22, 503, "1 microsecond")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        verify(22, 503, 42).fetch_one(&mut conn).await.unwrap(),
        "expired"
    );

    assert_eq!(
        code(issue(23, 504, "11 minutes").fetch_one(&mut conn).await).as_deref(),
        Some("23514"),
        "no OTP lives longer than ten minutes"
    );
}

/// 60 s between codes for one phone, and at most 5 in an hour (05 §4,
/// Proposed 17 Dec 2026). Earlier challenges are seeded as superuser with
/// past times, since the cooldown stops issuing them quickly.
#[tokio::test]
async fn otp_requests_are_limited_per_phone() {
    let mut conn = producer("shared", None).await;
    let request = |challenge: u32, identifier: u32| {
        sqlx::query_scalar::<_, String>(
            "SELECT shared.request_otp($1::uuid, $2, $3, interval '5 minutes')",
        )
        .bind(id(challenge))
        .bind(hash(identifier))
        .bind(hash(42))
    };

    assert_eq!(
        request(30, 600).fetch_one(&mut conn).await.unwrap(),
        "issued"
    );
    assert_eq!(
        request(31, 600).fetch_one(&mut conn).await.unwrap(),
        "cooldown",
        "a second code within 60 s"
    );
    assert_eq!(
        request(32, 601).fetch_one(&mut conn).await.unwrap(),
        "issued",
        "another phone is not affected"
    );

    let mut admin = superuser().await;
    for (n, minutes_ago) in [(33, 50), (34, 40), (35, 30), (36, 20), (37, 10)] {
        sqlx::query(
            "INSERT INTO shared.otp_challenges \
             (id, identifier_hash, purpose, code_hash, created_at, expires_at) \
             VALUES ($1::uuid, $2, 'sign_in', $3, clock_timestamp() - $4::interval, \
                     clock_timestamp() - $4::interval + interval '5 minutes')",
        )
        .bind(id(n))
        .bind(hash(602))
        .bind(hash(42))
        .bind(format!("{minutes_ago} minutes"))
        .execute(&mut admin)
        .await
        .unwrap();
    }
    assert_eq!(
        request(38, 602).fetch_one(&mut conn).await.unwrap(),
        "rate_limited",
        "five codes in the last hour"
    );
    sqlx::query("UPDATE shared.otp_challenges SET created_at = created_at - interval '11 minutes', expires_at = expires_at - interval '11 minutes' WHERE id = $1::uuid")
        .bind(id(33))
        .execute(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        request(39, 602).fetch_one(&mut conn).await.unwrap(),
        "issued",
        "the oldest one left the hour"
    );
}
