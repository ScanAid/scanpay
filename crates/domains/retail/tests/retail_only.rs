//! POS-26 (finding 4, Mwapsam 26 Dec 2026): each organization runs exactly
//! one product, with its own transaction lifecycle, so Retail's lifecycle
//! commands (sales, tenders, voids, returns, cash refunds, offline sync and
//! its review queue) refuse `product_not_enabled` outside Retail. Tills,
//! sessions, the catalogue, stock, reports and exports stay shared. Against
//! real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_retail_only_test`.

use scanpay_retail::{
    db::{self, Resolution, Resolve, SaleLineRequest},
    domain::{refund::ReturnLine, sale::ClientFigures},
};
use scanpay_tx::testing;
use scanpay_types::Product;
use uuid::Uuid;

mod common;
use common::{give_back, k, key, options, pool, refused, sell, shop, succeeded, two_sodas};

const NOT_ENABLED: &str = "product_not_enabled";

#[tokio::test]
async fn pos_26_a_seeded_shop_runs_retail_and_sells() {
    let shop = shop(10).await;
    let sale = sell(&shop, &[(shop.soda, 1)], 1_500).await;
    assert!(!sale.is_nil());
}

#[tokio::test]
async fn pos_26_retail_lifecycle_commands_are_refused_outside_retail() {
    let shop = shop(20).await;
    let pool = pool().await;
    // Records made while the shop ran Retail, so each command below has
    // something real to act on.
    let completed = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let returned = give_back(&shop, completed, 1).await;
    let open_sale = Uuid::now_v7();
    let line = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    succeeded(db::create_sale(&pool, &shop.cashier, "req", open_sale, &line).await);

    testing::seed_product(&options().await, shop.org, Product::Restaurant).await;

    let lines = [SaleLineRequest {
        product_id: shop.bread,
        quantity: 1,
    }];
    assert_eq!(
        refused(db::create_sale(&pool, &shop.cashier, "req", Uuid::now_v7(), &lines).await),
        NOT_ENABLED,
        "create a sale"
    );
    let figures = ClientFigures {
        payable: k(1_500),
        cash_received: k(1_500),
        change: k(0),
    };
    assert_eq!(
        refused(db::tender_sale(&pool, &shop.cashier, key(), "req", open_sale, figures).await),
        NOT_ENABLED,
        "tender a sale"
    );
    assert_eq!(
        refused(db::void_sale(&pool, &shop.cashier, key(), "req", open_sale, "mistake").await),
        NOT_ENABLED,
        "void a sale"
    );
    let back = [ReturnLine {
        line_no: 1,
        quantity: 1,
        restock: false,
    }];
    assert_eq!(
        refused(
            db::record_return(
                &pool,
                &shop.manager_in,
                key(),
                "req",
                completed,
                &back,
                "Damaged"
            )
            .await
        ),
        NOT_ENABLED,
        "record a return"
    );
    assert_eq!(
        refused(
            db::request_cash_refund(&pool, &shop.cashier, key(), "req", returned, k(1_500)).await
        ),
        NOT_ENABLED,
        "request a cash refund"
    );
    assert_eq!(
        refused(db::execute_cash_refund(&pool, &shop.cashier, key(), "req", Uuid::now_v7()).await),
        NOT_ENABLED,
        "execute a cash refund"
    );
    let offline = two_sodas(&shop, 60_000, 1).await;
    assert_eq!(
        refused(db::sync_sale(&pool, &shop.cashier, "req", &offline).await),
        NOT_ENABLED,
        "sync an offline sale"
    );
    let held = Uuid::now_v7();
    assert_eq!(
        refused(
            db::accept_held_sale(&pool, &shop.manager_in, key(), "req", held, None, None).await
        ),
        NOT_ENABLED,
        "accept a held sale"
    );
    assert_eq!(
        refused(db::reject_held_sale(&pool, &shop.manager_in, key(), "req", held, "no").await),
        NOT_ENABLED,
        "reject a held sale"
    );
    let resolve = Resolve {
        resolution: Resolution::Duplicate,
        reason: "same sale",
        stock: None,
        made_by: None,
    };
    assert_eq!(
        refused(db::resolve_held_sale(&pool, &shop.manager_in, key(), "req", held, resolve).await),
        NOT_ENABLED,
        "resolve a held sale"
    );
}

#[tokio::test]
async fn pos_26_a_refusal_outside_retail_is_stored_for_the_sale_id() {
    let shop = shop(30).await;
    let pool = pool().await;
    testing::seed_product(&options().await, shop.org, Product::Restaurant).await;
    let sale = Uuid::now_v7();
    let lines = [SaleLineRequest {
        product_id: shop.soda,
        quantity: 1,
    }];
    let first = refused(db::create_sale(&pool, &shop.cashier, "req", sale, &lines).await);
    let again = refused(db::create_sale(&pool, &shop.cashier, "req", sale, &lines).await);
    assert_eq!((first.as_str(), again.as_str()), (NOT_ENABLED, NOT_ENABLED));
}
