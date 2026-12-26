//! commerce's first tables (04 §8.2; V24, decided 24 Dec 2026): commerce's
//! command keys and `customers`, against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_commerce_test`. Each test uses its own ids, so the tests can run
//! in parallel against one database.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_commerce_test"))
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

/// Logs in as `scanpay_app`, then acts as `commerce_producer` with `org` as
/// the tenant context, as a transaction from `scanpay-tx` would.
async fn producer(org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql("SET ROLE commerce_producer"))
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

const INSERT_CUSTOMER: &str = "INSERT INTO commerce.customers \
     (id, organization_id, display_name, phone_e164, note, status, customer_informed, \
      created_by_user_id, created_at, version) \
     VALUES ($1::uuid, $2::uuid, $3, $4, $5, 'active', $6, $1::uuid, clock_timestamp(), 1)";

async fn insert_customer(
    conn: &mut PgConnection,
    customer: &str,
    org: &str,
    name: &str,
    phone: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_CUSTOMER)
        .bind(customer)
        .bind(org)
        .bind(name)
        .bind(phone)
        .bind(None::<&str>)
        .bind(true)
        .execute(conn)
        .await
        .map(|_| ())
}

#[tokio::test]
async fn every_commerce_table_is_owned_by_scanpay_owner_and_forces_row_level_security() {
    let tables: Vec<(String, String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text, c.relrowsecurity, \
                c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'commerce' AND c.relkind = 'r' ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        ["command_keys", "customers"]
    );
    assert!(
        tables.iter().all(|t| t.1 == "scanpay_owner" && t.2 && t.3),
        "{tables:?}"
    );
}

#[tokio::test]
async fn v24_a_phone_is_unique_within_its_organization_only_and_is_optional() {
    let (a, b) = (org(1), org(2));
    insert_customer(
        &mut producer(&a).await,
        &id(1),
        &a,
        "Mulenga",
        Some("+260971234567"),
    )
    .await
    .unwrap();
    let again = insert_customer(
        &mut producer(&a).await,
        &id(2),
        &a,
        "Someone else",
        Some("+260971234567"),
    )
    .await;
    assert_eq!(code(again).as_deref(), Some("23505"));
    insert_customer(
        &mut producer(&b).await,
        &id(3),
        &b,
        "Mulenga",
        Some("+260971234567"),
    )
    .await
    .expect("another organization may hold the same phone");
    for n in [4, 5] {
        insert_customer(&mut producer(&a).await, &id(n), &a, "No phone", None)
            .await
            .expect("customers without a phone never collide");
    }
}

#[tokio::test]
async fn the_producer_reaches_only_its_session_organization() {
    let (a, b) = (org(3), org(4));
    insert_customer(&mut producer(&a).await, &id(10), &a, "Mulenga", None)
        .await
        .unwrap();

    let into_other = insert_customer(&mut producer(&a).await, &id(11), &b, "Chanda", None).await;
    assert_eq!(code(into_other).as_deref(), Some("42501"), "RLS check");

    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM commerce.customers WHERE id = $1::uuid")
            .bind(id(10))
            .fetch_one(&mut producer(&b).await)
            .await
            .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");

    let no_context = {
        let mut conn = producer(&a).await;
        sqlx::query("SELECT set_config('app.organization_id', '', false)")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM commerce.customers")
            .fetch_one(&mut conn)
            .await
            .unwrap()
    };
    assert_eq!(no_context, 0, "a reset context matches nothing");
}

#[tokio::test]
async fn v24_a_customers_fields_are_checked() {
    let o = org(5);
    for (what, name, phone) in [
        ("blank name", "", None),
        ("untrimmed name", " Mulenga", None),
        ("long name", &*"x".repeat(81), None),
        ("phone without plus", "Mulenga", Some("260971234567")),
        ("phone with spaces", "Mulenga", Some("+260 97 123 4567")),
        ("short phone", "Mulenga", Some("+26097")),
    ] {
        let result = insert_customer(&mut producer(&o).await, &id(20), &o, name, phone).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "{what}");
    }
    let long_note = sqlx::query(INSERT_CUSTOMER)
        .bind(id(21))
        .bind(&o)
        .bind("Mulenga")
        .bind(None::<&str>)
        .bind("x".repeat(201))
        .bind(true)
        .execute(&mut producer(&o).await)
        .await;
    assert_eq!(code(long_note).as_deref(), Some("23514"), "long note");
    let blank_note = sqlx::query(INSERT_CUSTOMER)
        .bind(id(22))
        .bind(&o)
        .bind("Mulenga")
        .bind(None::<&str>)
        .bind("")
        .bind(true)
        .execute(&mut producer(&o).await)
        .await;
    assert_eq!(code(blank_note).as_deref(), Some("23514"), "blank note");
    let not_informed = sqlx::query(INSERT_CUSTOMER)
        .bind(id(23))
        .bind(&o)
        .bind("Mulenga")
        .bind(None::<&str>)
        .bind(None::<&str>)
        .bind(false)
        .execute(&mut producer(&o).await)
        .await;
    assert_eq!(
        code(not_informed).as_deref(),
        Some("23514"),
        "the customer must have been told the record is kept"
    );
}

