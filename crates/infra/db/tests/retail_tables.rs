//! retail's first tables (04 §8.4; V4a decided 18 Dec 2026: the catalogue
//! is retail's), against real PostgreSQL with the real roles: retail's
//! command keys and `tills`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_retail_test`. Each test uses its own ids, so the tests can run in
//! parallel against one database.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_retail_test"))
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

const INSERT_TILL: &str = "INSERT INTO retail.tills \
     (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
      created_by_user_id, created_at, version) \
     VALUES ($1::uuid, $2::uuid, gen_random_uuid(), $3, $4, 'active', 1, $1::uuid, clock_timestamp(), 1)";

async fn insert_till(
    conn: &mut PgConnection,
    till: &str,
    org: &str,
    code: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_TILL)
        .bind(till)
        .bind(org)
        .bind(code)
        .bind("Front counter")
        .execute(conn)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn every_retail_table_is_owned_by_scanpay_owner_and_forces_row_level_security() {
    let tables: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text, c.relrowsecurity, \
                c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'retail' AND c.relkind = 'r' ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        [
            "cash_movements",
            "cash_refunds",
            "command_keys",
            "daily_member_totals",
            "daily_product_totals",
            "held_sales",
            "offline_sales",
            "pos_sales",
            "product_price_changes",
            "products",
            "receipt_reprints",
            "receipt_shops",
            "receipts",
            "report_counted",
            "restaurant_bill_line_choices",
            "restaurant_bill_line_modifiers",
            "restaurant_bill_lines",
            "restaurant_bill_refund_lines",
            "restaurant_bill_refunds",
            "restaurant_bill_reprints",
            "restaurant_bill_share_items",
            "restaurant_bill_shares",
            "restaurant_bill_tenders",
            "restaurant_bills",
            "restaurant_choice_options",
            "restaurant_choices",
            "restaurant_guest_order_lines",
            "restaurant_guest_orders",
            "restaurant_guest_phones",
            "restaurant_guest_settings",
            "restaurant_kitchen_ticket_lines",
            "restaurant_kitchen_tickets",
            "restaurant_menu_absences",
            "restaurant_menu_groups",
            "restaurant_menu_item_choices",
            "restaurant_menu_items",
            "restaurant_modifiers",
            "restaurant_order_line_choices",
            "restaurant_order_line_modifiers",
            "restaurant_order_lines",
            "restaurant_orders",
            "restaurant_sittings",
            "restaurant_table_codes",
            "restaurant_tables",
            "return_lines",
            "returns",
            "sale_lines",
            "stock_levels",
            "stock_movements",
            "stock_skips",
            "tax_rates",
            "tenders",
            "till_session_counts",
            "till_sessions",
            "tills",
            "transit_fares",
            "transit_held_ticket_sales",
            "transit_offline_ticket_sales",
            "transit_route_stops",
            "transit_routes",
            "transit_ticket_refunds",
            "transit_ticket_sale_reprints",
            "transit_ticket_sales",
            "transit_ticket_tenders",
            "transit_tickets",
            "transit_trips"
        ]
    );
    assert!(
        tables.iter().all(|t| t.1 == "scanpay_owner" && t.2 && t.3),
        "{tables:?}"
    );
}

#[tokio::test]
async fn pos01_a_till_code_is_unique_within_its_organization_only() {
    let (a, b) = (org(1), org(2));
    insert_till(&mut producer(&a).await, &id(1), &a, "T01")
        .await
        .unwrap();
    let again = insert_till(&mut producer(&a).await, &id(2), &a, "T01").await;
    assert_eq!(code(again).as_deref(), Some("23505"));
    insert_till(&mut producer(&b).await, &id(3), &b, "T01")
        .await
        .expect("another organization may use the same code");
}

#[tokio::test]
async fn the_producer_reaches_only_its_session_organization() {
    let (a, b) = (org(3), org(4));
    insert_till(&mut producer(&a).await, &id(4), &a, "T01")
        .await
        .unwrap();

    let into_other = insert_till(&mut producer(&a).await, &id(5), &b, "T02").await;
    assert_eq!(code(into_other).as_deref(), Some("42501"), "RLS check");

    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.tills WHERE id = $1::uuid")
        .bind(id(4))
        .fetch_one(&mut producer(&b).await)
        .await
        .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");
}

