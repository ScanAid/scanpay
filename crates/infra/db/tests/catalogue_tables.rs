//! retail's product catalogue (04 §8.4; POS-10; V4a decided 18 Dec 2026:
//! the catalogue is retail's), against real PostgreSQL with the real roles:
//! `products` and the append-only `product_price_changes`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_catalogue_test`. Each test uses its own ids, so the tests can run
//! in parallel against one database.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_catalogue_test"))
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

struct Product<'a> {
    name: &'a str,
    price: i64,
    currency: &'a str,
    sku: Option<&'a str>,
    barcode: Option<&'a str>,
}

const SODA: Product<'static> = Product {
    name: "Soda 500ml",
    price: 1_500,
    currency: "ZMW",
    sku: None,
    barcode: None,
};

async fn insert(
    conn: &mut PgConnection,
    product: &str,
    org: &str,
    p: &Product<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.products \
         (id, organization_id, name, active, unit_price_minor, currency, sku, barcode, \
          created_by_user_id, created_at, updated_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, true, $4, $5, $6, $7, $1::uuid, clock_timestamp(), \
                 clock_timestamp(), 1)",
    )
    .bind(product)
    .bind(org)
    .bind(p.name)
    .bind(p.price)
    .bind(p.currency)
    .bind(p.sku)
    .bind(p.barcode)
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn pos10_a_product_is_written_by_the_producer_for_its_organization_only() {
    let (a, b) = (org(1), org(2));
    insert(&mut producer(&a).await, &id(1), &a, &SODA)
        .await
        .unwrap();

    let into_other = insert(&mut producer(&a).await, &id(2), &b, &SODA).await;
    assert_eq!(code(into_other).as_deref(), Some("42501"), "RLS check");
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.products WHERE id = $1::uuid")
        .bind(id(1))
        .fetch_one(&mut producer(&b).await)
        .await
        .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");
}

#[tokio::test]
async fn a_price_is_one_ngwee_to_one_million_kwacha() {
    let o = org(3);
    for (n, price) in [(3, 0), (4, -1), (5, 100_000_001)] {
        let p = Product { price, ..SODA };
        let result = insert(&mut producer(&o).await, &id(n), &o, &p).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "price {price}");
    }
    for (n, price) in [(6, 1), (7, 100_000_000)] {
        let p = Product { price, ..SODA };
        insert(&mut producer(&o).await, &id(n), &o, &p)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_name_currency_sku_and_barcode_are_checked() {
    let o = org(4);
    let long = "x".repeat(121);
    let cases = [
        Product { name: "", ..SODA },
        Product {
            name: " Soda",
            ..SODA
        },
        Product {
            name: &long,
            ..SODA
        },
        Product {
            currency: "zmw",
            ..SODA
        },
        Product {
            sku: Some("sku-1"),
            ..SODA
        },
        Product {
            sku: Some(""),
            ..SODA
        },
        Product {
            barcode: Some("600 123"),
            ..SODA
        },
        Product {
            barcode: Some(""),
            ..SODA
        },
    ];
    for (n, p) in (8..).zip(&cases) {
        let result = insert(&mut producer(&o).await, &id(n), &o, p).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "case {n}");
    }
}

#[tokio::test]
async fn a_sku_and_a_barcode_are_unique_within_an_organization_only() {
    let (a, b) = (org(5), org(6));
    let tagged = Product {
        sku: Some("SODA-500"),
        barcode: Some("6001234567890"),
        ..SODA
    };
    insert(&mut producer(&a).await, &id(20), &a, &tagged)
        .await
        .unwrap();
    let same_sku = Product {
        barcode: None,
        ..tagged
    };
    let result = insert(&mut producer(&a).await, &id(21), &a, &same_sku).await;
    assert_eq!(code(result).as_deref(), Some("23505"));
    let same_barcode = Product {
        sku: None,
        ..tagged
    };
    let result = insert(&mut producer(&a).await, &id(22), &a, &same_barcode).await;
    assert_eq!(code(result).as_deref(), Some("23505"));

    insert(&mut producer(&a).await, &id(23), &a, &SODA)
        .await
        .expect("products without a SKU or barcode never collide");
    insert(&mut producer(&a).await, &id(24), &a, &SODA)
        .await
        .unwrap();
    insert(&mut producer(&b).await, &id(25), &b, &tagged)
        .await
        .expect("another organization may use the same SKU and barcode");
}

