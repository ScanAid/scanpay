//! V23 (decided 25 Dec 2026, half-up rounding): an organization's sales tax
//! rate. Prices include tax; the Owner sets one percentage with a start time;
//! a sale keeps the rate in force when it was made and the tax part of its
//! payable amount, rounded half up; the receipt shows it. Against real
//! PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_tax_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::tax::TaxRate,
};
use scanpay_tx::CommandError;
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{Shop, key, member, pool, refused, sell, shop, signed_in, succeeded};

fn rate(text: &str) -> TaxRate {
    TaxRate::parse_percent(text).unwrap()
}

async fn set(
    shop: &Shop,
    percent: &str,
    from: Option<&str>,
) -> Result<scanpay_tx::Completed, CommandError> {
    db::create_tax_rate(
        &pool().await,
        &shop.owner,
        key(),
        "req",
        rate(percent),
        from,
    )
    .await
}

/// The sale as the owner's token reads it.
async fn read(shop: &Shop, sale: Uuid) -> Value {
    db::read_sale(&pool().await, SaleReader::Member(&shop.owner), sale)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn v23_the_owner_sets_a_rate_that_starts_now_and_it_is_in_force() {
    let shop = shop(8_000).await;
    let none = db::list_tax_rates(&pool().await, &shop.owner, None, 50)
        .await
        .unwrap();
    assert!(none.current.is_none() && none.rates.is_empty());

    let made = succeeded(set(&shop, "16", None).await);
    assert_eq!(made["rate_percent"], "16.00");
    assert!(made["tax_rate_id"].is_string() && made["effective_from"].is_string());

    let page = db::list_tax_rates(&pool().await, &shop.owner, None, 50)
        .await
        .unwrap();
    assert_eq!(page.current.unwrap()["rate_percent"], "16.00");
    assert_eq!(page.rates.len(), 1);
}

#[tokio::test]
async fn v23_a_rate_that_starts_later_is_listed_but_not_in_force() {
    let shop = shop(8_010).await;
    succeeded(set(&shop, "16", None).await);
    succeeded(set(&shop, "20", Some("2099-01-01T00:00:00Z")).await);
    let page = db::list_tax_rates(&pool().await, &shop.owner, None, 50)
        .await
        .unwrap();
    assert_eq!(page.current.unwrap()["rate_percent"], "16.00");
    assert_eq!(page.rates.len(), 2);
    assert_eq!(page.rates[0]["rate_percent"], "20.00", "newest first");
}

#[tokio::test]
async fn v23_a_rate_cannot_start_in_the_past() {
    let shop = shop(8_020).await;
    let from = "2020-01-01T00:00:00Z";
    assert_eq!(
        refused(set(&shop, "16", Some(from)).await),
        "effective_from_in_past"
    );
    // The refusal is stored: the same key and body repeat it.
    let k = key();
    let first =
        db::create_tax_rate(&pool().await, &shop.owner, k, "req", rate("16"), Some(from)).await;
    let again =
        db::create_tax_rate(&pool().await, &shop.owner, k, "req", rate("16"), Some(from)).await;
    assert_eq!(refused(first), "effective_from_in_past");
    assert_eq!(refused(again), "effective_from_in_past");
}

#[tokio::test]
async fn v23_a_retry_replays_and_another_rate_with_the_same_key_conflicts() {
    let shop = shop(8_030).await;
    let k = key();
    let a = succeeded(
        db::create_tax_rate(&pool().await, &shop.owner, k, "req", rate("16"), None).await,
    );
    let b = succeeded(
        db::create_tax_rate(&pool().await, &shop.owner, k, "req", rate("16"), None).await,
    );
    assert_eq!(a, b);
    assert!(matches!(
        db::create_tax_rate(&pool().await, &shop.owner, k, "req", rate("17"), None).await,
        Err(CommandError::IdempotencyConflict)
    ));
    let page = db::list_tax_rates(&pool().await, &shop.owner, None, 50)
        .await
        .unwrap();
    assert_eq!(page.rates.len(), 1, "the retry added nothing");
}

#[tokio::test]
async fn dec31_only_the_owner_sets_a_rate_and_owner_manager_and_finance_read_it() {
    let shop = shop(8_040).await;
    let pool = pool().await;
    let finance_user = member(shop.org, 8_050, "finance").await;
    let viewer_user = member(shop.org, 8_051, "viewer").await;
    let finance = signed_in(&pool, &finance_user, shop.org).await;
    let viewer = signed_in(&pool, &viewer_user, shop.org).await;
    for (who, name) in [
        (&shop.manager_in, "manager"),
        (&finance, "finance"),
        (&viewer, "viewer"),
    ] {
        let result = db::create_tax_rate(&pool, who, key(), "req", rate("16"), None).await;
        assert!(
            matches!(result, Err(CommandError::Refused("not_permitted"))),
            "{name}"
        );
    }
    succeeded(set(&shop, "16", None).await);
    for who in [&shop.manager_in, &finance] {
        assert!(
            db::list_tax_rates(&pool, who, None, 50)
                .await
                .unwrap()
                .current
                .is_some()
        );
    }
    for who in [&viewer] {
        assert!(matches!(
            db::list_tax_rates(&pool, who, None, 50).await,
            Err(CommandError::Refused("not_permitted"))
        ));
    }
}

#[tokio::test]
async fn r8_another_organization_sees_and_inherits_no_rate() {
    let (one, two) = (shop(8_060).await, shop(8_070).await);
    succeeded(set(&one, "16", None).await);
    let theirs = db::list_tax_rates(&pool().await, &two.owner, None, 50)
        .await
        .unwrap();
    assert!(theirs.current.is_none() && theirs.rates.is_empty());
    let sale = sell(&two, &[(two.soda, 2)], 3_000).await;
    assert_eq!(read(&two, sale).await["tax"], Value::Null);
}

#[tokio::test]
async fn v23_a_sale_with_no_rate_set_has_no_tax_breakdown() {
    let shop = shop(8_080).await;
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    assert_eq!(read(&shop, sale).await["tax"], Value::Null);
}

#[tokio::test]
async fn v23_a_sale_keeps_the_rate_it_was_made_at_and_its_tax_part() {
    let shop = shop(8_090).await;
    succeeded(set(&shop, "16", None).await);
    // K30.00 at 16%: 413.79, half up 414; the rest, 2586, is not tax.
    let first = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let seen = read(&shop, first).await;
    assert_eq!(seen["tax"]["rate_percent"], "16.00");
    assert_eq!(seen["tax"]["tax_minor"], 414);
    assert_eq!(seen["tax"]["net_minor"], 2_586);

    // The rate changes; the earlier sale does not.
    succeeded(set(&shop, "20", None).await);
    let second = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let later = read(&shop, second).await;
    assert_eq!(later["tax"]["rate_percent"], "20.00");
    assert_eq!(later["tax"]["tax_minor"], 500);
    assert_eq!(
        read(&shop, first).await["tax"],
        seen["tax"],
        "history never moves"
    );

    // A rate of zero is a rate: a breakdown with no tax in it.
    succeeded(set(&shop, "0", None).await);
    let third = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let zero = read(&shop, third).await;
    assert_eq!(zero["tax"]["rate_percent"], "0.00");
    assert_eq!(zero["tax"]["tax_minor"], 0);
    assert_eq!(zero["tax"]["net_minor"], 3_000);
}

#[tokio::test]
async fn v23_the_total_the_customer_pays_never_changes_with_the_rate() {
    let shop = shop(8_100).await;
    let before = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    succeeded(set(&shop, "16", None).await);
    let after = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    for sale in [before, after] {
        let seen = read(&shop, sale).await;
        assert_eq!(seen["payable_minor"], 3_000);
        assert_eq!(seen["state"], "completed");
    }
}

#[tokio::test]
async fn v23_a_receipt_shows_the_tax_part_and_a_reprint_shows_the_same() {
    let shop = shop(8_110).await;
    succeeded(set(&shop, "16", None).await);
    let sale = sell(&shop, &[(shop.soda, 2)], 3_000).await;
    let number = read(&shop, sale).await["receipt_number"]
        .as_str()
        .unwrap()
        .to_owned();
    let receipt = db::read_receipt(&pool().await, SaleReader::Member(&shop.owner), &number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt["tax"]["rate_percent"], "16.00");
    assert_eq!(receipt["tax"]["tax_minor"], 414);
    assert_eq!(receipt["tax"]["net_minor"], 2_586);
    succeeded(db::reprint_receipt(&pool().await, &shop.cashier, key(), "req", &number).await);
    // The rate changes after the sale; the receipt keeps the sale's own.
    succeeded(set(&shop, "20", None).await);
    let again = db::read_receipt(&pool().await, SaleReader::Member(&shop.owner), &number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again["tax"], receipt["tax"]);
}
