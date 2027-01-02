//! Step-up results (TEAM-05 and CR-5; decided by Mwapsam 19 Dec 2026: a
//! fresh signature from the session's sign-in device key over a one-time
//! server challenge, bound to one command and consumed by it once), against
//! real PostgreSQL with the real roles.
//!
//! `shared.step_up_results` holds one row per used challenge: its id is the
//! challenge's. Each is bound to a user, their session, the session's
//! organization, a command kind and that command's idempotency key, and
//! lasts at most 2 minutes. Sign-in's `AuthTx` writes it as
//! `shared_producer`. Organization's and workflow's commands consume it
//! through `shared.consume_step_up`, in their own transaction, once.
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

/// As `scanpay_app` acting as `<domain>_producer`, with `app.user_id` and
/// `app.organization_id` set if given.
async fn producer(domain: &str, user: Option<&str>, org: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(format!("{domain}_producer"))
        .execute(&mut conn)
        .await
        .unwrap();
    for (name, value) in [("app.user_id", user), ("app.organization_id", org)] {
        if let Some(value) = value {
            sqlx::query("SELECT set_config($1, $2, false)")
                .bind(name)
                .bind(value)
                .execute(&mut conn)
                .await
                .unwrap();
        }
    }
    conn
}

/// A user with a key and one live session in `org`, whose ids are the
/// user's; returns the id.
async fn seed_user(n: u32, org: &str) -> String {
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
         VALUES ($1::uuid, $1::uuid, $1::uuid, $2::uuid, $3, clock_timestamp() + interval '15 minutes', \
                 $4, $1::uuid, clock_timestamp() + interval '30 days', clock_timestamp())",
    )
    .bind(&user)
    .bind(org)
    .bind(hash)
    .bind(refresh)
    .execute(&mut conn)
    .await
    .unwrap();
    user
}

const INSERT: &str = "INSERT INTO shared.step_up_results \
     (id, user_id, session_id, organization_id, action, request_key, completed_at, expires_at) \
     SELECT $1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, $6::uuid, at, at + $7::interval \
     FROM (SELECT clock_timestamp() AS at) AS instant";

/// A step-up for `user`'s session (whose id is the user's) in `org`.
struct StepUp<'a> {
    challenge: u32,
    user: &'a str,
    session: &'a str,
    org: &'a str,
    action: &'a str,
    request: u32,
    lasts: &'a str,
}

impl<'a> StepUp<'a> {
    fn new(challenge: u32, user: &'a str, org: &'a str) -> Self {
        Self {
            challenge,
            user,
            session: user,
            org,
            action: "change_member_role",
            request: challenge + 10_000,
            lasts: "2 minutes",
        }
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
    ) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
        sqlx::query(INSERT)
            .bind(id(self.challenge))
            .bind(self.user)
            .bind(self.session)
            .bind(self.org)
            .bind(self.action)
            .bind(id(self.request))
            .bind(self.lasts)
            .execute(conn)
            .await
    }
}

async fn consume(
    conn: &mut PgConnection,
    session: &str,
    action: &str,
    request: u32,
    command_key: u32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT shared.consume_step_up($1::uuid, $2, $3::uuid, $4::uuid)")
        .bind(session)
        .bind(action)
        .bind(id(request))
        .bind(id(command_key))
        .fetch_one(conn)
        .await
}

