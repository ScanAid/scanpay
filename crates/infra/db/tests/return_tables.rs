//! retail's returns and cash refunds (Phase 2; POS-14, POS-15; decided by
//! Mwapsam 19 Dec 2026), against real PostgreSQL with the real roles:
//! `returns`, `return_lines`, `cash_refunds` and the `refund_out` cash
//! movement. A return references a completed sale's lines and never returns
//! more than was sold; a refund references one return, never exceeds its
//! value, is approved or rejected once, and is executed once into an open
//! till session with its cash movement. Their commands are tested in the
//! retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_return_test`. Each test uses its own organization and ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_return_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a0-{o:04x}-7000-8000-{n:012x}")
}
fn org(o: u32) -> String {
    id(o, 0)
}
const TILL: u32 = 1;
const SESSION: u32 = 2;
const PRODUCT: u32 = 3;
const SALE: u32 = 10;
const RETURN: u32 = 100;
const REFUND: u32 = 200;
const APPROVAL: u32 = 300;

/// Logs in as `scanpay_app`, then acts as `retail_producer` with `org` as
/// the tenant context, as a transaction from `scanpay-tx` would.
async fn producer(org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql("SET ROLE retail_producer"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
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

/// Organization `o` with a till, an open till session, a K15 product, an
/// open sale `SALE` of two sodas (K30) and, if `completed`, its tender and
/// receipt. As superuser.
async fn seed(o: u32, completed: bool) -> String {
    let org = org(o);
    let mut conn = superuser().await;
    let mut tx = conn.begin().await.unwrap();
    let mut statements = vec![
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
           created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 2, $2::uuid, clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version) \
         VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, 'open', \
           clock_timestamp(), 1)",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($4::uuid, $1::uuid, 'Soda', true, 1500, 'ZMW', $2::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version) \
         VALUES ($5::uuid, $1::uuid, $3::uuid, $2::uuid, $2::uuid, $2::uuid, 'open', 'ZMW', 3000, \
           clock_timestamp(), 1)",
        "INSERT INTO retail.sale_lines (organization_id, sale_id, line_no, product_ref, \
           product_name, quantity, unit_price_minor, line_total_minor) \
         VALUES ($1::uuid, $5::uuid, 1, $4::uuid, 'Soda', 2, 1500, 3000)",
    ];
    if completed {
        statements.extend([
            "INSERT INTO retail.tenders (id, organization_id, sale_id, origin, currency, \
               amount_minor, cash_received_minor, change_minor, cash_returned_minor, \
               recorded_by_user_id, recorded_at) \
             VALUES (gen_random_uuid(), $1::uuid, $5::uuid, 'cash', 'ZMW', 3000, 3000, 0, 0, \
               $2::uuid, clock_timestamp())",
            "INSERT INTO retail.receipts (id, organization_id, sale_id, till_id, number, issued_at) \
             VALUES (gen_random_uuid(), $1::uuid, $5::uuid, $2::uuid, 'B01-T03-000001', \
               clock_timestamp())",
            "UPDATE retail.pos_sales SET state = 'completed', completed_at = clock_timestamp(), \
               version = 2 WHERE id = $5::uuid",
        ]);
    }
    for statement in statements {
        sqlx::query(statement)
            .bind(&org)
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, PRODUCT))
            .bind(id(o, SALE))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    org
}

/// Return `n` of `quantity` sodas from line 1 of `SALE`, committed as one
/// transaction with its one line. `amount` is the return's value; the
/// line's is `line_amount`.
async fn return_of(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    n: u32,
    quantity: i32,
    amount: i64,
    line_amount: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query(
        "INSERT INTO retail.returns (id, organization_id, sale_id, currency, amount_minor, \
           reason, authorized_by_user_id, authorized_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'ZMW', $4, 'Damaged', $3::uuid, clock_timestamp())",
    )
    .bind(id(o, n))
    .bind(org)
    .bind(id(o, SALE))
    .bind(amount)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO retail.return_lines (organization_id, return_id, sale_id, line_no, \
           quantity, amount_minor) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 1, $4, $5)",
    )
    .bind(org)
    .bind(id(o, n))
    .bind(id(o, SALE))
    .bind(quantity)
    .bind(line_amount)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// One soda back (K15), committed.
async fn one_back(conn: &mut PgConnection, org: &str, o: u32, n: u32) -> Result<(), sqlx::Error> {
    return_of(conn, org, o, n, 1, 1500, 1500).await
}

/// Refund `n` of `amount` against return `ret`, requested.
async fn request_refund(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    n: u32,
    ret: u32,
    amount: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.cash_refunds (id, organization_id, return_id, currency, amount_minor, \
           requested_by_user_id, device_ref, cashier_session_ref, state, requested_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'ZMW', $4, $5::uuid, $5::uuid, $5::uuid, \
           'requested', clock_timestamp(), 1)",
    )
    .bind(id(o, n))
    .bind(org)
    .bind(id(o, ret))
    .bind(amount)
    .bind(id(o, TILL))
    .execute(conn)
    .await
    .map(|_| ())
}

