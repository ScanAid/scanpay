//! Variance approval (DEC-37's safe default: every variance is approved; R7;
//! decided by Mwapsam 19 Dec 2026), against real PostgreSQL with the real
//! roles: workflow's `approval_requests` and `command_keys`, and retail's
//! `till_sessions`, which closes with a variance only with the approval that
//! allowed it. Their commands are tested in the domain crates.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_approval_test`. Each test uses its own ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_approval_test"))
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

/// A pending variance approval `n` in `org` for till session `session`.
async fn request(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    session: u32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'till_variance', $3::uuid, $1::uuid, 'ZMW', -500, \
                 $3::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(id(session))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn the_workflow_tables_are_owned_by_scanpay_owner_and_force_row_level_security() {
    let tables: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text, c.relrowsecurity, \
                c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'workflow' AND c.relkind = 'r' ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        ["approval_requests", "command_keys"]
    );
    assert!(
        tables.iter().all(|t| t.1 == "scanpay_owner" && t.2 && t.3),
        "{tables:?}"
    );
}

#[tokio::test]
async fn one_pending_approval_per_subject_decided_once_with_a_reason() {
    let a = org(1);
    let mut workflow = acting_as("workflow_producer", &a).await;
    request(&mut workflow, &a, 1, 100).await.unwrap();
    assert_eq!(
        code(request(&mut workflow, &a, 2, 100).await).as_deref(),
        Some("23505"),
        "one pending approval per till session"
    );
    request(&mut workflow, &a, 3, 101).await.unwrap();

    let no_reason = sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'approved', \
         decided_by_user_id = $2::uuid, decided_at = clock_timestamp(), version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(1))
    .bind(id(900))
    .execute(&mut workflow)
    .await;
    assert_eq!(code(no_reason).as_deref(), Some("23514"));
    sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'approved', \
         decided_by_user_id = $2::uuid, decided_at = clock_timestamp(), \
         reason = 'counted twice', version = 2 WHERE id = $1::uuid",
    )
    .bind(id(1))
    .bind(id(900))
    .execute(&mut workflow)
    .await
    .unwrap();
    let again = sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'rejected', version = 3 \
         WHERE id = $1::uuid",
    )
    .bind(id(1))
    .execute(&mut workflow)
    .await;
    assert_eq!(code(again).as_deref(), Some("23514"), "decided once");
    // A decided approval frees its subject for the next count's request.
    request(&mut workflow, &a, 4, 100).await.unwrap();

    sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'superseded', \
         decided_at = clock_timestamp(), version = 2 WHERE id = $1::uuid",
    )
    .bind(id(3))
    .execute(&mut workflow)
    .await
    .unwrap();

    let mut admin = superuser().await;
    let amount = sqlx::query(
        "UPDATE workflow.approval_requests SET amount_minor = 0, status = 'rejected', \
         decided_by_user_id = id, decided_at = clock_timestamp(), reason = 'x', version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(4))
    .execute(&mut admin)
    .await;
    assert_eq!(
        code(amount).as_deref(),
        Some("23514"),
        "only the decision changes, even as superuser"
    );
}

#[tokio::test]
async fn r08_workflow_sees_only_its_session_organization_and_never_deletes() {
    let (a, b) = (org(10), org(11));
    let mut in_a = acting_as("workflow_producer", &a).await;
    request(&mut in_a, &a, 10, 110).await.unwrap();
    assert!(request(&mut in_a, &b, 11, 111).await.is_err());
    let mut in_b = acting_as("workflow_producer", &b).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow.approval_requests")
        .fetch_one(&mut in_b)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    let deleted = in_a.execute("DELETE FROM workflow.approval_requests").await;
    assert_eq!(code(deleted).as_deref(), Some("42501"));
}

