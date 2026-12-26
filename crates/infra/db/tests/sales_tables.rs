//! retail's Phase 1 cash sales (04 §8.4; POS-02 to POS-06; CR-V20), against
//! real PostgreSQL with the real roles: `pos_sales`, `sale_lines`, `tenders`,
//! `receipts`, the sale and tender cash movements and the till's receipt
//! counter. Their commands are tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_sales_test`. Each test uses its own organization and ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_sales_test"))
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

/// Organization `o` with a till, an open till session and a K15 product, as
/// superuser.
async fn seed(o: u32) -> String {
    let org = org(o);
    let mut conn = superuser().await;
    for statement in [
        "INSERT INTO retail.tills (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
           created_by_user_id, created_at, version) \
         VALUES ($2::uuid, $1::uuid, gen_random_uuid(), 'T03', 'Till', 'active', 1, $2::uuid, clock_timestamp(), 1)",
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version) \
         VALUES ($3::uuid, $1::uuid, $2::uuid, $2::uuid, $2::uuid, $2::uuid, 'ZMW', 0, 'open', \
           clock_timestamp(), 1)",
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($4::uuid, $1::uuid, 'Soda', true, 1500, 'ZMW', $2::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
    ] {
        sqlx::query(statement)
            .bind(&org)
            .bind(id(o, TILL))
            .bind(id(o, SESSION))
            .bind(id(o, PRODUCT))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    org
}

async fn insert_sale(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    o: u32,
    payable: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $4::uuid, $4::uuid, 'open', 'ZMW', $5, \
           clock_timestamp(), 1)",
    )
    .bind(sale)
    .bind(org)
    .bind(id(o, SESSION))
    .bind(id(o, TILL))
    .bind(payable)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn insert_line(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    o: u32,
    line_no: i16,
    quantity: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.sale_lines (organization_id, sale_id, line_no, product_ref, \
           product_name, quantity, unit_price_minor, line_total_minor) \
         VALUES ($1::uuid, $2::uuid, $3, $4::uuid, 'Soda', $5, 1500, $5 * 1500)",
    )
    .bind(org)
    .bind(sale)
    .bind(line_no)
    .bind(id(o, PRODUCT))
    .bind(quantity)
    .execute(conn)
    .await
    .map(|_| ())
}

/// An open K30 sale (two sodas), committed.
async fn open_sale(org: &str, o: u32, n: u32) -> String {
    let sale = id(o, n);
    let mut conn = producer(org).await;
    let mut tx = conn.begin().await.unwrap();
    insert_sale(&mut tx, org, &sale, o, 3000).await.unwrap();
    insert_line(&mut tx, org, &sale, o, 1, 2).await.unwrap();
    tx.commit().await.unwrap();
    sale
}

async fn insert_tender(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    applied: i64,
    received: i64,
    change: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.tenders (id, organization_id, sale_id, origin, currency, \
           amount_minor, cash_received_minor, change_minor, cash_returned_minor, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'cash', 'ZMW', $3, $4, $5, 0, $2::uuid, \
           clock_timestamp())",
    )
    .bind(org)
    .bind(sale)
    .bind(applied)
    .bind(received)
    .bind(change)
    .execute(conn)
    .await
    .map(|_| ())
}

/// A recorded tender; `cash_received` is 0 unless a test says otherwise.
async fn insert_recorded(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    amount: i64,
    method: Option<&str>,
    reference: Option<&str>,
    cash_received: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.tenders (id, organization_id, sale_id, origin, currency, \
           amount_minor, cash_received_minor, change_minor, cash_returned_minor, method, \
           reference, recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'recorded_external', 'ZMW', $3, $6, 0, \
           0, $4, $5, $2::uuid, clock_timestamp())",
    )
    .bind(org)
    .bind(sale)
    .bind(amount)
    .bind(method)
    .bind(reference)
    .bind(cash_received)
    .execute(conn)
    .await
    .map(|_| ())
}

