//! Phase 1 receipts, reprints and the sales list (04 §8.4; POS-08, POS-09;
//! 05 §2) against real PostgreSQL with the real roles: `read_receipt`,
//! `reprint_receipt` through the POS runner, and `list_sales`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_receipts_test`. Each
//! test seeds its own users, organization, till, products and devices.

use scanpay_retail::{
    db::{self, SaleLineRequest, SaleQuery, SaleReader},
    domain::{
        sale::{ClientFigures, SaleState},
        till_session::cash_amount,
    },
};
use scanpay_tx::{
    Cashier, CommandError, Completed, Outcome, SignedIn, authenticate, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_receipts_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 4).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

/// `who`'s own token, bound to `org`.
async fn signed_in(pool: &PgPool, who: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, who, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

struct Shop {
    org: OrganizationId,
    till: Uuid,
    soda: Uuid,
}

/// An organization founded by `owner`, a till and a K15 soda.
async fn shop(owner: &SeededUser) -> Shop {
    let options = options().await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let till = testing::seed_till(&options, org).await;
    let soda = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1, $2, 'Soda', true, 1500, 'ZMW', $1, clock_timestamp(), clock_timestamp(), 1)",
    )
    .bind(soda)
    .bind(org.as_uuid())
    .execute(&mut superuser().await)
    .await
    .unwrap();
    Shop { org, till, soda }
}