#[tokio::test]
async fn v24_an_erased_customer_is_blank_final_and_frees_its_phone() {
    let (o, phone) = (org(6), "+260971110006");
    insert_customer(&mut producer(&o).await, &id(30), &o, "Mulenga", Some(phone))
        .await
        .unwrap();

    // Erasing keeps the row and blanks every personal field.
    let half = sqlx::query(
        "UPDATE commerce.customers SET status = 'erased', erased_at = clock_timestamp(), \
         erased_by_user_id = $1::uuid, version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(30))
    .execute(&mut producer(&o).await)
    .await;
    assert_eq!(
        code(half).as_deref(),
        Some("23514"),
        "an erased customer keeps no name, phone or note"
    );
    sqlx::query(
        "UPDATE commerce.customers SET status = 'erased', display_name = 'Erased customer', \
         phone_e164 = NULL, note = NULL, erased_at = clock_timestamp(), \
         erased_by_user_id = $1::uuid, version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(30))
    .execute(&mut producer(&o).await)
    .await
    .unwrap();

    // Final: nothing about it changes again.
    for statement in [
        "UPDATE commerce.customers SET display_name = 'Back again' WHERE id = $1::uuid",
        "UPDATE commerce.customers SET status = 'active', erased_at = NULL, \
         erased_by_user_id = NULL WHERE id = $1::uuid",
        "UPDATE commerce.customers SET version = version + 1 WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(statement)
            .bind(id(30))
            .execute(&mut producer(&o).await)
            .await;
        assert_eq!(code(result).as_deref(), Some("23514"), "{statement}");
    }

    // Its phone is free again.
    insert_customer(
        &mut producer(&o).await,
        &id(31),
        &o,
        "New owner",
        Some(phone),
    )
    .await
    .expect("an erased customer no longer holds its phone");
}

#[tokio::test]
async fn v24_only_the_editable_fields_change_and_nothing_is_deleted() {
    let o = org(7);
    insert_customer(&mut producer(&o).await, &id(40), &o, "Mulenga", None)
        .await
        .unwrap();
    for statement in [
        "UPDATE commerce.customers SET organization_id = gen_random_uuid() WHERE id = $1::uuid",
        "UPDATE commerce.customers SET created_by_user_id = gen_random_uuid() WHERE id = $1::uuid",
        "UPDATE commerce.customers SET customer_informed = false WHERE id = $1::uuid",
        "UPDATE commerce.customers SET created_at = now() WHERE id = $1::uuid",
        "DELETE FROM commerce.customers WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(statement)
            .bind(id(40))
            .execute(&mut producer(&o).await)
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{statement}");
    }
    sqlx::query(
        "UPDATE commerce.customers SET display_name = 'Mulenga B', phone_e164 = '+260971110007', \
         note = 'prefers receipts by SMS', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(40))
    .execute(&mut producer(&o).await)
    .await
    .expect("the name, phone and note are editable");
}

#[tokio::test]
async fn a_commerce_command_key_commits_only_with_its_final_outcome() {
    let o = org(8);
    let mut conn = producer(&o).await;
    let insert = "INSERT INTO commerce.command_keys \
                  (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
                   fingerprint, created_at) \
                  VALUES ($1::uuid, $2::uuid, $1::uuid, 'create_customer', $3::uuid, 1, \
                          sha256('x'), clock_timestamp())";
    let result = conn
        .execute(sqlx::query(insert).bind(id(50)).bind(&o).bind(id(50)))
        .await;
    assert_eq!(code(result).as_deref(), Some("23514"), "no outcome");

    let mut tx = conn.begin().await.unwrap();
    sqlx::query(insert)
        .bind(id(51))
        .bind(&o)
        .bind(id(51))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE commerce.command_keys \
         SET outcome = 'refused', refusal_code = 'customer_phone_taken', \
             completed_at = clock_timestamp() \
         WHERE id = $1::uuid",
    )
    .bind(id(51))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let again = conn
        .execute(
            sqlx::query(
                "UPDATE commerce.command_keys SET refusal_code = 'other' WHERE id = $1::uuid",
            )
            .bind(id(51)),
        )
        .await;
    assert_eq!(
        code(again).as_deref(),
        Some("23514"),
        "the outcome is final"
    );

    let duplicate = conn
        .execute(sqlx::query(insert).bind(id(52)).bind(&o).bind(id(51)))
        .await;
    assert_eq!(code(duplicate).as_deref(), Some("23505"));

    let other: i64 =
        sqlx::query_scalar("SELECT count(*) FROM commerce.command_keys WHERE id = $1::uuid")
            .bind(id(51))
            .fetch_one(&mut producer(&org(9)).await)
            .await
            .unwrap();
    assert_eq!(other, 0, "keys are visible only in their organization");
}

#[tokio::test]
async fn no_other_domain_reads_the_customers_table() {
    let o = org(10);
    insert_customer(&mut producer(&o).await, &id(60), &o, "Mulenga", None)
        .await
        .unwrap();
    for role in [
        "retail_producer",
        "shared_producer",
        "organization_producer",
    ] {
        let mut conn = superuser().await;
        conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
            .await
            .unwrap();
        sqlx::query("SELECT set_config('role', $1, false)")
            .bind(role)
            .execute(&mut conn)
            .await
            .unwrap();
        let result = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM commerce.customers")
            .fetch_one(&mut conn)
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{role}");
    }
}

/// Logs in as `scanpay_app`, acts as `role` with `org` as the tenant context.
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
async fn v24_customer_v1_shows_retail_the_organizations_customers_without_phone_or_note() {
    let (a, b) = (org(20), org(21));
    insert_customer(
        &mut producer(&a).await,
        &id(70),
        &a,
        "Mulenga",
        Some("+260971230070"),
    )
    .await
    .unwrap();
    insert_customer(&mut producer(&b).await, &id(71), &b, "Chanda", None)
        .await
        .unwrap();

    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id::text, organization_id::text, display_name, status FROM commerce.customer_v1",
    )
    .fetch_all(&mut acting_as("retail_producer", &a).await)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(id(70), a.clone(), "Mulenga".into(), "active".into())]
    );

    let columns: Vec<(String,)> = sqlx::query_as(
        "SELECT attname::text FROM pg_attribute \
         WHERE attrelid = 'commerce.customer_v1'::regclass AND attnum > 0 ORDER BY attnum",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    let columns: Vec<&str> = columns.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(columns, ["id", "organization_id", "display_name", "status"]);

    let base = sqlx::query("SELECT 1 FROM commerce.customers")
        .execute(&mut acting_as("retail_producer", &a).await)
        .await;
    assert_eq!(code(base).as_deref(), Some("42501"), "only the view");
    for other in ["shared_producer", "organization_producer"] {
        let view = sqlx::query("SELECT 1 FROM commerce.customer_v1")
            .execute(&mut acting_as(other, &a).await)
            .await;
        assert_eq!(code(view).as_deref(), Some("42501"), "{other}");
    }
}

#[tokio::test]
async fn v24_customer_v1_shows_an_erased_customer_as_erased() {
    let a = org(22);
    insert_customer(&mut producer(&a).await, &id(72), &a, "Mulenga", None)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE commerce.customers SET display_name = 'Erased customer', phone_e164 = NULL, \
           note = NULL, status = 'erased', erased_at = clock_timestamp(), \
           erased_by_user_id = id, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(72))
    .execute(&mut producer(&a).await)
    .await
    .unwrap();
    let row: (String, String) =
        sqlx::query_as("SELECT display_name, status FROM commerce.customer_v1 WHERE id = $1::uuid")
            .bind(id(72))
            .fetch_one(&mut acting_as("retail_producer", &a).await)
            .await
            .unwrap();
    assert_eq!(row, ("Erased customer".into(), "erased".into()));
}

#[tokio::test]
async fn v24_customer_v1_is_owned_by_the_contract_role_behind_a_barrier() {
    let (owner, options): (String, Option<Vec<String>>) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner)::text, reloptions::text[] FROM pg_class \
         WHERE oid = 'commerce.customer_v1'::regclass",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owner, "commerce_contract");
    assert!(
        options
            .unwrap_or_default()
            .contains(&"security_barrier=true".to_owned())
    );
}