#[tokio::test]
async fn step_up_results_are_owned_by_scanpay_owner_with_rls_forced() {
    let mut conn = superuser().await;
    let (owner, enabled, forced): (String, bool, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(c.relowner)::text, c.relrowsecurity, c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'shared' AND c.relname = 'step_up_results'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        (owner.as_str(), enabled, forced),
        ("scanpay_owner", true, true)
    );
    let (function_owner, definer): (String, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(p.proowner)::text, p.prosecdef FROM pg_proc p \
         JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname = 'shared' AND p.proname = 'consume_step_up'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!((function_owner.as_str(), definer), ("shared_auth", true));
}

/// Retail's commands take one too (slice 2f), and only the context user's.
#[tokio::test]
async fn retail_consumes_only_the_context_users_step_up() {
    let org = id(9_020);
    let own = seed_user(21, &org).await;
    let other = seed_user(22, &org).await;
    let mut conn = producer("shared", Some(&own), None).await;
    StepUp {
        action: "accept_held_sale",
        ..StepUp::new(2_100, &own, &org)
    }
    .insert(&mut conn)
    .await
    .unwrap();
    let mut retail = producer("retail", Some(&other), Some(&org)).await;
    assert!(
        !consume(&mut retail, &own, "accept_held_sale", 12_100, 1)
            .await
            .unwrap(),
        "another user's"
    );
    let mut retail = producer("retail", Some(&own), Some(&org)).await;
    for expected in [true, false] {
        let taken = consume(&mut retail, &own, "accept_held_sale", 12_100, 2).await;
        assert_eq!(taken.unwrap(), expected, "once");
    }
    let read = sqlx::query("SELECT 1 FROM shared.step_up_results")
        .execute(&mut retail)
        .await;
    assert_eq!(code(read).as_deref(), Some("42501"), "never read directly");
}

#[tokio::test]
async fn a_user_records_step_ups_only_for_their_own_session_in_its_organization() {
    let org = id(9_001);
    let own = seed_user(1, &org).await;
    let other = seed_user(2, &org).await;
    let mut conn = producer("shared", Some(&own), None).await;
    StepUp::new(100, &own, &org)
        .insert(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        code(StepUp::new(100, &own, &org).insert(&mut conn).await).as_deref(),
        Some("23505"),
        "a challenge is used once"
    );
    assert_eq!(
        code(
            StepUp {
                session: &other,
                ..StepUp::new(101, &other, &org)
            }
            .insert(&mut conn)
            .await
        )
        .as_deref(),
        Some("42501"),
        "another user's step-up"
    );
    assert_eq!(
        code(
            StepUp {
                session: &other,
                ..StepUp::new(102, &own, &org)
            }
            .insert(&mut conn)
            .await
        )
        .as_deref(),
        Some("23503"),
        "another user's session"
    );
    let elsewhere = id(9_002);
    assert_eq!(
        code(StepUp::new(103, &own, &elsewhere).insert(&mut conn).await).as_deref(),
        Some("23503"),
        "an organization the session didn't select"
    );
    StepUp {
        action: "change_member_status",
        ..StepUp::new(105, &own, &org)
    }
    .insert(&mut conn)
    .await
    .expect("suspending or removing an Owner takes a step-up (TEAM-05)");
    for (challenge, action) in (106..).zip([
        "accept_held_sale",
        "reject_held_sale",
        "resolve_held_sale",
        "accept_held_ticket_sale",
        "reject_held_ticket_sale",
    ]) {
        StepUp {
            action,
            ..StepUp::new(challenge, &own, &org)
        }
        .insert(&mut conn)
        .await
        .expect("deciding a held sale takes a step-up (slice 2f)");
    }
    assert_eq!(
        code(
            StepUp {
                action: "void_sale",
                ..StepUp::new(104, &own, &org)
            }
            .insert(&mut conn)
            .await
        )
        .as_deref(),
        Some("23514"),
        "a command with no step-up"
    );
    assert_eq!(
        code(
            sqlx::query(
                "INSERT INTO shared.step_up_results \
                 (id, user_id, session_id, organization_id, action, request_key, completed_at, \
                  expires_at, consumed_at, consumed_by_key) \
                 VALUES ($1::uuid, $2::uuid, $2::uuid, $3::uuid, 'invite_member', $1::uuid, \
                         clock_timestamp(), clock_timestamp() + interval '1 minute', \
                         clock_timestamp(), $1::uuid)",
            )
            .bind(id(105))
            .bind(&own)
            .bind(&org)
            .execute(&mut conn)
            .await
        )
        .as_deref(),
        Some("42501"),
        "a step-up is written unconsumed"
    );
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.step_up_results")
        .fetch_one(&mut producer("shared", Some(&other), None).await)
        .await
        .unwrap();
    assert_eq!(seen, 0, "another user sees none of them");
}

#[tokio::test]
async fn a_step_up_lasts_at_most_two_minutes_and_is_never_edited_or_deleted() {
    let org = id(9_003);
    let own = seed_user(3, &org).await;
    let mut conn = producer("shared", Some(&own), None).await;
    assert_eq!(
        code(
            StepUp {
                lasts: "3 minutes",
                ..StepUp::new(200, &own, &org)
            }
            .insert(&mut conn)
            .await
        )
        .as_deref(),
        Some("23514"),
        "too long"
    );
    assert_eq!(
        code(
            StepUp {
                lasts: "0 seconds",
                ..StepUp::new(201, &own, &org)
            }
            .insert(&mut conn)
            .await
        )
        .as_deref(),
        Some("23514"),
        "already over"
    );
    StepUp::new(202, &own, &org)
        .insert(&mut conn)
        .await
        .unwrap();
    for statement in [
        "UPDATE shared.step_up_results SET expires_at = expires_at + interval '1 minute'",
        "UPDATE shared.step_up_results SET consumed_at = clock_timestamp()",
        "DELETE FROM shared.step_up_results",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn team_05_a_command_consumes_its_matching_step_up_once() {
    let org = id(9_004);
    let own = seed_user(4, &org).await;
    let mut shared = producer("shared", Some(&own), None).await;
    StepUp::new(300, &own, &org)
        .insert(&mut shared)
        .await
        .unwrap();
    StepUp {
        action: "decide_approval",
        ..StepUp::new(301, &own, &org)
    }
    .insert(&mut shared)
    .await
    .unwrap();

    let mut organization = producer("organization", Some(&own), Some(&org)).await;
    assert!(
        consume(&mut organization, &own, "change_member_role", 10_300, 1)
            .await
            .unwrap()
    );
    assert!(
        !consume(&mut organization, &own, "change_member_role", 10_300, 2)
            .await
            .unwrap(),
        "consumed once"
    );
    let mut workflow = producer("workflow", Some(&own), Some(&org)).await;
    assert!(
        consume(&mut workflow, &own, "decide_approval", 10_301, 3)
            .await
            .unwrap()
    );

    let consumed_by: Vec<String> = sqlx::query_scalar(
        "SELECT consumed_by_key::text FROM shared.step_up_results \
         WHERE user_id = $1::uuid ORDER BY id",
    )
    .bind(&own)
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        consumed_by,
        vec![id(1), id(3)],
        "each names the command key that used it"
    );
}

#[tokio::test]
async fn a_step_up_for_another_action_request_session_or_organization_is_not_consumed() {
    let org = id(9_005);
    let own = seed_user(5, &org).await;
    let other = seed_user(6, &org).await;
    StepUp::new(400, &own, &org)
        .insert(&mut producer("shared", Some(&own), None).await)
        .await
        .unwrap();

    let mut organization = producer("organization", Some(&own), Some(&org)).await;
    for (session, action, request, why) in [
        (own.as_str(), "invite_member", 10_400, "another action"),
        (
            own.as_str(),
            "change_member_role",
            10_401,
            "another request",
        ),
        (
            other.as_str(),
            "change_member_role",
            10_400,
            "another session",
        ),
    ] {
        assert!(
            !consume(&mut organization, session, action, request, 1)
                .await
                .unwrap(),
            "{why}"
        );
    }
    let elsewhere = id(9_006);
    assert!(
        !consume(
            &mut producer("organization", Some(&own), Some(&elsewhere)).await,
            &own,
            "change_member_role",
            10_400,
            1
        )
        .await
        .unwrap(),
        "another organization"
    );
    assert!(
        !consume(
            &mut producer("organization", Some(&other), Some(&org)).await,
            &own,
            "change_member_role",
            10_400,
            1
        )
        .await
        .unwrap(),
        "another user"
    );
    assert!(
        !consume(
            &mut producer("organization", None, None).await,
            &own,
            "change_member_role",
            10_400,
            1
        )
        .await
        .unwrap(),
        "no context"
    );
    assert!(
        consume(&mut organization, &own, "change_member_role", 10_400, 1)
            .await
            .unwrap(),
        "still there for its own command"
    );
}

#[tokio::test]
async fn an_expired_step_up_or_one_whose_key_or_session_ended_is_not_consumed() {
    let org = id(9_007);
    let expired = seed_user(7, &org).await;
    let revoked_key = seed_user(8, &org).await;
    let ended = seed_user(9, &org).await;
    let mut admin = superuser().await;
    sqlx::query(
        "INSERT INTO shared.step_up_results \
         (id, user_id, session_id, organization_id, action, request_key, completed_at, expires_at) \
         SELECT $1::uuid, $2::uuid, $2::uuid, $3::uuid, 'change_member_role', $4::uuid, \
                at - interval '3 minutes', at - interval '1 minute' \
         FROM (SELECT clock_timestamp() AS at) AS instant",
    )
    .bind(id(500))
    .bind(&expired)
    .bind(&org)
    .bind(id(10_500))
    .execute(&mut admin)
    .await
    .unwrap();
    for (n, user) in [(501, &revoked_key), (502, &ended)] {
        StepUp::new(n, user, &org)
            .insert(&mut producer("shared", Some(user), None).await)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE shared.user_credentials SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(&revoked_key)
    .execute(&mut admin)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE shared.user_sessions SET revoked_at = clock_timestamp() WHERE id = $1::uuid",
    )
    .bind(&ended)
    .execute(&mut admin)
    .await
    .unwrap();
    for (n, user, why) in [
        (500, &expired, "expired"),
        (501, &revoked_key, "key revoked"),
        (502, &ended, "session ended"),
    ] {
        assert!(
            !consume(
                &mut producer("organization", Some(user), Some(&org)).await,
                user,
                "change_member_role",
                n + 10_000,
                1
            )
            .await
            .unwrap(),
            "{why}"
        );
    }
}

#[tokio::test]
async fn only_the_domains_with_a_step_up_consume_and_none_reads_the_table() {
    let org = id(9_008);
    let own = seed_user(10, &org).await;
    assert_eq!(
        code(
            consume(
                &mut producer("messaging", Some(&own), Some(&org)).await,
                &own,
                "change_member_role",
                1,
                1
            )
            .await
        )
        .as_deref(),
        Some("42501"),
        "messaging has no step-up command"
    );
    for domain in ["organization", "workflow", "retail"] {
        assert_eq!(
            code(
                producer(domain, Some(&own), Some(&org))
                    .await
                    .execute(sqlx::raw_sql("SELECT count(*) FROM shared.step_up_results"))
                    .await
            )
            .as_deref(),
            Some("42501"),
            "{domain} only consumes"
        );
    }
}