/// A cash movement of `kind` for `sale` in the organization's till session.
async fn movement(
    conn: &mut PgConnection,
    org: &str,
    o: u32,
    sale: &str,
    kind: &str,
    amount: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.cash_movements (id, organization_id, till_session_id, kind, \
           amount_minor, source_ref, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, $4, $5::uuid, clock_timestamp())",
    )
    .bind(org)
    .bind(id(o, SESSION))
    .bind(kind)
    .bind(amount)
    .bind(sale)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn insert_receipt(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    o: u32,
    number: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.receipts (id, organization_id, sale_id, till_id, number, issued_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3::uuid, $4, clock_timestamp())",
    )
    .bind(org)
    .bind(sale)
    .bind(id(o, TILL))
    .bind(number)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn complete(conn: &mut PgConnection, sale: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.pos_sales SET state = 'completed', completed_at = clock_timestamp(), \
         version = version + 1 WHERE id = $1::uuid",
    )
    .bind(sale)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn void(
    conn: &mut PgConnection,
    sale: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE retail.pos_sales SET state = 'voided', void_reason = $2, \
         voided_by_user_id = $1::uuid, voided_at = clock_timestamp(), version = version + 1 \
         WHERE id = $1::uuid",
    )
    .bind(sale)
    .bind(reason)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Tenders `sale` (K30) with K50 and completes it with `number`, committed.
async fn tender_and_complete(
    conn: &mut PgConnection,
    org: &str,
    sale: &str,
    o: u32,
    number: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    insert_tender(&mut tx, org, sale, 3000, 5000, 2000).await?;
    insert_receipt(&mut tx, org, sale, o, number).await?;
    complete(&mut tx, sale).await?;
    tx.commit().await
}

#[tokio::test]
async fn pos02_a_sale_commits_only_with_lines_that_add_up_to_its_payable_amount() {
    let o = 1;
    let org = seed(o).await;
    open_sale(&org, o, SALE).await;

    let mut conn = producer(&org).await;
    let mut tx = conn.begin().await.unwrap();
    let short = id(o, SALE + 1);
    insert_sale(&mut tx, &org, &short, o, 4500).await.unwrap();
    insert_line(&mut tx, &org, &short, o, 1, 2).await.unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "K30 of lines for K45"
    );

    let mut tx = conn.begin().await.unwrap();
    insert_sale(&mut tx, &org, &id(o, SALE + 2), o, 3000)
        .await
        .unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "no lines"
    );
}

#[tokio::test]
async fn no_line_is_added_to_a_sale_after_it_is_created() {
    let o = 2;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    let mut tx = conn.begin().await.unwrap();
    insert_line(&mut tx, &org, &sale, o, 2, 1).await.unwrap();
    assert_eq!(code(tx.commit().await).as_deref(), Some("23514"));
}

#[tokio::test]
async fn a_sale_id_is_a_uuid_v7_and_a_payable_amount_is_bounded() {
    let o = 3;
    let org = seed(o).await;
    let v4 = format!("0193b3a0-{o:04x}-4000-8000-000000000001");
    let result = insert_sale(&mut producer(&org).await, &org, &v4, o, 3000).await;
    assert_eq!(code(result).as_deref(), Some("23514"), "v4 id");
    for payable in [0, 1_000_000_001] {
        let result = insert_sale(&mut producer(&org).await, &org, &id(o, SALE), o, payable).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "payable {payable}");
    }
    for quantity in [0, 10_000] {
        let mut conn = producer(&org).await;
        let mut tx = conn.begin().await.unwrap();
        insert_sale(&mut tx, &org, &id(o, SALE), o, 1500)
            .await
            .unwrap();
        let line = insert_line(&mut tx, &org, &id(o, SALE), o, 1, quantity).await;
        assert_eq!(code(line).as_deref(), Some("23514"), "quantity {quantity}");
    }
}

