//! PIN sign-in at a till (slice 1; ADR-018 decided by Mwapsam 26 Dec 2026;
//! one PIN per person, a per-till limit of 10 wrong in 15 minutes then a
//! 15-minute pause, decided 27 Dec 2026), against real PostgreSQL with the
//! real roles:
//!
//! - `shared.member_pins`: one PIN hash a person, written only by that person;
//! - `shared.terminal_device`, `shared.pin_check` and `shared.pin_record`,
//!   the lookups a till's PIN sign-in runs before its command;
//! - PIN cashier sessions, which have no user session;
//! - members' names, visible to shared inside their own organization;
//! - organization's `member_home_branch_v1`.
//!
//! The commands are tested in `crates/domains/shared/tests/pin.rs`.
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_pin_tables_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

/// A well-formed argon2id hash; the database checks only its prefix.
const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_pin_tables_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

/// Logs in as `scanpay_app` and acts as `role` with the given context.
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

async fn seed_user(n: u32, name: &str) {
    sqlx::query(
        "INSERT INTO shared.users (id, display_name, status, created_at, version) \
         VALUES ($1::uuid, $2, 'active', clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(name)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// Organization `org` with its access head; its default branch comes with it.
async fn seed_organization(org: u32) {
    let mut conn = superuser().await;
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Test Ltd', 'active', $1::uuid, clock_timestamp(), 1)",
    )
    .bind(id(org))
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.org_access_heads (organization_id, aggregate_version, created_at) \
         VALUES ($1::uuid, 1, clock_timestamp())",
    )
    .bind(id(org))
    .execute(&mut conn)
    .await
    .unwrap();
}