/// Records workflow's decision on refund `n`: `authorized` or `rejected`.
async fn decide(conn: &mut PgConnection, o: u32, n: u32, state: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.cash_refunds SET state = $2, approval_ref = $3::uuid, \
         decided_at = clock_timestamp(), version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(o, n))
    .bind(state)
    .bind(id(o, APPROVAL + n))
    .execute(conn)
    .await
    .map(|_| ())
}

/// Pays refund `n` out into `session`: its `refund_out` movement of
/// `moved` (if any) and the refund executed, in one transaction.
async fn execute(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    n: u32,
    session: u32,
    moved: Option<i64>,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    if let Some(amount) = moved {
        sqlx::query(
            "INSERT INTO retail.cash_movements \
             (id, organization_id, till_session_id, kind, amount_minor, source_ref, occurred_at) \
             VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'refund_out', $3, $4::uuid, \
               clock_timestamp())",
        )
        .bind(org)
        .bind(id(o, session))
        .bind(amount)
        .bind(id(o, n))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE retail.cash_refunds SET state = 'executed', executed_by_user_id = $2::uuid, \
         executed_at = clock_timestamp(), till_session_id = $3::uuid, version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(o, n))
    .bind(id(o, TILL))
    .bind(id(o, session))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[tokio::test]
async fn pos14_a_return_is_of_a_completed_sale_only() {
    let o = 1;
    let org = seed(o, false).await;
    let mut retail = producer(&org).await;
    assert_eq!(
        code(one_back(&mut retail, &org, o, RETURN).await).as_deref(),
        Some("23514"),
        "an open sale has nothing to return"
    );
    let completed = seed(2, true).await;
    one_back(&mut producer(&completed).await, &completed, 2, RETURN)
        .await
        .unwrap();
}

#[tokio::test]
async fn pos14_returns_never_exceed_the_quantity_sold() {
    let o = 3;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    assert_eq!(
        code(return_of(&mut retail, &org, o, RETURN, 3, 4500, 4500).await).as_deref(),
        Some("23514"),
        "three of two sold"
    );
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    assert_eq!(
        code(return_of(&mut retail, &org, o, RETURN + 1, 2, 3000, 3000).await).as_deref(),
        Some("23514"),
        "two more of the one left"
    );
    one_back(&mut retail, &org, o, RETURN + 2).await.unwrap();
    assert_eq!(
        code(one_back(&mut retail, &org, o, RETURN + 3).await).as_deref(),
        Some("23514"),
        "nothing left to return"
    );
}

#[tokio::test]
async fn a_return_is_priced_from_its_sale_lines_and_adds_up() {
    let o = 4;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    assert_eq!(
        code(return_of(&mut retail, &org, o, RETURN, 1, 1000, 1000).await).as_deref(),
        Some("23514"),
        "a line is valued at the price sold"
    );
    assert_eq!(
        code(return_of(&mut retail, &org, o, RETURN, 1, 3000, 1500).await).as_deref(),
        Some("23514"),
        "the return's value is its lines'"
    );
    let mut tx = retail.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO retail.returns (id, organization_id, sale_id, currency, amount_minor, \
           reason, authorized_by_user_id, authorized_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'ZMW', 1500, 'Damaged', $3::uuid, \
           clock_timestamp())",
    )
    .bind(id(o, RETURN))
    .bind(&org)
    .bind(id(o, SALE))
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "a return has lines"
    );
    for reason in ["", " Damaged", &"x".repeat(201)] {
        let result = sqlx::query(
            "INSERT INTO retail.returns (id, organization_id, sale_id, currency, amount_minor, \
               reason, authorized_by_user_id, authorized_at) \
             VALUES ($1::uuid, $2::uuid, $3::uuid, 'ZMW', 1500, $4, $3::uuid, clock_timestamp())",
        )
        .bind(id(o, RETURN + 1))
        .bind(&org)
        .bind(id(o, SALE))
        .bind(reason)
        .execute(&mut retail)
        .await;
        assert_eq!(code(result).as_deref(), Some("23514"), "{reason:?}");
    }
}

#[tokio::test]
async fn pos15_refunds_never_exceed_their_returns_value() {
    let o = 5;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    assert_eq!(
        code(request_refund(&mut retail, &org, o, REFUND, RETURN, 1501).await).as_deref(),
        Some("23514"),
        "more than the return is worth"
    );
    request_refund(&mut retail, &org, o, REFUND, RETURN, 1000)
        .await
        .unwrap();
    assert_eq!(
        code(request_refund(&mut retail, &org, o, REFUND + 1, RETURN, 501).await).as_deref(),
        Some("23514"),
        "a pending refund counts"
    );
    request_refund(&mut retail, &org, o, REFUND + 1, RETURN, 500)
        .await
        .unwrap();
    // A rejected refund gives its amount back.
    decide(&mut retail, o, REFUND + 1, "rejected")
        .await
        .unwrap();
    request_refund(&mut retail, &org, o, REFUND + 2, RETURN, 500)
        .await
        .unwrap();
    assert_eq!(
        code(request_refund(&mut retail, &org, o, REFUND + 3, RETURN + 9, 1).await).as_deref(),
        Some("23503"),
        "a refund references a return"
    );
}