#[tokio::test]
async fn a_till_code_and_name_are_checked() {
    let o = org(5);
    for bad in ["", "t01", "T-01", "TOOLONGCODE"] {
        let result = insert_till(&mut producer(&o).await, &id(6), &o, bad).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "code {bad:?}");
    }
    let blank_name = sqlx::query(INSERT_TILL)
        .bind(id(7))
        .bind(&o)
        .bind("T09")
        .bind("")
        .execute(&mut producer(&o).await)
        .await;
    assert_eq!(code(blank_name).as_deref(), Some("23514"), "blank name");
}

#[tokio::test]
async fn a_till_is_never_updated_or_deleted_by_the_producer_yet() {
    let o = org(6);
    insert_till(&mut producer(&o).await, &id(8), &o, "T01")
        .await
        .unwrap();
    for statement in [
        "UPDATE retail.tills SET code = 'T02' WHERE id = $1::uuid",
        "UPDATE retail.tills SET organization_id = gen_random_uuid() WHERE id = $1::uuid",
        "DELETE FROM retail.tills WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(statement)
            .bind(id(8))
            .execute(&mut producer(&o).await)
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{statement}");
    }
}

#[tokio::test]
async fn a_retail_command_key_commits_only_with_its_final_outcome() {
    let o = org(7);
    let mut conn = producer(&o).await;
    let insert = "INSERT INTO retail.command_keys \
                  (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
                   fingerprint, created_at) \
                  VALUES ($1::uuid, $2::uuid, $1::uuid, 'create_till', $3::uuid, 1, \
                          sha256('x'), clock_timestamp())";
    let result = conn
        .execute(sqlx::query(insert).bind(id(20)).bind(&o).bind(id(20)))
        .await;
    assert_eq!(code(result).as_deref(), Some("23514"), "no outcome");

    let mut tx = conn.begin().await.unwrap();
    sqlx::query(insert)
        .bind(id(21))
        .bind(&o)
        .bind(id(21))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.command_keys \
         SET outcome = 'refused', refusal_code = 'till_code_taken', \
             completed_at = clock_timestamp() \
         WHERE id = $1::uuid",
    )
    .bind(id(21))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let again = conn
        .execute(
            sqlx::query(
                "UPDATE retail.command_keys SET refusal_code = 'other' WHERE id = $1::uuid",
            )
            .bind(id(21)),
        )
        .await;
    assert_eq!(
        code(again).as_deref(),
        Some("23514"),
        "the outcome is final"
    );

    let duplicate = conn
        .execute(sqlx::query(insert).bind(id(22)).bind(&o).bind(id(21)))
        .await;
    assert_eq!(code(duplicate).as_deref(), Some("23505"));

    let other: i64 =
        sqlx::query_scalar("SELECT count(*) FROM retail.command_keys WHERE id = $1::uuid")
            .bind(id(21))
            .fetch_one(&mut producer(&org(8)).await)
            .await
            .unwrap();
    assert_eq!(other, 0, "keys are visible only in their organization");
}

/// Acts as `role` with `org` as the tenant context.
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

#[tokio::test]
async fn till_v1_shows_shared_the_session_organizations_tills_only() {
    let (a, b) = (org(9), org(10));
    insert_till(&mut producer(&a).await, &id(30), &a, "T01")
        .await
        .unwrap();
    insert_till(&mut producer(&b).await, &id(31), &b, "T01")
        .await
        .unwrap();

    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT id::text, organization_id::text, code, status FROM retail.till_v1")
            .fetch_all(&mut acting_as("shared_producer", &a).await)
            .await
            .unwrap();
    assert_eq!(rows, [(id(30), a.clone(), "T01".into(), "active".into())]);

    let base = sqlx::query("SELECT 1 FROM retail.tills")
        .execute(&mut acting_as("shared_producer", &a).await)
        .await;
    assert_eq!(code(base).as_deref(), Some("42501"), "only the view");
    for other in ["organization_producer", "payments_producer"] {
        let view = sqlx::query("SELECT 1 FROM retail.till_v1")
            .execute(&mut acting_as(other, &a).await)
            .await;
        assert_eq!(code(view).as_deref(), Some("42501"), "{other}");
    }
}

