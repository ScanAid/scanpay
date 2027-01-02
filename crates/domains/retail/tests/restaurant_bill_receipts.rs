//! POS-08, POS-09 and V5 (decided by Mwapsam 27 Dec 2026): a paid
//! Restaurant bill's receipt, found by its number and reprinted at a till by
//! the same rule as a sale's. A member reads it with `sale.read`; at a till,
//! `sale.read`, or `sale.read_own` for a till session the cashier opened, reads
//! and (with `receipt.reprint`) reprints it. Anything else learns nothing
//! (`receipt_not_found` / no receipt), and another product's organization is
//! refused `product_not_enabled`. A reprint is numbered per bill and never
//! makes a bill or a number. Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_retail_restaurant_bill_receipts_test`.

use scanpay_retail::{
    db::{self, SaleReader},
    domain::{
        restaurant::TableName,
        sale::{TenderIntent, TenderKind},
    },
};
use scanpay_tx::{Cashier, CommandError, Completed, SignedIn, testing};
use scanpay_types::{IdempotencyKey, OrganizationId, Product};
use serde_json::Value;
use uuid::Uuid;

mod common;
use common::{
    at_till, k, key, member, options, pool, product, refused, shop, shop_address, signed_in,
    succeeded, superuser, user, uuid,
};

struct Cafe {
    org: OrganizationId,
    owner: SignedIn,
    /// The owner at the till: holds `sale.read`.
    owner_at_till: Cashier,
    /// Opened the till session.
    host: Cashier,
    /// Another cashier at the till, who didn't open the session.
    waiter: Cashier,
    till_code: String,
    table: Uuid,
    soda: Uuid,
}

async fn cafe(n: u32) -> Cafe {
    let pool = pool().await;
    let options = options().await;
    let owner_user = user(n).await;
    let org = testing::seed_organization(&options, owner_user.user_id, "active").await;
    testing::seed_product(&options, org, Product::Restaurant).await;
    let till = testing::seed_till(&options, org).await;
    let owner_at_till = at_till(&pool, &owner_user, org, till).await;
    let host = at_till(&pool, &member(org, n + 1, "cashier").await, org, till).await;
    let waiter = at_till(&pool, &member(org, n + 2, "cashier").await, org, till).await;
    succeeded(db::open_till_session(&pool, &host, key(), "req", till, k(10_000)).await);
    let owner = signed_in(&pool, &owner_user, org).await;
    let table = succeeded(
        db::create_restaurant_table(
            &pool,
            &owner,
            key(),
            "req",
            &TableName::parse("T1").unwrap(),
            None,
        )
        .await,
    );
    let till_code: String = sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap();
    Cafe {
        org,
        owner,
        owner_at_till,
        host,
        waiter,
        till_code,
        table: uuid(&table, "table_id"),
        soda: product(org, "Soda", 1_500).await,
    }
}

/// A paid bill for two sodas at T1 (K30): its id and receipt number.
async fn paid_bill(cafe: &Cafe) -> (Uuid, String) {
    let pool = pool().await;
    let order = Uuid::now_v7();
    succeeded(db::open_order(&pool, &cafe.waiter, "req", order, Some(cafe.table)).await);
    succeeded(db::add_order_line(&pool, &cafe.waiter, key(), "req", order, cafe.soda, 2).await);
    let bill = succeeded(db::produce_bill(&pool, &cafe.waiter, key(), "req", order).await);
    let bill = uuid(&bill, "bill_id");
    let cash = TenderIntent {
        payable: k(3_000),
        amount: None,
        kind: TenderKind::Cash {
            received: k(5_000),
            change: k(2_000),
        },
    };
    let paid = succeeded(db::tender_bill(&pool, &cafe.host, key(), "req", bill, cash, false).await);
    let number = paid["receipt_number"].as_str().unwrap().to_owned();
    (bill, number)
}

async fn read(reader: SaleReader<'_>, number: &str) -> Result<Option<Value>, CommandError> {
    db::read_bill_receipt(&pool().await, reader, number).await
}

async fn reprint_with(
    who: &Cashier,
    key: IdempotencyKey,
    number: &str,
) -> Result<Completed, CommandError> {
    db::reprint_bill_receipt(&pool().await, who, key, "req-reprint", number).await
}