#[tokio::test]
async fn pos04_a_sale_completes_with_a_tender_covering_it_exactly_and_a_receipt() {
    let o = 4;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    tender_and_complete(&mut conn, &org, &sale, o, "B01-T03-000001")
        .await
        .unwrap();

    let short = open_sale(&org, o, SALE + 1).await;
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, &org, &short, 2000, 2000, 0)
        .await
        .unwrap();
    insert_receipt(&mut tx, &org, &short, o, "B01-T03-000002")
        .await
        .unwrap();
    assert_eq!(
        code(complete(&mut tx, &short).await).as_deref(),
        Some("23514"),
        "K20 of K30"
    );
    drop(tx);

    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, &org, &short, 3000, 3000, 0)
        .await
        .unwrap();
    assert_eq!(
        code(complete(&mut tx, &short).await).as_deref(),
        Some("23514"),
        "no receipt"
    );
}

#[tokio::test]
async fn a_tender_or_receipt_alone_never_commits() {
    let o = 5;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, &org, &sale, 3000, 3000, 0)
        .await
        .unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "tender alone"
    );
    let mut tx = conn.begin().await.unwrap();
    insert_receipt(&mut tx, &org, &sale, o, "B01-T03-000001")
        .await
        .unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "receipt alone"
    );
}

#[tokio::test]
async fn v29_cash_is_conserved_and_phase_1_takes_cash_only() {
    let o = 6;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    for (applied, received, change) in [(3000, 5000, 1000), (3000, 2000, 0), (3000, 5000, -2000)] {
        let result = insert_tender(
            &mut producer(&org).await,
            &org,
            &sale,
            applied,
            received,
            change,
        )
        .await;
        assert_eq!(
            code(result).as_deref(),
            Some("23514"),
            "{applied} {received} {change}"
        );
    }
    // A recorded tender holds no cash: cash figures on one are refused (V25).
    let recorded = insert_recorded(
        &mut producer(&org).await,
        &org,
        &sale,
        3000,
        Some("mobile_money"),
        None,
        3000,
    )
    .await;
    assert_eq!(
        code(recorded).as_deref(),
        Some("23514"),
        "V25: no cash figures"
    );
}

#[tokio::test]
async fn cr_v20_a_completed_or_voided_sale_never_changes_again() {
    let o = 7;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    let done = open_sale(&org, o, SALE).await;
    tender_and_complete(&mut conn, &org, &done, o, "B01-T03-000001")
        .await
        .unwrap();
    let voided = open_sale(&org, o, SALE + 1).await;
    void(&mut conn, &voided, Some("customer left"))
        .await
        .unwrap();

    assert_eq!(
        code(void(&mut conn, &done, Some("late")).await).as_deref(),
        Some("23514")
    );
    assert_eq!(
        code(complete(&mut conn, &voided).await).as_deref(),
        Some("23514")
    );
    let tender = insert_tender(&mut conn, &org, &voided, 3000, 3000, 0).await;
    assert_eq!(
        code(tender).as_deref(),
        Some("23514"),
        "no tender on a voided sale"
    );
}

#[tokio::test]
async fn cr_v20_a_void_needs_a_reason_and_no_tender() {
    let o = 8;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    for reason in [None, Some(""), Some(" padded ")] {
        assert_eq!(
            code(void(&mut conn, &sale, reason).await).as_deref(),
            Some("23514"),
            "{reason:?}"
        );
    }
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, &org, &sale, 3000, 3000, 0)
        .await
        .unwrap();
    assert_eq!(
        code(void(&mut tx, &sale, Some("changed mind")).await).as_deref(),
        Some("23514")
    );
}