/// A till and a till session `n` in `org` held in counting, as superuser.
async fn counting_session(org: &str, n: u32) {
    let mut admin = superuser().await;
    sqlx::query(
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
         created_by_user_id, created_at, version) \
         VALUES ($1::uuid, $2::uuid, gen_random_uuid(), 'T' || $3::text, 'Till', 'active', 1, $1::uuid, \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(n.to_string())
    .execute(&mut admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retail.till_sessions \
         (id, organization_id, till_id, device_ref, cashier_session_ref, opened_by_user_id, \
          currency, float_minor, state, opened_at, version) \
         VALUES ($1::uuid, $2::uuid, $1::uuid, $1::uuid, $1::uuid, $1::uuid, 'ZMW', 1000, \
                 'counting', clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .execute(&mut admin)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_till_session_closes_with_a_variance_only_with_its_approval() {
    let a = org(20);
    counting_session(&a, 20).await;
    counting_session(&a, 21).await;
    let mut retail = acting_as("retail_producer", &a).await;
    let close = "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 1000, \
         counted_cash_minor = 900, variance_minor = -100, variance_approval_ref = $2::uuid, \
         closed_at = clock_timestamp(), closed_by_user_id = $1::uuid, version = 2 \
         WHERE id = $1::uuid";
    let unapproved = sqlx::query(close)
        .bind(id(20))
        .bind(None::<String>)
        .execute(&mut retail)
        .await;
    assert_eq!(code(unapproved).as_deref(), Some("23514"));
    sqlx::query(close)
        .bind(id(20))
        .bind(id(920))
        .execute(&mut retail)
        .await
        .unwrap();
    let wrong_sum = sqlx::query(
        "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 1000, \
         counted_cash_minor = 900, variance_minor = -50, variance_approval_ref = $2::uuid, \
         closed_at = clock_timestamp(), closed_by_user_id = $1::uuid, version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(21))
    .bind(id(921))
    .execute(&mut retail)
    .await;
    assert_eq!(code(wrong_sum).as_deref(), Some("23514"));
    let ref_while_counting = sqlx::query(
        "UPDATE retail.till_sessions SET variance_approval_ref = $2::uuid WHERE id = $1::uuid",
    )
    .bind(id(21))
    .bind(id(921))
    .execute(&mut retail)
    .await;
    assert!(
        ref_while_counting.is_err(),
        "only a closing session takes one"
    );
}

#[tokio::test]
async fn a_cash_refund_is_a_kind_of_approval_request() {
    let a = org(40);
    let mut workflow = acting_as("workflow_producer", &a).await;
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'cash_refund', $1::uuid, $1::uuid, 'ZMW', 1500, \
                 $1::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(4000))
    .bind(&a)
    .execute(&mut workflow)
    .await
    .unwrap();
    let unknown = sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'refund', $1::uuid, $1::uuid, 'ZMW', 1500, \
                 $1::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(4001))
    .bind(&a)
    .execute(&mut workflow)
    .await;
    assert_eq!(code(unknown).as_deref(), Some("23514"));
}

#[tokio::test]
async fn v2_a_ticket_refund_is_a_kind_of_approval_request() {
    let a = org(41);
    let mut workflow = acting_as("workflow_producer", &a).await;
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'ticket_refund', $1::uuid, $1::uuid, 'ZMW', 1500, \
                 $1::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(4100))
    .bind(&a)
    .execute(&mut workflow)
    .await
    .unwrap();
}

#[tokio::test]
async fn v5_a_bill_refund_is_a_kind_of_approval_request() {
    let a = org(42);
    let mut workflow = acting_as("workflow_producer", &a).await;
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'bill_refund', $1::uuid, $1::uuid, 'ZMW', 1500, \
                 $1::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(4200))
    .bind(&a)
    .execute(&mut workflow)
    .await
    .unwrap();
}

/// A `member_role_change` approval `n` in `org` with the given amount
/// columns and subject user.
async fn role_change_request(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    money: Option<(&str, i64)>,
    subject_user: Option<u32>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          subject_user_id, requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'member_role_change', $1::uuid, $1::uuid, $3, $4, \
                 $5::uuid, $6::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(money.map(|m| m.0))
    .bind(money.map(|m| m.1))
    .bind(subject_user.map(id))
    .bind(id(9_999))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn team_05_a_member_role_change_is_a_kind_of_approval_request_with_no_amount() {
    let a = org(50);
    let mut workflow = acting_as("workflow_producer", &a).await;
    role_change_request(&mut workflow, &a, 5000, None, Some(5100))
        .await
        .unwrap();
    role_change_request(&mut workflow, &a, 5001, None, None)
        .await
        .unwrap();
    assert_eq!(
        code(role_change_request(&mut workflow, &a, 5002, Some(("ZMW", 100)), None).await)
            .as_deref(),
        Some("23514"),
        "a role change carries no amount"
    );
    let no_amount_refund = sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, requested_by_user_id, status, \
          created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'cash_refund', $1::uuid, $1::uuid, $1::uuid, 'pending', \
                 clock_timestamp(), 1)",
    )
    .bind(id(5003))
    .bind(&a)
    .execute(&mut workflow)
    .await;
    assert_eq!(
        code(no_amount_refund).as_deref(),
        Some("23514"),
        "a refund has one"
    );
    let subject_on_refund = sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          subject_user_id, requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, 'cash_refund', $1::uuid, $1::uuid, 'ZMW', 100, \
                 $1::uuid, $1::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(5004))
    .bind(&a)
    .execute(&mut workflow)
    .await;
    assert_eq!(
        code(subject_on_refund).as_deref(),
        Some("23514"),
        "only a role change names a subject user"
    );
    let moved = sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'approved', \
         decided_by_user_id = $2::uuid, decided_at = clock_timestamp(), reason = 'ok', \
         subject_user_id = $2::uuid, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(5000))
    .bind(id(900))
    .execute(&mut workflow)
    .await;
    assert_eq!(
        code(moved).as_deref(),
        Some("42501"),
        "no runtime role may change the subject user"
    );
}

