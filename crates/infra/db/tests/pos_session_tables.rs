//! retail's till sessions and shared's cashier sessions (04 §8.0.2, §8.0.3,
//! §8.4; POS-01; R-10; DEC-37's safe default), against real PostgreSQL with
//! the real roles: `retail.till_sessions`, `retail.till_session_counts`,
//! `retail.cash_movements`, `shared.cashier_sessions`, the two contract views
//! between them and the `shared.cashier_by_token` lookup function. Their
//! commands are tested in the domain crates.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_pos_session_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_pos_session_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}
fn org(n: u32) -> String {
    id(0x0200_0000 + n)
}

async fn acting_as(role: &str, org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.organization_id', $2, false)",
    )
    .bind(role)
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

/// A till `n` in `org`, as superuser.
async fn seed_till(org: &str, n: u32) {
    sqlx::query(
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
         created_by_user_id, created_at, version) \
         VALUES ($1::uuid, $2::uuid, gen_random_uuid(), 'T' || $3::text, 'Till', 'active', 1, $1::uuid, \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(n.to_string())
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// A device `n` for till `till` in `org`, as superuser.
async fn seed_device(org: &str, n: u32, till: u32, status: &str) {
    sqlx::query(
        "INSERT INTO shared.devices \
         (id, organization_id, kind, till_ref, public_key, status, enrolled_by_user_id, \
          enrollment_code_id, enrolled_at, revoked_at, revoked_by_user_id, version) \
         VALUES ($1::uuid, $2::uuid, 'pos_terminal', $3::uuid, $1::bytea, $4, $1::uuid, $1::uuid, \
                 clock_timestamp(), CASE WHEN $4 = 'revoked' THEN clock_timestamp() END, \
                 CASE WHEN $4 = 'revoked' THEN $1::uuid END, 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(id(till))
    .bind(status)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// Opens till session `n` on till `till`, as retail's producer.
async fn open_session(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    till: u32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.till_sessions \
         (id, organization_id, till_id, device_ref, cashier_session_ref, opened_by_user_id, \
          currency, float_minor, state, opened_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $1::uuid, $1::uuid, $1::uuid, 'ZMW', 5000, 'open', \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(id(till))
    .execute(conn)
    .await
    .map(|_| ())
}

/// Starts cashier session `n` on device `device`, as shared's producer; the
/// token hash is derived from `n`. `age` backdates it.
async fn start_cashier(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    device: u32,
    age: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.cashier_sessions \
         (id, organization_id, device_id, till_ref, user_id, user_session_ref, method, \
          challenge_id, token_hash, state, started_at, last_seen_at, expires_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $3::uuid, $1::uuid, $1::uuid, 'session', $1::uuid, \
                 sha256($1::bytea), 'active', clock_timestamp() - $4::interval, \
                 clock_timestamp() - $4::interval, \
                 clock_timestamp() - $4::interval + interval '12 hours', 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(id(device))
    .bind(age)
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn the_session_tables_are_owned_by_scanpay_owner_and_force_row_level_security() {
    let tables: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT n.nspname || '.' || c.relname, pg_get_userbyid(c.relowner)::text, \
                c.relrowsecurity, c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'r' AND (n.nspname, c.relname) IN \
               (('retail', 'till_sessions'), ('retail', 'till_session_counts'), \
                ('retail', 'cash_movements'), ('shared', 'cashier_sessions')) \
         ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(tables.len(), 4, "{tables:?}");
    assert!(
        tables.iter().all(|t| t.1 == "scanpay_owner" && t.2 && t.3),
        "{tables:?}"
    );
    let views: Vec<(String, String)> = sqlx::query_as(
        "SELECT n.nspname || '.' || c.relname, pg_get_userbyid(c.relowner)::text \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind = 'v' AND c.relname IN ('till_session_v1', 'cashier_session_v1') \
           AND 'security_barrier=true' = ANY (c.reloptions) ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        views,
        [
            (
                "retail.till_session_v1".to_owned(),
                "retail_contract".to_owned()
            ),
            (
                "shared.cashier_session_v1".to_owned(),
                "shared_contract".to_owned()
            ),
        ]
    );
}

#[tokio::test]
async fn pos01_a_till_has_one_live_session_and_another_after_it_closes() {
    let o = org(1);
    seed_till(&o, 1).await;
    let mut retail = acting_as("retail_producer", &o).await;
    open_session(&mut retail, &o, 2, 1).await.unwrap();
    let second = open_session(&mut retail, &o, 3, 1).await;
    assert_eq!(
        code(second).as_deref(),
        Some("23505"),
        "one live session per till"
    );

    // Counting is still live.
    sqlx::query(
        "UPDATE retail.till_sessions SET state = 'counting', version = 2 WHERE id = $1::uuid",
    )
    .bind(id(2))
    .execute(&mut retail)
    .await
    .unwrap();
    assert_eq!(
        code(open_session(&mut retail, &o, 3, 1).await).as_deref(),
        Some("23505")
    );

    sqlx::query(
        "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 5000, \
         counted_cash_minor = 5000, variance_minor = 0, closed_at = clock_timestamp(), \
         closed_by_user_id = id, version = 3 WHERE id = $1::uuid",
    )
    .bind(id(2))
    .execute(&mut retail)
    .await
    .unwrap();
    open_session(&mut retail, &o, 3, 1).await.unwrap();
}

#[tokio::test]
async fn dec37_a_session_closes_only_with_no_variance_and_closed_is_final() {
    let o = org(2);
    seed_till(&o, 10).await;
    let mut retail = acting_as("retail_producer", &o).await;
    open_session(&mut retail, &o, 11, 10).await.unwrap();

    let close = |counted: i64, version: i32| {
        sqlx::query(
            "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 5000, \
             counted_cash_minor = $2, variance_minor = $2 - 5000, closed_at = clock_timestamp(), \
             closed_by_user_id = id, version = $3 WHERE id = $1::uuid",
        )
        .bind(id(11))
        .bind(counted)
        .bind(version)
    };
    let with_variance = close(4900, 2).execute(&mut retail).await;
    assert_eq!(
        code(with_variance).as_deref(),
        Some("23514"),
        "a variance needs approval"
    );
    let version_skipped = close(5000, 3).execute(&mut retail).await;
    assert_eq!(
        code(version_skipped).as_deref(),
        Some("23514"),
        "version moves by one"
    );
    close(5000, 2).execute(&mut retail).await.unwrap();

    let reopen = sqlx::query(
        "UPDATE retail.till_sessions SET state = 'open', version = 3 WHERE id = $1::uuid",
    )
    .bind(id(11))
    .execute(&mut retail)
    .await;
    assert_eq!(code(reopen).as_deref(), Some("23514"), "closed is final");
    let float = sqlx::query("UPDATE retail.till_sessions SET float_minor = 1 WHERE id = $1::uuid")
        .bind(id(11))
        .execute(&mut retail)
        .await;
    assert_eq!(
        code(float).as_deref(),
        Some("42501"),
        "the float is never edited"
    );
}

#[tokio::test]
async fn counts_and_cash_movements_are_append_only_and_stay_in_their_organization() {
    let (a, b) = (org(3), org(4));
    seed_till(&a, 20).await;
    let mut retail = acting_as("retail_producer", &a).await;
    open_session(&mut retail, &a, 21, 20).await.unwrap();
    sqlx::query(
        "INSERT INTO retail.cash_movements \
         (id, organization_id, till_session_id, kind, amount_minor, occurred_at) \
         VALUES ($1::uuid, $2::uuid, $1::uuid, 'float_in', 5000, clock_timestamp())",
    )
    .bind(id(21))
    .bind(&a)
    .execute(&mut retail)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retail.till_session_counts \
         (id, organization_id, till_session_id, counted_by_user_id, cashier_session_ref, \
          expected_cash_minor, counted_cash_minor, variance_minor, counted_at) \
         VALUES ($1::uuid, $2::uuid, $1::uuid, $1::uuid, $1::uuid, 5000, 4900, -100, \
                 clock_timestamp())",
    )
    .bind(id(21))
    .bind(&a)
    .execute(&mut retail)
    .await
    .unwrap();
    let wrong_variance = sqlx::query(
        "INSERT INTO retail.till_session_counts \
         (id, organization_id, till_session_id, counted_by_user_id, cashier_session_ref, \
          expected_cash_minor, counted_cash_minor, variance_minor, counted_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $1::uuid, $1::uuid, 5000, 4900, 0, \
                 clock_timestamp())",
    )
    .bind(id(22))
    .bind(&a)
    .bind(id(21))
    .execute(&mut retail)
    .await;
    assert_eq!(code(wrong_variance).as_deref(), Some("23514"));

    for sql in [
        "UPDATE retail.cash_movements SET amount_minor = 1",
        "DELETE FROM retail.cash_movements",
        "UPDATE retail.till_session_counts SET counted_cash_minor = 5000",
        "DELETE FROM retail.till_session_counts",
        "DELETE FROM retail.till_sessions",
    ] {
        assert_eq!(
            code(retail.execute(sql).await).as_deref(),
            Some("42501"),
            "{sql}"
        );
    }

    let mut other = acting_as("retail_producer", &b).await;
    for sql in [
        "SELECT count(*) FROM retail.till_sessions",
        "SELECT count(*) FROM retail.cash_movements",
        "SELECT count(*) FROM retail.till_session_counts",
    ] {
        let seen: i64 = sqlx::query_scalar(sql).fetch_one(&mut other).await.unwrap();
        assert_eq!(seen, 0, "{sql}: invisible to another organization");
    }
}

#[tokio::test]
async fn a_device_has_one_active_cashier_and_an_ended_session_stays_ended() {
    let (a, b) = (org(5), org(6));
    seed_device(&a, 30, 30, "active").await;
    let mut shared = acting_as("shared_producer", &a).await;
    start_cashier(&mut shared, &a, 31, 30, "0 seconds")
        .await
        .unwrap();
    let second = start_cashier(&mut shared, &a, 32, 30, "0 seconds").await;
    assert_eq!(
        code(second).as_deref(),
        Some("23505"),
        "one active cashier per device"
    );

    sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'ended', ended_at = clock_timestamp(), \
         ended_reason = 'replaced', version = 2 WHERE id = $1::uuid",
    )
    .bind(id(31))
    .execute(&mut shared)
    .await
    .unwrap();
    start_cashier(&mut shared, &a, 32, 30, "0 seconds")
        .await
        .unwrap();

    let revive = sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'active', ended_at = NULL, \
         ended_reason = NULL, version = 3 WHERE id = $1::uuid",
    )
    .bind(id(31))
    .execute(&mut shared)
    .await;
    assert_eq!(
        code(revive).as_deref(),
        Some("23514"),
        "an ended session stays ended"
    );
    let token = sqlx::query("UPDATE shared.cashier_sessions SET token_hash = sha256('x')")
        .execute(&mut shared)
        .await;
    assert_eq!(
        code(token).as_deref(),
        Some("42501"),
        "a token is never replaced"
    );
    let delete = shared.execute("DELETE FROM shared.cashier_sessions").await;
    assert_eq!(code(delete).as_deref(), Some("42501"));

    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.cashier_sessions")
        .fetch_one(&mut acting_as("shared_producer", &b).await)
        .await
        .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");
}

#[tokio::test]
async fn r10_each_domain_sees_the_others_sessions_only_through_its_view() {
    let (a, b) = (org(7), org(8));
    seed_till(&a, 40).await;
    seed_device(&a, 41, 40, "active").await;
    open_session(&mut acting_as("retail_producer", &a).await, &a, 42, 40)
        .await
        .unwrap();
    start_cashier(
        &mut acting_as("shared_producer", &a).await,
        &a,
        43,
        41,
        "0 seconds",
    )
    .await
    .unwrap();
    // Idle for three hours: still active in the table, not live.
    seed_device(&a, 44, 40, "active").await;
    start_cashier(
        &mut acting_as("shared_producer", &a).await,
        &a,
        45,
        44,
        "3 hours",
    )
    .await
    .unwrap();

    let mut shared = acting_as("shared_producer", &a).await;
    let live: Vec<(String, String)> =
        sqlx::query_as("SELECT till_id::text, state FROM retail.till_session_v1")
            .fetch_all(&mut shared)
            .await
            .unwrap();
    assert_eq!(live, [(id(40), "open".to_owned())]);
    let direct = sqlx::query("SELECT 1 FROM retail.till_sessions")
        .execute(&mut shared)
        .await;
    assert_eq!(code(direct).as_deref(), Some("42501"));

    let mut retail = acting_as("retail_producer", &a).await;
    let cashiers: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT id::text, live, device_status FROM shared.cashier_session_v1 ORDER BY id",
    )
    .fetch_all(&mut retail)
    .await
    .unwrap();
    assert_eq!(
        cashiers,
        [
            (id(43), true, "active".to_owned()),
            (id(45), false, "active".to_owned())
        ]
    );
    let direct = sqlx::query("SELECT 1 FROM shared.cashier_sessions")
        .execute(&mut retail)
        .await;
    assert_eq!(code(direct).as_deref(), Some("42501"));

    for (role, sql) in [
        (
            "retail_producer",
            "SELECT count(*) FROM retail.till_session_v1",
        ),
        (
            "shared_producer",
            "SELECT count(*) FROM shared.cashier_session_v1",
        ),
    ] {
        let other: i64 = sqlx::query_scalar(sql)
            .fetch_one(&mut acting_as(role, &b).await)
            .await
            .unwrap_or(0);
        assert_eq!(other, 0, "{role}: {sql}");
    }
    let payments = sqlx::query("SELECT 1 FROM shared.cashier_session_v1")
        .execute(&mut acting_as("payments_producer", &a).await)
        .await;
    assert_eq!(code(payments).as_deref(), Some("42501"));
}

#[tokio::test]
async fn cashier_by_token_finds_a_live_session_and_expires_an_idle_one() {
    let o = org(9);
    seed_device(&o, 50, 50, "active").await;
    seed_device(&o, 52, 50, "active").await;
    for user in [51, 53] {
        sqlx::query(
            "INSERT INTO shared.users (id, display_name, status, created_at, version) \
             VALUES ($1::uuid, 'Cashier', 'active', clock_timestamp(), 1)",
        )
        .bind(id(user))
        .execute(&mut superuser().await)
        .await
        .unwrap();
    }
    let mut shared = acting_as("shared_producer", &o).await;
    start_cashier(&mut shared, &o, 51, 50, "10 minutes")
        .await
        .unwrap();
    start_cashier(&mut shared, &o, 53, 52, "3 hours")
        .await
        .unwrap();

    let (owner, definer): (String, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(proowner)::text, prosecdef FROM pg_proc \
         WHERE oid = 'shared.cashier_by_token(bytea)'::regprocedure",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((owner.as_str(), definer), ("shared_auth", true));
    let retail = sqlx::query("SELECT * FROM shared.cashier_by_token(sha256('x'))")
        .execute(&mut acting_as("retail_producer", &o).await)
        .await;
    assert_eq!(
        code(retail).as_deref(),
        Some("42501"),
        "only shared may call it"
    );

    // As a sign-in transaction runs it: shared's producer, no context.
    let mut auth = acting_as("shared_producer", "").await;
    let found: Option<(String, String, String)> = sqlx::query_as(
        "SELECT cashier_session_id::text, device_id::text, till_ref::text \
         FROM shared.cashier_by_token(sha256($1::uuid::text::bytea))",
    )
    .bind(id(51))
    .fetch_optional(&mut auth)
    .await
    .unwrap();
    assert_eq!(found, Some((id(51), id(50), id(50))));
    let bumped: bool = sqlx::query_scalar(
        "SELECT last_seen_at > started_at + interval '9 minutes' FROM shared.cashier_sessions \
         WHERE id = $1::uuid",
    )
    .bind(id(51))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert!(bumped, "a request moves last_seen_at forward");

    let idle: Option<(String,)> = sqlx::query_as(
        "SELECT cashier_session_id::text FROM shared.cashier_by_token(sha256($1::uuid::text::bytea))",
    )
    .bind(id(53))
    .fetch_optional(&mut auth)
    .await
    .unwrap();
    assert_eq!(idle, None);
    let (state, reason): (String, String) = sqlx::query_as(
        "SELECT state, ended_reason FROM shared.cashier_sessions WHERE id = $1::uuid",
    )
    .bind(id(53))
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((state.as_str(), reason.as_str()), ("expired", "idle"));
}

#[tokio::test]
async fn a_session_is_revoked_by_a_manager_or_a_membership_change_and_for_no_other_reason() {
    let a = org(90);
    seed_till(&a, 90).await;
    seed_device(&a, 90, 90, "active").await;
    seed_device(&a, 91, 90, "active").await;
    seed_device(&a, 92, 90, "active").await;
    let mut shared = acting_as("shared_producer", &a).await;
    for (n, device) in [(93, 90), (94, 91), (95, 92)] {
        start_cashier(&mut shared, &a, n, device, "0 seconds")
            .await
            .unwrap();
    }
    for (n, reason) in [(93, "revoked"), (94, "membership_changed")] {
        sqlx::query(
            "UPDATE shared.cashier_sessions SET state = 'revoked', ended_at = clock_timestamp(), \
             ended_reason = $2, version = 2 WHERE id = $1::uuid",
        )
        .bind(id(n))
        .bind(reason)
        .execute(&mut shared)
        .await
        .unwrap();
    }
    let signed_out_as_revoked = sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'revoked', ended_at = clock_timestamp(), \
         ended_reason = 'signed_out', version = 2 WHERE id = $1::uuid",
    )
    .bind(id(95))
    .execute(&mut shared)
    .await;
    assert_eq!(code(signed_out_as_revoked).as_deref(), Some("23514"));
    let revoked_as_ended = sqlx::query(
        "UPDATE shared.cashier_sessions SET state = 'ended', ended_at = clock_timestamp(), \
         ended_reason = 'revoked', version = 2 WHERE id = $1::uuid",
    )
    .bind(id(95))
    .execute(&mut shared)
    .await;
    assert_eq!(code(revoked_as_ended).as_deref(), Some("23514"));
}

/// Slice 2 (ADR-018): a manager's PIN at a till decides an approval there,
/// so workflow checks the till's cashier session through the view, as retail
/// does. SELECT only, on that one view, to workflow only, and the view still
/// shows only the context organization's sessions.
#[tokio::test]
async fn slice_2_workflow_reads_the_cashier_session_view_and_no_other_domain_does() {
    let mut admin = superuser().await;
    for (role, expected) in [
        ("retail_producer", true),
        ("shared_producer", true),
        ("workflow_producer", true),
        ("organization_producer", false),
        ("commerce_producer", false),
        ("payments_producer", false),
        ("scanpay_app", false),
    ] {
        let granted: bool = sqlx::query_scalar(
            "SELECT has_table_privilege($1, 'shared.cashier_session_v1', 'SELECT')",
        )
        .bind(role)
        .fetch_one(&mut admin)
        .await
        .unwrap();
        assert_eq!(granted, expected, "{role}");
    }
    // SELECT only: nothing else on the view, and nothing on the tables
    // behind it.
    let privileges: Vec<String> = sqlx::query_scalar(
        "SELECT p FROM unnest(ARRAY['INSERT','UPDATE','DELETE','TRUNCATE','REFERENCES','TRIGGER']) p \
         WHERE has_table_privilege('workflow_producer', 'shared.cashier_session_v1', p)",
    )
    .fetch_all(&mut admin)
    .await
    .unwrap();
    assert!(privileges.is_empty(), "{privileges:?}");
    for table in ["shared.cashier_sessions", "shared.devices"] {
        let any: bool = sqlx::query_scalar(
            "SELECT has_table_privilege('workflow_producer', $1, 'SELECT') \
                 OR has_table_privilege('workflow_producer', $1, 'INSERT') \
                 OR has_table_privilege('workflow_producer', $1, 'UPDATE')",
        )
        .bind(table)
        .fetch_one(&mut admin)
        .await
        .unwrap();
        assert!(!any, "{table}");
    }

    // The same business only: a live session in one organization is seen
    // there and nowhere else.
    let (a, b) = (org(77), org(78));
    seed_till(&a, 770).await;
    seed_device(&a, 771, 770, "active").await;
    start_cashier(
        &mut acting_as("shared_producer", &a).await,
        &a,
        772,
        771,
        "0 seconds",
    )
    .await
    .unwrap();
    let own: Vec<String> = sqlx::query_scalar("SELECT id::text FROM shared.cashier_session_v1")
        .fetch_all(&mut acting_as("workflow_producer", &a).await)
        .await
        .unwrap();
    assert_eq!(own, [id(772)]);
    let other: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.cashier_session_v1")
        .fetch_one(&mut acting_as("workflow_producer", &b).await)
        .await
        .unwrap();
    assert_eq!(other, 0, "another organization sees none");
    let mut none = superuser().await;
    none.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_app; SET ROLE workflow_producer",
    ))
    .await
    .unwrap();
    let no_context: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.cashier_session_v1")
        .fetch_one(&mut none)
        .await
        .unwrap();
    assert_eq!(no_context, 0, "no organization context sees none");
}