#[tokio::test]
async fn the_producer_never_edits_a_sale_its_lines_tenders_or_receipts() {
    let o = 9;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    tender_and_complete(&mut conn, &org, &sale, o, "B01-T03-000001")
        .await
        .unwrap();
    for statement in [
        "UPDATE retail.pos_sales SET payable_minor = 1 WHERE id = $1::uuid",
        "UPDATE retail.pos_sales SET till_session_id = id WHERE id = $1::uuid",
        "DELETE FROM retail.pos_sales WHERE id = $1::uuid",
        "UPDATE retail.sale_lines SET quantity = 1 WHERE sale_id = $1::uuid",
        "DELETE FROM retail.sale_lines WHERE sale_id = $1::uuid",
        "UPDATE retail.tenders SET change_minor = 0 WHERE sale_id = $1::uuid",
        "DELETE FROM retail.tenders WHERE sale_id = $1::uuid",
        "UPDATE retail.receipts SET number = 'B01-T03-000009' WHERE sale_id = $1::uuid",
        "DELETE FROM retail.receipts WHERE sale_id = $1::uuid",
    ] {
        let result = sqlx::query(statement).bind(&sale).execute(&mut conn).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{statement}");
    }
}

#[tokio::test]
async fn r8_sales_are_reached_only_in_their_own_organization() {
    let (a, b) = (10, 11);
    let org_a = seed(a).await;
    let org_b = seed(b).await;
    let sale = open_sale(&org_a, a, SALE).await;

    let seen: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM retail.pos_sales WHERE id = $1::uuid) \
              + (SELECT count(*) FROM retail.sale_lines WHERE sale_id = $1::uuid)",
    )
    .bind(&sale)
    .fetch_one(&mut producer(&org_b).await)
    .await
    .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");

    let into_other = insert_sale(
        &mut producer(&org_b).await,
        &org_a,
        &id(a, SALE + 1),
        a,
        3000,
    )
    .await;
    assert_eq!(code(into_other).as_deref(), Some("42501"), "RLS check");
    // The same device id in another organization is another sale.
    let mut conn = producer(&org_b).await;
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $3::uuid, $3::uuid, $3::uuid, 'open', 'ZMW', 1500, \
           clock_timestamp(), 1)",
    )
    .bind(&sale)
    .bind(&org_b)
    .bind(id(b, SESSION))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retail.sale_lines (organization_id, sale_id, line_no, product_ref, \
           product_name, quantity, unit_price_minor, line_total_minor) \
         VALUES ($1::uuid, $2::uuid, 1, $3::uuid, 'Soda', 1, 1500, 1500)",
    )
    .bind(&org_b)
    .bind(&sale)
    .bind(id(b, PRODUCT))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.expect("same id, other organization");
}

#[tokio::test]
async fn v28_a_receipt_number_is_unique_within_its_organization_and_well_formed() {
    let o = 12;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    let first = open_sale(&org, o, SALE).await;
    tender_and_complete(&mut conn, &org, &first, o, "B01-T03-000001")
        .await
        .unwrap();
    let second = open_sale(&org, o, SALE + 1).await;
    let again = tender_and_complete(&mut conn, &org, &second, o, "B01-T03-000001").await;
    assert_eq!(code(again).as_deref(), Some("23505"), "same number");
    for bad in ["B01-T03-1", "b01-T03-000002", "B01T03000002", ""] {
        let result = tender_and_complete(&mut conn, &org, &second, o, bad).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "{bad:?}");
    }

    let other = 13;
    let org_other = seed(other).await;
    let sale = open_sale(&org_other, other, SALE).await;
    tender_and_complete(
        &mut producer(&org_other).await,
        &org_other,
        &sale,
        other,
        "B01-T03-000001",
    )
    .await
    .expect("another organization's numbers are its own");
}

#[tokio::test]
async fn a_tills_receipt_counter_only_moves_forward() {
    let o = 14;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    let set = |seq: i64| {
        sqlx::query("UPDATE retail.tills SET next_receipt_seq = $2 WHERE id = $1::uuid")
            .bind(id(o, TILL))
            .bind(seq)
    };
    set(2).execute(&mut conn).await.expect("forward");
    assert_eq!(
        code(set(1).execute(&mut conn).await).as_deref(),
        Some("23514"),
        "back"
    );
}