/// A request of `kind` with `ends_membership` as given, as workflow's
/// producer opens one.
async fn ending_request(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    kind: &str,
    ends_membership: Option<bool>,
) -> Result<(), sqlx::Error> {
    let money = kind == "cash_refund";
    sqlx::query(
        "INSERT INTO workflow.approval_requests \
         (id, organization_id, kind, subject_id, subject_ref, currency, amount_minor, \
          subject_user_id, ends_membership, requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, $1::uuid, $1::uuid, $4, $5, $6::uuid, \
                 coalesce($7, false), $8::uuid, 'pending', clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(kind)
    .bind(money.then_some("ZMW"))
    .bind(money.then_some(100_i64))
    .bind((!money).then(|| id(n + 1)))
    .bind(ends_membership)
    .bind(id(9_999))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn team_05_ends_membership_is_set_when_the_request_opens_and_never_changes() {
    let a = org(51);
    let mut workflow = acting_as("workflow_producer", &a).await;
    ending_request(&mut workflow, &a, 5200, "member_role_change", Some(true))
        .await
        .unwrap();
    ending_request(&mut workflow, &a, 5210, "member_role_change", None)
        .await
        .unwrap();
    let default: bool = sqlx::query_scalar(
        "SELECT ends_membership FROM workflow.approval_requests WHERE id = $1::uuid",
    )
    .bind(id(5210))
    .fetch_one(&mut workflow)
    .await
    .unwrap();
    assert!(!default, "false unless the request ends a membership");
    assert_eq!(
        code(ending_request(&mut workflow, &a, 5220, "cash_refund", Some(true)).await).as_deref(),
        Some("23514"),
        "only a member role change can end a membership"
    );

    // The producer may not even try: its UPDATE reaches the decision columns.
    let by_producer = sqlx::query(
        "UPDATE workflow.approval_requests SET ends_membership = false WHERE id = $1::uuid",
    )
    .bind(id(5200))
    .execute(&mut workflow)
    .await;
    assert_eq!(code(by_producer).as_deref(), Some("42501"));

    // The trigger holds even for the owner, deciding the request in the same
    // statement: the decision alone goes through, the flag never moves.
    let mut admin = superuser().await;
    for (n, flip_to) in [(5200, false), (5210, true)] {
        let flipped = sqlx::query(
            "UPDATE workflow.approval_requests SET ends_membership = $2, status = 'rejected', \
             decided_by_user_id = id, decided_at = clock_timestamp(), reason = 'x', version = 2 \
             WHERE id = $1::uuid",
        )
        .bind(id(n))
        .bind(flip_to)
        .execute(&mut admin)
        .await;
        assert_eq!(
            code(flipped).as_deref(),
            Some("23514"),
            "request {n}: the flag never changes after it opens"
        );
    }
    let decided = sqlx::query(
        "UPDATE workflow.approval_requests SET status = 'rejected', \
         decided_by_user_id = id, decided_at = clock_timestamp(), reason = 'x', version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(5200))
    .execute(&mut admin)
    .await;
    assert!(
        decided.is_ok(),
        "the same decision, flag untouched, is fine"
    );
}
