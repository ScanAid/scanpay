//! retail's report read models (Phase 2; POS-17), against real PostgreSQL
//! with the real roles: `daily_member_totals` and `daily_product_totals`.
//! Totals are kept per organization, Africa/Lusaka day and currency, are
//! never negative, and are never deleted or moved to another key. What
//! fills and reads them is tested in the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_report_test`. Each test uses its own organization and ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_report_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`; `n` 0 is the
/// organization itself.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a0-{o:04x}-7000-8000-{n:012x}")
}

/// Logs in as `scanpay_app`, then acts as `role` with `org` as the tenant
/// context, as a transaction from `scanpay-tx` would.
async fn acting_as(role: &'static str, org: &str) -> PgConnection {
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

const MEMBER: &str = "INSERT INTO retail.daily_member_totals \
    (organization_id, day, currency, branch_ref, user_ref, sales_count, sales_minor) \
    VALUES ($1::uuid, '2026-12-20', 'ZMW', '0193b3a0-0000-7000-8000-0000000000b1'::uuid, $2::uuid, $3, $4)";

async fn member_total(
    conn: &mut PgConnection,
    org: &str,
    user: &str,
    count: i64,
    amount: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(MEMBER)
        .bind(org)
        .bind(user)
        .bind(count)
        .bind(amount)
        .execute(conn)
        .await
        .map(|_| ())
}

const PRODUCT: &str = "INSERT INTO retail.daily_product_totals \
    (organization_id, day, currency, branch_ref, product_ref, quantity_sold, sales_minor) \
    VALUES ($1::uuid, '2026-12-20', 'ZMW', '0193b3a0-0000-7000-8000-0000000000b1'::uuid, $2::uuid, $3, $4)";

async fn product_total(
    conn: &mut PgConnection,
    org: &str,
    product: &str,
    quantity: i64,
    amount: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(PRODUCT)
        .bind(org)
        .bind(product)
        .bind(quantity)
        .bind(amount)
        .execute(conn)
        .await
        .map(|_| ())
}

/// A product of organization `o`, as superuser.
async fn seed_product(o: u32) -> String {
    let product = id(o, 3);
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1::uuid, $2::uuid, 'Soda', true, 1500, 'ZMW', $1::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
    )
    .bind(&product)
    .bind(id(o, 0))
    .execute(&mut superuser().await)
    .await
    .unwrap();
    product
}

#[tokio::test]
async fn pos17_totals_start_at_zero_and_add_up_under_one_key() {
    let org = id(1, 0);
    let user = id(1, 1);
    let mut conn = acting_as("retail_producer", &org).await;
    member_total(&mut conn, &org, &user, 1, 3_000)
        .await
        .unwrap();
    assert_eq!(
        code(member_total(&mut conn, &org, &user, 1, 3_000).await).as_deref(),
        Some("23505"),
        "one row per organization, day, currency and member"
    );
    sqlx::query(
        "UPDATE retail.daily_member_totals SET sales_count = sales_count + 1, \
           sales_minor = sales_minor + 1500 WHERE user_ref = $1::uuid",
    )
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    let row: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT sales_count, sales_minor, returns_count, returns_minor, refunds_count, \
                refunds_minor FROM retail.daily_member_totals",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(row, (2, 4_500, 0, 0, 0, 0));

    let product = seed_product(1).await;
    product_total(&mut conn, &org, &product, 2, 3_000)
        .await
        .unwrap();
    assert_eq!(
        code(product_total(&mut conn, &org, &product, 1, 1_500).await).as_deref(),
        Some("23505")
    );
}

#[tokio::test]
async fn pos17_a_total_is_never_negative_and_names_its_organizations_product() {
    let org = id(2, 0);
    let mut conn = acting_as("retail_producer", &org).await;
    for (count, amount) in [(-1, 0), (0, -1)] {
        assert_eq!(
            code(member_total(&mut conn, &org, &id(2, 1), count, amount).await).as_deref(),
            Some("23514")
        );
    }
    let product = seed_product(2).await;
    assert_eq!(
        code(product_total(&mut conn, &org, &product, -1, 0).await).as_deref(),
        Some("23514")
    );
    let theirs = seed_product(3).await;
    assert_eq!(
        code(product_total(&mut conn, &org, &theirs, 1, 1_500).await).as_deref(),
        Some("23503"),
        "another organization's product"
    );
}