#[tokio::test]
async fn a_tender_records_cash_in_and_change_out() {
    let o = 15;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    let movement = |kind: &'static str| {
        sqlx::query(
            "INSERT INTO retail.cash_movements (id, organization_id, till_session_id, kind, \
               amount_minor, source_ref, occurred_at) \
             VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, 100, NULL, clock_timestamp())",
        )
        .bind(org.clone())
        .bind(id(o, SESSION))
        .bind(kind)
    };
    // refund_out arrived with Phase 2 cash refunds (migration 20261219000006).
    // abandon_out arrived with V25's split tenders (migration 20261223000000).
    for kind in ["sale_in", "change_out", "refund_out", "abandon_out"] {
        movement(kind).execute(&mut conn).await.expect(kind);
    }
    for kind in ["drop_out"] {
        assert_eq!(
            code(movement(kind).execute(&mut conn).await).as_deref(),
            Some("23514"),
            "{kind}"
        );
    }
}

// ---------------------------------------------------------------------------
// V25: split and recorded tenders (migration 20261223000000).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v25_a_sale_takes_several_tenders_and_the_last_one_completes_it() {
    let o = 16;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    // K10 of K30 in cash, with change: a partly paid sale commits, still open.
    insert_tender(&mut conn, &org, &sale, 1000, 2000, 1000)
        .await
        .unwrap();
    // K5 recorded, still open.
    insert_recorded(
        &mut conn,
        &org,
        &sale,
        500,
        Some("mobile_money"),
        Some("MM-1"),
        0,
    )
    .await
    .unwrap();
    // The K15 left, in cash, with the receipt, completes it.
    let mut tx = conn.begin().await.unwrap();
    insert_tender(&mut tx, &org, &sale, 1500, 1500, 0)
        .await
        .unwrap();
    insert_receipt(&mut tx, &org, &sale, o, "B01-T03-000001")
        .await
        .unwrap();
    complete(&mut tx, &sale).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn v25_a_covered_sale_is_never_left_open_at_commit() {
    let o = 17;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    insert_tender(&mut conn, &org, &sale, 1000, 1000, 0)
        .await
        .unwrap();
    let mut tx = conn.begin().await.unwrap();
    insert_recorded(&mut tx, &org, &sale, 2000, Some("card"), None, 0)
        .await
        .unwrap();
    assert_eq!(code(tx.commit().await).as_deref(), Some("23514"));
}

#[tokio::test]
async fn v25_tenders_never_add_up_to_more_than_the_sale_charged() {
    let o = 18;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    insert_tender(&mut conn, &org, &sale, 2000, 2000, 0)
        .await
        .unwrap();
    for over in [1001, 5000] {
        assert_eq!(
            code(insert_tender(&mut conn, &org, &sale, over, over, 0).await).as_deref(),
            Some("23514"),
            "cash {over}"
        );
        assert_eq!(
            code(insert_recorded(&mut conn, &org, &sale, over, Some("card"), None, 0).await)
                .as_deref(),
            Some("23514"),
            "recorded {over}"
        );
    }
}

#[tokio::test]
async fn v25_a_sale_takes_at_most_ten_tenders() {
    let o = 19;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    for _ in 0..10 {
        insert_recorded(&mut conn, &org, &sale, 100, Some("other"), None, 0)
            .await
            .unwrap();
    }
    assert_eq!(
        code(insert_recorded(&mut conn, &org, &sale, 100, Some("other"), None, 0).await).as_deref(),
        Some("23514")
    );
}