async fn till_code(till: Uuid) -> String {
    sqlx::query_scalar("SELECT code FROM retail.tills WHERE id = $1")
        .bind(till)
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

/// `who` signed in as cashier on a new terminal for `till`.
async fn at_till(pool: &PgPool, who: &SeededUser, org: OrganizationId, till: Uuid) -> Cashier {
    let options = options().await;
    let device = testing::seed_device(&options, org, till, Uuid::now_v7().as_bytes()).await;
    let seeded = testing::seed_cashier_session(&options, who, org, device).await;
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

async fn open_till(pool: &PgPool, cashier: &Cashier) -> Uuid {
    let opened = succeeded(
        db::open_till_session(
            pool,
            cashier,
            key(),
            "req",
            cashier.till_id(),
            cash_amount(0, "ZMW").unwrap(),
        )
        .await,
    );
    opened["till_session_id"].as_str().unwrap().parse().unwrap()
}

/// An open sale of `quantity` sodas.
async fn open_sale(pool: &PgPool, cashier: &Cashier, shop: &Shop, quantity: u32) -> Uuid {
    let sale = Uuid::now_v7();
    let line = SaleLineRequest {
        product_id: shop.soda,
        quantity,
    };
    succeeded(db::create_sale(pool, cashier, "req-create", sale, &[line]).await);
    sale
}

/// A completed sale of one soda, paid exactly; returns its id and receipt
/// number.
async fn sold(pool: &PgPool, cashier: &Cashier, shop: &Shop) -> (Uuid, String) {
    let sale = open_sale(pool, cashier, shop, 1).await;
    let k15 = cash_amount(1_500, "ZMW").unwrap();
    let done = succeeded(
        db::tender_sale(
            pool,
            cashier,
            key(),
            "req-tender",
            sale,
            ClientFigures {
                payable: k15,
                cash_received: k15,
                change: cash_amount(0, "ZMW").unwrap(),
            },
        )
        .await,
    );
    (sale, done["receipt_number"].as_str().unwrap().to_owned())
}

async fn reprint(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    number: &str,
) -> Result<Completed, CommandError> {
    db::reprint_receipt(pool, cashier, key, "req-reprint", number).await
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn query(limit: u16) -> SaleQuery {
    SaleQuery {
        after: None,
        limit,
        till_session_id: None,
        state: None,
        customer_id: None,
        provisional_reference: None,
        mine: false,
    }
}

fn ids(page: &[Value]) -> Vec<Uuid> {
    page.iter()
        .map(|s| s["sale_id"].as_str().unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn pos09_a_reprint_is_numbered_per_receipt_and_never_a_new_sale() {
    let pool = pool().await;
    let owner = user(1).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 2, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    let (sale, number) = sold(&pool, &cashier, &shop).await;
    let (_, other_number) = sold(&pool, &cashier, &shop).await;

    let first_key = key();
    let first = succeeded(reprint(&pool, &cashier, first_key, &number).await);
    assert_eq!(first["receipt_number"], number.as_str());
    assert_eq!(first["sale_id"], sale.to_string());
    assert_eq!(first["reprint"]["reprint_no"], 1);
    assert_eq!(first["reprint"]["till_id"], shop.till.to_string());
    assert_eq!(first["reprint_count"], 1);

    let second = succeeded(reprint(&pool, &cashier, key(), &number).await);
    assert_eq!(second["reprint"]["reprint_no"], 2);
    assert_eq!(second["receipt_number"], number.as_str());

    let replay = reprint(&pool, &cashier, first_key, &number).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, Outcome::Succeeded(first));
    assert!(matches!(
        reprint(&pool, &cashier, first_key, &other_number).await,
        Err(CommandError::IdempotencyConflict)
    ));

    let mut conn = superuser().await;
    let (sales, receipts, reprints, audits): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM retail.pos_sales WHERE organization_id = $1), \
                (SELECT count(*) FROM retail.receipts WHERE organization_id = $1), \
                (SELECT count(*) FROM retail.receipt_reprints WHERE organization_id = $1 \
                   AND printed_by_user_id = $2), \
                (SELECT count(*) FROM shared.audit_records WHERE organization_id = $1 \
                   AND action = 'reprint_receipt' AND outcome = 'succeeded')",
    )
    .bind(shop.org.as_uuid())
    .bind(cashier_user.user_id)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!((sales, receipts, reprints, audits), (2, 2, 2, 2));
}

/// The details every one of `org`'s branches and the business show from now on.
async fn shop_details(org: OrganizationId, name: &str, tpin: &str, phone: &str, address: &str) {
    let mut conn = superuser().await;
    sqlx::query("UPDATE shared.organizations SET trading_name = $2, tpin = $3 WHERE id = $1")
        .bind(org.as_uuid())
        .bind(name)
        .bind(tpin)
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("UPDATE shared.branches SET phone = $2, address = $3 WHERE organization_id = $1")
        .bind(org.as_uuid())
        .bind(phone)
        .bind(address)
        .execute(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn slice_2d_a_receipt_and_its_reprints_keep_the_shops_details_as_issued() {
    let pool = pool().await;
    let owner = user(80).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    shop_details(
        shop.org,
        "Kabwe Mart",
        "1002003004",
        "+260215111111",
        "Plot 1",
    )
    .await;
    let (_, number) = sold(&pool, &cashier, &shop).await;
    shop_details(
        shop.org,
        "New Mart",
        "2003004005",
        "+260215222222",
        "Plot 2",
    )
    .await;
    let (_, later) = sold(&pool, &cashier, &shop).await;

    let shown = |receipt: &Value| {
        [
            "organization_name",
            "tpin",
            "branch_phone",
            "branch_address",
        ]
        .map(|field| receipt[field].as_str().unwrap_or("none").to_owned())
    };
    let old = ["Kabwe Mart", "1002003004", "+260215111111", "Plot 1"];
    let read = async |number: &str| {
        db::read_receipt(&pool, SaleReader::Terminal(&cashier), number)
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(shown(&read(&number).await), old);
    let reprinted = succeeded(reprint(&pool, &cashier, key(), &number).await);
    assert_eq!(shown(&reprinted), old, "a reprint never changes");
    assert_eq!(
        shown(&read(&later).await),
        ["New Mart", "2003004005", "+260215222222", "Plot 2"]
    );

    // A receipt from before these were kept: empty, never today's.
    sqlx::query("DELETE FROM retail.receipt_shops WHERE organization_id = $1 AND number = $2")
        .bind(shop.org.as_uuid())
        .bind(&number)
        .execute(&mut superuser().await)
        .await
        .unwrap();
    assert_eq!(
        shown(&read(&number).await),
        ["New Mart", "none", "none", "none"]
    );
}

#[tokio::test]
async fn pos09_dec31_who_reprints_and_where() {
    let pool = pool().await;
    let owner = user(3).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 4, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    let (_, number) = sold(&pool, &cashier, &shop).await;

    let other_user = member(shop.org, 5, "cashier").await;
    let other = at_till(&pool, &other_user, shop.org, shop.till).await;
    assert_eq!(
        refused(reprint(&pool, &other, key(), &number).await),
        "not_permitted",
        "a cashier reprints only their own till sessions' receipts"
    );

    // A manager at another till, with no open till session there: the
    // reprint records that till.
    let back_till = testing::seed_till(&options().await, shop.org).await;
    let manager_user = member(shop.org, 6, "manager").await;
    let manager = at_till(&pool, &manager_user, shop.org, back_till).await;
    let done = succeeded(reprint(&pool, &manager, key(), &number).await);
    assert_eq!(done["reprint"]["till_id"], back_till.to_string());
    assert_eq!(done["reprint"]["till_code"], till_code(back_till).await);
    assert_eq!(
        done["till"]["till_id"],
        shop.till.to_string(),
        "issued here"
    );

    assert_eq!(
        refused(reprint(&pool, &manager, key(), "B01-TNONE-000001").await),
        "receipt_not_found"
    );
    assert_eq!(
        refused(reprint(&pool, &manager, key(), "not a number").await),
        "receipt_not_found"
    );

    let owner_b = user(7).await;
    let b = self::shop(&owner_b).await;
    let cashier_b = at_till(&pool, &owner_b, b.org, b.till).await;
    assert_eq!(
        refused(reprint(&pool, &cashier_b, key(), &number).await),
        "receipt_not_found",
        "another organization's receipt"
    );
}

#[tokio::test]
async fn p_two_reprints_at_once_never_share_a_number() {
    let pool = pool().await;
    let owner = user(8).await;
    let shop = shop(&owner).await;
    let cashier = at_till(&pool, &owner, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    let (_, number) = sold(&pool, &cashier, &shop).await;

    let (a, b) = tokio::join!(
        reprint(&pool, &cashier, key(), &number),
        reprint(&pool, &cashier, key(), &number)
    );
    let mut numbers = [
        succeeded(a)["reprint"]["reprint_no"].as_i64().unwrap(),
        succeeded(b)["reprint"]["reprint_no"].as_i64().unwrap(),
    ];
    numbers.sort_unstable();
    assert_eq!(numbers, [1, 2]);
}

#[tokio::test]
async fn pos08_dec31_r8_who_reads_a_receipt() {
    let pool = pool().await;
    let owner = user(9).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 10, "cashier").await;
    let viewer = member(shop.org, 11, "viewer").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    let (sale, number) = sold(&pool, &cashier, &shop).await;

    let receipt = db::read_receipt(&pool, SaleReader::Terminal(&cashier), &number)
        .await
        .unwrap()
        .expect("the cashier's own receipt");
    assert_eq!(receipt["receipt_number"], number.as_str());
    assert_eq!(receipt["sale_id"], sale.to_string());
    assert_eq!(receipt["organization_name"], "Test Organization Ltd");
    assert_eq!(receipt["till"]["code"], till_code(shop.till).await);
    assert_eq!(receipt["till"]["name"], "Front");
    assert_eq!(receipt["currency"], "ZMW");
    assert_eq!(receipt["payable_minor"], 1_500);
    assert_eq!(receipt["lines"][0]["product_name"], "Soda");
    assert_eq!(receipt["tender"]["cash_received_minor"], 1_500);
    assert_eq!(receipt["reprint_count"], 0);
    assert_eq!(receipt["reprint"], Value::Null);
    assert!(receipt["issued_at"].as_str().unwrap().ends_with('Z'));

    let viewer_in = signed_in(&pool, &viewer, shop.org).await;
    let seen = db::read_receipt(&pool, SaleReader::Member(&viewer_in), &number)
        .await
        .unwrap();
    assert_eq!(seen, Some(receipt));

    let other_user = member(shop.org, 12, "cashier").await;
    let other = at_till(&pool, &other_user, shop.org, shop.till).await;
    assert_eq!(
        db::read_receipt(&pool, SaleReader::Terminal(&other), &number)
            .await
            .unwrap(),
        None,
        "another cashier's receipt"
    );
    let cashier_in = signed_in(&pool, &cashier_user, shop.org).await;
    assert!(matches!(
        db::read_receipt(&pool, SaleReader::Member(&cashier_in), &number).await,
        Err(CommandError::Refused("not_permitted"))
    ));

    let owner_b = user(13).await;
    let b = self::shop(&owner_b).await;
    let owner_b_in = signed_in(&pool, &owner_b, b.org).await;
    assert_eq!(
        db::read_receipt(&pool, SaleReader::Member(&owner_b_in), &number)
            .await
            .unwrap(),
        None
    );
    let owner_in = signed_in(&pool, &owner, shop.org).await;
    assert_eq!(
        db::read_receipt(&pool, SaleReader::Member(&owner_in), "B01-TNONE-000001")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn the_sales_list_is_newest_first_paged_and_filtered() {
    let pool = pool().await;
    let owner = user(14).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 15, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    let session = open_till(&pool, &cashier).await;
    let (completed, number) = sold(&pool, &cashier, &shop).await;
    let voided = open_sale(&pool, &cashier, &shop, 1).await;
    succeeded(db::void_sale(&pool, &cashier, key(), "req-void", voided, "left").await);
    let open = open_sale(&pool, &cashier, &shop, 2).await;

    let owner_in = signed_in(&pool, &owner, shop.org).await;
    let all = db::list_sales(&pool, SaleReader::Member(&owner_in), query(50))
        .await
        .unwrap();
    assert_eq!(ids(&all.sales), [open, voided, completed]);
    assert_eq!(all.next_cursor, None);
    let row = &all.sales[2];
    assert_eq!(row["state"], "completed");
    assert_eq!(row["receipt_number"], number.as_str());
    assert_eq!(row["payable_minor"], 1_500);
    assert_eq!(row["till_session_id"], session.to_string());
    assert!(row.get("lines").is_none(), "summaries only");
    assert_eq!(all.sales[1]["state"], "voided");
    assert_eq!(all.sales[0]["receipt_number"], Value::Null);

    let first = db::list_sales(&pool, SaleReader::Member(&owner_in), query(2))
        .await
        .unwrap();
    assert_eq!(ids(&first.sales), [open, voided]);
    assert_eq!(first.next_cursor, Some(voided));
    let second = db::list_sales(
        &pool,
        SaleReader::Member(&owner_in),
        SaleQuery {
            after: first.next_cursor,
            ..query(2)
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&second.sales), [completed]);
    assert_eq!(second.next_cursor, None);

    for (state, expected) in [
        (SaleState::Completed, completed),
        (SaleState::Voided, voided),
        (SaleState::Open, open),
    ] {
        let page = db::list_sales(
            &pool,
            SaleReader::Member(&owner_in),
            SaleQuery {
                state: Some(state),
                ..query(50)
            },
        )
        .await
        .unwrap();
        assert_eq!(ids(&page.sales), [expected]);
    }
    let by_session = |till_session_id| SaleQuery {
        till_session_id: Some(till_session_id),
        ..query(50)
    };
    let page = db::list_sales(&pool, SaleReader::Member(&owner_in), by_session(session))
        .await
        .unwrap();
    assert_eq!(page.sales.len(), 3);
    let page = db::list_sales(
        &pool,
        SaleReader::Member(&owner_in),
        by_session(Uuid::now_v7()),
    )
    .await
    .unwrap();
    assert!(page.sales.is_empty());
}

#[tokio::test]
async fn dec31_r8_who_lists_which_sales() {
    let pool = pool().await;
    let owner = user(16).await;
    let shop = shop(&owner).await;
    let cashier_user = member(shop.org, 17, "cashier").await;
    let viewer = member(shop.org, 18, "viewer").await;
    let cashier = at_till(&pool, &cashier_user, shop.org, shop.till).await;
    open_till(&pool, &cashier).await;
    let (mine, _) = sold(&pool, &cashier, &shop).await;

    let own = db::list_sales(&pool, SaleReader::Terminal(&cashier), query(50))
        .await
        .unwrap();
    assert_eq!(ids(&own.sales), [mine]);
    let other_user = member(shop.org, 19, "cashier").await;
    let other = at_till(&pool, &other_user, shop.org, shop.till).await;
    let none = db::list_sales(&pool, SaleReader::Terminal(&other), query(50))
        .await
        .unwrap();
    assert!(none.sales.is_empty(), "another cashier's till session");

    let viewer_in = signed_in(&pool, &viewer, shop.org).await;
    let seen = db::list_sales(&pool, SaleReader::Member(&viewer_in), query(50))
        .await
        .unwrap();
    assert_eq!(ids(&seen.sales), [mine]);
    let cashier_in = signed_in(&pool, &cashier_user, shop.org).await;
    assert!(matches!(
        db::list_sales(&pool, SaleReader::Member(&cashier_in), query(50)).await,
        Err(CommandError::Refused("not_permitted"))
    ));

    let owner_b = user(20).await;
    let b = self::shop(&owner_b).await;
    let owner_b_in = signed_in(&pool, &owner_b, b.org).await;
    let theirs = db::list_sales(&pool, SaleReader::Member(&owner_b_in), query(50))
        .await
        .unwrap();
    assert!(theirs.sales.is_empty(), "another organization's sales");
}
