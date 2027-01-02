//! Importing a product list from a file (slice 2e; POS-10; Mwapsam, 2 Jan
//! 2027), against real PostgreSQL with the real roles: every product is added
//! or none, every bad row is named, and sending a file again adds nothing
//! twice.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_product_import_test`.

use scanpay_retail::{
    db::{self, Imported, ProductEditor},
    domain::product_import::{ProductFile, ROWS_MAX},
};
use scanpay_tx::{CommandError, Outcome};
use scanpay_types::IdempotencyKey;
use serde_json::Value;

mod common;
use common::*;

async fn import(
    who: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    file: &str,
) -> Result<Imported, CommandError> {
    let file = ProductFile::parse(file.as_bytes()).unwrap();
    db::import_products(&pool().await, who, key, "req", file).await
}

fn added(result: Result<Imported, CommandError>) -> Value {
    match result {
        Ok(Imported::Done(done)) => match done.outcome {
            Outcome::Succeeded(value) => value,
            Outcome::Refused(code) => panic!("refused {code}"),
        },
        other => panic!("expected products, got {other:?}"),
    }
}

fn bad(result: Result<Imported, CommandError>) -> Vec<(u64, &'static str)> {
    match result {
        Ok(Imported::BadRows(rows)) => rows.iter().map(|b| (b.row, b.code)).collect(),
        other => panic!("expected bad rows, got {other:?}"),
    }
}

#[tokio::test]
async fn pos_10_a_file_adds_every_product_once() {
    let shop = shop(100).await;
    let file = "name,price,sku,barcode\nMilk,18.05,,6001\nEggs,60,EGG,\nSalt,0.29,,\n";
    let before = count("products", shop.org).await;
    let same = key();
    let done = added(import(&shop.owner, same, file).await);
    assert_eq!(done["products_added"], 3);
    assert_eq!(
        added(import(&shop.owner, same, file).await),
        done,
        "replayed"
    );
    assert!(matches!(
        import(&shop.owner, same, "name,price\nRice,1\n").await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert_eq!(
        bad(import(&shop.owner, key(), file).await),
        [(2, "barcode_taken"), (3, "sku_taken"), (4, "name_taken")],
        "sent again under another key"
    );
    assert_eq!(count("products", shop.org).await, before + 3);
    let prices: Vec<(String, i64, i32, bool)> = sqlx::query_as(
        "SELECT name, unit_price_minor, version, active FROM retail.products \
         WHERE organization_id = $1 AND name IN ('Milk', 'Salt') ORDER BY name",
    )
    .bind(shop.org.as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        prices,
        [
            ("Milk".to_owned(), 1_805, 1, true),
            ("Salt".to_owned(), 29, 1, true)
        ]
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
         AND action = 'import_products' AND actor_ref = $2",
    )
    .bind(shop.org.as_uuid())
    .bind(shop.owner.user_id())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn pos_10_one_bad_row_stops_the_file_and_every_bad_row_is_named() {
    let shop = shop(110).await;
    added(import(&shop.owner, key(), "name,price,barcode\nMilk,18,6001\n").await);
    let before = count("products", shop.org).await;
    let file = "name,price,barcode\n\
                Tea,10,7001\n\
                Milk 2,19,6001\n\
                Free,0,7002\n\
                Tea again,11,7001\n\
                sODA,12,\n";
    assert_eq!(
        bad(import(&shop.manager_in, key(), file).await),
        [
            (3, "barcode_taken"),
            (4, "price_invalid"),
            (5, "barcode_repeated"),
            (6, "name_taken")
        ],
        "what the file shows and what the shop has, together"
    );
    assert_eq!(count("products", shop.org).await, before);
    // Another business has the same barcode: that is no business of theirs.
    let other = common::shop(115).await;
    added(import(&other.owner, key(), "name,price,barcode\nMilk,18,6001\n").await);
}

/// The shop frees the SKU a file clashed with: the key was refused for it, and
/// says so rather than naming no row; a new key adds the file.
#[tokio::test]
async fn pos_10_a_key_refused_for_rows_now_free_asks_for_a_new_one() {
    let shop = shop(140).await;
    let old = added(import(&shop.owner, key(), "name,price,sku\nMilk,18,A1\n").await);
    assert_eq!(old["products_added"], 1);
    let (file, same) = ("name,price,sku\nMilk 2,19,A1\n", key());
    assert_eq!(
        bad(import(&shop.owner, same, file).await),
        [(2, "sku_taken")]
    );
    sqlx::query(
        "UPDATE retail.products SET sku = 'A2', version = version + 1 \
         WHERE organization_id = $1 AND sku = 'A1'",
    )
    .bind(shop.org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    for _ in 0..2 {
        let again = import(&shop.owner, same, file).await;
        assert!(matches!(again, Ok(Imported::KeyRefused)), "{again:?}");
    }
    assert_eq!(
        added(import(&shop.owner, key(), file).await)["products_added"],
        1
    );
}

#[tokio::test]
async fn pos_10_only_an_owner_or_manager_imports() {
    let shop = shop(120).await;
    let cashier = signed_in(&pool().await, &shop.cashier_user, shop.org).await;
    for file in ["name,price\nRice,1\n", "name,price\nRice,0\n"] {
        for refusal in [
            import(&cashier, key(), file).await,
            import(&shop.cashier, key(), file).await,
        ] {
            match refusal {
                Err(CommandError::Refused("not_permitted")) => {}
                Ok(Imported::Done(done)) => {
                    assert_eq!(done.outcome, Outcome::Refused("not_permitted".into()));
                }
                other => panic!("{other:?}"),
            }
        }
    }
    let till = shop.cashier.till_id();
    let manager = at_till(&pool().await, &shop.manager, shop.org, till).await;
    added(import(&manager, key(), "name,price\nRice,1\n").await);
}

/// 5,000 rows at once; then the connection is lost halfway, which adds none,
/// and the same request sent again adds them all.
#[tokio::test]
async fn pos_10_5000_products_are_added_or_none_when_the_connection_is_lost() {
    let shop = shop(130).await;
    let before = count("products", shop.org).await;
    let mut file = String::from("name,price,sku,barcode\n");
    for n in 0..ROWS_MAX {
        file.push_str(&format!("Product {n},{}.05,S{n},9{n:06}\n", n + 1));
    }
    // Someone else is adding the last barcode, so the import waits with its
    // products written and not committed.
    let mut blocker = superuser().await;
    sqlx::query("BEGIN").execute(&mut blocker).await.unwrap();
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, barcode, created_by_user_id, created_at, updated_at, version) \
         VALUES (gen_random_uuid(), $1, 'Blocker', true, 1, 'ZMW', $2, $1, now(), now(), 1)",
    )
    .bind(shop.org.as_uuid())
    .bind(format!("9{:06}", ROWS_MAX - 1))
    .execute(&mut blocker)
    .await
    .unwrap();
    let same = key();
    let lost = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        import(&shop.owner, same, &file),
    )
    .await;
    assert!(lost.is_err(), "still waiting when the connection is lost");
    sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();
    assert_eq!(count("products", shop.org).await, before);

    let done = added(import(&shop.owner, same, &file).await);
    assert_eq!(done["products_added"], 5_000);
    assert_eq!(count("products", shop.org).await, before + 5_000);
    assert_eq!(added(import(&shop.owner, same, &file).await), done);
    let named = bad(import(&shop.owner, key(), &file).await);
    assert_eq!(named.len(), 5_000);
    assert_eq!(
        (named[0], named[4_999]),
        ((2, "sku_taken"), (5_001, "sku_taken"))
    );
}