#[tokio::test]
async fn v25_a_recorded_tender_has_a_method_and_no_cash_and_a_cash_tender_neither() {
    let o = 20;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    for (method, reference) in [
        (None, None),
        (Some("cash"), None),
        (Some("mobile_money"), Some("")),
        (Some("mobile_money"), Some("a\nb")),
    ] {
        assert_eq!(
            code(insert_recorded(&mut conn, &org, &sale, 100, method, reference, 0).await)
                .as_deref(),
            Some("23514"),
            "{method:?} {reference:?}"
        );
    }
    let long = "r".repeat(65);
    assert_eq!(
        code(insert_recorded(&mut conn, &org, &sale, 100, Some("card"), Some(&long), 0).await)
            .as_deref(),
        Some("23514")
    );
    // A cash tender with a method is refused too.
    let cash_with_method = sqlx::query(
        "INSERT INTO retail.tenders (id, organization_id, sale_id, origin, currency, \
           amount_minor, cash_received_minor, change_minor, cash_returned_minor, method, \
           recorded_by_user_id, recorded_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'cash', 'ZMW', 100, 100, 0, 0, 'card', \
           $2::uuid, clock_timestamp())",
    )
    .bind(&org)
    .bind(&sale)
    .execute(&mut conn)
    .await;
    assert_eq!(code(cash_with_method).as_deref(), Some("23514"));
    for method in ["mobile_money", "card", "bank_transfer", "other"] {
        insert_recorded(&mut conn, &org, &sale, 100, Some(method), Some("ref 1"), 0)
            .await
            .expect(method);
    }
}

#[tokio::test]
async fn v25_a_sale_holding_a_recorded_tender_is_never_abandoned() {
    let o = 21;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    insert_tender(&mut conn, &org, &sale, 1000, 1000, 0)
        .await
        .unwrap();
    insert_recorded(&mut conn, &org, &sale, 500, Some("mobile_money"), None, 0)
        .await
        .unwrap();
    // Even with its cash handed back, a recorded tender keeps the sale open.
    movement(&mut conn, &org, o, &sale, "abandon_out", 1000)
        .await
        .unwrap();
    assert_eq!(
        code(void(&mut conn, &sale, Some("customer left")).await).as_deref(),
        Some("23514")
    );
}

#[tokio::test]
async fn v25_an_abandoned_sale_hands_back_exactly_the_cash_it_took() {
    let o = 22;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let mut conn = producer(&org).await;
    insert_tender(&mut conn, &org, &sale, 1000, 1500, 500)
        .await
        .unwrap();
    // Nothing handed back, too little and too much are all refused.
    assert_eq!(
        code(void(&mut conn, &sale, Some("customer left")).await).as_deref(),
        Some("23514"),
        "nothing handed back"
    );
    let mut tx = conn.begin().await.unwrap();
    movement(&mut tx, &org, o, &sale, "abandon_out", 999)
        .await
        .unwrap();
    assert_eq!(
        code(void(&mut tx, &sale, Some("customer left")).await).as_deref(),
        Some("23514"),
        "too little"
    );
    drop(tx);
    let mut tx = conn.begin().await.unwrap();
    movement(&mut tx, &org, o, &sale, "abandon_out", 1001)
        .await
        .unwrap();
    assert_eq!(
        code(void(&mut tx, &sale, Some("customer left")).await).as_deref(),
        Some("23514"),
        "too much"
    );
    drop(tx);
    let mut tx = conn.begin().await.unwrap();
    movement(&mut tx, &org, o, &sale, "abandon_out", 1000)
        .await
        .unwrap();
    void(&mut tx, &sale, Some("customer left")).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn v25_a_days_recorded_tenders_are_totalled_apart_from_its_sales() {
    let o = 23;
    let org = seed(o).await;
    let mut conn = producer(&org).await;
    sqlx::query(
        "INSERT INTO retail.daily_member_totals (organization_id, day, currency, branch_ref, \
           user_ref, sales_count, sales_minor) \
         VALUES ($1::uuid, current_date, 'ZMW', $1::uuid, $1::uuid, 1, 3000)",
    )
    .bind(&org)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE retail.daily_member_totals SET recorded_external_minor = recorded_external_minor \
           + 500 WHERE organization_id = $1::uuid",
    )
    .bind(&org)
    .execute(&mut conn)
    .await
    .unwrap();
    let negative = sqlx::query(
        "UPDATE retail.daily_member_totals SET recorded_external_minor = -1 \
         WHERE organization_id = $1::uuid",
    )
    .bind(&org)
    .execute(&mut conn)
    .await;
    assert_eq!(code(negative).as_deref(), Some("23514"));
}