#[tokio::test]
async fn pos15_a_refund_is_decided_once_then_executed_once_with_its_cash_movement() {
    let o = 6;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    request_refund(&mut retail, &org, o, REFUND, RETURN, 1500)
        .await
        .unwrap();
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, Some(1500)).await).as_deref(),
        Some("23514"),
        "not before it is authorized"
    );
    decide(&mut retail, o, REFUND, "authorized").await.unwrap();
    assert_eq!(
        code(decide(&mut retail, o, REFUND, "rejected").await).as_deref(),
        Some("23514"),
        "decided once"
    );
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, None).await).as_deref(),
        Some("23514"),
        "executed only with its cash movement"
    );
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, Some(1000)).await).as_deref(),
        Some("23514"),
        "a movement of the refund's amount"
    );
    execute(&mut retail, &org, o, REFUND, SESSION, Some(1500))
        .await
        .unwrap();
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, Some(1500)).await).as_deref(),
        Some("23514"),
        "executed once"
    );

    assert_eq!(
        code(request_refund(&mut retail, &org, o, REFUND + 1, RETURN, 1).await).as_deref(),
        Some("23514"),
        "an executed refund still counts against its return"
    );
}

#[tokio::test]
async fn a_rejected_refund_is_never_paid_out() {
    let o = 9;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    request_refund(&mut retail, &org, o, REFUND, RETURN, 1500)
        .await
        .unwrap();
    decide(&mut retail, o, REFUND, "rejected").await.unwrap();
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, Some(1500)).await).as_deref(),
        Some("23514")
    );
}

#[tokio::test]
async fn a_refund_is_paid_out_only_into_an_open_till_session() {
    let o = 7;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    request_refund(&mut retail, &org, o, REFUND, RETURN, 1500)
        .await
        .unwrap();
    decide(&mut retail, o, REFUND, "authorized").await.unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET state = 'counting', version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(id(o, SESSION))
    .execute(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        code(execute(&mut retail, &org, o, REFUND, SESSION, Some(1500)).await).as_deref(),
        Some("23514"),
        "the session is being counted"
    );
}

#[tokio::test]
async fn returns_and_refunds_are_never_edited_or_deleted() {
    let o = 8;
    let org = seed(o, true).await;
    let mut retail = producer(&org).await;
    one_back(&mut retail, &org, o, RETURN).await.unwrap();
    request_refund(&mut retail, &org, o, REFUND, RETURN, 1500)
        .await
        .unwrap();
    for sql in [
        "UPDATE retail.returns SET amount_minor = 1",
        "UPDATE retail.return_lines SET quantity = 2",
        "DELETE FROM retail.returns",
        "DELETE FROM retail.return_lines",
        "DELETE FROM retail.cash_refunds",
        "UPDATE retail.cash_refunds SET amount_minor = 1",
    ] {
        assert_eq!(
            code(retail.execute(sqlx::raw_sql(sql)).await).as_deref(),
            Some("42501"),
            "{sql}"
        );
    }
    let moved = sqlx::query(
        "UPDATE retail.cash_refunds SET state = 'authorized', approval_ref = $2::uuid, \
         decided_at = clock_timestamp(), requested_by_user_id = $2::uuid, version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(o, REFUND))
    .bind(id(o, APPROVAL))
    .execute(&mut retail)
    .await;
    assert_eq!(code(moved).as_deref(), Some("42501"), "who asked is fixed");
}

#[tokio::test]
async fn r8_returns_and_refunds_are_reached_only_in_their_own_organization() {
    let (a, b) = (10, 11);
    let org_a = seed(a, true).await;
    let org_b = seed(b, true).await;
    let mut retail_a = producer(&org_a).await;
    one_back(&mut retail_a, &org_a, a, RETURN).await.unwrap();
    request_refund(&mut retail_a, &org_a, a, REFUND, RETURN, 1500)
        .await
        .unwrap();

    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.returns) \
              + (SELECT count(*) FROM retail.return_lines) \
              + (SELECT count(*) FROM retail.cash_refunds)",
    )
    .fetch_one(&mut producer(&org_b).await)
    .await
    .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");

    let mut retail_b = producer(&org_b).await;
    // Refused either by the trigger, which can't see A's sale, or by RLS.
    let into_other = code(one_back(&mut retail_b, &org_a, a, RETURN + 1).await);
    assert!(
        matches!(into_other.as_deref(), Some("23514" | "42501")),
        "{into_other:?}"
    );
    assert_eq!(
        code(decide(&mut retail_b, a, REFUND, "authorized").await),
        None,
        "another organization's refund is not found, so nothing changes"
    );
    let state: String =
        sqlx::query_scalar("SELECT state FROM retail.cash_refunds WHERE id = $1::uuid")
            .bind(id(a, REFUND))
            .fetch_one(&mut retail_a)
            .await
            .unwrap();
    assert_eq!(state, "requested");
}