#[tokio::test]
async fn till_v1_is_owned_by_the_contract_role_behind_a_barrier() {
    let (owner, options): (String, Option<Vec<String>>) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner)::text, reloptions::text[] FROM pg_class \
         WHERE oid = 'retail.till_v1'::regclass",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owner, "retail_contract");
    assert!(
        options
            .unwrap_or_default()
            .contains(&"security_barrier=true".to_owned())
    );
}

const INSERT_TABLE: &str = "INSERT INTO retail.restaurant_tables \
     (id, organization_id, branch_ref, name, status, version, created_by_user_id, created_at) \
     VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'active', 1, $1::uuid, clock_timestamp())";

async fn insert_table(
    conn: &mut PgConnection,
    table: &str,
    org: &str,
    branch: &str,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_TABLE)
        .bind(table)
        .bind(org)
        .bind(branch)
        .bind(name)
        .execute(conn)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn v5_an_active_table_name_is_unique_in_its_branch_ignoring_case() {
    let (a, b) = (org(10), org(11));
    let (branch, other) = (id(0x7000_0001), id(0x7000_0002));
    let mut conn = producer(&a).await;
    insert_table(&mut conn, &id(0x7100_0001), &a, &branch, "Patio 2")
        .await
        .unwrap();
    let again = insert_table(&mut conn, &id(0x7100_0002), &a, &branch, "PATIO 2").await;
    assert_eq!(code(again).as_deref(), Some("23505"));
    insert_table(&mut conn, &id(0x7100_0003), &a, &other, "Patio 2")
        .await
        .expect("another branch may use the name");
    insert_table(
        &mut producer(&b).await,
        &id(0x7100_0004),
        &b,
        &branch,
        "Patio 2",
    )
    .await
    .expect("another organization may use the name");
}

#[tokio::test]
async fn v5_a_closed_table_is_final_and_its_name_is_free_again() {
    let a = org(12);
    let branch = id(0x7000_0003);
    let mut conn = producer(&a).await;
    insert_table(&mut conn, &id(0x7100_0010), &a, &branch, "T1")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE retail.restaurant_tables \
         SET status = 'closed', closed_at = clock_timestamp(), version = 2 WHERE id = $1::uuid",
    )
    .bind(id(0x7100_0010))
    .execute(&mut conn)
    .await
    .unwrap();
    for change in [
        "UPDATE retail.restaurant_tables SET name = 'T9' WHERE id = $1::uuid",
        "UPDATE retail.restaurant_tables SET status = 'active', closed_at = NULL \
         WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(change)
            .bind(id(0x7100_0010))
            .execute(&mut conn)
            .await;
        assert!(result.is_err(), "a closed table must not change: {change}");
    }
    // The failed statements aborted nothing here: each ran in its own
    // implicit transaction.
    insert_table(&mut conn, &id(0x7100_0011), &a, &branch, "T1")
        .await
        .expect("a closed table's name is free");
}

#[tokio::test]
async fn v5_a_table_cannot_be_deleted_or_moved_and_other_organizations_cannot_see_it() {
    let (a, b) = (org(13), org(14));
    let branch = id(0x7000_0004);
    let mut conn = producer(&a).await;
    insert_table(&mut conn, &id(0x7100_0020), &a, &branch, "T1")
        .await
        .unwrap();
    let delete = sqlx::query("DELETE FROM retail.restaurant_tables WHERE id = $1::uuid")
        .bind(id(0x7100_0020))
        .execute(&mut conn)
        .await;
    assert_eq!(code(delete).as_deref(), Some("42501"));
    let moved = sqlx::query(
        "UPDATE retail.restaurant_tables SET branch_ref = gen_random_uuid() WHERE id = $1::uuid",
    )
    .bind(id(0x7100_0020))
    .execute(&mut conn)
    .await;
    assert_eq!(code(moved).as_deref(), Some("42501"));
    let theirs: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.restaurant_tables")
        .fetch_one(&mut producer(&b).await)
        .await
        .unwrap();
    assert_eq!(theirs, 0);
}