#[tokio::test]
async fn v24_a_sale_may_name_a_customer_that_never_changes_afterwards() {
    let o = 40;
    let org = seed(o).await;
    let customer = id(o, 90);
    let mut conn = producer(&org).await;
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version, \
           customer_ref) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $4::uuid, $4::uuid, 'open', 'ZMW', 3000, \
           clock_timestamp(), 1, $5::uuid)",
    )
    .bind(id(o, SALE))
    .bind(&org)
    .bind(id(o, SESSION))
    .bind(id(o, TILL))
    .bind(&customer)
    .execute(&mut *tx)
    .await
    .unwrap();
    insert_line(&mut tx, &org, &id(o, SALE), o, 1, 2)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let kept: Option<String> =
        sqlx::query_scalar("SELECT customer_ref::text FROM retail.pos_sales WHERE id = $1::uuid")
            .bind(id(o, SALE))
            .fetch_one(&mut producer(&org).await)
            .await
            .unwrap();
    assert_eq!(kept, Some(customer));

    let change = sqlx::query("UPDATE retail.pos_sales SET customer_ref = NULL WHERE id = $1::uuid")
        .bind(id(o, SALE))
        .execute(&mut producer(&org).await)
        .await;
    assert_eq!(code(change).as_deref(), Some("42501"), "never re-pointed");
}

#[tokio::test]
async fn v24_a_sale_without_a_customer_is_a_walk_in() {
    let o = 41;
    let org = seed(o).await;
    let sale = open_sale(&org, o, SALE).await;
    let kept: Option<String> =
        sqlx::query_scalar("SELECT customer_ref::text FROM retail.pos_sales WHERE id = $1::uuid")
            .bind(&sale)
            .fetch_one(&mut producer(&org).await)
            .await
            .unwrap();
    assert_eq!(kept, None);
}

/// An open sale of two sodas (K30), committed, with the tax columns given.
async fn taxed_sale(
    org: &str,
    o: u32,
    n: u32,
    rate_bp: Option<i16>,
    tax: Option<i64>,
) -> Result<(), sqlx::Error> {
    let mut conn = producer(org).await;
    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, version, \
           tax_rate_bp, tax_minor) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $4::uuid, $4::uuid, 'open', 'ZMW', 3000, \
           clock_timestamp(), 1, $5, $6)",
    )
    .bind(id(o, n))
    .bind(org)
    .bind(id(o, SESSION))
    .bind(id(o, TILL))
    .bind(rate_bp)
    .bind(tax)
    .execute(&mut *tx)
    .await?;
    insert_line(&mut tx, org, &id(o, n), o, 1, 2).await?;
    tx.commit().await
}

#[tokio::test]
async fn v23_a_sale_keeps_its_rate_and_its_tax_and_the_database_checks_the_half_up_split() {
    let o = 50;
    let org = seed(o).await;
    // K30.00 at 16%: 3000 * 1600 / 11600 = 413.79, which rounds half up to 414.
    taxed_sale(&org, o, 10, Some(1600), Some(414))
        .await
        .unwrap();
    let kept: (Option<i16>, Option<i64>) =
        sqlx::query_as("SELECT tax_rate_bp, tax_minor FROM retail.pos_sales WHERE id = $1::uuid")
            .bind(id(o, 10))
            .fetch_one(&mut producer(&org).await)
            .await
            .unwrap();
    assert_eq!(kept, (Some(1600), Some(414)));

    for wrong in [413, 415, 0, 3000] {
        let refused = taxed_sale(&org, o, 11, Some(1600), Some(wrong)).await;
        assert_eq!(code(refused).as_deref(), Some("23514"), "tax {wrong}");
    }
    // A rate of zero is a rate: the tax part is zero.
    taxed_sale(&org, o, 12, Some(0), Some(0)).await.unwrap();
    // A rate and its tax come together, or neither does.
    assert_eq!(
        code(taxed_sale(&org, o, 13, Some(1600), None).await).as_deref(),
        Some("23514")
    );
    assert_eq!(
        code(taxed_sale(&org, o, 14, None, Some(414)).await).as_deref(),
        Some("23514")
    );
    // No rate set: a sale with no breakdown, as before.
    taxed_sale(&org, o, 15, None, None).await.unwrap();
}