#[tokio::test]
async fn pos08_a_paid_bills_receipt_is_found_by_its_number() {
    let cafe = cafe(10).await;
    shop_address(cafe.org, "Plot 1").await;
    let (bill, number) = paid_bill(&cafe).await;
    // Slice 2d: later changes never reach a receipt already issued.
    shop_address(cafe.org, "Plot 2").await;

    let receipt = read(SaleReader::Member(&cafe.owner), &number)
        .await
        .unwrap()
        .expect("the owner reads it");
    assert_eq!(receipt["receipt_number"], number.as_str());
    assert_eq!(uuid(&receipt, "bill_id"), bill);
    assert_eq!(receipt["status"], "paid");
    assert_eq!(receipt["total_minor"], 3_000);
    assert_eq!(receipt["call_number"], 1);
    assert_eq!(receipt["table"]["name"], "T1");
    assert_eq!(receipt["till"]["code"], cafe.till_code.as_str());
    assert!(receipt["organization_name"].is_string(), "{receipt}");
    assert!(receipt["issued_at"].is_string(), "{receipt}");
    assert_eq!(receipt["tpin"], "1002003004");
    assert_eq!(receipt["branch_phone"], "+260211234567");
    assert_eq!(receipt["branch_address"], "Plot 1");
    assert_eq!(receipt["lines"][0]["product_name"], "Soda");
    assert_eq!(receipt["tenders"][0]["change_minor"], 2_000);
    assert_eq!(receipt["reprint_count"], 0);
    assert!(receipt["reprint"].is_null());

    // At the till: the session's opener, and anyone with sale.read.
    assert_eq!(
        read(SaleReader::Terminal(&cafe.host), &number)
            .await
            .unwrap(),
        Some(receipt.clone())
    );
    assert!(
        read(SaleReader::Terminal(&cafe.owner_at_till), &number)
            .await
            .unwrap()
            .is_some()
    );
    // A cashier who didn't open the session learns nothing; nor does a
    // number nobody issued.
    assert_eq!(
        read(SaleReader::Terminal(&cafe.waiter), &number)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        read(SaleReader::Member(&cafe.owner), "B01-T99-000001")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn pos09_a_reprint_is_numbered_per_bill_and_a_retry_replays() {
    let cafe = cafe(20).await;
    let (bill, number) = paid_bill(&cafe).await;
    let first_key = key();
    let first = succeeded(reprint_with(&cafe.host, first_key, &number).await);
    assert_eq!(uuid(&first, "bill_id"), bill);
    assert_eq!(first["reprint"]["reprint_no"], 1);
    assert_eq!(first["reprint"]["till_code"], cafe.till_code.as_str());
    assert!(first["reprint"]["printed_at"].is_string());
    assert_eq!(first["reprint_count"], 1);
    assert_eq!(
        succeeded(reprint_with(&cafe.host, first_key, &number).await),
        first,
        "a retry replays"
    );
    let second = succeeded(reprint_with(&cafe.owner_at_till, key(), &number).await);
    assert_eq!(second["reprint"]["reprint_no"], 2);
    assert_eq!(
        read(SaleReader::Member(&cafe.owner), &number)
            .await
            .unwrap()
            .unwrap()["reprint_count"],
        2
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.restaurant_bill_reprints WHERE organization_id = $1",
    )
    .bind(cafe.org.as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(rows, 2, "a reprint makes no bill and no number");
}

#[tokio::test]
async fn pos09_only_the_sessions_opener_or_sale_read_reprints_and_refusals_are_stored() {
    let cafe = cafe(30).await;
    let (_, number) = paid_bill(&cafe).await;
    let waiter_key = key();
    assert_eq!(
        refused(reprint_with(&cafe.waiter, waiter_key, &number).await),
        "not_permitted"
    );
    assert_eq!(
        refused(reprint_with(&cafe.waiter, waiter_key, &number).await),
        "not_permitted",
        "stored"
    );
    assert_eq!(
        refused(reprint_with(&cafe.host, key(), "B01-T99-000001").await),
        "receipt_not_found"
    );
}

#[tokio::test]
async fn v5_bill_receipts_are_refused_outside_restaurant() {
    let retail = shop(40).await;
    assert!(matches!(
        read(SaleReader::Member(&retail.owner), "B01-T01-000001").await,
        Err(CommandError::Refused("product_not_enabled"))
    ));
    assert_eq!(
        refused(reprint_with(&retail.cashier, key(), "B01-T01-000001").await),
        "product_not_enabled"
    );
}