/// User `user` as an active `role` of `org`, membership id `membership`.
async fn seed_member(org: u32, membership: u32, user: u32, role: &str) {
    let mut conn = superuser().await;
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO organization.memberships \
         (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'active', clock_timestamp(), false, 1)",
    )
    .bind(id(membership))
    .bind(id(org))
    .bind(id(user))
    .bind(role)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, to_status, \
          to_role_code, reason_code, actor_kind, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 1, 'activated', 'active', $3, \
                 'test', 'system', clock_timestamp())",
    )
    .bind(id(org))
    .bind(id(membership))
    .bind(role)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn default_branch(org: u32) -> String {
    sqlx::query_scalar(
        "SELECT id::text FROM shared.branches WHERE organization_id = $1::uuid AND is_default",
    )
    .bind(id(org))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

/// A PIN for user `user`, as superuser.
async fn seed_pin(user: u32) {
    sqlx::query(
        "INSERT INTO shared.member_pins (user_id, pin_hash, set_at, failed_attempts, version) \
         VALUES ($1::uuid, $2, clock_timestamp(), 0, 1)",
    )
    .bind(id(user))
    .bind(HASH)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

async fn producer() -> PgConnection {
    acting_as("shared_producer", None, None).await
}

async fn check(device: u32, user: u32) -> (String, Option<String>, Option<i32>) {
    sqlx::query_as(
        "SELECT outcome, pin_hash, retry_after FROM shared.pin_check($1::uuid, $2::uuid)",
    )
    .bind(id(device))
    .bind(id(user))
    .fetch_one(&mut producer().await)
    .await
    .unwrap()
}

async fn record(device: u32, user: Option<u32>, ok: bool) -> String {
    sqlx::query_scalar("SELECT shared.pin_record($1::uuid, $2::uuid, $3)")
        .bind(id(device))
        .bind(user.map(id))
        .bind(ok)
        .fetch_one(&mut producer().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_person_sets_and_reads_only_their_own_pin() {
    seed_user(1, "Chanda").await;
    seed_user(2, "Bwalya").await;
    let mut own = acting_as("shared_producer", Some(&id(1)), None).await;
    sqlx::query(
        "INSERT INTO shared.member_pins (user_id, pin_hash, set_at, failed_attempts, version) \
         VALUES ($1::uuid, $2, clock_timestamp(), 0, 1)",
    )
    .bind(id(1))
    .bind(HASH)
    .execute(&mut own)
    .await
    .unwrap();
    let someone_else = sqlx::query(
        "INSERT INTO shared.member_pins (user_id, pin_hash, set_at, failed_attempts, version) \
         VALUES ($1::uuid, $2, clock_timestamp(), 0, 1)",
    )
    .bind(id(2))
    .bind(HASH)
    .execute(&mut own)
    .await;
    assert_eq!(code(someone_else).as_deref(), Some("42501"));

    seed_pin(2).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.member_pins")
        .fetch_one(&mut own)
        .await
        .unwrap();
    assert_eq!(seen, 1, "only one's own");

    let not_a_hash =
        sqlx::query("UPDATE shared.member_pins SET pin_hash = '1234' WHERE user_id = $1::uuid")
            .bind(id(1))
            .execute(&mut own)
            .await;
    assert_eq!(
        code(not_a_hash).as_deref(),
        Some("23514"),
        "never a bare PIN"
    );

    for role in ["retail_producer", "organization_producer"] {
        let mut other = acting_as(role, Some(&id(1)), None).await;
        let read = sqlx::query("SELECT 1 FROM shared.member_pins")
            .execute(&mut other)
            .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
}

#[tokio::test]
async fn five_wrong_pins_lock_only_that_pin_and_a_right_one_resets_the_count() {
    seed_user(11, "Mutale").await;
    seed_pin(11).await;
    let (outcome, hash, _) = check(12, 11).await;
    assert_eq!((outcome.as_str(), hash.as_deref()), ("check", Some(HASH)));

    for _ in 0..3 {
        assert_eq!(record(12, Some(11), false).await, "wrong");
    }
    assert_eq!(record(12, Some(11), true).await, "ok");
    for _ in 0..4 {
        assert_eq!(record(13, Some(11), false).await, "wrong");
    }
    assert_eq!(
        record(13, Some(11), false).await,
        "locked",
        "the fifth in a row"
    );
    let (outcome, hash, _) = check(14, 11).await;
    assert_eq!(
        (outcome.as_str(), hash.as_deref()),
        ("locked", None),
        "on every till"
    );

    let status: String = sqlx::query_scalar("SELECT status FROM shared.users WHERE id = $1::uuid")
        .bind(id(11))
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(status, "active", "the account is untouched");
}

#[tokio::test]
async fn no_pin_is_not_set_and_a_failure_for_no_one_still_counts_on_the_till() {
    seed_user(21, "Kunda").await;
    let (outcome, hash, _) = check(22, 21).await;
    assert_eq!((outcome.as_str(), hash.as_deref()), ("not_set", None));
    assert_eq!(record(22, None, false).await, "wrong");
    let failures: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shared.pin_failures WHERE device_id = $1::uuid")
            .bind(id(22))
            .fetch_one(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(failures, 1);
}

#[tokio::test]
async fn pin_states_shows_only_whether_each_person_has_a_pin_and_if_it_is_locked() {
    seed_user(111, "Set").await;
    seed_user(112, "Locked").await;
    seed_user(113, "None").await;
    seed_pin(111).await;
    seed_pin(112).await;
    for _ in 0..5 {
        record(114, Some(112), false).await;
    }
    let mut states: Vec<(String, bool)> = sqlx::query_as(
        "SELECT user_id::text, locked FROM shared.pin_states(ARRAY[$1::uuid, $2::uuid, $3::uuid])",
    )
    .bind(id(111))
    .bind(id(112))
    .bind(id(113))
    .fetch_all(&mut producer().await)
    .await
    .unwrap();
    states.sort();
    assert_eq!(states, vec![(id(111), false), (id(112), true)]);
}

#[tokio::test]
async fn ten_wrong_pins_on_one_till_pause_it_for_fifteen_minutes() {
    for user in 31..=41 {
        seed_user(user, "Staff").await;
        seed_pin(user).await;
    }
    for user in 31..=39 {
        assert_eq!(record(50, Some(user), false).await, "wrong");
    }
    assert_eq!(check(50, 40).await.0, "check", "nine is not ten");
    assert_eq!(record(50, Some(40), false).await, "wrong");
    let (outcome, hash, retry) = check(50, 41).await;
    assert_eq!((outcome.as_str(), hash.as_deref()), ("paused", None));
    let retry = retry.unwrap();
    assert!((890..=900).contains(&retry), "{retry}");
    assert_eq!(check(51, 41).await.0, "check", "another till is not paused");

    // Once the last failure is 15 minutes old, the till is free again.
    sqlx::query(
        "UPDATE shared.pin_failures SET failed_at = failed_at - interval '16 minutes' \
         WHERE device_id = $1::uuid",
    )
    .bind(id(50))
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(check(50, 41).await.0, "check");
}

#[tokio::test]
async fn only_shared_producer_runs_the_pin_lookups() {
    for role in ["retail_producer", "organization_producer"] {
        let mut conn = acting_as(role, None, None).await;
        for sql in [
            "SELECT * FROM shared.terminal_device($1::uuid)",
            "SELECT * FROM shared.pin_check($1::uuid, $1::uuid)",
            "SELECT shared.pin_record($1::uuid, $1::uuid, false)",
            "SELECT * FROM shared.pin_states(ARRAY[$1::uuid])",
        ] {
            let ran = sqlx::query(sql).bind(id(60)).execute(&mut conn).await;
            assert_eq!(code(ran).as_deref(), Some("42501"), "{role}: {sql}");
        }
        let read = sqlx::query("SELECT 1 FROM shared.pin_failures")
            .execute(&mut conn)
            .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
    let mut conn = producer().await;
    let read = sqlx::query("SELECT 1 FROM shared.pin_failures")
        .execute(&mut conn)
        .await;
    assert_eq!(
        code(read).as_deref(),
        Some("42501"),
        "not even shared's producer"
    );
}

#[tokio::test]
async fn terminal_device_finds_a_device_with_no_context() {
    seed_organization(70).await;
    let till = id(71);
    sqlx::query(
        "INSERT INTO shared.devices \
         (id, organization_id, kind, till_ref, public_key, status, enrolled_by_user_id, \
          enrollment_code_id, enrolled_at, version) \
         VALUES ($1::uuid, $2::uuid, 'pos_terminal', $3::uuid, '\\x0102'::bytea, 'active', \
                 $2::uuid, $1::uuid, clock_timestamp(), 1)",
    )
    .bind(id(72))
    .bind(id(70))
    .bind(&till)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    let found: (String, String, String) = sqlx::query_as(
        "SELECT organization_id::text, status, till_ref::text FROM shared.terminal_device($1::uuid)",
    )
    .bind(id(72))
    .fetch_one(&mut producer().await)
    .await
    .unwrap();
    assert_eq!(found, (id(70), "active".to_owned(), till));
    let none = sqlx::query("SELECT * FROM shared.terminal_device($1::uuid)")
        .bind(id(73))
        .fetch_optional(&mut producer().await)
        .await
        .unwrap();
    assert!(none.is_none());
}

#[tokio::test]
async fn a_pin_cashier_session_has_no_user_session_and_a_session_one_does() {
    let insert = |n: u32, method: &'static str, user_session: Option<String>| async move {
        sqlx::query(
            "INSERT INTO shared.cashier_sessions \
             (id, organization_id, device_id, till_ref, user_id, user_session_ref, method, \
              challenge_id, token_hash, state, started_at, last_seen_at, expires_at, version) \
             VALUES ($1::uuid, $1::uuid, $1::uuid, $1::uuid, $1::uuid, $2::uuid, $3, $1::uuid, \
                     sha256($1::text::bytea), 'active', clock_timestamp(), clock_timestamp(), \
                     clock_timestamp() + interval '12 hours', 1)",
        )
        .bind(id(n))
        .bind(user_session)
        .bind(method)
        .execute(&mut superuser().await)
        .await
    };
    assert!(insert(80, "pin", None).await.is_ok());
    assert!(insert(81, "session", Some(id(1))).await.is_ok());
    assert_eq!(
        code(insert(82, "pin", Some(id(1))).await).as_deref(),
        Some("23514")
    );
    assert_eq!(
        code(insert(83, "session", None).await).as_deref(),
        Some("23514")
    );
    assert_eq!(
        code(insert(84, "badge", None).await).as_deref(),
        Some("23514")
    );

    // An API from before the migration names no method: its sign-in, with a
    // user session, is a `session` one; without one it's refused.
    let older = |n: u32, user_session: Option<String>| async move {
        sqlx::query(
            "INSERT INTO shared.cashier_sessions \
             (id, organization_id, device_id, till_ref, user_id, user_session_ref, \
              challenge_id, token_hash, state, started_at, last_seen_at, expires_at, version) \
             VALUES ($1::uuid, $1::uuid, $1::uuid, $1::uuid, $1::uuid, $2::uuid, $1::uuid, \
                     sha256($1::text::bytea), 'active', clock_timestamp(), clock_timestamp(), \
                     clock_timestamp() + interval '12 hours', 1) RETURNING method",
        )
        .bind(id(n))
        .bind(user_session)
        .fetch_one(&mut superuser().await)
        .await
        .map(|row| sqlx::Row::get::<String, _>(&row, 0))
    };
    assert_eq!(older(85, Some(id(1))).await.unwrap(), "session");
    assert_eq!(code(older(86, None).await).as_deref(), Some("23514"));
}

#[tokio::test]
async fn shared_sees_the_names_of_its_organizations_members_only() {
    seed_organization(90).await;
    seed_organization(91).await;
    seed_user(92, "Here").await;
    seed_user(93, "Elsewhere").await;
    seed_member(90, 94, 92, "owner").await;
    seed_member(91, 95, 93, "owner").await;
    let mut conn = acting_as("shared_producer", None, Some(&id(90))).await;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT display_name FROM shared.users WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(id(92))
    .bind(id(93))
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(names, vec!["Here".to_owned()]);
    let mut none = producer().await;
    let names: Vec<String> = sqlx::query_scalar("SELECT display_name FROM shared.users")
        .fetch_all(&mut none)
        .await
        .unwrap();
    assert!(names.is_empty(), "no organization, no one else's name");
}

#[tokio::test]
async fn member_home_branch_v1_shows_the_context_organizations_home_branches() {
    seed_organization(100).await;
    seed_organization(101).await;
    seed_member(100, 102, 103, "owner").await;
    seed_member(101, 104, 105, "owner").await;
    for (org, membership) in [(100, 102), (101, 104)] {
        sqlx::query(
            "INSERT INTO organization.member_home_branches \
             (membership_id, organization_id, branch_ref, set_by_user_id, set_at) \
             VALUES ($1::uuid, $2::uuid, $3::uuid, $2::uuid, clock_timestamp())",
        )
        .bind(id(membership))
        .bind(id(org))
        .bind(default_branch(org).await)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    }
    let mut conn = acting_as("shared_producer", None, Some(&id(100))).await;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT user_id::text, home_branch_id::text FROM organization.member_home_branch_v1",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(rows, vec![(id(103), default_branch(100).await)]);
}

/// Slice 2 part 3 (decided by Mwapsam 27 Dec 2026): a manager's PIN at a
/// till unlocks another member's locked PIN. `pin_unlock` only clears the
/// lock, and only for a live member of the context organization who can
/// operate tills, never the context user's own PIN; who may unlock whose
/// (roles) is shared's command. Only shared's producer runs it.
#[tokio::test]
async fn pin_unlock_clears_only_a_context_members_lock_never_ones_own() {
    let org = 120;
    seed_organization(org).await;
    seed_organization(121).await;
    for (o, owner) in [(org, 128), (121, 129)] {
        seed_user(owner, "Owner").await;
        seed_member(o, owner + 1000, owner, "owner").await;
    }
    for (user, role) in [(122, "manager"), (123, "cashier"), (124, "viewer")] {
        seed_user(user, "Staff").await;
        seed_member(org, user + 1000, user, role).await;
        seed_pin(user).await;
    }
    seed_user(125, "Elsewhere").await;
    seed_member(121, 1125, 125, "cashier").await;
    seed_pin(125).await;
    for user in [122, 123, 124, 125] {
        for _ in 0..5 {
            record(126, Some(user), false).await;
        }
    }
    let manager = id(122);
    let unlock = |user: u32| {
        let manager = manager.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT shared.pin_unlock($1::uuid)")
                .bind(id(user))
                .fetch_one(&mut acting_as("shared_producer", Some(&manager), Some(&id(120))).await)
                .await
                .unwrap()
        }
    };
    assert_eq!(unlock(123).await, "unlocked");
    let (attempts, locked): (i32, Option<String>) = sqlx::query_as(
        "SELECT failed_attempts, locked_at::text FROM shared.member_pins WHERE user_id = $1::uuid",
    )
    .bind(id(123))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((attempts, locked), (0, None));
    assert_eq!(unlock(123).await, "not_locked");
    assert_eq!(unlock(122).await, "own_pin", "never one's own");
    assert_eq!(
        unlock(124).await,
        "not_member",
        "a viewer doesn't operate tills"
    );
    assert_eq!(
        unlock(125).await,
        "not_member",
        "another organization's member"
    );
    assert_eq!(unlock(127).await, "not_member", "no such person");
    let still: Option<String> = sqlx::query_scalar(
        "SELECT locked_at::text FROM shared.member_pins WHERE user_id = $1::uuid",
    )
    .bind(id(125))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert!(still.is_some(), "another organization's lock stays");

    for role in [
        "retail_producer",
        "organization_producer",
        "workflow_producer",
    ] {
        let ran = sqlx::query("SELECT shared.pin_unlock($1::uuid)")
            .bind(id(123))
            .execute(&mut acting_as(role, Some(&id(122)), Some(&id(120))).await)
            .await;
        assert_eq!(code(ran).as_deref(), Some("42501"), "{role}");
    }
}
