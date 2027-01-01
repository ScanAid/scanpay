//! V24 (decided 24 Dec 2026): a sale may name a customer, by id, when it is
//! created. Retail checks the customer through `commerce.customer_v1`, keeps
//! only the id, and shows the customer's current name to readers who may read
//! customers. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_sale_customer_test`.

use scanpay_retail::db::{self, SaleLineRequest, SaleQuery, SaleReader};
use scanpay_tx::CommandError;
use scanpay_types::OrganizationId;
use uuid::Uuid;

mod common;
use common::{member, pool, refused, shop, signed_in, succeeded, superuser};

/// An active customer of `org`, as the superuser (commerce's own commands are
/// tested in the commerce crate).
async fn customer(org: OrganizationId, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO commerce.customers \
           (id, organization_id, display_name, status, customer_informed, created_by_user_id, \
            created_at, version) \
         VALUES ($1, $2, $3, 'active', true, $1, clock_timestamp(), 1)",
    )
    .bind(id)
    .bind(org.as_uuid())
    .bind(name)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    id
}

async fn erase(customer: Uuid) {
    sqlx::query(
        "UPDATE commerce.customers SET display_name = 'Erased customer', phone_e164 = NULL, \
           note = NULL, status = 'erased', erased_at = clock_timestamp(), \
           erased_by_user_id = id, version = version + 1 WHERE id = $1",
    )
    .bind(customer)
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

fn soda(shop: &common::Shop, quantity: u32) -> Vec<SaleLineRequest> {
    vec![SaleLineRequest {
        product_id: shop.soda,
        quantity,
    }]
}

async fn create(
    shop: &common::Shop,
    sale: Uuid,
    customer: Option<Uuid>,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::create_sale_with_customer(
        &pool().await,
        &shop.cashier,
        "req",
        sale,
        &soda(shop, 1),
        customer,
    )
    .await
}

#[tokio::test]
async fn v24_a_sale_names_a_customer_and_shows_their_name() {
    let shop = shop(7_000).await;
    let mulenga = customer(shop.org, "Mulenga").await;
    let sale = Uuid::now_v7();
    let created = succeeded(create(&shop, sale, Some(mulenga)).await);
    assert_eq!(created["customer_id"], mulenga.to_string());
    assert!(
        created["customer_name"].is_null(),
        "a command's stored answer never holds the name"
    );

    let walk_in = succeeded(create(&shop, Uuid::now_v7(), None).await);
    assert!(walk_in["customer_id"].is_null());
    assert!(walk_in["customer_name"].is_null());

    let seen = db::read_sale(&pool().await, SaleReader::Terminal(&shop.cashier), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen["customer_name"], "Mulenga");
}

#[tokio::test]
async fn v24_a_customer_must_be_this_organizations_and_not_erased() {
    let shop = shop(7_010).await;
    let other = common::shop(7_020).await;
    let theirs = customer(other.org, "Chanda").await;
    assert_eq!(
        refused(create(&shop, Uuid::now_v7(), Some(Uuid::now_v7())).await),
        "customer_not_found"
    );
    assert_eq!(
        refused(create(&shop, Uuid::now_v7(), Some(theirs)).await),
        "customer_not_found"
    );
    let gone = customer(shop.org, "Gone").await;
    erase(gone).await;
    let sale = Uuid::now_v7();
    assert_eq!(
        refused(create(&shop, sale, Some(gone)).await),
        "customer_erased"
    );
    // The refusal is stored: a retry of the same sale id and body repeats it.
    assert_eq!(
        refused(create(&shop, sale, Some(gone)).await),
        "customer_erased"
    );
}

#[tokio::test]
async fn v24_a_retry_replays_and_another_customer_with_the_same_sale_id_conflicts() {
    let shop = shop(7_030).await;
    let (first, second) = (
        customer(shop.org, "First").await,
        customer(shop.org, "Second").await,
    );
    let sale = Uuid::now_v7();
    let a = succeeded(create(&shop, sale, Some(first)).await);
    let b = succeeded(create(&shop, sale, Some(first)).await);
    assert_eq!(a, b, "same body, same result");
    assert!(matches!(
        create(&shop, sale, Some(second)).await,
        Err(CommandError::IdempotencyConflict)
    ));
    assert!(matches!(
        create(&shop, sale, None).await,
        Err(CommandError::IdempotencyConflict)
    ));
}

#[tokio::test]
async fn v24_only_readers_who_may_read_customers_see_the_name_and_an_erase_shows_everywhere() {
    let shop = shop(7_040).await;
    let pool = pool().await;
    let finance_user = member(shop.org, 7_050, "finance").await;
    let viewer_user = member(shop.org, 7_051, "viewer").await;
    let finance = signed_in(&pool, &finance_user, shop.org).await;
    let viewer = signed_in(&pool, &viewer_user, shop.org).await;
    let mulenga = customer(shop.org, "Mulenga").await;
    let sale = Uuid::now_v7();
    succeeded(create(&shop, sale, Some(mulenga)).await);

    let by_finance = db::read_sale(&pool, SaleReader::Member(&finance), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_finance["customer_id"], mulenga.to_string());
    assert!(
        by_finance["customer_name"].is_null(),
        "Finance may not read customers, so it doesn't see a name through a sale"
    );
    let by_viewer = db::read_sale(&pool, SaleReader::Member(&viewer), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_viewer["customer_name"], "Mulenga");

    erase(mulenga).await;
    let after = db::read_sale(&pool, SaleReader::Member(&viewer), sale)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after["customer_id"], mulenga.to_string(), "the link stays");
    assert_eq!(after["customer_name"], "Erased customer");
}

#[tokio::test]
async fn v24_the_sales_list_filters_by_customer() {
    let shop = shop(7_060).await;
    let pool = pool().await;
    let (a, b) = (customer(shop.org, "A").await, customer(shop.org, "B").await);
    let mut mine = Vec::new();
    for who in [Some(a), Some(b), Some(a), None] {
        let sale = Uuid::now_v7();
        succeeded(create(&shop, sale, who).await);
        if who == Some(a) {
            mine.push(sale.to_string());
        }
    }
    let page = db::list_sales(
        &pool,
        SaleReader::Member(&shop.owner),
        SaleQuery {
            after: None,
            limit: 50,
            till_session_id: None,
            state: None,
            customer_id: Some(a),
            provisional_reference: None,
            mine: false,
        },
    )
    .await
    .unwrap();
    let mut found: Vec<String> = page
        .sales
        .iter()
        .map(|s| s["sale_id"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    mine.sort();
    assert_eq!(found, mine);
    assert!(page.sales.iter().all(|s| s["customer_id"] == a.to_string()));

    let nobody = db::list_sales(
        &pool,
        SaleReader::Member(&shop.owner),
        SaleQuery {
            after: None,
            limit: 50,
            till_session_id: None,
            state: None,
            customer_id: Some(Uuid::now_v7()),
            provisional_reference: None,
            mine: false,
        },
    )
    .await
    .unwrap();
    assert!(nobody.sales.is_empty());
}