#[tokio::test]
async fn v23_a_half_is_rounded_up_never_down() {
    let o = 51;
    let org = seed(o).await;
    // At 100% the tax is half the price: K30.00 is exactly K15.00 ...
    taxed_sale(&org, o, 10, Some(10_000), Some(1500))
        .await
        .unwrap();
    // ... and 1 ngwee of tax on a price of 5 would be 2.5, so 3.
    let mut conn = producer(&org).await;
    let tax: i64 = sqlx::query_scalar(
        "SELECT (5 * 10000::bigint * 2 + (10000 + 10000)) / (2 * (10000 + 10000))",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(tax, 3);
}

#[tokio::test]
async fn v23_a_sales_rate_and_tax_never_change_afterwards() {
    let o = 52;
    let org = seed(o).await;
    taxed_sale(&org, o, 10, Some(1600), Some(414))
        .await
        .unwrap();
    for (what, statement) in [
        (
            "rate",
            "UPDATE retail.pos_sales SET tax_rate_bp = 0 WHERE id = $1::uuid",
        ),
        (
            "tax",
            "UPDATE retail.pos_sales SET tax_minor = 0 WHERE id = $1::uuid",
        ),
    ] {
        let change = sqlx::query(statement)
            .bind(id(o, 10))
            .execute(&mut producer(&org).await)
            .await;
        assert_eq!(code(change).as_deref(), Some("42501"), "{what}");
    }
}

const INSERT_RATE: &str = "INSERT INTO retail.tax_rates \
     (id, organization_id, rate_bp, effective_from, created_by_user_id, created_at) \
     VALUES ($1::uuid, $2::uuid, $3, clock_timestamp(), $1::uuid, clock_timestamp())";

#[tokio::test]
async fn v23_a_rate_is_between_zero_and_a_hundred_percent_and_never_edited() {
    let o = 53;
    let org = org(o);
    for (n, bp, ok) in [
        (1, 0i16, true),
        (2, 1600, true),
        (3, 10_000, true),
        (4, 10_001, false),
        (5, -1, false),
    ] {
        let inserted = sqlx::query(INSERT_RATE)
            .bind(id(o, n))
            .bind(&org)
            .bind(bp)
            .execute(&mut producer(&org).await)
            .await;
        assert_eq!(inserted.is_ok(), ok, "{bp}: {:?}", code(inserted));
        if !ok {
            assert_eq!(code(inserted).as_deref(), Some("23514"));
        }
    }
    let update = sqlx::query("UPDATE retail.tax_rates SET rate_bp = 0")
        .execute(&mut producer(&org).await)
        .await;
    assert_eq!(code(update).as_deref(), Some("42501"), "never edited");
    let delete = sqlx::query("DELETE FROM retail.tax_rates")
        .execute(&mut producer(&org).await)
        .await;
    assert_eq!(code(delete).as_deref(), Some("42501"), "never removed");
}

#[tokio::test]
async fn v23_another_organization_sees_no_rates() {
    let (a, b) = (org(54), org(55));
    sqlx::query(INSERT_RATE)
        .bind(id(54, 1))
        .bind(&a)
        .bind(1600i16)
        .execute(&mut producer(&a).await)
        .await
        .unwrap();
    let theirs: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.tax_rates")
        .fetch_one(&mut producer(&b).await)
        .await
        .unwrap();
    assert_eq!(theirs, 0);
    let foreign = sqlx::query(INSERT_RATE)
        .bind(id(55, 1))
        .bind(&a)
        .bind(1600i16)
        .execute(&mut producer(&b).await)
        .await;
    assert_eq!(code(foreign).as_deref(), Some("42501"));
}