#[tokio::test]
async fn an_update_moves_the_version_on_by_one_and_keeps_identity_and_currency() {
    let o = org(7);
    insert(&mut producer(&o).await, &id(30), &o, &SODA)
        .await
        .unwrap();
    let mut conn = producer(&o).await;

    let ok = sqlx::query(
        "UPDATE retail.products SET name = 'Soda 330ml', unit_price_minor = 1200, active = false, \
         sku = 'SODA-330', barcode = '6009', updated_at = clock_timestamp(), version = 2 \
         WHERE id = $1::uuid",
    )
    .bind(id(30))
    .execute(&mut conn)
    .await;
    assert!(ok.is_ok(), "{ok:?}");

    for bad in [
        "UPDATE retail.products SET name = 'x', version = 2 WHERE id = $1::uuid",
        "UPDATE retail.products SET name = 'x', version = 4 WHERE id = $1::uuid",
        "UPDATE retail.products SET name = 'x' WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(bad).bind(id(30)).execute(&mut conn).await;
        assert_eq!(code(result).as_deref(), Some("23514"), "{bad}");
    }
    for denied in [
        "UPDATE retail.products SET currency = 'USD', version = 3 WHERE id = $1::uuid",
        "UPDATE retail.products SET organization_id = id, version = 3 WHERE id = $1::uuid",
        "UPDATE retail.products SET created_by_user_id = id, version = 3 WHERE id = $1::uuid",
        "DELETE FROM retail.products WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(denied).bind(id(30)).execute(&mut conn).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{denied}");
    }
}

async fn insert_change(
    conn: &mut PgConnection,
    change: &str,
    product: &str,
    org: &str,
    old: i64,
    new: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.product_price_changes \
         (id, organization_id, product_id, old_price_minor, new_price_minor, currency, \
          changed_by_user_id, changed_at) \
         VALUES ($1::uuid, $3::uuid, $2::uuid, $4, $5, 'ZMW', $1::uuid, clock_timestamp())",
    )
    .bind(change)
    .bind(product)
    .bind(org)
    .bind(old)
    .bind(new)
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn a_price_change_is_append_only_and_names_a_real_change_to_a_product_here() {
    let (o, other) = (org(8), org(9));
    insert(&mut producer(&o).await, &id(40), &o, &SODA)
        .await
        .unwrap();
    insert(&mut producer(&other).await, &id(41), &other, &SODA)
        .await
        .unwrap();
    let mut conn = producer(&o).await;

    insert_change(&mut conn, &id(42), &id(40), &o, 1_500, 1_200)
        .await
        .unwrap();
    let same = insert_change(&mut conn, &id(43), &id(40), &o, 1_200, 1_200).await;
    assert_eq!(code(same).as_deref(), Some("23514"), "a change changes");
    let out_of_range = insert_change(&mut conn, &id(44), &id(40), &o, 1_200, 0).await;
    assert_eq!(code(out_of_range).as_deref(), Some("23514"));
    let elsewhere = insert_change(&mut conn, &id(45), &id(41), &o, 1_500, 1_200).await;
    assert_eq!(
        code(elsewhere).as_deref(),
        Some("23503"),
        "the product must be this organization's"
    );

    for denied in [
        "UPDATE retail.product_price_changes SET new_price_minor = 1 WHERE id = $1::uuid",
        "DELETE FROM retail.product_price_changes WHERE id = $1::uuid",
    ] {
        let result = sqlx::query(denied).bind(id(42)).execute(&mut conn).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{denied}");
    }
    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM retail.product_price_changes WHERE id = $1::uuid")
            .bind(id(42))
            .fetch_one(&mut producer(&other).await)
            .await
            .unwrap();
    assert_eq!(seen, 0, "invisible to another organization");
}