#[tokio::test]
async fn pos17_totals_are_never_deleted_or_moved_to_another_key() {
    let org = id(4, 0);
    let mut conn = acting_as("retail_producer", &org).await;
    member_total(&mut conn, &org, &id(4, 1), 1, 100)
        .await
        .unwrap();
    for statement in [
        "DELETE FROM retail.daily_member_totals",
        "DELETE FROM retail.daily_product_totals",
        "UPDATE retail.daily_member_totals SET day = '2026-12-21'",
        "UPDATE retail.daily_member_totals SET user_ref = gen_random_uuid()",
        "UPDATE retail.daily_product_totals SET day = '2026-12-21'",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn r08_totals_are_reached_only_in_their_own_organization_and_only_by_retail() {
    let (org, other) = (id(5, 0), id(6, 0));
    let product = seed_product(5).await;
    let mut conn = acting_as("retail_producer", &org).await;
    member_total(&mut conn, &org, &id(5, 1), 1, 100)
        .await
        .unwrap();
    product_total(&mut conn, &org, &product, 1, 100)
        .await
        .unwrap();

    let count = "SELECT (SELECT count(*) FROM retail.daily_member_totals) \
                      + (SELECT count(*) FROM retail.daily_product_totals)";
    // Another organization, and a reset context, see nothing.
    for context in [other.as_str(), ""] {
        let mut conn = acting_as("retail_producer", context).await;
        let seen: i64 = sqlx::query_scalar(count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(seen, 0, "context {context:?}");
        assert_eq!(
            code(member_total(&mut conn, &org, &id(5, 2), 1, 100).await).as_deref(),
            Some("42501"),
            "context {context:?} can't write it either"
        );
    }
    for role in [
        "workflow_producer",
        "organization_producer",
        "shared_producer",
    ] {
        let mut conn = acting_as(role, &org).await;
        assert_eq!(
            code(sqlx::query(count).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{role}"
        );
    }
}

/// POS-18: an export reads finished records a page at a time, in the order
/// they finished, so each kind has an index in that order. Without it every
/// page would read the organization's whole history.
#[tokio::test]
async fn pos18_finished_records_are_indexed_in_the_order_they_finished() {
    let mut conn = superuser().await;
    for (index, columns) in [
        (
            "pos_sales_completed",
            "retail.pos_sales USING btree (organization_id, completed_at, id) \
             WHERE (state = 'completed'::text)",
        ),
        (
            "returns_authorized",
            "retail.returns USING btree (organization_id, authorized_at, id)",
        ),
        (
            "cash_refunds_executed",
            "retail.cash_refunds USING btree (organization_id, executed_at, id) \
             WHERE (state = 'executed'::text)",
        ),
        (
            "restaurant_bills_paid",
            "retail.restaurant_bills USING btree (organization_id, completed_at, id) \
             WHERE (status = 'paid'::text)",
        ),
        (
            "transit_ticket_sales_paid",
            "retail.transit_ticket_sales USING btree (organization_id, completed_at, id) \
             WHERE (status = 'paid'::text)",
        ),
        (
            "transit_ticket_refunds_executed",
            "retail.transit_ticket_refunds USING btree (organization_id, executed_at, id) \
             WHERE (state = 'executed'::text)",
        ),
        (
            "restaurant_bill_refunds_executed",
            "retail.restaurant_bill_refunds USING btree (organization_id, executed_at, id) \
             WHERE (state = 'executed'::text)",
        ),
        (
            "till_sessions_closed",
            "retail.till_sessions USING btree (organization_id, closed_at, id) \
             WHERE (state = 'closed'::text)",
        ),
    ] {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = 'retail' AND indexname = $1",
        )
        .bind(index)
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert_eq!(found, Some(format!("CREATE INDEX {index} ON {columns}")));
    }
}

/// U6 slice 3: the totals are kept per branch, so a report can be read for
/// one branch or all of them.
#[tokio::test]
async fn u6_totals_are_kept_per_branch_and_the_branch_never_changes() {
    let org = id(30, 0);
    let user = id(30, 1);
    let mut conn = acting_as("retail_producer", &org).await;
    member_total(&mut conn, &org, &user, 1, 3_000)
        .await
        .unwrap();
    // Same organization, day, currency and member in another branch: a row of its own.
    sqlx::query(
        "INSERT INTO retail.daily_member_totals \
         (organization_id, day, currency, branch_ref, user_ref, sales_count, sales_minor) \
         VALUES ($1::uuid, '2026-12-20', 'ZMW', $2::uuid, $3::uuid, 1, 500)",
    )
    .bind(&org)
    .bind(id(30, 2))
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.daily_member_totals")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows, 2);
    for statement in [
        "UPDATE retail.daily_member_totals SET branch_ref = gen_random_uuid()",
        "UPDATE retail.daily_product_totals SET branch_ref = gen_random_uuid()",
    ] {
        assert_eq!(
            code(sqlx::query(statement).execute(&mut conn).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
}

#[tokio::test]
async fn u6_every_total_has_a_branch() {
    let mut conn = superuser().await;
    for table in ["daily_member_totals", "daily_product_totals"] {
        let nullable: String = sqlx::query_scalar(
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_schema = 'retail' AND table_name = $1 AND column_name = 'branch_ref'",
        )
        .bind(table)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(nullable, "NO", "{table}");
    }
}

#[tokio::test]
async fn v23_a_days_tax_is_kept_apart_and_never_exceeds_what_it_is_part_of() {
    let org = id(40, 0);
    let user = id(40, 1);
    let mut conn = acting_as("retail_producer", &org).await;
    member_total(&mut conn, &org, &user, 2, 4_500)
        .await
        .unwrap();
    // 3,000 of the 4,500 was sold with a rate set; 414 of it is tax.
    sqlx::query(
        "UPDATE retail.daily_member_totals SET taxed_sales_minor = 3000, tax_minor = 414, \
           returns_minor = 1500, taxed_returns_minor = 1500, returns_tax_minor = 207 \
         WHERE user_ref = $1::uuid",
    )
    .bind(&user)
    .execute(&mut conn)
    .await
    .unwrap();
    let row: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT taxed_sales_minor, tax_minor, taxed_returns_minor, returns_tax_minor \
         FROM retail.daily_member_totals WHERE user_ref = $1::uuid",
    )
    .bind(&user)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(row, (3_000, 414, 1_500, 207));

    for (what, statement) in [
        (
            "tax above the sales it is part of",
            "UPDATE retail.daily_member_totals SET tax_minor = 3001 WHERE user_ref = $1::uuid",
        ),
        (
            "taxed sales above all sales",
            "UPDATE retail.daily_member_totals SET taxed_sales_minor = 4501 WHERE user_ref = $1::uuid",
        ),
        (
            "tax on returns above the returns it is part of",
            "UPDATE retail.daily_member_totals SET returns_tax_minor = 1501 WHERE user_ref = $1::uuid",
        ),
        (
            "taxed returns above all returns",
            "UPDATE retail.daily_member_totals SET taxed_returns_minor = 1501 WHERE user_ref = $1::uuid",
        ),
        (
            "negative tax",
            "UPDATE retail.daily_member_totals SET tax_minor = -1 WHERE user_ref = $1::uuid",
        ),
    ] {
        let refused = sqlx::query(statement).bind(&user).execute(&mut conn).await;
        assert_eq!(code(refused).as_deref(), Some("23514"), "{what}");
    }
}

const COUNTED: &str = "INSERT INTO retail.report_counted \
     (organization_id, kind, item_id, counted_at) \
     VALUES ($1::uuid, $2, $3::uuid, clock_timestamp())";

#[tokio::test]
async fn pos17_an_item_is_counted_once_and_the_mark_is_never_changed_or_removed() {
    let org = id(50, 0);
    let mut conn = acting_as("retail_producer", &org).await;
    // V5: a paid Restaurant bill counts as a sale does (27 Dec 2026); V2: a
    // paid ticket sale as a sale and a paid-out ticket refund as a refund.
    // A paid-out refund of a bill too (2 Jan 2027).
    for (kind, n) in [
        ("sale", 1),
        ("return", 2),
        ("refund", 3),
        ("bill", 5),
        ("ticket_sale", 6),
        ("ticket_refund", 7),
        ("bill_refund", 8),
    ] {
        sqlx::query(COUNTED)
            .bind(&org)
            .bind(kind)
            .bind(id(50, n))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let again = sqlx::query(COUNTED)
        .bind(&org)
        .bind("sale")
        .bind(id(50, 1))
        .execute(&mut conn)
        .await;
    assert_eq!(code(again).as_deref(), Some("23505"), "once");
    let other_kind = sqlx::query(COUNTED)
        .bind(&org)
        .bind("invoice")
        .bind(id(50, 4))
        .execute(&mut conn)
        .await;
    assert_eq!(
        code(other_kind).as_deref(),
        Some("23514"),
        "only the six kinds"
    );
    let update = sqlx::query("UPDATE retail.report_counted SET kind = 'return'")
        .execute(&mut conn)
        .await;
    assert_eq!(code(update).as_deref(), Some("42501"));
    let delete = sqlx::query("DELETE FROM retail.report_counted")
        .execute(&mut conn)
        .await;
    assert_eq!(code(delete).as_deref(), Some("42501"));
}

#[tokio::test]
async fn r08_another_organization_sees_no_report_marks() {
    let (a, b) = (id(51, 0), id(52, 0));
    sqlx::query(COUNTED)
        .bind(&a)
        .bind("sale")
        .bind(id(51, 1))
        .execute(&mut acting_as("retail_producer", &a).await)
        .await
        .unwrap();
    let theirs: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.report_counted")
        .fetch_one(&mut acting_as("retail_producer", &b).await)
        .await
        .unwrap();
    assert_eq!(theirs, 0);
    let foreign = sqlx::query(COUNTED)
        .bind(&a)
        .bind("sale")
        .bind(id(52, 1))
        .execute(&mut acting_as("retail_producer", &b).await)
        .await;
    assert_eq!(code(foreign).as_deref(), Some("42501"));
}
